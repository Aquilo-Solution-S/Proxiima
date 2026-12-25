//! The stock host's erases and reads on its home's word (docs/data-and-erasure.md):
//! the retention erase, which the home calls with its retention's cutoff; the
//! owner erase, which the home calls for a person it removed; and the owner
//! content erase and read, which the home calls for a person's own-space
//! content while keeping the person. This host runs all of them under its own
//! system authority, so a spiice writes no code for them.
//!
//! A call is the home's only when its forwarded credential vouches for it: a
//! verified forwarded owner and the signed claim `"vouch"`, `"retention"` on
//! the retention route, `"owner-removal"` with the signed `"drop"` on the
//! owner erase route, and `"owner-content"` on the owner content erase and
//! read routes. The forwarder's own role is below admin and never erases; an
//! ordinary caller, an unvouched forwarded call, a vouch for another route and
//! a claim this host does not know are refused before anything is read.

use std::sync::Arc;

use axum::body::Bytes;
use axum::extract::State;
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Extension, Router};
use proxiima_core::authz::SystemAuthority;
use proxiima_core::verbs::own_erase::{EraseMode, SeriesEraseError, SeriesSelection};
use proxiima_core::{
    AuthzContext, ContentEraseDecision, Engine, ErrorCode, OwnerEraseCounts, OwnerEraseOutcome,
    OwnerEraseRefusal, OwnerId, OwnerRoles, PersonContentOutcome, RemovalError, SchemaId,
    StorageError, VouchedContentDecisionError, VouchedContentErase, VouchedRemoval,
};
use proxiima_server::{AuthContext, EraseCaller};
use serde::{Deserialize, Serialize};

/// The route the home's retention tick calls.
pub const RETENTION_ERASE_PATH: &str =
    proxiima_core::ledger!(Proxiima.ErasureExport.retentionErasePath);

/// The signed claim that makes a forwarded call the home's vouched call.
const VOUCH_CLAIM: &str = proxiima_core::ledger!(Proxiima.ErasureExport.vouchClaim);
const RETENTION_VOUCH: &str = proxiima_core::ledger!(Proxiima.ErasureExport.retentionVouch);
const OWNER_REMOVAL_VOUCH: &str = proxiima_core::ledger!(Proxiima.ErasureExport.ownerRemovalVouch);
pub(crate) const OWNER_CONTENT_VOUCH: &str =
    proxiima_core::ledger!(Proxiima.ErasureExport.ownerContentVouch);

/// The route the home calls for a person it removed.
pub const OWNER_ERASE_PATH: &str = proxiima_core::ledger!(Proxiima.ErasureExport.ownerErasePath);

/// The route the home calls to erase a person's own-space content while
/// keeping the person.
pub const OWNER_CONTENT_ERASE_PATH: &str =
    proxiima_core::ledger!(Proxiima.ErasureExport.ownerContentErasePath);

/// The route the home calls to read the logical counts of a person's own-space
/// content and receive the opaque decision token carrying the store's move
/// count.
pub const OWNER_CONTENT_PATH: &str =
    proxiima_core::ledger!(Proxiima.ErasureExport.ownerContentPath);

/// The stock host's forwarded vouched routes (`Proxiima.ErasureExport.VouchedRoute`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum VouchedRoute {
    RetentionErase,
    OwnerRemoval,
    OwnerContentErase,
    OwnerContentRead,
}

/// What a forwarded credential vouches for, parsed where it enters. The
/// home owns the set; a value this host does not know is refused.
/// (`Proxiima.ErasureExport.PresentedVouch`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PresentedVouch {
    None,
    Retention,
    OwnerRemoval,
    OwnerContent,
    Unknown,
}

impl PresentedVouch {
    fn of(authz: &AuthzContext) -> Self {
        match authz
            .verified_claims()
            .and_then(|claims| claims.get(VOUCH_CLAIM))
        {
            None => Self::None,
            Some(serde_json::Value::String(vouch)) if vouch == RETENTION_VOUCH => Self::Retention,
            Some(serde_json::Value::String(vouch)) if vouch == OWNER_REMOVAL_VOUCH => {
                Self::OwnerRemoval
            }
            Some(serde_json::Value::String(vouch)) if vouch == OWNER_CONTENT_VOUCH => {
                Self::OwnerContent
            }
            Some(_) => Self::Unknown,
        }
    }
}

/// The caller shape arriving at a forwarded vouched route
/// (`Proxiima.ErasureExport.VouchedCaller`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum VouchedCaller {
    Ordinary,
    ForwardedOtherOwner,
    Forwarded(PresentedVouch),
}

impl VouchedCaller {
    fn from_authz(authz: &AuthzContext, request_owner: OwnerId) -> Self {
        match authz.verified_forwarded_owner() {
            None => Self::Ordinary,
            Some(owner) if owner != request_owner => Self::ForwardedOtherOwner,
            Some(_) => Self::Forwarded(PresentedVouch::of(authz)),
        }
    }
}

/// Whether `route` admits `caller`.
/// `Proxiima.ErasureExport.admitVouchedRoute`,
/// `Proxiima.ErasureExport.no_vouch_crosses_routes`,
/// `Proxiima.ErasureExport.the_content_routes_admit_only_owner_content`.
const fn admit_vouched_route(route: VouchedRoute, caller: VouchedCaller) -> bool {
    matches!(
        (route, caller),
        (
            VouchedRoute::RetentionErase,
            VouchedCaller::Forwarded(PresentedVouch::Retention),
        ) | (
            VouchedRoute::OwnerRemoval,
            VouchedCaller::Forwarded(PresentedVouch::OwnerRemoval),
        ) | (
            VouchedRoute::OwnerContentErase | VouchedRoute::OwnerContentRead,
            VouchedCaller::Forwarded(PresentedVouch::OwnerContent),
        )
    )
}

/// One erase: every series of `schema_id` aged past `cutoff` by its own
/// clock, for the vouched owner.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct EraseRequest {
    schema_id: String,
    #[serde(with = "time::serde::rfc3339")]
    cutoff: time::OffsetDateTime,
}

/// What the erase destroyed, summed over its pages.
#[derive(Debug, Default, Serialize)]
struct EraseAnswer {
    owner: String,
    schema_id: String,
    pages: u64,
    series_erased: u64,
    versions_erased: u64,
    referencing_series: u64,
    blobs_removed: u64,
    cold_objects_pending: u64,
    dangling_pins: u64,
}

/// A JSON answer, as the route sends every reply.
fn json(status: StatusCode, body: &impl Serialize) -> Response {
    match serde_json::to_vec(body) {
        Ok(bytes) => (status, [(header::CONTENT_TYPE, "application/json")], bytes).into_response(),
        Err(_) => StatusCode::INTERNAL_SERVER_ERROR.into_response(),
    }
}

#[derive(Debug)]
enum Refusal {
    NotVouched(&'static str),
    BadRequest(String),
    UnknownSchema(String),
    Erase(SeriesEraseError),
    Removal(RemovalError),
    /// The owner erase refused by its precondition, named by its reason.
    RemovalRefused(&'static str),
}

impl IntoResponse for Refusal {
    fn into_response(self) -> Response {
        let (status, message) = match self {
            Self::NotVouched(why) => (StatusCode::FORBIDDEN, why.to_owned()),
            Self::BadRequest(why) => (StatusCode::BAD_REQUEST, why),
            Self::UnknownSchema(schema) => (
                StatusCode::NOT_FOUND,
                format!("no spiice of this store declares {schema}"),
            ),
            Self::Erase(SeriesEraseError::Refused(refusal)) => {
                (StatusCode::CONFLICT, refusal.to_string())
            }
            Self::Erase(SeriesEraseError::Retryable(why)) => {
                (StatusCode::SERVICE_UNAVAILABLE, format!("retry: {why}"))
            }
            Self::Erase(SeriesEraseError::Protocol(err)) => (
                match err.code {
                    ErrorCode::Forbidden => StatusCode::FORBIDDEN,
                    ErrorCode::InvalidArgument => StatusCode::BAD_REQUEST,
                    _ => StatusCode::INTERNAL_SERVER_ERROR,
                },
                err.message,
            ),
            Self::RemovalRefused(reason) => (StatusCode::CONFLICT, reason.to_owned()),
            // No storage sentence travels on: it may name a row.
            Self::Removal(RemovalError::Storage(
                StorageError::Retryable(_) | StorageError::Unavailable(_),
            )) => (
                StatusCode::SERVICE_UNAVAILABLE,
                "retry: the store is busy".to_owned(),
            ),
            Self::Removal(RemovalError::Storage(StorageError::Refused { rule, .. })) => {
                (StatusCode::CONFLICT, format!("refused by {}", rule.name()))
            }
            Self::Removal(RemovalError::Storage(
                StorageError::Conflict(_) | StorageError::ConstraintViolation(_),
            )) => (
                StatusCode::CONFLICT,
                "the store refused the erase".to_owned(),
            ),
            Self::Removal(RemovalError::Storage(_)) => (
                StatusCode::INTERNAL_SERVER_ERROR,
                "the erase failed".to_owned(),
            ),
            Self::Removal(RemovalError::Admission(err)) => (
                match err.code {
                    ErrorCode::Forbidden => StatusCode::FORBIDDEN,
                    _ => StatusCode::INTERNAL_SERVER_ERROR,
                },
                "the erase was not admitted".to_owned(),
            ),
        };
        json(status, &serde_json::json!({ "error": message }))
    }
}

#[derive(Clone)]
struct RetentionErase {
    engine: Arc<Engine>,
    authority: Arc<SystemAuthority>,
}

impl RetentionErase {
    fn new(engine: Arc<Engine>, authority: Arc<SystemAuthority>) -> Self {
        Self { engine, authority }
    }

    fn system_context(&self) -> AuthzContext {
        // The host's own system context, as its other system work: the nil
        // subject, which no person is.
        AuthzContext::for_system(
            &self.authority,
            OwnerRoles::empty_for_subject(proxiima_core::UserId::new(uuid::Uuid::nil())),
        )
    }
}

/// The retention route, for the runtime's protected router: its bearer auth
/// runs first.
pub(crate) fn router(engine: Arc<Engine>, authority: Arc<SystemAuthority>) -> Router {
    Router::new()
        .route(RETENTION_ERASE_PATH, post(erase))
        .with_state(RetentionErase::new(engine, authority))
}

/// The owner erase route, for the runtime to put behind
/// [`proxiima_server::owner_erase_auth_layer`], the bearer auth that also
/// admits a forwarded credential for an owner this store does not hold.
pub(crate) fn owner_erase_router(engine: Arc<Engine>, authority: Arc<SystemAuthority>) -> Router {
    Router::new()
        .route(OWNER_ERASE_PATH, post(erase_owner))
        .with_state(RetentionErase::new(engine, authority))
}

/// The owner content read and erase routes, for the runtime to put behind
/// [`proxiima_server::vouched_forwarded_auth_layer`] with
/// [`OWNER_CONTENT_VOUCH`], refusing ordinary callers, mismatched headers, and
/// wrong vouches before any role or owner-registry read.
pub(crate) fn owner_content_router(engine: Arc<Engine>, authority: Arc<SystemAuthority>) -> Router {
    Router::new()
        .route(OWNER_CONTENT_ERASE_PATH, post(erase_owner_content))
        .route(OWNER_CONTENT_PATH, get(read_owner_content))
        .with_state(RetentionErase::new(engine, authority))
}

/// What the owner erase destroyed, and the objects the store still owes.
#[derive(Debug, Serialize)]
struct OwnerEraseAnswer {
    owner: String,
    drop_event_id: String,
    counts: OwnerEraseCounts,
    objects_pending: u64,
}

/// One content-only personal erase: everything in the person's own space if
/// nothing was written after `cutoff` and no series changed owner since the
/// `decision` token issued by `GET /owner/content`.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ContentEraseRequest {
    #[serde(with = "time::serde::rfc3339")]
    cutoff: time::OffsetDateTime,
    decision: String,
}

/// The closed wire outcomes of `POST /owner/content-erase`
/// (`Proxiima.ErasureExport.ContentRouteOutcome`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
enum ContentEraseOutcome {
    Erased,
    WrittenAfterCutoff,
    MovedSinceDecision,
}

/// What `POST /owner/content-erase` answers.
#[derive(Debug, Serialize)]
struct ContentEraseAnswer {
    owner: String,
    #[serde(with = "time::serde::rfc3339")]
    cutoff: time::OffsetDateTime,
    outcome: ContentEraseOutcome,
    objects_pending: bool,
}

/// What `GET /owner/content` answers: logical counts of the person's own-space
/// content in this store together with the opaque `decision` token carrying
/// the store's owner-move count from the same snapshot, with no extra fields.
#[derive(Debug, Serialize)]
struct OwnerContentAnswer {
    owner: String,
    memories: u64,
    cited_files: u64,
    sentences: u64,
    decision: String,
}

async fn erase_owner(
    State(host): State<RetentionErase>,
    Extension(caller): Extension<EraseCaller>,
    body: Bytes,
) -> Result<Response, Refusal> {
    // `Proxiima.ErasureExport.VouchedRoute.personalErase`.
    let removal = vouched_removal(&caller)?;
    // The owner erase takes an empty JSON object, and nothing else.
    let request: serde_json::Map<String, serde_json::Value> =
        serde_json::from_slice(&body).map_err(|err| Refusal::BadRequest(err.to_string()))?;
    if !request.is_empty() {
        return Err(Refusal::BadRequest("the body is an empty object".into()));
    }
    let owner = caller.owner();
    let system = host.system_context();
    let drop_event_id = removal.drop_event_id().to_owned();
    let outcome = host
        .engine
        .erase_removed_person(&system, removal)
        .await
        .map_err(Refusal::Removal)?;
    let counts = match outcome {
        OwnerEraseOutcome::Completed { counts, .. } => counts,
        OwnerEraseOutcome::Refused { reason, .. } => {
            return Err(Refusal::RemovalRefused(removal_refusal(&reason)));
        }
        OwnerEraseOutcome::NotFound { .. } => {
            return Err(Refusal::RemovalRefused("the owner is not found"));
        }
        OwnerEraseOutcome::Unauthorized { .. } => {
            return Err(Refusal::NotVouched("this host may not erase the owner"));
        }
    };
    let objects_pending = host
        .engine
        .cold_objects_pending(&system, owner)
        .await
        .map_err(Refusal::Removal)?;
    Ok(json(
        StatusCode::OK,
        &OwnerEraseAnswer {
            owner: owner.to_string(),
            drop_event_id,
            counts,
            objects_pending,
        },
    ))
}

fn content_erase_answer(
    owner: OwnerId,
    cutoff: time::OffsetDateTime,
    outcome: ContentEraseOutcome,
    objects_pending: bool,
) -> Response {
    json(
        StatusCode::OK,
        &ContentEraseAnswer {
            owner: owner.to_string(),
            cutoff,
            outcome,
            objects_pending,
        },
    )
}

fn build_vouched_content_erase(
    authz: &AuthzContext,
    cutoff: time::OffsetDateTime,
    store_number: u16,
    decision: ContentEraseDecision,
) -> Result<VouchedContentErase, Refusal> {
    VouchedContentErase::from_verified_decision(authz, cutoff, store_number, decision).map_err(
        |err| match err {
            VouchedContentDecisionError::Vouch(
                proxiima_core::VouchedContentEraseError::NoForwardedOwner,
            ) => Refusal::NotVouched("only the home's forwarded content call may act here"),
            VouchedContentDecisionError::Vouch(
                proxiima_core::VouchedContentEraseError::NotVouched,
            ) => Refusal::NotVouched(
                "a forwarded call without the home's content vouch does not act here",
            ),
            VouchedContentDecisionError::Decision(err) => Refusal::BadRequest(err.to_string()),
        },
    )
}

fn content_erase_outcome(outcome: OwnerEraseOutcome) -> Result<ContentEraseOutcome, Refusal> {
    match outcome {
        OwnerEraseOutcome::Completed { .. } => Ok(ContentEraseOutcome::Erased),
        OwnerEraseOutcome::Refused {
            reason: OwnerEraseRefusal::WrittenAfterCutoff,
            ..
        } => Ok(ContentEraseOutcome::WrittenAfterCutoff),
        OwnerEraseOutcome::Refused {
            reason: OwnerEraseRefusal::SeriesMovedSinceDecision,
            ..
        } => Ok(ContentEraseOutcome::MovedSinceDecision),
        OwnerEraseOutcome::Refused { reason, .. } => {
            Err(Refusal::RemovalRefused(removal_refusal(&reason)))
        }
        OwnerEraseOutcome::NotFound { .. } => {
            Err(Refusal::RemovalRefused("the owner is not found"))
        }
        OwnerEraseOutcome::Unauthorized { .. } => {
            Err(Refusal::NotVouched("this host may not erase the owner"))
        }
    }
}

/// Erase a person's own-space content while keeping the person, through
/// `Engine::erase_person_content`. Stateless across restarts and replicas: the
/// caller supplies both `cutoff` and the opaque `decision` issued by
/// `GET /owner/content`, and a lost-reply retry resends the identical body.
/// `SeriesMovedSinceDecision` is answered directly as `"moved_since_decision"`
/// with no automatic retry, so the caller reads again and decides anew.
/// `Proxiima.ErasureExport.VouchedRoute.personalErase`,
/// `Proxiima.ErasureExport.the_content_erase_route_never_marks_removed`,
/// `Proxiima.ErasureExport.contentRouteOutcome`,
/// `Proxiima.ErasureExport.content_route_erases_only_when_decision_matches_store`,
/// `Proxiima.ErasureExport.content_route_matches_engine_verdict`.
async fn erase_owner_content(
    State(host): State<RetentionErase>,
    Extension(caller): Extension<EraseCaller>,
    body: Bytes,
) -> Result<Response, Refusal> {
    let owner = vouched_content_owner(VouchedRoute::OwnerContentErase, &caller)?;
    let request: ContentEraseRequest =
        serde_json::from_slice(&body).map_err(|err| Refusal::BadRequest(err.to_string()))?;
    // Parse the opaque decision token and verify its store and owner binding
    // at the spring before any storage call.
    let store_number = host.engine.store_number();
    let decision = ContentEraseDecision::parse_for(&request.decision, store_number, owner)
        .map_err(|err| Refusal::BadRequest(err.to_string()))?;
    // Read the clock at the spring before any storage call: a cutoff ahead of
    // this host's clock would let a same-cutoff retry erase later writes.
    if request.cutoff > time::OffsetDateTime::now_utc() {
        return Err(Refusal::BadRequest(
            "the cutoff lies after this host's clock".into(),
        ));
    }
    let vouched =
        build_vouched_content_erase(caller.authz(), request.cutoff, store_number, decision)?;
    let system = host.system_context();
    let outcome = host
        .engine
        .erase_person_content(&system, vouched)
        .await
        .map_err(Refusal::Removal)?;
    let final_outcome = content_erase_outcome(outcome)?;
    let objects_pending = host
        .engine
        .cold_objects_pending(&system, owner)
        .await
        .map_err(Refusal::Removal)?
        > 0;
    Ok(content_erase_answer(
        owner,
        request.cutoff,
        final_outcome,
        objects_pending,
    ))
}

/// Read the logical counts of a person's own-space content together with the
/// opaque `decision` token bound to this store number and owner, encoding
/// `Engine::owner_moves` from the same snapshot. An unseen owner answers 200
/// with zero counts; only a verified forwarded `owner-content` vouch is
/// admitted.
/// `Proxiima.ErasureExport.the_content_routes_admit_only_owner_content`.
async fn read_owner_content(
    State(host): State<RetentionErase>,
    Extension(caller): Extension<EraseCaller>,
) -> Result<Response, Refusal> {
    let owner = vouched_content_owner(VouchedRoute::OwnerContentRead, &caller)?;
    let system = host.system_context();
    let store_number = host.engine.store_number();
    match host
        .engine
        .person_content_counts(&system, owner.as_user())
        .await
        .map_err(Refusal::Removal)?
    {
        PersonContentOutcome::Counts {
            counts,
            owner_moves,
        } => Ok(json(
            StatusCode::OK,
            &OwnerContentAnswer {
                owner: owner.to_string(),
                memories: counts.memories,
                cited_files: counts.cited_files,
                sentences: counts.sentences,
                decision: ContentEraseDecision::for_owner(store_number, owner, owner_moves)
                    .encode(),
            },
        )),
        PersonContentOutcome::NotAPerson => Err(Refusal::RemovalRefused(removal_refusal(
            &OwnerEraseRefusal::NotAPerson,
        ))),
    }
}

fn removal_refusal(reason: &OwnerEraseRefusal) -> &'static str {
    match reason {
        OwnerEraseRefusal::OwnerNotAbandoned => "the owner is not abandoned",
        OwnerEraseRefusal::SourceScopeOwnerStillLive => "the source scope's owner is live",
        OwnerEraseRefusal::PersonalDropNotVerified => "the drop is not verified",
        OwnerEraseRefusal::DropProofPortUnavailable => "the drop proof is unavailable",
        OwnerEraseRefusal::NotAPerson => "the owner is a group, not a person",
        OwnerEraseRefusal::WrittenAfterCutoff => "the owner wrote after the cutoff",
        OwnerEraseRefusal::SeriesMovedSinceDecision => "a series moved since the decision",
    }
}

/// Refuse a caller that `admit_vouched_route` does not admit, naming why.
fn vouch_refusal(route: VouchedRoute, caller: VouchedCaller) -> Refusal {
    let vouch = match caller {
        VouchedCaller::Ordinary => {
            return Refusal::NotVouched(match route {
                VouchedRoute::RetentionErase => {
                    "only the home's forwarded retention may erase here"
                }
                VouchedRoute::OwnerRemoval => "only the home's forwarded removal may erase here",
                VouchedRoute::OwnerContentErase | VouchedRoute::OwnerContentRead => {
                    "only the home's forwarded content call may act here"
                }
            });
        }
        VouchedCaller::ForwardedOtherOwner => {
            return Refusal::NotVouched("the request is bound to another owner");
        }
        VouchedCaller::Forwarded(vouch) => vouch,
    };
    match (route, vouch) {
        (_, PresentedVouch::Unknown) => {
            Refusal::NotVouched("the credential vouches for something else")
        }
        (VouchedRoute::RetentionErase, PresentedVouch::None) => Refusal::NotVouched(
            "a forwarded call without the home's retention vouch does not erase",
        ),
        (VouchedRoute::RetentionErase, PresentedVouch::OwnerRemoval) => {
            Refusal::NotVouched("an owner removal vouch does not erase by retention")
        }
        (VouchedRoute::RetentionErase, PresentedVouch::OwnerContent) => {
            Refusal::NotVouched("an owner content vouch does not erase by retention")
        }
        (VouchedRoute::OwnerRemoval, PresentedVouch::None) => {
            Refusal::NotVouched("a forwarded call without the home's removal vouch does not erase")
        }
        (VouchedRoute::OwnerRemoval, PresentedVouch::Retention) => {
            Refusal::NotVouched("a retention vouch does not erase an owner")
        }
        (VouchedRoute::OwnerRemoval, PresentedVouch::OwnerContent) => {
            Refusal::NotVouched("an owner content vouch does not remove an owner")
        }
        (
            VouchedRoute::OwnerContentErase | VouchedRoute::OwnerContentRead,
            PresentedVouch::None,
        ) => Refusal::NotVouched(
            "a forwarded call without the home's content vouch does not act here",
        ),
        (
            VouchedRoute::OwnerContentErase | VouchedRoute::OwnerContentRead,
            PresentedVouch::Retention,
        ) => Refusal::NotVouched("a retention vouch does not act on owner content"),
        (
            VouchedRoute::OwnerContentErase | VouchedRoute::OwnerContentRead,
            PresentedVouch::OwnerRemoval,
        ) => Refusal::NotVouched("an owner removal vouch does not act on owner content"),
        _ => Refusal::NotVouched("the credential is not vouched for this route"),
    }
}

/// The removal a forwarded credential vouches for, bound to the request's
/// owner. `Proxiima.ErasureExport.removalAdmission`.
fn vouched_removal(caller: &EraseCaller) -> Result<VouchedRemoval, Refusal> {
    let authz = caller.authz();
    let presented = VouchedCaller::from_authz(authz, caller.owner());
    if !admit_vouched_route(VouchedRoute::OwnerRemoval, presented) {
        return Err(vouch_refusal(VouchedRoute::OwnerRemoval, presented));
    }
    VouchedRemoval::from_verified(authz).map_err(|err| match err {
        proxiima_core::VouchedRemovalError::NoForwardedOwner => {
            Refusal::NotVouched("only the home's forwarded removal may erase here")
        }
        proxiima_core::VouchedRemovalError::NotVouched => {
            Refusal::NotVouched("a forwarded call without the home's removal vouch does not erase")
        }
        proxiima_core::VouchedRemovalError::NoDropEvent => {
            Refusal::NotVouched("the credential carries no drop event of 1 to 128 characters")
        }
    })
}

/// The owner a forwarded `owner-content` credential vouches for, bound to the
/// request's owner.
/// `Proxiima.ErasureExport.contentAdmission`,
/// `Proxiima.ErasureExport.the_content_routes_admit_only_owner_content`.
fn vouched_content_owner(route: VouchedRoute, caller: &EraseCaller) -> Result<OwnerId, Refusal> {
    let presented = VouchedCaller::from_authz(caller.authz(), caller.owner());
    if !admit_vouched_route(route, presented) {
        return Err(vouch_refusal(route, presented));
    }
    Ok(caller.owner())
}

async fn erase(
    State(host): State<RetentionErase>,
    Extension(auth): Extension<AuthContext>,
    body: Bytes,
) -> Result<Response, Refusal> {
    let owner = vouched_owner(&auth)?;
    let request: EraseRequest =
        serde_json::from_slice(&body).map_err(|err| Refusal::BadRequest(err.to_string()))?;
    // The issuing home owns the minimum retention horizon before vouching.
    // A later cutoff would take the schema whole.
    // `Proxiima.ErasureExport.remoteAdmission`.
    if request.cutoff > time::OffsetDateTime::now_utc() {
        return Err(Refusal::BadRequest(
            "the cutoff lies after this host's clock".into(),
        ));
    }
    let schema = SchemaId::new(request.schema_id);
    let spiice = spiice_of(&host.engine, &schema)?;
    let mut answer = EraseAnswer {
        owner: owner.to_string(),
        schema_id: schema.to_string(),
        ..EraseAnswer::default()
    };
    // `Proxiima.ErasureExport.retentionPageOrder`.
    loop {
        let mut unit = host
            .engine
            .system_unit_of_work(&host.authority)
            .map_err(|err| Refusal::Erase(err.into()))?;
        let receipt = unit
            .erase_own_series(
                spiice,
                owner,
                SeriesSelection::OccurredBefore {
                    schema: schema.clone(),
                    cutoff: request.cutoff,
                },
                EraseMode::Erase,
            )
            .await
            .map_err(Refusal::Erase)?;
        unit.commit()
            .await
            .map_err(|err| Refusal::Erase(err.into()))?;
        answer.pages += 1;
        answer.series_erased += receipt.series_erased;
        answer.versions_erased += receipt.versions_erased;
        answer.referencing_series += receipt.referencing_series;
        answer.blobs_removed += receipt.blobs_removed;
        answer.cold_objects_pending += receipt.cold_objects_pending;
        answer.dangling_pins += receipt.dangling_pins;
        if !receipt.more_remaining {
            return Ok(json(StatusCode::OK, &answer));
        }
    }
}

/// The owner a vouched forwarded credential names, which the auth layer has
/// already bound the request to.
fn vouched_owner(auth: &AuthContext) -> Result<OwnerId, Refusal> {
    let presented = VouchedCaller::from_authz(&auth.authz, auth.owner);
    if !admit_vouched_route(VouchedRoute::RetentionErase, presented) {
        return Err(vouch_refusal(VouchedRoute::RetentionErase, presented));
    }
    Ok(auth.owner)
}

/// The registered spiice that declares `schema`: the one whose erase may
/// reach it. `erase_own_series` refuses a core schema, or one that is not a
/// Fact, Abstraction or Perspective.
fn spiice_of(engine: &Engine, schema: &SchemaId) -> Result<&'static str, Refusal> {
    engine
        .registry()
        .contracts()
        .iter()
        .find(|contract| {
            contract
                .schemas
                .iter()
                .any(|declared| declared.id.schema_id() == *schema)
        })
        .map(|contract| contract.spiice_id)
        .ok_or_else(|| Refusal::UnknownSchema(schema.to_string()))
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

    use axum::body::Body;
    use axum::http::Request;
    use proxiima_core::owner_inverse::{
        EraseAuthorization, ExportAuthorization, OwnerEraseOutcome, OwnerEraseRefusal,
        OwnerEraseTarget, OwnerExportTrailer, OwnerSurfaces, PersonContentCounts,
        StoredPersonContentOutcome,
    };
    use proxiima_core::storage_ports::OwnerInversePort;
    use proxiima_core::{
        AuthzContext, ContentEraseDecision, Engine, ForwardedReach, GroupId, OwnerId, OwnerMoves,
        SourceId, SpiiceRegistry, StorageError, StoragePorts, UserId, WriterAttribution,
    };
    use tower::ServiceExt as _;

    use super::*;

    async fn answer(refusal: Refusal) -> (StatusCode, String) {
        let response = refusal.into_response();
        let status = response.status();
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("a refusal body");
        (status, String::from_utf8_lossy(&body).into_owned())
    }

    fn ledger_vectors(name: &str) -> Vec<serde_json::Value> {
        let vectors: serde_json::Value =
            serde_json::from_str(include_str!("../../core/tests/ledger_vectors.json"))
                .expect("ledger vectors parse");
        vectors[name]
            .as_array()
            .unwrap_or_else(|| panic!("{name} has vectors"))
            .clone()
    }

    /// Every forwarded route admits only what `admitVouchedRoute` says.
    #[test]
    fn vouched_route_admission_matches_the_ledger() {
        fn parse_vouch(label: &str) -> PresentedVouch {
            match label {
                "none" => PresentedVouch::None,
                "retention" => PresentedVouch::Retention,
                "ownerRemoval" => PresentedVouch::OwnerRemoval,
                "ownerContent" => PresentedVouch::OwnerContent,
                "unknown" => PresentedVouch::Unknown,
                other => panic!("unknown vouch label {other}"),
            }
        }

        for vector in ledger_vectors("Proxiima.ErasureExport.admitVouchedRoute") {
            let route = match vector["in"][0].as_str().expect("route") {
                "retentionErase" => VouchedRoute::RetentionErase,
                "ownerRemoval" => VouchedRoute::OwnerRemoval,
                "ownerContentErase" => VouchedRoute::OwnerContentErase,
                "ownerContentRead" => VouchedRoute::OwnerContentRead,
                other => panic!("unknown route {other}"),
            };
            let caller = match &vector["in"][1] {
                serde_json::Value::String(label) if label == "ordinary" => VouchedCaller::Ordinary,
                serde_json::Value::String(label) if label == "forwardedOtherOwner" => {
                    VouchedCaller::ForwardedOtherOwner
                }
                serde_json::Value::Object(map) => {
                    let args = map
                        .get("forwarded")
                        .and_then(serde_json::Value::as_array)
                        .expect("forwarded args");
                    VouchedCaller::Forwarded(parse_vouch(args[0].as_str().expect("vouch string")))
                }
                other => panic!("unknown caller {other}"),
            };
            let expected = vector["out"].as_bool().expect("bool");
            assert_eq!(admit_vouched_route(route, caller), expected, "{vector}");
        }
    }

    /// Replay every `Proxiima.ErasureExport.contentRouteOutcome` ledger vector
    /// directly through the real `erase_owner_content` HTTP handler backed by
    /// `ScriptedContentInverse`.
    #[tokio::test]
    #[allow(clippy::too_many_lines)]
    async fn content_route_outcome_matches_the_ledger() {
        let owner = OwnerId::new(uuid::Uuid::now_v7());
        let other_owner = OwnerId::new(uuid::Uuid::now_v7());
        let past_cutoff = (time::OffsetDateTime::now_utc() - time::Duration::seconds(5))
            .format(&time::format_description::well_known::Rfc3339)
            .expect("past cutoff");

        for vector in ledger_vectors("Proxiima.ErasureExport.contentRouteOutcome") {
            let decision_state = vector["in"][0].as_str().expect("decision state");
            let newest_state = vector["in"][1].as_str().expect("newest write state");
            let expected = vector["out"].as_str().expect("outcome");

            // Model the store's erase verdict under `ScriptedContentInverse`
            // matching `Proxiima.ErasureExport.contentEraseVerdict`: a write at
            // or after the cutoff takes precedence over a stale move count.
            let store_outcome = match (decision_state, newest_state) {
                (_, "afterCutoff") => OwnerEraseOutcome::Refused {
                    operation_id: uuid::Uuid::now_v7(),
                    reason: OwnerEraseRefusal::WrittenAfterCutoff,
                },
                ("stale", "nothing" | "beforeCutoff") => OwnerEraseOutcome::Refused {
                    operation_id: uuid::Uuid::now_v7(),
                    reason: OwnerEraseRefusal::SeriesMovedSinceDecision,
                },
                (_, "nothing" | "beforeCutoff") => OwnerEraseOutcome::Completed {
                    operation_id: uuid::Uuid::now_v7(),
                    counts: OwnerEraseCounts::default(),
                    host_state_deleted: std::collections::BTreeMap::new(),
                    host_state_scrubbed: std::collections::BTreeMap::new(),
                    cold_object_purge_pending: false,
                },
                (_, other) => panic!("unknown newest write state {other}"),
            };

            let scripted = Arc::new(ScriptedContentInverse::new(
                vec![store_outcome.clone()],
                store_outcome,
                0,
            ));
            let (engine, authority) = Engine::new_with_system_authority_or_panic_for_tests(
                SpiiceRegistry::new().freeze_or_panic_for_tests(),
                StoragePorts::rejecting_for_tests().with_owner_inverse_for_tests(scripted.clone()),
            );
            let store_number = engine.store_number();
            let router = owner_content_router(Arc::new(engine), Arc::new(authority));

            let decision_token = match decision_state {
                "malformed" => "not-a-decision".to_owned(),
                "wrongStore" => ContentEraseDecision::for_owner(
                    store_number.wrapping_add(1),
                    owner,
                    OwnerMoves::for_tests(7),
                )
                .encode(),
                "wrongOwner" => ContentEraseDecision::for_owner(
                    store_number,
                    other_owner,
                    OwnerMoves::for_tests(7),
                )
                .encode(),
                "matchesStore" | "stale" => {
                    ContentEraseDecision::for_owner(store_number, owner, OwnerMoves::for_tests(7))
                        .encode()
                }
                other => panic!("unknown decision state {other}"),
            };

            let (status, body) = post_content_erase_raw(
                &router,
                owner,
                serde_json::json!({ "cutoff": past_cutoff, "decision": decision_token }),
            )
            .await;

            match expected {
                "badRequest" => {
                    assert_eq!(status, StatusCode::BAD_REQUEST, "{vector} -> {body}");
                    assert_eq!(
                        scripted.erase_calls.load(Ordering::SeqCst),
                        0,
                        "badRequest must not touch storage: {vector}"
                    );
                    assert_eq!(scripted.owner_moves_calls.load(Ordering::SeqCst), 0);
                    assert_eq!(scripted.pending_calls.load(Ordering::SeqCst), 0);
                }
                "erased" => {
                    assert_eq!(status, StatusCode::OK, "{vector} -> {body}");
                    assert_eq!(body["outcome"], "erased", "{vector} -> {body}");
                    assert_eq!(scripted.erase_calls.load(Ordering::SeqCst), 1, "{vector}");
                    assert_eq!(scripted.owner_moves_calls.load(Ordering::SeqCst), 0);
                    assert_eq!(*scripted.recorded_moves.lock().expect("moves"), vec![7]);
                }
                "writtenAfterCutoff" => {
                    assert_eq!(status, StatusCode::OK, "{vector} -> {body}");
                    assert_eq!(
                        body["outcome"], "written_after_cutoff",
                        "{vector} -> {body}"
                    );
                    assert_eq!(scripted.erase_calls.load(Ordering::SeqCst), 1, "{vector}");
                    assert_eq!(scripted.owner_moves_calls.load(Ordering::SeqCst), 0);
                }
                "movedSinceDecision" => {
                    assert_eq!(status, StatusCode::OK, "{vector} -> {body}");
                    assert_eq!(
                        body["outcome"], "moved_since_decision",
                        "{vector} -> {body}"
                    );
                    assert_eq!(scripted.erase_calls.load(Ordering::SeqCst), 1, "{vector}");
                    assert_eq!(scripted.owner_moves_calls.load(Ordering::SeqCst), 0);
                }
                other => panic!("unknown outcome {other}"),
            }
        }
    }

    /// Scripted `OwnerInversePort` to exercise spring validation (malformed or
    /// missing `decision`, future cutoff -> 400 with zero storage calls),
    /// single-attempt forwarding of the caller's parsed `OwnerMoves` with no
    /// automatic retry, and real `objects_pending` on every 200 outcome.
    struct ScriptedContentInverse {
        outcomes: Mutex<VecDeque<OwnerEraseOutcome>>,
        default_outcome: OwnerEraseOutcome,
        recorded_moves: Mutex<Vec<u64>>,
        pending_objects: AtomicU64,
        owner_moves_calls: AtomicUsize,
        erase_calls: AtomicUsize,
        pending_calls: AtomicUsize,
    }

    impl ScriptedContentInverse {
        fn new(
            outcomes: Vec<OwnerEraseOutcome>,
            default_outcome: OwnerEraseOutcome,
            pending_objects: u64,
        ) -> Self {
            Self {
                outcomes: Mutex::new(outcomes.into()),
                default_outcome,
                recorded_moves: Mutex::new(Vec::new()),
                pending_objects: AtomicU64::new(pending_objects),
                owner_moves_calls: AtomicUsize::new(0),
                erase_calls: AtomicUsize::new(0),
                pending_calls: AtomicUsize::new(0),
            }
        }
    }

    #[async_trait::async_trait]
    impl OwnerInversePort for ScriptedContentInverse {
        async fn erase_group_owner(
            &self,
            _auth: &EraseAuthorization,
            _group_id: GroupId,
            _tables: &OwnerSurfaces,
        ) -> Result<OwnerEraseOutcome, StorageError> {
            unreachable!("not exercised")
        }

        async fn erase_personal_owner(
            &self,
            _auth: &EraseAuthorization,
            _user_id: UserId,
            _tables: &OwnerSurfaces,
        ) -> Result<OwnerEraseOutcome, StorageError> {
            unreachable!("not exercised")
        }

        async fn erase_personal_owner_content(
            &self,
            auth: &EraseAuthorization,
            _user_id: UserId,
            _tables: &OwnerSurfaces,
        ) -> Result<OwnerEraseOutcome, StorageError> {
            self.erase_calls.fetch_add(1, Ordering::SeqCst);
            if let OwnerEraseTarget::PersonalOwnerContent { owner_moves, .. } =
                auth.audit().target()
            {
                self.recorded_moves
                    .lock()
                    .expect("recorded_moves")
                    .push(*owner_moves);
            }
            Ok(self
                .outcomes
                .lock()
                .expect("outcomes")
                .pop_front()
                .unwrap_or_else(|| self.default_outcome.clone()))
        }

        async fn erase_group_source_scope(
            &self,
            _auth: &EraseAuthorization,
            _group_id: GroupId,
            _source_id: &SourceId,
            _tables: &OwnerSurfaces,
        ) -> Result<OwnerEraseOutcome, StorageError> {
            unreachable!("not exercised")
        }

        async fn erase_personal_source_scope(
            &self,
            _auth: &EraseAuthorization,
            _user_id: UserId,
            _source_id: &SourceId,
            _tables: &OwnerSurfaces,
        ) -> Result<OwnerEraseOutcome, StorageError> {
            unreachable!("not exercised")
        }

        async fn export_owner(
            &self,
            _auth: &ExportAuthorization,
            _tables: &OwnerSurfaces,
            _sink: &mut (dyn tokio::io::AsyncWrite + Send + Unpin),
        ) -> Result<OwnerExportTrailer, StorageError> {
            unreachable!("not exercised")
        }

        async fn cold_objects_pending(&self, _owner: OwnerId) -> Result<u64, StorageError> {
            self.pending_calls.fetch_add(1, Ordering::SeqCst);
            Ok(self.pending_objects.load(Ordering::SeqCst))
        }

        async fn owner_moves(&self) -> Result<u64, StorageError> {
            self.owner_moves_calls.fetch_add(1, Ordering::SeqCst);
            Ok(0)
        }

        async fn person_content_counts(
            &self,
            _user_id: UserId,
        ) -> Result<StoredPersonContentOutcome, StorageError> {
            Ok(StoredPersonContentOutcome::Counts {
                counts: PersonContentCounts::default(),
                owner_moves: 0,
            })
        }
    }

    fn content_vouched_caller(owner: OwnerId) -> EraseCaller {
        let mut claims = serde_json::Map::new();
        claims.insert(VOUCH_CLAIM.into(), serde_json::json!(OWNER_CONTENT_VOUCH));
        let authz = AuthzContext::from_verified_forwarded_owner(
            UserId::new(uuid::Uuid::now_v7()),
            owner,
            ForwardedReach::WHOLE,
            WriterAttribution {
                by: owner.into_inner(),
                via: None,
            },
        )
        .with_verified_claims(claims);
        EraseCaller::Bound(AuthContext { owner, authz })
    }

    async fn post_content_erase_raw(
        router: &Router,
        owner: OwnerId,
        body: serde_json::Value,
    ) -> (StatusCode, serde_json::Value) {
        let mut request = Request::builder()
            .method("POST")
            .uri(OWNER_CONTENT_ERASE_PATH)
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(body.to_string()))
            .expect("request");
        request
            .extensions_mut()
            .insert(content_vouched_caller(owner));
        let response = router.clone().oneshot(request).await.expect("response");
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("body");
        (
            status,
            serde_json::from_slice(&bytes).expect("json response"),
        )
    }

    /// Malformed or missing `decision` tokens and future cutoffs fail 400
    /// before any storage call; valid requests forward the decision's move
    /// count once with no automatic retry; `SeriesMovedSinceDecision` and
    /// `WrittenAfterCutoff` answer 200 with real `objects_pending`.
    #[tokio::test]
    #[allow(clippy::too_many_lines)]
    async fn content_erase_validates_decision_and_cutoff_before_storage_and_does_not_retry() {
        let moved = || OwnerEraseOutcome::Refused {
            operation_id: uuid::Uuid::now_v7(),
            reason: OwnerEraseRefusal::SeriesMovedSinceDecision,
        };
        let written_after = || OwnerEraseOutcome::Refused {
            operation_id: uuid::Uuid::now_v7(),
            reason: OwnerEraseRefusal::WrittenAfterCutoff,
        };
        let completed = || OwnerEraseOutcome::Completed {
            operation_id: uuid::Uuid::now_v7(),
            counts: OwnerEraseCounts::default(),
            host_state_deleted: std::collections::BTreeMap::new(),
            host_state_scrubbed: std::collections::BTreeMap::new(),
            cold_object_purge_pending: false,
        };

        let owner = OwnerId::new(uuid::Uuid::now_v7());
        let other_owner = OwnerId::new(uuid::Uuid::now_v7());
        let past_cutoff = (time::OffsetDateTime::now_utc() - time::Duration::seconds(5))
            .format(&time::format_description::well_known::Rfc3339)
            .expect("past cutoff");
        let future_cutoff = (time::OffsetDateTime::now_utc() + time::Duration::minutes(1))
            .format(&time::format_description::well_known::Rfc3339)
            .expect("future cutoff");

        // 1. Missing, malformed, wrong-store, or wrong-owner `decision`, or
        // future cutoff -> 400 with zero storage calls.
        let untouched = Arc::new(ScriptedContentInverse::new(
            vec![completed()],
            completed(),
            0,
        ));
        let (engine, authority) = Engine::new_with_system_authority_or_panic_for_tests(
            SpiiceRegistry::new().freeze_or_panic_for_tests(),
            StoragePorts::rejecting_for_tests().with_owner_inverse_for_tests(untouched.clone()),
        );
        let store_number = engine.store_number();
        let valid_decision =
            ContentEraseDecision::for_owner(store_number, owner, OwnerMoves::for_tests(7)).encode();
        let wrong_store_decision = ContentEraseDecision::for_owner(
            store_number.wrapping_add(1),
            owner,
            OwnerMoves::for_tests(7),
        )
        .encode();
        let wrong_owner_decision =
            ContentEraseDecision::for_owner(store_number, other_owner, OwnerMoves::for_tests(7))
                .encode();
        let router = owner_content_router(Arc::new(engine), Arc::new(authority));
        for bad_body in [
            serde_json::json!({ "cutoff": past_cutoff }),
            serde_json::json!({ "cutoff": past_cutoff, "decision": "" }),
            serde_json::json!({ "cutoff": past_cutoff, "decision": "0" }),
            serde_json::json!({ "cutoff": past_cutoff, "decision": "v1:7" }),
            serde_json::json!({ "cutoff": past_cutoff, "decision": format!("v2:{store_number}:{owner}:7") }),
            serde_json::json!({ "cutoff": past_cutoff, "decision": format!("v1:{store_number}:{owner}:07") }),
            serde_json::json!({ "cutoff": past_cutoff, "decision": format!("v1:{store_number}:{owner}:-1") }),
            serde_json::json!({ "cutoff": past_cutoff, "decision": "not-a-decision" }),
            serde_json::json!({ "cutoff": past_cutoff, "decision": wrong_store_decision }),
            serde_json::json!({ "cutoff": past_cutoff, "decision": wrong_owner_decision }),
            serde_json::json!({ "cutoff": future_cutoff, "decision": valid_decision }),
        ] {
            let (status, body) = post_content_erase_raw(&router, owner, bad_body.clone()).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{bad_body} -> {body}");
        }
        assert_eq!(untouched.owner_moves_calls.load(Ordering::SeqCst), 0);
        assert_eq!(untouched.erase_calls.load(Ordering::SeqCst), 0);
        assert_eq!(untouched.pending_calls.load(Ordering::SeqCst), 0);

        // 2. Matching decision completes in one call and forwards the exact move count.
        let matching = Arc::new(ScriptedContentInverse::new(
            vec![completed()],
            completed(),
            0,
        ));
        let (engine, authority) = Engine::new_with_system_authority_or_panic_for_tests(
            SpiiceRegistry::new().freeze_or_panic_for_tests(),
            StoragePorts::rejecting_for_tests().with_owner_inverse_for_tests(matching.clone()),
        );
        let router = owner_content_router(Arc::new(engine), Arc::new(authority));
        let (status, body) = post_content_erase_raw(
            &router,
            owner,
            serde_json::json!({ "cutoff": past_cutoff, "decision": valid_decision }),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["outcome"], "erased", "{body}");
        assert_eq!(body["objects_pending"], false, "{body}");
        assert_eq!(matching.owner_moves_calls.load(Ordering::SeqCst), 0);
        assert_eq!(matching.erase_calls.load(Ordering::SeqCst), 1);
        assert_eq!(*matching.recorded_moves.lock().expect("moves"), vec![7]);

        // 3. Stale decision (`SeriesMovedSinceDecision`) answers 200
        // `moved_since_decision` directly with no retry and real `objects_pending: true`.
        let stale = Arc::new(ScriptedContentInverse::new(vec![moved()], completed(), 2));
        let (engine, authority) = Engine::new_with_system_authority_or_panic_for_tests(
            SpiiceRegistry::new().freeze_or_panic_for_tests(),
            StoragePorts::rejecting_for_tests().with_owner_inverse_for_tests(stale.clone()),
        );
        let router = owner_content_router(Arc::new(engine), Arc::new(authority));
        let (status, body) = post_content_erase_raw(
            &router,
            owner,
            serde_json::json!({ "cutoff": past_cutoff, "decision": valid_decision }),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["outcome"], "moved_since_decision", "{body}");
        assert_eq!(body["objects_pending"], true, "{body}");
        assert_eq!(stale.owner_moves_calls.load(Ordering::SeqCst), 0);
        assert_eq!(stale.erase_calls.load(Ordering::SeqCst), 1);

        // 4. `WrittenAfterCutoff` also answers 200 with real `objects_pending: true`.
        let debt_refusal = Arc::new(ScriptedContentInverse::new(
            vec![written_after()],
            written_after(),
            3,
        ));
        let (engine, authority) = Engine::new_with_system_authority_or_panic_for_tests(
            SpiiceRegistry::new().freeze_or_panic_for_tests(),
            StoragePorts::rejecting_for_tests().with_owner_inverse_for_tests(debt_refusal.clone()),
        );
        let router = owner_content_router(Arc::new(engine), Arc::new(authority));
        let (status, body) = post_content_erase_raw(
            &router,
            owner,
            serde_json::json!({ "cutoff": past_cutoff, "decision": valid_decision }),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["outcome"], "written_after_cutoff", "{body}");
        assert_eq!(body["objects_pending"], true, "{body}");
        assert_eq!(debt_refusal.erase_calls.load(Ordering::SeqCst), 1);
    }

    /// A storage refusal answers 409 and a retryable failure 503, and no
    /// answer carries the storage sentence, which may quote a row.
    #[tokio::test]
    async fn a_storage_failure_answers_its_class_without_its_text() {
        let row = "a row's text";
        for (failure, expected) in [
            (
                StorageError::Refused {
                    rule: proxiima_core::StorageRule::OwnerRemoved,
                    detail: row.into(),
                },
                StatusCode::CONFLICT,
            ),
            (StorageError::Conflict(row.into()), StatusCode::CONFLICT),
            (
                StorageError::Retryable(row.into()),
                StatusCode::SERVICE_UNAVAILABLE,
            ),
            (
                StorageError::Unavailable(row.into()),
                StatusCode::SERVICE_UNAVAILABLE,
            ),
            (
                StorageError::Internal(row.into()),
                StatusCode::INTERNAL_SERVER_ERROR,
            ),
        ] {
            let (status, body) =
                answer(Refusal::Removal(RemovalError::Storage(failure.clone()))).await;
            assert_eq!(status, expected, "{failure:?}");
            assert!(!body.contains(row), "{failure:?} answered {body}");
        }
    }

    /// On `GET /owner/content` and `POST /owner/content-erase`, verified
    /// forwarding and `"vouch": "owner-content"` are checked before any role
    /// or owner-registry lookup. A counting and failing (`Unavailable`)
    /// resolver observes zero calls for ordinary OIDC callers, unvouched
    /// forwarded callers, wrong vouches (`owner-removal`, `retention`,
    /// unknown), mismatched `X-Proxiima-Owner`, invalid tokens, and valid
    /// `owner-content` calls.
    #[cfg(feature = "auth-oidc")]
    #[tokio::test]
    #[allow(clippy::too_many_lines)]
    async fn content_routes_refuse_ordinary_and_wrong_vouch_callers_with_zero_resolver_reads() {
        use std::time::{SystemTime, UNIX_EPOCH};

        use aws_lc_rs::signature::{Ed25519KeyPair, KeyPair as _};
        use base64::Engine as _;
        use base64::engine::general_purpose::URL_SAFE_NO_PAD;
        use proxiima_auth_oidc::{
            OidcAuthConfig, OidcAuthenticator, OidcSubjectMap, StaticJwksResolver,
        };
        use proxiima_core::{
            AccessError, ForwardedOwner, OwnerAccessPort, RevalidationConfig, Role, SpiiceServices,
        };
        use proxiima_server::{
            EdgeAuth, HostAllowlist, ToolHost, default_allowlist, streamable_http_service,
            vouched_forwarded_auth_layer,
        };
        use tokio_util::sync::CancellationToken;

        struct CountingFailingResolver {
            forwarder: UserId,
            calls: AtomicUsize,
        }

        #[async_trait::async_trait]
        impl OwnerAccessPort for CountingFailingResolver {
            async fn resolve_roles_for_subject(
                &self,
                _subject: UserId,
            ) -> Result<OwnerRoles, AccessError> {
                self.calls.fetch_add(1, Ordering::SeqCst);
                Err(AccessError::Unavailable("role store down".into()))
            }

            fn is_forwarder(&self, subject: UserId) -> Result<bool, AccessError> {
                Ok(subject == self.forwarder)
            }

            async fn resolve_forwarded_owner_role(
                &self,
                _subject: UserId,
                _owner: OwnerId,
            ) -> Result<Option<ForwardedOwner>, AccessError> {
                self.calls.fetch_add(1, Ordering::SeqCst);
                Err(AccessError::Unavailable("owner registry down".into()))
            }

            async fn resolve_group_role(
                &self,
                _subject: UserId,
                _group: GroupId,
            ) -> Result<Option<Role>, AccessError> {
                self.calls.fetch_add(1, Ordering::SeqCst);
                Err(AccessError::Unavailable("group store down".into()))
            }
        }

        let issuer = "https://idp.example.test";
        let audience = "proxiima-test";
        let kid = "ed-1";
        let keypair = Ed25519KeyPair::generate().expect("ed25519 keypair");
        let jwks = serde_json::json!({
            "keys": [{
                "kty": "OKP",
                "crv": "Ed25519",
                "alg": "EdDSA",
                "use": "sig",
                "kid": kid,
                "x": URL_SAFE_NO_PAD.encode(keypair.public_key().as_ref()),
            }]
        })
        .to_string();
        let keys = Arc::new(StaticJwksResolver::from_jwks_json(&jwks).expect("static jwks"));

        let forwarder = UserId::new(uuid::Uuid::now_v7());
        let ordinary = UserId::new(uuid::Uuid::now_v7());
        let owner = OwnerId::new(uuid::Uuid::now_v7());
        let other = OwnerId::new(uuid::Uuid::now_v7());

        let mut subject_map = OidcSubjectMap::new();
        subject_map
            .insert(issuer, "forwarder", forwarder)
            .expect("forwarder subject");
        subject_map
            .insert(issuer, "member", ordinary)
            .expect("ordinary subject");

        let resolver = Arc::new(CountingFailingResolver {
            forwarder,
            calls: AtomicUsize::new(0),
        });
        let oidc = Arc::new(
            OidcAuthenticator::new(
                OidcAuthConfig {
                    issuer: issuer.into(),
                    jwks_uri: None,
                    audience: audience.into(),
                    allowed_subjects: None,
                    leeway_secs: 60,
                },
                keys,
                subject_map,
                resolver.clone(),
            )
            .expect("oidc authenticator"),
        );

        let completed = OwnerEraseOutcome::Completed {
            operation_id: uuid::Uuid::now_v7(),
            counts: OwnerEraseCounts::default(),
            host_state_deleted: std::collections::BTreeMap::new(),
            host_state_scrubbed: std::collections::BTreeMap::new(),
            cold_object_purge_pending: false,
        };
        let scripted = Arc::new(ScriptedContentInverse::new(Vec::new(), completed, 0));
        let (engine, authority) = Engine::new_with_system_authority_or_panic_for_tests(
            SpiiceRegistry::new().freeze_or_panic_for_tests(),
            StoragePorts::rejecting_for_tests().with_owner_inverse_for_tests(scripted),
        );
        let engine = Arc::new(engine);
        let store_number = engine.store_number();
        let authority = Arc::new(authority);
        let service = streamable_http_service(
            ToolHost::from_engine(Arc::clone(&engine), SpiiceServices::default()),
            &default_allowlist(),
            &HostAllowlist::default(),
            &CancellationToken::new(),
        );
        let edge_auth = Arc::new(
            EdgeAuth::headless()
                .with_host(oidc)
                .with_owner_access(resolver.clone()),
        );
        let app = owner_content_router(engine, authority).layer(vouched_forwarded_auth_layer(
            &service,
            edge_auth,
            RevalidationConfig::default(),
            None,
            OWNER_CONTENT_VOUCH,
        ));

        let sign = |claims: serde_json::Value| -> String {
            let hdr = URL_SAFE_NO_PAD.encode(
                serde_json::to_vec(&serde_json::json!({
                    "alg": "EdDSA",
                    "kid": kid,
                    "typ": "JWT",
                }))
                .expect("header"),
            );
            let payload = URL_SAFE_NO_PAD.encode(serde_json::to_vec(&claims).expect("payload"));
            let input = format!("{hdr}.{payload}");
            let sig = URL_SAFE_NO_PAD.encode(keypair.sign(input.as_bytes()).as_ref());
            format!("Bearer {input}.{sig}")
        };
        let exp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("clock")
            .as_secs()
            + 3600;
        let forwarded_claims = |vouch: Option<&str>, aud: &str| {
            let mut map = serde_json::json!({
                "iss": issuer,
                "aud": aud,
                "sub": "forwarder",
                "exp": exp,
                "owner": owner.to_string(),
                "by": owner.to_string(),
                "via": serde_json::Value::Null,
                "read": "fact",
                "goals": "none",
            });
            if let Some(vouch) = vouch {
                map["vouch"] = serde_json::json!(vouch);
            }
            map
        };
        let ordinary_token = sign(serde_json::json!({
            "iss": issuer,
            "aud": audience,
            "sub": "member",
            "exp": exp,
        }));
        let past_cutoff = (time::OffsetDateTime::now_utc() - time::Duration::seconds(5))
            .format(&time::format_description::well_known::Rfc3339)
            .expect("past cutoff");

        let cases = [
            (
                "ordinary caller",
                ordinary_token,
                None,
                StatusCode::FORBIDDEN,
            ),
            (
                "unvouched forwarded",
                sign(forwarded_claims(None, audience)),
                None,
                StatusCode::FORBIDDEN,
            ),
            (
                "owner-removal vouch",
                sign(forwarded_claims(Some(OWNER_REMOVAL_VOUCH), audience)),
                None,
                StatusCode::FORBIDDEN,
            ),
            (
                "retention vouch",
                sign(forwarded_claims(Some(RETENTION_VOUCH), audience)),
                None,
                StatusCode::FORBIDDEN,
            ),
            (
                "unknown vouch",
                sign(forwarded_claims(Some("everything"), audience)),
                None,
                StatusCode::FORBIDDEN,
            ),
            (
                "mismatched X-Proxiima-Owner",
                sign(forwarded_claims(Some(OWNER_CONTENT_VOUCH), audience)),
                Some(other),
                StatusCode::FORBIDDEN,
            ),
            (
                "wrong audience",
                sign(forwarded_claims(Some(OWNER_CONTENT_VOUCH), "other-store")),
                None,
                StatusCode::UNAUTHORIZED,
            ),
            (
                "valid owner-content vouch during registry outage",
                sign(forwarded_claims(Some(OWNER_CONTENT_VOUCH), audience)),
                None,
                StatusCode::OK,
            ),
        ];

        for (label, bearer, header_owner, expected) in cases {
            let mut get_req = Request::builder()
                .method("GET")
                .uri(OWNER_CONTENT_PATH)
                .header(header::AUTHORIZATION, &bearer);
            if let Some(selected) = header_owner {
                get_req = get_req.header(
                    proxiima_core::ledger!(Proxiima.Transport.ownerHeader),
                    selected.to_string(),
                );
            }
            let get_resp = app
                .clone()
                .oneshot(get_req.body(Body::empty()).expect("get"))
                .await
                .expect("get resp");
            assert_eq!(get_resp.status(), expected, "GET {label}");

            let mut post_req = Request::builder()
                .method("POST")
                .uri(OWNER_CONTENT_ERASE_PATH)
                .header(header::AUTHORIZATION, &bearer)
                .header(header::CONTENT_TYPE, "application/json");
            if let Some(selected) = header_owner {
                post_req = post_req.header(
                    proxiima_core::ledger!(Proxiima.Transport.ownerHeader),
                    selected.to_string(),
                );
            }
            let post_resp = app
                .clone()
                .oneshot(
                    post_req
                        .body(Body::from(
                            serde_json::json!({
                                "cutoff": past_cutoff,
                                "decision": ContentEraseDecision::for_owner(
                                    store_number,
                                    owner,
                                    OwnerMoves::for_tests(0),
                                )
                                .encode(),
                            })
                            .to_string(),
                        ))
                        .expect("post"),
                )
                .await
                .expect("post resp");
            assert_eq!(post_resp.status(), expected, "POST {label}");
            assert_eq!(
                resolver.calls.load(Ordering::SeqCst),
                0,
                "resolver must not be called for {label}"
            );
        }
    }
}
