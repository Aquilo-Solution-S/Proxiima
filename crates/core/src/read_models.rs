//! Backend-neutral read DTOs shared by engine and storage ports.

use crate::storage_ports::WriteAuthority;
use crate::{
    EntityKind, GoalId, MemoryId, OwnerId, Role, SchemaId, SchemaVersion, SidecarPayload,
    StorageError, WriterAttribution,
};

/// Persisted recall/think one-liner. Plumbing; not a kernel sort.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MemorySketch {
    /// Also says when the version was written: [`MemoryId::created_at`].
    pub id: MemoryId,
    pub owner: OwnerId,
    /// The person who wrote it, or for whom an agent did; `None` for a Goal,
    /// whose versions are written by whoever changes it.
    pub by: Option<uuid::Uuid>,
    pub kind: EntityKind,
    pub text: String,
    /// When a Fact was observed; `None` for every other kind.
    pub occurred_at: Option<time::OffsetDateTime>,
}

/// How many current memories a read set holds, by kind: one per series head
/// for the three memory kinds, one per Goal in any state. A stateful series
/// counts once however many versions it has. Serialized as the body of
/// `proxiima://memories/counts`; every kind is always present, zero when the
/// read set holds none.
#[derive(
    Debug,
    Clone,
    Copy,
    Default,
    PartialEq,
    Eq,
    serde::Serialize,
    serde::Deserialize,
    schemars::JsonSchema,
)]
pub struct MemoryCounts {
    #[serde(rename = "Fact")]
    pub fact: u64,
    #[serde(rename = "Abstraction")]
    pub abstraction: u64,
    #[serde(rename = "Perspective")]
    pub perspective: u64,
    #[serde(rename = "Goal")]
    pub goal: u64,
}

impl MemoryCounts {
    /// The count of `kind`. Exhaustive over [`EntityKind`]: a new kind is a
    /// compile error here, never a row that goes uncounted.
    pub fn slot(&mut self, kind: EntityKind) -> &mut u64 {
        match kind {
            EntityKind::Fact => &mut self.fact,
            EntityKind::Abstraction => &mut self.abstraction,
            EntityKind::Perspective => &mut self.perspective,
            EntityKind::Goal => &mut self.goal,
        }
    }
}

/// Derived Memory layer: `Abstraction` or `Perspective`.
///
/// Facts and Goals do not carry derived grounds
/// (`Proxiima.Edges.derivedMemoryKind`), so surfaces scoped to derived memories
/// accept only this closed pair.
#[derive(
    Debug,
    Clone,
    Copy,
    PartialEq,
    Eq,
    Hash,
    serde::Serialize,
    serde::Deserialize,
    schemars::JsonSchema,
)]
pub enum DerivedMemoryKind {
    Abstraction,
    Perspective,
}

impl DerivedMemoryKind {
    /// Narrow an [`EntityKind`] to a derived Memory kind, or `None` for Fact or Goal.
    #[must_use]
    pub const fn of(kind: EntityKind) -> Option<Self> {
        // `Proxiima.Edges.derivedMemoryKind`.
        match kind {
            EntityKind::Abstraction => Some(Self::Abstraction),
            EntityKind::Perspective => Some(Self::Perspective),
            EntityKind::Fact | EntityKind::Goal => None,
        }
    }

    /// Narrow a [`crate::MemoryKind`] to a derived Memory kind, or `None` for Fact.
    #[must_use]
    pub const fn of_memory_kind(kind: crate::MemoryKind) -> Option<Self> {
        match kind {
            crate::MemoryKind::Abstraction => Some(Self::Abstraction),
            crate::MemoryKind::Perspective => Some(Self::Perspective),
            crate::MemoryKind::Fact => None,
        }
    }

    #[must_use]
    pub const fn memory_kind(self) -> crate::MemoryKind {
        match self {
            Self::Abstraction => crate::MemoryKind::Abstraction,
            Self::Perspective => crate::MemoryKind::Perspective,
        }
    }

    #[must_use]
    pub const fn entity_kind(self) -> EntityKind {
        self.memory_kind().entity_kind()
    }

    #[must_use]
    pub const fn as_str(self) -> &'static str {
        self.entity_kind().as_str()
    }
}

#[derive(Debug, Clone, Copy, serde::Deserialize, schemars::JsonSchema)]
#[serde(rename = "RetractedGroundsCounts", deny_unknown_fields)]
struct RawRetractedGroundsCounts {
    forgotten: u32,
    erased: u32,
}

/// Non-empty count of direct grounds that are forgotten or hard-erased for a
/// read memory.
///
/// An all-zero count cannot be constructed or deserialized; when a memory has
/// no retracted direct grounds, callers carry `None` and omit the field on the
/// wire.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize, schemars::JsonSchema,
)]
#[serde(try_from = "RawRetractedGroundsCounts")]
#[schemars(with = "RawRetractedGroundsCounts")]
pub struct RetractedGroundsCounts {
    forgotten: u32,
    erased: u32,
}

impl TryFrom<RawRetractedGroundsCounts> for RetractedGroundsCounts {
    type Error = &'static str;

    fn try_from(raw: RawRetractedGroundsCounts) -> Result<Self, Self::Error> {
        Self::new(raw.forgotten, raw.erased)
            .ok_or("retracted_grounds must report at least one forgotten or erased ground")
    }
}

impl RetractedGroundsCounts {
    /// Construct when at least one ground is forgotten or erased; `None` when
    /// both are zero.
    #[must_use]
    pub const fn new(forgotten: u32, erased: u32) -> Option<Self> {
        if forgotten == 0 && erased == 0 {
            None
        } else {
            Some(Self { forgotten, erased })
        }
    }

    #[must_use]
    pub const fn forgotten(self) -> u32 {
        self.forgotten
    }

    #[must_use]
    pub const fn erased(self) -> u32 {
        self.erased
    }
}

/// How a derived schema declares its direct grounds for retracted-grounds
/// inspection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GroundingProvenance {
    /// Grounded through `memory.origins` and external `origin` pins.
    OriginEdges,
    /// Grounded through declared payload reference fields (a subset of
    /// `memory.refs`) and external `reference` pins.
    PayloadOnly {
        subject_columns: &'static [&'static str],
    },
    /// Declares no direct grounds (`Provenance::None`).
    None,
}

/// Registry provenance classification for one derived Memory schema.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GroundingSchemaSpec {
    pub kind: DerivedMemoryKind,
    pub schema_id: SchemaId,
    pub provenance: GroundingProvenance,
}

/// Direct-ground retraction summary for one live derived Memory version.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RetractedGroundsSummary {
    /// Total distinct direct grounds (local origins or declared subjects, plus
    /// other-store grounds of the matching kind).
    pub grounds: u32,
    /// Exact version UUIDs of readable direct grounds that are forgotten,
    /// newest first.
    pub forgotten: Vec<MemoryId>,
    /// Count of direct grounds witnessed as hard-erased (identities withheld).
    pub erased: u32,
}

impl RetractedGroundsSummary {
    /// Non-empty count badge for memory reads, or `None` when no ground is
    /// retracted.
    #[must_use]
    pub fn counts(&self) -> Option<RetractedGroundsCounts> {
        let forgotten = u32::try_from(self.forgotten.len()).unwrap_or(u32::MAX);
        RetractedGroundsCounts::new(forgotten, self.erased)
    }
}

/// One live head derived Memory with at least one forgotten or erased direct
/// ground.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RetractedGroundsEntry {
    pub memory_id: MemoryId,
    pub series: crate::SeriesHandle,
    pub owner: OwnerId,
    pub kind: DerivedMemoryKind,
    pub schema_id: SchemaId,
    pub title: Option<String>,
    pub snippet: String,
    pub created_at: time::OffsetDateTime,
    pub summary: RetractedGroundsSummary,
}

/// Validated page ceiling of a paged listing, always within
/// `1..=maxPageLimit` (`Proxiima.Query.maxPageLimit`).
///
/// Constructed once at the boundary so inner engine and storage paths cannot
/// receive a zero or unbounded page size.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct PageLimit(std::num::NonZeroU32);

impl PageLimit {
    /// Maximum page size (`Proxiima.Query.maxPageLimit`).
    pub const MAX: u32 = crate::ledger!(Proxiima.Query.maxPageLimit);
    /// Default page size (`Proxiima.Query.defaultPageLimit`).
    pub const DEFAULT: Self = Self(
        std::num::NonZeroU32::new(crate::ledger!(Proxiima.Query.defaultPageLimit))
            .expect("defaultPageLimit is nonzero"),
    );

    /// Construct a page limit, clamping values above [`Self::MAX`] and refusing `0`.
    #[must_use]
    pub const fn clamped(value: u32) -> Option<Self> {
        let bounded = if value > Self::MAX { Self::MAX } else { value };
        match std::num::NonZeroU32::new(bounded) {
            Some(nonzero) => Some(Self(nonzero)),
            None => None,
        }
    }

    #[must_use]
    pub const fn get(self) -> u32 {
        self.0.get()
    }
}

/// Derive the [`GroundingSchemaSpec`] table from a frozen registry's declared
/// contracts. Shared by the engine and storage tests so provenance
/// classification has a single source of truth.
#[must_use]
pub fn grounding_schema_specs(registry: &crate::SpiiceRegistryFrozen) -> Vec<GroundingSchemaSpec> {
    let mut specs = Vec::new();
    for contract in registry.contracts() {
        for schema in contract.schemas {
            let kind = match schema.kind {
                crate::verbs::schema::PayloadKind::Abstraction => DerivedMemoryKind::Abstraction,
                crate::verbs::schema::PayloadKind::Perspective => DerivedMemoryKind::Perspective,
                crate::verbs::schema::PayloadKind::Fact
                | crate::verbs::schema::PayloadKind::Goal
                | crate::verbs::schema::PayloadKind::CitedObject => continue,
            };
            let schema_id = schema.id.schema_id();
            if specs.iter().any(|existing: &GroundingSchemaSpec| {
                existing.kind == kind && existing.schema_id == schema_id
            }) {
                continue;
            }
            let provenance = match schema.provenance {
                crate::spiice::Provenance::OriginEdges => GroundingProvenance::OriginEdges,
                crate::spiice::Provenance::PayloadOnly { subject_columns } => {
                    GroundingProvenance::PayloadOnly { subject_columns }
                }
                crate::spiice::Provenance::None => GroundingProvenance::None,
            };
            specs.push(GroundingSchemaSpec {
                kind,
                schema_id,
                provenance,
            });
        }
    }
    specs
}

/// Storage request for paging live head derived Memories whose direct grounds
/// include at least one readable forgotten or witnessed erased Memory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RetractedGroundsRequest {
    /// Narrow listed heads to this space's owner; `None` lists across every
    /// readable space.
    pub target_owner: Option<OwnerId>,
    /// Narrow listed heads to one derived layer; `None` includes both
    /// Abstractions and Perspectives.
    pub kind: Option<DerivedMemoryKind>,
    /// Validated page ceiling in `1..=maxPageLimit`.
    pub limit: PageLimit,
    /// Exclusive keyset resume point: heads strictly older than this `t`.
    pub after: Option<MemoryId>,
}

/// One newest-first page of live head derived Memories with retracted direct
/// grounds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RetractedGroundsPage {
    pub memories: Vec<RetractedGroundsEntry>,
    /// Keyset resume point when more entries follow; `None` on the last page.
    pub next_cursor: Option<MemoryId>,
}

/// What the engine admits a caller to restore, before a stored role is read
/// (`Proxiima.ForgetRestore.namedAfterForget`). Only [`crate::Engine::forgotten`]
/// makes one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Restorable(pub(crate) Vec<AdmittedRestore>);

/// The memories of `space` up to a kind, or its Goals.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct AdmittedRestore {
    pub(crate) space: OwnerId,
    pub(crate) authority: WriteAuthority,
    pub(crate) held_through_membership: bool,
}

impl Restorable {
    /// The spaces where a restore would commit, and on what authority. `current` is
    /// the caller's sealed role on a space met with the one stored now. It is asked
    /// where the role is held through membership
    /// (`Proxiima.OwnerAuthority.recheckedAtCommit`).
    pub fn given_by(
        &self,
        current: impl Fn(OwnerId) -> Option<Role>,
    ) -> Vec<(OwnerId, WriteAuthority)> {
        let restores = self.0.iter().filter(|restore| {
            !restore.held_through_membership
                || current(restore.space).is_some_and(|role| restore.authority.given_by(role))
        });
        restores
            .map(|restore| (restore.space, restore.authority))
            .collect()
    }
}

/// Where a page of forgotten entries ends: entries forgotten earlier follow, and
/// of those forgotten at once the ones with a smaller id.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ForgottenPosition {
    #[serde(with = "time::serde::rfc3339")]
    pub forgotten_at: time::OffsetDateTime,
    pub id: uuid::Uuid,
}

/// One forgotten memory version or Goal, as the listing for its restore names
/// it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ForgottenEntry {
    /// The memory's version, or a Goal's series: what a restore takes.
    pub id: uuid::Uuid,
    pub owner: OwnerId,
    pub kind: EntityKind,
    /// The title a read shows of it while it is live.
    pub title: Option<String>,
    pub forgotten_at: time::OffsetDateTime,
}

/// The entries forgotten last, at most the limit asked for.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ForgottenPage {
    pub entries: Vec<ForgottenEntry>,
    /// Where the next page starts; `None` on the last one.
    pub next: Option<ForgottenPosition>,
}

/// The most earlier versions [`MemorySnapshot::earlier`] names.
pub const EARLIER_VERSIONS_MAX: u32 = crate::ledger!(Proxiima.Query.earlierVersionsMax);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MemorySnapshot {
    pub memory_id: MemoryId,
    /// The series this version belongs to; the same on every version of it.
    pub series: crate::SeriesHandle,
    /// The live versions of the series before this one that the caller reads,
    /// newest first and at most [`EARLIER_VERSIONS_MAX`]. Empty on a memory of
    /// another store.
    pub earlier: Vec<MemoryId>,
    pub kind: EntityKind,
    pub schema_id: SchemaId,
    pub schema_version: SchemaVersion,
    pub owner: OwnerId,
    pub writer: WriterAttribution,
    /// When this version was written: the `created_at` a search hit reports,
    /// on every kind.
    pub created_at: time::OffsetDateTime,
    /// When the observation occurred (`memory.occurred_at`): `Some` for
    /// every Fact, `None` for an Abstraction or Perspective.
    pub occurred_at: Option<time::OffsetDateTime>,
    /// The display body, derived by [`MemorySchemaSpec::display_body`]: the
    /// same value a search hit reports as `body`.
    pub text: Option<String>,
    /// The display tags, derived by [`MemorySchemaSpec::display_tags`]: the
    /// same value a search hit reports as `tags`.
    pub tags: Vec<String>,
    pub payload: Option<SidecarPayload>,
    /// Exact Goal versions that guided this Perspective version. Hidden
    /// targets are omitted by the owner-scoped read projection.
    pub guided_by: Vec<crate::GoalId>,
}

#[derive(Debug, Clone)]
pub struct MemorySchemaSpec {
    pub kind: EntityKind,
    pub schema_id: SchemaId,
    pub schema_version: SchemaVersion,
    pub sidecar_table: Option<String>,
    /// Payload field a memory of this schema displays as its body: the first
    /// declared `Text` search field that is not `title`. `None` when the
    /// schema declares no search projection.
    pub body_field: Option<String>,
    /// Payload field a memory of this schema displays as its tags. The
    /// declaration is shared by search and structured enumeration; it may be
    /// present even when the schema has no lexical search projection.
    pub tag_field: Option<String>,
}

impl MemorySchemaSpec {
    /// A spec with no declared SQL display fields. See [`Self::with_display_fields`].
    #[must_use]
    pub const fn new(
        kind: EntityKind,
        schema_id: SchemaId,
        schema_version: SchemaVersion,
        sidecar_table: Option<String>,
    ) -> Self {
        Self {
            kind,
            schema_id,
            schema_version,
            sidecar_table,
            body_field: None,
            tag_field: None,
        }
    }

    /// Set the display fields from a schema's search declaration.
    #[must_use]
    pub fn with_display_fields(
        mut self,
        body_field: Option<String>,
        tag_field: Option<String>,
    ) -> Self {
        self.body_field = body_field;
        self.tag_field = tag_field;
        self
    }

    /// The schema-owned typed body, shared by search hits and by-id reads,
    /// or text the read path already holds, such as a sketch.
    #[must_use]
    pub fn display_body(
        &self,
        payload: Option<&SidecarPayload>,
        fallback: Option<&str>,
    ) -> Option<String> {
        // `Proxiima.Payloads.displaySources`.
        payload
            .and_then(|payload| payload.display().body)
            .or_else(|| fallback.map(ToOwned::to_owned))
    }

    /// The schema-owned typed tags, shared by search hits and by-id reads.
    /// SQL filter columns remain schema metadata; display never probes them.
    #[must_use]
    pub fn display_tags(&self, payload: Option<&SidecarPayload>) -> Vec<String> {
        payload
            .map(|payload| payload.display().tags)
            .unwrap_or_default()
    }
}

/// Resolve the single registered declaration for a persisted Memory selector.
///
/// Memory rows store `(kind, schema_id)` but no version. A missing or
/// ambiguous declaration is a registry/storage invariant failure, never a
/// reason to invent a version or omit a visible row.
///
/// # Errors
///
/// Returns [`StorageError::ConstraintViolation`] when zero or multiple
/// declarations match the stored selector.
pub fn resolve_memory_schema<'a>(
    specs: &'a [MemorySchemaSpec],
    kind: EntityKind,
    schema_id: &SchemaId,
) -> Result<&'a MemorySchemaSpec, StorageError> {
    let mut matches = specs
        .iter()
        .filter(|spec| spec.kind == kind && spec.schema_id == *schema_id);
    let Some(first) = matches.next() else {
        return Err(StorageError::ConstraintViolation(format!(
            "no registered Memory schema for {kind:?} {}",
            schema_id.as_str()
        )));
    };
    if matches.next().is_some() {
        return Err(StorageError::ConstraintViolation(format!(
            "ambiguous registered Memory schema for {kind:?} {}",
            schema_id.as_str()
        )));
    }
    Ok(first)
}

/// Triage-level summary of one active Goal. Detail is reachable through
/// the Goal read/query surface.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActiveGoalSummary {
    pub goal_id: GoalId,
    pub writer: WriterAttribution,
    pub goal_activated_memory_id: Option<MemoryId>,
    pub title: String,
}

#[cfg(test)]
mod tests {
    use super::{
        DerivedMemoryKind, MemoryCounts, MemorySchemaSpec, PageLimit, RetractedGroundsCounts,
        resolve_memory_schema,
    };
    use crate::{EntityKind, SchemaId, SchemaVersion, StorageError};

    #[test]
    fn retracted_grounds_counts_refuses_all_zero_in_rust_and_on_the_wire() {
        assert_eq!(RetractedGroundsCounts::new(0, 0), None);
        assert!(
            serde_json::from_value::<RetractedGroundsCounts>(serde_json::json!({
                "forgotten": 0,
                "erased": 0
            }))
            .is_err()
        );
        for (forgotten, erased) in [(1, 0), (0, 2), (3, 4)] {
            let counts = RetractedGroundsCounts::new(forgotten, erased).expect("non-empty");
            assert_eq!(counts.forgotten(), forgotten);
            assert_eq!(counts.erased(), erased);
            let wire = serde_json::to_value(counts).expect("serializes");
            assert_eq!(
                wire,
                serde_json::json!({"forgotten": forgotten, "erased": erased})
            );
            let back: RetractedGroundsCounts = serde_json::from_value(wire).expect("deserializes");
            assert_eq!(back, counts);
        }
        assert_eq!(DerivedMemoryKind::of(EntityKind::Fact), None);
        assert_eq!(DerivedMemoryKind::of(EntityKind::Goal), None);
        assert_eq!(
            DerivedMemoryKind::of(EntityKind::Abstraction),
            Some(DerivedMemoryKind::Abstraction)
        );
        assert_eq!(
            DerivedMemoryKind::of(EntityKind::Perspective),
            Some(DerivedMemoryKind::Perspective)
        );
    }

    /// The wire keys are `EntityKind::as_str`, every one is present when
    /// zero, and `slot` reaches the field the key names.
    #[test]
    fn memory_counts_serialize_every_kind_under_its_entity_kind_name() {
        let zero = serde_json::to_value(MemoryCounts::default()).expect("serializes");
        assert_eq!(
            zero,
            serde_json::json!({"Fact": 0, "Abstraction": 0, "Perspective": 0, "Goal": 0})
        );
        for (kind, amount) in [
            (EntityKind::Fact, 1_u64),
            (EntityKind::Abstraction, 2),
            (EntityKind::Perspective, 3),
            (EntityKind::Goal, 4),
        ] {
            let mut counts = MemoryCounts::default();
            *counts.slot(kind) += amount;
            let wire = serde_json::to_value(counts).expect("serializes");
            for (key, value) in wire.as_object().expect("an object") {
                let expected = if key == kind.as_str() { amount } else { 0 };
                assert_eq!(value, expected, "{key} after counting a {kind:?}");
            }
        }
    }

    /// A payload whose filterable tags live in `labels`, next to an
    /// unrelated `tags` field, and whose body field is `claim`.
    #[derive(Debug, serde::Serialize, serde::Deserialize)]
    struct LabelledFact {
        #[serde(rename = "wire_claim")]
        claim: String,
        body: String,
        #[serde(rename = "wire_labels")]
        labels: Vec<String>,
        tags: Vec<String>,
    }

    impl crate::FactPayload for LabelledFact {
        const SCHEMA_ID: &'static str = "test/labelled-fact";
        const SCHEMA_VERSION: u32 = 1;

        fn receipt_key(&self) -> Vec<u8> {
            let mut key = crate::PayloadKeyBuilder::new(Self::SCHEMA_ID, Self::SCHEMA_VERSION);
            key.field_str("claim", &self.claim);
            key.finish()
        }

        fn render(&self) -> String {
            self.claim.clone()
        }
    }

    impl crate::PayloadProjection for LabelledFact {
        const KEY_FIELDS: &'static [crate::KeyField<Self>] = &[];

        fn display(&self) -> crate::PayloadDisplay {
            crate::PayloadDisplay {
                body: Some(self.claim.clone()),
                tags: self.labels.clone(),
                ..crate::PayloadDisplay::default()
            }
        }

        fn durable(&self) -> Result<crate::DurablePayload, String> {
            let mut fields = crate::DurablePayloadBuilder::new();
            fields
                .field("claim", &self.claim)?
                .field("body", &self.body)?
                .field("labels", &self.labels)?
                .field("tags", &self.tags)?;
            Ok(fields.finish())
        }
    }

    #[derive(Debug, serde::Serialize, serde::Deserialize)]
    struct LegacyFact {
        body: String,
        tags: Vec<String>,
    }

    impl crate::FactPayload for LegacyFact {
        const SCHEMA_ID: &'static str = "test/legacy-fact";
        const SCHEMA_VERSION: u32 = 1;
        fn receipt_key(&self) -> Vec<u8> {
            Vec::new()
        }
        fn render(&self) -> String {
            self.body.clone()
        }
    }

    impl crate::PayloadProjection for LegacyFact {
        const KEY_FIELDS: &'static [crate::KeyField<Self>] = &[];
        fn display(&self) -> crate::PayloadDisplay {
            crate::PayloadDisplay {
                body: Some(self.body.clone()),
                tags: self.tags.clone(),
                ..crate::PayloadDisplay::default()
            }
        }
        fn durable(&self) -> Result<crate::DurablePayload, String> {
            let mut fields = crate::DurablePayloadBuilder::new();
            fields
                .field("body", &self.body)?
                .field("tags", &self.tags)?;
            Ok(fields.finish())
        }
    }

    fn labelled() -> crate::SidecarPayload {
        crate::SidecarPayload::fact(LabelledFact {
            claim: "the claim".into(),
            body: "legacy body".into(),
            labels: vec!["x".into()],
            tags: vec!["not-filterable".into()],
        })
    }

    fn legacy() -> crate::SidecarPayload {
        crate::SidecarPayload::fact(LegacyFact {
            body: "legacy body".into(),
            tags: vec!["legacy".into()],
        })
    }

    #[test]
    fn display_reads_typed_fields_independently_of_protocol_names() {
        let declared = spec(EntityKind::Fact, "test/labelled-fact", 1)
            .with_display_fields(Some("claim".into()), Some("labels".into()));
        let payload = labelled();

        assert_eq!(declared.display_tags(Some(&payload)), vec!["x".to_owned()]);
        assert_eq!(
            declared.display_body(Some(&payload), Some("sketch")),
            Some("the claim".to_owned())
        );
    }

    #[test]
    fn display_without_sql_field_metadata_uses_the_typed_projection() {
        let undeclared = spec(EntityKind::Fact, "test/legacy-fact", 1);
        let payload = legacy();

        assert_eq!(
            undeclared.display_tags(Some(&payload)),
            vec!["legacy".to_owned()],
            "no SQL tag_column: typed tags still display"
        );
        assert_eq!(
            undeclared.display_body(Some(&payload), Some("sketch")),
            Some("legacy body".to_owned())
        );
        assert_eq!(
            undeclared.display_body(None, Some("sketch")),
            Some("sketch".to_owned()),
            "no payload text: the read path's own text"
        );
        assert!(undeclared.display_tags(None).is_empty());
    }

    fn spec(kind: EntityKind, id: &str, version: u32) -> MemorySchemaSpec {
        MemorySchemaSpec::new(
            kind,
            SchemaId::new(id.to_owned()),
            SchemaVersion::new(version),
            None,
        )
    }

    #[test]
    fn resolver_requires_exactly_one_selector() {
        let id = SchemaId::new("test/book".to_owned());
        assert!(matches!(
            resolve_memory_schema(&[], EntityKind::Fact, &id),
            Err(StorageError::ConstraintViolation(_))
        ));
        let one = [spec(EntityKind::Fact, "test/book", 2)];
        assert_eq!(
            resolve_memory_schema(&one, EntityKind::Fact, &id)
                .expect("one declaration")
                .schema_version,
            SchemaVersion::new(2)
        );
        let ambiguous = [
            spec(EntityKind::Fact, "test/book", 1),
            spec(EntityKind::Fact, "test/book", 2),
        ];
        assert!(matches!(
            resolve_memory_schema(&ambiguous, EntityKind::Fact, &id),
            Err(StorageError::ConstraintViolation(_))
        ));
    }

    #[test]
    fn resolver_allows_same_id_across_memory_layers() {
        let id = SchemaId::new("test/book".to_owned());
        let specs = [
            spec(EntityKind::Fact, "test/book", 1),
            spec(EntityKind::Abstraction, "test/book", 2),
        ];
        assert_eq!(
            resolve_memory_schema(&specs, EntityKind::Fact, &id)
                .expect("Fact declaration")
                .schema_version,
            SchemaVersion::new(1)
        );
        assert_eq!(
            resolve_memory_schema(&specs, EntityKind::Abstraction, &id)
                .expect("Abstraction declaration")
                .schema_version,
            SchemaVersion::new(2)
        );
    }

    #[test]
    fn retracted_grounds_limit_refuses_zero_and_clamps_above_max() {
        assert_eq!(PageLimit::clamped(0), None);
        assert_eq!(PageLimit::clamped(1).map(PageLimit::get), Some(1));
        assert_eq!(
            PageLimit::clamped(PageLimit::MAX + 50).map(PageLimit::get),
            Some(PageLimit::MAX)
        );
    }
}
