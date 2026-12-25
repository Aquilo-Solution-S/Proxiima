//! Handing a decision from its writer's own space to a group, sentence by
//! sentence (`Proxiima.OwnerAuthority.shareOrder`).

use uuid::Uuid;

use super::naming::Naming;
use super::pipeline::{GateRefusal, Look};
use super::unit_of_work::commit_storage_error;
use super::{Engine, errors};
use crate::authz::{AuthzContext, AuthzInput, AuthzOperation, AuthzOutcome};
use crate::error::ProtocolError;
use crate::storage::StorageError;
use crate::storage_ports::{
    OwnerWritePermit, Receives, WriteAuthority, role_held_through_membership,
};
use crate::verbs::decision::{
    CorrectionJoin, GiveOutcome, Given, GivenChange, ShareFacts, ShareOutcome, SpaceKind,
};
use crate::verbs::fact_ingest::{AuthorizedFactWrite, FactWriteCommand};
use crate::verbs::own_erase::{
    EraseMode, MAX_ERASE_SERIES_PER_CALL, MAX_ERASE_VERSIONS_PER_CALL, SeriesEraseError,
    SeriesEraseOutcome, SeriesEraseRequest, SeriesEraseSelection, SeriesSelection,
};
use crate::{
    DecisionV1, FactPayload, MemoryId, MemoryKind, OwnerId, RequestKey, Role, SidecarPayload,
};

/// How often a join runs again after a conflict with another writer.
const JOIN_ATTEMPTS: usize = 4;

/// Why the gates keep a decision from its group.
#[derive(Debug)]
pub(crate) enum ShareHeld {
    /// `Proxiima.OwnerAuthority.handsOver` does not hold.
    NotOwnSignIn,
    /// `Proxiima.OwnerAuthority.shareConsent` does not hold.
    NoWriteRole,
    /// The host keeps the act for the person, with its reason.
    ForPerson(String),
}

/// A person who hands over from their own sign-in
/// (`Proxiima.OwnerAuthority.handsOver`). Only [`Engine::sharer`] makes one,
/// and every step of a share asks for it.
pub(crate) struct Sharer {
    /// The caller's authority, with the stored role on every group the request
    /// names none of (`Proxiima.OwnerAuthority.destinationRoute`). A share goes
    /// through by the stored membership, so what it shared is found by it too.
    authz: AuthzContext,
    /// Their own space.
    own: OwnerId,
}

impl Sharer {
    pub(crate) const fn authz(&self) -> &AuthzContext {
        &self.authz
    }

    pub(crate) const fn own(&self) -> OwnerId {
        self.own
    }
}

/// A group that takes a decision from the caller. Only
/// [`Engine::share_destination_gate`] makes one.
pub(crate) struct OpenGroup(OwnerId);

/// The admitted act of giving a group sentences of one decision. Only
/// [`Engine::share_person_gate`] makes one.
pub(crate) struct ShareAct {
    permit: OwnerWritePermit,
    decision: MemoryId,
    give: Vec<Uuid>,
}

/// The version a group's series gets from a private correction.
pub(crate) struct NewVersion {
    pub draft: FactWriteCommand,
    pub payload: DecisionV1,
    /// The version of the group the person has seen.
    pub over: MemoryId,
}

/// What became of the share of a private correction.
pub(crate) enum CorrectionShared {
    /// The group's new version.
    Joined(MemoryId, Given),
    /// Nothing was written.
    Stopped(ShareOutcome),
    /// The group's decision has a version the person has not seen.
    GroupMovedOn,
    /// The group's decision was moved, forgotten or erased.
    CorrectedGone,
    /// An earlier call joined it already.
    Repeated,
}

impl Engine {
    /// The person who hands over with this request, if it is their own
    /// sign-in ([`AuthzContext::hands_over_from`]).
    pub(crate) async fn sharer(
        &self,
        authz: &AuthzContext,
    ) -> Result<Result<Sharer, ShareHeld>, ProtocolError> {
        let Some(own) = authz.hands_over_from() else {
            return Ok(Err(ShareHeld::NotOwnSignIn));
        };
        let mut all = authz.clone();
        for (group, role) in self.stored_group_roles(authz).await? {
            if authz.role_for_owner(&group).is_none()
                && let Some(more) = all.with_stored_group_role(group.as_group(), role)
            {
                all = more;
            }
        }
        Ok(Ok(Sharer { authz: all, own }))
    }

    /// The groups this caller hands a decision to.
    pub(crate) async fn share_destinations(
        &self,
        by: &Sharer,
    ) -> Result<Vec<OwnerId>, ProtocolError> {
        let stored = self.stored_group_roles(&by.authz).await?;
        let mut groups: Vec<OwnerId> = by.authz.accessible_owners().collect();
        groups.sort_unstable();
        let mut open = Vec::with_capacity(groups.len());
        for group in groups {
            if self.open_group(by, &stored, group, Look::Preview)?.is_ok() {
                open.push(group);
            }
        }
        Ok(open)
    }

    /// Whether `group` takes a decision from this caller. A role held through
    /// membership is asked of the stored one too, which the commit reads
    /// again (`Proxiima.OwnerAuthority.recheckedAtCommit`).
    pub(crate) async fn share_destination_gate(
        &self,
        by: &Sharer,
        group: OwnerId,
        look: Look,
    ) -> Result<Result<OpenGroup, ShareHeld>, ProtocolError> {
        let stored = self.stored_group_roles(&by.authz).await?;
        self.open_group(by, &stored, group, look)
    }

    fn open_group(
        &self,
        by: &Sharer,
        stored: &[(OwnerId, Role)],
        group: OwnerId,
        look: Look,
    ) -> Result<Result<OpenGroup, ShareHeld>, ProtocolError> {
        let authz = &by.authz;
        let consents = |role: Role| role.may_share_into(SpaceKind::Group);
        let current = !role_held_through_membership(authz, group)
            || stored
                .iter()
                .any(|(held, role)| *held == group && consents(*role));
        if group == by.own || !authz.role_for_owner(&group).is_some_and(consents) || !current {
            return Ok(Err(ShareHeld::NoWriteRole));
        }
        let write = AuthzOperation::Write {
            kind: MemoryKind::Perspective,
        };
        held(self.look_at_gate(authz, &group, write, look), || {
            ShareHeld::NoWriteRole
        })
        .map(|gate| gate.map(OpenGroup))
    }

    /// Whether the caller's own space lets the decision go, and the host's
    /// answer to [`AuthzOperation::DecisionShare`].
    pub(crate) fn share_person_gate(
        &self,
        by: &Sharer,
        decision: MemoryId,
        group: OwnerId,
        give: Vec<Uuid>,
        look: Look,
    ) -> Result<Result<ShareAct, ShareHeld>, ProtocolError> {
        let (authz, own) = (&by.authz, by.own);
        let resolved = match held(
            self.look_at_gate(authz, &own, AuthzOperation::OwnerAdmin, look),
            || ShareHeld::ForPerson("requires admin on this owner".to_owned()),
        )? {
            Ok(resolved) => resolved,
            Err(refused) => return Ok(Err(refused)),
        };
        let shown = authz.shown();
        let input = AuthzInput {
            authz: &shown,
            requested: &own,
            resolved: &resolved,
            operation: AuthzOperation::DecisionShare {
                decision,
                to_owner: group,
                give: give.clone(),
            },
        };
        let answer = self.registry.run_authorization_vetoes(&input);
        if look == Look::Act {
            let outcome = match answer {
                Ok(()) => AuthzOutcome::Allowed,
                Err(_) => AuthzOutcome::DeniedVeto,
            };
            self.registry.run_authorization_observers(&input, outcome);
        }
        if let Err(error) = answer {
            return Ok(Err(ShareHeld::ForPerson(error.message)));
        }
        Ok(Ok(ShareAct {
            permit: self.permit_on(authz, resolved, WriteAuthority::Administration)?,
            decision,
            give,
        }))
    }

    /// What a preview tells beside the sentences. `decision` is one the
    /// caller was shown. Whether a group is full is told to somebody who
    /// writes there alone: an id names no group to anybody else
    /// (`Proxiima.OwnerAuthority.looksInto`,
    /// `Proxiima.OwnerAuthority.a_foreign_group_answers_like_none`).
    pub(crate) async fn share_facts(
        &self,
        decision: MemoryId,
        group: Option<&OpenGroup>,
    ) -> Result<ShareFacts, ProtocolError> {
        self.storage()
            .access_admin
            .owner_transfer
            .share_facts(decision, group.map(|group| group.0))
            .await
            .map_err(|err| share_error("share_facts", err))
    }

    /// Move the decision of `act` out of the caller's own space into `group`,
    /// with the sentences `act` gives.
    pub(crate) async fn share_decision(
        &self,
        by: &Sharer,
        act: ShareAct,
        group: OpenGroup,
    ) -> Result<ShareOutcome, ProtocolError> {
        let permit = self.share_permit(by, act.permit, &group)?;
        let (embedding_spaces, _write_guard) = self.write_route(&group.0).await?;
        self.storage()
            .access_admin
            .owner_transfer
            .share_decision(
                &permit,
                act.decision,
                &act.give,
                &self.owner_surfaces(),
                &embedding_spaces,
            )
            .await
            .map_err(|err| share_error("share_decision", err))
    }

    /// Give the group that holds the decision of `act` its sentences, and
    /// with `exactly` take back every other one of the caller's.
    pub(crate) async fn give_sentences(
        &self,
        act: ShareAct,
        exactly: bool,
    ) -> Result<GiveOutcome, ProtocolError> {
        self.validate_write_permit(&act.permit)?;
        let change = if exactly {
            GivenChange::Exactly(&act.give)
        } else {
            GivenChange::Also(&act.give)
        };
        self.storage()
            .access_admin
            .owner_transfer
            .give_sentences(&act.permit, act.decision, change)
            .await
            .map_err(|err| share_error("give_sentences", err))
    }

    /// Take back sentences the person the request acts for said, wherever they
    /// were given. It asks for write in their own space, for no role elsewhere
    /// and no hook, and answers the ids it cleared.
    pub(crate) async fn take_back_sentences(
        &self,
        authz: &AuthzContext,
        sentences: &[Uuid],
    ) -> Result<Vec<Uuid>, ProtocolError> {
        let permit = self.own_words_permit(authz)?;
        self.validate_write_permit(&permit)?;
        self.storage()
            .access_admin
            .owner_transfer
            .take_back_sentences(&permit, sentences)
            .await
            .map_err(|err| share_error("take_back_sentences", err))
    }

    /// Write the private correction of `act` as the next version of the
    /// group's decision and erase it in the same transaction
    /// (`Proxiima.Decisions.joinOrder`).
    pub(crate) async fn share_correction(
        &self,
        by: &Sharer,
        act: ShareAct,
        group: OpenGroup,
        version: NewVersion,
    ) -> Result<CorrectionShared, ProtocolError> {
        let NewVersion {
            draft,
            payload,
            over,
        } = version;
        let own = self.share_permit(by, act.permit, &group)?;
        // The group's version keeps no memory the session read, as the
        // private one kept none.
        let unread = by.authz.clone().without_read_set();
        let write = self
            .authorize_write(&unread, &group.0, MemoryKind::Fact, Naming::Committed)
            .await?;
        let authorized = self
            .authorize_fact_ingest_permitted_visible(
                &unread,
                write,
                draft,
                &[SidecarPayload::fact(payload)],
                &[],
                &[],
            )
            .await?
            .requiring_head(Some(over));
        let mut conflict = String::new();
        for _ in 0..JOIN_ATTEMPTS {
            match self
                .join_once(&own, &authorized, act.decision, &act.give)
                .await?
            {
                Ok(done) => return Ok(done),
                Err(lost) => conflict = lost,
            }
        }
        Err(ProtocolError::capacity_exhausted(format!(
            "the share conflicted with another writer; share again: {conflict}"
        )))
    }

    /// One transaction of [`Self::share_correction`]. `Err` inside `Ok` is a
    /// conflict that left nothing behind.
    ///
    /// It holds the person's space before the group's, because the erase
    /// begins with the locks of the space it erases from. A share of another
    /// decision holds both in the order of their ids, so the two can wait for
    /// each other. The database then stops one, and it runs again here or in
    /// the store, at most as often as either says.
    async fn join_once(
        &self,
        own: &OwnerWritePermit,
        authorized: &AuthorizedFactWrite,
        private: MemoryId,
        give: &[Uuid],
    ) -> Result<Result<CorrectionShared, String>, ProtocolError> {
        let (embedding_spaces, _write_guard) = self
            .embedding_spaces_for_fact(authorized.owner_write_permit(), authorized.draft(), None)
            .await?;
        let joined = async {
            // Dropping the session at any return below rolls all of it back.
            let mut session = self.storage().write_session.begin_series_erase(own).await?;
            // The append compares the head under its lock, and finds none when
            // the decision left the group or was forgotten since the look.
            let version = match session
                .ingest_authorized_fact(authorized, &embedding_spaces)
                .await
            {
                Err(StorageError::NotFound) => return Ok(Ok(CorrectionShared::CorrectedGone)),
                version => version?,
            };
            if version.idempotent_replay {
                return Ok(Ok(CorrectionShared::Repeated));
            }
            let join = CorrectionJoin {
                private,
                joined: version.memory_id,
                give,
            };
            let given = match session.join_correction(own, join).await? {
                ShareOutcome::Shared(given) => given,
                stopped => return Ok(Ok(CorrectionShared::Stopped(stopped))),
            };
            let request = SeriesEraseRequest {
                own_schemas: &[DecisionV1::SCHEMA_ID.to_owned()],
                selection: SeriesEraseSelection::Own(&SeriesSelection::Ids(vec![private])),
                sidecar_table: None,
                max_series: MAX_ERASE_SERIES_PER_CALL,
                max_versions: MAX_ERASE_VERSIONS_PER_CALL,
                mode: EraseMode::Erase,
            };
            if let SeriesEraseOutcome::Refused(refusal) =
                session.erase_series(own, &request).await?
            {
                return Ok(Err(refusal));
            }
            session.commit().await?;
            Ok::<_, StorageError>(Ok(CorrectionShared::Joined(version.memory_id, given)))
        }
        .await;
        match joined {
            Ok(Ok(done)) => Ok(Ok(done)),
            Ok(Err(refusal)) => Err(SeriesEraseError::Refused(refusal).into()),
            Err(StorageError::HeadMoved { .. }) => Ok(Ok(CorrectionShared::GroupMovedOn)),
            Err(StorageError::Retryable(message)) => Ok(Err(message)),
            Err(other) => Err(commit_storage_error(other)),
        }
    }

    /// The group's version an earlier share made of the correction `request`
    /// names, if this caller still writes there.
    pub(crate) async fn joined_before(
        &self,
        by: &Sharer,
        request: &RequestKey,
    ) -> Result<Option<MemoryId>, ProtocolError> {
        for group in by
            .authz
            .accessible_owners()
            .filter(|group| *group != by.own)
        {
            let absent = ProtocolError::not_found("no earlier share");
            match self
                .replay_or(&by.authz, &group, MemoryKind::Fact, Some(request), absent)
                .await
            {
                Ok(replay) => return Ok(Some(replay.memory_id)),
                Err(error) if error.code == crate::error::ErrorCode::NotFound => {}
                Err(error) => return Err(error),
            }
        }
        Ok(None)
    }

    /// The permit that carries a share out of the caller's own space.
    fn share_permit(
        &self,
        by: &Sharer,
        mut permit: OwnerWritePermit,
        group: &OpenGroup,
    ) -> Result<OwnerWritePermit, ProtocolError> {
        permit.authorize_destination(group.0, Receives::Share, &by.authz);
        self.validate_write_permit(&permit)?;
        Ok(permit)
    }
}

/// A gate's answer as the share tells it: `grant` for a missing grant, the
/// host's reason for a veto.
fn held(
    gate: Result<OwnerId, GateRefusal>,
    grant: impl FnOnce() -> ShareHeld,
) -> Result<Result<OwnerId, ShareHeld>, ProtocolError> {
    match gate {
        Ok(owner) => Ok(Ok(owner)),
        Err(GateRefusal::Observed {
            outcome: AuthzOutcome::DeniedVeto,
            error,
            ..
        }) => Ok(Err(ShareHeld::ForPerson(error.message))),
        Err(GateRefusal::Observed {
            outcome: AuthzOutcome::DeniedGrant,
            ..
        }) => Ok(Err(grant())),
        Err(refused) => Err(refused.into_error()),
    }
}

fn share_error(verb: &str, err: StorageError) -> ProtocolError {
    if let Some(refusal) = errors::cap_refusal(&err) {
        return refusal;
    }
    match err {
        StorageError::Forbidden(reason) => ProtocolError::forbidden(reason),
        StorageError::Retryable(message) => {
            ProtocolError::capacity_exhausted(format!("{verb} conflicted, call again: {message}"))
        }
        other => errors::internal_storage_error(verb, &other),
    }
}
