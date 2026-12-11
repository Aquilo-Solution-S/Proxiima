use crate::catalog::{Replay, ToolEffect};
use futures::future::BoxFuture;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::access::Relation;
use crate::authz::AuthzContext;
use crate::catalog::cursor as wire_cursor;
use crate::catalog::{ActionArgSpec, CoreActionMeta, OwnerNeed, ToolAnswer, ToolAudience};
use crate::engine::GroupMemberPage;
use crate::error::ProtocolError;
use crate::protocol::{action as protocol_action, tool as protocol_tool};
use crate::{GroupId, OwnerId};
use crate::{Tool, ToolCtx, ToolError};

/// Opaque cursor codec: the shared `{v, fp, c}` envelope with the last
/// `(member, relation)` pair under `c`. The fingerprint binds the group.
const MEMBER_CURSOR: wire_cursor::FingerprintedCursor = wire_cursor::FingerprintedCursor {
    version: crate::ledger!(Proxiima.Query.cursorVersion),
    source: "core_list_members response",
    rebind_hint: "repeat the group that produced it",
};

use super::memory_spaces::MemorySpaceKey;

pub const CORE_MEMBERSHIP_ACTIONS: &[CoreActionMeta] = &[
    CoreActionMeta {
        tool: CoreMembershipTool::NAME,
        action: "add_member",
        scope_key: protocol_action::CORE_MEMBERSHIP_ADD_MEMBER,
        produces_schema_ids: &[],
    },
    CoreActionMeta {
        tool: CoreMembershipTool::NAME,
        action: "remove_member",
        scope_key: protocol_action::CORE_MEMBERSHIP_REMOVE_MEMBER,
        produces_schema_ids: &[],
    },
];

#[derive(Debug, Default)]
pub struct CoreMembershipTool;

/// The read, served alone so a caller granted every membership action is not
/// offered a read beside the writes.
#[derive(Debug, Default)]
pub struct CoreListMembersTool;

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum CoreMembershipArgs {
    /// Add a person or subgroup; needs administration and management of the group.
    AddMember(AddMemberArgs),
    /// Remove every relation of a member; needs management of the group or of the member.
    RemoveMember(RemoveMemberArgs),
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct AddMemberArgs {
    /// Group space key from `core_memory_spaces`: the group's bare `<uuid>`.
    pub group: String,
    /// The person's or subgroup's bare owner UUID.
    pub member: String,
    /// Membership relation (case-insensitive): `admin`, `editor`,
    /// `viewer`, or `ingest`; defaults to `viewer`.
    #[serde(default = "default_relation")]
    pub relation: Relation,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct RemoveMemberArgs {
    /// Group space key from `core_memory_spaces`: the group's bare `<uuid>`.
    pub group: String,
    /// The person's or subgroup's bare owner UUID.
    pub member: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct ListMembersArgs {
    /// Group space key from `core_memory_spaces`: the group's bare `<uuid>`.
    pub group: String,
    /// Max members per page; default 50, values above 200 are clamped.
    #[serde(default)]
    #[schemars(range(min = 1))]
    pub limit: Option<u32>,
    /// Opaque pagination cursor from a previous response's `next_cursor`.
    /// The group must stay unchanged between pages; `limit` may vary.
    #[serde(default)]
    pub cursor: Option<String>,
}

#[derive(Debug, Serialize, JsonSchema)]
#[serde(untagged)]
pub enum CoreMembershipOutput {
    AddMember(MutationOutput),
    RemoveMember(MutationOutput),
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct MutationOutput {
    pub ok: bool,
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct ListMembersOutput {
    pub members: Vec<MemberOutput>,
    pub next_cursor: Option<String>,
    pub has_more: bool,
}

#[derive(Debug, Serialize, PartialEq, Eq, JsonSchema)]
pub struct MemberOutput {
    pub member: String,
    pub relation: Relation,
}

/// Keyset resume point carried inside the opaque member cursor.
#[derive(Debug, Serialize, Deserialize)]
struct MemberCursorPos {
    member: uuid::Uuid,
    relation: Relation,
}

fn member_fingerprint(group: GroupId) -> String {
    let canon = serde_json::to_string(&group.into_inner()).expect("fingerprint canon serializes");
    wire_cursor::fingerprint(&canon)
}

impl Tool for CoreListMembersTool {
    const OPEN_WORLD: bool = false;
    const NAME: &'static str = protocol_tool::CORE_LIST_MEMBERS;
    const TITLE: &'static str = "List members";
    const DESCRIPTION: &'static str =
        "Members of a group, and how each belongs; needs administration of the group.";
    const EFFECT: Option<ToolEffect> = Some(ToolEffect::ReadOnly);
    /// Who belongs to a group governs who can reach its memory, so this key
    /// belongs to the owner alone, as the membership writes do.
    const AUDIENCE: ToolAudience = ToolAudience::Owner;
    type Args = ListMembersArgs;
    type Output = ListMembersOutput;

    fn call(
        ctx: ToolCtx,
        args: ListMembersArgs,
    ) -> BoxFuture<'static, Result<ListMembersOutput, ToolError>> {
        Box::pin(async move { list_members(ctx.engine().as_ref(), &ctx, args).await })
    }
}

impl Tool for CoreMembershipTool {
    const OPEN_WORLD: bool = false;
    const NAME: &'static str = protocol_tool::CORE_MEMBERSHIP;
    const TITLE: &'static str = "Memberships";
    /// Each action's line names the authority its call checks
    /// (`Engine::add_member`, `Engine::remove_member`).
    const DESCRIPTION: &'static str =
        "Add or remove a group member; each action names the authority it needs.";
    /// Membership governs who can reach the owner's memory at all, so every
    /// key of this tool belongs to the owner alone. Declared on the
    /// descriptor rather than hardcoded by name in each host that computes
    /// a non-owner tool surface.
    const AUDIENCE: ToolAudience = ToolAudience::Owner;
    const ACTION_ARG_SPECS: &'static [ActionArgSpec] = &[
        ActionArgSpec {
            action: "add_member",
            title: "Add a member",
            allowed_fields: &["group", "member", "relation"],
            required_fields: &["group", "member"],
            effect: ToolEffect::Disclose(Replay::NonIdempotent),
            audience: ToolAudience::Shared,
            need: OwnerNeed::Memory,
            answer: ToolAnswer::Value,
        },
        ActionArgSpec {
            action: "remove_member",
            title: "Remove a member",
            allowed_fields: &["group", "member"],
            required_fields: &["group", "member"],
            effect: ToolEffect::Destructive(Replay::NonIdempotent),
            audience: ToolAudience::Shared,
            need: OwnerNeed::Memory,
            answer: ToolAnswer::Value,
        },
    ];
    type Args = CoreMembershipArgs;
    type Output = CoreMembershipOutput;

    fn call(
        ctx: ToolCtx,
        args: CoreMembershipArgs,
    ) -> BoxFuture<'static, Result<CoreMembershipOutput, ToolError>> {
        Box::pin(async move { execute_membership(ctx.engine().as_ref(), &ctx, args).await })
    }
}

trait MembershipEngine: Sync {
    fn add_member<'a>(
        &'a self,
        authz: &'a AuthzContext,
        group: GroupId,
        member: OwnerId,
        relation: Relation,
    ) -> BoxFuture<'a, Result<(), ProtocolError>>;

    fn remove_member<'a>(
        &'a self,
        authz: &'a AuthzContext,
        group: GroupId,
        member: OwnerId,
    ) -> BoxFuture<'a, Result<(), ProtocolError>>;

    fn list_members<'a>(
        &'a self,
        authz: &'a AuthzContext,
        group: GroupId,
        limit: u32,
        after: Option<(OwnerId, Relation)>,
    ) -> BoxFuture<'a, Result<GroupMemberPage, ProtocolError>>;
}

impl MembershipEngine for crate::Engine {
    fn add_member<'a>(
        &'a self,
        authz: &'a AuthzContext,
        group: GroupId,
        member: OwnerId,
        relation: Relation,
    ) -> BoxFuture<'a, Result<(), ProtocolError>> {
        Box::pin(crate::Engine::add_member(
            self, authz, group, member, relation,
        ))
    }

    fn remove_member<'a>(
        &'a self,
        authz: &'a AuthzContext,
        group: GroupId,
        member: OwnerId,
    ) -> BoxFuture<'a, Result<(), ProtocolError>> {
        Box::pin(crate::Engine::remove_member(self, authz, group, member))
    }

    fn list_members<'a>(
        &'a self,
        authz: &'a AuthzContext,
        group: GroupId,
        limit: u32,
        after: Option<(OwnerId, Relation)>,
    ) -> BoxFuture<'a, Result<GroupMemberPage, ProtocolError>> {
        Box::pin(crate::Engine::list_members(
            self, authz, group, limit, after,
        ))
    }
}

async fn execute_membership(
    engine: &dyn MembershipEngine,
    ctx: &ToolCtx,
    args: CoreMembershipArgs,
) -> Result<CoreMembershipOutput, ToolError> {
    match args {
        CoreMembershipArgs::AddMember(args) => {
            let group = resolve_group(ctx, &args.group)?;
            let member = parse_owner_id(&args.member)?;
            engine
                .add_member(ctx.authz(), group, member, args.relation)
                .await?;
            Ok(CoreMembershipOutput::AddMember(MutationOutput { ok: true }))
        }
        CoreMembershipArgs::RemoveMember(args) => {
            let group = resolve_group(ctx, &args.group)?;
            let member = parse_owner_id(&args.member)?;
            engine.remove_member(ctx.authz(), group, member).await?;
            Ok(CoreMembershipOutput::RemoveMember(MutationOutput {
                ok: true,
            }))
        }
    }
}

async fn list_members(
    engine: &dyn MembershipEngine,
    ctx: &ToolCtx,
    args: ListMembersArgs,
) -> Result<ListMembersOutput, ToolError> {
    let group = resolve_group(ctx, &args.group)?;
    let limit = super::resolve_page_limit(args.limit)?;
    let fingerprint = member_fingerprint(group);
    let after = args
        .cursor
        .as_deref()
        .map(|raw| {
            let pos: MemberCursorPos = MEMBER_CURSOR.decode(&fingerprint, raw)?;
            Ok::<_, ToolError>((OwnerId::new(pos.member), pos.relation))
        })
        .transpose()?;
    let page = engine
        .list_members(ctx.authz(), group, limit, after)
        .await?;
    let next_cursor = (page.has_more && !page.members.is_empty()).then(|| {
        let (member, relation) = page.members.last().expect("non-empty page");
        MEMBER_CURSOR.encode(
            &fingerprint,
            &MemberCursorPos {
                member: member.into_inner(),
                relation: *relation,
            },
        )
    });
    let members = page
        .members
        .into_iter()
        .map(|(member, relation)| MemberOutput {
            member: member.into_inner().to_string(),
            relation,
        })
        .collect();
    Ok(ListMembersOutput {
        members,
        next_cursor,
        has_more: page.has_more,
    })
}

/// Parse a group-space key into a bare `GroupId`, structurally only.
///
/// Deliberately bypasses `resolve_space_owner`'s `can_access_owner`
/// pre-filter: that filter answers "which spaces can I currently author
/// into", which is the wrong question for membership administration. The
/// caller need not already be visible into the group to be told they lack
/// admin authority over it — `Engine::{add,remove,list}_member`'s
/// `authorize_write` gate is the sole, authoritative decision, and it must
/// surface as `Forbidden`, not an earlier `InvalidInput` that hides the
/// real reason behind an existence-style non-answer.
fn resolve_group(ctx: &ToolCtx, raw: &str) -> Result<GroupId, ToolError> {
    let owner = match MemorySpaceKey::parse(raw) {
        Some(MemorySpaceKey::Current) => ctx.owner(),
        Some(MemorySpaceKey::Owner(owner)) => owner,
        None => {
            return Err(ToolError::InvalidInput(format!(
                "unknown memory space: {raw}"
            )));
        }
    };
    // The caller's own id is its personal owner, never a group. Whether any
    // other id names a group is the registry's to say: a membership write
    // under a user's id is refused by the database.
    if owner == ctx.authz().subject().into() {
        return Err(ToolError::InvalidInput("not a group".into()));
    }
    Ok(owner.as_group())
}

fn parse_owner_id(raw: &str) -> Result<OwnerId, ToolError> {
    raw.parse::<uuid::Uuid>()
        .map(OwnerId::new)
        .map_err(|err| ToolError::InvalidInput(format!("member is not an owner uuid: {err}")))
}

fn default_relation() -> Relation {
    Relation::Viewer
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use crate::access::Role;
    use crate::catalog::core_tools::memory_spaces::MemorySpaceKey;
    use crate::catalog::validate_action_args;
    use crate::{AuthPath, AuthzContext, OwnerId, SpiiceRegistry, UserId};

    use super::*;

    #[derive(Default)]
    struct MockMembershipEngine {
        added: Mutex<Vec<(GroupId, OwnerId, Relation)>>,
        removed: Mutex<Vec<(GroupId, OwnerId)>>,
        members: Mutex<Vec<(OwnerId, Relation)>>,
    }

    impl MembershipEngine for MockMembershipEngine {
        fn add_member<'a>(
            &'a self,
            _authz: &'a AuthzContext,
            group: GroupId,
            member: OwnerId,
            relation: Relation,
        ) -> BoxFuture<'a, Result<(), ProtocolError>> {
            Box::pin(async move {
                self.added
                    .lock()
                    .expect("added lock")
                    .push((group, member, relation));
                Ok(())
            })
        }

        fn remove_member<'a>(
            &'a self,
            _authz: &'a AuthzContext,
            group: GroupId,
            member: OwnerId,
        ) -> BoxFuture<'a, Result<(), ProtocolError>> {
            Box::pin(async move {
                self.removed
                    .lock()
                    .expect("removed lock")
                    .push((group, member));
                Ok(())
            })
        }

        fn list_members<'a>(
            &'a self,
            _authz: &'a AuthzContext,
            _group: GroupId,
            limit: u32,
            after: Option<(OwnerId, Relation)>,
        ) -> BoxFuture<'a, Result<GroupMemberPage, ProtocolError>> {
            Box::pin(async move {
                let all = self.members.lock().expect("members lock").clone();
                let start = after.map_or(0, |pos| {
                    all.iter()
                        .position(|entry| *entry == pos)
                        .map_or(all.len(), |found| found + 1)
                });
                let rest = &all[start..];
                let page_len = rest.len().min(usize::try_from(limit).unwrap_or(usize::MAX));
                Ok(GroupMemberPage {
                    members: rest[..page_len].to_vec(),
                    has_more: rest.len() > page_len,
                })
            })
        }
    }

    fn ctx_with_principals(owner: OwnerId, accessible: Vec<OwnerId>) -> ToolCtx {
        let subject = owner.as_user();
        // Server-resolved: the caller manages (admin) every group it can
        // reach, plus its own personal owner.
        let group_roles = accessible
            .into_iter()
            .filter(|principal| *principal != OwnerId::from(subject))
            .map(|principal| (principal, Role::admin()));
        crate::test_fixtures::tool_ctx(
            owner,
            AuthzContext::for_subject_with_role(subject, group_roles, AuthPath::HostBearer),
            Arc::new(SpiiceRegistry::new().freeze_or_panic_for_tests()),
        )
    }

    #[test]
    fn the_read_is_its_own_tool() {
        assert_eq!(CoreListMembersTool::EFFECT, Some(ToolEffect::ReadOnly));
        assert!(
            !CoreMembershipTool::ACTION_ARG_SPECS
                .iter()
                .any(|spec| spec.action == "list_members" || spec.effect.is_read_only())
        );
    }

    #[test]
    fn unknown_action_is_invalid_input() {
        let err = validate_action_args(
            CoreMembershipTool::NAME,
            CoreMembershipTool::ACTION_ARG_SPECS,
            &serde_json::json!({"action": "bogus"}),
        )
        .expect_err("unknown action rejected");

        assert!(matches!(err, ToolError::InvalidInput(_)));
    }

    /// No alias: `list_members` is not an action of the write tool.
    #[test]
    fn list_members_is_not_a_membership_action() {
        let err = validate_action_args(
            CoreMembershipTool::NAME,
            CoreMembershipTool::ACTION_ARG_SPECS,
            &serde_json::json!({"action": "list_members", "group": "current"}),
        )
        .expect_err("list_members is its own tool");

        assert!(matches!(err, ToolError::InvalidInput(_)));
    }

    #[test]
    fn transfer_to_owner_action_is_invalid_input() {
        let err = validate_action_args(
            CoreMembershipTool::NAME,
            CoreMembershipTool::ACTION_ARG_SPECS,
            &serde_json::json!({"action": "transfer_to_owner", "entity": "00000000-0000-0000-0000-000000000001"}),
        )
        .expect_err("transfer_to_owner is a core_transfer action, not a membership action");

        assert!(matches!(err, ToolError::InvalidInput(_)));
    }

    #[tokio::test]
    async fn non_group_group_is_invalid_input() {
        let owner = OwnerId::from(UserId::new(uuid::Uuid::now_v7()));
        let ctx = ctx_with_principals(owner, vec![owner]);
        let member = OwnerId::from(UserId::new(uuid::Uuid::now_v7()));
        let engine = MockMembershipEngine::default();

        let err = execute_membership(
            &engine,
            &ctx,
            CoreMembershipArgs::AddMember(AddMemberArgs {
                group: "current".into(),
                member: member.into_inner().to_string(),
                relation: Relation::Viewer,
            }),
        )
        .await
        .expect_err("current user is not a group");

        assert!(matches!(err, ToolError::InvalidInput(message) if message == "not a group"));
    }

    #[test]
    fn bad_relation_is_invalid_input() {
        let err = "owner"
            .parse::<Relation>()
            .expect_err("bad relation rejected");
        assert!(err.to_string().contains("relation"));
    }

    #[test]
    fn relation_parse_is_case_insensitive() {
        for spelling in ["editor", "Editor", "EDITOR"] {
            assert_eq!(
                spelling.parse::<Relation>().expect("valid relation"),
                Relation::Editor
            );
        }
        // Folding case must not widen the accepted set.
        assert!("OWNER".parse::<Relation>().is_err());
    }

    #[test]
    fn omitted_relation_defaults_to_viewer() {
        let args: AddMemberArgs = serde_json::from_value(serde_json::json!({
            "group": "00000000-0000-0000-0000-000000000001",
            "member": "00000000-0000-0000-0000-000000000002"
        }))
        .expect("relation has a viewer default");
        assert_eq!(args.relation, Relation::Viewer);
    }

    /// Pages walk the whole membership exactly once via the opaque
    /// cursor, and the cursor fails closed against a different group.
    #[tokio::test]
    async fn list_members_pages_with_group_bound_cursor() {
        let owner = OwnerId::from(UserId::new(uuid::Uuid::now_v7()));
        let group = GroupId::new(uuid::Uuid::now_v7());
        let group_owner = OwnerId::from(group);
        let ctx = ctx_with_principals(owner, vec![group_owner]);
        let engine = MockMembershipEngine::default();
        let all: Vec<(OwnerId, Relation)> = (0..3)
            .map(|_| {
                (
                    OwnerId::from(UserId::new(uuid::Uuid::now_v7())),
                    Relation::Viewer,
                )
            })
            .collect();
        *engine.members.lock().expect("members lock") = all.clone();

        let group_key = MemorySpaceKey::owner(group_owner).to_wire();
        let first = list_members(
            &engine,
            &ctx,
            ListMembersArgs {
                group: group_key.clone(),
                limit: Some(2),
                cursor: None,
            },
        )
        .await
        .expect("first page");
        assert_eq!(first.members.len(), 2);
        assert!(first.has_more);
        let token = first.next_cursor.expect("cursor on truncated page");

        let second = list_members(
            &engine,
            &ctx,
            ListMembersArgs {
                group: group_key,
                limit: Some(2),
                cursor: Some(token.clone()),
            },
        )
        .await
        .expect("second page");
        assert_eq!(second.members.len(), 1);
        assert!(!second.has_more);
        assert!(second.next_cursor.is_none());

        let mut walked: Vec<String> = first
            .members
            .iter()
            .chain(second.members.iter())
            .map(|member| member.member.clone())
            .collect();
        walked.sort_unstable();
        let mut expected: Vec<String> = all
            .iter()
            .map(|(member, _)| member.into_inner().to_string())
            .collect();
        expected.sort_unstable();
        assert_eq!(walked, expected, "pages must cover every member once");

        // A cursor minted for one group must fail closed on another.
        let other_group = OwnerId::from(GroupId::new(uuid::Uuid::now_v7()));
        let ctx = ctx_with_principals(owner, vec![group_owner, other_group]);
        let err = list_members(
            &engine,
            &ctx,
            ListMembersArgs {
                group: MemorySpaceKey::owner(other_group).to_wire(),
                limit: Some(2),
                cursor: Some(token),
            },
        )
        .await
        .expect_err("foreign-group cursor must fail closed");
        assert!(matches!(
            err,
            ToolError::InvalidInput(message) if message.contains("cursor does not match")
        ));
    }
}
