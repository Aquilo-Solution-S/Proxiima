//! Request key parsing, fingerprint encoding and replay arbitration.
//!
//! Every keyed MCP/REST write surface reaches a verdict only through [`judge`].

use crate::canonical_json_bytes;
use crate::text_bounds::check_trimmed_len;
use uuid::Uuid;

/// Validated tool `idempotency_key` (1..=[`IdempotencyKey::MAX_CHARS`] after trim).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct IdempotencyKey(String);

impl IdempotencyKey {
    pub const MAX_CHARS: usize = crate::ledger!(Proxiima.Admission.requestKeyMax);

    /// # Errors
    ///
    /// Returns the rejection reason when the trimmed key is empty, longer
    /// than `MAX_CHARS`, or starts with the prefix of the keys a context
    /// sealer's writes derive, which no caller's key may claim.
    pub fn new(raw: impl Into<String>) -> Result<Self, String> {
        let raw = raw.into();
        match check_trimmed_len(&raw, Self::MAX_CHARS) {
            Ok(trimmed) => Self::unreserved(trimmed),
            Err(violation) => Err(violation.reason("idempotency_key")),
        }
    }

    fn unreserved(trimmed: &str) -> Result<Self, String> {
        match KeySpace::of_stored(trimmed) {
            KeySpace::Shared => Ok(Self(trimmed.to_string())),
            KeySpace::ContextSealer => Err(KeySpace::reserved_reason("idempotency_key")),
        }
    }

    /// [`Self::new`] under a tighter bound `max` (at most
    /// [`Self::MAX_CHARS`]), for a key that later keys are derived from.
    /// The reason has the same wording as [`Self::new`]'s, plus `hint`.
    ///
    /// # Errors
    ///
    /// Returns the rejection reason when the trimmed key is empty, longer
    /// than `max`, or reserved as [`Self::new`] says.
    pub fn new_bounded(raw: impl Into<String>, max: usize, hint: &str) -> Result<Self, String> {
        let raw = raw.into();
        match check_trimmed_len(&raw, max.min(Self::MAX_CHARS)) {
            Ok(trimmed) => Self::unreserved(trimmed),
            Err(violation) => Err(format!("{} {hint}", violation.reason("idempotency_key"))),
        }
    }

    /// A fresh key under `prefix`, admitted as any caller's key is.
    ///
    /// # Errors
    ///
    /// As [`Self::new`], when the composed key is longer than
    /// [`Self::MAX_CHARS`].
    pub fn generated(prefix: &str) -> Result<Self, String> {
        Self::new(format!("{prefix}:{}", uuid::Uuid::now_v7()))
    }

    /// # Errors
    ///
    /// Returns an error when `raw` is present but fails [`Self::new`], or the
    /// generated key does.
    pub fn optional_or_generated(prefix: &str, raw: Option<String>) -> Result<Self, String> {
        raw.map_or_else(|| Self::generated(prefix), Self::new)
    }

    /// # Errors
    ///
    /// Returns an error when the child request key would exceed the
    /// common idempotency-key bound.
    pub fn child(&self, prefix: &str, index: usize) -> Result<Self, String> {
        Self::new(format!("{prefix}:{}:{index}", self.0))
    }

    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }

    #[must_use]
    pub fn into_string(self) -> String {
        self.0
    }
}

/// One kind of write = one key space.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum KeyScope {
    Note,
    Decision,
    Utterance,
    Abstraction,
    Perspective,
    GoalAbstraction(crate::GoalHandle, crate::UserId),
    GoalPerspective(crate::GoalHandle, crate::UserId),
}

impl KeyScope {
    /// Source id segment used in the request ledger (`core/key/<scope>`).
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Note => "note",
            Self::Decision => "decision",
            Self::Utterance => "utterance",
            Self::Abstraction => "abstraction",
            Self::Perspective => "perspective",
            Self::GoalAbstraction(..) => "goal/abstraction",
            Self::GoalPerspective(..) => "goal/perspective",
        }
    }

    /// Full `ingest_keys.source_id` for this scope's request ledger.
    #[must_use]
    pub fn ledger_source(self) -> String {
        const PREFIX: &str = crate::ledger!(Proxiima.Admission.requestSourcePrefix);
        // `Proxiima.Admission.requestScopeUsesGoalAndSubject`.
        match self {
            Self::GoalAbstraction(goal, subject) | Self::GoalPerspective(goal, subject) => {
                format!(
                    "{PREFIX}{}/{}/{}",
                    self.as_str(),
                    goal.into_inner(),
                    subject.into_inner()
                )
            }
            Self::Note
            | Self::Decision
            | Self::Utterance
            | Self::Abstraction
            | Self::Perspective => {
                format!("{PREFIX}{}", self.as_str())
            }
        }
    }
}

const FINGERPRINT_DOMAIN: &[u8] =
    crate::ledger!(Proxiima.Admission.requestFingerprintDomain).as_bytes();

/// What a keyed request asserts. Built only through [`ContentFingerprint::builder`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ContentFingerprint([u8; 32]);

impl ContentFingerprint {
    #[must_use]
    pub fn as_bytes(&self) -> &[u8; 32] {
        &self.0
    }

    #[must_use]
    pub fn to_hex(self) -> String {
        hex::encode(self.0)
    }

    #[must_use]
    pub fn builder(scope: KeyScope) -> ContentFingerprintBuilder {
        ContentFingerprintBuilder::new(scope)
    }
}

/// Tagged, length-prefixed field builder. An absent field is encoded
/// distinctly from an empty one.
#[derive(Debug)]
pub struct ContentFingerprintBuilder {
    hasher: blake3::Hasher,
}

impl ContentFingerprintBuilder {
    fn new(scope: KeyScope) -> Self {
        let mut hasher = blake3::Hasher::new();
        hasher.update(FINGERPRINT_DOMAIN);
        hasher.update(&[0]);
        hasher.update(scope.as_str().as_bytes());
        Self { hasher }
    }

    fn tag(&mut self, name: &[u8]) {
        self.hasher.update(&[0]);
        self.hasher.update(&(name.len() as u64).to_be_bytes());
        self.hasher.update(name);
    }

    /// A field's name and the byte saying a value follows.
    fn present(&mut self, field: &str) {
        self.tag(field.as_bytes());
        self.hasher.update(&[1]);
    }

    /// A field's name and the byte saying no value follows.
    fn absent(mut self, field: &str) -> Self {
        self.tag(field.as_bytes());
        self.hasher.update(&[0]);
        self
    }

    /// Present trimmed text field.
    #[must_use]
    pub fn text(self, field: &str, value: &str) -> Self {
        self.bytes(field, value.trim().as_bytes())
    }

    /// Explicitly absent text field (distinct from empty).
    #[must_use]
    pub fn absent_text(self, field: &str) -> Self {
        self.absent(field)
    }

    /// Present byte payload (schema id, version, canonical JSON, …).
    #[must_use]
    pub fn bytes(mut self, field: &str, value: &[u8]) -> Self {
        self.present(field);
        self.hasher.update(&(value.len() as u64).to_be_bytes());
        self.hasher.update(value);
        self
    }

    #[must_use]
    pub fn absent_bytes(self, field: &str) -> Self {
        self.absent(field)
    }

    /// Schema-identified payload; see `Proxiima.Admission.fingerprintPayload`.
    #[must_use]
    pub fn schema_payload(
        self,
        field: &str,
        schema_id: &str,
        schema_version: u32,
        payload: &serde_json::Value,
    ) -> Self {
        let mut buf = Vec::new();
        buf.extend_from_slice(&(schema_id.len() as u64).to_be_bytes());
        buf.extend_from_slice(schema_id.as_bytes());
        buf.extend_from_slice(&schema_version.to_be_bytes());
        buf.extend_from_slice(&canonical_json_bytes(payload));
        self.bytes(field, &buf)
    }

    /// UUID set (origins, refs, …) under `Proxiima.Admission.fingerprintSetOrder`.
    #[must_use]
    pub fn uuid_set(mut self, field: &str, ids: impl IntoIterator<Item = Uuid>) -> Self {
        let mut ids: Vec<Uuid> = ids.into_iter().collect();
        ids.sort_unstable();
        ids.dedup();
        self.present(field);
        self.hasher.update(&(ids.len() as u64).to_be_bytes());
        for id in ids {
            self.hasher.update(id.as_bytes());
        }
        self
    }

    #[must_use]
    pub fn absent_uuid_set(self, field: &str) -> Self {
        self.absent(field)
    }

    /// Normalized lowercase tags, sorted and deduplicated.
    #[must_use]
    pub fn tags<I, S>(mut self, tags: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        let mut tags: Vec<String> = tags
            .into_iter()
            .map(|t| t.as_ref().trim().to_ascii_lowercase())
            .filter(|t| !t.is_empty())
            .collect();
        tags.sort_unstable();
        tags.dedup();
        self.present("tags");
        self.hasher.update(&(tags.len() as u64).to_be_bytes());
        for tag in tags {
            self.hasher.update(&(tag.len() as u64).to_be_bytes());
            self.hasher.update(tag.as_bytes());
        }
        self
    }

    #[must_use]
    pub fn build(self) -> ContentFingerprint {
        ContentFingerprint(*self.hasher.finalize().as_bytes())
    }
}

/// The replay keys a keyed write is judged among
/// (`Proxiima.Authentication.systemHoldGrants` at `sharedKeys`). A context sealer's keys live
/// apart from every other writer's, the witness's and a bearer's alike: it
/// replays only an entry a context sealer wrote, and a conflict names only
/// such an entry. Every context sealer shares one key space, across boots,
/// so a retry after a restart replays; the host hands its engine's sealer
/// out to the writers it trusts with that.
///
/// The engine scopes a write's request key, receipt key and Goal request id
/// when the gate admits it, from the hold that sealed its context
/// (`crate::engine`'s write permit). A context sealer's keys are derived in
/// a BLAKE3 key-derivation context of their own, so no key another writer
/// derives from its own request can equal one. Its receipt keys and Goal
/// request ids, which storage keeps as they are, also start with
/// `SEALER_KEY_PREFIX`, which no writer's own key may: the spring of each
/// refuses it, so no other writer claims a sealer's key beforehand.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum KeySpace {
    /// Every writer but a context sealer.
    Shared,
    /// Every context sealer.
    ContextSealer,
}

/// The prefix of every Fact receipt key and Goal request id a context
/// sealer's write derives. [`IdempotencyKey::new`] and the engine's Fact
/// draft check refuse a writer's own key that starts with it.
const SEALER_KEY_PREFIX: &str = "sealer:";

impl KeySpace {
    /// Every key space, each once.
    const ALL: [Self; 2] = {
        // A new space stops this match compiling until `ALL` lists it.
        match Self::Shared {
            Self::Shared | Self::ContextSealer => {}
        }
        [Self::Shared, Self::ContextSealer]
    };

    /// The key space a stored Fact receipt key or Goal request id was
    /// written in, read from its shape: only a context sealer's derived key
    /// starts with [`SEALER_KEY_PREFIX`].
    pub(crate) fn of_stored(key: &str) -> Self {
        if key.starts_with(SEALER_KEY_PREFIX) {
            Self::ContextSealer
        } else {
            Self::Shared
        }
    }

    /// Why a writer's own `field` is refused when it has a context sealer's
    /// shape.
    pub(crate) fn reserved_reason(field: &str) -> String {
        format!(
            "{field} must not start with `{SEALER_KEY_PREFIX}`, which marks the keys a context sealer's writes derive"
        )
    }

    /// The key space of a write from a context sealed under `hold`, or from
    /// no System seal (`Proxiima.Authentication.systemHoldGrants` at `sharedKeys`).
    pub(crate) const fn of(hold: Option<crate::authz::SystemHold>) -> Self {
        match hold {
            Some(crate::authz::SystemHold::ContextSealer) => Self::ContextSealer,
            Some(crate::authz::SystemHold::Witness) | None => Self::Shared,
        }
    }

    /// A BLAKE3 hasher for a key of this space, keyed by `purpose`.
    fn hasher(self, purpose: SealerKey) -> blake3::Hasher {
        match self {
            Self::Shared => blake3::Hasher::new(),
            Self::ContextSealer => blake3::Hasher::new_derive_key(purpose.context()),
        }
    }

    /// A Fact receipt's `ingest_key` in this space.
    pub(crate) fn receipt(self, ingest_key: String) -> String {
        match self {
            Self::Shared => ingest_key,
            Self::ContextSealer => {
                let mut hasher = self.hasher(SealerKey::Receipt);
                hasher.update(ingest_key.as_bytes());
                format!(
                    "{SEALER_KEY_PREFIX}{}",
                    hex::encode(hasher.finalize().as_bytes())
                )
            }
        }
    }

    /// A Goal create's `request_id` in this space.
    pub(crate) fn goal_request(self, key: IdempotencyKey) -> IdempotencyKey {
        match self {
            Self::Shared => key,
            Self::ContextSealer => {
                let mut hasher = self.hasher(SealerKey::GoalRequest);
                hasher.update(key.as_str().as_bytes());
                IdempotencyKey(format!(
                    "{SEALER_KEY_PREFIX}{}",
                    hex::encode(hasher.finalize().as_bytes())
                ))
            }
        }
    }
}

/// A schema evolution's receipt key `receipt` for the target of a Fact
/// whose stored receipt key is `stored`, in the key space `stored` was
/// written in: a context sealer's Fact keeps a sealer key, so after the
/// evolution it still replays only for a context sealer, and it claims no
/// key a shared Fact of the same content claims
/// (`Proxiima.Authentication.systemHoldGrants` at `sharedKeys`).
#[must_use]
pub fn evolved_receipt(stored: &str, receipt: String) -> String {
    KeySpace::of_stored(stored).receipt(receipt)
}

/// What a context sealer's key is derived for. Each is a BLAKE3
/// key-derivation context of its own.
#[derive(Debug, Clone, Copy)]
enum SealerKey {
    Request,
    Fingerprint,
    Receipt,
    GoalRequest,
}

impl SealerKey {
    const fn context(self) -> &'static str {
        match self {
            Self::Request => "proxiima 2026-12-14 context sealer request key",
            Self::Fingerprint => "proxiima 2026-12-14 context sealer request fingerprint",
            Self::Receipt => "proxiima 2026-12-14 context sealer fact receipt",
            Self::GoalRequest => "proxiima 2026-12-14 context sealer goal request",
        }
    }
}

/// A keyed request: scope + key + content fingerprint, judged in its
/// writer's key space (`KeySpace`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RequestKey {
    scope: KeyScope,
    key: IdempotencyKey,
    fingerprint: ContentFingerprint,
    space: KeySpace,
}

impl RequestKey {
    #[must_use]
    pub fn new(scope: KeyScope, key: IdempotencyKey, fingerprint: ContentFingerprint) -> Self {
        Self {
            scope,
            key,
            fingerprint,
            space: KeySpace::Shared,
        }
    }

    /// This request judged in `space`.
    #[must_use]
    pub(crate) fn in_space(self, space: KeySpace) -> Self {
        Self { space, ..self }
    }

    #[must_use]
    pub fn scope(&self) -> KeyScope {
        self.scope
    }

    #[must_use]
    pub fn key(&self) -> &IdempotencyKey {
        &self.key
    }

    #[must_use]
    pub fn fingerprint(&self) -> ContentFingerprint {
        self.fingerprint
    }

    /// `ingest_keys.ingest_key` for the request-id row: `r:<hex blake3(key)>`.
    #[must_use]
    pub fn request_row_key(&self) -> String {
        let mut hasher = self.space.hasher(SealerKey::Request);
        hasher.update(self.key.as_str().as_bytes());
        let digest = hasher.finalize();
        let prefix = crate::ledger!(Proxiima.Admission.requestRowPrefix);
        format!("{prefix}{}", hex::encode(digest.as_bytes()))
    }

    /// `ingest_keys.ingest_key` for the fingerprint row:
    /// `f:<hex blake3(len‖key‖fingerprint)>`.
    #[must_use]
    pub fn fingerprint_row_key(&self) -> String {
        let key = self.key.as_str().as_bytes();
        let mut hasher = self.space.hasher(SealerKey::Fingerprint);
        hasher.update(&(key.len() as u64).to_be_bytes());
        hasher.update(key);
        hasher.update(self.fingerprint.as_bytes());
        let prefix = crate::ledger!(Proxiima.Admission.fingerprintRowPrefix);
        format!("{prefix}{}", hex::encode(hasher.finalize().as_bytes()))
    }
}

/// A schema evolution's new fingerprint for a keyed request whose
/// fingerprint encoding changed: the request `old` names keeps its key and
/// replays under the `new` fingerprint as well.
///
/// The request ledger keeps no raw arguments and no column naming who wrote
/// a row: a row records its key space only by the key it is stored under.
/// So a remap names its row in every space, and the runner adds the new row
/// beside each old one the store holds, in that row's space
/// (`Proxiima.Authentication.systemHoldGrants` at `sharedKeys`): a context
/// sealer's retry still replays only a context sealer's entry, and every
/// other writer's retry only its own.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FingerprintRemap {
    old: RequestKey,
    new: ContentFingerprint,
}

impl FingerprintRemap {
    #[must_use]
    pub fn new(old: RequestKey, new: ContentFingerprint) -> Self {
        Self { old, new }
    }

    /// `ingest_keys.source_id` of every row this remap names.
    #[must_use]
    pub fn source(&self) -> String {
        self.old.scope.ledger_source()
    }

    /// The old and the new fingerprint row of this request in each key
    /// space.
    #[must_use]
    pub fn rows(&self) -> [(String, String); 2] {
        KeySpace::ALL.map(|space| {
            let old = self.old.clone().in_space(space);
            let new = RequestKey {
                fingerprint: self.new,
                ..old.clone()
            };
            (old.fingerprint_row_key(), new.fingerprint_row_key())
        })
    }
}

/// Verdict when a keyed request may proceed or replay.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KeyVerdict<H> {
    /// No prior record: admit.
    Fresh,
    /// Prior record with equal fingerprint: return the existing handle.
    Replay(H),
}

/// A keyed request that already names another content.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeyConflict {
    pub key: String,
    pub existing: Uuid,
}

impl From<KeyConflict> for crate::StorageError {
    fn from(conflict: KeyConflict) -> Self {
        Self::IdempotencyConflict {
            request_id: conflict.key,
            existing: Some(conflict.existing),
        }
    }
}

/// The rule: no record → Fresh; equal fingerprint → Replay; other fingerprint → Conflict.
///
/// # Errors
///
/// Returns [`KeyConflict`] when a prior record exists with a different fingerprint.
pub fn judge<H: ExistingHandle>(
    stored: Option<(H, bool /* fingerprint equal */)>,
    key: &IdempotencyKey,
) -> Result<KeyVerdict<H>, KeyConflict> {
    // `Proxiima.Admission.requestVerdict`.
    match stored {
        None => Ok(KeyVerdict::Fresh),
        Some((handle, true)) => Ok(KeyVerdict::Replay(handle)),
        Some((handle, false)) => Err(KeyConflict {
            key: key.as_str().to_string(),
            existing: handle.as_existing_uuid(),
        }),
    }
}

/// Types that can name the existing handle in a conflict.
pub trait ExistingHandle {
    fn as_existing_uuid(&self) -> Uuid;
}

impl ExistingHandle for Uuid {
    fn as_existing_uuid(&self) -> Uuid {
        *self
    }
}

impl ExistingHandle for crate::MemoryId {
    fn as_existing_uuid(&self) -> Uuid {
        (*self).into_inner()
    }
}

impl ExistingHandle for crate::GoalId {
    fn as_existing_uuid(&self) -> Uuid {
        (*self).into_inner()
    }
}

/// Replay handle plus whether the named memory/goal is forgotten.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReplayHandle {
    pub id: Uuid,
    pub forgotten: bool,
}

impl ExistingHandle for ReplayHandle {
    fn as_existing_uuid(&self) -> Uuid {
        self.id
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn request_verdict_matches_ledger_vectors() {
        #[derive(serde::Deserialize)]
        struct Vector {
            #[serde(rename = "in")]
            input: [String; 1],
            out: String,
        }

        let vectors: serde_json::Value =
            serde_json::from_str(include_str!("../../tests/ledger_vectors.json")).unwrap();
        let rows: Vec<Vector> =
            serde_json::from_value(vectors["Proxiima.Admission.requestVerdict"].clone()).unwrap();
        assert_eq!(rows.len(), 3);
        let key = IdempotencyKey::new("k").unwrap();
        let id = Uuid::from_u128(7);
        for Vector {
            input: [record],
            out,
        } in rows
        {
            let stored = match record.as_str() {
                "absent" => None,
                "sameFingerprint" => Some((id, true)),
                "differentFingerprint" => Some((id, false)),
                _ => panic!("unknown request record {record}"),
            };
            let verdict = match judge(stored, &key) {
                Ok(KeyVerdict::Fresh) => "admit",
                Ok(KeyVerdict::Replay(original)) => {
                    assert_eq!(original, id);
                    "replay"
                }
                Err(conflict) => {
                    assert_eq!(conflict.key, key.as_str());
                    assert_eq!(conflict.existing, id);
                    "conflict"
                }
            };
            assert_eq!(verdict, out, "{record}");
        }
    }

    #[test]
    fn request_scope_matches_ledger_vectors() {
        #[derive(serde::Deserialize)]
        struct Vector {
            #[serde(rename = "in")]
            input: [String; 1],
            out: bool,
        }

        let vectors: serde_json::Value =
            serde_json::from_str(include_str!("../../tests/ledger_vectors.json")).unwrap();
        let rows: Vec<Vector> = serde_json::from_value(
            vectors["Proxiima.Admission.requestScopeUsesGoalAndSubject"].clone(),
        )
        .unwrap();
        assert_eq!(rows.len(), 7);
        let goal = crate::GoalHandle::new(Uuid::from_u128(1));
        let subject = crate::UserId::new(Uuid::from_u128(2));
        for Vector { input: [name], out } in rows {
            let scope = match name.as_str() {
                "note" => KeyScope::Note,
                "decision" => KeyScope::Decision,
                "utterance" => KeyScope::Utterance,
                "abstraction" => KeyScope::Abstraction,
                "perspective" => KeyScope::Perspective,
                "goalAbstraction" => KeyScope::GoalAbstraction(goal, subject),
                "goalPerspective" => KeyScope::GoalPerspective(goal, subject),
                _ => panic!("unknown request scope {name}"),
            };
            let expected = if out {
                format!(
                    "core/key/{}/{}/{}",
                    scope.as_str(),
                    goal.into_inner(),
                    subject.into_inner()
                )
            } else {
                format!("core/key/{}", scope.as_str())
            };
            assert_eq!(scope.ledger_source(), expected, "{name}");
        }
    }

    /// Known answer for the renamed request domain; the field framing stays frozen.
    #[test]
    fn the_fingerprint_encoding_does_not_move() {
        let id = Uuid::from_u128(0x0123_4567_89ab_cdef_0123_4567_89ab_cdef);
        let fingerprint = ContentFingerprint::builder(KeyScope::Perspective)
            .text("text", "  padded  ")
            .absent_text("no_text")
            .bytes("bytes", b"\x00\x01")
            .absent_bytes("no_bytes")
            .schema_payload(
                "payload",
                "schema/v1",
                3,
                &serde_json::json!({"b": 1, "a": [2]}),
            )
            .uuid_set("ids", [id, Uuid::nil(), id])
            .absent_uuid_set("no_ids")
            .tags([" B ", "a", "b", ""])
            .build();
        assert_eq!(
            fingerprint.to_hex(),
            "05845bb8ada1591840a8d4b93f57b1fc7e21aaeb1851d5b36ab065ee9149f68f"
        );
    }

    #[test]
    fn fingerprint_absent_differs_from_empty() {
        let a = ContentFingerprint::builder(KeyScope::Note)
            .text("title", "")
            .build();
        let b = ContentFingerprint::builder(KeyScope::Note)
            .absent_text("title")
            .build();
        assert_ne!(a, b);
    }

    #[test]
    fn fingerprint_tags_order_independent() {
        let a = ContentFingerprint::builder(KeyScope::Note)
            .tags(["b", "a"])
            .build();
        let b = ContentFingerprint::builder(KeyScope::Note)
            .tags(["a", "b", "a"])
            .build();
        assert_eq!(a, b);
    }

    /// A generated key passes the admission a caller's key passes, so a host
    /// that stores it and parses it back gets the same key.
    #[test]
    fn a_generated_key_is_admitted_like_a_callers() {
        assert!(IdempotencyKey::generated(&"p".repeat(IdempotencyKey::MAX_CHARS)).is_err());
        let padded = IdempotencyKey::generated("  padded").unwrap();
        assert_eq!(IdempotencyKey::new(padded.as_str()).unwrap(), padded);
        assert!(padded.as_str().starts_with("padded:"));
    }

    #[test]
    fn request_row_keys_are_stable() {
        let key = IdempotencyKey::new("stable").unwrap();
        let fp = ContentFingerprint::builder(KeyScope::Note)
            .text("title", "t")
            .text("body", "b")
            .tags(std::iter::empty::<&str>())
            .build();
        let rk = RequestKey::new(KeyScope::Note, key, fp);
        assert!(rk.request_row_key().starts_with("r:"));
        assert!(rk.fingerprint_row_key().starts_with("f:"));
        assert_eq!(rk.request_row_key(), rk.request_row_key());
    }

    /// `Proxiima.Authentication.systemHoldGrants` at `sharedKeys`: a context sealer's keys are
    /// derived apart from the shared keys, which are what they were, and
    /// fit the bounds the shared keys do.
    #[test]
    fn a_context_sealers_keys_live_apart() {
        let key = IdempotencyKey::new("k".repeat(IdempotencyKey::MAX_CHARS)).unwrap();
        let fp = ContentFingerprint::builder(KeyScope::Note)
            .text("body", "b")
            .build();
        let shared = RequestKey::new(KeyScope::Note, key.clone(), fp);
        let sealer = shared.clone().in_space(KeySpace::ContextSealer);
        assert_eq!(
            shared.request_row_key(),
            format!(
                "r:{}",
                hex::encode(blake3::hash(key.as_str().as_bytes()).as_bytes())
            )
        );
        assert_ne!(sealer.request_row_key(), shared.request_row_key());
        assert_ne!(sealer.fingerprint_row_key(), shared.fingerprint_row_key());
        assert!(sealer.request_row_key().starts_with("r:"));
        assert!(sealer.fingerprint_row_key().starts_with("f:"));

        let receipt = "receipt".to_string();
        assert_eq!(KeySpace::Shared.receipt(receipt.clone()), receipt);
        let derived = KeySpace::ContextSealer.receipt(receipt.clone());
        assert_ne!(derived, receipt);
        assert_eq!(KeySpace::of_stored(&derived), KeySpace::ContextSealer);
        assert_eq!(KeySpace::of_stored(&receipt), KeySpace::Shared);

        assert_eq!(KeySpace::Shared.goal_request(key.clone()), key);
        let goal = KeySpace::ContextSealer.goal_request(key.clone());
        assert_ne!(goal, key);
        assert!(goal.as_str().chars().count() <= IdempotencyKey::MAX_CHARS);
        assert_eq!(KeySpace::of_stored(goal.as_str()), KeySpace::ContextSealer);
    }

    /// A schema evolution claims a Fact's new receipt key in the space its
    /// stored key records.
    #[test]
    fn an_evolved_receipt_stays_in_its_key_space() {
        let receipt = "new".to_string();
        assert_eq!(evolved_receipt("old", receipt.clone()), receipt);
        let sealed = KeySpace::ContextSealer.receipt("old".into());
        assert_eq!(
            evolved_receipt(&sealed, receipt.clone()),
            KeySpace::ContextSealer.receipt(receipt)
        );
    }

    /// No writer's own key takes a context sealer's shape, so none claims a
    /// sealer's key beforehand.
    #[test]
    fn a_writers_own_key_cannot_take_a_sealers_shape() {
        let derived = KeySpace::ContextSealer.goal_request(IdempotencyKey::new("k1").unwrap());
        for raw in [derived.as_str(), "sealer:k1", "  sealer:k1"] {
            assert_eq!(
                IdempotencyKey::new(raw),
                Err(KeySpace::reserved_reason("idempotency_key")),
                "{raw}"
            );
            assert!(
                IdempotencyKey::new_bounded(raw, 120, "hint").is_err(),
                "{raw}"
            );
        }
        assert!(IdempotencyKey::new("Sealer:k1").is_ok(), "another shape");
        assert!(IdempotencyKey::new("k1:sealer:").is_ok(), "not a prefix");
    }

    /// `KeySpace::of` answers `Proxiima.Authentication.systemHoldGrants` at
    /// `sharedKeys`; a context without a System seal shares the keys.
    #[test]
    fn key_space_matches_ledger_vectors() {
        use crate::authz::SystemHold;
        #[derive(serde::Deserialize)]
        struct Vector {
            #[serde(rename = "in")]
            input: [String; 2],
            out: bool,
        }
        let vectors: serde_json::Value =
            serde_json::from_str(include_str!("../../tests/ledger_vectors.json")).unwrap();
        let rows: Vec<Vector> =
            serde_json::from_value(vectors["Proxiima.Authentication.systemHoldGrants"].clone())
                .unwrap();
        let mut replayed = 0;
        for Vector {
            input: [hold, power],
            out,
        } in rows
        {
            if power != "sharedKeys" {
                continue;
            }
            let hold = match hold.as_str() {
                "witness" => SystemHold::Witness,
                "contextSealer" => SystemHold::ContextSealer,
                other => panic!("unknown hold {other}"),
            };
            let shared = match KeySpace::of(Some(hold)) {
                KeySpace::Shared => true,
                KeySpace::ContextSealer => false,
            };
            assert_eq!(shared, out, "{hold:?}");
            replayed += 1;
        }
        assert_eq!(replayed, 2);
        assert_eq!(KeySpace::of(None), KeySpace::Shared);
    }
}
