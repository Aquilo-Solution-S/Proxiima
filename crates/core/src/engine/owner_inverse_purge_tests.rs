use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use async_trait::async_trait;

use super::Engine;
use crate::access::AccessError;
use crate::authz::{AuthPath, AuthProvenance, AuthzContext, SystemAuthority, SystemHold};
use crate::owner_inverse::{
    EraseAuthorization, ExportAuthorization, OwnerEraseCounts, OwnerEraseOutcome,
    OwnerEraseRefusal, OwnerExportRecord, OwnerExportTarget, OwnerExportTrailer,
};
use crate::storage::StorageError;
use crate::storage_ports::{
    OwnerDropProofPort, OwnerEraseAuthorityPort, OwnerInversePort, StoragePorts,
};
use crate::{GroupId, OwnerId, OwnerRoles, SourceId, UserId};

#[derive(Debug, Default)]
struct PermissiveAdmin {
    calls: AtomicUsize,
}

#[async_trait]
impl OwnerEraseAuthorityPort for PermissiveAdmin {
    async fn may_erase_owner(
        &self,
        _authz: &AuthzContext,
        _target: &crate::owner_inverse::OwnerEraseTarget,
    ) -> Result<bool, AccessError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        Ok(true)
    }

    async fn may_perform_operator_maintenance(
        &self,
        _authz: &AuthzContext,
    ) -> Result<bool, AccessError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        Ok(true)
    }
}

/// `OwnerInversePort` whose erase verbs return a fixed outcome.
#[derive(Debug)]
struct FixedOutcomeErase {
    outcome: OwnerEraseOutcome,
    /// Bumped by every erase verb, so a test can assert an attempt was
    /// turned away before storage rather than merely reporting a refusal.
    erase_calls: AtomicUsize,
}

impl FixedOutcomeErase {
    fn completed() -> Self {
        Self::completed_outcome()
    }

    fn completed_with_cold_pending() -> Self {
        Self {
            outcome: OwnerEraseOutcome::Completed {
                operation_id: uuid::Uuid::now_v7(),
                counts: OwnerEraseCounts::default(),
                host_state_deleted: std::collections::BTreeMap::default(),
                host_state_scrubbed: std::collections::BTreeMap::default(),
                cold_object_purge_pending: true,
            },
            erase_calls: AtomicUsize::new(0),
        }
    }

    fn completed_outcome() -> Self {
        Self {
            outcome: OwnerEraseOutcome::Completed {
                operation_id: uuid::Uuid::now_v7(),
                counts: OwnerEraseCounts::default(),
                host_state_deleted: std::collections::BTreeMap::default(),
                host_state_scrubbed: std::collections::BTreeMap::default(),
                cold_object_purge_pending: false,
            },
            erase_calls: AtomicUsize::new(0),
        }
    }
}

#[async_trait]
impl OwnerInversePort for FixedOutcomeErase {
    async fn erase_group_owner(
        &self,
        _auth: &EraseAuthorization,
        _group_id: GroupId,
        _tables: &crate::owner_inverse::OwnerSurfaces,
    ) -> Result<OwnerEraseOutcome, StorageError> {
        self.erase_calls.fetch_add(1, Ordering::SeqCst);
        Ok(self.outcome.clone())
    }

    async fn erase_personal_owner(
        &self,
        _auth: &EraseAuthorization,
        _user_id: UserId,
        _tables: &crate::owner_inverse::OwnerSurfaces,
    ) -> Result<OwnerEraseOutcome, StorageError> {
        self.erase_calls.fetch_add(1, Ordering::SeqCst);
        Ok(self.outcome.clone())
    }

    async fn owner_moves(&self) -> Result<u64, StorageError> {
        Ok(0)
    }

    async fn erase_personal_owner_content(
        &self,
        _auth: &EraseAuthorization,
        _user_id: UserId,
        _tables: &crate::owner_inverse::OwnerSurfaces,
    ) -> Result<OwnerEraseOutcome, StorageError> {
        self.erase_calls.fetch_add(1, Ordering::SeqCst);
        Ok(self.outcome.clone())
    }

    async fn erase_group_source_scope(
        &self,
        _auth: &EraseAuthorization,
        _group_id: GroupId,
        _source_id: &SourceId,
        _tables: &crate::owner_inverse::OwnerSurfaces,
    ) -> Result<OwnerEraseOutcome, StorageError> {
        self.erase_calls.fetch_add(1, Ordering::SeqCst);
        Ok(self.outcome.clone())
    }

    async fn erase_personal_source_scope(
        &self,
        _auth: &EraseAuthorization,
        _user_id: UserId,
        _source_id: &SourceId,
        _tables: &crate::owner_inverse::OwnerSurfaces,
    ) -> Result<OwnerEraseOutcome, StorageError> {
        self.erase_calls.fetch_add(1, Ordering::SeqCst);
        Ok(self.outcome.clone())
    }

    async fn export_owner(
        &self,
        _auth: &ExportAuthorization,
        _tables: &crate::owner_inverse::OwnerSurfaces,
        sink: &mut (dyn tokio::io::AsyncWrite + Send + Unpin),
    ) -> Result<OwnerExportTrailer, StorageError> {
        use tokio::io::AsyncWriteExt as _;
        let trailer = OwnerExportTrailer::default();
        let line = OwnerExportRecord::Trailer(trailer.clone())
            .to_jsonl_line()
            .map_err(|e| StorageError::Internal(e.to_string()))?;
        sink.write_all(&line)
            .await
            .map_err(|e| StorageError::Internal(e.to_string()))?;
        Ok(trailer)
    }

    async fn cold_objects_pending(&self, _owner: crate::OwnerId) -> Result<u64, StorageError> {
        Ok(0)
    }

    async fn person_content_counts(
        &self,
        _user_id: UserId,
    ) -> Result<crate::owner_inverse::StoredPersonContentOutcome, StorageError> {
        Ok(crate::owner_inverse::StoredPersonContentOutcome::Counts {
            counts: crate::owner_inverse::PersonContentCounts::default(),
            owner_moves: 0,
        })
    }
}

/// `OwnerDropProofPort` that always verifies the drop (personal-owner path).
#[derive(Debug)]
struct DropVerified;

#[async_trait]
impl OwnerDropProofPort for DropVerified {
    async fn verify_personal_owner_dropped(
        &self,
        _user_id: UserId,
        _drop_event_id: &str,
    ) -> Result<bool, AccessError> {
        Ok(true)
    }
}

/// `OwnerDropProofPort` that answers "this owner was not dropped".
#[derive(Debug)]
struct DropUnverified;

#[async_trait]
impl OwnerDropProofPort for DropUnverified {
    async fn verify_personal_owner_dropped(
        &self,
        _user_id: UserId,
        _drop_event_id: &str,
    ) -> Result<bool, AccessError> {
        Ok(false)
    }
}

/// `OwnerDropProofPort` that cannot be asked.
#[derive(Debug)]
struct DropPortFails;

#[async_trait]
impl OwnerDropProofPort for DropPortFails {
    async fn verify_personal_owner_dropped(
        &self,
        _user_id: UserId,
        _drop_event_id: &str,
    ) -> Result<bool, AccessError> {
        Err(AccessError::Resolution("resolver down".into()))
    }
}

fn someone() -> OwnerRoles {
    OwnerRoles::empty_for_subject(UserId::new(uuid::Uuid::now_v7()))
}

/// A System context sealed with `witness`.
fn system_authz(witness: &SystemAuthority) -> AuthzContext {
    AuthzContext::for_system(witness, someone())
}

/// An engine with no spiice over `storage`, and the witness its constructor
/// issued: the one way to an engine's witness.
fn witnessed(storage: StoragePorts) -> (Engine, SystemAuthority) {
    Engine::new_with_system_authority_or_panic_for_tests(
        crate::SpiiceRegistry::new().freeze_or_panic_for_tests(),
        storage,
    )
}

fn engine_with(
    erase: Arc<FixedOutcomeErase>,
    drop_proof: Option<Arc<DropVerified>>,
) -> (Engine, SystemAuthority) {
    let drop_proof = drop_proof.map(|d| d as Arc<dyn OwnerDropProofPort>);
    witnessed(StoragePorts::rejecting_with_owner_inverse(
        erase, drop_proof,
    ))
}

/// A ledger `AuthorityRoute`, as the vectors carry it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
enum Route {
    Delegated,
    System([bool; 1]),
    Host([bool; 1]),
}

/// A ledger `AuthorityAction`, as the vectors carry it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
enum Action {
    Refuse,
    Grant,
    AskHost,
}

#[derive(serde::Deserialize)]
struct Vector<Out> {
    #[serde(rename = "in")]
    route: [Route; 1],
    out: Out,
}

fn ledger_rows<Out: serde::de::DeserializeOwned>(decision: &str) -> Vec<Vector<Out>> {
    let vectors: serde_json::Value =
        serde_json::from_str(include_str!("../../tests/ledger_vectors.json")).unwrap();
    serde_json::from_value(vectors[decision].clone()).unwrap()
}

/// The engines a route is asked of: one without an authority provider, with
/// its witness, one with a provider, and a foreign engine's witness, whose
/// seal the first refuses.
struct RouteEngines {
    without_provider: Engine,
    witness: SystemAuthority,
    with_provider: Engine,
    foreign_witness: SystemAuthority,
}

impl RouteEngines {
    fn new() -> Self {
        let (without_provider, witness) =
            engine_with(Arc::new(FixedOutcomeErase::completed()), None);
        Self {
            without_provider,
            witness,
            with_provider: Engine::compose_or_panic_for_tests(
                StoragePorts::rejecting_with_erase_authority(Arc::new(PermissiveAdmin::default())),
                |_| {},
            ),
            foreign_witness: engine_with(Arc::new(FixedOutcomeErase::completed()), None).1,
        }
    }

    /// Every context that stands for `route`, each with the engine it asks.
    fn asked(&self, route: Route) -> Vec<(&Engine, AuthzContext)> {
        let caller = |path| AuthzContext::server_resolved(someone(), path);
        match route {
            Route::Delegated => vec![(&self.with_provider, caller(AuthPath::Delegated))],
            Route::System([true]) => {
                vec![(&self.without_provider, system_authz(&self.witness))]
            }
            // Not sealed by this engine's witness itself: core's own hook
            // context, another engine's seal, and the seal of this engine's
            // context sealer (`Proxiima.Authentication.systemHoldGrants`).
            Route::System([false]) => vec![
                (
                    &self.without_provider,
                    AuthzContext::unsealed_system_for_tests(someone()),
                ),
                (&self.without_provider, system_authz(&self.foreign_witness)),
                (
                    &self.without_provider,
                    self.witness.context_sealer().for_system(someone()),
                ),
            ],
            Route::Host([false]) => vec![(&self.without_provider, caller(AuthPath::HostBearer))],
            Route::Host([true]) => vec![(&self.with_provider, caller(AuthPath::HostBearer))],
        }
    }
}

/// The action `engine.authority_for` takes for `authz`.
fn action(engine: &Engine, authz: &AuthzContext) -> Action {
    match engine.authority_for(authz) {
        super::Authority::Settled(false) => Action::Refuse,
        super::Authority::Settled(true) => Action::Grant,
        super::Authority::Ask(_) => Action::AskHost,
    }
}

/// The route `authz` stands for on `engine`.
fn route_of(engine: &Engine, authz: &AuthzContext) -> Route {
    match authz.auth_path() {
        AuthProvenance::Delegated => Route::Delegated,
        AuthProvenance::System => {
            Route::System([match authz.system_hold(&engine.system_authority_binding) {
                Some(SystemHold::Witness) => true,
                Some(SystemHold::ContextSealer) | None => false,
            }])
        }
        AuthProvenance::HostBearer => Route::Host([matches!(
            engine.authority_for(authz),
            super::Authority::Ask(_)
        )]),
    }
}

/// Replays `Proxiima.ErasureExport.inverseAuthority`: only a System context
/// this engine's witness sealed is granted
/// (`Proxiima.ErasureExport.only_the_witness_grants_an_owner_inverse`).
#[test]
fn inverse_authority_matches_ledger_vectors() {
    let rows: Vec<Vector<Action>> = ledger_rows("Proxiima.ErasureExport.inverseAuthority");
    assert_eq!(rows.len(), 5);
    let engines = RouteEngines::new();
    for Vector {
        route: [route],
        out,
    } in rows
    {
        for (engine, authz) in engines.asked(route) {
            assert_eq!(route_of(engine, &authz), route);
            assert_eq!(action(engine, &authz), out);
        }
    }
}

/// Replays `Proxiima.ErasureExport.shownRoute` on [`AuthzContext::shown`],
/// what a resolver or hook receives: it stands for the ledger's route, and
/// `authority_for` takes `inverseAuthority` of that route for it, which
/// never grants
/// (`Proxiima.ErasureExport.a_shown_context_grants_no_owner_inverse`).
#[test]
fn shown_route_matches_ledger_vectors() {
    let rows: Vec<Vector<Route>> = ledger_rows("Proxiima.ErasureExport.shownRoute");
    assert_eq!(rows.len(), 5);
    let inverse: Vec<Vector<Action>> = ledger_rows("Proxiima.ErasureExport.inverseAuthority");
    let ledger_action = |route: Route| {
        inverse
            .iter()
            .find(|row| row.route == [route])
            .map(|row| row.out)
            .expect("inverseAuthority is total")
    };
    let engines = RouteEngines::new();
    for Vector {
        route: [route],
        out,
    } in rows
    {
        for (engine, authz) in engines.asked(route) {
            let shown = authz.shown();
            assert_eq!(route_of(engine, &shown), out, "{route:?}");
            assert_eq!(action(engine, &shown), ledger_action(out), "{route:?}");
            assert_eq!(shown.auth_path(), authz.auth_path(), "provenance is kept");
        }
    }
}

#[tokio::test]
async fn raw_delegated_maintenance_is_denied_before_admin_or_storage() {
    let admin = Arc::new(PermissiveAdmin::default());
    let storage = StoragePorts::rejecting_with_erase_authority(admin.clone());
    let engine = Engine::compose_or_panic_for_tests(storage, |_| {});
    let subject = UserId::new(uuid::Uuid::now_v7());
    let owner = OwnerId::from(GroupId::new(uuid::Uuid::now_v7()));
    let raw = AuthzContext::for_subject_with_role(
        subject,
        [(owner, crate::Role::admin())],
        AuthPath::Delegated,
    );

    let error = engine
        .sweep_orphan_embedding_rows(&raw)
        .await
        .expect_err("raw delegated authority must not reach maintenance ports");

    assert_eq!(error.code, crate::ErrorCode::Forbidden);
    assert_eq!(admin.calls.load(Ordering::SeqCst), 0);
}

/// The ONE external-debt receipt. Cited upload objects and cold Memory
/// objects share `cold_purge_pending`, so the storage verb's answer is
/// the whole answer: the engine adds no post-commit object-store pass of
/// its own to report on. The vestigial `CitedObjectErasePort` that used
/// to run here enumerated rows the same transaction had just deleted, so
/// its `false` was vacuous rather than earned.
#[tokio::test]
async fn owner_erase_reports_the_storage_verbs_cold_debt_verbatim() {
    let group = GroupId::new(uuid::Uuid::now_v7());
    let (engine, witness) = engine_with(
        Arc::new(FixedOutcomeErase::completed_with_cold_pending()),
        None,
    );

    let outcome = engine
        .erase_group_owner(&system_authz(&witness), group)
        .await
        .expect("erase returns an outcome");
    assert!(matches!(
        outcome,
        OwnerEraseOutcome::Completed {
            cold_object_purge_pending: true,
            ..
        }
    ));

    let (engine, witness) = engine_with(
        Arc::new(FixedOutcomeErase::completed()),
        Some(Arc::new(DropVerified)),
    );
    let outcome = engine
        .erase_personal_owner(
            &system_authz(&witness),
            UserId::new(uuid::Uuid::now_v7()),
            "drop-1".into(),
        )
        .await
        .expect("erase returns an outcome");
    assert!(matches!(
        outcome,
        OwnerEraseOutcome::Completed {
            cold_object_purge_pending: false,
            ..
        }
    ));
}

#[tokio::test]
async fn completed_source_scope_erase_returns_a_completed_outcome() {
    let group = GroupId::new(uuid::Uuid::now_v7());
    let source = SourceId::new("source/a");
    let (engine, witness) = engine_with(Arc::new(FixedOutcomeErase::completed()), None);

    let outcome = engine
        .erase_group_source_scope(&system_authz(&witness), group, source)
        .await
        .expect("source-scope erase completes");

    assert!(matches!(outcome, OwnerEraseOutcome::Completed { .. }));
}

/// Drive all four erase entry points against one engine, so a gate that
/// only some of them apply cannot pass.
async fn attempt_every_scope(engine: &Engine, authz: &AuthzContext) -> Vec<OwnerEraseOutcome> {
    let group = GroupId::new(uuid::Uuid::now_v7());
    let user = UserId::new(uuid::Uuid::now_v7());
    let source = SourceId::new("source/a");
    vec![
        engine
            .erase_group_owner(authz, group)
            .await
            .expect("group owner erase returns an outcome"),
        engine
            .erase_personal_owner(authz, user, "drop-1".into())
            .await
            .expect("personal owner erase returns an outcome"),
        engine
            .erase_group_source_scope(authz, group, source.clone())
            .await
            .expect("group source scope erase returns an outcome"),
        engine
            .erase_personal_source_scope(authz, user, source, "drop-1".into())
            .await
            .expect("personal source scope erase returns an outcome"),
    ]
}

#[tokio::test]
async fn every_scope_turns_an_unauthorized_attempt_away_before_storage() {
    // No `OwnerEraseAuthorityPort` and a caller who is not `System`: nothing
    // can vouch for this attempt, so none of the four may reach storage.
    let erase = Arc::new(FixedOutcomeErase::completed());
    let (engine, _) = engine_with(erase.clone(), Some(Arc::new(DropVerified)));
    let authz = AuthzContext::for_subject(UserId::new(uuid::Uuid::now_v7()), AuthPath::HostBearer);

    let outcomes = attempt_every_scope(&engine, &authz).await;

    for outcome in &outcomes {
        assert!(
            matches!(outcome, OwnerEraseOutcome::Unauthorized { .. }),
            "expected an unauthorized outcome, got {outcome:?}"
        );
    }
    assert_eq!(
        erase.erase_calls.load(Ordering::SeqCst),
        0,
        "an unauthorized attempt must be turned away before storage"
    );
    for outcome in &outcomes {
        let (OwnerEraseOutcome::Unauthorized { operation_id }
        | OwnerEraseOutcome::Refused { operation_id, .. }) = outcome
        else {
            panic!("expected a refusal carrying an operation id, got {outcome:?}");
        };
        assert!(
            !operation_id.is_nil(),
            "a refusal the host must answer for still names the operation"
        );
    }
}

#[tokio::test]
async fn the_personal_scopes_refuse_before_storage_without_a_verified_drop() {
    // Authorized, but the drop the request names is not one the host will
    // confirm. Both personal scopes must stop; both group scopes, which
    // name no drop event, must still reach storage.
    for (drop_proof, expected) in [
        (
            Some(Arc::new(DropUnverified) as Arc<dyn OwnerDropProofPort>),
            OwnerEraseRefusal::PersonalDropNotVerified,
        ),
        (None, OwnerEraseRefusal::DropProofPortUnavailable),
        (
            Some(Arc::new(DropPortFails) as Arc<dyn OwnerDropProofPort>),
            OwnerEraseRefusal::DropProofPortUnavailable,
        ),
    ] {
        let erase = Arc::new(FixedOutcomeErase::completed());
        let storage = StoragePorts::rejecting_with_owner_inverse(erase.clone(), drop_proof);
        let (engine, witness) = witnessed(storage);

        let outcomes = attempt_every_scope(&engine, &system_authz(&witness)).await;

        for outcome in [&outcomes[1], &outcomes[3]] {
            let OwnerEraseOutcome::Refused { reason, .. } = outcome else {
                panic!("expected a refusal for a personal scope, got {outcome:?}");
            };
            assert_eq!(*reason, expected);
        }
        assert_eq!(
            erase.erase_calls.load(Ordering::SeqCst),
            2,
            "only the two group scopes may reach storage without a drop event"
        );
    }
}

/// The engine hands the caller's sink to the storage port and returns the
/// trailer the port wrote.
#[tokio::test]
async fn owner_export_streams_into_the_callers_sink() {
    let (engine, witness) = engine_with(Arc::new(FixedOutcomeErase::completed()), None);
    let mut sink = Vec::new();
    let target = OwnerExportTarget::GroupOwner {
        group_id: GroupId::new(uuid::Uuid::now_v7()),
    };

    let trailer = engine
        .export_owner(&system_authz(&witness), target, &mut sink)
        .await
        .expect("system export reaches storage");

    assert_eq!(trailer, OwnerExportTrailer::default());
    assert_eq!(sink, b"{\"counts\":{},\"record\":\"trailer\"}\n");
}

/// A refused export writes nothing: the authority check runs before the
/// sink reaches storage.
#[tokio::test]
async fn a_refused_owner_export_writes_no_bytes() {
    let (engine, _) = engine_with(Arc::new(FixedOutcomeErase::completed()), None);
    let authz = AuthzContext::for_subject(UserId::new(uuid::Uuid::now_v7()), AuthPath::HostBearer);
    let mut sink = Vec::new();
    let target = OwnerExportTarget::GroupOwner {
        group_id: GroupId::new(uuid::Uuid::now_v7()),
    };

    let error = engine
        .export_owner(&authz, target, &mut sink)
        .await
        .expect_err("no provider refuses a host export");

    assert_eq!(error.code, crate::ErrorCode::Forbidden);
    assert!(sink.is_empty());
}

/// A content erase is the engine's to admit: a context this engine's witness
/// sealed reaches storage, and a delegated one is turned away before it.
#[tokio::test]
async fn a_vouched_content_erase_is_admitted_like_a_removal() {
    let user = UserId::new(uuid::Uuid::now_v7());
    let mut claims = serde_json::Map::new();
    claims.insert("vouch".into(), serde_json::json!("owner-content"));
    let forwarded = AuthzContext::from_verified_forwarded_owner(
        UserId::new(uuid::Uuid::now_v7()),
        OwnerId::from(user),
        crate::ForwardedReach::WHOLE,
        crate::WriterAttribution {
            by: user.into_inner(),
            via: None,
        },
    )
    .with_verified_claims(claims);
    let vouched = crate::VouchedContentErase::from_verified(
        &forwarded,
        time::OffsetDateTime::UNIX_EPOCH,
        crate::OwnerMoves::for_tests(0),
    )
    .expect("the content vouch");

    let erase = Arc::new(FixedOutcomeErase::completed());
    let (engine, witness) = engine_with(erase.clone(), None);
    let delegated = AuthzContext::server_resolved(someone(), AuthPath::Delegated);
    let refused = engine
        .erase_person_content(&delegated, vouched.clone())
        .await
        .expect("a refusal is an outcome");
    assert!(
        matches!(refused, OwnerEraseOutcome::Unauthorized { .. }),
        "{refused:?}"
    );
    assert_eq!(erase.erase_calls.load(Ordering::SeqCst), 0);

    let outcome = engine
        .erase_person_content(&system_authz(&witness), vouched)
        .await
        .expect("the erase runs");
    assert!(
        matches!(outcome, OwnerEraseOutcome::Completed { .. }),
        "{outcome:?}"
    );
    assert_eq!(erase.erase_calls.load(Ordering::SeqCst), 1);
}
