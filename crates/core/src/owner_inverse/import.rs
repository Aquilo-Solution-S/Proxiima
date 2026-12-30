//! The owner export read back: one stream, parsed and checked whole against
//! this store's declarations before storage writes any of it.
//!
//! The stream is the spring. Everything here is the one parse of it:
//! [`OwnerExportStream::parse`] checks the record sequence, and
//! `OwnerImport::stage` checks it against the declared surfaces. What a
//! surface's rows become is its [`ImportRule`]; nothing here names a table.

use std::collections::{BTreeMap, BTreeSet};

use serde_json::{Map, Value};
use uuid::Uuid;

use super::files::{FilePlacements, ImportFile, StreamUploads};
use super::{
    OwnerExportHeader, OwnerExportPin, OwnerExportRecord, OwnerExportTarget, OwnerExportTrailer,
    OwnerSurfaces,
};
use crate::spiice::{ImportRule, KeyShape, Surface};
use crate::{OwnerId, UserId};

/// The trailer key the pin count is reported under.
pub const EDGES_COUNT_KEY: &str = "edges";

/// Why an owner import was refused. Nothing was written.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum OwnerImportRefusal {
    /// A line is not a record of the closed set: malformed JSON, or a
    /// record or pin kind the format does not have.
    #[error("line {line} is not an owner export record: {reason}")]
    NotARecord { line: usize, reason: String },
    #[error("the stream does not end with a newline-terminated line")]
    UnterminatedLine,
    #[error("the stream does not start with a header")]
    NoHeader,
    #[error("the stream has no trailer, so it was cut")]
    NoTrailer,
    #[error("line {line} follows the trailer, repeats the header or puts a row after the pins")]
    OutOfPlace { line: usize },
    #[error("surface {table} is streamed in two places")]
    SplitSurface { table: String },
    #[error("the trailer counts {trailer:?} differ from the stream's {streamed:?}")]
    CountMismatch {
        trailer: BTreeMap<String, usize>,
        streamed: BTreeMap<String, usize>,
    },
    #[error("the header names owner {owner}, and its target another")]
    HeaderOwnerMismatch { owner: OwnerId },
    #[error("the stream holds rows of {table}, a surface this store does not carry")]
    UndeclaredSurface { table: String },
    #[error("the stream holds rows of {table}, which an import refuses: {why}")]
    RefusedSurface { table: String, why: &'static str },
    #[error("the stream holds memories of schema {schema}, which this store does not register")]
    UnregisteredSchema { schema: String },
    #[error("a row of {table} belongs to another owner, or to none the stream holds")]
    ForeignRow { table: String },
    #[error("the stream's ids were minted under store number {stream}, this store's is {store}")]
    StoreNumber { stream: u16, store: u16 },
    #[error("{id} was minted under another store number than the stream's")]
    ForeignId { id: Uuid },
    /// An imported mint floor exceeds the clock skew allowed by
    /// `Proxiima.Identity.importIdTimeAllowed`.
    #[error(
        "{id} is more than {} minutes ahead of the database clock",
        crate::OCCURRED_AT_FUTURE_BOUND.whole_minutes()
    )]
    FutureId { id: Uuid },
    #[error("pin from {source_t} starts at no version the stream holds")]
    PinOutsideStream { source_t: Uuid },
    #[error("the pins the rows project differ from the stream's pin records")]
    PinsDisagree,
    #[error("owner {owner} was removed from this store")]
    OwnerRemoved { owner: OwnerId },
    /// The host's goal-head port refused the Goal series the import brings
    /// (`Proxiima.Goals.headRefusalAnswer`).
    #[error("the host refused the imported Goal heads: {detail}")]
    GoalHeadsRefused { detail: String },
    #[error("this store holds no owner {owner} of the stream's kind")]
    OwnerKindDiffers { owner: OwnerId },
    #[error("the stream is of the group {owner}, and only a person's space goes to another person")]
    GroupForPerson { owner: OwnerId },
    #[error("a row of {table} names {column}, a column this store does not have")]
    UnknownColumn { table: String, column: String },
    #[error("a row of {table} names {column}, a column its export does not carry")]
    UndeclaredColumn { table: String, column: String },
    #[error("the stream's pins and series form a cycle, so no order admits its versions")]
    NoReplayOrder,
    #[error("a row of {table} lacks {column}, a column its export carries")]
    MissingColumn { table: String, column: String },
    #[error("a row of {table} holds a value of {column} this store cannot read")]
    BadValue { table: String, column: String },
    #[error("a row of {table} breaks the store's rule {rule}")]
    BrokenRule { table: String, rule: String },
    /// A row the store refused as it was written, by the store's own
    /// constraint or trigger, inside the import's one transaction.
    #[error("the store refused a row of {table}: {by}")]
    RowRefused { table: String, by: RowRefusal },
    #[error("a row of {table} names in {column} a row the stream does not carry")]
    UnresolvedReference { table: String, column: String },
    /// A completed upload names an object no object store placed: the
    /// stream came without its archive's files.
    #[error("the stream names the file {blob_id}, and no object store here placed it")]
    UnplacedFile { blob_id: Uuid },
    /// A placed object's key waits in the purge queue
    /// (`Proxiima.ObjectMaintenance.purgeOrder`): the purge would remove
    /// the bytes the import's receipts name.
    #[error("the object {object_key} this import placed is owed for purge")]
    ObjectOwed { object_key: String },
    /// A placed object was gone when the import committed.
    #[error("the object {object_key} this import placed is no longer in the object store")]
    ObjectAbsent { object_key: String },
    #[error("this store already holds the series {handle}")]
    SeriesHeld {
        handle: Uuid,
        /// The stored owner when the colliding surface carries one.
        owner: Option<OwnerId>,
    },
    /// Also what a second owner meets when its memories and those of an
    /// owner imported before it pin each other's: one import per owner does
    /// not take two such owners into one store.
    #[error(
        "a pin names {target}, which this store holds or erased and the stream does not \
         carry; two owners whose memories pin each other's are not imported into one store \
         one after the other"
    )]
    PinTargetHeld { target: Uuid },
    /// The same limit, met from the other side.
    #[error(
        "{target} is a version of the stream that a row here already pins as an endpoint; \
         two owners whose memories pin each other's are not imported into one store one \
         after the other"
    )]
    PinnedAsEndpoint { target: Uuid },
}

/// What the store's own constraints and triggers said about a row an import
/// wrote. The database is their one home; the import names which of them
/// refused, and anything else the database raises stays a storage fault.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum RowRefusal {
    #[error("a second row under the key {constraint}")]
    Duplicate { constraint: String },
    #[error("a reference {constraint} to no row")]
    Reference { constraint: String },
    #[error("the check {constraint}")]
    Check { constraint: String },
    #[error("no value for the required column {column}")]
    Required { column: String },
    #[error("the store's rule {}", .rule.name())]
    Rule { rule: crate::StorageRule },
}

/// One owner export stream whose record sequence is complete and whose
/// counts agree, not yet checked against any store's declarations.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OwnerExportStream {
    header: OwnerExportHeader,
    /// Every streamed surface in stream order, with its rows in stream
    /// order; a surface that streamed its empty marker has no rows.
    surfaces: Vec<(String, Vec<Value>)>,
    pins: Vec<OwnerExportPin>,
    trailer: OwnerExportTrailer,
    /// Who the import writes for, when it is not the header's owner.
    recipient: Option<UserId>,
}

impl OwnerExportStream {
    /// Parse one JSON Lines owner export and check its sequence: a header,
    /// each surface's rows or empty marker in one place, the pins, then a
    /// trailer whose counts are the stream's.
    ///
    /// # Errors
    ///
    /// The [`OwnerImportRefusal`] naming why the bytes are not one complete
    /// stream.
    pub fn parse(bytes: &[u8]) -> Result<Self, OwnerImportRefusal> {
        if !bytes.is_empty() && !bytes.ends_with(b"\n") {
            return Err(OwnerImportRefusal::UnterminatedLine);
        }
        let mut header = None;
        let mut trailer = None;
        let mut surfaces: Vec<(String, Vec<Value>)> = Vec::new();
        let mut pins = Vec::new();
        for (index, line) in bytes.split_inclusive(|byte| *byte == b'\n').enumerate() {
            let record: OwnerExportRecord =
                serde_json::from_slice(line).map_err(|err| OwnerImportRefusal::NotARecord {
                    line: index,
                    reason: err.to_string(),
                })?;
            if trailer.is_some() {
                return Err(OwnerImportRefusal::OutOfPlace { line: index });
            }
            match record {
                OwnerExportRecord::Header(value) if index == 0 => header = Some(value),
                OwnerExportRecord::Header(_) => {
                    return Err(OwnerImportRefusal::OutOfPlace { line: index });
                }
                _ if index == 0 => return Err(OwnerImportRefusal::NoHeader),
                OwnerExportRecord::Row { .. } | OwnerExportRecord::EmptySurface { .. }
                    if !pins.is_empty() =>
                {
                    return Err(OwnerImportRefusal::OutOfPlace { line: index });
                }
                OwnerExportRecord::Row { table, row } => {
                    streamed_surface(&mut surfaces, table)?.push(row);
                }
                OwnerExportRecord::EmptySurface { table } => {
                    if !streamed_surface(&mut surfaces, table.clone())?.is_empty() {
                        return Err(OwnerImportRefusal::SplitSurface { table });
                    }
                }
                OwnerExportRecord::Pin(pin) => pins.push(pin),
                OwnerExportRecord::Trailer(value) => trailer = Some(value),
            }
        }
        let header = header.ok_or(OwnerImportRefusal::NoHeader)?;
        let trailer = trailer.ok_or(OwnerImportRefusal::NoTrailer)?;
        let mut streamed: BTreeMap<String, usize> = surfaces
            .iter()
            .map(|(table, rows)| (table.clone(), rows.len()))
            .collect();
        streamed.insert(EDGES_COUNT_KEY.to_owned(), pins.len());
        if streamed != trailer.counts {
            return Err(OwnerImportRefusal::CountMismatch {
                trailer: trailer.counts,
                streamed,
            });
        }
        if header.target.owner() != header.owner {
            return Err(OwnerImportRefusal::HeaderOwnerMismatch {
                owner: header.owner,
            });
        }
        Ok(Self {
            header,
            surfaces,
            pins,
            trailer,
            recipient: None,
        })
    }

    /// The same stream, imported for `person`, whose ID here is another one
    /// than the exported owner's. The owner of every row and every writer who
    /// was that owner become `person`. Texts, versions, sessions and other
    /// writers stay as they are.
    ///
    /// # Errors
    ///
    /// [`OwnerImportRefusal::GroupForPerson`] when the stream is a group's.
    pub fn for_person(self, person: UserId) -> Result<Self, OwnerImportRefusal> {
        match self.header.target {
            OwnerExportTarget::GroupOwner { .. } => Err(OwnerImportRefusal::GroupForPerson {
                owner: self.header.owner,
            }),
            OwnerExportTarget::PersonalOwner { .. } => Ok(Self {
                recipient: Some(person),
                ..self
            }),
        }
    }

    /// The stream's first line. It names the exported owner, whoever the
    /// import writes for.
    #[must_use]
    pub const fn header(&self) -> &OwnerExportHeader {
        &self.header
    }

    /// Every streamed surface in stream order, with its rows.
    #[must_use]
    pub fn surfaces(&self) -> &[(String, Vec<Value>)] {
        &self.surfaces
    }

    /// The rows streamed for `table`, or none.
    #[must_use]
    pub fn rows(&self, table: &str) -> &[Value] {
        self.surfaces
            .iter()
            .find(|(streamed, _)| streamed == table)
            .map_or(&[], |(_, rows)| rows.as_slice())
    }

    #[must_use]
    pub fn pins(&self) -> &[OwnerExportPin] {
        &self.pins
    }

    #[must_use]
    pub const fn trailer(&self) -> &OwnerExportTrailer {
        &self.trailer
    }

    /// Whether a completed upload receipt of the stream names a file, whose
    /// bytes an import places in an object store.
    #[must_use]
    pub fn names_files(&self) -> bool {
        self.rows(crate::spiice::spiice0::UPLOADS_TABLE)
            .iter()
            .any(super::files::is_completed)
    }
}

/// The rows of `table`, which must continue the surface streamed last or
/// start a new one.
fn streamed_surface(
    surfaces: &mut Vec<(String, Vec<Value>)>,
    table: String,
) -> Result<&mut Vec<Value>, OwnerImportRefusal> {
    if surfaces.last().is_none_or(|(last, _)| *last != table) {
        if surfaces.iter().any(|(streamed, _)| *streamed == table) {
            return Err(OwnerImportRefusal::SplitSurface { table });
        }
        surfaces.push((table, Vec::new()));
    }
    let (_, rows) = surfaces.last_mut().expect("pushed or continued above");
    Ok(rows)
}

/// One surface's rows as an import takes them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StagedSurface {
    surface: Surface,
    rows: Vec<Map<String, Value>>,
}

impl StagedSurface {
    /// The declaration the rows were checked against.
    #[must_use]
    pub const fn surface(&self) -> &Surface {
        &self.surface
    }

    /// The rows, as the stream holds them.
    #[must_use]
    pub fn rows(&self) -> &[Map<String, Value>] {
        &self.rows
    }

    pub(super) fn rows_mut(&mut self) -> &mut Vec<Map<String, Value>> {
        &mut self.rows
    }

    /// Whether each row is a version of a memory or goal series: the
    /// surface is its own key's home.
    #[must_use]
    pub fn is_series(&self) -> bool {
        series_column(&self.surface).is_some()
    }
}

/// The column holding a series version's `t`, when `surface` is the home of
/// its own key: the memory and goal series, read off their declarations.
#[must_use]
pub fn series_column(surface: &Surface) -> Option<&'static str> {
    match surface.key {
        KeyShape::MemoryT { .. } | KeyShape::GoalT { .. } => surface
            .key
            .home()
            .filter(|(home, _, _)| *home == surface.table)
            .map(|(_, column, _)| column),
        _ => None,
    }
}

/// What a staged import and the import it becomes share: the stream's
/// checked rows and what was read off them.
#[derive(Debug, Clone, PartialEq, Eq)]
struct ImportRows {
    header: OwnerExportHeader,
    staged: Vec<StagedSurface>,
    left: Vec<StagedSurface>,
    pins: Vec<OwnerExportPin>,
    versions: BTreeSet<Uuid>,
    endpoints: BTreeSet<Uuid>,
    replay: BTreeMap<Uuid, usize>,
}

/// One owner's stream, checked whole against this store's declarations,
/// whose files no object store has placed yet. [`Self::place`] gives the
/// [`OwnerImport`] storage writes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct StagedOwnerImport {
    rows: ImportRows,
    uploads: Option<StreamUploads>,
}

impl StagedOwnerImport {
    pub(crate) const fn target(&self) -> &OwnerExportTarget {
        &self.rows.header.target
    }

    /// The objects the stream's completed uploads name, one per object,
    /// each to be placed in the engine's object store from the archive's
    /// `files/<blob_id>` entry.
    pub(crate) fn files(&self) -> &[ImportFile] {
        self.uploads.as_ref().map_or(&[], StreamUploads::files)
    }

    /// The import with each completed upload written at its object's place
    /// and the receipts that never completed left out.
    ///
    /// # Errors
    ///
    /// [`OwnerImportRefusal::UnplacedFile`] for an object of [`Self::files`]
    /// that `placements` does not place.
    pub(crate) fn place(
        self,
        placements: &FilePlacements,
    ) -> Result<OwnerImport, OwnerImportRefusal> {
        let Self { mut rows, uploads } = self;
        if let Some(uploads) = uploads {
            let (completed, never_completed) = uploads.placed(placements)?;
            if !completed.rows.is_empty() {
                rows.staged.push(completed);
            }
            if !never_completed.rows.is_empty() {
                rows.left.push(never_completed);
            }
        }
        Ok(OwnerImport { rows })
    }
}

/// One owner's stream, checked whole against this store's declarations and
/// with its files placed: the only input
/// [`crate::storage_ports::OwnerInversePort::import_owner`] takes. Only the
/// engine builds one, from the objects its object store placed:
///
/// ```compile_fail
/// # use proxiima_core::owner_inverse::{OwnerExportStream, OwnerImport, OwnerSurfaces};
/// # fn forge(stream: OwnerExportStream, surfaces: &OwnerSurfaces) {
/// let _ = OwnerImport::stage(stream, surfaces, 1);
/// # }
/// ```
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OwnerImport {
    rows: ImportRows,
}

impl OwnerImport {
    /// Check `stream` against `surfaces` and this store's number: every
    /// populated surface is declared and taken, left or refused by its
    /// [`ImportRule`]; every row is the header owner's, through its owner
    /// column or through its key; every memory's schema is registered;
    /// every version id carries the stream's store number, which is this
    /// store's; and every pin starts at a version the stream holds.
    ///
    /// A pin target the stream does not hold is an endpoint: storage admits
    /// it only when this store holds nothing under that id either.
    ///
    /// # Errors
    ///
    /// The first [`OwnerImportRefusal`] the stream meets.
    pub(crate) fn stage(
        stream: OwnerExportStream,
        surfaces: &OwnerSurfaces,
        store_number: u16,
    ) -> Result<StagedOwnerImport, OwnerImportRefusal> {
        let OwnerExportStream {
            mut header,
            surfaces: streamed,
            pins,
            trailer: _,
            recipient,
        } = stream;
        if header.store_number != store_number {
            return Err(OwnerImportRefusal::StoreNumber {
                stream: header.store_number,
                store: store_number,
            });
        }
        let mut staged = Vec::new();
        for (table, rows) in streamed {
            if rows.is_empty() {
                continue;
            }
            let Some(surface) = surfaces
                .surface(&table)
                .filter(|surface| surface.import.reads_rows())
            else {
                return Err(OwnerImportRefusal::UndeclaredSurface { table });
            };
            if let ImportRule::Refused { why } = surface.import {
                return Err(OwnerImportRefusal::RefusedSurface { table, why });
            }
            let rows = rows
                .into_iter()
                .map(|row| match row {
                    Value::Object(row) => Ok(row),
                    _ => Err(OwnerImportRefusal::ForeignRow {
                        table: table.clone(),
                    }),
                })
                .collect::<Result<Vec<_>, _>>()?;
            if let crate::spiice::ExportRule::Allowlist(fields) = surface.export
                && let Some(column) = rows
                    .iter()
                    .flat_map(Map::keys)
                    .find(|column| !fields.contains(&column.as_str()))
            {
                return Err(OwnerImportRefusal::UndeclaredColumn {
                    table,
                    column: column.clone(),
                });
            }
            staged.push(StagedSurface { surface, rows });
        }
        check_owner(&staged, surfaces, header.owner)?;
        if let Some(person) = recipient {
            hand_over(&mut staged, header.owner, person);
            header.owner = OwnerId::from(person);
            header.target = OwnerExportTarget::PersonalOwner { user_id: person };
        }
        let versions = series_versions(&staged, surfaces, header.store_number)?;
        check_version_keys(&staged, &versions)?;
        let endpoints = endpoints(&pins, &versions)?;
        let replay = replay_order(&staged, &pins, &versions)?;
        let uploads = super::files::split_uploads(&mut staged)?;
        let (left, staged) = left_out(staged, &versions);
        Ok(StagedOwnerImport {
            rows: ImportRows {
                header,
                staged,
                left,
                pins,
                versions,
                endpoints,
                replay,
            },
            uploads,
        })
    }

    /// The stream's header, naming the owner the import writes for.
    #[must_use]
    pub const fn header(&self) -> &OwnerExportHeader {
        &self.rows.header
    }

    /// The owner the import writes for: the stream's, or the person it was
    /// handed to ([`OwnerExportStream::for_person`]).
    #[must_use]
    pub fn owner(&self) -> OwnerId {
        self.rows.header.owner
    }

    #[must_use]
    pub const fn target(&self) -> &OwnerExportTarget {
        &self.rows.header.target
    }

    /// The surfaces whose rows are written, in stream order.
    #[must_use]
    pub fn taken(&self) -> &[StagedSurface] {
        &self.rows.staged
    }

    /// The rows read like every other but left out and counted: storage
    /// reads them through its row contract and writes none of them. The
    /// upload receipts that never completed are among them.
    #[must_use]
    pub fn left(&self) -> &[StagedSurface] {
        &self.rows.left
    }

    /// The stream's pins.
    #[must_use]
    pub fn pins(&self) -> &[OwnerExportPin] {
        &self.rows.pins
    }

    /// Every memory and goal version `t` the stream holds.
    #[must_use]
    pub const fn versions(&self) -> &BTreeSet<Uuid> {
        &self.rows.versions
    }

    /// Check every ID that can advance the shared generator against the
    /// import transaction's database clock (`Proxiima.Identity.importIdTimeAllowed`).
    /// A pin endpoint alone never supplies a version or an erase witness.
    ///
    /// # Errors
    ///
    /// A missing or unreadable erase bound, or [`OwnerImportRefusal::FutureId`]
    /// naming the greatest floor if it lies too far ahead.
    pub fn check_mint_floor(
        &self,
        database_now: time::OffsetDateTime,
    ) -> Result<(), OwnerImportRefusal> {
        // The timestamp leads the UUID, so bounding the greatest ID bounds
        // every version (including forgotten ones) and every erase bound.
        let mut floor = self.versions().last().copied();
        let (table, column) = crate::spiice::spiice0::CONVERSATION_ERASE_BOUND;
        for row in self
            .taken()
            .iter()
            .filter(|staged| staged.surface.table == table)
            .flat_map(StagedSurface::rows)
        {
            let Some(id) = uuid_field(row, column) else {
                let table = table.to_owned();
                let column = column.to_owned();
                return Err(if row.contains_key(&column) {
                    OwnerImportRefusal::BadValue { table, column }
                } else {
                    OwnerImportRefusal::MissingColumn { table, column }
                });
            };
            floor = floor.max(Some(id));
        }
        if let Some(id) = floor
            && crate::memory_uuid::created_at(id) > database_now + crate::OCCURRED_AT_FUTURE_BOUND
        {
            return Err(OwnerImportRefusal::FutureId { id });
        }
        Ok(())
    }

    /// The pin targets the stream does not hold.
    #[must_use]
    pub const fn endpoints(&self) -> &BTreeSet<Uuid> {
        &self.rows.endpoints
    }

    /// Where version `t` falls in the order the store admits the stream's
    /// versions in: after every version it pins and every earlier version of
    /// its series.
    #[must_use]
    pub fn replay_rank(&self, t: Uuid) -> Option<usize> {
        self.rows.replay.get(&t).copied()
    }

    /// The series handles the stream holds versions of.
    #[must_use]
    pub fn series_handles(&self) -> BTreeSet<Uuid> {
        self.rows
            .staged
            .iter()
            .filter(|surface| surface.is_series())
            .flat_map(|surface| surface.rows.iter())
            .filter_map(|row| uuid_field(row, SERIES_HANDLE_COLUMN))
            .collect()
    }
}

/// The versions of the stream in an order the store admits them in: each
/// after the versions its pins name and after the earlier versions of its
/// series, ties broken by `t`. The order the source wrote them in is one such
/// order; `t` alone is not, since ids are minted per process.
fn replay_order(
    staged: &[StagedSurface],
    pins: &[OwnerExportPin],
    versions: &BTreeSet<Uuid>,
) -> Result<BTreeMap<Uuid, usize>, OwnerImportRefusal> {
    let mut series: BTreeMap<Uuid, Vec<Uuid>> = BTreeMap::new();
    for surface in staged.iter().filter(|surface| surface.is_series()) {
        let column = series_column(&surface.surface).unwrap_or(SERIES_HANDLE_COLUMN);
        for row in &surface.rows {
            if let (Some(handle), Some(t)) = (
                uuid_field(row, SERIES_HANDLE_COLUMN),
                uuid_field(row, column),
            ) {
                series.entry(handle).or_default().push(t);
            }
        }
    }
    let mut after: BTreeMap<Uuid, BTreeSet<Uuid>> = BTreeMap::new();
    for ts in series.values_mut() {
        ts.sort_unstable();
        for pair in ts.windows(2) {
            after.entry(pair[0]).or_default().insert(pair[1]);
        }
    }
    for pin in pins {
        if pin.target_t != pin.source_t && versions.contains(&pin.target_t) {
            after.entry(pin.target_t).or_default().insert(pin.source_t);
        }
    }
    let mut waiting: BTreeMap<Uuid, usize> = versions.iter().map(|t| (*t, 0)).collect();
    for t in after.values().flatten() {
        *waiting.entry(*t).or_default() += 1;
    }
    let mut ready: BTreeSet<Uuid> = waiting
        .iter()
        .filter(|(_, count)| **count == 0)
        .map(|(t, _)| *t)
        .collect();
    let mut order = BTreeMap::new();
    while let Some(t) = ready.pop_first() {
        order.insert(t, order.len());
        for next in after.get(&t).into_iter().flatten() {
            let count = waiting.entry(*next).or_default();
            *count -= 1;
            if *count == 0 {
                ready.insert(*next);
            }
        }
    }
    if order.len() == waiting.len() {
        Ok(order)
    } else {
        Err(OwnerImportRefusal::NoReplayOrder)
    }
}

/// The column every memory and goal version names its series under.
pub const SERIES_HANDLE_COLUMN: &str = "handle";

fn uuid_field(row: &Map<String, Value>, column: &str) -> Option<Uuid> {
    row.get(column)?.as_str()?.parse().ok()
}

/// Every row is the owner's: through its own owner column where the export
/// carries it, else through its key's home row in the stream, or through the
/// rows the home is derived from when the home is not carried.
fn check_owner(
    staged: &[StagedSurface],
    surfaces: &OwnerSurfaces,
    owner: OwnerId,
) -> Result<(), OwnerImportRefusal> {
    for surface in staged {
        let table = surface.surface.table;
        let foreign = || OwnerImportRefusal::ForeignRow {
            table: table.to_owned(),
        };
        if let Some(column) = surface.surface.owner_column {
            let owners = |row: &Map<String, Value>| {
                !row.contains_key(column) || uuid_field(row, column) == Some(owner.into_inner())
            };
            if !surface.rows.iter().all(owners) {
                return Err(foreign());
            }
            continue;
        }
        let Some((home, home_column, key_column)) = surface.surface.key.home() else {
            return Err(foreign());
        };
        // A home the stream does not carry is reached through the surface
        // its export derives it from, which carries the same column.
        let home = match surfaces.surface(home).map(|declared| declared.export) {
            Some(crate::spiice::ExportRule::DerivedFrom { source, .. }) => source,
            _ => home,
        };
        let reachable: BTreeSet<String> = staged
            .iter()
            .filter(|candidate| candidate.surface.table == home)
            .flat_map(|candidate| candidate.rows.iter())
            .filter_map(|row| row.get(home_column))
            .map(Value::to_string)
            .collect();
        if surface.rows.iter().any(|row| {
            row.get(key_column)
                .is_none_or(|key| !reachable.contains(&key.to_string()))
        }) {
            return Err(foreign());
        }
    }
    Ok(())
}

/// Where core's own tables are, and the columns there that say who wrote a
/// row: a memory or a Goal, and the original of a decision's sentence. In a
/// spiice's table such a name means what the spiice says.
const CORE_TABLES: &str = "proxiima_core.";
const WRITER_COLUMNS: [&str; 2] = ["by", "noted_by"];

/// Name `to` as the owner of every row, and as its writer where `from` wrote
/// it. A session (`via`), an ID and a text stay, whatever they hold.
fn hand_over(staged: &mut [StagedSurface], from: OwnerId, to: UserId) {
    let person = Value::String(to.into_inner().to_string());
    for StagedSurface { surface, rows } in staged {
        // A core sidecar has no owner column, and its columns are its payload's.
        let Some(owner_column) = surface.owner_column else {
            continue;
        };
        let writers: &[&str] = if surface.table.starts_with(CORE_TABLES) {
            &WRITER_COLUMNS
        } else {
            &[]
        };
        for row in rows {
            if let Some(owner) = row.get_mut(owner_column) {
                owner.clone_from(&person);
            }
            for column in writers {
                if uuid_field(row, column) == Some(from.into_inner()) {
                    row.insert((*column).to_owned(), person.clone());
                }
            }
        }
    }
}

/// The rows an import reads and leaves out, and the rows it writes.
fn left_out(
    staged: Vec<StagedSurface>,
    versions: &BTreeSet<Uuid>,
) -> (Vec<StagedSurface>, Vec<StagedSurface>) {
    let (mut left, mut taken) = (Vec::new(), Vec::new());
    for StagedSurface { surface, rows } in staged {
        let (written, other): (Vec<_>, Vec<_>) =
            rows.into_iter().partition(|row| match surface.import {
                ImportRule::Left { .. } => false,
                ImportRule::TakenWithVersion { column, .. } => {
                    uuid_field(row, column).is_some_and(|t| versions.contains(&t))
                }
                ImportRule::Taken
                | ImportRule::Refused { .. }
                | ImportRule::Rebuilt(_)
                | ImportRule::NotWritten { .. } => true,
            });
        for (to, rows) in [(&mut left, other), (&mut taken, written)] {
            if !rows.is_empty() {
                to.push(StagedSurface { surface, rows });
            }
        }
    }
    (left, taken)
}

/// Every row keyed by a memory or goal version names one the stream holds:
/// an owner column says whose the row is, not whose version it hangs on.
fn check_version_keys(
    staged: &[StagedSurface],
    versions: &BTreeSet<Uuid>,
) -> Result<(), OwnerImportRefusal> {
    for surface in staged {
        if series_column(&surface.surface).is_some() {
            continue;
        }
        let (KeyShape::MemoryT { column }
        | KeyShape::GoalT { column }
        | KeyShape::EntityT { column }) = surface.surface.key
        else {
            continue;
        };
        if surface
            .rows
            .iter()
            .any(|row| uuid_field(row, column).is_none_or(|t| !versions.contains(&t)))
        {
            return Err(OwnerImportRefusal::ForeignRow {
                table: surface.surface.table.to_owned(),
            });
        }
    }
    Ok(())
}

/// Every memory and goal version the stream holds, each checked for a
/// registered schema and the stream's store number.
fn series_versions(
    staged: &[StagedSurface],
    surfaces: &OwnerSurfaces,
    store_number: u16,
) -> Result<BTreeSet<Uuid>, OwnerImportRefusal> {
    let mut versions = BTreeSet::new();
    for surface in staged {
        let Some(column) = series_column(&surface.surface) else {
            continue;
        };
        for row in &surface.rows {
            let Some(t) = uuid_field(row, column) else {
                return Err(OwnerImportRefusal::ForeignRow {
                    table: surface.surface.table.to_owned(),
                });
            };
            if crate::memory_store_number(t) != store_number {
                return Err(OwnerImportRefusal::ForeignId { id: t });
            }
            if let Some(schema) = row.get("schema_id").and_then(Value::as_str)
                && !surfaces.is_registered_schema(schema)
            {
                return Err(OwnerImportRefusal::UnregisteredSchema {
                    schema: schema.to_owned(),
                });
            }
            versions.insert(t);
        }
    }
    Ok(versions)
}

/// The pin targets outside the stream. Every pin must start inside it.
fn endpoints(
    pins: &[OwnerExportPin],
    versions: &BTreeSet<Uuid>,
) -> Result<BTreeSet<Uuid>, OwnerImportRefusal> {
    let mut endpoints = BTreeSet::new();
    for pin in pins {
        if !versions.contains(&pin.source_t) {
            return Err(OwnerImportRefusal::PinOutsideStream {
                source_t: pin.source_t,
            });
        }
        if !versions.contains(&pin.target_t) {
            endpoints.insert(pin.target_t);
        }
    }
    Ok(endpoints)
}

/// What an import wrote, per surface, and what it checked and left out.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct OwnerImportReceipt {
    pub owner: OwnerId,
    /// Rows written per surface, the rebuilt ones included.
    pub written: BTreeMap<String, u64>,
    /// Rows checked and left out per surface ([`ImportRule::Left`]).
    pub left: BTreeMap<String, u64>,
    /// Pin targets the stream did not hold, kept as unavailable endpoints.
    pub endpoints: u64,
}

/// The answer of an import: written whole, or refused with nothing written.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OwnerImportOutcome {
    Imported(OwnerImportReceipt),
    Refused(OwnerImportRefusal),
}

/// Why [`crate::Engine::import_owner`] did not import.
#[derive(Debug, Clone, thiserror::Error)]
pub enum OwnerImportError {
    /// The stream or the store refused it by name; nothing was written.
    #[error(transparent)]
    Refused(OwnerImportRefusal),
    /// The engine refused the caller, or could not read the source.
    #[error(transparent)]
    Admission(crate::error::ProtocolError),
    /// Storage failed; nothing was committed.
    #[error(transparent)]
    Storage(crate::storage::StorageError),
}

/// Non-forgeable authorization for one owner import. The engine mints it
/// after the authority port granted the stream's owner.
#[derive(Debug)]
pub struct ImportAuthorization {
    target: OwnerExportTarget,
    _private: super::private::Seal,
}

impl ImportAuthorization {
    pub(crate) const fn new(target: OwnerExportTarget) -> Self {
        Self {
            target,
            _private: super::private::Seal,
        }
    }

    /// The owner the import may write for.
    #[must_use]
    pub const fn target(&self) -> &OwnerExportTarget {
        &self.target
    }

    /// Test-only constructor. Engine remains the production mint.
    #[cfg(any(test, feature = "testkit"))]
    #[must_use]
    pub const fn new_for_tests(target: OwnerExportTarget) -> Self {
        Self::new(target)
    }
}

#[cfg(test)]
#[path = "import_tests.rs"]
mod tests;
