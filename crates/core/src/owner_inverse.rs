//! Owner erase API — abandonment-only hard deletion.
//!
//! Public callers can build [`OwnerEraseRequest`] and inspect
//! [`OwnerEraseOutcome`]. They cannot supply `operation_id`, requester/
//! auth-path audit identity, or deletion witnesses.
//!
//! `Engine` mints a fresh `operation_id = Uuid::now_v7()` for every erase
//! attempt, derives requester/auth path/request time from [`crate::AuthzContext`],
//! creates [`EraseAuthorization`], and `PG` rechecks abandonment in the
//! delete transaction.

use std::collections::BTreeMap;

mod files;
mod import;

pub(crate) use files::FilePlacements;
pub use files::{
    ArchiveEntry, ArchiveFileDigest, ArchiveFileError, ArchiveFiles, ArchiveImportError,
    ImportFile, ImportLease, ImportObjectStore, NOT_CARRIED_COLUMN, NOT_CARRIED_REASON_MAX_BYTES,
    NotCarriedReason, NotCarriedReasonError, PlacedObjects,
};
pub(crate) use import::StagedOwnerImport;
pub use import::{
    EDGES_COUNT_KEY, ImportAuthorization, OwnerExportStream, OwnerImport, OwnerImportError,
    OwnerImportOutcome, OwnerImportReceipt, OwnerImportRefusal, RowRefusal, SERIES_HANDLE_COLUMN,
    StagedSurface, series_column,
};

use crate::spiice::{
    CounterRule, EraseLeg, EraseRule, ExportRule, ForgetLeg, HostStateEraseDisposition, KeyShape,
    SchemaRef, Surface, TransferLeg, TransferRule,
};
use crate::storage_ports::StateSurfaceName;
use crate::{AuthProvenance, GroupId, OwnerId, SourceId, UserId};

/// Every relation an owner-scoped erase or export has to answer for, read
/// off the frozen spiice contracts.
///
/// What a surface's inverse is, `Surface::erase` says; what it is keyed on,
/// `Surface::key` says; which counter it feeds, `Surface::counter` says. The
/// lanes read those rather than a parallel name list written to agree with
/// them.
///
/// The set is deduplicated by table: two schemas may share one sidecar, and
/// a table appears in the sweep once.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct OwnerSurfaces {
    surfaces: Vec<Surface>,
    state_tables: Vec<&'static str>,
    legs: BTreeMap<&'static str, EraseLeg>,
    transfer_legs: BTreeMap<&'static str, TransferLeg>,
    forget_legs: BTreeMap<&'static str, ForgetLeg>,
    /// The `why` of every schema whose contract declares
    /// [`TransferRule::NotTransferable`], keyed by the rendered schema id.
    /// The engine and the storage transfer both ask it, so a Spiice's
    /// declaration is refused where its `enforced_by` says.
    untransferable_schemas: BTreeMap<String, &'static str>,
    /// Every schema the registry declares, by rendered id: the schemas an
    /// import may take memories of.
    schemas: std::collections::BTreeSet<String>,
    host_lifecycle: Vec<HostStateLifecycleSurface>,
}

/// Frozen policy for one table handled by the registered host lifecycle
/// callback. This is derived from the same `Surface` declaration as the
/// generic erase/export paths.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HostStateLifecycleSurface {
    pub table: StateSurfaceName,
    pub whole_owner_erase: HostStateEraseDisposition,
    pub source_erase: HostStateEraseDisposition,
    pub exact_fact_erase: HostStateEraseDisposition,
    pub owner_export: ExportRule,
    pub counter: CounterRule,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum OwnerSurfacesError {
    #[error("host lifecycle table {table} is declared more than once")]
    DuplicateHostLifecycleTable { table: &'static str },
    #[error("host lifecycle table {table} also has a generic inverse declaration")]
    HostLifecycleOverlapsGenericTable { table: &'static str },
    #[error("host lifecycle table {table} is not declared in contract state_surfaces")]
    HostLifecycleOutsideStateSurfaces { table: &'static str },
}

/// A contract-declared `MemoryT` detail relation whose rows are removed by the
/// parent sidecar's `ON DELETE CASCADE`. A forget keeps these rows with the
/// forgotten memory and owner erase removes them through the cascade;
/// keeping the schema identity here prevents a detail table shared by two
/// payload schemas from being attributed to the wrong memory schema.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct CascadedDetail {
    pub schema: SchemaRef,
    pub table: &'static str,
    pub key_column: &'static str,
}

/// The host-lifecycle surfaces of a set under construction: each recorded
/// surface is lifecycle or generic, and a table may not be both.
#[derive(Default)]
struct HostLifecycleLedger {
    host: BTreeMap<&'static str, HostStateLifecycleSurface>,
    generic: std::collections::BTreeSet<&'static str>,
}

impl HostLifecycleLedger {
    fn record(&mut self, surface: &Surface) -> Result<(), OwnerSurfacesError> {
        let crate::spiice::EraseRule::HostState {
            whole_owner,
            source,
            exact_fact,
        } = surface.erase
        else {
            self.generic.insert(surface.table);
            return Ok(());
        };
        let declared = HostStateLifecycleSurface {
            table: StateSurfaceName::new(surface.table),
            whole_owner_erase: whole_owner,
            source_erase: source,
            exact_fact_erase: exact_fact,
            owner_export: surface.export,
            counter: surface.counter,
        };
        if self.host.insert(surface.table, declared).is_some() {
            return Err(OwnerSurfacesError::DuplicateHostLifecycleTable {
                table: surface.table,
            });
        }
        Ok(())
    }

    /// The lifecycle surfaces by table, unless one table is also generic.
    fn finish(self) -> Result<Vec<HostStateLifecycleSurface>, OwnerSurfacesError> {
        if let Some(table) = self
            .host
            .keys()
            .find(|table| self.generic.contains(**table))
        {
            return Err(OwnerSurfacesError::HostLifecycleOverlapsGenericTable { table });
        }
        Ok(self.host.into_values().collect())
    }
}

impl OwnerSurfaces {
    /// Read every spiice's declared surfaces off one frozen registry.
    ///
    /// The engine calls this; so should anything else that needs the set,
    /// because legs assembled by hand are legs that can disagree.
    ///
    /// Each surface's [`EraseLeg`] is resolved HERE, where the surface and
    /// the spiice that declared it are both in scope, because a bespoke leg
    /// is a per-spiice declaration and the flattened set has no spiice left
    /// in it. The erase then reads the answer instead of re-deriving one.
    ///
    /// # Panics
    ///
    /// Panics if a host lifecycle table is duplicated, overlaps a generic
    /// inverse surface, or is absent from the declaring contract's
    /// `state_surfaces`. Boot paths should use [`Self::try_for_registry`].
    #[must_use]
    pub fn for_registry(registry: &crate::SpiiceRegistryFrozen) -> Self {
        Self::try_for_registry(registry)
            .expect("frozen registry must have unique host lifecycle table declarations")
    }

    /// Fallible form used during storage boot, before the registry is exposed
    /// to any owner erase/export route.
    ///
    /// # Errors
    ///
    /// Returns [`OwnerSurfacesError`] for duplicate lifecycle declarations,
    /// lifecycle/generic overlap, or a lifecycle surface not present in its
    /// contract's `state_surfaces`.
    pub fn try_for_registry(
        registry: &crate::SpiiceRegistryFrozen,
    ) -> Result<Self, OwnerSurfacesError> {
        let mut surfaces = Vec::new();
        let mut legs = BTreeMap::new();
        let mut transfer_legs = BTreeMap::new();
        let mut forget_legs = BTreeMap::new();
        let mut ledger = HostLifecycleLedger::default();
        let mut state_tables = std::collections::BTreeSet::new();
        let mut untransferable_schemas = BTreeMap::new();
        let mut schemas = std::collections::BTreeSet::new();
        for contract in registry.contracts() {
            for schema in contract.schemas {
                schemas.insert(schema.id.render());
                if let TransferRule::NotTransferable { why, .. } = schema.transfer {
                    untransferable_schemas.insert(schema.id.render(), why);
                }
            }
            for surface in contract.state_surfaces {
                state_tables.insert(surface.table);
            }
            for surface in contract.all_surfaces() {
                if matches!(surface.erase, crate::spiice::EraseRule::HostState { .. })
                    && !contract
                        .state_surfaces
                        .iter()
                        .any(|declared| declared.table == surface.table)
                {
                    return Err(OwnerSurfacesError::HostLifecycleOutsideStateSurfaces {
                        table: surface.table,
                    });
                }
                ledger.record(&surface)?;
                legs.insert(surface.table, contract.erase_leg(&surface));
                transfer_legs.insert(surface.table, contract.transfer_leg(&surface));
                forget_legs.insert(surface.table, ForgetLeg::derive(&surface));
                surfaces.push(surface);
            }
        }
        let host_lifecycle = ledger.finish()?;
        surfaces.sort_by_key(|surface| surface.table);
        Ok(Self {
            surfaces,
            state_tables: state_tables.into_iter().collect(),
            legs,
            transfer_legs,
            forget_legs,
            untransferable_schemas,
            schemas,
            host_lifecycle,
        })
    }

    /// Build a set from surfaces given directly, with no bespoke legs.
    ///
    /// The seam a test uses to exercise a shape core declares no instance of
    /// — blob-keyed citation sidecars, or a second `RetainAtSource` table —
    /// without registering a whole spiice. Production reaches for
    /// [`Self::for_registry`]. Every surface here classifies against an
    /// EMPTY bespoke list, which is the honest answer: a surface no contract
    /// declares has no spiice to have exempted it.
    ///
    /// # Panics
    ///
    /// Panics if host lifecycle declarations are duplicated or share a table
    /// with a generic inverse surface.
    #[must_use]
    pub fn from_surfaces(surfaces: Vec<Surface>) -> Self {
        Self::try_from_surfaces(surfaces)
            .expect("test surfaces must have unique host lifecycle table declarations")
    }

    /// Fallible declaration-only constructor used by storage tests and
    /// explicit registry-independent fixtures. Duplicate lifecycle tables
    /// are rejected before ordinary surface deduplication.
    ///
    /// # Errors
    ///
    /// Returns [`OwnerSurfacesError`] for duplicate lifecycle declarations
    /// or lifecycle/generic overlap.
    pub fn try_from_surfaces(mut surfaces: Vec<Surface>) -> Result<Self, OwnerSurfacesError> {
        let mut ledger = HostLifecycleLedger::default();
        for surface in &surfaces {
            ledger.record(surface)?;
        }
        let host_lifecycle = ledger.finish()?;
        surfaces.sort_by_key(|surface| surface.table);
        surfaces.dedup_by_key(|surface| surface.table);
        let legs = surfaces
            .iter()
            .map(|surface| (surface.table, EraseLeg::derive(surface, &[])))
            .collect();
        let transfer_legs = surfaces
            .iter()
            .map(|surface| (surface.table, TransferLeg::derive(surface, &[])))
            .collect();
        let forget_legs = surfaces
            .iter()
            .map(|surface| (surface.table, ForgetLeg::derive(surface)))
            .collect();
        Ok(Self {
            surfaces,
            state_tables: Vec::new(),
            legs,
            transfer_legs,
            forget_legs,
            untransferable_schemas: BTreeMap::new(),
            schemas: std::collections::BTreeSet::new(),
            host_lifecycle,
        })
    }

    /// Every declared surface, ordered by table name.
    #[must_use]
    pub fn surfaces(&self) -> &[Surface] {
        &self.surfaces
    }

    /// The surface declaring `table`, or `None` when no contract does.
    #[must_use]
    pub fn surface(&self, table: &str) -> Option<Surface> {
        self.surfaces
            .binary_search_by_key(&table, |surface| surface.table)
            .ok()
            .map(|index| self.surfaces[index])
    }

    /// Whether a contract declares the schema rendered as `schema_id`. A set
    /// made with [`Self::from_surfaces`] declares none.
    #[must_use]
    pub fn is_registered_schema(&self, schema_id: &str) -> bool {
        self.schemas.contains(schema_id)
    }

    /// Surfaces handled by generic UUID-bound inverse SQL. Explicitly
    /// managed host lifecycle tables are excluded and must go through the
    /// registered typed callback.
    pub fn generic_surfaces(&self) -> impl Iterator<Item = &Surface> {
        self.surfaces
            .iter()
            .filter(|surface| !self.is_host_lifecycle_table(surface.table))
    }

    #[must_use]
    pub fn host_lifecycle_surfaces(&self) -> &[HostStateLifecycleSurface] {
        &self.host_lifecycle
    }

    /// Whether any linked spiice explicitly declares this physical table as
    /// a host-owned state surface.
    #[must_use]
    pub fn is_declared_state_surface(&self, table: &str) -> bool {
        self.state_tables.binary_search(&table).is_ok()
    }

    #[must_use]
    pub fn is_host_lifecycle_table(&self, table: &str) -> bool {
        self.host_lifecycle
            .binary_search_by_key(&table, |policy| policy.table.as_str())
            .is_ok()
    }

    /// Which leg destroys `table`'s rows, as its declaring spiice resolved
    /// it at registry time.
    ///
    /// [`EraseLeg::Unreachable`] for a table this set does not carry — the
    /// same answer as a surface nothing deletes, because to this set they
    /// are the same thing.
    #[must_use]
    pub fn erase_leg(&self, table: &str) -> EraseLeg {
        self.legs
            .get(table)
            .copied()
            .unwrap_or(EraseLeg::Unreachable)
    }

    /// Which leg moves `table`'s rows on a transfer, as its declaring
    /// spiice resolved it at registry time.
    ///
    /// [`TransferLeg::Unreachable`] for a table this set does not carry —
    /// the same answer as a surface nothing moves, because to this set they
    /// are the same thing. The transfer reads this and never re-derives:
    /// the whole point of resolving once, where the surface and the spiice
    /// that declared it are both in scope, is that the boot check and the
    /// verb cannot disagree.
    #[must_use]
    pub fn transfer_leg(&self, table: &str) -> TransferLeg {
        self.transfer_legs
            .get(table)
            .copied()
            .unwrap_or(TransferLeg::Unreachable)
    }

    /// The declared `why` when the schema identified by `schema_id` declares
    /// [`TransferRule::NotTransferable`]: every memory written under it
    /// stays with its owner, kernel or Spiice. `None` for a schema that
    /// transfers and for one this set does not carry; a set made with
    /// [`Self::from_surfaces`] has no schema provenance and answers `None`.
    #[must_use]
    pub fn untransferable_schema(&self, schema_id: &str) -> Option<&'static str> {
        self.untransferable_schemas.get(schema_id).copied()
    }

    /// What the forget does to `table`, as resolved at registry time.
    ///
    /// [`ForgetLeg::Unreachable`] for a table this set does not carry.
    #[must_use]
    pub fn forget_leg(&self, table: &str) -> ForgetLeg {
        self.forget_legs
            .get(table)
            .copied()
            .unwrap_or(ForgetLeg::Unreachable)
    }

    /// Every surface the forget deletes with a GENERATED statement, in table
    /// order, paired with the key column it deletes on.
    ///
    /// The `Marked` surfaces are deliberately NOT here: they stay with the
    /// forgotten row. What is left is the derived rows nothing stamps — the
    /// embedding triple (the sketch is kept: a restore needs its text).
    ///
    /// One exception to table order: `embedding_jobs` comes first, the same
    /// order owner erase deletes in. A drainer writes an embedding head only
    /// while it holds its job row, so taking the job row before deleting
    /// heads makes the forget wait for that drainer instead of deleting the
    /// heads underneath it and leaving the head it then writes behind.
    #[must_use]
    pub fn generated_forget_legs(&self) -> Vec<(&'static str, &'static str)> {
        // `Proxiima.ForgetRestore.derivedDeleteOrder`.
        let mut legs: Vec<(&'static str, &'static str)> = self
            .surfaces
            .iter()
            .filter_map(|surface| match self.forget_leg(surface.table) {
                ForgetLeg::Deleted { key_column } => Some((surface.table, key_column)),
                _ => None,
            })
            .collect();
        // Stable: every other leg keeps its table order.
        legs.sort_by_key(|(table, _)| *table != EMBEDDING_JOBS_TABLE);
        legs
    }

    /// Every surface whose rows a forget keeps and the erase of one version
    /// deletes by key, in table order, paired with that key column.
    ///
    /// Read off the declarations, so the next kept surface is reached without
    /// being named. A key that may name a goal counts too: the `t` of a
    /// version matches no goal.
    #[must_use]
    pub fn generated_version_erase_legs(&self) -> Vec<(&'static str, &'static str)> {
        // `Proxiima.ErasureExport.versionEraseDeletesKept`.
        self.surfaces
            .iter()
            .filter(|surface| {
                matches!(self.forget_leg(surface.table), ForgetLeg::Kept { .. })
                    && matches!(surface.erase, EraseRule::ByKey)
            })
            .filter_map(|surface| match surface.key {
                KeyShape::MemoryT { column } | KeyShape::EntityT { column } => {
                    Some((surface.table, column))
                }
                _ => None,
            })
            .collect()
    }

    /// Every surface a transfer moves with a GENERATED statement, in table
    /// order, paired with the leg that moves it.
    ///
    /// The transfer's whole generic input. Ordered by table name so the
    /// statements a transfer runs are a function of the declarations and
    /// nothing else — not of hash iteration, not of declaration order
    /// inside a spiice.
    #[must_use]
    pub fn generated_transfer_legs(&self) -> Vec<(&'static str, TransferLeg)> {
        self.surfaces
            .iter()
            .filter_map(|surface| {
                let leg = self.transfer_leg(surface.table);
                matches!(
                    leg,
                    TransferLeg::Rehomed { .. } | TransferLeg::Dropped { .. }
                )
                .then_some((surface.table, leg))
            })
            .collect()
    }

    /// Every counter any declared surface contributes to, deduplicated and
    /// ordered. This is the receipt's key set: a count the declarations do
    /// not name cannot appear, and a counter they do name cannot be missing.
    #[must_use]
    pub fn counters(&self) -> Vec<&'static str> {
        let mut counters = self
            .surfaces
            .iter()
            .filter_map(|surface| surface.counter.key())
            .collect::<Vec<_>>();
        counters.sort_unstable();
        counters.dedup();
        counters
    }
}

/// The embedding queue, which [`OwnerSurfaces::generated_forget_legs`] orders
/// before the rows a queue claim authorizes.
const EMBEDDING_JOBS_TABLE: &str = "proxiima_core.embedding_jobs";

/// The entity an owner erase names.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum OwnerEraseTarget {
    /// Erase a group owner and all its owned rows.
    GroupOwner { group_id: GroupId },
    /// Erase a personal owner and all its owned rows.
    /// Requires host/usermanager-backed drop proof.
    PersonalOwner {
        user_id: UserId,
        drop_event_id: String,
    },
    /// Erase all rows for a specific source scope within a group owner.
    GroupSourceScope {
        group_id: GroupId,
        source_id: SourceId,
    },
    /// Erase all rows for a specific source scope within a personal owner.
    /// Requires host/usermanager-backed drop proof.
    PersonalSourceScope {
        user_id: UserId,
        source_id: SourceId,
        drop_event_id: String,
    },
    /// Erase every memory, goal and cited file in a person's own space and
    /// keep the person: their owner row, memberships, grants, settings and
    /// the memories they wrote into other spaces stay, and they are not
    /// marked removed, so they go on writing. Requires the host's
    /// [`VouchedContentErase`].
    /// `Proxiima.ErasureExport.a_content_erase_keeps_the_person_and_leaves_no_content`.
    ///
    /// The erase takes nothing when the own space holds a memory or goal
    /// written after `cutoff` ([`OwnerEraseRefusal::WrittenAfterCutoff`]),
    /// or when the store's count of owner moves is no longer `owner_moves`
    /// ([`OwnerEraseRefusal::SeriesMovedSinceDecision`]): the caller decided
    /// on what it knew at `cutoff`, and a person who wrote since, or a series
    /// moved in since with its earlier version ids, is not what it decided
    /// on. Uploads no memory cites are not content and stay.
    /// `Proxiima.ErasureExport.contentEraseVerdict`.
    PersonalOwnerContent {
        user_id: UserId,
        #[serde(with = "time::serde::rfc3339")]
        cutoff: time::OffsetDateTime,
        owner_moves: u64,
    },
}

/// A removed person's erase, vouched by the host's signed claims: a verified
/// forwarded owner, `vouch = owner-removal` and the host's `drop` event.
/// [`crate::Engine::erase_removed_person`] takes it in place of asking the
/// host's drop proof port.
///
/// It is built only from a context's verified claims, never from a request
/// body:
///
/// ```compile_fail
/// let _: proxiima_core::VouchedRemoval = serde_json::from_str("{}").unwrap();
/// ```
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VouchedRemoval {
    user_id: UserId,
    drop_event_id: String,
}

/// Why a context's claims vouch for no removal.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum VouchedRemovalError {
    #[error("the credential names no forwarded owner")]
    NoForwardedOwner,
    #[error("the credential does not vouch for the removal of a person")]
    NotVouched,
    #[error("the credential carries no drop event of 1 to 128 characters")]
    NoDropEvent,
}

impl VouchedRemoval {
    /// The removal `authz`'s verified claims vouch for.
    ///
    /// # Errors
    ///
    /// [`VouchedRemovalError`] when the context has no verified forwarded
    /// owner, its `vouch` is not `owner-removal`, or its `drop` is missing,
    /// not a string, empty or longer than 128 characters.
    pub fn from_verified(authz: &crate::AuthzContext) -> Result<Self, VouchedRemovalError> {
        // `Proxiima.ErasureExport.removalAdmission`.
        let owner = authz
            .verified_forwarded_owner()
            .ok_or(VouchedRemovalError::NoForwardedOwner)?;
        let claims = authz
            .verified_claims()
            .ok_or(VouchedRemovalError::NotVouched)?;
        let vouch = claims.get(crate::ledger!(Proxiima.ErasureExport.vouchClaim));
        if vouch.and_then(serde_json::Value::as_str)
            != Some(crate::ledger!(Proxiima.ErasureExport.ownerRemovalVouch))
        {
            return Err(VouchedRemovalError::NotVouched);
        }
        let drop_event_id = claims
            .get(crate::ledger!(Proxiima.ErasureExport.dropClaim))
            .and_then(serde_json::Value::as_str)
            .filter(|drop| {
                (1..=crate::ledger!(Proxiima.ErasureExport.dropEventMaxChars))
                    .contains(&drop.chars().count())
            })
            .ok_or(VouchedRemovalError::NoDropEvent)?;
        Ok(Self {
            user_id: owner.as_user(),
            drop_event_id: drop_event_id.to_owned(),
        })
    }

    /// The removed person.
    #[must_use]
    pub const fn user_id(&self) -> UserId {
        self.user_id
    }

    /// The host's drop event.
    #[must_use]
    pub fn drop_event_id(&self) -> &str {
        &self.drop_event_id
    }
}

/// An erase of a person's own-space content that keeps the person, vouched
/// by the host's signed claims: a verified forwarded owner and
/// `vouch = owner-content`. A host runs it for its own retention or
/// inactivity policy; [`crate::Engine::erase_person_content`] takes it.
///
/// It is built only from a context's verified claims, never from a request
/// body:
///
/// ```compile_fail
/// let _: proxiima_core::VouchedContentErase = serde_json::from_str("{}").unwrap();
/// ```
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VouchedContentErase {
    user_id: UserId,
    cutoff: time::OffsetDateTime,
    moves: OwnerMoves,
    bound_store: Option<u16>,
}

/// The store's count of memory series whose owner a committed transfer or
/// group move changed, as [`crate::Engine::owner_moves`] read it when the
/// caller decided on a content erase. An owner import moves no series and
/// does not count, though it keeps its bundle's version ids. Only the engine
/// reads one directly, and the HTTP content-erase spring parses a
/// store-and-owner-bound token into [`ContentEraseDecision`] via
/// [`ContentEraseDecision::parse_for`] (the stock host's
/// `POST /owner/content-erase` route is its only caller), so a decision
/// carries the count the store issued rather than a struct literal the caller
/// forged:
///
/// ```compile_fail,E0451
/// let _ = proxiima_core::OwnerMoves { count: 0 };
/// ```
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OwnerMoves {
    count: u64,
}

/// Why an opaque HTTP `decision` token cannot be accepted for a content erase
/// (`Proxiima.ErasureExport.DecisionMoveState`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum InvalidContentDecision {
    #[error("invalid content decision token")]
    Malformed,
    #[error("content decision token does not match this store")]
    WrongStore,
    #[error("content decision token does not match this owner")]
    WrongOwner,
}

/// An opaque HTTP `decision` token bound to the store number and owner it was
/// issued for (`Proxiima.ErasureExport.DecisionMoveState`,
/// `Proxiima.ErasureExport.contentRouteOutcome`).
///
/// The stock host's `GET /owner/content` route constructs one from the engine's
/// `store_number`, the forwarded owner, and the [`OwnerMoves`] read in the same
/// snapshot via [`Self::for_owner`] and encodes it with [`Self::encode`].
/// `POST /owner/content-erase` parses the caller's token at the spring with
/// [`Self::parse_for`], which rejects a malformed token, a different store, or
/// a different owner before any storage call, and passes the bound decision to
/// [`VouchedContentErase::from_verified_decision`]. Because the fields are
/// private and no accessor hands out [`OwnerMoves`] directly, a mismatched HTTP
/// decision cannot reach [`crate::Engine::erase_person_content`]:
///
/// ```compile_fail,E0451
/// fn forge(owner: proxiima_core::OwnerId, moves: proxiima_core::OwnerMoves) {
///     let _ = proxiima_core::ContentEraseDecision {
///         store_number: 0,
///         owner,
///         moves,
///     };
/// }
/// ```
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ContentEraseDecision {
    store_number: u16,
    owner: OwnerId,
    moves: OwnerMoves,
}

fn parse_canonical_u64(digits: &str) -> Result<u64, InvalidContentDecision> {
    if digits.is_empty()
        || !digits.bytes().all(|b| b.is_ascii_digit())
        || (digits.len() > 1 && digits.starts_with('0'))
    {
        return Err(InvalidContentDecision::Malformed);
    }
    digits
        .parse::<u64>()
        .map_err(|_| InvalidContentDecision::Malformed)
}

impl ContentEraseDecision {
    /// Construct a decision bound to `store_number` and `owner` from an
    /// engine-read [`OwnerMoves`].
    ///
    /// The stock host's `GET /owner/content` route is the production caller;
    /// in-process callers pass [`OwnerMoves`] directly to
    /// [`VouchedContentErase::from_verified`].
    #[must_use]
    pub const fn for_owner(store_number: u16, owner: OwnerId, moves: OwnerMoves) -> Self {
        Self {
            store_number,
            owner,
            moves,
        }
    }

    /// Encode this bound decision as the opaque `decision` string returned by
    /// `GET /owner/content`.
    #[must_use]
    pub fn encode(self) -> String {
        format!(
            "v1:{}:{}:{}",
            self.store_number, self.owner, self.moves.count
        )
    }

    /// Parse the opaque `decision` string issued by `GET /owner/content` at the
    /// HTTP spring and verify that it matches `expected_store_number` and
    /// `expected_owner`.
    ///
    /// The stock host's `POST /owner/content-erase` route is the only caller:
    /// in-process callers pass the [`OwnerMoves`] returned by
    /// [`crate::Engine::owner_moves`] or [`crate::Engine::person_content_counts`]
    /// directly rather than formatting or parsing strings.
    ///
    /// # Errors
    ///
    /// Returns [`InvalidContentDecision::Malformed`] when `decision` is not a
    /// canonical token issued by [`Self::encode`],
    /// [`InvalidContentDecision::WrongStore`] when the token names another
    /// store number, or [`InvalidContentDecision::WrongOwner`] when it names
    /// another owner.
    pub fn parse_for(
        decision: &str,
        expected_store_number: u16,
        expected_owner: OwnerId,
    ) -> Result<Self, InvalidContentDecision> {
        let Some(rest) = decision.strip_prefix("v1:") else {
            return Err(InvalidContentDecision::Malformed);
        };
        let mut parts = rest.split(':');
        let (Some(store_str), Some(owner_str), Some(moves_str), None) =
            (parts.next(), parts.next(), parts.next(), parts.next())
        else {
            return Err(InvalidContentDecision::Malformed);
        };
        let store_number = u16::try_from(parse_canonical_u64(store_str)?)
            .map_err(|_| InvalidContentDecision::Malformed)?;
        let owner_uuid =
            uuid::Uuid::parse_str(owner_str).map_err(|_| InvalidContentDecision::Malformed)?;
        if owner_uuid.to_string() != owner_str {
            return Err(InvalidContentDecision::Malformed);
        }
        let owner = OwnerId::new(owner_uuid);
        let count = parse_canonical_u64(moves_str)?;
        if store_number != expected_store_number {
            return Err(InvalidContentDecision::WrongStore);
        }
        if owner != expected_owner {
            return Err(InvalidContentDecision::WrongOwner);
        }
        Ok(Self {
            store_number,
            owner,
            moves: OwnerMoves::new(count),
        })
    }

    /// The store number this decision is bound to.
    #[must_use]
    pub const fn store_number(self) -> u16 {
        self.store_number
    }

    /// The owner this decision is bound to.
    #[must_use]
    pub const fn owner(self) -> OwnerId {
        self.owner
    }
}

impl OwnerMoves {
    pub(crate) const fn new(count: u64) -> Self {
        Self { count }
    }

    /// Test-only: a count as the engine would have read it.
    #[cfg(any(test, feature = "testkit"))]
    #[must_use]
    pub const fn for_tests(count: u64) -> Self {
        Self::new(count)
    }

    /// The number of series moves the store had committed.
    #[must_use]
    pub const fn count(self) -> u64 {
        self.count
    }
}

/// Why a bound HTTP content decision cannot construct a [`VouchedContentErase`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum VouchedContentDecisionError {
    #[error(transparent)]
    Vouch(#[from] VouchedContentEraseError),
    #[error(transparent)]
    Decision(#[from] InvalidContentDecision),
}

/// Why a context's claims vouch for no content erase.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum VouchedContentEraseError {
    #[error("the credential names no forwarded owner")]
    NoForwardedOwner,
    #[error("the credential does not vouch for the erase of a person's content")]
    NotVouched,
}

impl VouchedContentErase {
    /// The content erase `authz`'s verified claims vouch for, of what the
    /// person wrote up to `cutoff`: the instant the caller's own decision
    /// rests on, read from the caller's clock, with the store's count of
    /// owner moves `moves` it read for that decision
    /// ([`crate::Engine::owner_moves`]). A retry passes the same `cutoff`
    /// and `moves`, so a person who wrote since, or a series moved since, is
    /// refused rather than erased.
    ///
    /// # Errors
    ///
    /// [`VouchedContentEraseError`] when the context has no verified
    /// forwarded owner or its `vouch` is not `owner-content`.
    pub fn from_verified(
        authz: &crate::AuthzContext,
        cutoff: time::OffsetDateTime,
        moves: OwnerMoves,
    ) -> Result<Self, VouchedContentEraseError> {
        // `Proxiima.ErasureExport.contentAdmission`.
        let owner = authz
            .verified_forwarded_owner()
            .ok_or(VouchedContentEraseError::NoForwardedOwner)?;
        let vouch = authz
            .verified_claims()
            .and_then(|claims| claims.get(crate::ledger!(Proxiima.ErasureExport.vouchClaim)))
            .and_then(serde_json::Value::as_str);
        if vouch != Some(crate::ledger!(Proxiima.ErasureExport.ownerContentVouch)) {
            return Err(VouchedContentEraseError::NotVouched);
        }
        Ok(Self {
            user_id: owner.as_user(),
            cutoff,
            moves,
            bound_store: None,
        })
    }

    /// Build a content erase from verified claims and a store-and-owner-bound
    /// [`ContentEraseDecision`], checking that the decision matches both
    /// `store_number` and the forwarded owner named by `authz`.
    ///
    /// The resulting [`VouchedContentErase`] carries `store_number` so
    /// [`crate::Engine::erase_person_content`] also refuses if executed against
    /// a different store.
    ///
    /// # Errors
    ///
    /// Returns [`VouchedContentDecisionError::Vouch`] when `authz` lacks a
    /// verified forwarded owner or `owner-content` vouch, or
    /// [`VouchedContentDecisionError::Decision`] when `decision` is bound to
    /// another store or owner.
    pub fn from_verified_decision(
        authz: &crate::AuthzContext,
        cutoff: time::OffsetDateTime,
        store_number: u16,
        decision: ContentEraseDecision,
    ) -> Result<Self, VouchedContentDecisionError> {
        let mut vouched = Self::from_verified(authz, cutoff, decision.moves)?;
        if decision.store_number != store_number {
            return Err(VouchedContentDecisionError::Decision(
                InvalidContentDecision::WrongStore,
            ));
        }
        if decision.owner != OwnerId::from(vouched.user_id) {
            return Err(VouchedContentDecisionError::Decision(
                InvalidContentDecision::WrongOwner,
            ));
        }
        vouched.bound_store = Some(store_number);
        Ok(vouched)
    }

    /// The person whose content is erased.
    #[must_use]
    pub const fn user_id(&self) -> UserId {
        self.user_id
    }

    /// The instant after which nothing the person wrote may be erased.
    #[must_use]
    pub const fn cutoff(&self) -> time::OffsetDateTime {
        self.cutoff
    }

    /// The store's count of owner moves the decision rests on.
    #[must_use]
    pub const fn moves(&self) -> OwnerMoves {
        self.moves
    }

    /// The store number this erase is bound to when built from an HTTP
    /// [`ContentEraseDecision`], or `None` for an in-process [`Self::from_verified`].
    #[must_use]
    pub(crate) const fn bound_store(&self) -> Option<u16> {
        self.bound_store
    }
}

/// Logical counts of a person's own-space content in this store: every memory
/// and Goal version owned by the person (of every kind and schema, forgotten
/// versions included), the distinct files those memories cite and the
/// original sentences of decisions, whoever holds the decision. Matches the
/// selection of [`crate::Engine::erase_person_content`]
/// (`Proxiima.ErasureExport.PersonalErase.erases`): uncited uploads, memories
/// the person wrote into another owner's space, and pending external purge
/// debt (`cold_purge_pending`) are not counted.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct PersonContentCounts {
    pub memories: u64,
    pub cited_files: u64,
    pub sentences: u64,
}

/// The answer to reading a person's own-space content counts together with the
/// store's owner-move count from the same snapshot.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PersonContentOutcome {
    /// The person's logical own-space counts (all zeros for an owner this
    /// store has never held) paired with the store's owner-move count read in
    /// the same snapshot for a subsequent [`VouchedContentErase`].
    Counts {
        counts: PersonContentCounts,
        owner_moves: OwnerMoves,
    },
    /// The owner id is held by this store as a group, not a person.
    NotAPerson,
}

/// Storage-layer answer to reading a person's own-space content counts and the
/// store's owner-move count in the same read; [`crate::Engine::person_content_counts`]
/// wraps `owner_moves` in [`OwnerMoves`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StoredPersonContentOutcome {
    /// Logical own-space counts and the raw `owner_moves` counter from one
    /// database snapshot.
    Counts {
        counts: PersonContentCounts,
        owner_moves: u64,
    },
    /// The owner id is held by this store as a group, not a person.
    NotAPerson,
}

/// Why [`crate::Engine::erase_removed_person`],
/// [`crate::Engine::erase_person_content`],
/// [`crate::Engine::person_content_counts`], [`crate::Engine::owner_moves`] or
/// [`crate::Engine::cold_objects_pending`] did not answer.
#[derive(Debug, Clone, thiserror::Error)]
pub enum RemovalError {
    /// The engine refused or could not ask before storage ran.
    #[error(transparent)]
    Admission(crate::error::ProtocolError),
    /// Storage failed; [`crate::StorageError::Retryable`] and
    /// [`crate::StorageError::Unavailable`] committed nothing and may be retried.
    #[error(transparent)]
    Storage(crate::storage::StorageError),
}

/// A request to perform owner erase.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct OwnerEraseRequest {
    /// The target to erase.
    pub target: OwnerEraseTarget,
}

/// The owner whose bundle to export.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum OwnerExportTarget {
    /// Export a group owner bundle.
    GroupOwner { group_id: GroupId },
    /// Export a personal owner bundle.
    PersonalOwner { user_id: UserId },
}

impl OwnerExportTarget {
    /// Return the concrete owner for this export target.
    #[must_use]
    pub fn owner(&self) -> OwnerId {
        match self {
            Self::GroupOwner { group_id } => OwnerId::from(*group_id),
            Self::PersonalOwner { user_id } => OwnerId::from(*user_id),
        }
    }

    /// Return the erase-family target used for controller authorization.
    ///
    /// Export is non-destructive: personal-owner export does not require drop
    /// proof, but it does require the same controller authority family as erase.
    #[must_use]
    pub fn erase_authority_target(&self) -> OwnerEraseTarget {
        match self {
            Self::GroupOwner { group_id } => OwnerEraseTarget::GroupOwner {
                group_id: *group_id,
            },
            Self::PersonalOwner { user_id } => OwnerEraseTarget::PersonalOwner {
                user_id: *user_id,
                drop_event_id: String::new(),
            },
        }
    }
}

/// A request to export one owner's rows and pins.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct OwnerExportRequest {
    /// The target owner to export.
    pub target: OwnerExportTarget,
}

/// The kind of one pin projected into an owner export.
///
/// A closed set: `origin` from a memory's origins, `reference` from its
/// declared reference fields and a goal's motivations, `read` from host read
/// pins.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, serde::Serialize, serde::Deserialize,
)]
#[serde(rename_all = "snake_case")]
pub enum OwnerExportPinKind {
    Origin,
    Reference,
    Read,
}

impl OwnerExportPinKind {
    /// The wire label, identical to the serde spelling.
    #[must_use]
    pub const fn as_label(&self) -> &'static str {
        match self {
            Self::Origin => "origin",
            Self::Reference => "reference",
            Self::Read => "read",
        }
    }

    /// Parse a wire label; `None` for anything outside the closed set.
    #[must_use]
    pub fn from_label(label: &str) -> Option<Self> {
        match label {
            "origin" => Some(Self::Origin),
            "reference" => Some(Self::Reference),
            "read" => Some(Self::Read),
            _ => None,
        }
    }
}

/// One pin projected from an exported Memory or Goal row. There is no edge
/// table, so the export carries the projection as its own records.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct OwnerExportPin {
    pub source_t: uuid::Uuid,
    pub target_t: uuid::Uuid,
    pub kind: OwnerExportPinKind,
}

/// The first line of an owner export stream: who asked, for which owner,
/// and when.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct OwnerExportHeader {
    pub operation_id: uuid::Uuid,
    pub target: OwnerExportTarget,
    pub owner: OwnerId,
    /// The store number every version id in the stream was minted under
    /// (`crate::memory_store_number`). An import checks each id against
    /// it, and it against the importing store's.
    pub store_number: u16,
    pub derived_requester: Option<UserId>,
    pub derived_auth_path: String,
    pub exported_at: time::OffsetDateTime,
}

/// The last line of an owner export stream.
///
/// The key set is DERIVED: one count per exportable surface (rows emitted,
/// zero for a surface that emitted its empty marker) plus `edges`, the pins
/// emitted. It is written only after the export snapshot committed, so a
/// stream without it is a cut stream.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct OwnerExportTrailer {
    pub counts: BTreeMap<String, usize>,
}

impl OwnerExportTrailer {
    /// The count under `key`, or zero.
    #[must_use]
    pub fn count(&self, key: &str) -> usize {
        self.counts.get(key).copied().unwrap_or(0)
    }
}

/// One JSON Lines record of an owner export stream.
///
/// A stream is one `header`, then for every exportable surface either its
/// `row` records in the surface's declared key order or one `empty_surface`
/// record, then the `pin` records in `(source_t, target_t, kind)` order, then
/// one `trailer`. Absence of a surface is therefore distinguishable from a
/// surface the export forgot, and absence of the trailer from a complete
/// stream.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(tag = "record", rename_all = "snake_case")]
pub enum OwnerExportRecord {
    Header(OwnerExportHeader),
    Row {
        table: String,
        row: serde_json::Value,
    },
    EmptySurface {
        table: String,
    },
    Pin(OwnerExportPin),
    Trailer(OwnerExportTrailer),
}

impl OwnerExportRecord {
    /// One recursively sorted-key, single-line JSON object followed by `\n`.
    ///
    /// # Errors
    ///
    /// Returns a serde error if the record cannot be represented as JSON.
    pub fn to_jsonl_line(&self) -> Result<Vec<u8>, serde_json::Error> {
        let value = serde_json::to_value(self)?;
        let mut line = crate::canonical_json_bytes(&value);
        line.push(b'\n');
        Ok(line)
    }
}

/// The receipt of one erase: what it destroyed, per declared counter.
///
/// The key set is DERIVED: exactly the `counter` names the frozen
/// contracts declare, seeded to zero before the first delete so a declared
/// counter is present whether or not its leg ran. That is what makes the
/// receipt COMPLETE — the host that must answer for the erase gets the
/// whole tally, not the subset a struct definition anticipated.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(transparent)]
pub struct OwnerEraseCounts(BTreeMap<String, u64>);

impl OwnerEraseCounts {
    #[must_use]
    pub fn new(counts: BTreeMap<String, u64>) -> Self {
        Self(counts)
    }

    /// The tally under `name`, or zero. Zero and absent are the same answer
    /// on purpose: a counter no contract declares counted nothing.
    #[must_use]
    pub fn get(&self, name: &str) -> u64 {
        self.0.get(name).copied().unwrap_or_default()
    }

    /// Every counter in the receipt, sorted by name.
    pub fn iter(&self) -> impl Iterator<Item = (&str, u64)> {
        self.0.iter().map(|(name, count)| (name.as_str(), *count))
    }

    /// The number of distinct counters. A receipt over an empty registry is
    /// empty; the erase verbs never produce one.
    #[must_use]
    pub fn len(&self) -> usize {
        self.0.len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// Total rows destroyed across every counter.
    #[must_use]
    pub fn total(&self) -> u64 {
        self.0.values().copied().fold(0, u64::saturating_add)
    }
}

/// The outcome of a owner erase operation.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum OwnerEraseOutcome {
    /// Erasure completed successfully.
    Completed {
        operation_id: uuid::Uuid,
        counts: OwnerEraseCounts,
        /// Host lifecycle table rows physically deleted. Kept separate from
        /// `host_state_scrubbed`, which are payload redactions on retained
        /// rows and must not be reported as deletions.
        #[serde(default)]
        host_state_deleted: BTreeMap<String, u64>,
        /// Host lifecycle payload rows scrubbed in place, keyed by table.
        #[serde(default)]
        host_state_scrubbed: BTreeMap<String, u64>,
        /// Postgres rows are deleted but one or more exact object-store keys
        /// still have a durable purge debt in `cold_purge_pending`. This is
        /// the ONE external-debt receipt: cold Memory objects and cited
        /// upload objects share the same durable queue.
        #[serde(default)]
        cold_object_purge_pending: bool,
    },
    /// Erasure was refused due to policy.
    Refused {
        operation_id: uuid::Uuid,
        reason: OwnerEraseRefusal,
    },
    /// Target not found.
    NotFound { operation_id: uuid::Uuid },
    /// Caller not authorized for this operation.
    Unauthorized { operation_id: uuid::Uuid },
}

/// Reasons for refusing a owner erase request.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum OwnerEraseRefusal {
    /// The owner is not abandoned (still has members for groups, or drop not verified for personal).
    OwnerNotAbandoned,
    /// The source scope's owner is still live.
    SourceScopeOwnerStillLive,
    /// Personal owner drop could not be verified.
    PersonalDropNotVerified,
    /// The required drop proof port is unavailable.
    DropProofPortUnavailable,
    /// A personal target names an owner the store holds as a group.
    NotAPerson,
    /// The person's own space holds a memory or goal written after the
    /// content erase's cutoff; nothing was erased. The person came back.
    WrittenAfterCutoff,
    /// A memory series changed owner since the content erase's decision read
    /// the store's count of owner moves, and may have moved into the
    /// person's space with its earlier version ids; nothing was erased. The
    /// caller reads the count again and decides again.
    SeriesMovedSinceDecision,
}

/// Internal audit context for a owner-erase operation.
/// Derived by `Engine` from `AuthzContext`; never caller-supplied.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OwnerEraseContext {
    operation_id: uuid::Uuid,
    target: OwnerEraseTarget,
    /// Derived by `Engine` from `AuthzContext`; never caller-supplied.
    derived_requester: Option<UserId>,
    /// Derived by `Engine` from `AuthzContext`; never caller-supplied.
    derived_auth_path: AuthProvenance,
    requested_at: time::OffsetDateTime,
}

impl OwnerEraseContext {
    /// Concrete owner sealed into the erase target by engine authorization.
    #[must_use]
    pub fn owner(&self) -> OwnerId {
        match &self.target {
            OwnerEraseTarget::GroupOwner { group_id }
            | OwnerEraseTarget::GroupSourceScope { group_id, .. } => OwnerId::from(*group_id),
            OwnerEraseTarget::PersonalOwner { user_id, .. }
            | OwnerEraseTarget::PersonalSourceScope { user_id, .. }
            | OwnerEraseTarget::PersonalOwnerContent { user_id, .. } => OwnerId::from(*user_id),
        }
    }

    /// Create a new audit context.
    pub(crate) fn new(
        operation_id: uuid::Uuid,
        target: OwnerEraseTarget,
        derived_requester: Option<UserId>,
        derived_auth_path: AuthProvenance,
        requested_at: time::OffsetDateTime,
    ) -> Self {
        Self {
            operation_id,
            target,
            derived_requester,
            derived_auth_path,
            requested_at,
        }
    }

    /// Return the operation ID.
    #[must_use]
    pub fn operation_id(&self) -> uuid::Uuid {
        self.operation_id
    }

    /// Return the erase target.
    #[must_use]
    pub fn target(&self) -> &OwnerEraseTarget {
        &self.target
    }

    /// Return the derived requester.
    #[must_use]
    pub fn derived_requester(&self) -> Option<UserId> {
        self.derived_requester
    }

    /// Return the derived auth path.
    #[must_use]
    pub fn derived_auth_path(&self) -> AuthProvenance {
        self.derived_auth_path
    }

    /// Return the request timestamp.
    #[must_use]
    pub fn requested_at(&self) -> time::OffsetDateTime {
        self.requested_at
    }
}

/// Internal audit context for a owner export operation.
/// Derived by `Engine` from `AuthzContext`; never caller-supplied.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OwnerExportContext {
    operation_id: uuid::Uuid,
    target: OwnerExportTarget,
    /// Derived by `Engine` from `AuthzContext`; never caller-supplied.
    derived_requester: Option<UserId>,
    /// Derived by `Engine` from `AuthzContext`; never caller-supplied.
    derived_auth_path: AuthProvenance,
    requested_at: time::OffsetDateTime,
}

impl OwnerExportContext {
    /// Create a new export audit context.
    pub(crate) fn new(
        operation_id: uuid::Uuid,
        target: OwnerExportTarget,
        derived_requester: Option<UserId>,
        derived_auth_path: AuthProvenance,
        requested_at: time::OffsetDateTime,
    ) -> Self {
        Self {
            operation_id,
            target,
            derived_requester,
            derived_auth_path,
            requested_at,
        }
    }

    /// Return the operation ID.
    #[must_use]
    pub fn operation_id(&self) -> uuid::Uuid {
        self.operation_id
    }

    /// Return the export target.
    #[must_use]
    pub fn target(&self) -> &OwnerExportTarget {
        &self.target
    }

    /// Return the concrete exported owner.
    #[must_use]
    pub fn owner(&self) -> OwnerId {
        self.target.owner()
    }

    /// Return the derived requester.
    #[must_use]
    pub fn derived_requester(&self) -> Option<UserId> {
        self.derived_requester
    }

    /// Return the derived auth path.
    #[must_use]
    pub fn derived_auth_path(&self) -> AuthProvenance {
        self.derived_auth_path
    }

    /// Return the request timestamp.
    #[must_use]
    pub fn requested_at(&self) -> time::OffsetDateTime {
        self.requested_at
    }
}

/// Non-forgeable authorization for owner erase.
/// Callers cannot construct this; Engine creates it internally.
#[derive(Debug)]
pub struct EraseAuthorization {
    audit: OwnerEraseContext,
    drop_proof_verified: bool,
    _private: private::Seal,
}

/// Non-forgeable authorization for owner export.
/// Callers cannot construct this; Engine creates it internally.
#[derive(Debug)]
pub struct ExportAuthorization {
    audit: OwnerExportContext,
    _private: private::Seal,
}

mod private {
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub(super) struct Seal;
}

impl EraseAuthorization {
    /// Return the audit context.
    #[must_use]
    pub const fn audit(&self) -> &OwnerEraseContext {
        &self.audit
    }

    /// Whether the engine verified the host's proof for the target id: its
    /// drop proof for a removal, its [`VouchedContentErase`] for a content
    /// erase.
    ///
    /// Storage reads the registered kind of the target under lock: a user
    /// owner is erased only when this is `true`, whichever target shape the
    /// caller chose.
    #[must_use]
    pub const fn drop_proof_verified(&self) -> bool {
        self.drop_proof_verified
    }

    /// Create a new erase authorization (internal only).
    pub(crate) fn new(audit: OwnerEraseContext, drop_proof_verified: bool) -> Self {
        Self {
            audit,
            drop_proof_verified,
            _private: private::Seal,
        }
    }

    /// Test-only constructor. Engine remains the production mint.
    #[cfg(any(test, feature = "testkit"))]
    #[must_use]
    pub fn new_for_tests(target: OwnerEraseTarget) -> Self {
        let verified = !matches!(
            target,
            OwnerEraseTarget::GroupOwner { .. } | OwnerEraseTarget::GroupSourceScope { .. }
        );
        Self::new(
            OwnerEraseContext::new(
                uuid::Uuid::now_v7(),
                target,
                None,
                AuthProvenance::HostBearer,
                time::OffsetDateTime::now_utc(),
            ),
            verified,
        )
    }

    /// Test-only: the same authorization with the host's drop proof answered
    /// `verified`, as the engine mints it from the host's port.
    #[cfg(any(test, feature = "testkit"))]
    #[must_use]
    pub const fn with_drop_proof_for_tests(mut self, verified: bool) -> Self {
        self.drop_proof_verified = verified;
        self
    }
}

impl ExportAuthorization {
    /// Return the audit context.
    #[must_use]
    pub const fn audit(&self) -> &OwnerExportContext {
        &self.audit
    }

    /// Create a new export authorization (internal only).
    pub(crate) fn new(audit: OwnerExportContext) -> Self {
        Self {
            audit,
            _private: private::Seal,
        }
    }

    /// Test-only constructor. Engine remains the production mint.
    #[cfg(any(test, feature = "testkit"))]
    #[must_use]
    pub fn new_for_tests(target: OwnerExportTarget) -> Self {
        Self::new(OwnerExportContext::new(
            uuid::Uuid::now_v7(),
            target,
            None,
            AuthProvenance::HostBearer,
            time::OffsetDateTime::now_utc(),
        ))
    }
}

#[cfg(test)]
mod generated_forget_order_tests {
    use super::OwnerSurfaces;

    /// The forget takes the embedding job row before it deletes any head
    /// or chunk, so a drainer holding the job finishes first.
    #[test]
    fn generated_forget_legs_deletes_jobs_before_heads() {
        let surfaces =
            OwnerSurfaces::for_registry(&crate::SpiiceRegistry::new().freeze_or_panic_for_tests());
        let legs = surfaces.generated_forget_legs();
        let index = |table: &str| {
            legs.iter()
                .position(|(name, _)| *name == table)
                .unwrap_or_else(|| panic!("{table} is a generated forget leg"))
        };
        let jobs = index("proxiima_core.embedding_jobs");
        assert!(jobs < index("proxiima_core.embedding_heads"));
        assert!(jobs < index("proxiima_core.embeddings"));
    }
}

#[cfg(test)]
mod untransferable_schema_tests {
    use super::OwnerSurfaces;

    /// The set reads each schema's own `NotTransferable` declaration: the
    /// goal schema answers its declared reason, and a schema that
    /// transfers or that the registry does not carry answers nothing.
    #[test]
    fn a_schema_answers_the_reason_its_contract_declares() {
        let surfaces =
            OwnerSurfaces::for_registry(&crate::SpiiceRegistry::new().freeze_or_panic_for_tests());
        let why = surfaces
            .untransferable_schema("core/task-v1")
            .expect("the goal schema declares NotTransferable");
        assert!(why.starts_with("a goal series cannot change owner"));
        assert_eq!(surfaces.untransferable_schema("core/agent-note-v1"), None);
        assert_eq!(surfaces.untransferable_schema("nowhere/unknown-v1"), None);
    }
}

#[cfg(test)]
mod export_record_tests {
    use super::{OwnerExportPin, OwnerExportPinKind, OwnerExportRecord};

    #[test]
    fn pin_kind_labels_round_trip_and_match_serde() {
        for kind in [
            OwnerExportPinKind::Origin,
            OwnerExportPinKind::Reference,
            OwnerExportPinKind::Read,
        ] {
            assert_eq!(OwnerExportPinKind::from_label(kind.as_label()), Some(kind));
            assert_eq!(
                serde_json::to_value(kind).unwrap(),
                serde_json::Value::from(kind.as_label())
            );
        }
        assert_eq!(OwnerExportPinKind::from_label("Origin"), None);
        assert_eq!(OwnerExportPinKind::from_label("edge"), None);
    }

    /// A line is one sorted-key JSON object ending in a newline, and it
    /// parses back to the record it came from.
    #[test]
    fn a_jsonl_line_is_canonical_and_round_trips() {
        let pin = OwnerExportRecord::Pin(OwnerExportPin {
            source_t: uuid::Uuid::from_u128(1),
            target_t: uuid::Uuid::from_u128(2),
            kind: OwnerExportPinKind::Reference,
        });
        let line = pin.to_jsonl_line().unwrap();
        assert_eq!(
            line,
            b"{\"kind\":\"reference\",\"record\":\"pin\",\
              \"source_t\":\"00000000-0000-0000-0000-000000000001\",\
              \"target_t\":\"00000000-0000-0000-0000-000000000002\"}\n"
        );
        let back: OwnerExportRecord = serde_json::from_slice(&line).unwrap();
        assert_eq!(back, pin);

        let row = OwnerExportRecord::Row {
            table: "t.x".into(),
            row: serde_json::json!({"z": {"b": 1, "a": "line\nbreak"}, "a": 2}),
        };
        let line = row.to_jsonl_line().unwrap();
        assert_eq!(
            line,
            b"{\"record\":\"row\",\"row\":{\"a\":2,\"z\":{\"a\":\"line\\nbreak\",\"b\":1}},\
              \"table\":\"t.x\"}\n"
        );
        assert_eq!(line.split(|byte| *byte == b'\n').count(), 2);
        assert_eq!(
            serde_json::from_slice::<OwnerExportRecord>(&line).unwrap(),
            row
        );

        let empty = OwnerExportRecord::EmptySurface {
            table: "t.y".into(),
        };
        assert_eq!(
            empty.to_jsonl_line().unwrap(),
            b"{\"record\":\"empty_surface\",\"table\":\"t.y\"}\n"
        );
    }
}

#[cfg(test)]
mod vouched_content_erase_tests {
    use super::{OwnerMoves, VouchedContentErase, VouchedContentEraseError};
    use crate::{AuthzContext, ForwardedReach, OwnerId, UserId, WriterAttribution};

    fn cutoff() -> time::OffsetDateTime {
        time::OffsetDateTime::from_unix_timestamp(1_767_225_600).expect("a representable instant")
    }

    fn forwarded(owner: UserId, vouch: Option<&str>) -> AuthzContext {
        let context = AuthzContext::from_verified_forwarded_owner(
            UserId::new(uuid::Uuid::now_v7()),
            OwnerId::from(owner),
            ForwardedReach::WHOLE,
            WriterAttribution {
                by: owner.into_inner(),
                via: None,
            },
        );
        let mut claims = serde_json::Map::new();
        if let Some(vouch) = vouch {
            claims.insert("vouch".into(), serde_json::json!(vouch));
        }
        context.with_verified_claims(claims)
    }

    /// The content vouch names the forwarded owner; another vouch, none, or
    /// a context forwarding no owner names nobody.
    #[test]
    fn only_the_content_vouch_of_a_forwarded_owner_names_a_person() {
        let user = UserId::new(uuid::Uuid::now_v7());
        let vouched = VouchedContentErase::from_verified(
            &forwarded(user, Some("owner-content")),
            cutoff(),
            OwnerMoves::for_tests(3),
        )
        .expect("the content vouch");
        assert_eq!(
            (vouched.user_id(), vouched.cutoff(), vouched.moves().count()),
            (user, cutoff(), 3)
        );
        for vouch in [Some("owner-removal"), Some("retention"), None] {
            assert_eq!(
                VouchedContentErase::from_verified(
                    &forwarded(user, vouch),
                    cutoff(),
                    OwnerMoves::for_tests(3)
                ),
                Err(VouchedContentEraseError::NotVouched),
                "{vouch:?}"
            );
        }
        let unforwarded = AuthzContext::server_resolved_with_writer(
            crate::OwnerRoles::without_access(user),
            crate::AuthProvenance::HostBearer,
            WriterAttribution {
                by: user.into_inner(),
                via: None,
            },
        )
        .with_verified_claims(
            serde_json::json!({ "vouch": "owner-content" })
                .as_object()
                .cloned()
                .unwrap_or_default(),
        );
        assert_eq!(
            VouchedContentErase::from_verified(&unforwarded, cutoff(), OwnerMoves::for_tests(3)),
            Err(VouchedContentEraseError::NoForwardedOwner)
        );
    }

    /// The HTTP decision encoding binds store number and owner, round-trips
    /// canonical values, refuses malformed strings, and refuses mismatched
    /// store numbers or owners at the spring and at `VouchedContentErase`.
    #[test]
    fn http_decision_token_round_trips_and_enforces_store_and_owner_binding() {
        let owner = OwnerId::new(uuid::Uuid::now_v7());
        let other_owner = OwnerId::new(uuid::Uuid::now_v7());
        for store_number in [0_u16, 1, u16::MAX] {
            for count in [0_u64, 1, 42, u64::MAX] {
                let moves = OwnerMoves::for_tests(count);
                let decision = super::ContentEraseDecision::for_owner(store_number, owner, moves);
                let encoded = decision.encode();
                assert_eq!(
                    super::ContentEraseDecision::parse_for(&encoded, store_number, owner),
                    Ok(decision)
                );
                assert_eq!(
                    super::ContentEraseDecision::parse_for(
                        &encoded,
                        store_number.wrapping_add(1),
                        owner
                    ),
                    Err(super::InvalidContentDecision::WrongStore)
                );
                assert_eq!(
                    super::ContentEraseDecision::parse_for(&encoded, store_number, other_owner),
                    Err(super::InvalidContentDecision::WrongOwner)
                );
            }
        }
        let owner_upper = owner.to_string().to_uppercase();
        let owner_simple = owner.into_inner().simple().to_string();
        for bad in [
            String::new(),
            "0".into(),
            "v1:0".into(),
            format!("v2:0:{owner}:0"),
            format!("v1::{owner}:0"),
            format!("v1:00:{owner}:0"),
            format!("v1:65536:{owner}:0"),
            format!("v1:-1:{owner}:0"),
            "v1:0:not-a-uuid:0".into(),
            format!("v1:0:{owner_upper}:0"),
            format!("v1:0:{owner_simple}:0"),
            format!("v1:0:{owner}:"),
            format!("v1:0:{owner}:00"),
            format!("v1:0:{owner}:01"),
            format!("v1:0:{owner}:+1"),
            format!("v1:0:{owner}:-1"),
            format!("v1:0:{owner}: 1"),
            format!("v1:0:{owner}:1 "),
            format!(" v1:0:{owner}:1"),
            format!("v1:0:{owner}:abc"),
            format!("v1:0:{owner}:18446744073709551616"),
            format!("v1:0:{owner}:1:extra"),
        ] {
            assert_eq!(
                super::ContentEraseDecision::parse_for(&bad, 0, owner),
                Err(super::InvalidContentDecision::Malformed),
                "expected refusal for {bad:?}"
            );
        }

        // `VouchedContentErase::from_verified_decision` also refuses a bound
        // decision carrying another store or another owner.
        let authz = forwarded(owner.as_user(), Some("owner-content"));
        let good = super::ContentEraseDecision::for_owner(2, owner, OwnerMoves::for_tests(5));
        let vouched = VouchedContentErase::from_verified_decision(&authz, cutoff(), 2, good)
            .expect("matching bound decision");
        assert_eq!(vouched.bound_store(), Some(2));
        assert_eq!(vouched.moves().count(), 5);
        assert_eq!(
            VouchedContentErase::from_verified_decision(&authz, cutoff(), 3, good),
            Err(super::VouchedContentDecisionError::Decision(
                super::InvalidContentDecision::WrongStore
            ))
        );
        let wrong_owner =
            super::ContentEraseDecision::for_owner(2, other_owner, OwnerMoves::for_tests(5));
        assert_eq!(
            VouchedContentErase::from_verified_decision(&authz, cutoff(), 2, wrong_owner),
            Err(super::VouchedContentDecisionError::Decision(
                super::InvalidContentDecision::WrongOwner
            ))
        );
    }
}
