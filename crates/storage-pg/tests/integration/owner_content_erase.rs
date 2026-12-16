//! A content erase takes every memory, goal and cited file of a person's own
//! space and keeps the person
//! (`Proxiima.ErasureExport.a_content_erase_keeps_the_person_and_leaves_no_content`).

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use proxiima_core::owner_inverse::{
    EraseAuthorization, OwnerEraseOutcome, OwnerEraseRefusal, OwnerEraseTarget, OwnerSurfaces,
};
use proxiima_core::storage_ports::OwnerWritePermit;
use proxiima_core::storage_ports::{FactIngestPort, MemoryReadPort, OwnerInversePort};
use proxiima_core::test_fixtures::owner_scope_for_tests;
use proxiima_core::verbs::fact_ingest::FactWriteCommand;
use proxiima_core::verbs::query::{EntityKind, MemorySearchRequest, SearchMode};
use proxiima_core::verbs::schema::MemorySearchProjection;
use proxiima_core::{
    AccessCeiling, ColdObjectStore, GoalAccess, GroupId, MemoryKind, ObjectStoreId, OwnerId,
    PurgeDeleted, Relation, Role, SchemaId, SchemaVersion, StorageError, UserId,
};
use proxiima_pg_testkit::{db_url, drop_db};
use proxiima_storage_pg::PgStorage;
use proxiima_storage_pg::test_fixtures::{
    TestGoal, TestMemory, TestNote, add_member, create_core_db, create_embedding, create_group,
    insert_goal_grant,
};
use sqlx::PgPool;
use uuid::Uuid;

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

/// An object store holding what the uploads below left in it.
#[derive(Debug)]
struct Bucket {
    objects: Mutex<BTreeMap<String, Vec<u8>>>,
    store: ObjectStoreId,
}

impl Bucket {
    fn new() -> Self {
        Self {
            objects: Mutex::default(),
            store: ObjectStoreId::parse("s3:aws/bucket").expect("test store id"),
        }
    }

    fn put(&self, key: &str) {
        self.objects
            .lock()
            .expect("objects")
            .insert(key.to_owned(), b"bytes".to_vec());
    }

    fn holds(&self, key: &str) -> bool {
        self.objects.lock().expect("objects").contains_key(key)
    }
}

#[async_trait::async_trait]
impl ColdObjectStore for Bucket {
    fn store_id(&self) -> &ObjectStoreId {
        &self.store
    }

    async fn delete(&self, key: &str) -> Result<PurgeDeleted, StorageError> {
        let removed = self.objects.lock().expect("objects").remove(key);
        Ok(PurgeDeleted::from_versions(u64::from(removed.is_some())))
    }
}

fn surfaces() -> OwnerSurfaces {
    OwnerSurfaces::for_registry(&proxiima_core::SpiiceRegistry::new().freeze_or_panic_for_tests())
}

fn fact(key: &str) -> FactWriteCommand {
    FactWriteCommand {
        schema_id: SchemaId::new("core/test-fact-v1".to_owned()),
        schema_version: SchemaVersion::new(1),
        handle: None,
        source_id: Some("src".to_owned()),
        ingest_key: Some(key.to_owned()),
        payload: Vec::new(),
        rendered_text: None,
        lexical_language: None,
        receipt: None,
        occurred_at: None,
        citation: None,
        additional_references: Vec::new(),
        refs: Vec::new(),
        blob_id: None,
        kind: MemoryKind::Fact,
        request: None,
    }
}

async fn write(pg: &PgStorage, owner: OwnerId, key: &str) -> Result<Uuid, StorageError> {
    let permit = OwnerWritePermit::new_for_tests(owner, MemoryKind::Fact);
    pg.ingest_fact_atomic(&permit, &fact(key), None)
        .await
        .map(|written| written.memory_id.into_inner())
}

/// What a caller's decision to erase a person's content rests on: its cutoff
/// and the store's count of owner moves it read then. A retry reuses it.
#[derive(Debug, Clone, Copy)]
struct Decision {
    cutoff: time::OffsetDateTime,
    owner_moves: u64,
}

/// Decide now: a cutoff strictly between the admissions written before and
/// after it (the writes mint their ids from this process's clock, and one
/// admitted in the cutoff's own millisecond counts as after it), and the
/// store's count of owner moves.
async fn decide(pg: &PgStorage) -> TestResult<Decision> {
    tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    let cutoff = time::OffsetDateTime::now_utc();
    let owner_moves = pg.owner_moves().await?;
    tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    Ok(Decision {
        cutoff,
        owner_moves,
    })
}

fn content_target(user: UserId, decision: Decision) -> OwnerEraseTarget {
    OwnerEraseTarget::PersonalOwnerContent {
        user_id: user,
        cutoff: decision.cutoff,
        owner_moves: decision.owner_moves,
    }
}

async fn erase_content(
    pg: &PgStorage,
    user: UserId,
    decision: Decision,
) -> Result<OwnerEraseOutcome, StorageError> {
    let auth = EraseAuthorization::new_for_tests(content_target(user, decision));
    pg.erase_personal_owner_content(&auth, user, &surfaces())
        .await
}

fn refusal(outcome: &OwnerEraseOutcome) -> Option<&OwnerEraseRefusal> {
    match outcome {
        OwnerEraseOutcome::Refused { reason, .. } => Some(reason),
        _ => None,
    }
}

fn completed(outcome: OwnerEraseOutcome) -> proxiima_core::OwnerEraseCounts {
    match outcome {
        OwnerEraseOutcome::Completed {
            counts,
            cold_object_purge_pending: false,
            ..
        } => counts,
        other => panic!("expected a completed erase with no purge debt, got {other:?}"),
    }
}

fn note_projection() -> MemorySearchProjection {
    proxiima_core::SpiiceRegistry::new()
        .freeze_or_panic_for_tests()
        .search_projections()
        .iter()
        .find(|projection| projection.schema_id.as_str() == "core/agent-note-v1")
        .expect("the note schema is a search surface")
        .clone()
}

/// The notes of `owner` a lexical search for `query` finds.
async fn search_hits(pg: &PgStorage, owner: OwnerId, query: &str) -> TestResult<Vec<Uuid>> {
    let request = MemorySearchRequest {
        read_owners: vec![owner],
        kind: Some(EntityKind::Fact),
        ..MemorySearchRequest::matching(
            proxiima_core::verbs::query::MemorySearchScope::Owner(owner),
            query.into(),
            SearchMode::Lexical,
            8,
        )
    };
    let page = pg
        .search_memories(
            Some(&owner_scope_for_tests(&[owner])),
            &request,
            &[note_projection()],
        )
        .await?;
    Ok(page
        .results
        .iter()
        .map(|hit| hit.memory_id.into_inner())
        .collect())
}

/// What the store holds of `owner`'s own space: memory versions (forgotten
/// ones included), the distinct schemas they carry, goals, blobs and uploads.
#[derive(Debug, PartialEq, Eq)]
struct OwnSpace {
    memories: i64,
    schemas: i64,
    goals: i64,
    blobs: i64,
    uploads: i64,
}

async fn own_space(pool: &PgPool, owner: OwnerId) -> Result<OwnSpace, sqlx::Error> {
    let (memories, schemas, goals, blobs, uploads) = sqlx::query_as(
        "SELECT
             (SELECT count(*) FROM proxiima_core.memory_including_forgotten WHERE owner_id = $1),
             (SELECT count(DISTINCT schema_id)
                FROM proxiima_core.memory_including_forgotten WHERE owner_id = $1),
             (SELECT count(*) FROM proxiima_core.goal WHERE owner_id = $1),
             (SELECT count(*) FROM proxiima_core.blob WHERE owner_id = $1),
             (SELECT count(*) FROM proxiima_core.blob_uploads WHERE owner_id = $1)",
    )
    .bind(owner.into_inner())
    .fetch_one(pool)
    .await?;
    Ok(OwnSpace {
        memories,
        schemas,
        goals,
        blobs,
        uploads,
    })
}

const EMPTY: OwnSpace = OwnSpace {
    memories: 0,
    schemas: 0,
    goals: 0,
    blobs: 0,
    uploads: 0,
};

/// The memory and goal versions `owner` holds now, read before an erase so
/// what derives from them is asked by these ids afterwards.
async fn entities(pool: &PgPool, owner: OwnerId) -> Result<Vec<Uuid>, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT t FROM proxiima_core.memory_including_forgotten WHERE owner_id = $1
         UNION ALL
         SELECT t FROM proxiima_core.goal WHERE owner_id = $1",
    )
    .bind(owner.into_inner())
    .fetch_all(pool)
    .await
}

/// The embeddings and sketches derived from `ids`: `(embeddings, sketches)`.
async fn derived(pool: &PgPool, ids: &[Uuid]) -> Result<(i64, i64), sqlx::Error> {
    sqlx::query_as(
        "SELECT
             (SELECT count(*) FROM proxiima_core.embeddings WHERE entity_id = ANY($1)),
             (SELECT count(*) FROM proxiima_core.sketch WHERE t = ANY($1))",
    )
    .bind(ids)
    .fetch_one(pool)
    .await
}

/// What keeps the person a person here: the owner row, the removed mark,
/// the group membership and the goal grant held in the group's space.
#[derive(Debug, PartialEq, Eq)]
struct Person {
    registered: bool,
    removed: bool,
    memberships: i64,
    grants_held: i64,
}

async fn person(pool: &PgPool, owner: OwnerId) -> Result<Person, sqlx::Error> {
    let (registered, removed, memberships, grants_held) = sqlx::query_as(
        "SELECT
             EXISTS (SELECT 1 FROM proxiima_core.owners WHERE owner_id = $1),
             EXISTS (SELECT 1 FROM proxiima_core.removed_owners WHERE owner_id = $1),
             (SELECT count(*) FROM proxiima_core.group_memberships WHERE member_user_id = $1),
             (SELECT count(*) FROM proxiima_core.goal_access_grant WHERE subject_id = $1)",
    )
    .bind(owner.into_inner())
    .fetch_one(pool)
    .await?;
    Ok(Person {
        registered,
        removed,
        memberships,
        grants_held,
    })
}

const KEPT: Person = Person {
    registered: true,
    removed: false,
    memberships: 1,
    grants_held: 1,
};

/// Who wrote the version `t`, if it is still stored.
async fn writer_of(pool: &PgPool, t: Uuid) -> Result<Option<Uuid>, sqlx::Error> {
    sqlx::query_scalar("SELECT by FROM proxiima_core.memory_including_forgotten WHERE t = $1")
        .bind(t)
        .fetch_optional(pool)
        .await
}

/// Each test's own store, on the owned server, dropped when it ends.
async fn with_store<F, Fut>(name: &str, bucket: Arc<Bucket>, test: F)
where
    F: FnOnce(PgStorage) -> Fut,
    Fut: std::future::Future<Output = TestResult>,
{
    let db_name = format!("proxiima_test_{}", Uuid::now_v7().simple());
    create_core_db(&db_name)
        .await
        .expect("PG required for tests");
    let result = async {
        let pg = PgStorage::connect_for_tests(db_url(&db_name))
            .await?
            .with_cold(bucket);
        test(pg).await
    }
    .await;
    let _ = drop_db(&db_name).await;
    result.unwrap_or_else(|err| panic!("{name}: {err}"));
}

/// A cited file of `owner`: the citing Fact writes the blob row, the upload
/// row names the stored object, and the bucket holds it.
async fn cite_file(
    pg: &PgStorage,
    bucket: &Bucket,
    owner: OwnerId,
    seed: u8,
) -> TestResult<String> {
    let cited = TestMemory::fact()
        .cites("core/bytes-v1", [seed; 32])
        .create(pg, owner)
        .await?;
    let blob_id = cited.cited_object_id.ok_or("cited blob missing")?;
    let object_key = format!("objects/{seed}");
    // Raw INSERT: the object store writes upload rows, and no test fixture reaches it.
    sqlx::query(
        "INSERT INTO proxiima_core.blob_uploads
             (owner_id, bucket, object_store, object_key, filename, mime, expected_byte_len,
              status, blob_id, sha256, expires_at, completed_at)
         VALUES ($1, 'bucket', 's3:aws/bucket', $2, 'cited.pdf', 'application/pdf', 1,
                 'completed', $3, $4, now() + interval '1 hour', now())",
    )
    .bind(owner.into_inner())
    .bind(&object_key)
    .bind(blob_id)
    .bind(vec![seed; 32])
    .execute(pg.pool_for_tests())
    .await?;
    bucket.put(&object_key);
    Ok(object_key)
}

/// The person's own space holds Facts of a test schema, a core note, a core
/// goal, a cited file and embeddings; the person is a member of a group whose
/// space holds a note they wrote there, and holds a grant on the group's
/// goal. The content erase takes the own space whole and nothing else: the
/// person is not removed, keeps the membership and the grant, finds nothing
/// of the old space by search, and writes again. A second erase, as after a
/// lost reply, completes with zero counts.
#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn a_content_erase_takes_the_own_space_and_keeps_the_person() {
    let bucket = Arc::new(Bucket::new());
    let objects = bucket.clone();
    with_store("content erase", bucket, |pg| async move {
        let pool = pg.pool_for_tests().clone();
        let user = UserId::new(Uuid::now_v7());
        let owner = OwnerId::from(user);
        let group = GroupId::new(Uuid::now_v7());
        let space = OwnerId::from(group);
        create_group(&pool, group).await?;
        add_member(&pool, group, user, Relation::Editor).await?;

        // The own space, every kind and a core schema of each.
        let fact_t = write(&pg, owner, "own-fact").await?;
        create_embedding(
            &pg,
            owner,
            proxiima_core::MemoryId::new(fact_t),
            "test-embed",
            2,
        )
        .await?;
        let note = TestNote::new("Harbour log", "lighthouse keeper needle")
            .create(&pg, owner)
            .await?
            .memory_id
            .into_inner();
        TestGoal::new("own-goal")
            .title("Own goal")
            .create(&pg, owner)
            .await?;
        let object_key = cite_file(&pg, &objects, owner, 7).await?;

        // The group's space: a note the person wrote there, and a goal the
        // person holds a grant on.
        let group_note = TestNote::new("Harbour log", "lighthouse keeper needle")
            .written_by(user)
            .create(&pg, space)
            .await?
            .memory_id
            .into_inner();
        let group_goal = TestGoal::new("group-goal").create(&pg, space).await?;
        let reader =
            Role::new(AccessCeiling::Fact, AccessCeiling::None)?.with_goals(GoalAccess::Reads);
        insert_goal_grant(
            &pool,
            group_goal.handle,
            owner.into_inner(),
            owner.into_inner(),
            reader,
        )
        .await?;

        let cutoff = decide(&pg).await?;
        let before = own_space(&pool, owner).await?;
        assert_eq!(
            (before.memories, before.schemas, before.goals),
            (3, 2, 1),
            "the own space holds Facts of two schemas and a goal"
        );
        assert_eq!((before.blobs, before.uploads), (1, 1));
        let erased_ids = entities(&pool, owner).await?;
        let (embeddings, sketches) = derived(&pool, &erased_ids).await?;
        assert!(embeddings > 0 && sketches > 0, "{embeddings} {sketches}");
        assert_eq!(
            search_hits(&pg, owner, "lighthouse keeper").await?,
            vec![note]
        );
        let group_before = own_space(&pool, space).await?;
        let group_ids = entities(&pool, space).await?;
        let group_derived = derived(&pool, &group_ids).await?;
        assert_eq!(writer_of(&pool, group_note).await?, Some(user.into_inner()));
        assert_eq!(person(&pool, owner).await?, KEPT);

        let counts = completed(erase_content(&pg, user, cutoff).await?);
        assert_eq!(
            i64::try_from(counts.get("memories"))?,
            before.memories,
            "every version of the own space, whatever its schema"
        );
        assert_eq!(i64::try_from(counts.get("goals"))?, before.goals);
        assert_eq!(counts.get("blobs"), 1);
        assert_eq!(counts.get("blob_uploads"), 1);

        assert_eq!(own_space(&pool, owner).await?, EMPTY);
        assert_eq!(
            derived(&pool, &erased_ids).await?,
            (0, 0),
            "no embedding or sketch of an erased version remains"
        );
        assert!(
            !objects.holds(&object_key),
            "the committed erase destroys the cited object"
        );
        let debts: i64 =
            sqlx::query_scalar("SELECT count(*) FROM proxiima_core.cold_purge_pending")
                .fetch_one(&pool)
                .await?;
        assert_eq!(debts, 0, "the destroyed object owes nothing");
        assert!(
            search_hits(&pg, owner, "lighthouse keeper")
                .await?
                .is_empty()
        );

        assert_eq!(person(&pool, owner).await?, KEPT, "the person stays");
        assert_eq!(own_space(&pool, space).await?, group_before);
        assert_eq!(entities(&pool, space).await?, group_ids);
        assert_eq!(derived(&pool, &group_ids).await?, group_derived);
        assert_eq!(
            writer_of(&pool, group_note).await?,
            Some(user.into_inner()),
            "the note the person wrote in the group's space stays theirs"
        );
        assert_eq!(
            search_hits(&pg, space, "lighthouse keeper").await?,
            vec![group_note],
            "the note in the group's space survives"
        );

        let again = completed(erase_content(&pg, user, cutoff).await?);
        assert_eq!(
            again.total(),
            0,
            "a retry with the same cutoff finds nothing: {again:?}"
        );
        assert_eq!(person(&pool, owner).await?, KEPT);

        let after = write(&pg, owner, "after-erase").await?;
        let rewritten = TestNote::new("Harbour log", "lighthouse keeper again")
            .create(&pg, owner)
            .await?
            .memory_id
            .into_inner();
        assert_ne!(after, fact_t);
        assert_eq!(
            search_hits(&pg, owner, "lighthouse keeper").await?,
            vec![rewritten],
            "the person writes and finds again after the erase"
        );
        Ok(())
    })
    .await;
}

/// A content erase names a person: an id the store holds as a group is
/// refused, and nothing of it goes.
#[tokio::test]
async fn a_content_erase_of_a_group_id_is_refused() {
    with_store("group id", Arc::new(Bucket::new()), |pg| async move {
        let pool = pg.pool_for_tests().clone();
        let group = GroupId::new(Uuid::now_v7());
        create_group(&pool, group).await?;
        let space = OwnerId::from(group);
        write(&pg, space, "group-fact").await?;
        let decision = decide(&pg).await?;
        let outcome = erase_content(&pg, UserId::new(group.into_inner()), decision).await?;
        assert!(
            matches!(
                outcome,
                OwnerEraseOutcome::Refused {
                    reason: OwnerEraseRefusal::NotAPerson,
                    ..
                }
            ),
            "got {outcome:?}"
        );
        assert_eq!(own_space(&pool, space).await?.memories, 1);
        Ok(())
    })
    .await;
}

/// A person who wrote after the cutoff is not erased: the retry of an erase
/// whose reply was lost, made after the person came back, is refused and
/// takes nothing, neither the new memory nor the old one. An erase decided
/// after the new write completes.
/// `Proxiima.ErasureExport.a_content_erase_takes_nothing_written_after_its_cutoff`.
#[tokio::test]
async fn a_content_erase_refuses_a_person_who_wrote_after_its_cutoff() {
    with_store("cutoff", Arc::new(Bucket::new()), |pg| async move {
        let pool = pg.pool_for_tests().clone();
        let user = UserId::new(Uuid::now_v7());
        let owner = OwnerId::from(user);
        write(&pg, owner, "before-cutoff").await?;
        let cutoff = decide(&pg).await?;
        let returned = TestNote::new("Return", "harbour returning needle")
            .create(&pg, owner)
            .await?
            .memory_id
            .into_inner();

        let outcome = erase_content(&pg, user, cutoff).await?;
        assert!(
            matches!(
                outcome,
                OwnerEraseOutcome::Refused {
                    reason: OwnerEraseRefusal::WrittenAfterCutoff,
                    ..
                }
            ),
            "got {outcome:?}"
        );
        assert_eq!(own_space(&pool, owner).await?.memories, 2, "nothing erased");
        assert_eq!(
            search_hits(&pg, owner, "returning needle").await?,
            vec![returned],
            "the memory written after the cutoff is still readable"
        );

        let later = decide(&pg).await?;
        let counts = completed(erase_content(&pg, user, later).await?);
        assert_eq!(counts.get("memories"), 2);
        assert_eq!(own_space(&pool, owner).await?, EMPTY);
        Ok(())
    })
    .await;
}

/// A pending upload of the person, as the object store stages it before any
/// memory cites it: its row and its bytes in the bucket.
async fn stage_upload(pool: &PgPool, bucket: &Bucket, owner: OwnerId) -> TestResult<String> {
    let object_key = format!("staged/{}", Uuid::now_v7().simple());
    // Raw INSERT: the object store writes upload rows, and no test fixture reaches it.
    sqlx::query(
        "INSERT INTO proxiima_core.blob_uploads
             (owner_id, bucket, object_store, object_key, filename, mime, expected_byte_len,
              status, expires_at)
         VALUES ($1, 'bucket', 's3:aws/bucket', $2, 'staged.pdf', 'application/pdf', 5,
                 'pending', now() + interval '1 hour')",
    )
    .bind(owner.into_inner())
    .bind(&object_key)
    .execute(pool)
    .await?;
    bucket.put(&object_key);
    Ok(object_key)
}

/// A lost reply, then a fresh upload: the first erase committed, the person
/// staged a file no memory cites yet, and the retry with the same cutoff
/// completes without touching it. A content erase takes the files its
/// memories cite and nothing else, so neither the upload's row nor its bytes
/// go, and no purge is queued for them.
#[tokio::test]
async fn a_retried_content_erase_keeps_an_upload_staged_since() {
    let bucket = Arc::new(Bucket::new());
    let objects = bucket.clone();
    with_store("staged upload", bucket, |pg| async move {
        let pool = pg.pool_for_tests().clone();
        let user = UserId::new(Uuid::now_v7());
        let owner = OwnerId::from(user);
        let cited_key = cite_file(&pg, &objects, owner, 9).await?;
        let cutoff = decide(&pg).await?;

        let first = completed(erase_content(&pg, user, cutoff).await?);
        assert_eq!((first.get("blobs"), first.get("blob_uploads")), (1, 1));
        assert!(!objects.holds(&cited_key), "the cited file goes");

        let staged = stage_upload(&pool, &objects, owner).await?;
        let retry = completed(erase_content(&pg, user, cutoff).await?);
        assert_eq!(retry.total(), 0, "the retry erases nothing: {retry:?}");
        let rows: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM proxiima_core.blob_uploads WHERE object_key = $1",
        )
        .bind(&staged)
        .fetch_one(&pool)
        .await?;
        assert_eq!(rows, 1, "the staged upload's row stays");
        let queued: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM proxiima_core.cold_purge_pending WHERE object_key = $1",
        )
        .bind(&staged)
        .fetch_one(&pool)
        .await?;
        assert_eq!(queued, 0, "no purge is owed for it");
        assert!(objects.holds(&staged), "the staged bytes stay");
        Ok(())
    })
    .await;
}

const DIGEST_TABLE: &str = "proxiima_core.test_memory_digest_v1";
const ENTITY_TABLE: &str = "proxiima_core.test_entity_digest_v1";
const SETTING_TABLE: &str = "proxiima_core.test_owner_setting_v1";

/// Three owner-carrying surfaces a spiice may declare, beside the core keyed
/// sidecars the erase of a memory or goal needs: one keyed on a memory that
/// stays on its key when the memory moves, so no source erase reaches it, one
/// keyed on a memory or goal version, and one keyed on the owner alone.
fn owned_surfaces() -> OwnerSurfaces {
    use proxiima_core::spiice::{
        CounterRule, EraseLeg, EraseRule, ExportRule, ForgetRule, ImportRule, KeyShape, Surface,
        TransferRule,
    };
    const fn owned(table: &'static str, key: KeyShape) -> Surface {
        Surface {
            table,
            key,
            owner_column: Some("owner_id"),
            transfer: TransferRule::StaysOnKey,
            erase: EraseRule::ByOwner,
            export: ExportRule::Rows,
            import: ImportRule::Taken,
            forget: ForgetRule::Keep {
                why: "a test surface",
            },
            lexical_language_column: None,
            counter: CounterRule::Counted("sidecar_rows"),
            completeness: None,
        }
    }
    let core = surfaces();
    let mut declared: Vec<Surface> = core
        .surfaces()
        .iter()
        .filter(|surface| matches!(core.erase_leg(surface.table), EraseLeg::Keyed(_)))
        .copied()
        .collect();
    declared.extend([
        owned(DIGEST_TABLE, KeyShape::MemoryT { column: "t" }),
        owned(ENTITY_TABLE, KeyShape::EntityT { column: "t" }),
        owned(SETTING_TABLE, KeyShape::OwnerId),
    ]);
    OwnerSurfaces::from_surfaces(declared)
}

/// A content erase deletes the person's rows of an owner-carrying surface
/// keyed on a memory or goal version it erases, whatever the surface
/// declares for a move, and keeps the person's owner-keyed row and another
/// owner's rows.
#[tokio::test]
async fn a_content_erase_takes_owned_rows_keyed_on_its_memories() {
    with_store("owned surfaces", Arc::new(Bucket::new()), |pg| async move {
        let pool = pg.pool_for_tests().clone();
        for ddl in [
            "CREATE TABLE proxiima_core.test_memory_digest_v1 (
                 t uuid NOT NULL, owner_id uuid NOT NULL, digest text NOT NULL)",
            "CREATE TABLE proxiima_core.test_owner_setting_v1 (
                 owner_id uuid NOT NULL, value text NOT NULL)",
            "CREATE TABLE proxiima_core.test_entity_digest_v1 (
                 t uuid NOT NULL, owner_id uuid NOT NULL, digest text NOT NULL)",
            "GRANT ALL PRIVILEGES ON TABLE proxiima_core.test_memory_digest_v1,
                 proxiima_core.test_entity_digest_v1,
                 proxiima_core.test_owner_setting_v1 TO PUBLIC",
        ] {
            sqlx::query(ddl).execute(&pool).await?;
        }
        let user = UserId::new(Uuid::now_v7());
        let owner = OwnerId::from(user);
        let other = OwnerId::from(UserId::new(Uuid::now_v7()));
        let own_t = TestMemory::fact()
            .create(&pg, owner)
            .await?
            .memory_id
            .into_inner();
        let other_t = TestMemory::fact()
            .create(&pg, other)
            .await?
            .memory_id
            .into_inner();
        // Raw INSERT: synthetic spiice tables this test creates; no write path exists for them.
        for (t, row_owner) in [(own_t, owner), (other_t, other)] {
            sqlx::query(
                "INSERT INTO proxiima_core.test_memory_digest_v1 (t, owner_id, digest)
                 VALUES ($1, $2, 'derived text')",
            )
            .bind(t)
            .bind(row_owner.into_inner())
            .execute(&pool)
            .await?;
        }
        let own_goal = TestGoal::new("digested-goal").create(&pg, owner).await?.t;
        // Raw INSERT: a synthetic spiice table this test creates; no write path exists for it.
        for (t, row_owner) in [(own_t, owner), (own_goal, owner), (other_t, other)] {
            sqlx::query(
                "INSERT INTO proxiima_core.test_entity_digest_v1 (t, owner_id, digest)
                 VALUES ($1, $2, 'derived text')",
            )
            .bind(t)
            .bind(row_owner.into_inner())
            .execute(&pool)
            .await?;
        }
        sqlx::query(
            "INSERT INTO proxiima_core.test_owner_setting_v1 (owner_id, value) VALUES ($1, 'kept')",
        )
        .bind(owner.into_inner())
        .execute(&pool)
        .await?;

        let cutoff = decide(&pg).await?;
        let auth = EraseAuthorization::new_for_tests(content_target(user, cutoff));
        let counts = completed(
            pg.erase_personal_owner_content(&auth, user, &owned_surfaces())
                .await?,
        );
        assert_eq!((counts.get("memories"), counts.get("goals")), (1, 1));
        let entities_left: (i64, i64, i64) = sqlx::query_as(
            "SELECT
                 (SELECT count(*) FROM proxiima_core.test_entity_digest_v1 WHERE t = $1),
                 (SELECT count(*) FROM proxiima_core.test_entity_digest_v1 WHERE t = $2),
                 (SELECT count(*) FROM proxiima_core.test_entity_digest_v1 WHERE t = $3)",
        )
        .bind(own_t)
        .bind(own_goal)
        .bind(other_t)
        .fetch_one(&pool)
        .await?;
        assert_eq!(
            entities_left,
            (0, 0, 1),
            "the erased memory's and goal's version rows go; another owner's stays"
        );
        let left: (i64, i64, i64) = sqlx::query_as(
            "SELECT
                 (SELECT count(*) FROM proxiima_core.test_memory_digest_v1 WHERE t = $1),
                 (SELECT count(*) FROM proxiima_core.test_memory_digest_v1 WHERE t = $2),
                 (SELECT count(*) FROM proxiima_core.test_owner_setting_v1 WHERE owner_id = $3)",
        )
        .bind(own_t)
        .bind(other_t)
        .bind(owner.into_inner())
        .fetch_one(&pool)
        .await?;
        assert_eq!(
            left,
            (0, 1, 1),
            "the erased memory's row goes; another owner's row and the owner setting stay"
        );
        Ok(())
    })
    .await;
}

/// A lost reply, then a move: the first erase committed, a group's series
/// moved into the person's space with its earlier version ids, and the retry
/// of the same decision is refused and erases nothing, the moved series
/// included. A decision made after the move erases it.
/// `Proxiima.ErasureExport.a_content_erase_takes_no_series_moved_in_since_its_decision`.
#[tokio::test]
async fn a_retried_content_erase_refuses_a_series_moved_in_since() {
    use proxiima_core::storage_ports::{GroupMovePermit, OwnerTransferPort};

    with_store("moved in", Arc::new(Bucket::new()), |pg| async move {
        let pool = pg.pool_for_tests().clone();
        let user = UserId::new(Uuid::now_v7());
        let owner = OwnerId::from(user);
        let group = GroupId::new(Uuid::now_v7());
        create_group(&pool, group).await?;
        write(&pg, owner, "own").await?;
        let moved_t = write(&pg, OwnerId::from(group), "shared").await?;
        let decision = decide(&pg).await?;
        let first = completed(erase_content(&pg, user, decision).await?);
        assert_eq!(first.get("memories"), 1);

        let moved = pg
            .move_group_to_personal(
                &GroupMovePermit::for_tests(group, user),
                &surfaces(),
                &proxiima_core::WriteSpaces::declined(),
                &|_| Ok(()),
            )
            .await?;
        assert_eq!(moved.moved, 1);
        assert_eq!(entities(&pool, owner).await?, vec![moved_t]);

        let retry = erase_content(&pg, user, decision).await?;
        assert_eq!(
            refusal(&retry),
            Some(&OwnerEraseRefusal::SeriesMovedSinceDecision),
            "got {retry:?}"
        );
        assert_eq!(
            entities(&pool, owner).await?,
            vec![moved_t],
            "the series moved in since the decision survives"
        );

        let again = decide(&pg).await?;
        let counts = completed(erase_content(&pg, user, again).await?);
        assert_eq!(counts.get("memories"), 1);
        assert!(entities(&pool, owner).await?.is_empty());
        Ok(())
    })
    .await;
}

/// The Goal publication consents and work bindings a content erase destroys
/// are counted under the counters their surfaces declare, and one between
/// another owner's memory and goal stays.
#[tokio::test]
async fn a_content_erase_counts_the_goal_links_it_destroys() {
    use proxiima_core::{EdgeEndpoint, MemoryId};

    with_store("goal links", Arc::new(Bucket::new()), |pg| async move {
        let pool = pg.pool_for_tests().clone();
        let user = UserId::new(Uuid::now_v7());
        let owner = OwnerId::from(user);
        let other = OwnerId::from(UserId::new(Uuid::now_v7()));
        let mut links = Vec::new();
        for space in [owner, other] {
            let fact = write(&pg, space, "linked").await?;
            let goal = TestGoal::new("linked-goal").create(&pg, space).await?;
            let abstraction = TestMemory::fact()
                .kind(MemoryKind::Abstraction)
                .references(vec![EdgeEndpoint::memory(
                    MemoryKind::Fact,
                    MemoryId::new(fact),
                )])
                .create(&pg, space)
                .await?;
            let perspective = TestMemory::fact()
                .kind(MemoryKind::Perspective)
                .references(vec![EdgeEndpoint::memory(
                    MemoryKind::Abstraction,
                    abstraction.memory_id,
                )])
                .create(&pg, space)
                .await?;
            // Raw INSERT: the goal authority verbs write these rows, and no
            // test fixture reaches them; the erase is what is under test.
            sqlx::query(
                "INSERT INTO proxiima_core.goal_memory_publication
                     (goal_handle, memory_t, source_owner, source_generation,
                      controller_generation, permitted_use, published_by)
                 VALUES ($1, $2, $3, 0, 0, 'read', $3)",
            )
            .bind(goal.handle)
            .bind(fact)
            .bind(space.into_inner())
            .execute(&pool)
            .await?;
            sqlx::query(
                "INSERT INTO proxiima_core.goal_work_binding
                     (goal_handle, memory_handle, source_owner, source_generation,
                      controller_generation, bound_by)
                 VALUES ($1, $2, $3, 0, 0, $3)",
            )
            .bind(goal.handle)
            .bind(perspective.handle)
            .bind(space.into_inner())
            .execute(&pool)
            .await?;
            links.push(goal.handle);
        }
        let rows_of = |handle: Uuid| {
            let pool = pool.clone();
            async move {
                sqlx::query_as::<_, (i64, i64)>(
                    "SELECT
                         (SELECT count(*) FROM proxiima_core.goal_memory_publication
                           WHERE goal_handle = $1),
                         (SELECT count(*) FROM proxiima_core.goal_work_binding
                           WHERE goal_handle = $1)",
                )
                .bind(handle)
                .fetch_one(&pool)
                .await
            }
        };
        assert_eq!(rows_of(links[0]).await?, (1, 1));

        let decision = decide(&pg).await?;
        let counts = completed(erase_content(&pg, user, decision).await?);
        assert_eq!(rows_of(links[0]).await?, (0, 0));
        assert_eq!(
            (
                counts.get("goal_memory_publications"),
                counts.get("goal_work_bindings")
            ),
            (1, 1),
            "every destroyed consent and binding is counted"
        );
        assert_eq!(
            rows_of(links[1]).await?,
            (1, 1),
            "another owner's consent and binding stay"
        );
        Ok(())
    })
    .await;
}
