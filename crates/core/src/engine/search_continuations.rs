//! Bounded server-side continuation store for vector-capable search pages.
//!
//! Storing page one's frozen statement layout and query vectors on the
//! [`Engine`](super::Engine) lets continuation tokens stay tiny (one 128-bit
//! random handle plus the keyset/rank resume point) and keeps callers from
//! injecting or altering query vectors or statement grouping while reusing the
//! exact first-page vectors without re-calling the embedding provider.

use std::collections::{BTreeMap, HashMap};
use std::sync::Mutex;
use std::time::Duration;

use tokio::time::Instant;
use uuid::Uuid;

use crate::{OwnerId, SpaceVector};

const PLAN_TTL: Duration =
    Duration::from_secs(crate::ledger!(Proxiima.Search.continuationPlanTtlSeconds));
const PLAN_MAX_ENTRIES: usize = crate::ledger!(Proxiima.Search.continuationPlanMaxEntries);
const PLAN_MAX_BYTES: usize = crate::ledger!(Proxiima.Search.continuationPlanMaxBytes);

/// One statement's frozen scoring arm preserved from page one.
///
/// The continuation fingerprint already binds each Owner's rendered query
/// wording, so stored plans retain only the vector arm and never copy
/// rendered query text outside the byte budget.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum StoredStatementArm {
    Degraded,
    Semantic { query: SpaceVector },
    Hybrid { query: SpaceVector },
}

/// One statement preserved from page one: sorted Owners plus their shared arm.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct StoredStatement {
    pub(crate) owners: Vec<OwnerId>,
    pub(crate) arm: StoredStatementArm,
}

/// Server-side query plan frozen on page one and bound to its query
/// fingerprint.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct StoredSearchPlan {
    /// The query, mode, filters, order, stores and searched Owners, without
    /// any route: what a continuation can check before it looks up a route.
    pub(crate) base_fingerprint: String,
    /// The base plus each vector lane Owner's `(space, rendered wording)` and
    /// each degraded lane Owner as unrouted: the cursor's fingerprint.
    pub(crate) fingerprint: String,
    pub(crate) statements: Vec<StoredStatement>,
    /// Page one's [`crate::verbs::query::MemorySearchPage::purge_epochs`]:
    /// a continuation whose vector read answers another epoch for an Owner
    /// resumes nothing.
    pub(crate) purge_epochs: Vec<(OwnerId, u64)>,
}

/// What a continuation's plan handle names, read before its routes are.
#[derive(Debug)]
pub(crate) enum LookupContinuation {
    Found(StoredSearchPlan),
    /// The plan exists but was minted for another query or Owner set.
    BaseMismatch,
    NotFoundOrExpired,
}

impl StoredSearchPlan {
    fn retained_bytes(&self) -> usize {
        let statement_bytes: usize = self
            .statements
            .iter()
            .map(|statement| {
                let owners_bytes = statement
                    .owners
                    .len()
                    .saturating_mul(std::mem::size_of::<OwnerId>());
                let arm_bytes = match &statement.arm {
                    StoredStatementArm::Degraded => 0,
                    StoredStatementArm::Semantic { query }
                    | StoredStatementArm::Hybrid { query } => query
                        .values()
                        .len()
                        .saturating_mul(std::mem::size_of::<f32>())
                        .saturating_add(query.space().model_id().len()),
                };
                owners_bytes.saturating_add(arm_bytes)
            })
            .sum();
        self.fingerprint
            .len()
            .saturating_add(self.base_fingerprint.len())
            .saturating_add(statement_bytes)
            .saturating_add(
                self.purge_epochs
                    .len()
                    .saturating_mul(std::mem::size_of::<(OwnerId, u64)>()),
            )
    }
}

#[derive(Debug)]
struct Entry {
    plan: StoredSearchPlan,
    retained_bytes: usize,
    expires_at: Instant,
    seq: u64,
}

#[derive(Debug, Default)]
struct State {
    entries: HashMap<Uuid, Entry>,
    /// Exactly one recency record per live plan (`lru.len() == entries.len()`).
    lru: BTreeMap<u64, Uuid>,
    total_bytes: usize,
    next_seq: u64,
}

impl State {
    fn bump_seq(&mut self) -> u64 {
        self.next_seq = self.next_seq.wrapping_add(1);
        self.next_seq
    }

    fn remove_entry(&mut self, id: &Uuid) -> bool {
        let Some(removed) = self.entries.remove(id) else {
            return false;
        };
        self.lru.remove(&removed.seq);
        self.total_bytes = self.total_bytes.saturating_sub(removed.retained_bytes);
        true
    }

    fn evict_expired(&mut self, now: Instant) {
        let expired: Vec<Uuid> = self
            .entries
            .iter()
            .filter_map(|(&id, entry)| (entry.expires_at <= now).then_some(id))
            .collect();
        for id in expired {
            self.remove_entry(&id);
        }
    }

    fn evict_one_lru(&mut self) -> bool {
        let Some((_, id)) = self.lru.pop_first() else {
            return false;
        };
        if let Some(removed) = self.entries.remove(&id) {
            self.total_bytes = self.total_bytes.saturating_sub(removed.retained_bytes);
        }
        true
    }
}

/// Bounded LRU + TTL cache of frozen first-page search plans on [`Engine`](super::Engine).
#[derive(Debug)]
pub(crate) struct SearchContinuationStore {
    ttl: Duration,
    max_entries: usize,
    max_bytes: usize,
    state: Mutex<State>,
}

impl Default for SearchContinuationStore {
    fn default() -> Self {
        Self::with_limits(PLAN_TTL, PLAN_MAX_ENTRIES, PLAN_MAX_BYTES)
    }
}

impl SearchContinuationStore {
    fn with_limits(ttl: Duration, max_entries: usize, max_bytes: usize) -> Self {
        Self {
            ttl,
            max_entries,
            max_bytes,
            state: Mutex::new(State::default()),
        }
    }

    /// Store `plan` under a fresh 128-bit random handle (`Uuid::new_v4`),
    /// evicting expired or least-recently-used entries to stay within bounds.
    pub(crate) fn insert(&self, plan: StoredSearchPlan) -> Uuid {
        self.insert_at(plan, Instant::now())
    }

    fn insert_at(&self, plan: StoredSearchPlan, now: Instant) -> Uuid {
        let retained_bytes = plan.retained_bytes();
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.evict_expired(now);
        while state.entries.len() >= self.max_entries
            || (state.total_bytes.saturating_add(retained_bytes) > self.max_bytes
                && !state.entries.is_empty())
        {
            if !state.evict_one_lru() {
                break;
            }
        }
        let id = Uuid::new_v4();
        let seq = state.bump_seq();
        state.total_bytes = state.total_bytes.saturating_add(retained_bytes);
        state.entries.insert(
            id,
            Entry {
                plan,
                retained_bytes,
                expires_at: now + self.ttl,
                seq,
            },
        );
        state.lru.insert(seq, id);
        id
    }

    /// Read `plan_id` when unexpired and minted for `expected_base_fingerprint`,
    /// without refreshing its recency or time to live: the continuation has
    /// not proven its routes yet.
    pub(crate) fn peek_by_base(
        &self,
        plan_id: Uuid,
        expected_base_fingerprint: &str,
    ) -> LookupContinuation {
        self.peek_by_base_at(plan_id, expected_base_fingerprint, Instant::now())
    }

    fn peek_by_base_at(
        &self,
        plan_id: Uuid,
        expected_base_fingerprint: &str,
        now: Instant,
    ) -> LookupContinuation {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        match state.entries.get(&plan_id) {
            None => LookupContinuation::NotFoundOrExpired,
            Some(entry) if entry.expires_at <= now => {
                state.remove_entry(&plan_id);
                LookupContinuation::NotFoundOrExpired
            }
            Some(entry) if entry.plan.base_fingerprint != expected_base_fingerprint => {
                LookupContinuation::BaseMismatch
            }
            Some(entry) => LookupContinuation::Found(entry.plan.clone()),
        }
    }

    /// Take `plan_id` when unexpired and matching `expected_fingerprint`,
    /// refreshing its LRU position and TTL only on that match.
    pub(crate) fn confirm_and_touch(
        &self,
        plan_id: Uuid,
        expected_fingerprint: &str,
    ) -> Option<StoredSearchPlan> {
        self.confirm_and_touch_at(plan_id, expected_fingerprint, Instant::now())
    }

    fn confirm_and_touch_at(
        &self,
        plan_id: Uuid,
        expected_fingerprint: &str,
        now: Instant,
    ) -> Option<StoredSearchPlan> {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let expired = state
            .entries
            .get(&plan_id)
            .is_some_and(|entry| entry.expires_at <= now);
        if expired {
            state.remove_entry(&plan_id);
            return None;
        }
        let matches = state
            .entries
            .get(&plan_id)
            .is_some_and(|entry| entry.plan.fingerprint == expected_fingerprint);
        if !matches {
            return None;
        }
        let seq = state.bump_seq();
        let (old_seq, plan) = {
            let entry = state.entries.get_mut(&plan_id)?;
            let old_seq = entry.seq;
            entry.seq = seq;
            entry.expires_at = now + self.ttl;
            (old_seq, entry.plan.clone())
        };
        state.lru.remove(&old_seq);
        state.lru.insert(seq, plan_id);
        Some(plan)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{EmbeddingDim, EmbeddingSpace};

    fn sample_plan(fp: &str, dim: EmbeddingDim) -> StoredSearchPlan {
        let space = EmbeddingSpace::new("test-model", dim);
        let query = SpaceVector::new(space, vec![0.5; dim.width()]).expect("width");
        StoredSearchPlan {
            base_fingerprint: format!("base-{fp}"),
            fingerprint: fp.to_owned(),
            statements: vec![StoredStatement {
                owners: vec![OwnerId::new(Uuid::from_u128(1))],
                arm: StoredStatementArm::Semantic { query },
            }],
            purge_epochs: Vec::new(),
        }
    }

    #[test]
    fn enforces_fingerprint_ttl_and_lru_entry_and_byte_caps() {
        let store = SearchContinuationStore::with_limits(Duration::from_secs(10), 2, 4200);
        let t0 = Instant::now();
        let id1 = store.insert_at(sample_plan("fp-1", EmbeddingDim::D384), t0);
        let id2 = store.insert_at(sample_plan("fp-2", EmbeddingDim::D384), t0);

        // Wrong fingerprint is refused.
        assert!(store.confirm_and_touch_at(id1, "fp-wrong", t0).is_none());
        // Touching id1 makes id2 the LRU entry.
        assert!(
            store
                .confirm_and_touch_at(id1, "fp-1", t0 + Duration::from_secs(1))
                .is_some()
        );
        // Third entry evicts LRU (id2), preserving id1.
        let id3 = store.insert_at(
            sample_plan("fp-3", EmbeddingDim::D384),
            t0 + Duration::from_secs(2),
        );
        assert!(
            store
                .confirm_and_touch_at(id2, "fp-2", t0 + Duration::from_secs(2))
                .is_none()
        );
        assert!(
            store
                .confirm_and_touch_at(id1, "fp-1", t0 + Duration::from_secs(2))
                .is_some()
        );
        assert!(
            store
                .confirm_and_touch_at(id3, "fp-3", t0 + Duration::from_secs(2))
                .is_some()
        );

        // Byte cap evicts older entries when a larger 1024-dim (~4126 B) plan arrives.
        let id4 = store.insert_at(
            sample_plan("fp-4", EmbeddingDim::D1024),
            t0 + Duration::from_secs(3),
        );
        assert!(
            store
                .confirm_and_touch_at(id1, "fp-1", t0 + Duration::from_secs(3))
                .is_none()
        );
        assert!(
            store
                .confirm_and_touch_at(id3, "fp-3", t0 + Duration::from_secs(3))
                .is_none()
        );
        assert!(
            store
                .confirm_and_touch_at(id4, "fp-4", t0 + Duration::from_secs(3))
                .is_some()
        );

        // Past TTL expires and removes the entry.
        assert!(
            store
                .confirm_and_touch_at(id4, "fp-4", t0 + Duration::from_secs(14))
                .is_none()
        );
    }

    #[test]
    fn repeated_hits_with_expired_front_keep_one_recency_record_per_live_plan() {
        let store = SearchContinuationStore::with_limits(Duration::from_secs(10), 4, 65_536);
        let t0 = Instant::now();
        let expired_front = store.insert_at(sample_plan("fp-old", EmbeddingDim::D384), t0);
        let hot = store.insert_at(
            sample_plan("fp-hot", EmbeddingDim::D384),
            t0 + Duration::from_secs(1),
        );

        // Repeatedly read `hot` across and past `expired_front`'s TTL without
        // ever requesting `expired_front` or inserting new plans.
        for step in 0..500_u64 {
            let now = t0 + Duration::from_secs(2 + step);
            assert!(store.confirm_and_touch_at(hot, "fp-hot", now).is_some());
            let state = store.state.lock().expect("lock");
            assert_eq!(
                state.lru.len(),
                state.entries.len(),
                "recency index must keep exactly one record per map entry"
            );
            assert!(state.lru.len() <= 2);
        }

        // Requesting the expired front entry removes it from both structures.
        assert!(
            store
                .confirm_and_touch_at(expired_front, "fp-old", t0 + Duration::from_secs(600))
                .is_none()
        );
        let state = store.state.lock().expect("lock");
        assert_eq!(state.entries.len(), 1);
        assert_eq!(state.lru.len(), 1);
    }

    #[test]
    fn peeking_by_base_neither_touches_nor_refreshes_a_plan() {
        let store = SearchContinuationStore::with_limits(Duration::from_secs(10), 2, 65_536);
        let t0 = Instant::now();
        let peeked = store.insert_at(sample_plan("fp-1", EmbeddingDim::D384), t0);
        let other = store.insert_at(sample_plan("fp-2", EmbeddingDim::D384), t0);

        assert!(matches!(
            store.peek_by_base_at(other, "base-fp-2", t0 + Duration::from_secs(9)),
            LookupContinuation::Found(plan) if plan.fingerprint == "fp-2"
        ));
        assert!(matches!(
            store.peek_by_base_at(peeked, "base-fp-1", t0 + Duration::from_secs(9)),
            LookupContinuation::Found(plan) if plan.fingerprint == "fp-1"
        ));
        assert!(matches!(
            store.peek_by_base_at(peeked, "base-fp-2", t0 + Duration::from_secs(9)),
            LookupContinuation::BaseMismatch
        ));
        // A peek left `peeked` least recently used: the next insert evicts it.
        store.insert_at(
            sample_plan("fp-3", EmbeddingDim::D384),
            t0 + Duration::from_secs(9),
        );
        assert!(matches!(
            store.peek_by_base_at(peeked, "base-fp-1", t0 + Duration::from_secs(9)),
            LookupContinuation::NotFoundOrExpired
        ));
        // A peek left `other`'s time to live where its insert set it.
        assert!(matches!(
            store.peek_by_base_at(other, "base-fp-2", t0 + Duration::from_secs(10)),
            LookupContinuation::NotFoundOrExpired
        ));
    }
}
