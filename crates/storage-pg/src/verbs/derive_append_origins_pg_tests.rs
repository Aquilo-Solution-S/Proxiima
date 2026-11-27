//! The in-tx origin proof reads the STORED kind, not the declared one: a
//! declared Fact on a Perspective row must fail.
//!
//! Crate-internal because the verb is: the derive helpers are `pub(crate)`
//! implementation detail of the write ports, so the test that pins their
//! refusals lives beside them rather than reaching in from outside.

// One test walks every refusal in turn against one seeded graph; splitting it
// would re-seed the same three memories four times to assert four messages.
#![expect(clippy::too_many_lines, reason = "one seeded graph, four refusals")]

use super::{DerivedDraft, DerivedOutcome};
use crate::PgStorage;
use crate::test_fixtures::create_core_db;
use proxiima_core::storage_ports::FactIngestPort;
use proxiima_core::storage_ports::OwnerWritePermit;
use proxiima_core::verbs::fact_ingest::FactWriteCommand;
use proxiima_core::{
    EdgeEndpoint, EntityKind, MemoryKind, OwnerId, SchemaId, SchemaVersion, StorageError, UserId,
};
use proxiima_pg_testkit::{db_url, drop_db};
use uuid::Uuid;

fn draft(kind: MemoryKind) -> FactWriteCommand {
    FactWriteCommand {
        schema_id: SchemaId::new(format!("d2/{}", kind.entity_kind().as_str())),
        schema_version: SchemaVersion::new(1),
        handle: None,
        source_id: None,
        ingest_key: None,
        payload: Vec::new(),
        rendered_text: None,
        lexical_language: None,
        receipt: None,
        occurred_at: None,
        citation: None,
        additional_references: Vec::new(),
        refs: Vec::new(),
        blob_id: None,
        kind,
        request: None,
    }
}

static NO_SPACES: proxiima_core::WriteSpaces = proxiima_core::WriteSpaces::declined();

fn derived_draft(owner: OwnerId, memory_id: Uuid, kind: EntityKind) -> DerivedDraft<'static> {
    DerivedDraft {
        store_number: 1,
        memory_id,
        owner,
        kind,
        schema_id: SchemaId::new("d2/derived".into()),
        schema_version: SchemaVersion::new(1),
        text: "derived".into(),
        supersedes: None,
        lexical_language: None,
        queued_spaces: &NO_SPACES,
        guided_by: &[],
        request: None,
    }
}

/// The four steps a derived write is: the origin proof, the reference-kind
/// proof, the append, and the declared-index assertion.
///
/// [`crate::ports::memory`] and [`crate::ports::write_session`] run exactly
/// these (with a sketch write between the last two). These tests are about
/// the four proofs, none of which reads the sidecar payload, so they compose
/// them directly rather than through a payload registration that would only
/// stand between the assertion and what it asserts.
async fn append_with_edges(
    pool: &sqlx::PgPool,
    permit: &OwnerWritePermit,
    draft: &DerivedDraft<'_>,
    origins: &[EdgeEndpoint],
    references: &[EdgeEndpoint],
) -> Result<DerivedOutcome, StorageError> {
    let mut tx = pool
        .begin()
        .await
        .map_err(|err| StorageError::Internal(err.to_string()))?;
    let admitted = super::admit_derived_route_tx(&mut tx, draft).await?;
    super::validate_derived_origins_in_tx(&mut tx, draft, origins, references).await?;
    super::validate_derived_reference_kinds_in_tx(&mut tx, draft, origins, references).await?;
    let outcome = super::append_derived_with_content_payloads_in_tx(
        &mut tx,
        &admitted,
        permit,
        draft,
        super::DerivedAdmissionInput {
            origins,
            references,
            sidecar_tables: &[],
            scopes: &[],
            content: super::ContentResolution {
                content_id: None,
                payloads: None,
            },
        },
        |_, _| Box::pin(async { Ok(()) }),
    )
    .await?;
    super::assert_derived_index_rows(&mut tx, draft, &outcome, origins, references).await?;
    admitted.persist(&mut tx).await?;
    tx.commit()
        .await
        .map_err(|err| StorageError::Internal(err.to_string()))?;
    Ok(outcome)
}

fn assert_kind_mismatch(err: StorageError) {
    match err {
        StorageError::ConstraintViolation(msg) => {
            assert!(
                msg.contains("must match the stored row"),
                "in-tx must use stored kind, got {msg}"
            );
        }
        other => panic!("expected ConstraintViolation, got {other:?}"),
    }
}

#[tokio::test]
async fn declared_fact_on_perspective_origin_is_rejected() {
    let db_name = format!("proxiima_test_{}", Uuid::now_v7().simple());
    if let Err(e) = create_core_db(&db_name).await {
        panic!("PG required for tests but admin connect failed: {e}");
    }
    let url = db_url(&db_name);
    let result: Result<(), Box<dyn std::error::Error>> = async {
        let pg = PgStorage::connect_for_tests(url.clone()).await?;
        let owner = OwnerId::from(UserId::new(Uuid::now_v7()));
        let permit = OwnerWritePermit::new_for_tests(owner, MemoryKind::Perspective);
        let pool = pg.pool_for_tests();

        let fact = pg
            .ingest_fact_atomic(&permit, &draft(MemoryKind::Fact), None)
            .await?;
        let mut abs = draft(MemoryKind::Abstraction);
        abs.additional_references = vec![EdgeEndpoint::memory(
            proxiima_core::MemoryKind::Fact,
            fact.memory_id,
        )];
        let abs = pg.ingest_fact_atomic(&permit, &abs, None).await?;
        let mut perspective = draft(MemoryKind::Perspective);
        perspective.additional_references = vec![EdgeEndpoint::memory(
            proxiima_core::MemoryKind::Abstraction,
            abs.memory_id,
        )];
        let perspective = pg.ingest_fact_atomic(&permit, &perspective, None).await?;

        let spoof = derived_draft(owner, Uuid::now_v7(), EntityKind::Abstraction);
        let err = append_with_edges(
            pool,
            &permit,
            &spoof,
            &[EdgeEndpoint::memory(
                proxiima_core::MemoryKind::Fact,
                perspective.memory_id,
            )],
            &[],
        )
        .await
        .expect_err("declared Fact on a Perspective origin must fail");
        assert_kind_mismatch(err);

        let spoofed_ref = derived_draft(owner, Uuid::now_v7(), EntityKind::Abstraction);
        let err = append_with_edges(
            pool,
            &permit,
            &spoofed_ref,
            &[EdgeEndpoint::memory(
                proxiima_core::MemoryKind::Fact,
                fact.memory_id,
            )],
            &[EdgeEndpoint::memory(
                proxiima_core::MemoryKind::Fact,
                perspective.memory_id,
            )],
        )
        .await
        .expect_err("declared Fact on a Perspective reference must fail");
        assert_kind_mismatch(err);

        let honest_wrong_phase = derived_draft(owner, Uuid::now_v7(), EntityKind::Abstraction);
        let err = append_with_edges(
            pool,
            &permit,
            &honest_wrong_phase,
            &[EdgeEndpoint::memory(
                proxiima_core::MemoryKind::Perspective,
                perspective.memory_id,
            )],
            &[],
        )
        .await
        .expect_err("honest Perspective origin must fail the to-Abstraction phase");
        match err {
            StorageError::ConstraintViolation(msg) => {
                assert!(
                    msg.contains("does not match operator phase"),
                    "phase is on stored kind, got {msg}"
                );
            }
            other => panic!("expected ConstraintViolation, got {other:?}"),
        }

        let honest = derived_draft(owner, Uuid::now_v7(), EntityKind::Abstraction);
        let ok = append_with_edges(
            pool,
            &permit,
            &honest,
            &[EdgeEndpoint::memory(
                proxiima_core::MemoryKind::Fact,
                fact.memory_id,
            )],
            &[],
        )
        .await
        .expect("declared Fact on a Fact row must pass");
        assert!(!ok.idempotent_replay);
        assert_ne!(ok.memory_id, fact.memory_id);

        let mixed = derived_draft(owner, Uuid::now_v7(), EntityKind::Abstraction);
        let mixed_out = append_with_edges(
            pool,
            &permit,
            &mixed,
            &[
                EdgeEndpoint::memory(proxiima_core::MemoryKind::Fact, fact.memory_id),
                EdgeEndpoint::memory(proxiima_core::MemoryKind::Abstraction, abs.memory_id),
            ],
            &[],
        )
        .await
        .expect("a Fact and an Abstraction origin are one Abstraction derivation");
        assert!(!mixed_out.idempotent_replay);

        let fact_perspective = derived_draft(owner, Uuid::now_v7(), EntityKind::Perspective);
        let err = append_with_edges(
            pool,
            &permit,
            &fact_perspective,
            &[EdgeEndpoint::memory(
                proxiima_core::MemoryKind::Fact,
                fact.memory_id,
            )],
            &[],
        )
        .await
        .expect_err("a Perspective derives from Abstractions only");
        match err {
            StorageError::ConstraintViolation(msg) => {
                assert!(
                    msg.contains("does not match operator phase"),
                    "phase is on stored kind, got {msg}"
                );
            }
            other => panic!("expected ConstraintViolation, got {other:?}"),
        }
        Ok(())
    }
    .await;
    let _ = drop_db(&db_name).await;
    result.expect("stored-kind origin proof failed");
}

/// The reference proof is live-only like the origin proof (#488 follow-up):
/// a reference that names no readable live row (a nonexistent id, or
/// another owner's memory under owner scope) is refused, while an exact
/// replay of an existing version still answers.
#[tokio::test]
async fn a_reference_to_no_readable_live_row_is_refused() {
    let db_name = format!("proxiima_test_{}", Uuid::now_v7().simple());
    if let Err(e) = create_core_db(&db_name).await {
        panic!("PG required for tests but admin connect failed: {e}");
    }
    let url = db_url(&db_name);
    let result: Result<(), Box<dyn std::error::Error>> = async {
        let pg = PgStorage::connect_for_tests(url.clone()).await?;
        let owner = OwnerId::from(UserId::new(Uuid::now_v7()));
        let permit = OwnerWritePermit::new_for_tests(owner, MemoryKind::Perspective);
        let stranger = OwnerId::from(UserId::new(Uuid::now_v7()));
        let stranger_permit = OwnerWritePermit::new_for_tests(stranger, MemoryKind::Perspective);
        // The serving (runtime-role) pool, so owner RLS applies; the fixture
        // pool is the administrator and would see the foreign row.
        let pool = &pg.pool;
        let scope = crate::owner_scope::require_owner_scope(permit.owner_scope())?;

        let fact = pg
            .ingest_fact_atomic(&permit, &draft(MemoryKind::Fact), None)
            .await?;
        let foreign = pg
            .ingest_fact_atomic(&stranger_permit, &draft(MemoryKind::Fact), None)
            .await?;
        let origins = [EdgeEndpoint::memory(
            proxiima_core::MemoryKind::Fact,
            fact.memory_id,
        )];
        let validate = |references: Vec<EdgeEndpoint>, memory_id: Uuid| async move {
            let mut tx = crate::owner_scope::begin_owner_transaction(pool, scope).await?;
            let draft = derived_draft(owner, memory_id, EntityKind::Abstraction);
            super::validate_derived_reference_kinds_in_tx(&mut tx, &draft, &origins, &references)
                .await
        };
        for (what, id) in [
            ("foreign", foreign.memory_id),
            ("nonexistent", proxiima_core::MemoryId::new(Uuid::now_v7())),
        ] {
            let err = validate(
                vec![EdgeEndpoint::memory(proxiima_core::MemoryKind::Fact, id)],
                Uuid::now_v7(),
            )
            .await
            .expect_err(what);
            match err {
                StorageError::ConstraintViolation(msg) => {
                    assert!(msg.contains("must exist and be live"), "{what}: {msg}");
                }
                other => panic!("{what}: expected ConstraintViolation, got {other:?}"),
            }
        }
        validate(
            vec![EdgeEndpoint::memory(
                proxiima_core::MemoryKind::Fact,
                fact.memory_id,
            )],
            Uuid::now_v7(),
        )
        .await
        .expect("a live own reference passes");
        Ok(())
    }
    .await;
    let _ = drop_db(&db_name).await;
    result.expect("live-only reference proof");
}
