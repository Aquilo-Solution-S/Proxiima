//! `proxiima://memories/forgotten`: what `core_forget` hid, for the caller who may
//! bring it back with `core_restore`.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::catalog::cursor as wire_cursor;
use crate::read_models::{ForgottenPage, ForgottenPosition, PageLimit};
use crate::verbs::query::EntityKind;
use crate::{OwnerId, Tool as _, ToolCtx, ToolError};

/// The fingerprint binds the space; `limit` may vary from page to page.
const CURSOR: wire_cursor::FingerprintedCursor = wire_cursor::FingerprintedCursor {
    version: crate::ledger!(Proxiima.Query.cursorVersion),
    source: "proxiima://memories/forgotten page",
    rebind_hint: "repeat the space that produced it",
};

#[derive(Debug, Default, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ForgottenArgs {
    /// A space key from `core_memory_spaces`. Omit for every space.
    #[serde(default)]
    pub space: Option<String>,
    /// Entries per page; values above 200 are clamped, 0 is rejected, default 50.
    #[serde(default)]
    pub limit: Option<u32>,
    /// `next_cursor` of the page before, for the same `space`.
    #[serde(default)]
    pub cursor: Option<String>,
}

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct ForgottenOutput {
    /// Last forgotten first.
    pub forgotten: Vec<ForgottenItem>,
    /// Reads the next page. Absent on the last one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_cursor: Option<String>,
}

/// One forgotten memory version, or a forgotten Goal with all its versions.
#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct ForgottenItem {
    /// What `core_restore` takes.
    pub memory: String,
    pub space: String,
    pub kind: EntityKind,
    /// The title it has while it is live. Absent where it has none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(with = "time::serde::rfc3339")]
    #[schemars(with = "String")]
    pub forgotten_at: time::OffsetDateTime,
}

/// # Errors
///
/// Invalid space, limit or cursor; authorization and storage failures.
pub async fn forgotten(ctx: ToolCtx, args: ForgottenArgs) -> Result<ForgottenOutput, ToolError> {
    let space = match args.space.as_deref() {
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
        Some(value) => PageLimit::clamped(value)
            .ok_or_else(|| ToolError::InvalidInput("limit must be at least 1".into()))?,
        None => PageLimit::DEFAULT,
    };
    let fingerprint = fingerprint(space);
    let after = args.cursor.as_deref();
    let after = after
        .map(|raw| CURSOR.decode::<ForgottenPosition>(&fingerprint, raw))
        .transpose()?;
    let page = if ctx.may_call(super::memory::RestoreTool::NAME) {
        let engine = ctx.engine();
        engine.forgotten(ctx.authz(), space, limit, after).await?
    } else {
        ForgottenPage::default()
    };
    let entries = page.entries.into_iter();
    Ok(ForgottenOutput {
        forgotten: entries
            .map(|entry| ForgottenItem {
                memory: entry.id.to_string(),
                space: super::memory_spaces::space_key_for_owner(&ctx, entry.owner),
                kind: entry.kind,
                title: entry.title,
                forgotten_at: entry.forgotten_at,
            })
            .collect(),
        next_cursor: page.next.map(|next| CURSOR.encode(&fingerprint, &next)),
    })
}

fn fingerprint(space: Option<OwnerId>) -> String {
    let canon = serde_json::to_string(&space.map(OwnerId::into_inner));
    wire_cursor::fingerprint(&canon.expect("an id serializes"))
}
