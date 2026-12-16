//! The stock host's erases on its home's word (docs/data-and-erasure.md):
//! the retention erase, which the home calls with its retention's cutoff, and
//! the owner erase, which the home calls for a person it removed. This host
//! runs both under its own system authority, so a spiice writes no code for
//! them.
//!
//! A call is the home's only when its forwarded credential vouches for it: a
//! verified forwarded owner and the signed claim `"vouch"`, `"retention"` on
//! the one route and `"owner-removal"` with the signed `"drop"` on the other.
//! The forwarder's own role is below admin and never erases; an ordinary
//! caller, an unvouched forwarded call, a vouch for the other route and a
//! claim this host does not know are refused before anything is read.

use std::sync::Arc;

use axum::body::Bytes;
use axum::extract::State;
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use axum::{Extension, Router};
use proxiima_core::authz::SystemAuthority;
use proxiima_core::verbs::own_erase::{EraseMode, SeriesEraseError, SeriesSelection};
use proxiima_core::{
    AuthzContext, Engine, ErrorCode, OwnerEraseCounts, OwnerEraseOutcome, OwnerId, OwnerRoles,
    RemovalError, SchemaId, StorageError, VouchedRemoval,
};
use proxiima_server::{AuthContext, EraseCaller};
use serde::{Deserialize, Serialize};

/// The route the home's retention tick calls.
pub const RETENTION_ERASE_PATH: &str =
    proxiima_core::ledger!(Proxiima.ErasureExport.retentionErasePath);

/// The signed claim that makes a forwarded call the home's retention.
const VOUCH_CLAIM: &str = proxiima_core::ledger!(Proxiima.ErasureExport.vouchClaim);
const RETENTION_VOUCH: &str = proxiima_core::ledger!(Proxiima.ErasureExport.retentionVouch);
const OWNER_REMOVAL_VOUCH: &str = proxiima_core::ledger!(Proxiima.ErasureExport.ownerRemovalVouch);

/// The route the home calls for a person it removed.
pub const OWNER_ERASE_PATH: &str = proxiima_core::ledger!(Proxiima.ErasureExport.ownerErasePath);

/// What a forwarded credential vouches for, parsed where it enters. The
/// home owns the set; a value this host does not know is refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Vouch {
    Retention,
    OwnerRemoval,
}

impl Vouch {
    fn of(authz: &AuthzContext) -> Result<Option<Self>, Refusal> {
        match authz
            .verified_claims()
            .and_then(|claims| claims.get(VOUCH_CLAIM))
        {
            None => Ok(None),
            Some(serde_json::Value::String(vouch)) if vouch == RETENTION_VOUCH => {
                Ok(Some(Self::Retention))
            }
            Some(serde_json::Value::String(vouch)) if vouch == OWNER_REMOVAL_VOUCH => {
                Ok(Some(Self::OwnerRemoval))
            }
            Some(_) => Err(Refusal::NotVouched(
                "the credential vouches for something else",
            )),
        }
    }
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

/// The retention route, for the runtime's protected router: its bearer auth
/// runs first.
pub(crate) fn router(engine: Arc<Engine>, authority: Arc<SystemAuthority>) -> Router {
    Router::new()
        .route(RETENTION_ERASE_PATH, post(erase))
        .with_state(RetentionErase { engine, authority })
}

/// The owner erase route, for the runtime to put behind
/// [`proxiima_server::owner_erase_auth_layer`], the one bearer auth that also
/// admits a forwarded credential for an owner this store does not hold.
pub(crate) fn owner_erase_router(engine: Arc<Engine>, authority: Arc<SystemAuthority>) -> Router {
    Router::new()
        .route(OWNER_ERASE_PATH, post(erase_owner))
        .with_state(RetentionErase { engine, authority })
}

/// What the owner erase destroyed, and the objects the store still owes.
#[derive(Debug, Serialize)]
struct OwnerEraseAnswer {
    owner: String,
    drop_event_id: String,
    counts: OwnerEraseCounts,
    objects_pending: u64,
}

async fn erase_owner(
    State(host): State<RetentionErase>,
    Extension(caller): Extension<EraseCaller>,
    body: Bytes,
) -> Result<Response, Refusal> {
    let removal = vouched_removal(&caller)?;
    // The owner erase takes an empty JSON object, and nothing else.
    let request: serde_json::Map<String, serde_json::Value> =
        serde_json::from_slice(&body).map_err(|err| Refusal::BadRequest(err.to_string()))?;
    if !request.is_empty() {
        return Err(Refusal::BadRequest("the body is an empty object".into()));
    }
    let owner = caller.owner();
    // The host's own system context, as its other system work: the nil
    // subject, which no person is.
    let system = AuthzContext::for_system(
        &host.authority,
        OwnerRoles::empty_for_subject(proxiima_core::UserId::new(uuid::Uuid::nil())),
    );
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

fn removal_refusal(reason: &proxiima_core::OwnerEraseRefusal) -> &'static str {
    use proxiima_core::OwnerEraseRefusal;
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

/// The removal a forwarded credential vouches for, bound to the request's
/// owner. `Proxiima.ErasureExport.removalAdmission`.
fn vouched_removal(caller: &EraseCaller) -> Result<VouchedRemoval, Refusal> {
    let authz = caller.authz();
    let owner = authz.verified_forwarded_owner().ok_or(Refusal::NotVouched(
        "only the home's forwarded removal may erase here",
    ))?;
    match Vouch::of(authz)? {
        Some(Vouch::OwnerRemoval) => {}
        Some(Vouch::Retention) => {
            return Err(Refusal::NotVouched(
                "a retention vouch does not erase an owner",
            ));
        }
        None => {
            return Err(Refusal::NotVouched(
                "a forwarded call without the home's removal vouch does not erase",
            ));
        }
    }
    if owner != caller.owner() {
        return Err(Refusal::NotVouched("the request is bound to another owner"));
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
    let owner = auth
        .authz
        .verified_forwarded_owner()
        .ok_or(Refusal::NotVouched(
            "only the home's forwarded retention may erase here",
        ))?;
    match Vouch::of(&auth.authz)? {
        Some(Vouch::Retention) if owner == auth.owner => Ok(owner),
        Some(Vouch::Retention) => Err(Refusal::NotVouched("the request is bound to another owner")),
        Some(Vouch::OwnerRemoval) => Err(Refusal::NotVouched(
            "an owner removal vouch does not erase by retention",
        )),
        None => Err(Refusal::NotVouched(
            "a forwarded call without the home's retention vouch does not erase",
        )),
    }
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
    use super::*;

    async fn answer(refusal: Refusal) -> (StatusCode, String) {
        let response = refusal.into_response();
        let status = response.status();
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("a refusal body");
        (status, String::from_utf8_lossy(&body).into_owned())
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
}
