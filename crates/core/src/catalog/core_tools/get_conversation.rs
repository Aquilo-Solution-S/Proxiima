//! `proxiima://conversation` — one conversation's turns in the order said.
//!
//! The read starts at the beginning of a conversation in one space, or at a
//! turn, which names its conversation and its space itself
//! (`Proxiima.Query.ConversationStart`). Either way the owner's read gate
//! admits it (`Proxiima.Query.conversationAdmitted`,
//! `Proxiima.Query.a_shown_turn_does_not_open_its_conversation`,
//! `Proxiima.Query.a_read_from_a_turn_needs_the_turn`).

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::engine::{AuthorizedSearchOwner, GetMemoryReadRequest, SearchReadRequest};
use crate::error::ErrorCode;
use crate::verbs::query::{
    ConversationFrom, ConversationListing, ConversationPosition, MemorySearchRequest,
    MemorySearchScope,
};
use crate::{ConversationTool, MemoryId, NeighborEdges, OwnerId, ToolCtx, ToolError};

use super::super::cursor as wire_cursor;
use super::memory_spaces::{SpaceDefault, resolve_space_owner, space_key_for_owner};
use super::search_memories::truncate_body;
use super::turn::Turn;
use super::written_by::{Asker, WrittenBy};

const DEFAULT_LIMIT: u32 = crate::ledger!(Proxiima.Query.conversationPageDefault);
const MAX_LIMIT: u32 = crate::ledger!(Proxiima.Query.conversationPageMax);

const CONVERSATION_CURSOR: wire_cursor::FingerprintedCursor = wire_cursor::FingerprintedCursor {
    version: 1,
    source: "proxiima://conversation page",
    rebind_hint: "read the same conversation in the same space",
};

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ConversationArgs {
    /// The conversation to read from its beginning. Not with `from`.
    #[serde(default)]
    pub id: Option<String>,
    /// The space of `id`, a key from `core_memory_spaces`; omitted, the
    /// current one. Not with `from`, whose turn names its space.
    #[serde(default)]
    pub space: Option<String>,
    /// A turn to start at, itself included. Not with `id`.
    #[serde(default)]
    pub from: Option<String>,
    /// Turns a page holds: 20 when omitted, at most 50.
    #[serde(default)]
    pub limit: Option<u32>,
    /// `next_cursor` of the page before.
    #[serde(default)]
    pub cursor: Option<String>,
}

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct ConversationOutput {
    pub conversation_id: String,
    /// The space the conversation was read in.
    pub space: String,
    /// The tool the conversation ID names by its prefix, or `null`.
    pub tool: Option<String>,
    /// Oldest first. Empty when no readable turn carries this ID.
    pub turns: Vec<ConversationTurnOutput>,
    pub has_more: bool,
    pub next_cursor: Option<String>,
}

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct ConversationTurnOutput {
    pub memory: String,
    /// Present where somebody else wrote it, so that its "I" and "my" are not
    /// the caller's. Absent on the caller's own words and in their own space.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub written_by: Option<WrittenBy>,
    pub turn: Turn,
    /// When the turn was stored.
    #[serde(with = "time::serde::rfc3339")]
    #[schemars(with = "String")]
    pub created_at: time::OffsetDateTime,
    pub text: String,
    pub text_truncated: bool,
}

/// Which of the two ways in a request takes (`Proxiima.Query.ConversationStart`).
enum ConversationStart {
    Beginning { id: String, space: Option<String> },
    Turn(String),
}

impl ConversationStart {
    fn parse(
        id: Option<String>,
        space: Option<String>,
        from: Option<String>,
    ) -> Result<Self, ToolError> {
        match (id, from) {
            (Some(id), None) if id.is_empty() => {
                Err(ToolError::InvalidInput("`id` must not be empty".into()))
            }
            (Some(id), None) => Ok(Self::Beginning { id, space }),
            (None, Some(from)) if space.is_none() => Ok(Self::Turn(from)),
            (None, Some(_)) => Err(ToolError::InvalidInput(
                "`from` names its turn's space: leave `space` out".into(),
            )),
            (Some(_), Some(_)) => Err(ToolError::InvalidInput(
                "pass `id` or `from`, not both".into(),
            )),
            (None, None) => Err(ToolError::InvalidInput(
                "pass `id`, a conversation, or `from`, a turn".into(),
            )),
        }
    }
}

/// An admitted conversation and where its first page begins.
struct Admitted {
    owner: AuthorizedSearchOwner,
    space: String,
    conversation_id: String,
    from: ConversationFrom,
}

async fn admit(ctx: &ToolCtx, start: ConversationStart) -> Result<Admitted, ToolError> {
    match start {
        ConversationStart::Beginning { id, space } => {
            let space = resolve_space_owner(ctx, space.as_deref(), SpaceDefault::Current)?;
            let owner = ctx
                .engine()
                .authorize_search_owner(ctx.authz(), &space.owner)
                .await?;
            Ok(Admitted {
                owner,
                space: space.key,
                conversation_id: id,
                from: ConversationFrom::Beginning,
            })
        }
        ConversationStart::Turn(from) => admit_from_turn(ctx, &from).await,
    }
}

/// Reads the turn as any read by handle does, then puts its owner through the
/// same gate. A turn the caller may see in a space they may not read, as one
/// a Goal publishes to a guest, is refused as an unknown one is.
async fn admit_from_turn(ctx: &ToolCtx, from: &str) -> Result<Admitted, ToolError> {
    let memory_id = ctx.resolve_memory(from)?;
    let engine = ctx.engine();
    if crate::memory_store_number(memory_id.into_inner()) != engine.store_number() {
        return Err(ToolError::InvalidInput(
            "`from` names a memory of another store, whose conversations are not read here".into(),
        ));
    }
    let unknown = || ToolError::memory_not_found(from);
    let snapshot = engine
        .get_memory(
            ctx.authz(),
            &GetMemoryReadRequest {
                memory_id,
                neighbor_edges: NeighborEdges::None,
                at: crate::storage_ports::other_stores::ReadAt::Version,
            },
        )
        .await
        .map_err(|err| match err.code {
            ErrorCode::NotFound => unknown(),
            _ => err.into(),
        })?
        .memory
        .ok_or_else(unknown)?;
    let owner = engine
        .authorize_search_owner(ctx.authz(), &snapshot.owner)
        .await
        .map_err(|err| match err.code {
            ErrorCode::Forbidden => unknown(),
            _ => err.into(),
        })?;
    // A host's owner resolver may answer another Owner: that is not this
    // turn's conversation.
    if owner.owner() != snapshot.owner {
        return Err(unknown());
    }
    let words = snapshot
        .payload
        .as_ref()
        .and_then(|payload| payload.display().turn)
        .ok_or_else(|| ToolError::InvalidInput("`from` is no conversation turn".into()))?;
    let occurred_at = snapshot
        .occurred_at
        .ok_or_else(|| ToolError::Other("a stored turn has no occurrence time".into()))?;
    Ok(Admitted {
        space: space_key_for_owner(ctx, snapshot.owner),
        owner,
        conversation_id: words.conversation_id().to_owned(),
        from: ConversationFrom::At(ConversationPosition {
            occurred_at,
            memory_id: snapshot.memory_id,
        }),
    })
}

/// A cursor holds a position in one owner's conversation.
fn fingerprint(owner: OwnerId, conversation_id: &str) -> Result<String, ToolError> {
    let canon = serde_json::to_string(&(owner.into_inner(), conversation_id))
        .map_err(|err| ToolError::Other(format!("fingerprint the conversation: {err}")))?;
    Ok(wire_cursor::fingerprint(&canon))
}

/// # Errors
///
/// Returns a request that names no conversation or two, a `from` that is no
/// readable turn, a space the caller may not read, a foreign cursor, or
/// storage failures. A conversation with no readable turn is not an error.
pub async fn get_conversation(
    ctx: ToolCtx,
    args: ConversationArgs,
) -> Result<ConversationOutput, ToolError> {
    // `Proxiima.Query.pageLimit`.
    crate::reject_zero_limit(args.limit)?;
    let limit = args.limit.unwrap_or(DEFAULT_LIMIT).min(MAX_LIMIT);
    let start = ConversationStart::parse(args.id, args.space, args.from)?;
    let admitted = admit(&ctx, start).await?;
    let owner = admitted.owner.owner();
    let fp = fingerprint(owner, &admitted.conversation_id)?;
    let from = match args.cursor.as_deref() {
        Some(raw) => {
            ConversationFrom::After(CONVERSATION_CURSOR.decode::<ConversationPosition>(&fp, raw)?)
        }
        None => admitted.from,
    };
    let page = ctx
        .engine()
        .search_authorized_owners(
            ctx.authz(),
            &[admitted.owner],
            &SearchReadRequest {
                search: MemorySearchRequest::conversation(
                    MemorySearchScope::Owner(owner),
                    ConversationListing {
                        conversation_id: admitted.conversation_id.clone(),
                        from,
                    },
                    limit,
                ),
                include_body: true,
                neighbor_edges: NeighborEdges::None,
            },
        )
        .await
        .map_err(crate::error::ProtocolError::from)?;
    let mut payloads: std::collections::HashMap<MemoryId, _> = page
        .payloads
        .into_iter()
        .map(|payload| (payload.memory_id, payload))
        .collect();
    let asker = Asker::of(&ctx);
    let mut turns = Vec::with_capacity(page.memories.len());
    for row in page.memories {
        let (words, body) = payloads
            .remove(&row.memory_id)
            .and_then(|payload| Some((payload.turn?, payload.body?)))
            .ok_or_else(|| ToolError::Other("a listed turn has no payload".into()))?;
        let (text, text_truncated) = truncate_body(&body, crate::MAX_TEXT_CAP_CHARS);
        turns.push(ConversationTurnOutput {
            memory: row.memory_id.into_inner().to_string(),
            written_by: asker.written_by(row.kind, row.owner_id, row.writer.by),
            turn: Turn::of(&words, row.occurred_at, row.created_at),
            created_at: row.created_at,
            text,
            text_truncated,
        });
    }
    // The store says where a listing goes on: this page can be short of it.
    let next_cursor = page.recency_resume_before.map(|(occurred_at, memory_id)| {
        CONVERSATION_CURSOR.encode(
            &fp,
            &ConversationPosition {
                occurred_at,
                memory_id,
            },
        )
    });
    Ok(ConversationOutput {
        tool: ConversationTool::of_conversation(&admitted.conversation_id)
            .name()
            .map(str::to_owned),
        conversation_id: admitted.conversation_id,
        space: admitted.space,
        turns,
        has_more: next_cursor.is_some(),
        next_cursor,
    })
}
