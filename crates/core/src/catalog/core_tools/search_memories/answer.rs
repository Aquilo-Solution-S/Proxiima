//! Fit the complete JSON answer before publishing its continuation.

use super::pagination::DepthLimit;
use super::{
    Listed, Named, Page, SaidPage, SearchMemoriesArgs, SearchMemoriesOutput, SearchMemoryOutput,
    Statement, ToolCtx, ToolError, freeze_plan, merge_copies, pagination,
};
use crate::MemoryId;
use crate::catalog::core_tools::get_memories::{MAX_BATCH_GET_MEMORIES, memories_uri};
use crate::catalog::core_tools::get_memory::memory_uri;
use crate::catalog::core_tools::list_substrate_tools::substrate_tool_actions;
use crate::protocol::resource::{MEMORIES, MEMORY};
use crate::spiice::{ResourceContract, spiice0::resource};
use uuid::Uuid;

/// `Proxiima.Search.unescaped_ascii_fits` leaves room for an ordinary body.
/// Measure JSON itself for multibyte text, escaping and all other fields.
const ANSWER_BYTES: usize = crate::ledger!(Proxiima.Search.answerBytesMax);
const DISPLAY_BYTES: usize = 512;
const REQUEST_EXACT_READ: &str = "Ask for single-memory or batch read access. Use each affected hit's memory UUID to read the exact version.";

/// A one-version batch is also an exact read. Only a single-memory resource
/// accepts a neighbor selector.
fn full_text_uri(ctx: &ToolCtx, memory: Uuid) -> Option<String> {
    memory_uri(ctx, memory).or_else(|| memories_uri(ctx, &[MemoryId::new(memory)]))
}

/// [`full_text_uri`] for any hit: its `memory` stands in for `{memory}`.
fn exact_read(ctx: &ToolCtx) -> Option<&'static str> {
    const ONE: &ResourceContract = resource(MEMORY);
    const BATCH: &ResourceContract = resource(MEMORIES);
    if ctx.may_read_resource(ONE) {
        Some("proxiima://memory/{memory}")
    } else {
        ctx.may_read_resource(BATCH)
            .then_some("proxiima://memories?ids={memory}")
    }
}

#[derive(Default)]
struct Cuts {
    local_copies: bool,
    reasons: bool,
    remote_ids: Option<usize>,
    citation: Option<String>,
    /// The version whose own field was cut: only an exact read has it whole.
    cut_version: Option<Uuid>,
    fields: Vec<&'static str>,
    bodies: Vec<(Option<String>, Option<bool>)>,
}

impl Cuts {
    fn omit_version_field(&mut self, hit: &SearchMemoryOutput, field: &'static str) {
        self.fields.push(field);
        self.cut_version = Some(hit.memory);
    }

    /// Try prefixes on a fixed set of hits. If even the shortest prefixes
    /// cannot fit, restore the requested text before removing a field or
    /// row. The original flag includes character limits and upstream cuts.
    fn try_body_prefixes(&mut self, hits: &mut [&mut SearchMemoryOutput]) -> bool {
        if self.bodies.is_empty() {
            self.bodies.extend(
                hits.iter()
                    .map(|hit| (hit.body.clone(), hit.body_truncated)),
            );
        }
        let mut shortened = false;
        for hit in hits.iter_mut() {
            shortened |= hit.shorten_body();
        }
        if !shortened {
            for (hit, (text, truncated)) in hits.iter_mut().zip(self.bodies.drain(..)) {
                hit.body = text;
                hit.body_truncated = truncated;
            }
        }
        shortened
    }
}

/// Only local matches have a cursor. Save addresses before cutting a
/// connected store's results, whether the cut is by count or by bytes.
#[derive(Default)]
pub(super) struct RemoteOmissions {
    stores: std::collections::BTreeSet<u16>,
    versions: Vec<MemoryId>,
    count: usize,
}

impl RemoteOmissions {
    fn record(&mut self, store: u16, versions: impl Iterator<Item = Uuid>) {
        self.stores.insert(store);
        for id in versions {
            self.count += 1;
            // Even bare UUIDs cannot fit more than this on the wire.
            if self.versions.len() < ANSWER_BYTES / uuid::fmt::Hyphenated::LENGTH {
                self.versions.push(MemoryId::new(id));
            }
        }
    }

    pub(super) fn dropped(&mut self, hit: &impl Named, local: u16) {
        if let Some(store) = hit.store().filter(|store| *store != local) {
            self.record(
                store,
                std::iter::once(hit.memory()).chain(hit.copies().iter().map(|copy| copy.memory)),
            );
        }
    }

    /// Keeps the first `keep` of `hits`.
    pub(super) fn cut<T: Named>(&mut self, hits: &mut Vec<Listed<T>>, keep: usize, local: u16) {
        let keep = keep.min(hits.len());
        for hit in hits.drain(keep..) {
            self.dropped(hit.shown(), local);
        }
    }

    fn advice(&self, ctx: &ToolCtx, limit: Option<usize>) -> String {
        let versions = &self.versions[..limit.unwrap_or(self.versions.len())];
        let sources = self
            .stores
            .iter()
            .map(u16::to_string)
            .collect::<Vec<_>>()
            .join(",");
        let where_to_page = if self.stores.len() == 1 {
            format!("directly at store {sources} with stores=[{sources}]")
        } else {
            format!("directly at each issuing store [{sources}], selecting only that store")
        };
        let mut advice = format!(
            "{} hits omitted (counting copies). Repeat the search {where_to_page} and follow its local cursor. For conversation previews use schema_id=core/utterance-v1.",
            self.count
        );
        if versions.len() < self.count {
            advice.push_str(" Some version IDs could not fit.");
        }
        for batch in versions.chunks(MAX_BATCH_GET_MEMORIES) {
            if batch.len() > 1
                && let Some(uri) = memories_uri(ctx, batch)
            {
                advice.push(' ');
                advice.push_str(&uri);
            } else {
                for &version in batch {
                    let id = version.into_inner();
                    advice.push(' ');
                    advice.push_str(&full_text_uri(ctx, id).unwrap_or_else(|| id.to_string()));
                }
            }
        }
        advice
    }
}

/// The memory resource has no citation. The Fact action reads its own
/// store only, with the caller's access there.
fn citation_advice(ctx: &ToolCtx, hit: &SearchMemoryOutput) -> String {
    let store = hit.store.unwrap_or_else(|| ctx.engine().store_number());
    let fact = hit.memory;
    let visible = ctx
        .registry()
        .mcp_tool(crate::protocol::tool::CORE_FACT)
        .is_some_and(|tool| {
            substrate_tool_actions(ctx, tool).iter().any(|action| {
                action.scope_key == crate::protocol::action::CORE_FACT_CITATION_OF_FACT
            })
        });
    if visible {
        format!(
            "Fact citation omitted. At store {store}, if authorized there, call core_fact with action=citation_of_fact and fact={fact}."
        )
    } else {
        format!("Fact citation omitted. Request citation access for Fact {fact} at store {store}.")
    }
}

/// A memory read samples edges of that version alone. A batch read
/// accepts no neighbor selector, and a fork's other versions have their own edges.
fn edge_advice(ctx: &ToolCtx, hit: &SearchMemoryOutput, scope: crate::NeighborEdges) -> String {
    let copy = hit.copies.first();
    let version = copy.map_or(hit.memory, |copy| copy.memory);
    let Some(uri) = memory_uri(ctx, version) else {
        return "Some neighbor edges omitted. Ask for single-memory read access to sample edges for each version.".into();
    };
    let scope = scope.as_str();
    if copy.is_some() {
        format!(
            "Some neighbor edges omitted. Read each version's edge sample: for the hit's memory and each copies[].memory, use it as the UUID in {uri}?neighbor_edges={scope}"
        )
    } else {
        format!(
            "Some neighbor edges omitted. Read this version's edge sample at {uri}?neighbor_edges={scope}"
        )
    }
}

pub(super) enum Plan {
    Existing(Uuid),
    New {
        id: Uuid,
        base_fp: String,
        statements: Vec<Statement>,
        purge_epochs: Vec<(crate::OwnerId, u64)>,
    },
}

pub(super) struct LocalPage {
    pub positions: pagination::Positions,
    pub more: bool,
    pub merges_copies: bool,
    pub fingerprint: String,
    pub plan: Option<Plan>,
}

impl LocalPage {
    fn token(&self, emitted: usize) -> Result<Option<String>, DepthLimit> {
        let plan = self.plan.as_ref().map(|plan| match plan {
            Plan::Existing(id) | Plan::New { id, .. } => *id,
        });
        self.positions
            .token(emitted, self.more, &self.fingerprint, plan)
    }

    /// A byte cut can create a second page even when storage had no more
    /// matches. Freeze page one's exact vectors in that case too.
    async fn publish(self, ctx: &ToolCtx) -> Result<(), ToolError> {
        if let Some(Plan::New {
            id,
            base_fp,
            statements,
            purge_epochs,
        }) = self.plan
        {
            let plan = crate::SearchContinuationPlan {
                base_fingerprint: base_fp,
                fingerprint: self.fingerprint,
                body: freeze_plan(&statements, &purge_epochs).encode(),
            };
            ctx.engine()
                .search_continuations()
                .store_search_continuation(id, &plan)
                .await?;
        }
        Ok(())
    }
}

/// One bounded scratch buffer, even for an arbitrarily large remote field.
struct JsonSize(Vec<u8>);

impl JsonSize {
    fn measure(&mut self, value: &impl serde::Serialize) -> Result<usize, ToolError> {
        let mut remaining = self.0.as_mut_slice();
        match serde_json::to_writer(&mut remaining, value) {
            Ok(()) => Ok(ANSWER_BYTES - remaining.len()),
            Err(error) if error.io_error_kind() == Some(std::io::ErrorKind::WriteZero) => {
                Ok(ANSWER_BYTES + 1)
            }
            Err(error) => Err(ToolError::Other(format!(
                "search answer serialization failed: {error}"
            ))),
        }
    }

    /// Bytes inside the envelope's empty memories array, including commas.
    /// Each merged copy costs less than its original row.
    fn prefix(&mut self, hits: &[Listed<SearchMemoryOutput>]) -> Result<Vec<usize>, ToolError> {
        let mut bytes = vec![0];
        let mut used = 0;
        for hit in hits {
            used += usize::from(used > 0) + self.measure(hit.shown())?;
            if used > ANSWER_BYTES && bytes.len() > 1 {
                break;
            }
            bytes.push(used);
            if used > ANSWER_BYTES {
                break;
            }
        }
        Ok(bytes)
    }
}

impl Page {
    pub(super) async fn answer(
        self,
        ctx: &ToolCtx,
        args: &SearchMemoriesArgs,
    ) -> Result<SearchMemoriesOutput, ToolError> {
        self.said_once(args.supersession).answer(ctx, args).await
    }
}

impl SaidPage {
    async fn answer(
        mut self,
        ctx: &ToolCtx,
        args: &SearchMemoriesArgs,
    ) -> Result<SearchMemoriesOutput, ToolError> {
        let mut size = JsonSize(vec![0; ANSWER_BYTES]);
        let store = ctx.engine().store_number();
        let mut prefix = size.prefix(&self.memories)?;
        let mut cuts = Cuts::default();
        // At the last admissible cursor, try shorter bodies before giving
        // up any rows. Elsewhere the next page can carry the rest.
        let final_only = matches!(
            self.local
                .as_ref()
                .and_then(|page| page.positions.depth_limit()),
            Some(DepthLimit(0))
        );
        if !final_only {
            self.omitted_remote
                .cut(&mut self.memories, prefix.len() - 1, store);
        }
        loop {
            let (token, exhausted) = match self.continuation(store) {
                Ok(token) => (token, false),
                Err(DepthLimit(0)) => (None, true),
                Err(DepthLimit(keep)) => {
                    // Only local rows remain on a continuation. Stop at
                    // the last admissible raw key before measuring again.
                    self.omitted_remote.cut(&mut self.memories, keep, store);
                    continue;
                }
            };
            self.output.next_cursor = token;
            self.output.has_more = self.output.next_cursor.is_some();
            self.project_edges(ctx);
            self.describe_omissions(ctx, args, &cuts, exhausted);
            let overhead = size.measure(&self.output)?;
            if prefix
                .get(self.memories.len())
                .is_some_and(|bytes| overhead + bytes <= ANSWER_BYTES)
            {
                break;
            }
            if !cuts.reasons && self.shorten_reasons(&mut size)? {
                cuts.reasons = true;
                continue;
            }
            // Keep at least one match. A conversation preview has its own
            // search, so it never blocks progress through matching memories.
            if self.memories.len() > 1 {
                let keep = (self.memories.len() - 1).min(prefix.len() - 1);
                if !final_only || !self.shorten_bodies(&mut cuts) {
                    self.omitted_remote.cut(&mut self.memories, keep, store);
                }
                if final_only {
                    prefix = size.prefix(&self.memories)?;
                }
            } else if let Some(turns) = self.output.conversations.as_mut()
                && turns.turns.len() > usize::from(self.memories.is_empty())
            {
                if let Some(hit) = turns.turns.pop() {
                    self.omitted_remote.dropped(&hit, store);
                }
                turns.has_more = true;
            } else if self.fit_edges(
                ctx,
                args.neighbor_edges,
                &mut size,
                prefix[self.memories.len()],
            )? {
                break;
            } else {
                self.shorten_first(ctx, &mut size, &mut cuts)?;
                prefix = size.prefix(&self.memories)?;
            }
        }
        let local = self.local.take();
        if local.as_ref().is_some_and(|page| page.merges_copies) {
            self.memories = merge_copies(self.memories);
        }
        let output = self.finish();
        if size.measure(&output)? > ANSWER_BYTES {
            return Err(too_wide(None));
        }
        if output.has_more
            && let Some(local) = local
        {
            local.publish(ctx).await?;
        }
        Ok(output)
    }

    fn continuation(&self, store: u16) -> Result<Option<String>, DepthLimit> {
        let Some(local) = &self.local else {
            return Ok(None);
        };
        let emitted = self
            .memories
            .iter()
            .filter(|hit| hit.shown().store.is_none_or(|number| number == store))
            .count();
        local.token(emitted)
    }

    fn shorten_bodies(&mut self, cuts: &mut Cuts) -> bool {
        let mut hits: Vec<_> = self.memories.iter_mut().map(Listed::shown_mut).collect();
        cuts.try_body_prefixes(&mut hits)
    }

    /// Try the longest prefix of the admitted sample in its original
    /// order. If even the hit and guidance cannot fit, keep every edge
    /// for the next measurement after shortening the hit.
    fn fit_edges(
        &mut self,
        ctx: &ToolCtx,
        scope: crate::NeighborEdges,
        size: &mut JsonSize,
        hit_bytes: usize,
    ) -> Result<bool, ToolError> {
        if self.output.neighbor_edges.is_empty() {
            return Ok(false);
        }
        let hit = self
            .memories
            .first()
            .map(Listed::shown)
            .or_else(|| self.output.conversations.as_ref()?.turns.first())
            .ok_or_else(|| too_wide(None))?;
        let edges = std::mem::take(&mut self.output.neighbor_edges);
        self.output.omitted.push(edge_advice(ctx, hit, scope));
        let mut used = size.measure(&self.output)? + hit_bytes;
        if used > ANSWER_BYTES {
            self.output.neighbor_edges = edges;
            self.output.omitted.pop();
            return Ok(false);
        }
        // The serialized envelope already includes the empty array.
        for (index, edge) in edges.into_iter().enumerate() {
            used += usize::from(index > 0) + size.measure(&edge)?;
            if used > ANSWER_BYTES {
                break;
            }
            self.output.neighbor_edges.push(edge);
        }
        Ok(true)
    }

    /// Shorten diagnostics before displacing healthy rows. Keep every
    /// failed store number and leave ordinary reasons alone.
    fn shorten_reasons(&mut self, size: &mut JsonSize) -> Result<bool, ToolError> {
        let Some(failures) = &mut self.output.unanswered else {
            return Ok(false);
        };
        let mut changed = false;
        // Even many failures share at most half a page of reason text.
        let budget = DISPLAY_BYTES.min(ANSWER_BYTES / 2 / failures.len().max(1));
        for failure in failures {
            let why = &mut failure.why;
            if size.measure(why)? > budget {
                loop {
                    let end = budget.min(why.len() / 2);
                    why.truncate(why.floor_char_boundary(end));
                    if why.is_empty() || size.measure(why)? + '…'.len_utf8() <= budget {
                        break;
                    }
                }
                why.push('…');
                changed = true;
            }
        }
        Ok(changed)
    }

    fn shorten_first(
        &mut self,
        ctx: &ToolCtx,
        size: &mut JsonSize,
        cuts: &mut Cuts,
    ) -> Result<(), ToolError> {
        let hit = self
            .memories
            .first_mut()
            .map(Listed::shown_mut)
            .or_else(|| self.output.conversations.as_mut()?.turns.first_mut())
            .ok_or_else(|| too_wide(None))?;
        // Remeasure after shortening display text. A citation or turn
        // too large beside the original snippet may now fit intact.
        if cuts.try_body_prefixes(&mut [hit]) || hit.shorten_display(size, cuts)? {
            return Ok(());
        }
        let store = ctx.engine().store_number();
        // Try fewer addresses before dropping metadata. If even zero
        // cannot fit, retry all the addresses after removing that field.
        let addresses = cuts
            .remote_ids
            .take()
            .unwrap_or(self.omitted_remote.versions.len());
        // A turn wider than the whole page must go even without copies.
        // Keep the copies and their eligible edges for the next measurement.
        if size.measure(&hit.copies)? > 2048 && size.measure(&hit.turn)? <= ANSWER_BYTES {
            if let Some(remote) = hit.store.filter(|number| *number != store) {
                self.omitted_remote
                    .record(remote, hit.copies.iter().map(|copy| copy.memory));
            } else {
                cuts.local_copies = true;
            }
            hit.copies.clear();
            if let Some(turns) = &mut self.output.conversations {
                turns.has_more = true;
            }
        } else if addresses > 0 {
            cuts.remote_ids = Some(addresses / 2);
        } else if size.measure(&hit.citation)? > 2048 {
            hit.citation = None;
            cuts.citation = Some(citation_advice(ctx, hit));
        } else if let Some(turn) = hit.turn.take() {
            // The turn spoke for the time it was said, too.
            hit.occurred_at = hit.occurred_at.or(turn.said_at);
            // An abbreviated ID names a different conversation.
            // The adjacent lines are already bounded independently.
            cuts.omit_version_field(hit, "turn (including conversation_id)");
        } else {
            return Err(too_wide(full_text_uri(ctx, hit.memory).as_deref()));
        }
        Ok(())
    }

    fn describe_omissions(
        &mut self,
        ctx: &ToolCtx,
        args: &SearchMemoriesArgs,
        cuts: &Cuts,
        exhausted: bool,
    ) {
        let turns = self
            .output
            .conversations
            .iter()
            .flat_map(|list| &list.turns);
        let mut hits = self.memories.iter().map(Listed::shown).chain(turns);
        let omitted = &mut self.output.omitted;
        omitted.clear();
        if self.output.has_more {
            omitted.push("More local matches or candidates may remain. Pass next_cursor as cursor with the same filters.".into());
        } else if exhausted {
            omitted.push("More local matches omitted at the relevance depth limit. Restart without a cursor and narrow the query or set order=recency.".into());
        }
        if self.output.unanswered.is_some() && self.output.inventory_unanswered.is_none() {
            omitted.push("Other stores answer only on page one. Search each with stores=[number], a small body_max_chars and a narrower time range or query.".into());
        }
        if cuts.reasons {
            omitted.push(
                "Long unanswered store reasons shortened. Retry those stores separately.".into(),
            );
        }
        if self.omitted_remote.count > 0 {
            omitted.push(self.omitted_remote.advice(ctx, cuts.remote_ids));
        }
        if let Some(advice) = &cuts.citation {
            omitted.push(advice.clone());
        }
        if cuts.local_copies {
            omitted.push("Local turn copies omitted. Repeat the search without cursor, with schema_id=core/utterance-v1 and limit=1. Follow next_cursor to read each local copy separately.".into());
        } else if self.local.is_some()
            && self
                .output
                .conversations
                .as_ref()
                .is_some_and(|list| list.has_more)
        {
            omitted.push(
                "More turns may match. Search with schema_id core/utterance-v1 to page local turns."
                    .into(),
            );
        }
        if !cuts.fields.is_empty() {
            let mut note = format!(
                "Shortened or omitted on the first hit to fit the page: {}.",
                cuts.fields.join(", ")
            );
            if let Some(version) = cuts.cut_version {
                note.push(' ');
                note.push_str(&full_text_uri(ctx, version).map_or_else(
                    || REQUEST_EXACT_READ.to_owned(),
                    |uri| format!("Read {uri} for the exact version's full text and metadata."),
                ));
            }
            omitted.push(note);
        }
        let truncated =
            args.include_body && hits.clone().any(|hit| hit.body_truncated == Some(true));
        let mut text = if !args.include_body && hits.next().is_some() {
            "Bodies omitted. Request include_body=true.".to_owned()
        } else if truncated {
            "Bodies marked body_truncated are prefixes.".to_owned()
        } else {
            String::new()
        };
        let recovery = match exact_read(ctx) {
            Some(read) => Some(format!("Read {read} for the full version.")),
            None => truncated.then(|| REQUEST_EXACT_READ.to_owned()),
        };
        if let Some(advice) = recovery
            && cuts.cut_version.is_none()
            && (!text.is_empty() || !cuts.fields.is_empty())
        {
            if !text.is_empty() {
                text.push(' ');
            }
            text.push_str(&advice);
        }
        if !text.is_empty() {
            omitted.push(text);
        }
    }
}

impl SearchMemoryOutput {
    fn shorten_body(&mut self) -> bool {
        if let Some(body) = &mut self.body
            && body.len() > 1024
        {
            body.truncate(body.floor_char_boundary(body.len() / 2));
            self.body_truncated = Some(true);
            return true;
        }
        false
    }

    /// A display field supplied by a schema or another store can itself
    /// exceed a whole page.
    fn shorten_display(&mut self, size: &mut JsonSize, cuts: &mut Cuts) -> Result<bool, ToolError> {
        if !cuts.fields.is_empty() {
            return Ok(false);
        }
        let shorten = |text: &mut String| {
            if text.len() <= DISPLAY_BYTES {
                return false;
            }
            text.truncate(text.floor_char_boundary(DISPLAY_BYTES));
            true
        };
        // A snippet is a search projection. An exact read carries the
        // stored fields and full text, without that generated excerpt.
        if self.snippet.as_mut().is_some_and(shorten) {
            cuts.fields.push("snippet");
        }
        if self.title.as_mut().is_some_and(shorten) {
            cuts.omit_version_field(self, "title");
        }
        if size.measure(&self.tags)? > 2048 {
            self.tags.clear();
            cuts.omit_version_field(self, "tags");
        }
        if let Some(turn) = &mut self.turn
            && size.measure(&turn.tool)? > 2048
        {
            turn.tool = None;
            cuts.omit_version_field(self, "turn.tool");
        }
        Ok(!cuts.fields.is_empty())
    }
}

fn too_wide(uri: Option<&str>) -> ToolError {
    let read = uri.map_or_else(String::new, |uri| format!(" Read the first hit at {uri}."));
    ToolError::InvalidInput(format!(
        "Search metadata or continuation exceeds the answer byte limit.{read} Narrow the spaces or stores and restart without a cursor."
    ))
}
