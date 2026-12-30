//! Fresh authority for an edit to one existing Goal, without owner-role widening.

use proxiima_core::goal_collaboration::GoalEditPermit;
use proxiima_core::storage_ports::OwnerWritePermit;
use proxiima_core::verbs::goal_write::GoalEvidenceRef;
use proxiima_core::{
    EdgeEndpoint, GoalCommandPermit, GoalId, MemoryId, MemoryKind, OwnerId, OwnerRoles, Role,
    StorageError, WriteSpaces,
};
use sqlx::{Postgres, Transaction};

use crate::access::fences::{OwnerStep, take_write_fences_tx};
use crate::ports::goal_collaboration::source_reads::SourceReads;
use crate::ports::goal_collaboration::{
    current_goal_role, current_role, fenced_roles, membership_roles,
};
use crate::verbs::fact_embeddings::{RouteAdmission, admit_route_revision_tx};
use crate::verbs::goal_timeseries::live_memory_kinds;
use crate::{PgStorage, error::map_err};

pub(crate) struct GoalEditFence<'a> {
    command: &'a GoalCommandPermit,
    prior: GoalId,
    roles: OwnerRoles,
    sources: SourceReads,
    endpoints: Vec<EdgeEndpoint>,
}

impl GoalEditFence<'_> {
    /// Whether the caller's role on the controller reads its Goals now: the
    /// authenticated role met with the membership this transaction re-read
    /// under the owner and membership fences it holds through commit.
    pub(crate) fn reads_controller_goals(&self) -> bool {
        current_role(self.command.scope(), &self.roles, self.command.controller())
            .is_some_and(Role::reads_goals)
    }

    pub(crate) async fn revalidate(
        &self,
        storage: &PgStorage,
        tx: &mut Transaction<'_, Postgres>,
    ) -> Result<(), StorageError> {
        let generation: Option<i64> = sqlx::query_scalar(
            "SELECT h.authority_generation FROM proxiima_core.goal_head h
             JOIN proxiima_core.goal g ON g.handle=h.handle AND g.owner_id=h.owner_id
             WHERE h.handle=$1 AND h.owner_id=$2 AND g.t=$3 AND h.forgotten_at IS NULL",
        )
        .bind(self.command.goal().into_inner())
        .bind(self.command.controller().into_inner())
        .bind(self.prior.into_inner())
        .fetch_optional(&mut **tx)
        .await
        .map_err(map_err)?;
        let generation = generation.ok_or(StorageError::NotFound)?;
        let role = current_goal_role(tx, self.command, &self.roles, generation)
            .await?
            .ok_or(StorageError::NotFound)?;
        if !role.works_goals() {
            return Err(StorageError::Forbidden("Goal work required".into()));
        }
        self.sources
            .revalidate(
                storage,
                tx,
                self.command.scope(),
                &self.roles,
                &self.endpoints,
            )
            .await
    }
}

/// `Proxiima.Goals.admissionOrder`'s first step: take `owner`'s fence and
/// ensure its `owners` row, then read again, on the owner transaction `tx`,
/// the stored Group role `unread` was admitted on, holding the membership
/// fences through commit (`Proxiima.OwnerAuthority.recheckedAtCommit`). It
/// comes before a write reads a Goal it names, so a caller whose stored role
/// no longer admits the write is refused before it learns whether a named
/// Goal exists or how it stands, and writes nothing. Personal, forwarded and
/// system authority are held through no stored role and are not read again.
pub(super) async fn fence_owner(
    tx: &mut Transaction<'_, Postgres>,
    owner: &OwnerId,
    unread: &OwnerWritePermit,
) -> Result<(), StorageError> {
    take_write_fences_tx(tx, owner, OwnerStep::FenceAndRegister, &[]).await?;
    match crate::platform_scope::MembershipRole::for_owner_write(unread) {
        Some(role) => role.admit(tx).await,
        None => Ok(()),
    }
}

/// What a Goal work write names besides its owner: its prior Goal and
/// dependencies, its new evidence, motivations and author Perspective. No
/// write names the evidence a prior version declared
/// (`Proxiima.Goals.evidenceStatement`).
pub(crate) struct GoalWorkSources<'a> {
    pub(crate) goals: Vec<GoalId>,
    pub(crate) evidence: &'a [GoalEvidenceRef],
    pub(crate) memories: Vec<MemoryId>,
}

impl GoalWorkSources<'_> {
    /// The sources of a write that names its own Goal alone.
    pub(crate) const fn none() -> Self {
        Self {
            goals: Vec::new(),
            evidence: &[],
            memories: Vec::new(),
        }
    }
}

/// Begin one Goal work write on `permit`'s owner (set, modify, transition).
/// A scope that administers the owner keeps its owner transaction, holding
/// the owner fence and its stored role read again ([`fence_owner`]). Goal work
/// by membership alone ([`Role::works_goals`]) writes under platform scope,
/// as a Goal route does: every named source is first read under the
/// caller's scope, then the owner fences of `owner` and every source owner
/// are held, the subject's membership is resolved again in this
/// transaction, and the sources are read again against it. A member
/// removed or demoted since authentication works no Goal, and no source the
/// caller cannot read enters the write.
///
/// It first admits the route the write's versions are queued through, `spaces`,
/// before any fence of `owner`, as every write that queues embedding work does
/// (`crate::verbs::fact_embeddings::admit_route_revision_tx`). The command
/// persists the admission once it wrote a version; a replay owes nothing.
pub(crate) async fn begin_goal_work(
    storage: &PgStorage,
    permit: &OwnerWritePermit,
    named: &GoalWorkSources<'_>,
    spaces: &WriteSpaces,
) -> Result<(Transaction<'static, Postgres>, RouteAdmission), StorageError> {
    let scope = crate::owner_scope::require_owner_scope(permit.owner_scope())?;
    let owner = *permit.owner();
    // An owner transaction registers the owner row, which takes a Fact write
    // limit; an administrator without one writes under platform scope too.
    if scope.goal_work() != Some(owner)
        || (scope.administers(&owner) && scope.may_write(&owner, MemoryKind::Fact))
    {
        let mut tx = crate::owner_scope::begin_owner_transaction(&storage.pool, scope).await?;
        let route = admit_route_revision_tx(tx.as_mut(), &owner, spaces).await?;
        fence_owner(&mut tx, &owner, permit).await?;
        return Ok((tx, route));
    }
    let mut tx = storage.platform_transaction().await?;
    crate::owner_scope::bind_owner_scope(&mut tx, scope).await?;
    let route = admit_route_revision_tx(tx.as_mut(), &owner, spaces).await?;
    let mut endpoints = memory_endpoints(&mut tx, named.evidence, &named.memories).await?;
    endpoints.extend(named.goals.iter().map(|goal| EdgeEndpoint::goal(*goal)));
    let sources = SourceReads::discover(storage, &mut tx, scope, &endpoints).await?;
    let owners: Vec<_> = sources.owners().chain([owner]).collect();
    // Re-read membership under the owner fence in the transaction that commits the write.
    let roles = membership_roles(&storage.platform_scope, &mut tx, scope, &owners, &[]).await?;
    if !current_role(scope, &roles, owner).is_some_and(|role| permit.authority().given_by(role)) {
        return Err(StorageError::Forbidden(
            "Goal work requires membership".into(),
        ));
    }
    sources
        .revalidate(storage, &mut tx, scope, &roles, &endpoints)
        .await?;
    crate::access::owner_registry::ensure_owner_row(&mut tx, &owner).await?;
    Ok((tx, route))
}

/// The named local memories with their kinds, read under the caller's
/// bound scope: a memory it cannot read is not found.
async fn memory_endpoints(
    tx: &mut Transaction<'_, Postgres>,
    evidence: &[GoalEvidenceRef],
    memories: &[MemoryId],
) -> Result<Vec<EdgeEndpoint>, StorageError> {
    let local: Vec<_> = evidence
        .iter()
        .filter(|item| item.remote_origin().is_none())
        .map(|item| item.memory_id().into_inner())
        .chain(memories.iter().map(|memory| memory.into_inner()))
        .collect();
    if local.is_empty() {
        return Ok(Vec::new());
    }
    let kinds = live_memory_kinds(tx, &local).await?;
    local
        .into_iter()
        .map(|id| {
            let kind = *kinds.get(&id).ok_or(StorageError::NotFound)?;
            Ok(EdgeEndpoint::memory(kind.into(), MemoryId::new(id)))
        })
        .collect()
}

/// A transaction that edits one Goal: the admission of the route its new
/// version is queued through, and the fence of an edit on a Goal grant.
pub(crate) struct GoalEditWork<'a> {
    pub(crate) tx: Transaction<'static, Postgres>,
    pub(crate) route: RouteAdmission,
    pub(crate) fence: Option<GoalEditFence<'a>>,
}

/// Select the existing owner transaction or fence a single Goal route. New
/// source statements are admitted under the original caller RLS before any
/// platform materialization. `spaces` are admitted first, as
/// [`begin_goal_work`] admits them.
pub(crate) async fn begin_goal_edit<'a>(
    storage: &PgStorage,
    permit: GoalEditPermit<'a>,
    prior: GoalId,
    evidence: &[GoalEvidenceRef],
    motivated_by: &[MemoryId],
    author_self: Option<MemoryId>,
    spaces: &WriteSpaces,
) -> Result<GoalEditWork<'a>, StorageError> {
    let command = match permit {
        GoalEditPermit::Goal(command) => command,
        GoalEditPermit::Owner(owner) => {
            let named = GoalWorkSources {
                goals: vec![prior],
                evidence,
                memories: motivated_by.iter().copied().chain(author_self).collect(),
            };
            let (tx, route) = begin_goal_work(storage, owner, &named, spaces).await?;
            return Ok(GoalEditWork {
                tx,
                route,
                fence: None,
            });
        }
    };
    let mut tx = storage.platform_transaction().await?;
    // Under platform scope: a grant on one Goal shows its holder no route of
    // the controller, and a hidden minimum reads as none.
    let route = admit_route_revision_tx(tx.as_mut(), &command.controller(), spaces).await?;
    crate::owner_scope::bind_owner_scope(&mut tx, command.scope()).await?;
    let mut endpoints = memory_endpoints(&mut tx, evidence, &[]).await?;
    endpoints.push(EdgeEndpoint::goal(prior));
    if let Some(id) = author_self {
        endpoints.push(EdgeEndpoint::memory(
            proxiima_core::MemoryKind::Perspective,
            id,
        ));
    }
    let sources = SourceReads::discover(storage, &mut tx, command.scope(), &endpoints).await?;
    let owners: Vec<_> = sources.owners().chain([command.controller()]).collect();
    let roles = fenced_roles(storage, &mut tx, command.scope(), &owners, &[]).await?;
    sources
        .lock_goals(&mut tx, (command.goal(), command.controller()))
        .await?;
    let fence = GoalEditFence {
        command,
        prior,
        roles,
        sources,
        endpoints,
    };
    fence.revalidate(storage, &mut tx).await?;
    Ok(GoalEditWork {
        tx,
        route,
        fence: Some(fence),
    })
}

pub(crate) async fn revalidate_goal_edit(
    storage: &PgStorage,
    tx: &mut Transaction<'_, Postgres>,
    fence: Option<&GoalEditFence<'_>>,
) -> Result<(), StorageError> {
    if let Some(fence) = fence {
        fence.revalidate(storage, tx).await?;
    }
    Ok(())
}
