use crate::storage::StorageError;
use crate::storage_ports::{GroupMovePermit, MembershipWritePermit, OwnerWritePermit};
use crate::verbs::decision::{GiveOutcome, GivenChange, ShareFacts, ShareOutcome};
use crate::{EntityId, GroupId, MembershipRow, MemoryId, OwnerId, Relation, UserId};

/// The independently checked route through which storage exposed an entry.
/// A Goal route is never an owner role.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EntryReadRoute {
    Owner,
    Goal,
}

/// One exact entry visible in the authenticated transaction.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VisibleEntry {
    pub owner: OwnerId,
    pub kind: crate::EntityKind,
    pub schema: Option<crate::SchemaId>,
    pub route: EntryReadRoute,
}

#[async_trait::async_trait]
pub trait OwnerAccessReadPort: Send + Sync {
    /// Exact-entry visibility, including separately authorised Goal routes.
    /// The default retains the owner-only contract for existing backends.
    async fn visible_entries(
        &self,
        owner_scope: Option<&crate::OwnerScope>,
        entities: &[EntityId],
        owner_candidates: &[OwnerId],
    ) -> Result<Vec<Option<VisibleEntry>>, StorageError> {
        Ok(self
            .visible_home_owners(owner_scope, entities, owner_candidates)
            .await?
            .into_iter()
            .map(|entry| {
                entry.map(|(owner, kind, schema)| VisibleEntry {
                    owner,
                    kind,
                    schema,
                    route: EntryReadRoute::Owner,
                })
            })
            .collect())
    }

    async fn resolve_membership(
        &self,
        _owner_scope: Option<&crate::OwnerScope>,
        member: &OwnerId,
    ) -> Result<Vec<MembershipRow>, StorageError>;

    /// Home owner, kind and schema of `entity` when its owner is in
    /// `read_owners`. Absent and foreign are both `None`. The schema is the
    /// memory row's own `schema_id`; a goal has none.
    async fn visible_home_owner(
        &self,
        _owner_scope: Option<&crate::OwnerScope>,
        entity: EntityId,
        read_owners: &[OwnerId],
    ) -> Result<Option<(OwnerId, crate::EntityKind, Option<crate::SchemaId>)>, StorageError>;

    /// [`Self::visible_home_owner`] of every entity in `entities`, in order.
    /// A store that can answer them together overrides this: the default asks
    /// one at a time.
    async fn visible_home_owners(
        &self,
        owner_scope: Option<&crate::OwnerScope>,
        entities: &[EntityId],
        read_owners: &[OwnerId],
    ) -> Result<Vec<Option<(OwnerId, crate::EntityKind, Option<crate::SchemaId>)>>, StorageError>
    {
        let mut homes = Vec::with_capacity(entities.len());
        for entity in entities {
            homes.push(
                self.visible_home_owner(owner_scope, *entity, read_owners)
                    .await?,
            );
        }
        Ok(homes)
    }

    async fn home_owner(
        &self,
        _owner_scope: Option<&crate::OwnerScope>,
        entity: EntityId,
    ) -> Result<Option<OwnerId>, StorageError>;
}

/// What a group move moved into its caller's personal space, and what it
/// left in the group by reason (`Proxiima.OwnerAuthority.transferAdmitted`).
/// Each count is of series: a memory and every version of it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct GroupMoveCounts {
    pub moved: u64,
    /// Left because their schema declares `NotTransferable`.
    pub not_transferable: u64,
    /// Left because a Goal guides one of their versions or is motivated by one.
    pub linked_to_goal: u64,
    /// The group's Goals, which never transfer.
    pub goals: u64,
}

/// The host's veto on moving one memory: the
/// [`crate::authz::AuthzOperation::EntityTransfer`] a transfer of that
/// memory would ask. A group move asks it for every version of every series
/// it would take, under its fences and before any row moves; one refusal
/// leaves the whole group where it was.
pub type MemoryTransferVeto<'a> =
    dyn Fn(crate::MemoryId) -> Result<(), crate::authz::AuthzVeto> + Sync + 'a;

#[async_trait::async_trait]
pub trait OwnerTransferPort: Send + Sync {
    /// Transfer one memory **series** from the permit's owner to `to_owner`.
    /// Same `(handle, t)`; head and every version move together, including
    /// forgotten ones. Returns `true` when a row existed under the permit's
    /// owner and was updated; `false` when no row matched (owner changed
    /// concurrently, or absent) — the caller treats `false` as a clean,
    /// non-panicking denial rather than a storage error. Goal entities are
    /// refused by the engine before this port; implementations fail loudly
    /// on one rather than no-oping.
    ///
    /// **Sidecars co-move, except the owner-pinned ones.** A registered
    /// sidecar keyed by a moved `t` follows the memory, because that is what
    /// keying by `t` means: it is an extra column on the memory and reaches
    /// its owner through it.
    ///
    /// An OWNER-PINNED sidecar carries its own `owner_id`, stamped at write
    /// time with the owner that acted, and does not move. The registry-resolved
    /// transfer leg determines how such a sidecar is retained and erased.
    ///
    /// `surfaces` carries the registry-resolved [`TransferLeg`] per table.
    /// The verb READS those answers; it does not re-derive them and holds no
    /// table list of its own, exactly as erase and export do.
    ///
    /// `embedding_spaces` are the spaces the destination's route names: the
    /// moved series' vectors, heads and jobs in any other space are deleted
    /// in the transfer, and its head is queued for each of them it has no
    /// vector in.
    ///
    /// [`TransferLeg`]: crate::spiice::TransferLeg
    async fn transfer_to_owner(
        &self,
        permit: &OwnerWritePermit,
        entity: EntityId,
        to_owner: OwnerId,
        surfaces: &crate::owner_inverse::OwnerSurfaces,
        embedding_spaces: &crate::WriteSpaces,
    ) -> Result<bool, StorageError>;

    /// Move every series of the permit's group into its caller's personal
    /// space, in one transaction, each the way [`Self::transfer_to_owner`]
    /// moves one. A series `Proxiima.OwnerAuthority.transferAdmitted`
    /// refuses stays, and so do the group's Goals: the answer counts them
    /// beside the moved. `veto` is asked for every version of every series
    /// that would move, before any row moves. Each cited object is decided
    /// once, against every series that moves: one no memory staying behind
    /// still cites goes with them. `embedding_spaces` are the destination's
    /// route, as for a transfer.
    ///
    /// # Errors
    ///
    /// `Forbidden` with the veto's reason when `veto` refuses a version, and
    /// otherwise as [`Self::transfer_to_owner`] for any one series; either
    /// leaves the whole group unmoved.
    async fn move_group_to_personal(
        &self,
        permit: &GroupMovePermit,
        surfaces: &crate::owner_inverse::OwnerSurfaces,
        embedding_spaces: &crate::WriteSpaces,
        veto: &MemoryTransferVeto<'_>,
    ) -> Result<GroupMoveCounts, StorageError>;

    /// Move a decision from the permit's owner to the group the permit was
    /// authorized to share it with, and give the group exactly the sentences
    /// `give` names, in one commit (`Proxiima.OwnerAuthority.shareOrder`).
    /// The move is [`Self::transfer_to_owner`]'s, so every version goes and
    /// every sentence is withheld before the named ones are given.
    ///
    /// # Errors
    ///
    /// `Forbidden` when the caller's stored role on the group no longer
    /// admits the share at the commit, otherwise as
    /// [`Self::transfer_to_owner`].
    async fn share_decision(
        &self,
        permit: &OwnerWritePermit,
        decision: MemoryId,
        give: &[uuid::Uuid],
        surfaces: &crate::owner_inverse::OwnerSurfaces,
        embedding_spaces: &crate::WriteSpaces,
    ) -> Result<ShareOutcome, StorageError>;

    /// Change which sentences of the version `decision` that the permit's
    /// owner said the group holding it has. Needs no role in that group.
    ///
    /// # Errors
    ///
    /// Database errors.
    async fn give_sentences(
        &self,
        permit: &OwnerWritePermit,
        decision: MemoryId,
        change: GivenChange<'_>,
    ) -> Result<GiveOutcome, StorageError>;

    /// What a preview of sharing `decision` with `to_owner` tells, for the
    /// caller whose space holds it.
    ///
    /// # Errors
    ///
    /// Database errors.
    async fn share_facts(
        &self,
        decision: MemoryId,
        to_owner: Option<OwnerId>,
    ) -> Result<ShareFacts, StorageError>;

    /// Take back `sentences` of decisions, by their ids, that the permit's
    /// owner said and gave to a group: their words leave every version and
    /// the search text, and the answers of a question go with it. Answers
    /// every sentence this call cleared. One with nothing to clear is passed
    /// over, whatever the reason
    /// (`Proxiima.Decisions.the_sayers_take_back_is_never_refused`).
    ///
    /// Works decision by decision, each whole in a commit of its own. Safe to
    /// repeat with the same list.
    ///
    /// # Errors
    ///
    /// Database errors. What was cleared before one stays cleared.
    async fn take_back_sentences(
        &self,
        permit: &OwnerWritePermit,
        sentences: &[uuid::Uuid],
    ) -> Result<Vec<uuid::Uuid>, StorageError>;
}

#[async_trait::async_trait]
pub trait OwnerMembershipAdminPort: Send + Sync {
    async fn bootstrap_group_admin(
        &self,
        group_id: GroupId,
        first_admin_user_id: UserId,
        granted_by: uuid::Uuid,
    ) -> Result<(), StorageError>;

    async fn add_group_member(
        &self,
        permit: &MembershipWritePermit<'_>,
        group_id: GroupId,
        member_id: OwnerId,
        relation: Relation,
        granted_by: uuid::Uuid,
    ) -> Result<(), StorageError>;

    async fn remove_group_member(
        &self,
        permit: &MembershipWritePermit<'_>,
        group_id: GroupId,
        member_id: OwnerId,
    ) -> Result<(), StorageError>;

    /// Remove the one `relation` row `member_user_id` holds in `group_id`;
    /// the member's other relations stay. An absent row is `Ok`, as
    /// [`Self::remove_group_member`] is `Ok` for a member with no rows.
    ///
    /// The default refuses, so an implementation written before this method
    /// existed still compiles and refuses the call.
    async fn remove_group_member_relation(
        &self,
        _permit: &MembershipWritePermit<'_>,
        _group_id: GroupId,
        _member_id: OwnerId,
        _relation: Relation,
    ) -> Result<(), StorageError> {
        Err(StorageError::Internal(
            "OwnerMembershipAdminPort::remove_group_member_relation is not implemented by this storage"
                .into(),
        ))
    }

    /// Replace the `from` relation `member_user_id` holds in `group_id` with
    /// `to`, atomically: the one `from` row is deleted and the `to` row
    /// inserted (an existing `to` row is kept) in one transaction under the
    /// group's membership lock, so no reader sees the member with neither
    /// role. The member's other relations stay.
    ///
    /// # Errors
    ///
    /// Returns `Conflict`, with nothing changed, when the member does not hold
    /// `from`. The engine refuses `from == to` before this port; a direct
    /// caller gets the same transaction, so `from` must still be held.
    ///
    /// The default refuses, so an implementation written before this method
    /// existed still compiles and refuses the call.
    async fn replace_group_member_relation(
        &self,
        _permit: &MembershipWritePermit<'_>,
        _group_id: GroupId,
        _member_id: OwnerId,
        _from: Relation,
        _to: Relation,
        _granted_by: uuid::Uuid,
    ) -> Result<(), StorageError> {
        Err(StorageError::Internal(
            "OwnerMembershipAdminPort::replace_group_member_relation is not implemented by this storage"
                .into(),
        ))
    }

    async fn list_group_members(
        &self,
        _owner_scope: Option<&crate::OwnerScope>,
        group_id: GroupId,
    ) -> Result<Vec<(OwnerId, Relation)>, StorageError>;

    /// One page of group members in the keyset total order
    /// `(member_user_id, relation)`, starting strictly after `after` when
    /// given. Callers over-fetch by one to detect further pages.
    async fn list_group_members_page(
        &self,
        _owner_scope: Option<&crate::OwnerScope>,
        group_id: GroupId,
        after: Option<(OwnerId, Relation)>,
        limit: i64,
    ) -> Result<Vec<(OwnerId, Relation)>, StorageError>;
}

#[cfg(test)]
mod tests {
    use super::OwnerMembershipAdminPort;
    use crate::storage_ports::{
        MembershipMemberAuthority, MembershipWritePermit, OwnerWritePermit,
    };
    use crate::{GroupId, OwnerId, Relation, StorageError, UserId};
    use uuid::Uuid;

    /// A port written before the relation-level methods existed: it supplies
    /// only the original required methods.
    struct LegacyMembershipAdmin;

    #[async_trait::async_trait]
    impl OwnerMembershipAdminPort for LegacyMembershipAdmin {
        async fn bootstrap_group_admin(
            &self,
            _group_id: GroupId,
            _first_admin_user_id: UserId,
            _granted_by: Uuid,
        ) -> Result<(), StorageError> {
            Ok(())
        }

        async fn add_group_member(
            &self,
            _permit: &MembershipWritePermit<'_>,
            _group_id: GroupId,
            _member_id: OwnerId,
            _relation: Relation,
            _granted_by: Uuid,
        ) -> Result<(), StorageError> {
            Ok(())
        }

        async fn remove_group_member(
            &self,
            _permit: &MembershipWritePermit<'_>,
            _group_id: GroupId,
            _member_id: OwnerId,
        ) -> Result<(), StorageError> {
            Ok(())
        }

        async fn list_group_members(
            &self,
            _owner_scope: Option<&crate::OwnerScope>,
            _group_id: GroupId,
        ) -> Result<Vec<(OwnerId, Relation)>, StorageError> {
            Ok(Vec::new())
        }

        async fn list_group_members_page(
            &self,
            _owner_scope: Option<&crate::OwnerScope>,
            _group_id: GroupId,
            _after: Option<(OwnerId, Relation)>,
            _limit: i64,
        ) -> Result<Vec<(OwnerId, Relation)>, StorageError> {
            Ok(Vec::new())
        }
    }

    #[tokio::test]
    async fn a_port_without_the_relation_methods_refuses_them_by_name() {
        let group = GroupId::new(Uuid::now_v7());
        let member = OwnerId::from(UserId::new(Uuid::now_v7()));
        let permit = OwnerWritePermit::admin_for_tests(OwnerId::from(group));
        let membership_permit = MembershipWritePermit::new(
            &permit,
            OwnerId::from(group),
            MembershipMemberAuthority::CallerDoesNotManageMember,
            crate::storage_ports::MembershipEndpointAuthority::Parent,
        );
        let port = LegacyMembershipAdmin;

        let removed = port
            .remove_group_member_relation(&membership_permit, group, member, Relation::Viewer)
            .await
            .expect_err("the default must refuse");
        let replaced = port
            .replace_group_member_relation(
                &membership_permit,
                group,
                member,
                Relation::Admin,
                Relation::Viewer,
                Uuid::now_v7(),
            )
            .await
            .expect_err("the default must refuse");

        assert!(
            matches!(&removed, StorageError::Internal(message)
                if message.contains("remove_group_member_relation")),
            "refusal must name the missing method: {removed:?}"
        );
        assert!(
            matches!(&replaced, StorageError::Internal(message)
                if message.contains("replace_group_member_relation")),
            "refusal must name the missing method: {replaced:?}"
        );
    }
}
