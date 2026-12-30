//! Goal introspection reads backing `proxiima://goals`,
//! `proxiima://goal/{id}` and `proxiima://goal/{id}/versions`: list-by-state
//! with keyset pagination, a single-goal read and a series' versions. Goals
//! stay write-only through `core_goal`.

use std::collections::BTreeSet;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::GoalId;
use crate::OwnerId;
use crate::catalog::cursor as wire_cursor;
use crate::engine::row_reader::{RowReader, series_named};
use crate::verbs::goal_write::{GoalState, GoalStateParseError};
use crate::verbs::query::{
    EntityKind, GoalRow, QueryCursor, QueryPage, QueryRequest, SupersessionStatus,
};
use crate::{ToolCtx, ToolError};

/// The shared `{v, fp, c}` cursor envelope carries the Goal keyset in `c`.
/// The fingerprint binds the canonical state set and resolved space owner,
/// leaving out page length, which can vary for that filter set.
const GOAL_CURSOR: wire_cursor::FingerprintedCursor = wire_cursor::FingerprintedCursor {
    version: 2,
    source: "proxiima://goals page",
    rebind_hint: "repeat the state and space filters that produced it",
};

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ListGoalsArgs {
    /// Comma-separated Active, `InProgress` (or `in_progress`), Paused, Achieved or Abandoned
    /// (case-insensitive). Omit for all states. Empty members are refused.
    pub state: Option<String>,
    /// Optional space key from `core_memory_spaces` (`current` or owner UUID
    /// for a space where the caller holds a role). Omit to list all goals the
    /// caller can read, including guest-shared goals.
    pub space: Option<String>,
    /// Return the complete row for each head, including prompt text.
    #[serde(default)]
    pub include_text: bool,
    /// Max goals per page; values above 200 are clamped, 0 is rejected,
    /// default 50.
    pub limit: Option<u32>,
    /// Opaque pagination cursor from a previous response's `next_cursor`.
    /// `state` and `space` must stay unchanged between pages; `limit` may vary.
    pub cursor: Option<String>,
}

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct ListGoalsOutput {
    pub goals: GoalRows,
    /// How to recover fields left out of the compact listing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub omitted: Option<String>,
    pub next_cursor: Option<String>,
    pub has_more: bool,
}

/// A page of complete or compact Goal rows. Both variants serialize an empty
/// page as `[]`, so decoding it cannot recover the requested projection.
/// Treat an empty vector in either variant as an empty page.
#[derive(Debug, Serialize, Deserialize, JsonSchema)]
#[serde(untagged)]
pub enum GoalRows {
    Complete(Vec<GoalItem>),
    Compact(Vec<GoalSummary>),
}

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct GoalSummary {
    pub kind: EntityKind,
    /// Read the current head where the caller has the Goal resource.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub uri: Option<String>,
    /// Stable series handle, retained across head changes.
    pub handle: String,
    pub title: String,
    pub state: String,
}

impl GoalSummary {
    fn new(ctx: &ToolCtx, handle: uuid::Uuid, title: String, state: GoalState) -> Self {
        Self {
            kind: EntityKind::Goal,
            uri: readable_goal_uri(ctx, handle),
            handle: handle.to_string(),
            title,
            state: state.list_label().to_owned(),
        }
    }
}

pub(super) fn readable_goal_uri(ctx: &ToolCtx, id: uuid::Uuid) -> Option<String> {
    const GOAL: &crate::spiice::ResourceContract =
        crate::spiice::spiice0::resource(crate::protocol::resource::GOAL);
    ctx.may_read_resource(GOAL)
        .then(|| super::get_memory::goal_uri(id))
}

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct GoalItem {
    #[serde(flatten)]
    pub summary: GoalSummary,
    /// This version's Goal reference, as accepted by `core_goal`.
    pub goal: String,
    /// The space the goal lives in: `current` for the caller's own, otherwise
    /// the owner's `<uuid>` (for spaces where the caller holds a role, the key
    /// `core_memory_spaces` lists for it).
    pub space: String,
    pub by: uuid::Uuid,
    pub via: Option<uuid::Uuid>,
    /// The goal's prompt text as of this version; `null` when unknown (a
    /// version written before the text was stored, with no recorded
    /// declaration to recover it from).
    pub text: Option<String>,
    pub schema_id: String,
    /// When the goal was set: the time of its first version (RFC 3339).
    #[serde(with = "time::serde::rfc3339")]
    #[schemars(with = "String")]
    pub set_at: time::OffsetDateTime,
    /// When this version was written (RFC 3339); equal to `set_at` on the
    /// first version.
    #[serde(with = "time::serde::rfc3339")]
    #[schemars(with = "String")]
    pub changed_at: time::OffsetDateTime,
    /// Exact Goal versions this one depends on (`<uuid>`), as declared on its
    /// own row; a decomposed child names its parent's version here. Not
    /// `prerequisites`.
    pub dependencies: Vec<String>,
    /// The series this goal was split from by decompose, or null. A
    /// version in `dependencies` is not this series.
    // `Proxiima.Goals.parentRevision`.
    pub parent_handle: Option<String>,
    /// Goal series (`<uuid>` handles) this goal waits on before it starts,
    /// in declared order: those the caller can read. A later version keeps
    /// them until a modify replaces them. Read each with
    /// `proxiima://goal/{id}`.
    // `Proxiima.Goals.prerequisiteRevision`.
    pub prerequisites: Vec<String>,
    /// `Ready`, `Waiting` or `Blocked`: whether the prerequisites let the
    /// goal start now, from their current heads. Only Achieved satisfies one;
    /// an open one waits; an Abandoned or unreadable one blocks until a
    /// modify removes or replaces it. Apart from `state`.
    // `Proxiima.Goals.prerequisiteReadiness`.
    pub readiness: String,
    /// The Achieved goal's series (`<uuid>` handle) this goal follows up,
    /// named when it was set and kept on every version; `null` when it
    /// follows none or you cannot read that series. Read it with
    /// `proxiima://goal/{id}`; it waits on nothing and grants nothing.
    // `Proxiima.Goals.relationShown`.
    pub follows: Option<String>,
    /// What the write of this version did: its `kind`, with a pause's
    /// `pending` and `reason` and an achieve's or abandon's `note`.
    /// `unrecorded` for a version written before versions stored it. A note
    /// is not evidence.
    // `Proxiima.Goals.changeRecord`.
    pub change: crate::GoalRevisionChange,
    /// Whether you may mark this exact version (`goal`) achieved now: it is
    /// the current head, Active or `InProgress`, every child is closed and
    /// you hold the authority. `false` gives no reason. The write checks
    /// again; another version needs its own answer.
    // `Proxiima.Goals.completionOffered`.
    pub may_mark_achieved: bool,
    /// The evidence in force at this version (`<uuid>`): the series'
    /// declarations replayed up to it, so a pause or a modify that omits
    /// evidence keeps it. One may be held by another store. Read each with
    /// `proxiima://memory/{id}` (`?version=head` for the newest version the
    /// caller may read).
    // `Causa.replayEvidence`.
    pub evidence: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub historical_assignment: Option<String>,
    pub motivated_by: Vec<String>,
}

/// What a goal's own row does not hold: the series it was decomposed into
/// (`parent_handle`, not `dependencies`), the series bound to it with
/// `core_goal bind_work`, and the goals that wait on it. A goal that only
/// depends on another is not its child.
/// Each list holds what the caller's ordinary Goal and memory reads return.
#[derive(Debug, Default, Serialize, Deserialize, JsonSchema)]
pub struct GoalStructure {
    /// Child goals, as `decompose` made them, that the caller can read.
    pub children: Vec<GoalLinkItem>,
    /// Work series bound to the goal with `bind_work` that have a live version
    /// the caller can read.
    pub work: Vec<GoalLinkItem>,
    /// Goals whose current version names this goal in `prerequisites`, that
    /// the caller can read: the reverse of `prerequisites`.
    pub dependents: Vec<GoalLinkItem>,
    /// Goals that follow this one up, that the caller can read: the reverse
    /// of `follows`.
    pub follow_ups: Vec<GoalLinkItem>,
}

/// One linked series: its handle (`<uuid>`) and its head (`<uuid>`), the
/// newest version of the series the caller can read. Read the head with
/// `proxiima://memory/{id}` for work and `proxiima://goal/{id}` for a child.
#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct GoalLinkItem {
    pub kind: EntityKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub uri: Option<String>,
    pub handle: String,
    pub head: String,
}

impl GoalStructure {
    fn project(ctx: &ToolCtx, links: crate::verbs::query::GoalLinks) -> Self {
        let items = |links: Vec<crate::verbs::query::GoalLink>| {
            links
                .into_iter()
                .map(|link| GoalLinkItem {
                    kind: link.kind,
                    uri: match link.kind {
                        EntityKind::Goal => readable_goal_uri(ctx, link.handle),
                        EntityKind::Fact | EntityKind::Abstraction | EntityKind::Perspective => {
                            super::get_memory::memory_uri(ctx, link.head)
                        }
                    },
                    handle: link.handle.to_string(),
                    head: link.head.to_string(),
                })
                .collect()
        };
        Self {
            children: items(links.children),
            work: items(links.work),
            dependents: items(links.dependents),
            follow_ups: items(links.follow_ups),
        }
    }
}

/// The single-goal read: the goal's row and its structure.
#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct GoalRead {
    #[serde(flatten)]
    pub goal: GoalItem,
    /// What it asked for before its title or text was changed, and the resource
    /// that reads all its versions. Absent where its words never changed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub earlier: Option<super::recall::Earlier>,
    #[serde(flatten)]
    pub structure: GoalStructure,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GoalVersionsArgs {
    /// The Goal series `handle` or any version UUID of it.
    pub goal: String,
    /// Max versions per page; values above 200 are clamped, 0 is rejected,
    /// default 50.
    pub limit: Option<u32>,
    /// Opaque pagination cursor from a previous response's `next_cursor`
    /// for the same series; `limit` may vary.
    pub cursor: Option<String>,
}

/// A Goal series' versions the caller can read, newest first.
#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct GoalVersionsOutput {
    /// The series handle (`<uuid>`) the `goal` argument named.
    pub handle: String,
    pub versions: Vec<GoalVersionItem>,
    pub next_cursor: Option<String>,
    pub has_more: bool,
}

/// One version of a series, read as at that version: its `evidence` is the
/// replay of the series up to it.
#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct GoalVersionItem {
    #[serde(flatten)]
    pub goal: GoalItem,
    /// The `evidence` handles in the same order, each with the version of
    /// this series that put it in force. A version that cites a handle
    /// already in force, as an achieve may, leaves its earlier
    /// `declared_by`, so an entry whose `declared_by` is this item's `goal`
    /// entered force at this version.
    // `Causa.replayEvidence`.
    pub evidence_declared: Vec<DeclaredEvidenceItem>,
}

/// One handle of the evidence in force and the version that put it in force.
#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct DeclaredEvidenceItem {
    /// The memory version (`<uuid>`), a pointer read with
    /// `proxiima://memory/{id}`.
    pub memory: String,
    /// The Goal version (`<uuid>`) that put it in force.
    pub declared_by: String,
}

/// The `/versions` cursor envelope: the fingerprint binds the series, so a
/// cursor from one series cannot page another.
const GOAL_VERSIONS_CURSOR: wire_cursor::FingerprintedCursor = wire_cursor::FingerprintedCursor {
    version: crate::ledger!(Proxiima.Query.cursorVersion),
    source: "proxiima://goal/{id}/versions page",
    rebind_hint: "repeat the Goal that produced it",
};

/// Keyset resume point inside the `/versions` cursor: the last version read.
#[derive(Debug, Serialize, Deserialize)]
struct GoalVersionCursorPos {
    goal_id: uuid::Uuid,
}

/// Keyset resume point carried inside the opaque goal cursor.
#[derive(Debug, Serialize, Deserialize)]
struct GoalCursorPos {
    handle: uuid::Uuid,
    goal_id: uuid::Uuid,
}

fn goal_fingerprint(states: &BTreeSet<GoalState>, target_owner: Option<OwnerId>) -> String {
    let canon_states = states
        .iter()
        .map(|state| state.list_label())
        .collect::<Vec<_>>();
    // Omit the owner from the canonical form when unfiltered so cursors from
    // `proxiima://goals` without `space` keep the exact legacy fingerprint.
    let canon = match target_owner {
        None => serde_json::to_string(&canon_states),
        Some(owner) => serde_json::to_string(&(canon_states, owner.into_inner())),
    }
    .expect("fingerprint canon serializes");
    wire_cursor::fingerprint(&canon)
}

/// # Errors
///
/// Returns invalid state/space/cursor arguments, authorization, or storage
/// failures.
pub async fn list_goals(ctx: ToolCtx, args: ListGoalsArgs) -> Result<ListGoalsOutput, ToolError> {
    let states = parse_goal_states(args.state.as_deref())?;
    let target_owner = match args.space.as_deref() {
        Some(raw) => Some(
            super::memory_spaces::resolve_space_owner(
                &ctx,
                Some(raw),
                super::memory_spaces::SpaceDefault::Current,
            )?
            .owner,
        ),
        None => None,
    };
    let after = args
        .cursor
        .as_deref()
        .map(|raw| decode_goal_cursor(raw, &states, target_owner))
        .transpose()?;
    let limit = super::resolve_page_limit(args.limit)?;

    let mut reader = ctx.engine().row_reader(ctx.authz()).await?;
    if let Some(owner) = target_owner {
        reader = reader.of_owner(owner)?;
    }
    let mut req = QueryRequest::readable();
    req.entity_kind = Some(EntityKind::Goal);
    req.goal_states = states.clone();
    req.limit = limit;
    req.page = QueryPage { after };
    req.include_payloads = false;
    req.supersession = SupersessionStatus::HeadsOnly;
    // Only a complete row says whether the caller may close its Goal.
    let response = if args.include_text {
        reader.query(&req).await?
    } else {
        reader.goals(&req).await?
    };

    let goals = project_goals(&ctx, response.goals, args.include_text);
    let next_cursor = response.next_cursor.and_then(|cursor| match cursor {
        QueryCursor::Goal { handle, goal_id } => Some(encode_goal_cursor(
            handle,
            goal_id.into_inner(),
            &states,
            target_owner,
        )),
        QueryCursor::Memory { .. } => None,
    });
    let has_more = next_cursor.is_some();
    Ok(ListGoalsOutput {
        omitted: matches!(&goals, GoalRows::Compact(rows) if !rows.is_empty()).then(|| {
            "Prompt text, version, space, evidence and other details omitted. Repeat this page with include_text=true for complete rows.".to_owned()
        }),
        goals,
        next_cursor,
        has_more,
    })
}

/// Read a Goal series' current head. `raw` names the series or any of its
/// readable versions. Both Goal resources return the series as `handle`.
/// Goal write results return it as `goal_handle` and the version as `handle`.
/// Listed `dependencies` and Fact Goal references carry version ids;
/// `prerequisites` carry series handles. `children`, `work` and `dependents`
/// name the series linked by `parent_handle`, by `bind_work` and by a
/// prerequisite, each with its readable head.
///
/// # Errors
///
/// Returns malformed/unknown goal references, authorization, or storage
/// failures.
pub async fn get_goal(ctx: ToolCtx, raw: &str) -> Result<GoalRead, ToolError> {
    let named = ctx.resolve_goal(raw)?;
    let reader = ctx.engine().row_reader(ctx.authz()).await?;
    let (row, structure) = head_of(&ctx, &reader, named).await?;
    let before = reader.earlier_goal_words(&[row.id]).await?;
    let before = before.get(&row.id);
    Ok(GoalRead {
        earlier: before.map(|words| super::recall::Earlier::of_goal(&ctx, &row, words)),
        goal: project_goal(&ctx, row),
        structure,
    })
}

/// The current version of the series `named` belongs to, and what it is linked
/// with.
pub(super) async fn head_of(
    ctx: &ToolCtx,
    reader: &RowReader<'_>,
    named: GoalId,
) -> Result<(GoalRow, GoalStructure), ToolError> {
    let id = named.into_inner();
    let handle = series_named(&reader.goal_series(&[named]).await?, named).into_inner();
    let mut req = QueryRequest::readable();
    req.entity_kind = Some(EntityKind::Goal);
    req.goal_handles = vec![handle];
    req.limit = 1;
    req.include_payloads = false;
    let response = reader.query(&req).await?;
    let row = response
        .goals
        .into_iter()
        .next()
        .ok_or_else(|| ToolError::NotFound(format!("goal {id} not found")))?;
    let links = reader.goal_links(row.handle).await?;
    Ok((row, GoalStructure::project(ctx, links)))
}

/// Read a Goal series' versions, newest first, each as at that version.
/// `goal` names the series or any of its readable versions. Admission is
/// the Goal read's: a version the caller cannot read is not listed, and a
/// series with none is `not_found`, as `proxiima://goal/{id}` answers.
///
/// # Errors
///
/// Returns malformed/unknown goal references, a cursor from another series,
/// authorization, or storage failures.
pub async fn goal_versions(
    ctx: ToolCtx,
    args: GoalVersionsArgs,
) -> Result<GoalVersionsOutput, ToolError> {
    let named = ctx.resolve_goal(&args.goal)?;
    let limit = super::resolve_page_limit(args.limit)?;
    let reader = ctx.engine().row_reader(ctx.authz()).await?;
    let handle = series_named(&reader.goal_series(&[named]).await?, named).into_inner();
    let after = args
        .cursor
        .as_deref()
        .map(|raw| decode_versions_cursor(raw, handle))
        .transpose()?;
    let first_page = after.is_none();
    let mut req = QueryRequest::readable();
    req.entity_kind = Some(EntityKind::Goal);
    req.goal_handles = vec![handle];
    req.supersession = SupersessionStatus::IncludeSuperseded;
    req.limit = limit;
    req.page = QueryPage { after };
    req.include_payloads = false;
    // `Proxiima.Query.goalPageKeys`: one series, so its versions by `t`.
    let response = reader.query(&req).await?;
    if first_page && response.goals.is_empty() {
        return Err(ToolError::NotFound(format!("goal {} not found", args.goal)));
    }
    let next_cursor = response.next_cursor.and_then(|cursor| match cursor {
        QueryCursor::Goal { goal_id, .. } => Some(encode_versions_cursor(handle, goal_id)),
        QueryCursor::Memory { .. } => None,
    });
    let versions = response
        .goals
        .into_iter()
        .map(|row| {
            let evidence_declared = row
                .evidence
                .iter()
                .map(|evidence| DeclaredEvidenceItem {
                    memory: evidence.memory.into_inner().to_string(),
                    declared_by: evidence.declared_by.into_inner().to_string(),
                })
                .collect();
            GoalVersionItem {
                goal: project_goal(&ctx, row),
                evidence_declared,
            }
        })
        .collect();
    Ok(GoalVersionsOutput {
        handle: handle.to_string(),
        versions,
        has_more: next_cursor.is_some(),
        next_cursor,
    })
}

fn versions_fingerprint(handle: uuid::Uuid) -> String {
    wire_cursor::fingerprint(&handle.to_string())
}

fn encode_versions_cursor(handle: uuid::Uuid, goal_id: GoalId) -> String {
    GOAL_VERSIONS_CURSOR.encode(
        &versions_fingerprint(handle),
        &GoalVersionCursorPos {
            goal_id: goal_id.into_inner(),
        },
    )
}

fn decode_versions_cursor(raw: &str, handle: uuid::Uuid) -> Result<QueryCursor, ToolError> {
    let pos: GoalVersionCursorPos =
        GOAL_VERSIONS_CURSOR.decode(&versions_fingerprint(handle), raw)?;
    Ok(QueryCursor::Goal {
        handle,
        goal_id: GoalId::new(pos.goal_id),
    })
}

// `Proxiima.Goals.fullListRows`. Select only the projection, after admission and paging.
fn project_goals(ctx: &ToolCtx, rows: Vec<GoalRow>, include_text: bool) -> GoalRows {
    if include_text {
        GoalRows::Complete(rows.into_iter().map(|row| project_goal(ctx, row)).collect())
    } else {
        GoalRows::Compact(
            rows.into_iter()
                .map(|row| GoalSummary::new(ctx, row.handle, row.title, row.state))
                .collect(),
        )
    }
}

fn project_goal(ctx: &ToolCtx, row: GoalRow) -> GoalItem {
    GoalItem {
        goal: row.id.into_inner().to_string(),
        summary: GoalSummary::new(ctx, row.handle, row.title, row.state),
        space: super::memory_spaces::space_key_for_owner(ctx, row.owner),
        by: row.writer.by,
        via: row.writer.via,
        text: row.text,
        schema_id: row.schema_id.as_str().to_string(),
        set_at: row.set_at,
        changed_at: row.changed_at,
        dependencies: row
            .dependency_goal_ids
            .into_iter()
            .map(|id| id.into_inner().to_string())
            .collect(),
        parent_handle: row.parent_handle.map(|id| id.to_string()),
        prerequisites: row
            .prerequisites
            .into_iter()
            .map(|handle| handle.into_inner().to_string())
            .collect(),
        readiness: row.readiness.label().to_string(),
        follows: row.follows.map(|handle| handle.into_inner().to_string()),
        change: row.change,
        may_mark_achieved: row.completion.may_mark_achieved(),
        evidence: row
            .evidence
            .into_iter()
            .map(|evidence| evidence.memory.into_inner().to_string())
            .collect(),
        motivated_by: row
            .motivated_by
            .into_iter()
            .map(|id| id.into_inner().to_string())
            .collect(),
        historical_assignment: row
            .historical_assignment
            .map(|id| id.into_inner().to_string()),
    }
}

// `Proxiima.Goals.stateFilter`.
fn parse_goal_states(raw: Option<&str>) -> Result<BTreeSet<GoalState>, ToolError> {
    let Some(raw) = raw else {
        return Ok(BTreeSet::new());
    };
    let mut states = BTreeSet::new();
    for member in raw.split(',') {
        let member = member.trim();
        if member.is_empty() {
            return Err(ToolError::InvalidInput(
                "state must not contain empty members".into(),
            ));
        }
        let state = member
            .parse()
            .map_err(|err: GoalStateParseError| ToolError::InvalidInput(err.to_string()))?;
        states.insert(state);
    }
    Ok(states)
}

fn encode_goal_cursor(
    handle: uuid::Uuid,
    goal_id: uuid::Uuid,
    states: &BTreeSet<GoalState>,
    target_owner: Option<OwnerId>,
) -> String {
    GOAL_CURSOR.encode(
        &goal_fingerprint(states, target_owner),
        &GoalCursorPos { handle, goal_id },
    )
}

fn decode_goal_cursor(
    raw: &str,
    states: &BTreeSet<GoalState>,
    target_owner: Option<OwnerId>,
) -> Result<QueryCursor, ToolError> {
    let pos: GoalCursorPos = GOAL_CURSOR.decode(&goal_fingerprint(states, target_owner), raw)?;
    Ok(QueryCursor::Goal {
        handle: pos.handle,
        goal_id: GoalId::new(pos.goal_id),
    })
}

#[cfg(test)]
mod tests {
    use super::{decode_goal_cursor, encode_goal_cursor, parse_goal_states, wire_cursor};
    use crate::ToolError;
    use crate::verbs::query::QueryCursor;
    use std::collections::BTreeSet;

    fn ctx() -> crate::ToolCtx {
        super::super::memory_spaces::test_ctx::ctx_for(
            crate::UserId::new(uuid::Uuid::from_u128(9)),
            Vec::new(),
        )
    }

    fn stored_goal() -> super::GoalRow {
        crate::verbs::query::GoalRow {
            handle: crate::new_memory_uuid(0),
            id: crate::GoalId::new(crate::new_memory_uuid(0)),
            schema_id: crate::SchemaId::new("core/goal-v1".into()),
            owner: crate::OwnerId::new(uuid::Uuid::from_u128(4)),
            writer: crate::WriterAttribution {
                by: uuid::Uuid::from_u128(1),
                via: None,
            },
            title: "stored goal".into(),
            text: Some("stored prompt".into()),
            state: super::GoalState::Active,
            dependency_goal_ids: Vec::new(),
            historical_assignment: None,
            motivated_by: Vec::new(),
            evidence: Vec::new(),
            parent_handle: None,
            prerequisites: Vec::new(),
            readiness: crate::GoalReadiness::Ready,
            follows: None,
            change: crate::GoalRevisionChange::Unrecorded,
            completion: crate::GoalCompletion::undecided(),
            set_at: time::OffsetDateTime::UNIX_EPOCH,
            changed_at: time::OffsetDateTime::UNIX_EPOCH,
        }
    }

    #[test]
    fn list_projection_replays_goal_text_requests() {
        let row = stored_goal();
        let vectors: serde_json::Value =
            serde_json::from_str(include_str!("../../../tests/ledger_vectors.json")).unwrap();
        for case in vectors["Proxiima.Goals.fullListRows"]
            .as_array()
            .expect("list decisions")
        {
            let input = match case["in"][0].as_str().unwrap() {
                "omitted" => serde_json::json!({}),
                "withoutText" => serde_json::json!({"include_text": false}),
                "withText" => serde_json::json!({"include_text": true}),
                other => panic!("unknown list request {other}"),
            };
            let args: super::ListGoalsArgs = serde_json::from_value(input).unwrap();
            let answer = serde_json::to_value(super::project_goals(
                &ctx(),
                vec![row.clone()],
                args.include_text,
            ))
            .unwrap();
            assert_eq!(
                answer[0].get("text").is_some(),
                case["out"].as_bool().unwrap(),
                "{case}"
            );
        }
    }

    #[test]
    fn goal_reads_keep_each_versions_recorded_writer() {
        let handle = crate::new_memory_uuid(0);
        let writers = [
            crate::WriterAttribution {
                by: uuid::Uuid::from_u128(1),
                via: Some(uuid::Uuid::from_u128(2)),
            },
            crate::WriterAttribution {
                by: uuid::Uuid::from_u128(3),
                via: None,
            },
        ];
        let rows: Vec<_> = writers
            .into_iter()
            .map(|writer| super::GoalRow {
                handle,
                writer,
                ..stored_goal()
            })
            .collect();
        let single = serde_json::to_value(super::project_goal(&ctx(), rows[0].clone()))
            .expect("single goal output");
        let goals = super::project_goals(&ctx(), rows, true);
        let list = serde_json::to_value(super::ListGoalsOutput {
            goals,
            omitted: None,
            next_cursor: None,
            has_more: false,
        })
        .expect("goal list output");
        let reads = list["goals"].as_array().expect("goal versions");
        assert_eq!(reads.len(), writers.len());
        assert_eq!(single, reads[0]);
        for (read, writer) in reads.iter().zip(writers) {
            assert_eq!(read["by"], serde_json::json!(writer.by));
            assert_eq!(read.get("via"), Some(&serde_json::json!(writer.via)));
        }
    }

    #[test]
    fn a_goal_read_carries_its_structure_beside_its_row() {
        let link = |kind, handle, head| crate::verbs::query::GoalLink {
            kind,
            handle: uuid::Uuid::from_u128(handle),
            head: uuid::Uuid::from_u128(head),
        };
        let read = super::GoalRead {
            earlier: None,
            goal: super::project_goal(
                &ctx(),
                super::GoalRow {
                    text: None,
                    ..stored_goal()
                },
            ),
            structure: super::GoalStructure::project(
                &ctx(),
                crate::verbs::query::GoalLinks {
                    children: vec![link(crate::EntityKind::Goal, 5, 7)],
                    work: vec![link(crate::EntityKind::Fact, 6, 8)],
                    dependents: vec![link(crate::EntityKind::Goal, 9, 10)],
                    follow_ups: vec![link(crate::EntityKind::Goal, 11, 12)],
                },
            ),
        };
        let wire = serde_json::to_value(&read).expect("goal read output");
        assert_eq!(wire["title"], "stored goal");
        let entry = |kind: &str, handle, head| {
            let uri = if kind == "Goal" {
                format!("proxiima://goal/{}", uuid::Uuid::from_u128(handle))
            } else {
                format!("proxiima://memory/{}", uuid::Uuid::from_u128(head))
            };
            serde_json::json!([{
                "kind": kind, "uri": uri,
                "handle": uuid::Uuid::from_u128(handle).to_string(),
                "head": uuid::Uuid::from_u128(head).to_string(),
            }])
        };
        assert_eq!(wire["children"], entry("Goal", 5, 7));
        assert_eq!(wire["work"], entry("Fact", 6, 8));
        assert_eq!(wire["dependents"], entry("Goal", 9, 10));
        assert_eq!(wire["follow_ups"], entry("Goal", 11, 12));
        assert_eq!(wire["prerequisites"], serde_json::json!([]));
        assert_eq!(wire["readiness"], "Ready");
        assert_eq!(wire["follows"], serde_json::Value::Null);
        // A version stored before versions recorded their change says so.
        assert_eq!(wire["change"], serde_json::json!({ "kind": "unrecorded" }));
        // An answer nobody decided offers nothing.
        assert_eq!(wire["may_mark_achieved"], false);
    }

    #[test]
    fn goal_cursor_round_trips_and_binds_to_state_and_space() {
        let goal_id = uuid::Uuid::now_v7();
        let handle = uuid::Uuid::now_v7();
        let owner_a = crate::OwnerId::new(uuid::Uuid::now_v7());
        let owner_b = crate::OwnerId::new(uuid::Uuid::now_v7());
        let states = parse_goal_states(Some("paused, active,ACTIVE ")).unwrap();
        let token = encode_goal_cursor(handle, goal_id, &states, Some(owner_a));
        let reordered = parse_goal_states(Some("ACTIVE,PAUSED")).unwrap();
        assert_eq!(
            token,
            encode_goal_cursor(handle, goal_id, &reordered, Some(owner_a))
        );
        match decode_goal_cursor(&token, &states, Some(owner_a)).unwrap() {
            QueryCursor::Goal {
                handle: decoded_handle,
                goal_id: decoded_id,
            } => {
                assert_eq!(decoded_handle, handle);
                assert_eq!(decoded_id.into_inner(), goal_id);
            }
            other @ QueryCursor::Memory { .. } => panic!("expected goal cursor, got {other:?}"),
        }

        // Replay under a different (or missing) state or space filter fails closed.
        assert!(matches!(
            decode_goal_cursor(
                &token,
                &parse_goal_states(Some("Paused")).unwrap(),
                Some(owner_a)
            ),
            Err(ToolError::InvalidInput(message)) if message.contains("does not match")
        ));
        assert!(decode_goal_cursor(&token, &BTreeSet::new(), Some(owner_a)).is_err());
        assert!(matches!(
            decode_goal_cursor(&token, &states, None),
            Err(ToolError::InvalidInput(message)) if message.contains("does not match")
        ));
        assert!(matches!(
            decode_goal_cursor(&token, &states, Some(owner_b)),
            Err(ToolError::InvalidInput(message)) if message.contains("does not match")
        ));
        assert!(matches!(
            decode_goal_cursor("garbage!!", &states, Some(owner_a)),
            Err(ToolError::InvalidInput(message)) if message.contains("malformed cursor")
        ));
        let old = wire_cursor::FingerprintedCursor {
            version: crate::ledger!(Proxiima.Query.cursorVersion),
            source: "proxiima://goals page",
            rebind_hint: "repeat the state and space filters that produced it",
        }
        .encode(
            &super::goal_fingerprint(&states, Some(owner_a)),
            &super::GoalCursorPos { handle, goal_id },
        );
        assert!(matches!(
            decode_goal_cursor(&old, &states, Some(owner_a)),
            Err(ToolError::InvalidInput(message)) if message.contains("malformed cursor")
        ));

        // Unfiltered cursors keep the bare state-set fingerprint so existing
        // `proxiima://goals` cursors without `space` stay valid.
        let legacy_fp = wire_cursor::fingerprint(
            &serde_json::to_string(&["Active", "Paused"]).expect("legacy canon"),
        );
        assert_eq!(super::goal_fingerprint(&states, None), legacy_fp);
    }

    #[test]
    fn list_goals_args_refuse_unknown_fields() {
        let parsed: super::ListGoalsArgs = serde_json::from_value(serde_json::json!({
            "state": "Active",
            "space": "current",
            "limit": 10,
            "cursor": "abc"
        }))
        .expect("known fields deserialize");
        assert_eq!(parsed.state.as_deref(), Some("Active"));
        assert_eq!(parsed.space.as_deref(), Some("current"));
        assert_eq!(parsed.limit, Some(10));
        assert_eq!(parsed.cursor.as_deref(), Some("abc"));

        assert!(
            serde_json::from_value::<super::ListGoalsArgs>(serde_json::json!({
                "spaces": "current"
            }))
            .is_err()
        );
    }

    #[test]
    fn goal_state_parse_is_case_insensitive_and_closed() {
        assert_eq!(
            parse_goal_states(Some("ACTIVE, paused,active"))
                .unwrap()
                .len(),
            2
        );
        assert!(parse_goal_states(Some("paused")).is_ok());
        assert!(matches!(
            parse_goal_states(Some("Superseded")),
            Err(ToolError::InvalidInput(message)) if message.contains("must be one of")
        ));
        assert!(parse_goal_states(Some(",active")).is_err());
        for raw in ["", " ", "Active,", "Active,,Paused"] {
            assert!(parse_goal_states(Some(raw)).is_err(), "{raw:?}");
        }
    }
}
