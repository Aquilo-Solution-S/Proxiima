//! `UnitOfWork::erase_own_series` against real Postgres, through the
//! example spiice's note series (see `docs/data-and-erasure.md`).
//!
//! Forget and erase go through the Engine. Cap-sized pages seed the same
//! rows in one coarse-locked SQL transaction so the suite is not 257
//! engine admissions.
#![allow(clippy::too_many_lines)]

use crate::example_engine;

use std::collections::BTreeMap;

use example_engine::{ExampleEngine, next_millisecond};
use proxiima::host::{
    AgreedCommand, HostStateCommand, HostStateHandler, HostStatePayloadOwners,
    HostStateWritePermit, PgCommandDispatcher, StateSurfaceName,
};
use proxiima::spiice::{
    EraseMode, MAX_ERASE_SERIES_PER_CALL, MAX_ERASE_VERSIONS_PER_CALL, SeriesEraseError,
    SeriesEraseReceipt, SeriesEraseRefusalKind, SeriesSelection, SidecarAtom, SpiiceBundle,
};
use proxiima::{HostStateOutcome, HostStateParticipantId, PgHostStateSession};
use proxiima_core::owner_inverse::OwnerSurfaces;
use proxiima_core::spiice::KeyShape;
use proxiima_core::verbs::goal_write::{
    GoalAuthorship, GoalCreateRequest, GoalTopologyWrite, IdempotencyKey,
};
use proxiima_core::{
    AbstractionPayload, AgentNoteV1, AuthPath, AuthzContext, DerivationIdentity, DerivedMemory,
    Engine, ErrorCode, FactPayload, FactWrite, GroupId, InputContractId, MemoryId, MemoryTarget,
    OperatorId, OwnerId, PgIdent, Role, SchemaId, SeriesHandle, SimpleTextGoalV1, SpiiceRegistry,
    SqlText, UserId,
};
use proxiima_example::{DigestV1, ExampleSpiice, NoteV1, SPIICE_ID, StampV1};
use proxiima_storage_pg::test_fixtures;
use uuid::Uuid;

const EXAMPLE: &str = SPIICE_ID;

type Harness = ExampleEngine;

async fn harness() -> Harness {
    ExampleEngine::new("proxiima_erase_own_series", |_| {}).await
}

fn personal() -> (OwnerId, AuthzContext) {
    let user = UserId::new(Uuid::now_v7());
    (OwnerId::from(user), proxiima::testkit::personal_authz(user))
}

fn note(notebook_id: Uuid, key: &str) -> NoteV1 {
    note_at(notebook_id, key, time::OffsetDateTime::now_utc())
}

fn note_at(notebook_id: Uuid, key: &str, written_at: time::OffsetDateTime) -> NoteV1 {
    NoteV1 {
        notebook_id,
        key: key.to_owned(),
        body: format!("note {key}"),
        written_at,
    }
}

fn note_schema() -> SchemaId {
    SchemaId::new(NoteV1::SCHEMA_ID.into())
}

async fn ingest(
    engine: &Engine,
    authz: &AuthzContext,
    owner: OwnerId,
    payload: &NoteV1,
    handle: Option<SeriesHandle>,
) -> MemoryId {
    let mut write = FactWrite::new(owner, "erase-fixture", payload);
    if let Some(handle) = handle {
        write = write.handle(handle);
    }
    engine
        .ingest_fact(authz, write)
        .await
        .expect("the fixture note is admitted")
        .memory_id
}

/// `MAX_ERASE_SERIES_PER_CALL + 1` notes of one notebook, oldest `t` first.
///
/// When `written_at_base` is set, the first admission carries the newest
/// declared time (`base + cap seconds`) so `DeclaredBefore` pages the later
/// admissions first.
async fn seed_notes(
    pool: &sqlx::PgPool,
    owner: OwnerId,
    notebook_id: Uuid,
    written_at_base: Option<time::OffsetDateTime>,
) -> Vec<MemoryId> {
    let owner_id = owner.into_inner();
    let count =
        i32::try_from(MAX_ERASE_SERIES_PER_CALL + 1).expect("the erase cap plus one fits i32");
    test_fixtures::create_user(pool, UserId::new(owner_id))
        .await
        .expect("owner row");
    let mut tx = pool.begin().await.expect("seed transaction");
    sqlx::query("LOCK TABLE proxiima_core.memory, proxiima_core.goal IN SHARE ROW EXCLUSIVE MODE")
        .execute(&mut *tx)
        .await
        .expect("coarse pin lock");
    // Raw INSERT on purpose: bulk volume, one cap-sized page per statement.
    let mut ts: Vec<Uuid> = sqlx::query_scalar(
        "INSERT INTO proxiima_core.memory_head (handle, kind, schema_id, owner_id, t)
         SELECT uuidv7(), 'fact', $2, $1, uuidv7()
           FROM generate_series(1, $3)
         RETURNING t",
    )
    .bind(owner_id)
    .bind(NoteV1::SCHEMA_ID)
    .bind(count)
    .fetch_all(&mut *tx)
    .await
    .expect("heads");
    ts.sort_unstable();
    // Raw INSERT on purpose: bulk volume, one cap-sized page per statement.
    sqlx::query(
        "INSERT INTO proxiima_core.memory
             (handle, t, kind, owner_id, schema_id, sidecar_tables, occurred_at, \"by\", via)
         SELECT h.handle, h.t, 'fact', $1, $2, ARRAY['proxiima_example.note_v1'],
                uuid_extract_timestamp(h.t), $1, NULL
           FROM proxiima_core.memory_head h
          WHERE h.t = ANY($3)",
    )
    .bind(owner_id)
    .bind(NoteV1::SCHEMA_ID)
    .bind(&ts)
    .execute(&mut *tx)
    .await
    .expect("memory rows");
    sqlx::query(
        "INSERT INTO proxiima_example.note_v1 (t, notebook_id, key, body, written_at)
         SELECT u.t, $1, 'n' || (u.ord - 1), 'note n' || (u.ord - 1),
                CASE
                  WHEN $2::timestamptz IS NULL THEN now()
                  ELSE $2 + make_interval(secs => ($3 - u.ord))
                END
           FROM unnest($4::uuid[]) WITH ORDINALITY AS u(t, ord)",
    )
    .bind(notebook_id)
    .bind(written_at_base)
    .bind(count)
    .bind(&ts)
    .execute(&mut *tx)
    .await
    .expect("sidecar rows");
    tx.commit().await.expect("the seed commits");
    ts.into_iter().map(MemoryId::new).collect()
}

/// A mail: a note, two attachments that reference it, and pages that
/// reference an attachment, the way a record holds its dependants.
struct Mail {
    /// The note the selection names; the attachments reference it.
    seed: MemoryId,
    attachments: Vec<MemoryId>,
    pages: Vec<MemoryId>,
}

impl Mail {
    fn all(&self) -> Vec<MemoryId> {
        [&[self.seed][..], &self.attachments, &self.pages].concat()
    }
}

/// `count` admissions of `schema`, each its own series with a head, oldest
/// `t` first. The caller adds their sidecar rows.
async fn seed_admissions(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    owner_id: Uuid,
    schema: &str,
    sidecar_table: &str,
    count: usize,
) -> Vec<Uuid> {
    let count = i32::try_from(count).expect("the seed count fits i32");
    // Raw INSERT on purpose: bulk volume, one statement for the whole page.
    let mut ts: Vec<Uuid> = sqlx::query_scalar(
        "INSERT INTO proxiima_core.memory_head (handle, kind, schema_id, owner_id, t)
         SELECT uuidv7(), 'fact', $2, $1, uuidv7()
           FROM generate_series(1, $3)
         RETURNING t",
    )
    .bind(owner_id)
    .bind(schema)
    .bind(count)
    .fetch_all(&mut **tx)
    .await
    .expect("heads");
    ts.sort_unstable();
    // Raw INSERT on purpose: bulk volume, one statement for the whole page.
    sqlx::query(
        "INSERT INTO proxiima_core.memory
             (handle, t, kind, owner_id, schema_id, sidecar_tables, occurred_at, \"by\", via)
         SELECT h.handle, h.t, 'fact', $1, $2, ARRAY[$4::text],
                uuid_extract_timestamp(h.t), $1, NULL
           FROM proxiima_core.memory_head h
          WHERE h.t = ANY($3)",
    )
    .bind(owner_id)
    .bind(schema)
    .bind(&ts)
    .bind(sidecar_table)
    .execute(&mut **tx)
    .await
    .expect("memory rows");
    ts
}

/// Stamps of `schema` referencing `parent`: the sidecar column the example
/// spiice does not have, added here the way a spiice with dependants has it.
async fn seed_stamps(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    owner_id: Uuid,
    parent: Uuid,
    count: usize,
) -> Vec<Uuid> {
    let ts = seed_admissions(
        tx,
        owner_id,
        StampV1::SCHEMA_ID,
        "proxiima_example.stamp_v1",
        count,
    )
    .await;
    sqlx::query(
        "INSERT INTO proxiima_example.stamp_v1 (t, owner_id, mark, parent_t)
         SELECT u, $1, 'stamp', $2 FROM unnest($3::uuid[]) AS u",
    )
    .bind(owner_id)
    .bind(parent)
    .bind(&ts)
    .execute(&mut **tx)
    .await
    .expect("stamp rows");
    ts
}

/// One series of `versions` stamps, all referencing `parent`, as a record
/// that was superseded again and again.
async fn seed_long_series(
    pool: &sqlx::PgPool,
    owner: OwnerId,
    parent: MemoryId,
    versions: usize,
) -> Vec<MemoryId> {
    let (owner_id, parent) = (owner.into_inner(), parent.into_inner());
    let count = i32::try_from(versions).expect("the seed count fits i32");
    let mut tx = pool.begin().await.expect("seed transaction");
    sqlx::query("LOCK TABLE proxiima_core.memory, proxiima_core.goal IN SHARE ROW EXCLUSIVE MODE")
        .execute(&mut *tx)
        .await
        .expect("coarse pin lock");
    let handle: Uuid = sqlx::query_scalar("SELECT uuidv7()")
        .fetch_one(&mut *tx)
        .await
        .expect("handle");
    let mut ts: Vec<Uuid> = sqlx::query_scalar("SELECT uuidv7() FROM generate_series(1, $1)")
        .bind(count)
        .fetch_all(&mut *tx)
        .await
        .expect("versions");
    ts.sort_unstable();
    // Raw INSERT on purpose: bulk volume, one series of many versions.
    sqlx::query(
        "INSERT INTO proxiima_core.memory_head (handle, kind, schema_id, owner_id, t)
         VALUES ($1, 'fact', $2, $3, $4)",
    )
    .bind(handle)
    .bind(StampV1::SCHEMA_ID)
    .bind(owner_id)
    .bind(ts.last())
    .execute(&mut *tx)
    .await
    .expect("head");
    // Raw INSERT on purpose: bulk volume, one series of many versions.
    sqlx::query(
        "INSERT INTO proxiima_core.memory
             (handle, t, kind, owner_id, schema_id, sidecar_tables, occurred_at, \"by\", via)
         SELECT $1, u, 'fact', $2, $3, ARRAY['proxiima_example.stamp_v1'],
                uuid_extract_timestamp(u), $2, NULL
           FROM unnest($4::uuid[]) AS u",
    )
    .bind(handle)
    .bind(owner_id)
    .bind(StampV1::SCHEMA_ID)
    .bind(&ts)
    .execute(&mut *tx)
    .await
    .expect("memory rows");
    sqlx::query(
        "INSERT INTO proxiima_example.stamp_v1 (t, owner_id, mark, parent_t)
         SELECT u, $1, 'stamp', $2 FROM unnest($3::uuid[]) AS u",
    )
    .bind(owner_id)
    .bind(parent)
    .bind(&ts)
    .execute(&mut *tx)
    .await
    .expect("stamp rows");
    tx.commit().await.expect("the seed commits");
    ts.into_iter().map(MemoryId::new).collect()
}

/// One mail with an attachment per entry of `pages`, holding that many pages.
/// A mail seeded later is newer.
async fn seed_mail(
    pool: &sqlx::PgPool,
    owner: OwnerId,
    notebook_id: Uuid,
    pages: &[usize],
) -> Mail {
    let owner_id = owner.into_inner();
    sqlx::query(
        "ALTER TABLE proxiima_example.stamp_v1
         ADD COLUMN IF NOT EXISTS parent_t uuid REFERENCES proxiima_core.memory (t)",
    )
    .execute(pool)
    .await
    .expect("the stamp references another memory");
    test_fixtures::create_user(pool, UserId::new(owner_id))
        .await
        .expect("owner row");
    let mut tx = pool.begin().await.expect("seed transaction");
    sqlx::query("LOCK TABLE proxiima_core.memory, proxiima_core.goal IN SHARE ROW EXCLUSIVE MODE")
        .execute(&mut *tx)
        .await
        .expect("coarse pin lock");
    let mail = seed_admissions(
        &mut tx,
        owner_id,
        NoteV1::SCHEMA_ID,
        "proxiima_example.note_v1",
        1,
    )
    .await[0];
    sqlx::query(
        "INSERT INTO proxiima_example.note_v1 (t, notebook_id, key, body, written_at)
         VALUES ($1, $2, 'mail', 'a mail', now())",
    )
    .bind(mail)
    .bind(notebook_id)
    .execute(&mut *tx)
    .await
    .expect("mail sidecar row");
    let attachments = seed_stamps(&mut tx, owner_id, mail, pages.len()).await;
    // Each attachment references the mail; its pages reference the attachment.
    let mut all_pages = Vec::new();
    for (attachment, count) in attachments.iter().zip(pages) {
        all_pages.extend(seed_stamps(&mut tx, owner_id, *attachment, *count).await);
    }
    tx.commit().await.expect("the seed commits");
    Mail {
        seed: MemoryId::new(mail),
        attachments: attachments.into_iter().map(MemoryId::new).collect(),
        pages: all_pages.into_iter().map(MemoryId::new).collect(),
    }
}

/// `size` stamp series, each version citing the next one's and the last the
/// first's: one ring that no page can split, built through the stamp
/// sidecar's foreign key to `proxiima_core.memory`.
async fn seed_ring(pool: &sqlx::PgPool, owner: OwnerId, size: usize) -> Vec<MemoryId> {
    let owner_id = owner.into_inner();
    sqlx::query(
        "ALTER TABLE proxiima_example.stamp_v1
         ADD COLUMN IF NOT EXISTS parent_t uuid REFERENCES proxiima_core.memory (t)",
    )
    .execute(pool)
    .await
    .expect("the stamp references another memory");
    test_fixtures::create_user(pool, UserId::new(owner_id))
        .await
        .expect("owner row");
    let mut tx = pool.begin().await.expect("seed transaction");
    sqlx::query("LOCK TABLE proxiima_core.memory, proxiima_core.goal IN SHARE ROW EXCLUSIVE MODE")
        .execute(&mut *tx)
        .await
        .expect("coarse pin lock");
    let ts = seed_admissions(
        &mut tx,
        owner_id,
        StampV1::SCHEMA_ID,
        "proxiima_example.stamp_v1",
        size,
    )
    .await;
    sqlx::query(
        "INSERT INTO proxiima_example.stamp_v1 (t, owner_id, mark, parent_t)
         SELECT x.t, $1, 'ring', ($2::uuid[])[(x.i % cardinality($2::uuid[]))::int + 1]
           FROM unnest($2::uuid[]) WITH ORDINALITY AS x(t, i)",
    )
    .bind(owner_id)
    .bind(&ts)
    .execute(&mut *tx)
    .await
    .expect("stamp rows");
    tx.commit().await.expect("the seed commits");
    ts.into_iter().map(MemoryId::new).collect()
}

/// How many of `ts` are still admissions, and how many of those still have
/// their referenced admission: a page that survived its attachment's erase
/// would make the second smaller than the first.
async fn standing(pool: &sqlx::PgPool, ts: &[MemoryId]) -> [i64; 2] {
    let ts: Vec<Uuid> = ts.iter().map(|t| t.into_inner()).collect();
    let (standing, referencing_a_standing_one): (i64, i64) = sqlx::query_as(
        "SELECT (SELECT count(*) FROM proxiima_core.memory WHERE t = ANY($1)),
                (SELECT count(*) FROM proxiima_example.stamp_v1 s
                  WHERE s.t = ANY($1)
                    AND EXISTS (SELECT 1 FROM proxiima_core.memory m WHERE m.t = s.parent_t))",
    )
    .bind(ts)
    .fetch_one(pool)
    .await
    .expect("standing census");
    [standing, referencing_a_standing_one]
}

async fn handle_of(pool: &sqlx::PgPool, t: MemoryId) -> SeriesHandle {
    let handle: Uuid = sqlx::query_scalar("SELECT handle FROM proxiima_core.memory WHERE t = $1")
        .bind(t.into_inner())
        .fetch_one(pool)
        .await
        .expect("the admission is hot");
    SeriesHandle::new(handle)
}

/// Every row the erase must reach for these admissions, as one number per
/// surface (the second is how many of the memory rows are forgotten), so
/// "nothing changed" and "everything went" are both one comparison.
async fn footprint(pool: &sqlx::PgPool, ts: &[MemoryId]) -> [i64; 5] {
    let ts: Vec<Uuid> = ts.iter().map(|t| t.into_inner()).collect();
    let (memory, forgotten, note, ingest_keys, witnesses): (i64, i64, i64, i64, i64) = sqlx::query_as(
        "SELECT (SELECT count(*) FROM proxiima_core.memory WHERE t = ANY($1)),
                    (SELECT count(*) FROM proxiima_core.memory WHERE t = ANY($1) AND forgotten_at IS NOT NULL),
                    (SELECT count(*) FROM proxiima_example.note_v1 WHERE t = ANY($1)),
                    (SELECT count(*) FROM proxiima_core.ingest_keys WHERE t = ANY($1)),
                    (SELECT count(*) FROM proxiima_core.erased_pin_target WHERE t = ANY($1))",
    )
    .bind(ts)
    .fetch_one(pool)
    .await
    .expect("footprint census");
    [memory, forgotten, note, ingest_keys, witnesses]
}

/// The rows each table holds for these versions, over every surface a
/// contract keys on a memory or an entity `t`, so a new one is counted without
/// being named here. A table with none is absent.
async fn held(pool: &sqlx::PgPool, ts: &[Uuid]) -> BTreeMap<&'static str, i64> {
    let mut registry = SpiiceRegistry::new();
    ExampleSpiice::register(&mut registry).expect("the example spiice registers");
    let surfaces = OwnerSurfaces::for_registry(&registry.freeze_or_panic_for_tests());
    let mut held = BTreeMap::new();
    for surface in surfaces.surfaces() {
        let (KeyShape::MemoryT { column } | KeyShape::EntityT { column }) = surface.key else {
            continue;
        };
        let mut sql = SqlText::new("SELECT count(*) FROM ");
        sql.push_ident(&PgIdent::table(surface.table).expect("a declared table"))
            .push(" WHERE ")
            .push_ident(&PgIdent::column(column).expect("a declared column"))
            .push(" = ANY($1)");
        let rows: i64 = sqlx::query_scalar(sql)
            .bind(ts)
            .fetch_one(pool)
            .await
            .expect("surface census");
        if rows > 0 {
            held.insert(surface.table, rows);
        }
    }
    held
}

fn uuids(ts: &[MemoryId]) -> Vec<Uuid> {
    ts.iter().map(|t| t.into_inner()).collect()
}

async fn erase(
    engine: &Engine,
    authz: &AuthzContext,
    owner: OwnerId,
    selection: SeriesSelection,
    mode: EraseMode,
) -> Result<SeriesEraseReceipt, SeriesEraseError> {
    let mut unit = engine.unit_of_work(authz).await.expect("a unit opens");
    let receipt = unit
        .erase_own_series(EXAMPLE, owner, selection, mode)
        .await?;
    unit.commit().await.expect("the erase commits");
    Ok(receipt)
}

fn refusal_kind(result: Result<SeriesEraseReceipt, SeriesEraseError>) -> SeriesEraseRefusalKind {
    match result {
        Err(SeriesEraseError::Refused(refusal)) => refusal.kind,
        other => panic!("expected a refusal, got {other:?}"),
    }
}

/// The message of an `InvalidArgument` protocol error; anything else fails.
fn invalid_argument(result: Result<SeriesEraseReceipt, SeriesEraseError>) -> String {
    match result {
        Err(SeriesEraseError::Protocol(err)) if err.code == ErrorCode::InvalidArgument => {
            err.message
        }
        other => panic!("expected an invalid-argument error, got {other:?}"),
    }
}

async fn run(test: impl AsyncFnOnce(&Harness) -> Result<(), Box<dyn std::error::Error>>) {
    let harness = harness().await;
    let result = test(&harness).await;
    result.expect("the test body");
    harness.pool.close().await;
}

/// One id selects its whole series, live and forgotten, and every surface of
/// every version goes: sidecar, receipt and head. The erase witness records
/// each `t`. A series
/// the selection did not name is untouched.
#[tokio::test]
async fn one_id_erases_its_whole_series_and_everything_hanging_off_it() {
    run(async |h| {
        let (owner, authz) = personal();
        let notebook_id = h.notebook(&owner).await;
        let v1 = ingest(&h.engine, &authz, owner, &note(notebook_id, "a1"), None).await;
        let handle = handle_of(&h.pool, v1).await;
        let v2 = ingest(
            &h.engine,
            &authz,
            owner,
            &note(notebook_id, "a2"),
            Some(handle),
        )
        .await;
        let other = ingest(&h.engine, &authz, owner, &note(notebook_id, "b1"), None).await;
        h.engine.forget_memory(&authz, owner, v1).await?;
        assert_eq!(footprint(&h.pool, &[v1, v2]).await, [2, 1, 2, 2, 0]);

        let receipt = erase(
            &h.engine,
            &authz,
            owner,
            SeriesSelection::Ids(vec![v2]),
            EraseMode::Erase,
        )
        .await?;

        assert_eq!(
            receipt.versions,
            vec![v1, v2],
            "the id selects its whole series"
        );
        assert_eq!(receipt.series_erased, 1);
        assert_eq!(receipt.versions_erased, 2);
        assert_eq!(receipt.referencing_series, 0);
        assert_eq!(
            receipt.cold_objects_pending, 0,
            "a forgotten version has no cold object"
        );
        assert!(!receipt.more_remaining);
        assert_eq!(
            footprint(&h.pool, &[v1, v2]).await,
            [0, 0, 0, 0, 2],
            "every surface is gone and each erased t is witnessed"
        );
        let head: i64 =
            sqlx::query_scalar("SELECT count(*) FROM proxiima_core.memory_head WHERE handle = $1")
                .bind(handle.into_inner())
                .fetch_one(&h.pool)
                .await?;
        assert_eq!(head, 0, "the series head goes with its last version");
        let pending: i64 =
            sqlx::query_scalar("SELECT count(*) FROM proxiima_core.cold_purge_pending")
                .fetch_one(&h.pool)
                .await?;
        assert_eq!(pending, 0, "a note series leaves no object debt");
        assert_eq!(footprint(&h.pool, &[other]).await, [1, 0, 1, 1, 0]);

        let again = erase(
            &h.engine,
            &authz,
            owner,
            SeriesSelection::Ids(vec![v2]),
            EraseMode::Erase,
        )
        .await?;
        assert_eq!(
            again.series_erased, 0,
            "re-erasing an erased series is a no-op"
        );
        Ok(())
    })
    .await;
}

/// After an erase no declared table holds a row of the erased versions, live
/// or forgotten, but the erase witness. The rows of another series, of another
/// owner and of a goal stay.
#[tokio::test]
async fn a_series_erase_leaves_nothing_of_its_versions_but_the_witness() {
    run(async |h| {
        let (owner, authz) = personal();
        let notebook_id = h.notebook(&owner).await;
        let v1 = ingest(&h.engine, &authz, owner, &note(notebook_id, "a1"), None).await;
        let handle = handle_of(&h.pool, v1).await;
        let v2 = ingest(
            &h.engine,
            &authz,
            owner,
            &note(notebook_id, "a2"),
            Some(handle),
        )
        .await;
        let other = ingest(&h.engine, &authz, owner, &note(notebook_id, "b1"), None).await;
        let digest = h
            .engine
            .derive_memory(
                &authz,
                DerivedMemory::abstraction(
                    MemoryTarget::Series(SeriesHandle::new(Uuid::now_v7())),
                    owner,
                    "digest of b1",
                    DigestV1 {
                        notebook_id,
                        summary: "digest of b1".to_owned(),
                    },
                    [other],
                    DerivationIdentity::new(
                        OperatorId::new(Uuid::now_v7()),
                        InputContractId::new(Uuid::now_v7()),
                    ),
                )?,
            )
            .await?
            .memory_id;
        let goal = h
            .engine
            .create_goal(
                &authz,
                GoalCreateRequest {
                    owner,
                    topology: GoalTopologyWrite::new(Vec::new(), Vec::new(), Vec::new())?,
                    title: "kept goal".into(),
                    text: "a goal outlives a series erase".into(),
                    payload: SimpleTextGoalV1 {},
                    request_id: IdempotencyKey::new("kept-goal")?,
                    authorship: GoalAuthorship::User,
                    author_self_perspective_id: None,
                },
            )
            .await?
            .goal_id;
        let (other_owner, other_authz) = personal();
        let other_notebook = h.notebook(&other_owner).await;
        let theirs = ingest(
            &h.engine,
            &other_authz,
            other_owner,
            &note(other_notebook, "c1"),
            None,
        )
        .await;
        h.engine.forget_memory(&authz, owner, v1).await?;

        let erased = uuids(&[v1, v2, digest]);
        let kept = [other.into_inner(), goal.into_inner(), theirs.into_inner()];
        let before = held(&h.pool, &erased).await;
        for table in [
            "proxiima_core.ingest_keys",
            "proxiima_core.memory",
            "proxiima_core.sketch",
            "proxiima_example.digest_v1",
            "proxiima_example.note_v1",
        ] {
            assert!(before.contains_key(table), "{table} is seeded: {before:?}");
        }
        assert_eq!(before["proxiima_core.sketch"], 3);
        let kept_before = held(&h.pool, &kept).await;
        assert_eq!(kept_before["proxiima_core.sketch"], 3);

        erase(
            &h.engine,
            &authz,
            owner,
            SeriesSelection::Ids(vec![v2, digest]),
            EraseMode::Erase,
        )
        .await?;

        assert_eq!(
            held(&h.pool, &erased).await,
            BTreeMap::from([("proxiima_core.erased_pin_target", 3)])
        );
        assert_eq!(held(&h.pool, &kept).await, kept_before);
        Ok(())
    })
    .await;
}

/// The dry run is the erase, rolled back: the same receipt, and a database
/// in which nothing moved.
#[tokio::test]
async fn a_dry_run_reports_what_the_erase_then_does_and_changes_nothing() {
    run(async |h| {
        let (owner, authz) = personal();
        let notebook_id = h.notebook(&owner).await;
        let v1 = ingest(&h.engine, &authz, owner, &note(notebook_id, "d1"), None).await;
        let handle = handle_of(&h.pool, v1).await;
        let v2 = ingest(
            &h.engine,
            &authz,
            owner,
            &note(notebook_id, "d2"),
            Some(handle),
        )
        .await;
        h.engine.forget_memory(&authz, owner, v1).await?;
        let before = footprint(&h.pool, &[v1, v2]).await;

        let dry = erase(
            &h.engine,
            &authz,
            owner,
            SeriesSelection::Ids(vec![v1]),
            EraseMode::DryRun,
        )
        .await?;
        assert_eq!(
            footprint(&h.pool, &[v1, v2]).await,
            before,
            "a dry run changes nothing"
        );

        let wet = erase(
            &h.engine,
            &authz,
            owner,
            SeriesSelection::Ids(vec![v1]),
            EraseMode::Erase,
        )
        .await?;
        assert_eq!(dry.mode, EraseMode::DryRun);
        assert_eq!(
            SeriesEraseReceipt {
                mode: EraseMode::Erase,
                ..dry
            },
            wet,
            "the dry run's receipt is the erase's"
        );
        Ok(())
    })
    .await;
}

/// Every out-of-scope selection is refused, and refused before anything is
/// deleted: a core schema, another spiice's schema, core named as the
/// spiice, another owner's admission, and a caller below Admin.
#[tokio::test]
async fn a_selection_outside_the_spiice_the_owner_or_the_role_is_refused_before_any_delete() {
    run(async |h| {
        let (owner, authz) = personal();
        let notebook_id = h.notebook(&owner).await;
        let own = ingest(&h.engine, &authz, owner, &note(notebook_id, "r1"), None).await;
        let core_note = h
            .engine
            .ingest_fact(
                &authz,
                FactWrite::new(
                    owner,
                    "erase-fixture",
                    &AgentNoteV1 {
                        note_id: Uuid::now_v7(),
                        title: "core".into(),
                        body: "a core schema".into(),
                        tags: Vec::new(),
                        idempotency_key: None,
                    },
                ),
            )
            .await?
            .memory_id;
        let (stranger, stranger_authz) = personal();
        let stranger_notebook = h.notebook(&stranger).await;
        let theirs = ingest(
            &h.engine,
            &stranger_authz,
            stranger,
            &note(stranger_notebook, "s1"),
            None,
        )
        .await;
        let before = footprint(&h.pool, &[own, core_note, theirs]).await;

        let core_schema = erase(
            &h.engine,
            &authz,
            owner,
            SeriesSelection::Ids(vec![own, core_note]),
            EraseMode::Erase,
        )
        .await;
        match core_schema {
            Err(SeriesEraseError::Refused(refusal)) => {
                assert_eq!(refusal.kind, SeriesEraseRefusalKind::ForeignSchema);
                assert!(
                    refusal
                        .offending
                        .iter()
                        .any(|entry| entry.contains(&core_note.into_inner().to_string())
                            && entry.contains(AgentNoteV1::SCHEMA_ID)),
                    "the refusal names the core admission and its schema: {refusal}"
                );
            }
            other => panic!("a core schema must be refused, got {other:?}"),
        }
        assert_eq!(
            refusal_kind(
                erase(
                    &h.engine,
                    &authz,
                    owner,
                    SeriesSelection::AdmittedBefore {
                        schema: SchemaId::new("another-spiice/thing-v1".into()),
                        cutoff: time::OffsetDateTime::now_utc(),
                    },
                    EraseMode::Erase,
                )
                .await
            ),
            SeriesEraseRefusalKind::ForeignSchema,
            "another spiice's schema is refused by name"
        );
        match erase(
            &h.engine,
            &authz,
            owner,
            SeriesSelection::Ids(vec![theirs]),
            EraseMode::Erase,
        )
        .await
        {
            Err(SeriesEraseError::Refused(refusal)) => {
                assert_eq!(refusal.kind, SeriesEraseRefusalKind::CrossOwner);
                assert!(
                    refusal
                        .offending
                        .iter()
                        .any(|entry| entry.contains(&theirs.into_inner().to_string())),
                    "the refusal names the other owner's admission: {refusal}"
                );
            }
            other => panic!("another owner's admission must be refused, got {other:?}"),
        }

        let mut unit = h.engine.unit_of_work(&authz).await?;
        match unit
            .erase_own_series(
                "core",
                owner,
                SeriesSelection::Ids(vec![core_note]),
                EraseMode::Erase,
            )
            .await
        {
            Err(SeriesEraseError::Protocol(err)) => assert_eq!(err.code, ErrorCode::Forbidden),
            other => panic!("core is not a spiice that erases its own series: {other:?}"),
        }

        let group = OwnerId::from(GroupId::new(Uuid::now_v7()));
        for role in [Role::ingest(), Role::editor()] {
            let below_admin = proxiima_core::test_fixtures::authenticated_context(
                AuthzContext::for_subject_with_role(
                    UserId::new(Uuid::now_v7()),
                    [(group, role)],
                    AuthPath::HostBearer,
                ),
            );
            match erase(
                &h.engine,
                &below_admin,
                group,
                SeriesSelection::Ids(vec![own]),
                EraseMode::Erase,
            )
            .await
            {
                Err(SeriesEraseError::Protocol(err)) => {
                    assert_eq!(err.code, ErrorCode::Forbidden, "{role:?}");
                }
                other => panic!("{role:?} is below Admin and must be refused: {other:?}"),
            }
        }

        assert_eq!(
            footprint(&h.pool, &[own, core_note, theirs]).await,
            before,
            "no refusal deleted anything"
        );
        Ok(())
    })
    .await;
}

/// Retention erases whole series by their NEWEST admission: a series with
/// one version after the cutoff keeps every version, the old one included.
#[tokio::test]
async fn admitted_before_takes_only_series_whose_newest_version_is_older() {
    run(async |h| {
        let (owner, authz) = personal();
        let notebook_id = h.notebook(&owner).await;
        let old = ingest(&h.engine, &authz, owner, &note(notebook_id, "o1"), None).await;
        let kept_v1 = ingest(&h.engine, &authz, owner, &note(notebook_id, "k1"), None).await;
        let kept = handle_of(&h.pool, kept_v1).await;
        let cutoff = next_millisecond().await;
        next_millisecond().await;
        let kept_v2 = ingest(
            &h.engine,
            &authz,
            owner,
            &note(notebook_id, "k2"),
            Some(kept),
        )
        .await;
        let young = ingest(&h.engine, &authz, owner, &note(notebook_id, "y1"), None).await;

        let receipt = erase(
            &h.engine,
            &authz,
            owner,
            SeriesSelection::AdmittedBefore {
                schema: SchemaId::new(NoteV1::SCHEMA_ID.into()),
                cutoff,
            },
            EraseMode::Erase,
        )
        .await?;
        assert_eq!(
            receipt.versions,
            vec![old],
            "only the wholly old series goes"
        );
        assert!(!receipt.more_remaining);
        assert_eq!(
            footprint(&h.pool, &[kept_v1, kept_v2, young]).await,
            [3, 0, 3, 3, 0],
            "a series with a newer version keeps all of its versions"
        );
        Ok(())
    })
    .await;
}

/// `OccurredBefore` ages a Fact by when it happened, not when it was
/// admitted: a backfilled note older than the cutoff goes though it was
/// admitted after it, and a note that happened after the cutoff stays.
#[tokio::test]
async fn occurred_before_ages_a_fact_by_when_it_happened() {
    run(async |h| {
        let (owner, authz) = personal();
        let notebook_id = h.notebook(&owner).await;
        let now = time::OffsetDateTime::now_utc();
        let cutoff = now - time::Duration::days(5);
        let happened = |key: &str, at: time::OffsetDateTime| {
            let payload = note(notebook_id, key);
            let engine = &h.engine;
            let authz = &authz;
            async move {
                engine
                    .ingest_fact(
                        authz,
                        FactWrite::new(owner, "erase-fixture", &payload).observed_at(at),
                    )
                    .await
                    .expect("the fixture note is admitted")
                    .memory_id
            }
        };
        let backfilled = happened("old", now - time::Duration::days(10)).await;
        let recent = happened("new", now - time::Duration::days(1)).await;

        let receipt = erase(
            &h.engine,
            &authz,
            owner,
            SeriesSelection::OccurredBefore {
                schema: note_schema(),
                cutoff,
            },
            EraseMode::Erase,
        )
        .await?;
        assert_eq!(receipt.versions, vec![backfilled], "only the old Fact goes");
        assert!(!receipt.more_remaining);
        assert_eq!(
            footprint(&h.pool, &[recent]).await[0],
            1,
            "the newer Fact stays"
        );
        Ok(())
    })
    .await;
}

/// An Abstraction has no `occurred_at`, so `OccurredBefore` ages it by its
/// admission time.
#[tokio::test]
async fn occurred_before_ages_an_abstraction_by_admission() {
    run(async |h| {
        let (owner, authz) = personal();
        let notebook_id = h.notebook(&owner).await;
        let source = ingest(&h.engine, &authz, owner, &note(notebook_id, "src"), None).await;
        let digest = |summary: &'static str| {
            let engine = &h.engine;
            let authz = &authz;
            async move {
                engine
                    .derive_memory(
                        authz,
                        DerivedMemory::abstraction(
                            MemoryTarget::Series(SeriesHandle::new(Uuid::now_v7())),
                            owner,
                            summary,
                            DigestV1 {
                                notebook_id,
                                summary: summary.to_owned(),
                            },
                            [source],
                            DerivationIdentity::new(
                                OperatorId::new(Uuid::now_v7()),
                                InputContractId::new(Uuid::now_v7()),
                            ),
                        )
                        .expect("a typed digest"),
                    )
                    .await
                    .expect("the digest is admitted")
                    .memory_id
            }
        };
        let old = digest("old digest").await;
        let cutoff = next_millisecond().await;
        next_millisecond().await;
        let young = digest("young digest").await;

        let receipt = erase(
            &h.engine,
            &authz,
            owner,
            SeriesSelection::OccurredBefore {
                schema: SchemaId::new(DigestV1::SCHEMA_ID.into()),
                cutoff,
            },
            EraseMode::Erase,
        )
        .await?;
        assert_eq!(receipt.versions, vec![old], "the older admission goes");
        let left: i64 =
            sqlx::query_scalar("SELECT count(*) FROM proxiima_core.memory WHERE t = $1")
                .bind(young.into_inner())
                .fetch_one(&h.pool)
                .await?;
        assert_eq!(left, 1, "the younger admission stays");
        Ok(())
    })
    .await;
}

/// The cap bounds one call. An `Ids` selection over it is refused whole;
/// `AdmittedBefore` erases up to it, says more remain, and the next call
/// takes the rest.
#[tokio::test]
async fn the_cap_refuses_an_oversized_id_list_and_pages_a_cutoff() {
    run(async |h| {
        let (owner, authz) = personal();
        let notebook_id = h.notebook(&owner).await;
        let ids = seed_notes(&h.pool, owner, notebook_id, None).await;
        let before = footprint(&h.pool, &ids).await;

        assert_eq!(
            refusal_kind(
                erase(
                    &h.engine,
                    &authz,
                    owner,
                    SeriesSelection::Ids(ids.clone()),
                    EraseMode::Erase,
                )
                .await
            ),
            SeriesEraseRefusalKind::OverCap
        );
        assert_eq!(
            footprint(&h.pool, &ids).await,
            before,
            "refused before any delete"
        );

        let cutoff = time::OffsetDateTime::now_utc() + time::Duration::seconds(1);
        let selection = || SeriesSelection::AdmittedBefore {
            schema: SchemaId::new(NoteV1::SCHEMA_ID.into()),
            cutoff,
        };
        let first = erase(&h.engine, &authz, owner, selection(), EraseMode::Erase).await?;
        assert_eq!(
            first.versions,
            ids[..MAX_ERASE_SERIES_PER_CALL].to_vec(),
            "oldest first"
        );
        assert!(first.more_remaining, "one series is left for the next call");
        let second = erase(&h.engine, &authz, owner, selection(), EraseMode::Erase).await?;
        assert_eq!(second.versions, vec![ids[MAX_ERASE_SERIES_PER_CALL]]);
        assert!(!second.more_remaining);
        let third = erase(&h.engine, &authz, owner, selection(), EraseMode::Erase).await?;
        assert_eq!(third.series_erased, 0, "nothing is left");
        Ok(())
    })
    .await;
}

/// The host's retention runs with no user and no tool: a unit opened from
/// the engine's system authority erases under the same scope rules, and
/// authorizes nothing else.
#[tokio::test]
async fn the_host_erases_under_system_authority_with_the_same_scope_rules() {
    let harness = harness().await;
    let (owner, authz) = personal();
    let notebook_id = harness.notebook(&owner).await;
    let Harness {
        pool,
        engine,
        system,
        db,
    } = harness;
    let result: Result<(), Box<dyn std::error::Error>> = async {
        let fact = ingest(&engine, &authz, owner, &note(notebook_id, "h1"), None).await;
        let core_note = engine
            .ingest_fact(
                &authz,
                FactWrite::new(
                    owner,
                    "erase-fixture",
                    &AgentNoteV1 {
                        note_id: Uuid::now_v7(),
                        title: "core".into(),
                        body: "a core schema".into(),
                        tags: Vec::new(),
                        idempotency_key: None,
                    },
                ),
            )
            .await?
            .memory_id;

        let mut refused = engine.system_unit_of_work(&system)?;
        match refused
            .erase_own_series(
                EXAMPLE,
                owner,
                SeriesSelection::Ids(vec![core_note]),
                EraseMode::Erase,
            )
            .await
        {
            Err(SeriesEraseError::Refused(refusal)) => {
                assert_eq!(refusal.kind, SeriesEraseRefusalKind::ForeignSchema);
            }
            other => panic!("system authority does not widen the spiice's scope: {other:?}"),
        }

        let mut writes = engine.system_unit_of_work(&system)?;
        let err = writes
            .ingest_fact(FactWrite::new(
                owner,
                "erase-fixture",
                &note(notebook_id, "h2"),
            ))
            .await
            .expect_err("a system unit authorizes no cognitive write");
        assert_eq!(err.code, ErrorCode::Forbidden);

        let mut unit = engine.system_unit_of_work(&system)?;
        let receipt = unit
            .erase_own_series(
                EXAMPLE,
                owner,
                SeriesSelection::Ids(vec![fact]),
                EraseMode::Erase,
            )
            .await?;
        unit.commit().await?;
        assert_eq!(receipt.versions, vec![fact]);
        assert_eq!(
            held(&pool, &[fact.into_inner()]).await,
            BTreeMap::from([("proxiima_core.erased_pin_target", 1)])
        );
        assert_eq!(footprint(&pool, &[core_note]).await[0], 1);
        Ok(())
    }
    .await;
    result.expect("the host erase");
    pool.close().await;
    drop(db);
}

/// The host's own rows about one series: its notebooks' names, here.
const HOST_ROWS: &[StateSurfaceName] = &[StateSurfaceName::new("proxiima_example.notebooks")];
const HOST: HostStateParticipantId = HostStateParticipantId::new("erase_host_rows");

/// Name `notebook` after the series an erase names.
struct NameNotebook {
    owner: OwnerId,
    notebook_id: Uuid,
    series: Vec<SeriesHandle>,
}

impl HostStateCommand for NameNotebook {
    const PARTICIPANT_ID: HostStateParticipantId = HOST;
    const TABLES: &'static [StateSurfaceName] = HOST_ROWS;
    type Outcome = ();

    fn owner(&self) -> OwnerId {
        self.owner
    }
}

impl HostStatePayloadOwners for NameNotebook {
    fn payload_owners(&self) -> Vec<OwnerId> {
        Vec::new()
    }
}

struct NameNotebookHandler;

#[async_trait::async_trait]
impl HostStateHandler<NameNotebook> for NameNotebookHandler {
    async fn handle(
        &self,
        session: &mut PgHostStateSession<'_, '_>,
        permit: &HostStateWritePermit,
        command: AgreedCommand<NameNotebook>,
    ) -> Result<HostStateOutcome<()>, proxiima_core::StorageError> {
        let command = command.into_inner();
        let name: Vec<String> = command
            .series
            .iter()
            .map(|handle| handle.into_inner().to_string())
            .collect();
        sqlx::query(
            "UPDATE proxiima_example.notebooks SET name = $3 WHERE notebook_id = $1 AND owner_id = $2",
        )
        .bind(command.notebook_id)
        .bind(permit.owner().into_inner())
        .bind(name.join(","))
        .execute(&mut **session.transaction())
        .await
        .map_err(proxiima_storage_pg::map_err)?;
        Ok(HostStateOutcome::Permitted(()))
    }
}

/// A system unit's erase names every series it erased, and on that unit the
/// host writes its own rows about them before the erase commits: both commit
/// together or neither does. Before the erase, or for another owner, the
/// host's command is refused.
#[tokio::test]
async fn the_host_writes_its_rows_about_the_erased_series_in_the_erase() {
    let db = example_engine::migrated_db("proxiima_erase_host_rows").await;
    example_engine::initialize_store_number(&db)
        .await
        .unwrap_or_else(|why| panic!("{why}"));
    let mut registry = proxiima_core::SpiiceRegistry::new();
    <proxiima_example::ExampleSpiice as proxiima::spiice::SpiiceBundle>::register(&mut registry)
        .expect("the example spiice registers");
    let registry = registry.freeze_or_panic_for_tests();
    let participant = PgCommandDispatcher::new(HOST, HOST_ROWS)
        .register::<NameNotebook, _>(NameNotebookHandler)
        .expect("the command declares this participant");
    let storage = example_engine::storage_over(db.runtime_url(), db.platform_url(), &registry)
        .await
        .with_host_state_participant(std::sync::Arc::new(participant));
    let (engine, system) = Engine::new_with_system_authority_or_panic_for_tests(
        registry,
        std::sync::Arc::new(storage).storage_ports(),
    );
    let pool = example_engine::fixture_pool(&db.admin_url(), 2)
        .await
        .expect("admin connection");
    let (owner, authz) = personal();
    let (stranger, _) = personal();
    let notebook_id = proxiima_example::testkit::register_notebook(
        &pool,
        &proxiima_core::test_fixtures::owner_scope_for_tests(&[owner]),
        owner,
        "unnamed",
    )
    .await
    .expect("the notebook registers");
    let name = async || -> String {
        sqlx::query_scalar("SELECT name FROM proxiima_example.notebooks WHERE notebook_id = $1")
            .bind(notebook_id)
            .fetch_one(&pool)
            .await
            .expect("the notebook stands")
    };
    let first = ingest(&engine, &authz, owner, &note(notebook_id, "r1"), None).await;
    let second = ingest(&engine, &authz, owner, &note(notebook_id, "r2"), None).await;
    let mut series = vec![
        handle_of(&pool, first).await,
        handle_of(&pool, second).await,
    ];
    series.sort_by_key(|handle| handle.into_inner());
    let name_after = |owner, series| NameNotebook {
        owner,
        notebook_id,
        series,
    };

    let mut early = engine.system_unit_of_work(&system).expect("a system unit");
    let refused = early
        .apply_host_state(name_after(owner, Vec::new()))
        .await
        .expect_err("a system unit admits no host-state command before its erase");
    assert_eq!(refused.code, ErrorCode::Forbidden);
    drop(early);

    let mut dry = engine.system_unit_of_work(&system).expect("a system unit");
    dry.erase_own_series(
        EXAMPLE,
        owner,
        SeriesSelection::Ids(vec![first]),
        EraseMode::DryRun,
    )
    .await
    .expect("the dry run");
    let refused = dry
        .apply_host_state(name_after(owner, Vec::new()))
        .await
        .expect_err("a dry run keeps no transaction to run on");
    assert_eq!(refused.code, ErrorCode::Forbidden);
    drop(dry);

    let mut dropped = engine.system_unit_of_work(&system).expect("a system unit");
    let receipt = dropped
        .erase_own_series(
            EXAMPLE,
            owner,
            SeriesSelection::Ids(vec![first, second]),
            EraseMode::Erase,
        )
        .await
        .expect("the erase");
    assert_eq!(
        receipt.series, series,
        "the receipt names every series erased"
    );
    assert_eq!(receipt.series_erased, 2);
    let foreign = dropped
        .apply_host_state(name_after(stranger, receipt.series.clone()))
        .await
        .expect_err("only the erased owner's command");
    assert_eq!(foreign.code, ErrorCode::InvalidArgument);
    dropped
        .advisory_xact_lock(1)
        .await
        .expect_err("only the erased owner's host-state commands follow the erase");
    dropped
        .apply_host_state(name_after(owner, receipt.series.clone()))
        .await
        .expect("the erased owner's command runs on the erase's transaction");
    drop(dropped);
    assert_eq!(
        name().await,
        "unnamed",
        "an uncommitted erase takes the host's write back"
    );
    assert_eq!(footprint(&pool, &[first, second]).await[0], 2);

    let mut unit = engine.system_unit_of_work(&system).expect("a system unit");
    let receipt = unit
        .erase_own_series(
            EXAMPLE,
            owner,
            SeriesSelection::Ids(vec![first, second]),
            EraseMode::Erase,
        )
        .await
        .expect("the erase");
    unit.apply_host_state(name_after(owner, receipt.series.clone()))
        .await
        .expect("the host's command");
    unit.commit().await.expect("the erase commits");
    let expected: Vec<String> = series
        .iter()
        .map(|handle| handle.into_inner().to_string())
        .collect();
    assert_eq!(name().await, expected.join(","));
    assert_eq!(footprint(&pool, &[first, second]).await[0], 0);
    pool.close().await;
    drop(db);
}

/// The erase takes its locks before anything else in the transaction, so it
/// is the unit's first and only operation.
#[tokio::test]
async fn an_erase_is_the_first_and_only_operation_of_its_unit() {
    run(async |h| {
        let (owner, authz) = personal();
        let notebook_id = h.notebook(&owner).await;
        let fact = ingest(&h.engine, &authz, owner, &note(notebook_id, "u1"), None).await;

        let mut written = h.engine.unit_of_work(&authz).await?;
        written
            .ingest_fact(FactWrite::new(
                owner,
                "erase-fixture",
                &note(notebook_id, "u2"),
            ))
            .await?;
        match written
            .erase_own_series(
                EXAMPLE,
                owner,
                SeriesSelection::Ids(vec![fact]),
                EraseMode::Erase,
            )
            .await
        {
            Err(SeriesEraseError::Protocol(err)) => {
                assert_eq!(err.code, ErrorCode::InvalidArgument);
            }
            other => panic!("an erase after a write must be refused: {other:?}"),
        }
        drop(written);

        let mut erased = h.engine.unit_of_work(&authz).await?;
        erased
            .erase_own_series(
                EXAMPLE,
                owner,
                SeriesSelection::Ids(vec![fact]),
                EraseMode::Erase,
            )
            .await?;
        erased
            .ingest_fact(FactWrite::new(
                owner,
                "erase-fixture",
                &note(notebook_id, "u3"),
            ))
            .await
            .expect_err("nothing runs on an erase's session after it");
        erased.commit().await?;
        assert_eq!(footprint(&h.pool, &[fact]).await[0], 0);
        Ok(())
    })
    .await;
}

/// Sidecar equality selects every series with a hot version whose row
/// matches — a version, not only the newest, so a series whose history was
/// filed under the notebook goes whole — and every version of it, the
/// cooled one included. The dry run is the erase, rolled back.
#[tokio::test]
async fn sidecar_equals_erases_every_series_with_a_matching_version() {
    run(async |h| {
        let (owner, authz) = personal();
        let notebook_a = h.notebook(&owner).await;
        let notebook_b = h.notebook(&owner).await;
        let single = ingest(&h.engine, &authz, owner, &note(notebook_a, "a1"), None).await;
        let moved_v1 = ingest(&h.engine, &authz, owner, &note(notebook_a, "m1"), None).await;
        let moved = handle_of(&h.pool, moved_v1).await;
        let moved_v2 = ingest(
            &h.engine,
            &authz,
            owner,
            &note(notebook_b, "m2"),
            Some(moved),
        )
        .await;
        let cooled_v1 = ingest(&h.engine, &authz, owner, &note(notebook_a, "c1"), None).await;
        let cooled = handle_of(&h.pool, cooled_v1).await;
        let cooled_v2 = ingest(
            &h.engine,
            &authz,
            owner,
            &note(notebook_a, "c2"),
            Some(cooled),
        )
        .await;
        h.engine.forget_memory(&authz, owner, cooled_v1).await?;
        let other = ingest(&h.engine, &authz, owner, &note(notebook_b, "b1"), None).await;
        let selected = [single, moved_v1, moved_v2, cooled_v1, cooled_v2];
        let before = footprint(&h.pool, &selected).await;
        let selection = || SeriesSelection::SidecarEquals {
            schema: note_schema(),
            predicates: vec![("notebook_id".to_owned(), SidecarAtom::Uuid(notebook_a))],
        };

        let dry = erase(&h.engine, &authz, owner, selection(), EraseMode::DryRun).await?;
        assert_eq!(
            footprint(&h.pool, &selected).await,
            before,
            "a dry run changes nothing"
        );
        let wet = erase(&h.engine, &authz, owner, selection(), EraseMode::Erase).await?;
        assert_eq!(
            SeriesEraseReceipt {
                mode: EraseMode::Erase,
                ..dry
            },
            wet,
            "the dry run's receipt is the erase's"
        );
        let mut expected = selected.to_vec();
        expected.sort_unstable();
        assert_eq!(
            wet.versions, expected,
            "each matching series goes whole, the one that left the notebook included"
        );
        assert_eq!(wet.series_erased, 3);
        assert_eq!(
            wet.cold_objects_pending, 0,
            "a forgotten version has no cold object"
        );
        assert!(!wet.more_remaining);
        assert_eq!(footprint(&h.pool, &selected).await, [0, 0, 0, 0, 5]);
        assert_eq!(
            footprint(&h.pool, &[other]).await,
            [1, 0, 1, 1, 0],
            "a series that never matched is untouched"
        );

        let again = erase(&h.engine, &authz, owner, selection(), EraseMode::Erase).await?;
        assert_eq!(again.series_erased, 0, "nothing matches any more");
        Ok(())
    })
    .await;
}

/// The predicates are AND-joined and narrow the owner's series only: a row
/// of another owner with the same values is never selected.
#[tokio::test]
async fn sidecar_equals_joins_its_predicates_inside_the_owner() {
    run(async |h| {
        let (owner, authz) = personal();
        let notebook = h.notebook(&owner).await;
        let hit = ingest(&h.engine, &authz, owner, &note(notebook, "shared"), None).await;
        let other_key = ingest(&h.engine, &authz, owner, &note(notebook, "other"), None).await;
        let (stranger, stranger_authz) = personal();
        let stranger_notebook = h.notebook(&stranger).await;
        let theirs = ingest(
            &h.engine,
            &stranger_authz,
            stranger,
            &note(stranger_notebook, "shared"),
            None,
        )
        .await;

        let receipt = erase(
            &h.engine,
            &authz,
            owner,
            SeriesSelection::SidecarEquals {
                schema: note_schema(),
                predicates: vec![
                    ("notebook_id".to_owned(), SidecarAtom::Uuid(notebook)),
                    ("key".to_owned(), SidecarAtom::Text("shared".to_owned())),
                ],
            },
            EraseMode::Erase,
        )
        .await?;
        assert_eq!(receipt.versions, vec![hit]);
        assert_eq!(footprint(&h.pool, &[other_key]).await[0], 1);

        let receipt = erase(
            &h.engine,
            &authz,
            owner,
            SeriesSelection::SidecarEquals {
                schema: note_schema(),
                predicates: vec![("key".to_owned(), SidecarAtom::Text("shared".to_owned()))],
            },
            EraseMode::Erase,
        )
        .await?;
        assert_eq!(
            receipt.series_erased, 0,
            "another owner's matching row is out of the selection"
        );
        assert_eq!(footprint(&h.pool, &[theirs]).await, [1, 0, 1, 1, 0]);
        Ok(())
    })
    .await;
}

/// The declared clock is the payload's, not admission: a backfilled note
/// ages by its `written_at`. The NEWEST version's value decides — a series
/// whose newest version is recent keeps every version, one whose newest
/// version is old goes whole — and a forgotten newest version keeps its
/// sidecar row, so it still carries the value that ages its series.
#[tokio::test]
async fn declared_before_ages_series_by_their_newest_versions_declared_time() {
    run(async |h| {
        let (owner, authz) = personal();
        let notebook = h.notebook(&owner).await;
        let now = time::OffsetDateTime::now_utc();
        let old = now - time::Duration::days(30);
        let cutoff = now - time::Duration::days(1);

        let backfilled = ingest(
            &h.engine,
            &authz,
            owner,
            &note_at(notebook, "f1", old),
            None,
        )
        .await;
        let revived_v1 = ingest(
            &h.engine,
            &authz,
            owner,
            &note_at(notebook, "r1", old),
            None,
        )
        .await;
        let revived = handle_of(&h.pool, revived_v1).await;
        let revived_v2 = ingest(
            &h.engine,
            &authz,
            owner,
            &note_at(notebook, "r2", now),
            Some(revived),
        )
        .await;
        let corrected_v1 = ingest(
            &h.engine,
            &authz,
            owner,
            &note_at(notebook, "k1", now),
            None,
        )
        .await;
        let corrected = handle_of(&h.pool, corrected_v1).await;
        let corrected_v2 = ingest(
            &h.engine,
            &authz,
            owner,
            &note_at(notebook, "k2", old),
            Some(corrected),
        )
        .await;
        let forgotten_v1 = ingest(
            &h.engine,
            &authz,
            owner,
            &note_at(notebook, "w1", old),
            None,
        )
        .await;
        let forgotten = handle_of(&h.pool, forgotten_v1).await;
        let forgotten_v2 = ingest(
            &h.engine,
            &authz,
            owner,
            &note_at(notebook, "w2", old),
            Some(forgotten),
        )
        .await;
        h.engine.forget_memory(&authz, owner, forgotten_v2).await?;

        let by_admission = erase(
            &h.engine,
            &authz,
            owner,
            SeriesSelection::AdmittedBefore {
                schema: note_schema(),
                cutoff,
            },
            EraseMode::DryRun,
        )
        .await?;
        assert_eq!(
            by_admission.series_erased, 0,
            "every note was admitted after the cutoff"
        );

        let receipt = erase(
            &h.engine,
            &authz,
            owner,
            SeriesSelection::DeclaredBefore {
                schema: note_schema(),
                column: "written_at".to_owned(),
                cutoff,
            },
            EraseMode::Erase,
        )
        .await?;
        let mut expected = vec![
            backfilled,
            corrected_v1,
            corrected_v2,
            forgotten_v1,
            forgotten_v2,
        ];
        expected.sort_unstable();
        assert_eq!(receipt.versions, expected);
        assert!(!receipt.more_remaining);
        assert_eq!(
            footprint(&h.pool, &[revived_v1, revived_v2]).await,
            [2, 0, 2, 2, 0],
            "a series whose newest version is recent keeps its old version too"
        );
        assert_eq!(
            footprint(&h.pool, &[forgotten_v1, forgotten_v2]).await,
            [0, 0, 0, 0, 2],
            "a forgotten newest version keeps its declared value, so its old series goes"
        );
        Ok(())
    })
    .await;
}

/// Both sidecar selections page like `AdmittedBefore`: a call stops at the
/// cap, says more remain, and takes its oldest first — by the declared
/// value for `DeclaredBefore`, by admission for `SidecarEquals`.
#[tokio::test]
async fn sidecar_selections_page_at_the_cap_oldest_first() {
    run(async |h| {
        let (owner, authz) = personal();
        let notebook = h.notebook(&owner).await;
        let base = time::OffsetDateTime::now_utc() - time::Duration::days(30);
        // The first admitted carries the newest written time.
        let ids = seed_notes(&h.pool, owner, notebook, Some(base)).await;

        let declared = erase(
            &h.engine,
            &authz,
            owner,
            SeriesSelection::DeclaredBefore {
                schema: note_schema(),
                column: "written_at".to_owned(),
                cutoff: base + time::Duration::days(1),
            },
            EraseMode::DryRun,
        )
        .await?;
        assert_eq!(
            declared.versions,
            ids[1..].to_vec(),
            "the oldest written times first, so the first admission waits"
        );
        assert!(declared.more_remaining);

        let selection = || SeriesSelection::SidecarEquals {
            schema: note_schema(),
            predicates: vec![("notebook_id".to_owned(), SidecarAtom::Uuid(notebook))],
        };
        let first = erase(&h.engine, &authz, owner, selection(), EraseMode::Erase).await?;
        assert_eq!(first.versions, ids[..MAX_ERASE_SERIES_PER_CALL].to_vec());
        assert!(first.more_remaining);
        let second = erase(&h.engine, &authz, owner, selection(), EraseMode::Erase).await?;
        assert_eq!(second.versions, vec![ids[MAX_ERASE_SERIES_PER_CALL]]);
        assert!(!second.more_remaining);
        Ok(())
    })
    .await;
}

/// A sidecar selection outside the spiice, or naming a column the sidecar
/// does not hold — or, for `DeclaredBefore`, one that is not `timestamptz`
/// — is refused before any delete.
#[tokio::test]
async fn a_sidecar_selection_outside_its_declaration_is_refused_before_any_delete() {
    run(async |h| {
        let (owner, authz) = personal();
        let notebook = h.notebook(&owner).await;
        let old = time::OffsetDateTime::now_utc() - time::Duration::days(30);
        let fact = ingest(
            &h.engine,
            &authz,
            owner,
            &note_at(notebook, "x1", old),
            None,
        )
        .await;
        let before = footprint(&h.pool, &[fact]).await;
        let cutoff = time::OffsetDateTime::now_utc();
        let foreign = || SchemaId::new("another-spiice/thing-v1".into());

        for selection in [
            SeriesSelection::SidecarEquals {
                schema: foreign(),
                predicates: vec![("notebook_id".to_owned(), SidecarAtom::Uuid(notebook))],
            },
            SeriesSelection::DeclaredBefore {
                schema: foreign(),
                column: "written_at".to_owned(),
                cutoff,
            },
        ] {
            assert_eq!(
                refusal_kind(erase(&h.engine, &authz, owner, selection, EraseMode::Erase).await),
                SeriesEraseRefusalKind::ForeignSchema
            );
        }

        let empty = invalid_argument(
            erase(
                &h.engine,
                &authz,
                owner,
                SeriesSelection::SidecarEquals {
                    schema: note_schema(),
                    predicates: Vec::new(),
                },
                EraseMode::Erase,
            )
            .await,
        );
        assert!(empty.contains("at least one column predicate"), "{empty}");

        let unknown = invalid_argument(
            erase(
                &h.engine,
                &authz,
                owner,
                SeriesSelection::SidecarEquals {
                    schema: note_schema(),
                    predicates: vec![("no_such_column".to_owned(), SidecarAtom::Bool(true))],
                },
                EraseMode::Erase,
            )
            .await,
        );
        assert!(unknown.contains("no_such_column"), "{unknown}");

        for column in ["key", "no_such_column"] {
            let refused = invalid_argument(
                erase(
                    &h.engine,
                    &authz,
                    owner,
                    SeriesSelection::DeclaredBefore {
                        schema: note_schema(),
                        column: column.to_owned(),
                        cutoff,
                    },
                    EraseMode::Erase,
                )
                .await,
            );
            assert!(refused.contains(column), "{refused}");
        }

        assert_eq!(
            footprint(&h.pool, &[fact]).await,
            before,
            "no refusal deleted anything"
        );
        Ok(())
    })
    .await;
}

fn note_selection() -> SeriesSelection {
    SeriesSelection::AdmittedBefore {
        schema: note_schema(),
        cutoff: time::OffsetDateTime::now_utc() + time::Duration::seconds(1),
    }
}

/// One mail, two attachments and 1,100 pages are 1,103 versions: more than a
/// page. The pages go first, in the first commit, and the attachments and the
/// mail in the second, so no commit leaves a page referencing an erased
/// attachment. An `Ids` list reaching the same closure is refused whole.
#[tokio::test]
async fn an_oversize_closure_is_erased_leaves_first_across_two_calls() {
    run(async |h| {
        let (owner, authz) = personal();
        let notebook_id = h.notebook(&owner).await;
        let mail = seed_mail(&h.pool, owner, notebook_id, &[550, 550]).await;
        let all = mail.all();
        assert_eq!(all.len(), 1103);

        assert_eq!(
            refusal_kind(
                erase(
                    &h.engine,
                    &authz,
                    owner,
                    SeriesSelection::Ids(vec![mail.seed]),
                    EraseMode::Erase,
                )
                .await
            ),
            SeriesEraseRefusalKind::OverCap,
            "an id list is erased whole or not at all"
        );
        assert_eq!(standing(&h.pool, &all).await, [1103, 1102]);

        let dry = erase(
            &h.engine,
            &authz,
            owner,
            note_selection(),
            EraseMode::DryRun,
        )
        .await?;
        assert_eq!(dry.versions.len(), MAX_ERASE_VERSIONS_PER_CALL);
        assert!(dry.more_remaining);
        assert_eq!(
            standing(&h.pool, &all).await,
            [1103, 1102],
            "a dry run erases nothing"
        );

        let first = erase(&h.engine, &authz, owner, note_selection(), EraseMode::Erase).await?;
        assert_eq!(first.versions, dry.versions, "a dry run reports the page");
        assert!(first.more_remaining);
        assert_eq!(first.series_erased, 1024);
        assert_eq!(first.referencing_series, 1024);
        assert!(
            first.versions.iter().all(|t| mail.pages.contains(t)),
            "the first page is pages only"
        );
        assert_eq!(
            standing(&h.pool, &[&[mail.seed][..], &mail.attachments].concat()).await,
            [3, 2],
            "the mail and both attachments stand"
        );
        assert_eq!(
            standing(&h.pool, &mail.pages).await,
            [76, 76],
            "every page left still has its attachment"
        );

        let second = erase(&h.engine, &authz, owner, note_selection(), EraseMode::Erase).await?;
        assert_eq!(
            second.versions.len(),
            79,
            "76 pages, 2 attachments, the mail"
        );
        assert_eq!(second.referencing_series, 78);
        assert!(!second.more_remaining);
        assert_eq!(standing(&h.pool, &all).await, [0, 0]);

        let third = erase(&h.engine, &authz, owner, note_selection(), EraseMode::Erase).await?;
        assert_eq!(third.series_erased, 0, "nothing is left");
        assert!(!third.more_remaining);
        Ok(())
    })
    .await;
}

/// An older mail is wholly worked before a newer one is touched, however
/// large it is, and the newer follows as soon as a page has room for it.
#[tokio::test]
async fn the_oldest_seed_is_worked_before_a_later_one() {
    run(async |h| {
        let (owner, authz) = personal();
        let notebook_id = h.notebook(&owner).await;
        let old = seed_mail(&h.pool, owner, notebook_id, &[550, 550]).await;
        let young = seed_mail(&h.pool, owner, notebook_id, &[3]).await;

        let first = erase(&h.engine, &authz, owner, note_selection(), EraseMode::Erase).await?;
        assert_eq!(first.versions.len(), MAX_ERASE_VERSIONS_PER_CALL);
        assert!(first.more_remaining);
        assert_eq!(
            standing(&h.pool, &young.all()).await,
            [5, 4],
            "the newer mail is untouched while the older one has pages left"
        );

        let second = erase(&h.engine, &authz, owner, note_selection(), EraseMode::Erase).await?;
        assert!(!second.more_remaining);
        assert_eq!(
            second.versions.len(),
            79 + 5,
            "the older rest, then the newer"
        );
        assert_eq!(standing(&h.pool, &old.all()).await, [0, 0]);
        assert_eq!(standing(&h.pool, &young.all()).await, [0, 0]);
        Ok(())
    })
    .await;
}

/// A unit that cannot fit a page is refused before the first page is erased,
/// not after the series ahead of it are gone: here a series superseded 1,100
/// times, which references the mail beside its small attachment.
#[tokio::test]
async fn an_indivisible_unit_over_a_page_is_refused_before_any_delete() {
    run(async |h| {
        let (owner, authz) = personal();
        let notebook_id = h.notebook(&owner).await;
        let mail = seed_mail(&h.pool, owner, notebook_id, &[3]).await;
        let long = seed_long_series(&h.pool, owner, mail.seed, 1100).await;
        let all = [mail.all(), long].concat();
        let before = standing(&h.pool, &all).await;

        for mode in [EraseMode::DryRun, EraseMode::Erase] {
            assert_eq!(
                refusal_kind(erase(&h.engine, &authz, owner, note_selection(), mode).await),
                SeriesEraseRefusalKind::OverCap
            );
        }
        assert_eq!(
            standing(&h.pool, &all).await,
            before,
            "the small series ahead of it were not erased"
        );
        Ok(())
    })
    .await;
}

/// An older mail that fits a page is erased even when a later mail's closure
/// holds one series over a page. The refusal comes on the next call, when
/// that mail is the oldest one left, and does not roll the older page back.
#[tokio::test]
async fn an_older_seed_commits_before_a_later_indivisible_one_is_refused() {
    run(async |h| {
        let (owner, authz) = personal();
        let notebook_id = h.notebook(&owner).await;
        let old = seed_mail(&h.pool, owner, notebook_id, &[1]).await;
        let young = seed_mail(&h.pool, owner, notebook_id, &[1]).await;
        let long = seed_long_series(&h.pool, owner, young.seed, 1100).await;
        let young_before = standing(&h.pool, &young.all()).await;
        let long_before = standing(&h.pool, &long).await;

        let first = erase(&h.engine, &authz, owner, note_selection(), EraseMode::Erase).await?;
        assert!(first.more_remaining);
        assert_eq!(standing(&h.pool, &old.all()).await, [0, 0]);
        assert_eq!(standing(&h.pool, &young.all()).await, young_before);
        assert_eq!(standing(&h.pool, &long).await, long_before);

        assert_eq!(
            refusal_kind(erase(&h.engine, &authz, owner, note_selection(), EraseMode::Erase).await),
            SeriesEraseRefusalKind::OverCap
        );
        assert_eq!(standing(&h.pool, &young.all()).await, young_before);
        assert_eq!(standing(&h.pool, &long).await, long_before);
        Ok(())
    })
    .await;
}

fn stamp_selection() -> SeriesSelection {
    SeriesSelection::AdmittedBefore {
        schema: SchemaId::new(StampV1::SCHEMA_ID.into()),
        cutoff: time::OffsetDateTime::now_utc() + time::Duration::seconds(1),
    }
}

/// One cap governs a retention page and an `Ids` list. A ring of series that
/// reference one another is one unit, so a ring over the series cap is refused
/// by both before any delete, and a ring at the cap is erased by both: what a
/// page erases and records can be erased again from its receipt.
#[tokio::test]
async fn a_ring_over_the_series_cap_is_refused_by_a_page_and_an_id_list_alike() {
    run(async |h| {
        let (owner, authz) = personal();
        let ring = seed_ring(&h.pool, owner, MAX_ERASE_SERIES_PER_CALL + 1).await;
        let before = standing(&h.pool, &ring).await;
        assert_eq!(before, [257, 257], "every stamp cites a stamp");
        for mode in [EraseMode::DryRun, EraseMode::Erase] {
            assert_eq!(
                refusal_kind(erase(&h.engine, &authz, owner, stamp_selection(), mode).await),
                SeriesEraseRefusalKind::OverCap,
                "a page refuses the ring"
            );
            assert_eq!(
                refusal_kind(
                    erase(
                        &h.engine,
                        &authz,
                        owner,
                        SeriesSelection::Ids(ring[..1].to_vec()),
                        mode,
                    )
                    .await
                ),
                SeriesEraseRefusalKind::OverCap,
                "an id list refuses the ring"
            );
        }
        assert_eq!(standing(&h.pool, &ring).await, before, "nothing was erased");
        Ok(())
    })
    .await;
}

/// The ring at the cap: a page erases it whole, and the receipt's ids erase
/// the same ring through `Ids`.
#[tokio::test]
async fn a_ring_at_the_series_cap_is_erased_by_a_page_and_again_by_its_receipt() {
    run(async |h| {
        let (owner, authz) = personal();
        let ring = seed_ring(&h.pool, owner, MAX_ERASE_SERIES_PER_CALL).await;

        let page = erase(
            &h.engine,
            &authz,
            owner,
            stamp_selection(),
            EraseMode::DryRun,
        )
        .await?;
        let mut named = page.versions.clone();
        named.sort_unstable();
        assert_eq!(named, ring, "the page is the whole ring");
        assert!(!page.more_remaining);

        let again = erase(
            &h.engine,
            &authz,
            owner,
            SeriesSelection::Ids(page.versions.clone()),
            EraseMode::Erase,
        )
        .await?;
        let mut erased = again.versions.clone();
        erased.sort_unstable();
        assert_eq!(erased, ring);
        assert_eq!(standing(&h.pool, &ring).await, [0, 0]);
        Ok(())
    })
    .await;
}

/// A remote `VectorIndex` that pauses the next `put_batch` call so a concurrent
/// `erase_own_series` observes an active write-ahead publish intent.
#[derive(Default)]
struct PausableSeriesVectorIndex {
    inner: proxiima_core::storage_ports::InMemoryVectorIndex,
    pause_next: std::sync::atomic::AtomicBool,
    entered: tokio::sync::Notify,
    release: tokio::sync::Notify,
}

#[async_trait::async_trait]
impl proxiima_core::storage_ports::VectorIndex for PausableSeriesVectorIndex {
    async fn put_batch(
        &self,
        entries: &[proxiima_core::storage_ports::VectorPut<'_>],
    ) -> Result<(), proxiima_core::storage_ports::VectorPutBatchError> {
        if self
            .pause_next
            .swap(false, std::sync::atomic::Ordering::SeqCst)
        {
            self.entered.notify_one();
            self.release.notified().await;
        }
        self.inner.put_batch(entries).await
    }

    async fn delete(
        &self,
        keys: &[proxiima_core::storage_ports::VectorKey],
        fence: i64,
    ) -> Result<(), proxiima_core::StorageError> {
        self.inner.delete(keys, fence).await
    }

    async fn set_owner(
        &self,
        targets: &[proxiima_core::storage_ports::VectorMetadataTarget],
        owner: OwnerId,
        revision: i64,
    ) -> Result<(), proxiima_core::StorageError> {
        self.inner.set_owner(targets, owner, revision).await
    }

    async fn set_head(
        &self,
        targets: &[proxiima_core::storage_ports::VectorMetadataTarget],
        is_head: bool,
        revision: i64,
    ) -> Result<(), proxiima_core::StorageError> {
        self.inner.set_head(targets, is_head, revision).await
    }

    async fn nearest(
        &self,
        filter: &proxiima_core::storage_ports::VectorCandidateFilter,
        query: &proxiima_core::SpaceVector,
        window: u32,
    ) -> Result<proxiima_core::storage_ports::VectorCandidatePage, proxiima_core::StorageError>
    {
        self.inner.nearest(filter, query, window).await
    }

    async fn entries(
        &self,
        after: Option<&proxiima_core::storage_ports::VectorKey>,
        limit: u32,
    ) -> Result<proxiima_core::storage_ports::VectorEntryPage, proxiima_core::StorageError> {
        self.inner.entries(after, limit).await
    }
}

/// Series erase against a remote vector index preserves typed
/// `SeriesEraseError::Retryable` (HTTP 503) when encountering an active
/// write-ahead publish intent, leaves `EraseMode::DryRun` side-effect-free,
/// durably invalidates the intent on `EraseMode::Erase`, and succeeds cleanly
/// on retry while fencing the delayed publisher.
#[tokio::test]
async fn series_erase_with_in_flight_remote_put_returns_typed_retryable_and_fences_publisher() {
    use proxiima::spiice::{PgSidecarRegistry, SpiiceBundle, register_core_pg_sidecars};
    use proxiima_core::storage_ports::{
        EmbeddingWrite, EmbeddingWritePort, EmbeddingWriteProof, VectorIndex,
    };
    use proxiima_core::{
        EmbeddableEntityRef, EmbeddingDim, EmbeddingSpace, MemoryKind, SpaceVector,
    };
    use proxiima_storage_pg::{PgPlatformScope, PgStorage, PgTuning};
    use std::sync::Arc;

    let db = example_engine::migrated_db("series_erase_remote_intent").await;
    example_engine::initialize_store_number(&db)
        .await
        .expect("store number");
    let mut registry = proxiima_core::SpiiceRegistry::new();
    proxiima_example::ExampleSpiice::register(&mut registry).expect("example spiice");
    let registry = registry.freeze_or_panic_for_tests();
    let mut sidecars = PgSidecarRegistry::new();
    register_core_pg_sidecars(&mut sidecars);
    proxiima_example::ExampleSpiice::register_pg_sidecars(&mut sidecars);
    let sidecars = sidecars
        .freeze_against(&registry)
        .expect("example sidecars");
    let platform_pool =
        example_engine::fixture_pool(db.platform_url(), example_engine::ENGINE_POOL_CONNECTIONS)
            .await
            .expect("platform pool");
    let platform_scope =
        PgPlatformScope::new(platform_pool, &["proxiima_core", "proxiima_example"])
            .await
            .expect("platform scope");
    let index = Arc::new(PausableSeriesVectorIndex::default());
    let pg = Arc::new(
        PgStorage::connect_with_vector_index(
            db.runtime_url(),
            example_engine::engine_pool_config(),
            PgTuning::default(),
            platform_scope,
            0,
            index.clone(),
        )
        .await
        .expect("pg storage with host vector index")
        .with_sidecars(sidecars)
        .await
        .expect("sidecars")
        .with_spiices(&registry),
    );
    let engine = Engine::new_or_panic_for_tests(registry, pg.clone().storage_ports());
    let pool = example_engine::fixture_pool(&db.admin_url(), 2)
        .await
        .expect("admin pool");

    let (owner, authz) = personal();
    let notebook_id = proxiima_example::testkit::register_notebook(
        &pool,
        &proxiima_core::test_fixtures::owner_scope_for_tests(&[owner]),
        owner,
        "fixture notebook",
    )
    .await
    .expect("notebook");
    let target = ingest(&engine, &authz, owner, &note(notebook_id, "r1"), None).await;

    index
        .pause_next
        .store(true, std::sync::atomic::Ordering::SeqCst);
    let pub_pg = pg.clone();
    let publisher = tokio::spawn(async move {
        let mut vals = vec![0.0_f32; 384];
        vals[0] = 1.0;
        let vecs = [SpaceVector::new(
            EmbeddingSpace::new("series-erase-test", EmbeddingDim::D384),
            vals,
        )
        .unwrap()];
        pub_pg
            .insert_embeddings(&[EmbeddingWrite {
                owner: &owner,
                entity: EmbeddableEntityRef::Memory {
                    kind: MemoryKind::Fact,
                    memory_id: target,
                },
                vectors: &vecs,
                route_revision: None,
                proof: EmbeddingWriteProof::for_direct_write_for_tests(),
            }])
            .await
    });
    tokio::time::timeout(std::time::Duration::from_secs(10), index.entered.notified())
        .await
        .expect("publisher reached put_batch");

    // DryRun must report the series without disturbing the active publish intent.
    let dry = erase(
        &engine,
        &authz,
        owner,
        SeriesSelection::Ids(vec![target]),
        EraseMode::DryRun,
    )
    .await
    .expect("dry run succeeds");
    assert_eq!(dry.versions, [target]);
    let intents_after_dry: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM proxiima_core.vector_index_debt
          WHERE entity_id = $1 AND generation > 0",
    )
    .bind(target.into_inner())
    .fetch_one(&pool)
    .await
    .expect("intent count");
    assert_eq!(intents_after_dry, 1, "dry run must not invalidate intent");

    // First Erase attempt durably invalidates the intent and returns typed `Retryable` (not Protocol internal).
    let first = erase(
        &engine,
        &authz,
        owner,
        SeriesSelection::Ids(vec![target]),
        EraseMode::Erase,
    )
    .await;
    assert!(
        matches!(first, Err(SeriesEraseError::Retryable(_))),
        "expected typed SeriesEraseError::Retryable, got {first:?}"
    );
    let intents_after_first: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM proxiima_core.vector_index_debt
          WHERE entity_id = $1 AND generation > 0",
    )
    .bind(target.into_inner())
    .fetch_one(&pool)
    .await
    .expect("intent count");
    assert_eq!(intents_after_first, 0);

    // Retry commits cleanly and fences the provider key.
    let second = erase(
        &engine,
        &authz,
        owner,
        SeriesSelection::Ids(vec![target]),
        EraseMode::Erase,
    )
    .await
    .expect("retry erase succeeds");
    assert_eq!(second.versions, [target]);

    // Release delayed publisher: provider fence rejects late put, and Tx 2 skips
    // the already-erased entity (`embedding_version == 0`, no head committed).
    index.release.notify_one();
    let pub_result = tokio::time::timeout(std::time::Duration::from_secs(10), publisher)
        .await
        .expect("publisher joined")
        .expect("publisher task ok")
        .expect("erased target skips without committing a head");
    assert_eq!(pub_result.len(), 1);
    assert_eq!(pub_result[0].embedding_version, 0);
    assert!(
        index
            .inner
            .entries(None, 10)
            .await
            .expect("entries")
            .entries
            .is_empty(),
        "delayed put must be fenced out of the remote index"
    );
    let heads: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM proxiima_core.embedding_heads WHERE entity_id = $1",
    )
    .bind(target.into_inner())
    .fetch_one(&pool)
    .await
    .expect("heads count");
    assert_eq!(heads, 0);
    pool.close().await;
}
