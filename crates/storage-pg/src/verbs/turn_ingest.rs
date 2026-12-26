//! Conversation turns, stored as one set: every statement here takes all of
//! them, so a batch costs the round trips of one turn. The order is the one
//! any other Fact is admitted in (`Proxiima.Admission.memoryWriteOrder`).

use proxiima_core::verbs::fact_ingest::{
    AuthorizedTurn, AuthorizedTurns, FactIngestOutcome, TurnConflict,
};
use proxiima_core::verbs::idempotency::{KeyVerdict, RequestKey};
use proxiima_core::{MemoryId, StorageError, WriteSpaces, new_memory_uuid};
use sqlx::{Postgres, Transaction};
use uuid::Uuid;

use super::memory_timeseries::{
    IngestReceipt, NewVersion, SharedColumns, claim_receipt, fact_occurrence, insert_versions,
    request_source, start_series, take_write_fences, validate_read_set,
};
use super::request_keys::{Judged, claim_requests, judge_requests};
use crate::PgStorage;
use crate::pg_enums::PgMemoryKind;
use crate::sidecars::NewSidecarRow;

/// Why a set of turns was not stored. The caller rolls back.
#[derive(Debug)]
pub(crate) enum Stop {
    Conflict(TurnConflict),
    Storage(StorageError),
}

impl From<StorageError> for Stop {
    fn from(error: StorageError) -> Self {
        Self::Storage(error)
    }
}

/// A turn and the ids it takes, minted under the fences of its write. Its
/// series is its own, so no other transaction can name either id.
struct NewTurn<'a> {
    turn: &'a AuthorizedTurn,
    handle: Uuid,
    t: Uuid,
}

impl NewTurn<'_> {
    fn outcome(&self) -> FactIngestOutcome {
        FactIngestOutcome {
            receipt_id: None,
            memory_id: MemoryId::new(self.t),
            idempotent_replay: false,
            cited_object_id: None,
            handle: self.handle,
            forgotten: false,
            displaced: None,
        }
    }
}

/// Store `turns` in the caller's transaction: one outcome per turn, in their
/// order.
pub(crate) async fn ingest_turns_in_tx(
    tx: &mut Transaction<'_, Postgres>,
    storage: &PgStorage,
    turns: &AuthorizedTurns,
    embedding_spaces: &WriteSpaces,
) -> Result<Vec<FactIngestOutcome>, Stop> {
    let owner = turns.owner_write_permit().owner();
    // The route revision lock comes before every other lock of the owner.
    let route =
        super::fact_embeddings::admit_route_revision_tx(tx, owner, embedding_spaces).await?;
    let outcomes = match replay_turns(tx, turns).await? {
        Some(replayed) => replayed,
        None => admit_turns(tx, storage, turns, embedding_spaces).await?,
    };
    route.persist(tx).await?;
    Ok(outcomes)
}

/// The answer of a set that only repeats stored turns, which takes no fence.
/// None when one of them is new: what the others repeat can be erased until
/// the fences are held, so then all of them are judged there.
async fn replay_turns(
    tx: &mut Transaction<'_, Postgres>,
    turns: &AuthorizedTurns,
) -> Result<Option<Vec<FactIngestOutcome>>, Stop> {
    let requests: Vec<&RequestKey> = turns.turns().iter().filter_map(request).collect();
    let judged = judge_requests(tx, turns.owner_write_permit().owner(), &requests).await?;
    Ok(replays(turns.turns(), judged)?.into_iter().collect())
}

async fn admit_turns(
    tx: &mut Transaction<'_, Postgres>,
    storage: &PgStorage,
    turns: &AuthorizedTurns,
    embedding_spaces: &WriteSpaces,
) -> Result<Vec<FactIngestOutcome>, Stop> {
    let minted = fence_turns(tx, storage, turns).await?;
    let replays = claim_turns(tx, turns, &minted).await?;
    let new: Vec<&NewTurn<'_>> = minted
        .iter()
        .zip(&replays)
        .filter_map(|(turn, replay)| replay.is_none().then_some(turn))
        .collect();
    if !new.is_empty() {
        write_turns(tx, storage, turns, &new).await?;
        let ts: Vec<Uuid> = new.iter().map(|turn| turn.t).collect();
        let owner_id = turns.owner_write_permit().owner().into_inner();
        let spaces = embedding_spaces.spaces();
        super::fact_embeddings::enqueue_embedding_jobs_in_tx(tx, owner_id, &ts, spaces).await?;
    }
    Ok(replays
        .into_iter()
        .zip(&minted)
        .map(|(replay, turn)| replay.unwrap_or_else(|| turn.outcome()))
        .collect())
}

fn request(turn: &AuthorizedTurn) -> Option<&RequestKey> {
    turn.draft().request.as_ref()
}

/// What each turn repeats, if anything. `judged` has one verdict per keyed
/// turn, in their order.
fn replays(
    turns: &[AuthorizedTurn],
    judged: Vec<Judged>,
) -> Result<Vec<Option<FactIngestOutcome>>, Stop> {
    let mut replays = vec![None; turns.len()];
    let keyed = turns.iter().zip(&mut replays).enumerate();
    let keyed = keyed.filter(|(_, (turn, _))| request(turn).is_some());
    for ((turn, (_, replay)), verdict) in keyed.zip(judged) {
        match verdict {
            Ok(KeyVerdict::Replay(stored)) => *replay = Some(stored.into()),
            Ok(KeyVerdict::Fresh) => {}
            Err(conflict) => return Err(Stop::Conflict(TurnConflict { turn, conflict })),
        }
    }
    Ok(replays)
}

/// Take the fences of the turns and mint their ids, then lock what the
/// caller's session read. The ids come after the fences, so an erase that
/// held them decided before the turns were admitted; they need no lock of
/// their own (`lock_prepared_memory_targets`).
async fn fence_turns<'a>(
    tx: &mut Transaction<'_, Postgres>,
    storage: &PgStorage,
    turns: &'a AuthorizedTurns,
) -> Result<Vec<NewTurn<'a>>, StorageError> {
    let (permit, turns) = (turns.owner_write_permit(), turns.turns());
    let scopes = turns.iter().filter_map(|turn| turn.payload().scope());
    let scopes = storage.scopes.targets(scopes)?;
    let sources = turns
        .iter()
        .map(AuthorizedTurn::draft)
        .flat_map(|draft| {
            draft
                .source_id
                .clone()
                .into_iter()
                .chain(request_source(draft))
        })
        .collect();
    take_write_fences(tx, permit.owner(), false, sources, &scopes).await?;
    let minted: Vec<NewTurn<'a>> = turns
        .iter()
        .map(|turn| NewTurn {
            turn,
            handle: new_memory_uuid(storage.store_number),
            t: new_memory_uuid(storage.store_number),
        })
        .collect();
    let mut targets: Vec<Uuid> = permit
        .reads()
        .reads()
        .local()
        .map(|(id, _)| id.into_inner())
        .collect();
    if !targets.is_empty() {
        targets.extend(minted.iter().map(|turn| turn.t));
        super::forget::lock_lifecycle_targets_tx(tx, &targets).await?;
    }
    Ok(minted)
}

/// Claim each turn's ledger rows, and answer the turns whose rows an earlier
/// admission holds.
async fn claim_turns(
    tx: &mut Transaction<'_, Postgres>,
    turns: &AuthorizedTurns,
    minted: &[NewTurn<'_>],
) -> Result<Vec<Option<FactIngestOutcome>>, Stop> {
    let owner = turns.owner_write_permit().owner();
    let claims: Vec<(&RequestKey, Uuid)> = minted
        .iter()
        .filter_map(|turn| Some((request(turn.turn)?, turn.t)))
        .collect();
    let judged = claim_requests(tx, owner, &claims).await?;
    let mut replays = replays(turns.turns(), judged)?;
    // A turn without a key claims its receipt, under a source of its own.
    let keyless = minted.iter().zip(&mut replays);
    for (turn, replay) in keyless.filter(|(turn, _)| request(turn.turn).is_none()) {
        let draft = turn.turn.draft();
        if let (Some(source_id), Some(key)) = (&draft.source_id, &draft.ingest_key) {
            let receipt = IngestReceipt {
                owner_id: owner.into_inner(),
                source_id,
                key,
                refs: &[],
                goal_refs: &[],
            };
            *replay = claim_receipt(tx, receipt, turn.t).await?;
        }
    }
    Ok(replays)
}

/// Write the rows of the new turns.
async fn write_turns(
    tx: &mut Transaction<'_, Postgres>,
    storage: &PgStorage,
    turns: &AuthorizedTurns,
    new: &[&NewTurn<'_>],
) -> Result<(), StorageError> {
    let permit = turns.owner_write_permit();
    let (Some(first), owner_id) = (new.first(), permit.owner().into_inner()) else {
        return Ok(());
    };
    let schema_id = first.turn.draft().schema_id.as_str();
    let sidecar_tables = storage
        .sidecars
        .tables_for_payloads(std::slice::from_ref(first.turn.payload()))?;
    let reads = validate_read_set(tx, permit.reads()).await?;
    let hashes = new
        .iter()
        .map(|turn| {
            super::content::hash_sidecar_payloads(std::slice::from_ref(turn.turn.payload()))
        })
        .collect::<Result<Vec<_>, _>>()?;
    let contents = super::content::ensure_contents(tx, owner_id, schema_id, &hashes).await?;
    let sketches: Vec<String> = new
        .iter()
        .map(|turn| {
            super::sketch::sketch_line(
                PgMemoryKind::Fact.into(),
                turn.turn.draft().rendered_text.as_deref(),
                std::slice::from_ref(turn.turn.payload()),
            )
        })
        .collect();
    let shared = SharedColumns {
        owner_id,
        writer: crate::owner_scope::require_owner_scope(permit.owner_scope())?.writer(),
        kind: PgMemoryKind::Fact,
        schema_id,
        origins: &[],
        refs: &[],
        goal_refs: &[],
        guided_by: &[],
        sidecar_tables: &sidecar_tables,
        forked_from: None,
        read_pins: &reads.local,
    };
    let versions: Vec<NewVersion<'_>> = new
        .iter()
        .zip(contents)
        .zip(&sketches)
        .map(|((turn, content_id), sketch)| {
            let draft = turn.turn.draft();
            NewVersion {
                handle: turn.handle,
                t: turn.t,
                source_id: draft.source_id.as_deref(),
                ingest_key: draft.ingest_key.as_deref(),
                blob_id: None,
                content_id: Some(content_id),
                occurred_at: Some(fact_occurrence(draft, turn.t)),
                lexical_language: draft.lexical_language.as_deref(),
                sketch,
            }
        })
        .collect();
    start_series(tx, shared, &versions).await?;
    insert_versions(tx, shared, &versions, &reads.other_store).await?;
    let rows: Vec<NewSidecarRow<'_>> = new
        .iter()
        .map(|turn| NewSidecarRow {
            memory_id: MemoryId::new(turn.t),
            payload: turn.turn.payload(),
            language: turn.turn.draft().lexical_language.as_deref(),
        })
        .collect();
    storage.sidecars.insert_memory_sidecars(tx, &rows).await
}
