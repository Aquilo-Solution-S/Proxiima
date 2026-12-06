use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use proxiima_core::OwnerId;
use rmcp::transport::streamable_http_server::session::SessionManager;

use super::{BindingRelease, DeliveringSessionManager};
use tokio::sync::RwLock;

/// Idle lifetime of a session binding. A binding not observed within this
/// window is treated as unknown and pruned. Bindings are in-process only,
/// so a generous ceiling covers long-lived Streamable-HTTP clients while
/// still bounding memory; it stays in the same order of magnitude as the
/// stream max-lifetime ceiling.
pub(crate) const SESSION_IDLE_TTL: Duration = Duration::from_secs(proxiima_core::ledger!(
    Proxiima.Transport.bindingIdleSeconds
));

/// Hard cap on concurrently bound sessions. When full, a principal may evict
/// only one of its own bindings; a new principal is refused rather than
/// evicting another caller's session.
const MAX_SESSIONS: usize = proxiima_core::ledger!(Proxiima.Transport.maxBindings);

/// Maximum number of sessions one authenticated principal may hold. When the
/// principal reaches this limit, only its own least-recently-seen session is
/// evicted.
pub(crate) const MAX_SESSIONS_PER_PRINCIPAL: usize =
    proxiima_core::ledger!(Proxiima.Transport.maxPrincipalBindings);

#[derive(Debug)]
struct Binding {
    owner: OwnerId,
    principal: OwnerId,
    last_seen: AtomicU64,
}

/// The one owner of a session's lifetime: the binding table and the rmcp
/// session store it fronts. A binding that is refused or removed closes the
/// rmcp session with the same id. A successful DELETE removes that session
/// from the store and drops its binding before the binding lock is released.
/// Every call that session is serving ends with it. A response that has
/// already finished is still delivered within the session's idle timeout.
/// Admission drops a binding the store no longer has before it counts, so
/// the table counts sessions the store still holds.
#[derive(Clone)]
pub struct McpSessionBindings {
    inner: Arc<RwLock<HashMap<String, Binding>>>,
    #[cfg(test)]
    release: Arc<ReleaseShared>,
    manager: Arc<DeliveringSessionManager>,
    idle_ttl: Duration,
    max_sessions: usize,
    clock_origin: Instant,
}

#[cfg(test)]
impl Default for McpSessionBindings {
    fn default() -> Self {
        Self::new(Arc::default())
    }
}

impl std::fmt::Debug for McpSessionBindings {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("McpSessionBindings").finish_non_exhaustive()
    }
}

impl McpSessionBindings {
    pub(crate) fn new(manager: Arc<DeliveringSessionManager>) -> Self {
        let inner = Arc::<RwLock<HashMap<String, Binding>>>::default();
        let release = Arc::new(ReleaseShared::new(Arc::clone(&inner)));
        #[cfg(test)]
        let release_for_tests = Arc::clone(&release);
        manager.install_binding_release(release);
        Self {
            inner,
            #[cfg(test)]
            release: release_for_tests,
            manager,
            idle_ttl: SESSION_IDLE_TTL,
            max_sessions: MAX_SESSIONS,
            clock_origin: Instant::now(),
        }
    }

    /// Pause after the store entry is gone and before the binding is dropped,
    /// while the binding lock is still held.
    #[cfg(test)]
    pub(crate) fn arm_release_gate(
        &mut self,
        entered: Arc<tokio::sync::Notify>,
        proceed: Arc<tokio::sync::Notify>,
    ) {
        *self.release.release_gate.lock().expect("release gate") = Some((entered, proceed));
    }

    /// The binding was still in the table at the pause between the two writes.
    #[cfg(test)]
    pub(crate) fn binding_held_at_gate(&self) -> bool {
        self.release.held_at_gate.load(Ordering::SeqCst)
    }

    /// Fired when an admission is about to take the binding lock.
    #[cfg(test)]
    pub(crate) fn admission_waiting(&self) -> Arc<tokio::sync::Notify> {
        Arc::clone(&self.release.admission_waiting)
    }

    #[cfg(test)]
    pub(crate) fn reset_lock_taken(&self) {
        self.release.lock_taken.store(false, Ordering::SeqCst);
    }

    /// An admission has taken the binding lock since [`reset_lock_taken`](Self::reset_lock_taken).
    #[cfg(test)]
    pub(crate) fn lock_taken(&self) -> bool {
        self.release.lock_taken.load(Ordering::SeqCst)
    }

    #[cfg(test)]
    pub(crate) async fn contains(&self, session_id: &str) -> bool {
        self.inner.read().await.contains_key(session_id)
    }

    /// Bindings with explicit idle TTL / size cap. Test-only seam for
    /// exercising eviction deterministically.
    #[cfg(test)]
    pub(crate) fn with_limits(
        manager: Arc<DeliveringSessionManager>,
        idle_ttl: Duration,
        max_sessions: usize,
    ) -> Self {
        Self {
            idle_ttl,
            max_sessions,
            ..Self::new(manager)
        }
    }

    /// Close the rmcp session behind every removed binding. Called after the
    /// table lock is released. The closing runs as its own task, so a request
    /// cancelled while it waits here still closes every session.
    async fn close_sessions(&self, ids: Vec<String>) {
        if ids.is_empty() {
            return;
        }
        let manager = Arc::clone(&self.manager);
        let closing = tokio::spawn(async move {
            for id in ids {
                if let Err(error) = manager.close_session(&id.as_str().into()).await {
                    tracing::warn!(session = %id, %error, "closing an unbound MCP session failed");
                }
            }
        });
        if let Err(error) = closing.await {
            tracing::warn!(%error, "closing unbound MCP sessions did not finish");
        }
    }

    /// Bind a transport session to its selected owner and authenticated
    /// principal. Returns `false` when the global bound is full of other
    /// principals' sessions; no other principal is evicted in that case and
    /// the refused session is closed. Every evicted binding closes its
    /// session too.
    pub async fn bind(
        &self,
        session_id: impl Into<String>,
        owner: OwnerId,
        principal: OwnerId,
    ) -> bool {
        self.bind_at(session_id.into(), owner, principal, Instant::now())
            .await
    }

    async fn bind_at(
        &self,
        session_id: String,
        owner: OwnerId,
        principal: OwnerId,
        now: Instant,
    ) -> bool {
        // `Proxiima.Transport.sessionBindingOperations`.
        #[cfg(test)]
        self.release.admission_waiting.notify_waiters();
        let (bound, mut removed) = {
            let mut guard = self.inner.write().await;
            #[cfg(test)]
            self.release.lock_taken.store(true, Ordering::SeqCst);
            let map = &mut *guard;
            let mut removed = self.prune_idle(map, now);
            removed.extend(self.drop_absent(map, principal).await);
            removed.extend(Self::prune_principal(map, principal));
            let mut bound = true;
            if map.len() >= self.max_sessions {
                let oldest = map
                    .iter()
                    .filter(|(_, binding)| binding.principal == principal)
                    .min_by_key(|(_, binding)| binding.last_seen.load(Ordering::Relaxed))
                    .map(|(id, _)| id.clone());
                if let Some(id) = oldest {
                    map.remove(&id);
                    removed.push(id);
                } else {
                    bound = false;
                }
            }
            if bound {
                map.insert(
                    session_id.clone(),
                    Binding {
                        owner,
                        principal,
                        last_seen: AtomicU64::new(self.timestamp_at(now)),
                    },
                );
            }
            (bound, removed)
        };
        // A rebound id keeps its session; a refused new id has none to keep.
        removed.retain(|id| *id != session_id);
        if !bound {
            removed.push(session_id);
        }
        self.close_sessions(removed).await;
        bound
    }

    /// Drop this principal's bindings whose sessions the store no longer holds.
    /// What remains is what admission counts.
    async fn drop_absent(
        &self,
        map: &mut HashMap<String, Binding>,
        principal: OwnerId,
    ) -> Vec<String> {
        let ids: Vec<String> = map
            .iter()
            .filter(|(_, binding)| binding.principal == principal)
            .map(|(id, _)| id.clone())
            .collect();
        let mut gone = Vec::new();
        for id in ids {
            let session_id: Arc<str> = Arc::from(id.as_str());
            if self.manager.has_session(&session_id).await.ok() == Some(false) {
                map.remove(&id);
                gone.push(id);
            }
        }
        gone
    }

    /// Resolve a live session belonging to the authenticated principal.
    pub async fn owner_for(&self, session_id: &str, principal: OwnerId) -> Option<OwnerId> {
        self.owner_for_at(session_id, principal, Instant::now())
            .await
    }

    async fn owner_for_at(
        &self,
        session_id: &str,
        principal: OwnerId,
        now: Instant,
    ) -> Option<OwnerId> {
        let now = self.timestamp_at(now);
        {
            let guard = self.inner.read().await;
            let binding = guard.get(session_id)?;
            if binding.principal != principal {
                return None;
            }
            let last_seen = binding.last_seen.load(Ordering::Relaxed);
            if !self.is_expired(last_seen, now) {
                // `Proxiima.Transport.sessionBindingOperations`.
                binding.last_seen.fetch_max(now, Ordering::Relaxed);
                return Some(binding.owner);
            }
        }

        // Aged past the idle TTL: acquire the write lock only for removal,
        // then report unknown so the transport answers 404 and the client
        // re-initializes.
        let expired = {
            let mut guard = self.inner.write().await;
            let expired = guard.get(session_id).is_some_and(|binding| {
                self.is_expired(binding.last_seen.load(Ordering::Relaxed), now)
            });
            if expired {
                guard.remove(session_id);
            }
            expired
        };
        if expired {
            self.close_sessions(vec![session_id.to_owned()]).await;
        }
        None
    }

    fn prune_idle(&self, map: &mut HashMap<String, Binding>, now: Instant) -> Vec<String> {
        let now = self.timestamp_at(now);
        let mut removed = Vec::new();
        map.retain(|id, binding| {
            let keep = !self.is_expired(binding.last_seen.load(Ordering::Relaxed), now);
            if !keep {
                removed.push(id.clone());
            }
            keep
        });
        removed
    }

    fn prune_principal(map: &mut HashMap<String, Binding>, principal: OwnerId) -> Vec<String> {
        let mut by_age: Vec<(u64, String)> = map
            .iter()
            .filter(|(_, binding)| binding.principal == principal)
            .map(|(id, binding)| (binding.last_seen.load(Ordering::Relaxed), id.clone()))
            .collect();
        let overflow = (by_age.len() + 1).saturating_sub(MAX_SESSIONS_PER_PRINCIPAL);
        by_age.sort_unstable();
        by_age
            .into_iter()
            .take(overflow)
            .map(|(_, id)| {
                map.remove(&id);
                id
            })
            .collect()
    }

    fn timestamp_at(&self, now: Instant) -> u64 {
        u64::try_from(now.saturating_duration_since(self.clock_origin).as_nanos())
            .unwrap_or(u64::MAX)
    }

    fn is_expired(&self, last_seen: u64, now: u64) -> bool {
        now.saturating_sub(last_seen) >= u64::try_from(self.idle_ttl.as_nanos()).unwrap_or(u64::MAX)
    }
}

/// The map a close holds across the store removal and the binding drop.
#[derive(Debug)]
struct ReleaseShared {
    inner: Arc<RwLock<HashMap<String, Binding>>>,
    #[cfg(test)]
    release_gate: std::sync::Mutex<Option<(Arc<tokio::sync::Notify>, Arc<tokio::sync::Notify>)>>,
    #[cfg(test)]
    held_at_gate: std::sync::atomic::AtomicBool,
    #[cfg(test)]
    admission_waiting: Arc<tokio::sync::Notify>,
    #[cfg(test)]
    lock_taken: std::sync::atomic::AtomicBool,
}

impl ReleaseShared {
    fn new(inner: Arc<RwLock<HashMap<String, Binding>>>) -> Self {
        Self {
            inner,
            #[cfg(test)]
            release_gate: std::sync::Mutex::new(None),
            #[cfg(test)]
            held_at_gate: std::sync::atomic::AtomicBool::new(false),
            #[cfg(test)]
            admission_waiting: Arc::new(tokio::sync::Notify::new()),
            #[cfg(test)]
            lock_taken: std::sync::atomic::AtomicBool::new(false),
        }
    }

    /// The store entry is already gone. Wait here, while the binding lock is
    /// held, before that binding is dropped.
    #[cfg(test)]
    async fn pause_before_drop(&self, guard: &HashMap<String, Binding>, id: &str) {
        let Some((entered, proceed)) = self.release_gate.lock().expect("release gate").clone()
        else {
            return;
        };
        self.held_at_gate
            .store(guard.contains_key(id), Ordering::SeqCst);
        let wait = proceed.notified();
        tokio::pin!(wait);
        wait.as_mut().enable();
        entered.notify_one();
        wait.await;
    }
}

#[async_trait]
impl BindingRelease for ReleaseShared {
    async fn release(
        &self,
        manager: &DeliveringSessionManager,
        id: &rmcp::transport::streamable_http_server::session::SessionId,
    ) -> Result<(), rmcp::transport::streamable_http_server::session::local::LocalSessionManagerError>
    {
        let removed = {
            let mut guard = self.inner.write().await;
            let removed = manager.remove_session(id).await;
            // A later close of a session already out of the table has no
            // binding to hold. Waiting there would take the lock again.
            #[cfg(test)]
            if guard.contains_key(id.as_ref()) {
                self.pause_before_drop(&guard, id.as_ref()).await;
            }
            guard.remove(id.as_ref());
            removed
        };
        manager.drain_session(removed).await
    }
}

#[must_use]
pub fn parse_owner_key(raw: &str) -> Option<OwnerId> {
    // OwnerId owns the wire parser.
    raw.parse().ok()
}

#[must_use]
pub fn owner_key(owner: OwnerId) -> String {
    owner.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use proxiima_core::{GroupId, OwnerId, UserId};
    use rmcp::transport::streamable_http_server::session::SessionManager;
    use uuid::Uuid;

    fn user_owner() -> OwnerId {
        OwnerId::from(UserId::new(Uuid::now_v7()))
    }

    /// Bind `principal` to a session the store holds, and return that id.
    async fn bind_present(
        bindings: &McpSessionBindings,
        owner: OwnerId,
        principal: OwnerId,
        at: Instant,
    ) -> String {
        let (id, _transport) = bindings.manager.create_session().await.expect("session");
        let id = id.to_string();
        assert!(bindings.bind_at(id.clone(), owner, principal, at).await);
        id
    }

    #[test]
    fn owner_keys_round_trip() {
        let personal = OwnerId::from(UserId::new(Uuid::now_v7()));
        let group = OwnerId::from(GroupId::new(Uuid::now_v7()));

        assert_eq!(parse_owner_key(&owner_key(personal)), Some(personal));
        assert_eq!(parse_owner_key(&owner_key(group)), Some(group));
        assert_eq!(parse_owner_key("current"), None);
        assert_eq!(
            parse_owner_key("world:00000000-0000-0000-0000-000000000001"),
            None
        );
        assert_eq!(parse_owner_key("personal:not-a-uuid"), None);
    }

    /// The `X-Proxiima-Owner` header carries the bare id: the old
    /// kind-prefixed spelling of a valid id is refused, with no alias.
    #[test]
    fn an_old_kind_prefixed_owner_header_is_refused() {
        let id = Uuid::now_v7();
        assert_eq!(parse_owner_key(&format!("personal:{id}")), None);
        assert_eq!(parse_owner_key(&format!("group:{id}")), None);
        assert_eq!(parse_owner_key(&id.to_string()), Some(OwnerId::new(id)));
    }

    #[tokio::test]
    async fn binds_and_reads_back_owner() {
        let bindings = McpSessionBindings::default();
        let owner = user_owner();
        bindings.bind("s1", owner, owner).await;
        assert_eq!(bindings.owner_for("s1", owner).await, Some(owner));
        assert_eq!(bindings.owner_for("unknown", owner).await, None);
    }

    #[tokio::test]
    async fn a_different_principal_cannot_read_or_refresh_a_binding() {
        let bindings = McpSessionBindings::default();
        let owner = user_owner();
        let other = user_owner();
        let base = Instant::now();
        bindings.bind_at("s".into(), owner, owner, base).await;

        assert_eq!(
            bindings
                .owner_for_at("s", other, base + Duration::from_secs(1))
                .await,
            None
        );
        assert_eq!(
            bindings
                .owner_for_at("s", owner, base + SESSION_IDLE_TTL)
                .await,
            None,
            "a rejected principal must not refresh the victim session"
        );
    }

    #[tokio::test]
    async fn bind_prunes_idle_binding() {
        let bindings = McpSessionBindings::default();
        let owner = user_owner();
        let base = Instant::now();
        let old = bind_present(&bindings, owner, owner, base).await;
        // Binding a fresh session past the idle TTL prunes the aged one.
        let aged = base + SESSION_IDLE_TTL + Duration::from_secs(1);
        let new = bind_present(&bindings, owner, owner, aged).await;
        assert_eq!(bindings.owner_for_at(&old, owner, aged).await, None);
        assert_eq!(bindings.owner_for_at(&new, owner, aged).await, Some(owner));
    }

    #[tokio::test]
    async fn read_past_ttl_expires_binding() {
        let bindings = McpSessionBindings::default();
        let owner = user_owner();
        let base = Instant::now();
        bindings.bind_at("s".into(), owner, owner, base).await;
        // Within the TTL the binding resolves and refreshes.
        assert_eq!(
            bindings
                .owner_for_at("s", owner, base + Duration::from_secs(1))
                .await,
            Some(owner)
        );
        // Past the TTL the binding is treated as unknown and dropped.
        let aged = base + SESSION_IDLE_TTL + Duration::from_secs(2);
        assert_eq!(bindings.owner_for_at("s", owner, aged).await, None);
    }

    #[tokio::test]
    async fn size_cap_evicts_least_recently_seen() {
        let bindings = McpSessionBindings::with_limits(Arc::default(), SESSION_IDLE_TTL, 2);
        let owner = user_owner();
        let base = Instant::now();
        let s1 = bind_present(&bindings, owner, owner, base).await;
        let s2 = bind_present(&bindings, owner, owner, base + Duration::from_secs(1)).await;
        // Touch s1 so s2 becomes the least-recently-seen entry.
        assert_eq!(
            bindings
                .owner_for_at(&s1, owner, base + Duration::from_secs(2))
                .await,
            Some(owner)
        );
        // A third binding evicts the LRU (s2), not the freshly-touched s1.
        let s3 = bind_present(&bindings, owner, owner, base + Duration::from_secs(3)).await;
        let later = base + Duration::from_secs(4);
        assert_eq!(bindings.owner_for_at(&s2, owner, later).await, None);
        assert_eq!(bindings.owner_for_at(&s1, owner, later).await, Some(owner));
        assert_eq!(bindings.owner_for_at(&s3, owner, later).await, Some(owner));
    }

    #[tokio::test]
    async fn principal_cap_evicts_only_that_principals_oldest_session() {
        let bindings = McpSessionBindings::with_limits(Arc::default(), SESSION_IDLE_TTL, 65);
        let principal = user_owner();
        let other_principal = user_owner();
        let selected_owner = user_owner();
        let base = Instant::now();

        let other = bind_present(&bindings, other_principal, other_principal, base).await;
        let mut held = Vec::with_capacity(MAX_SESSIONS_PER_PRINCIPAL);
        for index in 0..MAX_SESSIONS_PER_PRINCIPAL {
            held.push(
                bind_present(
                    &bindings,
                    selected_owner,
                    principal,
                    base + Duration::from_secs(index as u64 + 1),
                )
                .await,
            );
        }
        let newest = bind_present(
            &bindings,
            selected_owner,
            principal,
            base + Duration::from_secs(100),
        )
        .await;

        let later = base + Duration::from_secs(101);
        assert_eq!(
            bindings.owner_for_at(&other, other_principal, base).await,
            Some(other_principal)
        );
        assert_eq!(
            bindings.owner_for_at(&held[0], principal, later).await,
            None
        );
        assert_eq!(
            bindings.owner_for_at(&newest, principal, later).await,
            Some(selected_owner)
        );
        for id in held.iter().skip(1) {
            assert_eq!(
                bindings.owner_for_at(id, principal, later).await,
                Some(selected_owner)
            );
        }
        let guard = bindings.inner.read().await;
        assert_eq!(
            guard
                .values()
                .filter(|binding| binding.principal == principal)
                .count(),
            MAX_SESSIONS_PER_PRINCIPAL
        );
    }

    #[tokio::test]
    async fn a_new_principal_cannot_evict_when_global_bound_is_full() {
        let bindings = McpSessionBindings::with_limits(Arc::default(), SESSION_IDLE_TTL, 2);
        let first = user_owner();
        let second = user_owner();
        let newcomer = user_owner();
        let base = Instant::now();
        let first_id = bind_present(&bindings, first, first, base).await;
        let second_id =
            bind_present(&bindings, second, second, base + Duration::from_secs(1)).await;

        assert!(
            !bindings
                .bind_at(
                    "newcomer".into(),
                    newcomer,
                    newcomer,
                    base + Duration::from_secs(2),
                )
                .await
        );
        assert_eq!(
            bindings.owner_for_at(&first_id, first, base).await,
            Some(first)
        );
        assert_eq!(
            bindings
                .owner_for_at(&second_id, second, base + Duration::from_secs(2))
                .await,
            Some(second)
        );
        assert_eq!(
            bindings
                .owner_for_at("newcomer", newcomer, base + Duration::from_secs(2))
                .await,
            None
        );
    }
}
