//! Goal introspection reads backing `proxiima://goals` and
//! `proxiima://goal/{id}`: list-by-state with keyset pagination and a
//! single-goal read. Goals stay write-only through `core_goal`.

use std::collections::BTreeSet;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::GoalId;
use crate::catalog::cursor as wire_cursor;
use crate::verbs::goal_write::{GoalState, GoalStateParseError};
use crate::verbs::query::{EntityKind, QueryCursor, QueryPage, QueryRequest, SupersessionStatus};
use crate::{ToolCtx, ToolError};

/// The shared `{v, fp, c}` cursor envelope carries the Goal keyset in `c`.
/// The fingerprint binds the canonical state set and leaves out page length,
/// which can vary for that set.
const GOAL_CURSOR: wire_cursor::FingerprintedCursor = wire_cursor::FingerprintedCursor {
    version: 2,
    source: "proxiima://goals page",
    rebind_hint: "repeat the state filter that produced it",
};

#[derive(Debug, Deserialize)]
pub struct ListGoalsArgs {
    /// Comma-separated Active, Paused, Achieved or Abandoned (case-insensitive).
    /// Omit for all states. Empty members are refused.
    pub state: Option<String>,
    /// Max goals per page; values above 200 are clamped, 0 is rejected,
    /// default 50.
    pub limit: Option<u32>,
    /// Opaque pagination cursor from a previous response's `next_cursor`.
    pub cursor: Option<String>,
}

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct ListGoalsOutput {
    pub goals: Vec<GoalItem>,
    pub next_cursor: Option<String>,
    pub has_more: bool,
}

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct GoalItem {
    /// Goal reference (`<uuid>`), as accepted by `core_goal`.
    pub goal: String,
    /// Stable series handle (`<uuid>`). `goal` is this version's `t` and is
    /// retained for write references.
    pub handle: String,
    /// The space the goal lives in: `current` for the caller's own, otherwise
    /// the owner's `<uuid>`; the key `core_memory_spaces` lists for it.
    pub space: String,
    pub by: uuid::Uuid,
    pub via: Option<uuid::Uuid>,
    pub title: String,
    /// The goal's prompt text as of this version; `null` when unknown (a
    /// version written before the text was stored, with no recorded
    /// declaration to recover it from).
    pub text: Option<String>,
    pub state: String,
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
    /// Goals this one depends on (`<uuid>`), as declared on its own row.
    pub dependencies: Vec<String>,
    /// The series this goal was split from by decompose, or null. A
    /// prerequisite in `dependencies` is not this series.
    // `Proxiima.Goals.parentRevision`.
    pub parent_handle: Option<String>,
    /// Memories this goal names as evidence (`<uuid>`), as declared on its own
    /// row; one may be held by another store. Read each with
    /// `proxiima://memory/{id}` (`?version=head` for the newest version the
    /// caller may read).
    pub evidence: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub historical_assignment: Option<String>,
    pub motivated_by: Vec<String>,
}

/// What a goal's own row does not hold: the series it was decomposed into
/// (`parent_handle`, not `dependencies`) and the series bound to it with
/// `core_goal bind_work`. A goal that only depends on another is not its child.
/// Each list holds what the caller's ordinary Goal and memory reads return.
#[derive(Debug, Default, Serialize, Deserialize, JsonSchema)]
pub struct GoalStructure {
    /// Child goals, as `decompose` made them, that the caller can read.
    pub children: Vec<GoalLinkItem>,
    /// Work series bound to the goal with `bind_work` that have a live version
    /// the caller can read.
    pub work: Vec<GoalLinkItem>,
}

/// One linked series: its handle (`<uuid>`) and its head (`<uuid>`), the
/// newest version of the series the caller can read. Read the head with
/// `proxiima://memory/{id}` for work and `proxiima://goal/{id}` for a child.
#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct GoalLinkItem {
    pub handle: String,
    pub head: String,
}

impl From<crate::verbs::query::GoalLinks> for GoalStructure {
    fn from(links: crate::verbs::query::GoalLinks) -> Self {
        let items = |links: Vec<crate::verbs::query::GoalLink>| {
            links
                .into_iter()
                .map(|link| GoalLinkItem {
                    handle: link.handle.to_string(),
                    head: link.head.to_string(),
                })
                .collect()
        };
        Self {
            children: items(links.children),
            work: items(links.work),
        }
    }
}

/// The single-goal read: the goal's row and its structure.
#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct GoalRead {
    #[serde(flatten)]
    pub goal: GoalItem,
    #[serde(flatten)]
    pub structure: GoalStructure,
}

/// Keyset resume point carried inside the opaque goal cursor.
#[derive(Debug, Serialize, Deserialize)]
struct GoalCursorPos {
    handle: uuid::Uuid,
    goal_id: uuid::Uuid,
}

fn goal_fingerprint(states: &BTreeSet<GoalState>) -> String {
    let canon = states
        .iter()
        .map(|state| state.list_label())
        .collect::<Vec<_>>();
    let canon = serde_json::to_string(&canon).expect("fingerprint canon serializes");
    wire_cursor::fingerprint(&canon)
}

/// # Errors
///
/// Returns invalid state/cursor arguments, authorization, or storage
/// failures.
pub async fn list_goals(ctx: ToolCtx, args: ListGoalsArgs) -> Result<ListGoalsOutput, ToolError> {
    let states = parse_goal_states(args.state.as_deref())?;
    let after = args
        .cursor
        .as_deref()
        .map(|raw| decode_goal_cursor(raw, &states))
        .transpose()?;
    let limit = super::resolve_page_limit(args.limit)?;

    let engine = ctx.engine();
    let mut req = QueryRequest::readable();
    req.entity_kind = Some(EntityKind::Goal);
    req.goal_states = states.clone();
    req.limit = limit;
    req.page = QueryPage { after };
    req.include_payloads = false;
    req.supersession = SupersessionStatus::HeadsOnly;
    let response = engine.query(ctx.authz(), &req).await?;

    let goals = project_goals(&ctx, response.goals);
    let next_cursor = response.next_cursor.and_then(|cursor| match cursor {
        QueryCursor::Goal { handle, goal_id } => {
            Some(encode_goal_cursor(handle, goal_id.into_inner(), &states))
        }
        QueryCursor::Memory { .. } => None,
    });
    let has_more = next_cursor.is_some();
    Ok(ListGoalsOutput {
        goals,
        next_cursor,
        has_more,
    })
}

/// Read a Goal series' current head. `raw` names the series or any of its
/// readable versions. Both Goal resources return the series as `handle`.
/// Goal write results return it as `goal_handle` and the version as `handle`.
/// Listed `dependencies` and Fact Goal references carry version ids.
/// `children` and `work` name the series linked by `parent_handle` and by
/// `bind_work`, each with its readable head.
///
/// # Errors
///
/// Returns malformed/unknown goal references, authorization, or storage
/// failures.
pub async fn get_goal(ctx: ToolCtx, raw: &str) -> Result<GoalRead, ToolError> {
    let id = ctx.resolve_goal(raw)?.into_inner();
    let engine = ctx.engine();
    let handle = series_handle(&ctx, engine, id).await?;
    let mut req = QueryRequest::readable();
    req.entity_kind = Some(EntityKind::Goal);
    req.goal_handles = vec![handle];
    req.limit = 1;
    req.include_payloads = false;
    let response = engine.query(ctx.authz(), &req).await?;
    let row = response
        .goals
        .into_iter()
        .next()
        .ok_or_else(|| ToolError::NotFound(format!("goal {raw} not found")))?;
    let links = engine.goal_links(ctx.authz(), row.handle).await?;
    Ok(GoalRead {
        goal: project_goal(&ctx, row),
        structure: links.into(),
    })
}

/// The series a `<uuid>` names. A readable version resolves to its series;
/// anything else is taken as a series handle. Version ids and handles are
/// distinct UUIDs, so the version lookup cannot select another series.
async fn series_handle(
    ctx: &ToolCtx,
    engine: &crate::Engine,
    id: uuid::Uuid,
) -> Result<uuid::Uuid, ToolError> {
    let mut req = QueryRequest::readable();
    req.entity_kind = Some(EntityKind::Goal);
    req.goal_ids = vec![GoalId::new(id)];
    req.limit = 1;
    req.include_payloads = false;
    let response = engine.query(ctx.authz(), &req).await?;
    Ok(response.goals.first().map_or(id, |version| version.handle))
}

fn project_goals(ctx: &ToolCtx, rows: Vec<crate::verbs::query::GoalRow>) -> Vec<GoalItem> {
    rows.into_iter().map(|row| project_goal(ctx, row)).collect()
}

fn project_goal(ctx: &ToolCtx, row: crate::verbs::query::GoalRow) -> GoalItem {
    GoalItem {
        goal: row.id.into_inner().to_string(),
        handle: row.handle.to_string(),
        space: super::memory_spaces::space_key_for_owner(ctx, row.owner),
        by: row.writer.by,
        via: row.writer.via,
        title: row.title,
        text: row.text,
        state: row.state.list_label().to_string(),
        schema_id: row.schema_id.as_str().to_string(),
        set_at: row.set_at,
        changed_at: row.changed_at,
        dependencies: row
            .dependency_goal_ids
            .into_iter()
            .map(|id| id.into_inner().to_string())
            .collect(),
        parent_handle: row.parent_handle.map(|id| id.to_string()),
        evidence: row
            .evidence
            .into_iter()
            .map(|id| id.into_inner().to_string())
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
) -> String {
    GOAL_CURSOR.encode(
        &goal_fingerprint(states),
        &GoalCursorPos { handle, goal_id },
    )
}

fn decode_goal_cursor(raw: &str, states: &BTreeSet<GoalState>) -> Result<QueryCursor, ToolError> {
    let pos: GoalCursorPos = GOAL_CURSOR.decode(&goal_fingerprint(states), raw)?;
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
        let rows = writers
            .into_iter()
            .map(|writer| crate::verbs::query::GoalRow {
                handle,
                id: crate::GoalId::new(crate::new_memory_uuid(0)),
                schema_id: crate::SchemaId::new("core/goal-v1".into()),
                owner: crate::OwnerId::new(uuid::Uuid::from_u128(4)),
                writer,
                title: "stored goal".into(),
                text: Some("stored prompt".into()),
                state: super::GoalState::Active,
                dependency_goal_ids: Vec::new(),
                historical_assignment: None,
                motivated_by: Vec::new(),
                evidence: Vec::new(),
                parent_handle: None,
                set_at: time::OffsetDateTime::UNIX_EPOCH,
                changed_at: time::OffsetDateTime::UNIX_EPOCH,
            })
            .collect();
        let goals = super::project_goals(&ctx(), rows);
        let single = serde_json::to_value(&goals[0]).expect("single goal output");
        let list = serde_json::to_value(super::ListGoalsOutput {
            goals,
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
        let link = |handle, head| crate::verbs::query::GoalLink {
            handle: uuid::Uuid::from_u128(handle),
            head: uuid::Uuid::from_u128(head),
        };
        let read = super::GoalRead {
            goal: super::project_goal(
                &ctx(),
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
                    text: None,
                    state: super::GoalState::Active,
                    dependency_goal_ids: Vec::new(),
                    historical_assignment: None,
                    motivated_by: Vec::new(),
                    evidence: Vec::new(),
                    parent_handle: None,
                    set_at: time::OffsetDateTime::UNIX_EPOCH,
                    changed_at: time::OffsetDateTime::UNIX_EPOCH,
                },
            ),
            structure: crate::verbs::query::GoalLinks {
                children: vec![link(5, 7)],
                work: vec![link(6, 8)],
            }
            .into(),
        };
        let wire = serde_json::to_value(&read).expect("goal read output");
        assert_eq!(wire["title"], "stored goal");
        let entry = |handle, head| {
            serde_json::json!([{
                "handle": uuid::Uuid::from_u128(handle).to_string(),
                "head": uuid::Uuid::from_u128(head).to_string(),
            }])
        };
        assert_eq!(wire["children"], entry(5, 7));
        assert_eq!(wire["work"], entry(6, 8));
    }

    #[test]
    fn goal_cursor_round_trips_and_binds_to_state() {
        let goal_id = uuid::Uuid::now_v7();
        let handle = uuid::Uuid::now_v7();
        let states = parse_goal_states(Some("paused, active,ACTIVE ")).unwrap();
        let token = encode_goal_cursor(handle, goal_id, &states);
        let reordered = parse_goal_states(Some("ACTIVE,PAUSED")).unwrap();
        assert_eq!(token, encode_goal_cursor(handle, goal_id, &reordered));
        match decode_goal_cursor(&token, &states).unwrap() {
            QueryCursor::Goal {
                handle: decoded_handle,
                goal_id: decoded_id,
            } => {
                assert_eq!(decoded_handle, handle);
                assert_eq!(decoded_id.into_inner(), goal_id);
            }
            other @ QueryCursor::Memory { .. } => panic!("expected goal cursor, got {other:?}"),
        }

        // Replay under a different (or missing) state filter fails closed.
        assert!(matches!(
            decode_goal_cursor(&token, &parse_goal_states(Some("Paused")).unwrap()),
            Err(ToolError::InvalidInput(message)) if message.contains("does not match")
        ));
        assert!(decode_goal_cursor(&token, &BTreeSet::new()).is_err());
        assert!(matches!(
            decode_goal_cursor("garbage!!", &states),
            Err(ToolError::InvalidInput(message)) if message.contains("malformed cursor")
        ));
        let old = wire_cursor::FingerprintedCursor {
            version: crate::ledger!(Proxiima.Query.cursorVersion),
            source: "proxiima://goals page",
            rebind_hint: "repeat the state filter that produced it",
        }
        .encode(
            &super::goal_fingerprint(&states),
            &super::GoalCursorPos { handle, goal_id },
        );
        assert!(matches!(
            decode_goal_cursor(&old, &states),
            Err(ToolError::InvalidInput(message)) if message.contains("malformed cursor")
        ));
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
