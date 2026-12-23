//! Derived authoring coverage for revisions and the example spiice's digest edges.

use crate::example_engine;

use example_engine::ExampleEngine;
use proxiima_core::memory::payloads::AgentDerivationV1;
use proxiima_core::{
    AuthPath, AuthzContext, ContentFingerprint, DerivationIdentity, DerivedMemory,
    DerivedMemoryOutcome, ErrorCode, FactWrite, IdempotencyKey, InputContractId, KeyScope,
    MemoryId, MemoryTarget, OperatorId, OwnerId, ProtocolError, RequestKey, SeriesHandle, UserId,
};
use proxiima_example::{DigestV1, NoteV1};
use uuid::Uuid;

fn identity() -> DerivationIdentity {
    DerivationIdentity::new(
        OperatorId::new(Uuid::now_v7()),
        InputContractId::new(Uuid::now_v7()),
    )
}

async fn note(
    h: &ExampleEngine,
    authz: &AuthzContext,
    owner: OwnerId,
    notebook_id: Uuid,
    key: &str,
) -> MemoryId {
    h.engine
        .ingest_fact(
            authz,
            FactWrite::new(
                owner,
                "derived-supersession",
                &NoteV1 {
                    notebook_id,
                    key: key.to_owned(),
                    body: key.to_owned(),
                    written_at: time::OffsetDateTime::now_utc(),
                },
            ),
        )
        .await
        .expect("the note is admitted")
        .memory_id
}

fn digest(notebook_id: Uuid, summary: &str) -> DigestV1 {
    DigestV1 {
        notebook_id,
        summary: summary.to_owned(),
    }
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn digest_can_use_core_superseding_derived_authoring() {
    let h = ExampleEngine::new("proxiima_derived_supersession", |_| {}).await;
    let user = UserId::new(Uuid::now_v7());
    let owner = OwnerId::from(user);
    let authz = proxiima_core::test_fixtures::authenticated_context(AuthzContext::for_subject(
        user,
        AuthPath::HostBearer,
    ));
    let notebook = h.notebook(&owner).await;

    // The Abstraction the digest derives from, itself derived from a note.
    let source_note = note(&h, &authz, owner, notebook, "source").await;
    let source = h
        .engine
        .derive_memory(
            &authz,
            DerivedMemory::abstraction(
                MemoryTarget::Series(SeriesHandle::new(Uuid::now_v7())),
                owner,
                "source digest",
                digest(notebook, "source digest"),
                [source_note],
                identity(),
            )
            .expect("typed source digest request"),
        )
        .await
        .expect("source digest authored")
        .memory_id;

    // The Facts the digest references. Both exist before it is written —
    // an edge cannot point at a node that is not there.
    let activation = note(&h, &authz, owner, notebook, "goal activation").await;
    let request = note(&h, &authz, owner, notebook, "work requested").await;

    // A→A originates from an Abstraction; the two Facts arrive as
    // references.
    let old_handle = SeriesHandle::new(Uuid::now_v7());
    let old = h
        .engine
        .derive_memory(
            &authz,
            DerivedMemory::abstraction(
                MemoryTarget::Series(old_handle),
                owner,
                "old digest",
                digest(notebook, "old digest"),
                [source],
                identity(),
            )
            .expect("typed old digest request")
            .refs([activation, request]),
        )
        .await
        .expect("old digest authored")
        .memory_id;
    let new = h
        .engine
        .derive_memory(
            &authz,
            DerivedMemory::abstraction(
                MemoryTarget::Revision(old),
                owner,
                "new digest",
                digest(notebook, "new digest"),
                [source],
                identity(),
            )
            .expect("typed revised digest request")
            .refs([activation, request]),
        )
        .await
        .expect("new digest authored")
        .memory_id;

    let current: Vec<Uuid> = sqlx::query_scalar(
        "SELECT d.t
           FROM proxiima_example.digest_v1 d
           JOIN proxiima_core.memory_head h ON h.t = d.t
           JOIN proxiima_core.memory m ON m.handle = h.handle AND m.t = h.t
          WHERE m.owner_id = $1
            AND m.handle = $2
          ORDER BY m.t DESC",
    )
    .bind(owner.into_inner())
    .bind(old_handle.into_inner())
    .fetch_all(&h.pool)
    .await
    .expect("query current digests");
    assert_eq!(
        current,
        vec![new.into_inner()],
        "the revision is the live head and the superseded digest is not"
    );

    // A read of the superseded version at its series head answers with the
    // revision; the exact read still answers with the version as written.
    for (at, expected) in [
        (proxiima::host::ReadAt::SeriesHead, new),
        (proxiima::host::ReadAt::Version, old),
    ] {
        let read = h
            .engine
            .get_memory(
                &authz,
                &proxiima_core::GetMemoryReadRequest {
                    memory_id: old,
                    neighbor_edges: proxiima_core::NeighborEdges::None,
                    at,
                },
            )
            .await
            .expect("memory read");
        let snapshot = read.memory.expect("the version is readable");
        assert_eq!(snapshot.memory_id, expected);
        assert_eq!(snapshot.series, old_handle);
    }

    // The revision keeps its edges: one origin, two references.
    let (origins, refs): (Vec<Uuid>, Vec<Uuid>) =
        sqlx::query_as("SELECT origins, refs FROM proxiima_core.memory WHERE t = $1")
            .bind(new.into_inner())
            .fetch_one(&h.pool)
            .await
            .expect("the revision's edges");
    assert_eq!(origins, vec![source.into_inner()]);
    for referenced in [activation.into_inner(), request.into_inner()] {
        assert!(
            refs.contains(&referenced),
            "the revision references {referenced}: {refs:?}"
        );
    }
    h.pool.close().await;
}

#[tokio::test]
async fn revision_validation_preserves_caller_error_classes() {
    let h = ExampleEngine::new("proxiima_derived_revision_errors", |_| {}).await;
    let user = UserId::new(Uuid::now_v7());
    let owner = OwnerId::from(user);
    let foreign_user = UserId::new(Uuid::now_v7());
    let foreign_owner = OwnerId::from(foreign_user);
    let authz = proxiima_core::test_fixtures::authenticated_context(AuthzContext::for_subject(
        user,
        AuthPath::HostBearer,
    ));
    let foreign_authz = proxiima_core::test_fixtures::authenticated_context(
        AuthzContext::for_subject(foreign_user, AuthPath::HostBearer),
    );
    let notebook = h.notebook(&owner).await;
    let source = note(&h, &authz, owner, notebook, "revision source").await;
    let abstraction = AgentDerivationV1 {
        title: "source".into(),
        body: "source".into(),
        tags: Vec::new(),
        idempotency_key: None,
        model_id: "fixture".into(),
        client_name: "fixture".into(),
        client_version: "1".into(),
    };
    let prior = h
        .engine
        .derive_memory(
            &authz,
            DerivedMemory::abstraction(
                MemoryTarget::Series(SeriesHandle::new(Uuid::now_v7())),
                owner,
                "source",
                abstraction.clone(),
                [source],
                identity(),
            )
            .expect("typed source request"),
        )
        .await
        .expect("source authored")
        .memory_id;

    let wrong_owner = h
        .engine
        .derive_memory(
            &foreign_authz,
            DerivedMemory::abstraction(
                MemoryTarget::Revision(prior),
                foreign_owner,
                "inaccessible owner",
                abstraction.clone(),
                [source],
                identity(),
            )
            .expect("typed wrong-owner revision request"),
        )
        .await
        .expect_err("a revision cannot cross owners");
    assert_eq!(wrong_owner.code, ErrorCode::Forbidden);
    assert!(wrong_owner.message.contains("entry not found"));

    let incompatible = h
        .engine
        .derive_memory(
            &authz,
            DerivedMemory::perspective(
                MemoryTarget::Revision(prior),
                owner,
                "wrong kind",
                abstraction,
                [source],
                identity(),
            )
            .expect("typed incompatible revision request"),
        )
        .await
        .expect_err("a revision must retain its prior kind and schema");
    assert_eq!(incompatible.code, ErrorCode::InvalidArgument);
    assert!(
        incompatible
            .message
            .contains("retain the prior memory kind")
    );
    h.pool.close().await;
}

/// A series with one version, and what a revision of it is written with.
struct RevisedSeries {
    h: ExampleEngine,
    authz: AuthzContext,
    owner: OwnerId,
    source: MemoryId,
    handle: SeriesHandle,
    head: MemoryId,
}

impl RevisedSeries {
    async fn new(prefix: &str) -> Self {
        let h = ExampleEngine::new(prefix, |_| {}).await;
        let user = UserId::new(Uuid::now_v7());
        let owner = OwnerId::from(user);
        let authz = proxiima_core::test_fixtures::authenticated_context(AuthzContext::for_subject(
            user,
            AuthPath::HostBearer,
        ));
        let notebook = h.notebook(&owner).await;
        let source = note(&h, &authz, owner, notebook, "source").await;
        let mut series = Self {
            h,
            authz,
            owner,
            source,
            handle: SeriesHandle::new(Uuid::now_v7()),
            head: source,
        };
        let first = series.version(MemoryTarget::Series(series.handle), "version 1");
        series.head = series
            .h
            .engine
            .derive_memory(&series.authz, first)
            .await
            .expect("version 1")
            .memory_id;
        series
    }

    /// One version under the request key `text`.
    fn version(&self, target: MemoryTarget, text: &str) -> DerivedMemory {
        DerivedMemory::abstraction(
            target,
            self.owner,
            text,
            AgentDerivationV1 {
                title: text.into(),
                body: text.into(),
                tags: Vec::new(),
                idempotency_key: Some(text.into()),
                model_id: "fixture".into(),
                client_name: "fixture".into(),
                client_version: "1".into(),
            },
            [self.source],
            identity(),
        )
        .expect("typed version")
        .request_key(RequestKey::new(
            KeyScope::Abstraction,
            IdempotencyKey::new(text).expect("a request key"),
            ContentFingerprint::builder(KeyScope::Abstraction)
                .text("body", text)
                .build(),
        ))
    }

    /// Run two writes in two transactions that certainly overlap: `second`
    /// has read the head and waits for the series lock `first` holds before
    /// `first` commits. A unit of work is not retried, so its answer is the
    /// one storage gave.
    async fn overlap(
        &self,
        first: DerivedMemory,
        second: DerivedMemory,
    ) -> (
        DerivedMemoryOutcome,
        Result<DerivedMemoryOutcome, ProtocolError>,
    ) {
        let engine = &self.h.engine;
        let mut holder = engine.unit_of_work(&self.authz).await.expect("first unit");
        let written = holder.derive_memory(first).await.expect("first write");
        let waiter = async {
            let mut unit = engine.unit_of_work(&self.authz).await?;
            let outcome = unit.derive_memory(second).await?;
            unit.commit().await?;
            Ok(outcome)
        };
        let release = async {
            self.wait_for_series_lock_waiter().await;
            holder.commit().await.expect("first commit");
        };
        let (answer, ()) = tokio::join!(waiter, release);
        (written, answer)
    }

    async fn wait_for_series_lock_waiter(&self) {
        let waited = tokio::time::timeout(std::time::Duration::from_secs(30), async {
            loop {
                let waiting: bool = sqlx::query_scalar(
                    "WITH series AS (
                         SELECT hashtextextended('proxiima-memory-handle:' || $1::text, 0) AS key)
                     SELECT EXISTS (
                         SELECT 1 FROM pg_locks l CROSS JOIN series s
                          WHERE l.locktype = 'advisory' AND NOT l.granted
                            AND l.classid::bigint = ((s.key >> 32) & 4294967295)
                            AND l.objid::bigint = (s.key & 4294967295))",
                )
                .bind(self.handle.into_inner())
                .fetch_one(&self.h.pool)
                .await
                .expect("lock table");
                if waiting {
                    return;
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        });
        waited
            .await
            .expect("the second writer waits for the series lock");
    }

    async fn versions(&self) -> Vec<Uuid> {
        sqlx::query_scalar("SELECT t FROM proxiima_core.memory WHERE handle = $1 ORDER BY t")
            .bind(self.handle.into_inner())
            .fetch_all(&self.h.pool)
            .await
            .expect("versions")
    }
}

/// `Causa.one_revision_of_a_required_head_appends`, with two transactions.
#[tokio::test]
async fn of_two_concurrent_writers_that_require_one_head_one_is_admitted() {
    let series = RevisedSeries::new("proxiima_required_head_race").await;
    let target = MemoryTarget::HeadRevision(series.head);
    let (admitted, refused) = series
        .overlap(
            series.version(target, "first writer"),
            series.version(target, "second writer"),
        )
        .await;
    let refused = refused.expect_err("the head moved while the second writer waited");
    assert_eq!(refused.code, ErrorCode::HeadMoved, "{refused}");
    assert_eq!(refused.existing, Some(admitted.memory_id.into_inner()));
    assert_eq!(
        series.versions().await,
        [series.head.into_inner(), admitted.memory_id.into_inner()]
    );
    series.h.pool.close().await;
}

/// A client that lost the reply repeats the call while its first try still
/// runs: the repeat waits, finds its own key committed and replays, although
/// the head has moved to the version it wrote itself.
#[tokio::test]
async fn a_repeat_that_waits_for_its_first_try_replays_it() {
    let series = RevisedSeries::new("proxiima_required_head_repeat").await;
    let request = series.version(MemoryTarget::HeadRevision(series.head), "one request");
    let (admitted, repeated) = series.overlap(request.clone(), request).await;
    let repeated = repeated.expect("a committed key answers");
    assert!(repeated.idempotent_replay);
    assert_eq!(repeated.memory_id, admitted.memory_id);
    assert_eq!(series.versions().await.len(), 2);
    series.h.pool.close().await;
}
