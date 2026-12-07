//! `proxiima://memories/retracted-grounds` — live head Abstractions and
//! Perspectives whose direct grounds include forgotten or hard-erased memories.
//!
//! Newest first with keyset cursor pagination. Forgotten direct grounds are
//! named by exact version UUID (matching `proxiima://memory/{id}/lineage` when
//! the reader holds access to those targets), while hard-erased grounds are
//! counted without identities (`Proxiima.Edges.retractedGround`).

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::catalog::cursor as wire_cursor;
use crate::read_models::{
    DerivedMemoryKind, RetractedGroundsEntry, RetractedGroundsLimit, RetractedGroundsRequest,
};
use crate::{MemoryId, OwnerId, ToolCtx, ToolError};

/// Shared `{v, fp, c}` cursor envelope. The fingerprint binds the canonical
/// resolved space owner and derived kind filter; `limit` stays out so page
/// size may vary across continuations.
const RETRACTED_GROUNDS_CURSOR: wire_cursor::FingerprintedCursor =
    wire_cursor::FingerprintedCursor {
        version: crate::ledger!(Proxiima.Query.cursorVersion),
        source: "proxiima://memories/retracted-grounds page",
        rebind_hint: "repeat the space and kind filters that produced it",
    };

#[derive(Debug, Default, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RetractedGroundsArgs {
    /// Optional space key from `core_memory_spaces` (`current` or owner UUID).
    /// Omit to inspect every space the caller can read.
    #[serde(default)]
    pub space: Option<String>,
    /// Optional derived layer (`Abstraction` or `Perspective`). Omit for both.
    #[serde(default)]
    pub kind: Option<DerivedMemoryKind>,
    /// Max memories per page; values above 200 are clamped, 0 is rejected,
    /// default 50.
    #[serde(default)]
    pub limit: Option<u32>,
    /// Opaque pagination cursor from a previous response's `next_cursor`.
    /// `space` and `kind` must stay unchanged between pages; `limit` may vary.
    #[serde(default)]
    pub cursor: Option<String>,
}

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct RetractedGroundsOutput {
    pub memories: Vec<RetractedGroundsItem>,
    /// Opaque continuation token for the next page; present iff `has_more` is `true`.
    pub next_cursor: Option<String>,
    pub has_more: bool,
}

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct RetractedGroundsItem {
    /// Exact version UUID of the live head memory.
    pub memory: String,
    /// Stable series UUID shared by every version of this memory.
    pub series: String,
    /// Owning space key (`current` or owner UUID, matching `core_memory_spaces`).
    pub space: String,
    pub kind: DerivedMemoryKind,
    pub schema_id: String,
    pub title: Option<String>,
    pub snippet: String,
    #[serde(with = "time::serde::rfc3339")]
    #[schemars(with = "String")]
    pub created_at: time::OffsetDateTime,
    /// Total number of direct grounds (local origins or interpretation subjects,
    /// plus other-store grounds of the matching kind).
    pub grounds: u32,
    /// Exact version UUIDs of readable direct grounds that are forgotten, newest first.
    pub forgotten: Vec<String>,
    /// Count of direct grounds witnessed as hard-erased (never names erased UUIDs).
    pub erased: u32,
}

#[derive(Debug, Serialize, Deserialize)]
struct RetractedGroundsCursorPos {
    memory: uuid::Uuid,
}

fn fingerprint(target_owner: Option<OwnerId>, kind: Option<DerivedMemoryKind>) -> String {
    let canon = serde_json::to_string(&(
        target_owner.map(OwnerId::into_inner),
        kind.map(DerivedMemoryKind::as_str),
    ))
    .expect("retracted-grounds fingerprint canon serializes");
    wire_cursor::fingerprint(&canon)
}

/// # Errors
///
/// Returns invalid space/limit/cursor arguments, authorization, or storage failures.
pub async fn retracted_grounds(
    ctx: ToolCtx,
    args: RetractedGroundsArgs,
) -> Result<RetractedGroundsOutput, ToolError> {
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
    let limit = match args.limit {
        Some(value) => RetractedGroundsLimit::clamped(value)
            .ok_or_else(|| ToolError::InvalidInput("limit must be at least 1".into()))?,
        None => RetractedGroundsLimit::DEFAULT,
    };
    let fp = fingerprint(target_owner, args.kind);
    let after = args
        .cursor
        .as_deref()
        .map(|raw| {
            RETRACTED_GROUNDS_CURSOR
                .decode::<RetractedGroundsCursorPos>(&fp, raw)
                .map(|pos| MemoryId::new(pos.memory))
        })
        .transpose()?;

    let page = ctx
        .engine()
        .list_retracted_grounds(
            ctx.authz(),
            &RetractedGroundsRequest {
                target_owner,
                kind: args.kind,
                limit,
                after,
            },
        )
        .await?;

    let next_cursor = page.next_cursor.map(|memory_id| {
        RETRACTED_GROUNDS_CURSOR.encode(
            &fp,
            &RetractedGroundsCursorPos {
                memory: memory_id.into_inner(),
            },
        )
    });
    let has_more = next_cursor.is_some();
    let memories = page
        .memories
        .into_iter()
        .map(|entry| project_entry(&ctx, entry))
        .collect();
    Ok(RetractedGroundsOutput {
        memories,
        next_cursor,
        has_more,
    })
}

fn project_entry(ctx: &ToolCtx, entry: RetractedGroundsEntry) -> RetractedGroundsItem {
    let space = super::memory_spaces::space_key_for_owner(ctx, entry.owner);
    RetractedGroundsItem {
        memory: entry.memory_id.into_inner().to_string(),
        series: entry.series.into_inner().to_string(),
        space,
        kind: entry.kind,
        schema_id: entry.schema_id.as_str().to_string(),
        title: entry.title,
        snippet: entry.snippet,
        created_at: entry.created_at,
        grounds: entry.summary.grounds,
        forgotten: entry
            .summary
            .forgotten
            .into_iter()
            .map(|id| id.into_inner().to_string())
            .collect(),
        erased: entry.summary.erased,
    }
}

#[cfg(test)]
mod tests {
    use super::{
        RETRACTED_GROUNDS_CURSOR, RetractedGroundsArgs, RetractedGroundsCursorPos, fingerprint,
        retracted_grounds,
    };
    use crate::read_models::DerivedMemoryKind;
    use crate::{AuthPath, AuthzContext, OwnerId, SpiiceRegistry, ToolError, UserId};
    use std::sync::Arc;

    fn ctx(owner: OwnerId) -> crate::ToolCtx {
        crate::test_fixtures::tool_ctx(
            owner,
            AuthzContext::single_owner(&owner, AuthPath::HostBearer),
            Arc::new(SpiiceRegistry::new().freeze_or_panic_for_tests()),
        )
    }

    #[test]
    fn cursor_rebinds_to_space_and_kind_filters() {
        let owner = OwnerId::from(UserId::new(uuid::Uuid::now_v7()));
        let fp_all = fingerprint(None, None);
        let fp_space = fingerprint(Some(owner), None);
        let fp_kind = fingerprint(None, Some(DerivedMemoryKind::Abstraction));
        let token = RETRACTED_GROUNDS_CURSOR.encode(
            &fp_all,
            &RetractedGroundsCursorPos {
                memory: uuid::Uuid::now_v7(),
            },
        );
        assert!(
            RETRACTED_GROUNDS_CURSOR
                .decode::<RetractedGroundsCursorPos>(&fp_all, &token)
                .is_ok()
        );
        assert!(
            RETRACTED_GROUNDS_CURSOR
                .decode::<RetractedGroundsCursorPos>(&fp_space, &token)
                .is_err()
        );
        assert!(
            RETRACTED_GROUNDS_CURSOR
                .decode::<RetractedGroundsCursorPos>(&fp_kind, &token)
                .is_err()
        );
    }

    #[test]
    fn args_refuse_unknown_fields_and_non_derived_kinds() {
        assert!(
            serde_json::from_value::<RetractedGroundsArgs>(serde_json::json!({
                "kind": "Fact"
            }))
            .is_err()
        );
        assert!(
            serde_json::from_value::<RetractedGroundsArgs>(serde_json::json!({
                "kind": "Goal"
            }))
            .is_err()
        );
        assert!(
            serde_json::from_value::<RetractedGroundsArgs>(serde_json::json!({
                "query": "nope"
            }))
            .is_err()
        );
        let parsed: RetractedGroundsArgs = serde_json::from_value(serde_json::json!({
            "kind": "Perspective",
            "space": "current",
            "limit": 10
        }))
        .expect("valid args");
        assert_eq!(parsed.kind, Some(DerivedMemoryKind::Perspective));
    }

    #[tokio::test]
    async fn zero_limit_and_unknown_space_are_refused() {
        let owner = OwnerId::from(UserId::new(uuid::Uuid::now_v7()));
        let err = retracted_grounds(
            ctx(owner),
            RetractedGroundsArgs {
                limit: Some(0),
                ..Default::default()
            },
        )
        .await
        .expect_err("zero limit must fail");
        assert!(matches!(err, ToolError::InvalidInput(_)), "{err:?}");

        let err = retracted_grounds(
            ctx(owner),
            RetractedGroundsArgs {
                space: Some("not-a-space".into()),
                ..Default::default()
            },
        )
        .await
        .expect_err("unknown space must fail");
        assert!(matches!(err, ToolError::InvalidInput(_)), "{err:?}");
    }
}
