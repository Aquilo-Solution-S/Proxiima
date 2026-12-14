//! Fresh authority for an edit to one existing Goal, without owner-role widening.

use proxiima_core::goal_collaboration::GoalEditPermit;
use proxiima_core::storage_ports::OwnerWritePermit;
use proxiima_core::verbs::goal_write::GoalEvidenceRef;
use proxiima_core::{
    EdgeEndpoint, GoalCommandPermit, GoalId, MemoryId, MemoryKind, OwnerId, OwnerRoles, Role,
    StorageError,
};
use sqlx::{Postgres, Transaction};

use crate::ports::goal_collaboration::source_reads::SourceReads;
use crate::ports::goal_collaboration::{
    current_goal_role, current_role, fenced_roles, membership_roles,
};
use crate::{PgStorage, error::map_err, pg_enums::PgMemoryKind};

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
             WHERE h.handle=$1 AND h.owner_id=$2 AND g.t=$3",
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

/// `Proxiima.Goals.admissionOrder`'s first step: hold `owner`'s fence, then
/// read again, on the owner transaction `tx`, the stored Group role `unread`
/// was admitted on, holding the membership fences through commit
/// (`Proxiima.OwnerAuthority.recheckedAtCommit`). It comes before a write
/// reads a Goal it names, so a caller whose stored role no longer admits
/// the write is refused before it learns whether a named Goal exists or how
/// it stands, and writes nothing. `unread` is `None` where the transaction
/// already read the caller's membership under these fences
/// ([`begin_goal_work`]); personal, forwarded and system authority are held
/// through no stored role and are not read again.
pub(super) async fn fence_owner(
    tx: &mut Transaction<'_, Postgres>,
    owner: &OwnerId,
    unread: Option<&OwnerWritePermit>,
) -> Result<(), StorageError> {
    crate::access::fences::lock_owner_fence_shared_tx(tx.as_mut(), owner).await?;
    match unread.and_then(crate::platform_scope::MembershipRole::for_owner_write) {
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
pub(crate) async fn begin_goal_work(
    storage: &PgStorage,
    permit: &OwnerWritePermit,
    named: &GoalWorkSources<'_>,
) -> Result<Transaction<'static, Postgres>, StorageError> {
    let scope = crate::owner_scope::require_owner_scope(permit.owner_scope())?;
    let owner = *permit.owner();
    // An owner transaction registers the owner row, which takes a Fact write
    // limit; an administrator without one writes under platform scope too.
    if scope.goal_work() != Some(owner)
        || (scope.administers(&owner) && scope.may_write(&owner, MemoryKind::Fact))
    {
        let mut tx = crate::owner_scope::begin_owner_transaction(&storage.pool, scope).await?;
        fence_owner(&mut tx, &owner, Some(permit)).await?;
        return Ok(tx);
    }
    let mut tx = storage.platform_transaction().await?;
    crate::owner_scope::bind_owner_scope(&mut tx, scope).await?;
    let mut endpoints = memory_endpoints(&mut tx, named.evidence, &named.memories).await?;
    endpoints.extend(named.goals.iter().map(|goal| EdgeEndpoint::goal(*goal)));
    let sources = SourceReads::discover(storage, &mut tx, scope, &endpoints).await?;
    let owners: Vec<_> = sources.owners().chain([owner]).collect();
    // Re-read membership under the owner fence in the transaction that commits the write.
    let roles = membership_roles(&storage.platform_scope, &mut tx, scope, &owners, &[]).await?;
    if !current_role(scope, &roles, owner).is_some_and(Role::works_goals) {
        return Err(StorageError::Forbidden(
            "Goal work requires membership".into(),
        ));
    }
    sources
        .revalidate(storage, &mut tx, scope, &roles, &endpoints)
        .await?;
    Ok(tx)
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
    let rows: Vec<(uuid::Uuid, PgMemoryKind)> = sqlx::query_as(
        "SELECT t,kind FROM proxiima_core.live_memory
         WHERE t=ANY($1::uuid[])",
    )
    .bind(&local)
    .fetch_all(&mut **tx)
    .await
    .map_err(map_err)?;
    if local
        .iter()
        .any(|id| !rows.iter().any(|(found, _)| found == id))
    {
        return Err(StorageError::NotFound);
    }
    Ok(rows
        .into_iter()
        .map(|(id, kind)| EdgeEndpoint::memory(kind.into(), MemoryId::new(id)))
        .collect())
}

/// Select the existing owner transaction or fence a single Goal route. New
/// source statements are admitted under the original caller RLS before any
/// platform materialization.
pub(crate) async fn begin_goal_edit<'a>(
    storage: &PgStorage,
    permit: GoalEditPermit<'a>,
    prior: GoalId,
    evidence: &[GoalEvidenceRef],
    motivated_by: &[MemoryId],
    author_self: Option<MemoryId>,
) -> Result<(Transaction<'static, Postgres>, Option<GoalEditFence<'a>>), StorageError> {
    let command = match permit {
        GoalEditPermit::Goal(command) => command,
        GoalEditPermit::Owner(owner) => {
            let named = GoalWorkSources {
                goals: vec![prior],
                evidence,
                memories: motivated_by.iter().copied().chain(author_self).collect(),
            };
            return Ok((begin_goal_work(storage, owner, &named).await?, None));
        }
    };
    let mut tx = storage.platform_transaction().await?;
    crate::owner_scope::bind_owner_scope(&mut tx, command.scope()).await?;
    let local: Vec<_> = evidence
        .iter()
        .filter(|item| item.remote_origin().is_none())
        .map(|item| item.memory_id().into_inner())
        .collect();
    let rows: Vec<(uuid::Uuid, PgMemoryKind)> = sqlx::query_as(
        "SELECT t,kind FROM proxiima_core.live_memory
         WHERE t=ANY($1::uuid[])",
    )
    .bind(&local)
    .fetch_all(&mut *tx)
    .await
    .map_err(map_err)?;
    if local
        .iter()
        .any(|id| !rows.iter().any(|(found, _)| found == id))
    {
        return Err(StorageError::NotFound);
    }
    let mut endpoints: Vec<_> = rows
        .into_iter()
        .map(|(id, kind)| EdgeEndpoint::memory(kind.into(), MemoryId::new(id)))
        .collect();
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
    Ok((tx, Some(fence)))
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
