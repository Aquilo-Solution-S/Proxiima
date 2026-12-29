//! Fit the complete JSON answer before publishing its continuation.

use super::{
    Hit, Page, SearchMemoriesArgs, SearchMemoriesOutput, SearchMemoryOutput, Statement, ToolCtx,
    ToolError, freeze_plan, merge_copies, pagination,
};
use crate::catalog::core_tools::get_memories::{MAX_BATCH_GET_MEMORIES, memories_uri};
use crate::catalog::core_tools::get_memory::memory_uri;
use uuid::Uuid;

/// `Proxiima.Search.unescaped_ascii_fits` leaves room for an ordinary body.
/// Measure JSON itself for multibyte text, escaping and all other fields.
const ANSWER_BYTES: usize = crate::ledger!(Proxiima.Search.answerBytesMax);

/// A one-version batch is also an exact read. Only a single-memory resource
/// accepts a neighbor selector.
fn full_text_uri(ctx: &ToolCtx, memory: Uuid) -> Option<String> {
    memory_uri(ctx, memory).or_else(|| memories_uri(ctx, &[crate::MemoryId::new(memory)]))
}

#[derive(Default)]
struct Cuts {
    edges: bool,
    local_copies: bool,
    remote_turns: RemoteTurns,
    next_turn: Option<String>,
    fields: Vec<&'static str>,
}

/// Only local matches have a cursor. Save addresses before discarding a
/// remote turn or its copies, bounded to one batch of versions per answer.
#[derive(Default)]
struct RemoteTurns {
    stores: std::collections::BTreeSet<u16>,
    versions: Vec<Uuid>,
    count: usize,
}

impl RemoteTurns {
    fn record(&mut self, store: u16, versions: impl Iterator<Item = Uuid>) {
        self.stores.insert(store);
        for id in versions {
            self.count += 1;
            if self.versions.len() < MAX_BATCH_GET_MEMORIES {
                self.versions.push(id);
            }
        }
    }

    fn dropped(&mut self, hit: &SearchMemoryOutput, local: u16) {
        if let Some(store) = hit.store.filter(|store| *store != local)
            && hit.turn.is_some()
        {
            self.record(
                store,
                std::iter::once(hit.memory).chain(hit.copies.iter().map(|copy| copy.memory)),
            );
        }
    }

    fn advice(&self, ctx: &ToolCtx) -> String {
        let sources = self
            .stores
            .iter()
            .map(|store| format!("store {store}"))
            .collect::<Vec<_>>()
            .join(", ");
        let mut advice = format!(
            "{} remote turn versions omitted, including copies. Read any versions without links directly from {sources}.",
            self.count
        );
        for &id in &self.versions {
            advice.push(' ');
            advice.push_str(&full_text_uri(ctx, id).unwrap_or_else(|| id.to_string()));
        }
        advice
    }
}

impl Cuts {
    fn cut_memories(&mut self, page: &mut Page, keep: usize, local: u16) {
        for hit in &page.memories[keep..] {
            self.remote_turns.dropped(hit.shown(), local);
        }
        page.cut_memories(keep, local);
    }

    fn omit_turn(&mut self, ctx: &ToolCtx, hit: &mut SearchMemoryOutput) {
        const CONVERSATION: &crate::spiice::ResourceContract =
            crate::spiice::spiice0::resource(crate::protocol::resource::CONVERSATION);
        // A partial conversation id would identify a different conversation.
        self.fields.push("turn (including conversation_id)");
        if hit.next_turn.take().is_none() {
            return;
        }
        let local = ctx.engine().store_number();
        let store = hit.store.unwrap_or(local);
        self.next_turn = Some(if store == local && ctx.may_read_resource(CONVERSATION) {
            format!(
                "next_turn omitted. Read the following turn at proxiima://{}?from={}",
                CONVERSATION.path, hit.memory
            )
        } else {
            format!(
                "next_turn omitted. Read the conversation directly at store {store} starting from turn {}.",
                hit.memory
            )
        });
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
    fn token(&self, emitted: usize) -> Option<String> {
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
    fn prefix(&mut self, hits: &[Hit]) -> Result<Vec<usize>, ToolError> {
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
        mut self,
        ctx: &ToolCtx,
        args: &SearchMemoriesArgs,
    ) -> Result<SearchMemoriesOutput, ToolError> {
        let mut size = JsonSize(vec![0; ANSWER_BYTES]);
        self.project_turns();
        let turns = self
            .output
            .conversations
            .iter_mut()
            .flat_map(|list| &mut list.turns);
        for hit in self.memories.iter_mut().map(Hit::shown_mut).chain(turns) {
            hit.uri = full_text_uri(ctx, hit.memory);
        }
        let store = ctx.engine().store_number();
        let mut prefix = size.prefix(&self.memories)?;
        let mut cuts = Cuts::default();
        cuts.cut_memories(&mut self, prefix.len() - 1, store);
        loop {
            self.retain_edges();
            let emitted = self
                .memories
                .iter()
                .filter(|hit| hit.shown().store.is_none_or(|number| number == store))
                .count();
            self.output.next_cursor = self.local.as_ref().and_then(|page| page.token(emitted));
            self.output.has_more = self.output.next_cursor.is_some();
            self.describe_omissions(ctx, args, &cuts);
            if size.measure(&self.output)? + prefix[self.memories.len()] <= ANSWER_BYTES {
                break;
            }
            // Keep at least one match. A conversation preview has its own
            // search, so it never blocks progress through matching memories.
            if self.memories.len() > 1 {
                let keep = self.memories.len() - 1;
                cuts.cut_memories(&mut self, keep, store);
            } else if let Some(turns) = self.output.conversations.as_mut()
                && turns.turns.len() > usize::from(self.memories.is_empty())
            {
                if let Some(hit) = turns.turns.pop() {
                    cuts.remote_turns.dropped(&hit, store);
                }
                turns.has_more = true;
            } else if !self.output.neighbor_edges.is_empty() {
                self.output
                    .neighbor_edges
                    .truncate(self.output.neighbor_edges.len() / 2);
                cuts.edges = true;
            } else if let Some(hit) = self.first_hit() {
                if !hit.shorten(&mut size, &mut cuts.fields)? {
                    if size.measure(&hit.copies)? > 2048 {
                        if let Some(remote) = hit.store.filter(|number| *number != store) {
                            cuts.remote_turns
                                .record(remote, hit.copies.iter().map(|copy| copy.memory));
                        } else {
                            cuts.local_copies = true;
                        }
                        hit.copies.clear();
                        if let Some(turns) = &mut self.output.conversations {
                            turns.has_more = true;
                        }
                    } else if hit.turn.take().is_some() {
                        cuts.omit_turn(ctx, hit);
                    } else if !cuts.remote_turns.versions.is_empty() {
                        let keep = cuts.remote_turns.versions.len() / 2;
                        cuts.remote_turns.versions.truncate(keep);
                    } else {
                        return Err(too_wide(hit.uri.as_deref()));
                    }
                }
                prefix = size.prefix(&self.memories)?;
            } else {
                return Err(too_wide(None));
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

    fn first_hit(&mut self) -> Option<&mut SearchMemoryOutput> {
        self.memories
            .first_mut()
            .map(Hit::shown_mut)
            .or_else(|| self.output.conversations.as_mut()?.turns.first_mut())
    }

    fn describe_omissions(&mut self, ctx: &ToolCtx, args: &SearchMemoriesArgs, cuts: &Cuts) {
        let turns = self
            .output
            .conversations
            .iter()
            .flat_map(|list| &list.turns);
        let mut hits = self.memories.iter().map(Hit::shown).chain(turns);
        let readable = hits.clone().any(|hit| hit.uri.is_some());
        let omitted = &mut self.output.omitted;
        omitted.clear();
        if self.output.has_more {
            omitted.push("More local matches or candidates may remain. Pass next_cursor as cursor with the same filters.".into());
        }
        if self.output.unanswered.is_some() && self.output.inventory_unanswered.is_none() {
            omitted.push("Other stores answer only on page one. Search each with stores=[number], include_body=false and a narrower time range or query.".into());
        }
        // Keep the guidance itself bounded even when many stores answered.
        if self.omitted_remote.len() > 8 {
            let count: usize = self.omitted_remote.values().map(|(count, _)| count).sum();
            omitted.push(format!(
                "{count} hits omitted across {} other stores.",
                self.omitted_remote.len()
            ));
        } else {
            for (&store, &(count, first)) in &self.omitted_remote {
                let read = full_text_uri(ctx, first).map_or_else(String::new, |uri| {
                    format!(" First omitted version at {uri}.")
                });
                omitted.push(format!("{count} hits omitted from stores=[{store}].{read}"));
            }
        }
        if cuts.remote_turns.count > 0 {
            omitted.push(cuts.remote_turns.advice(ctx));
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
        if let Some(advice) = &cuts.next_turn {
            omitted.push(advice.clone());
        }
        if cuts.edges {
            let how = if hits
                .clone()
                .next()
                .is_some_and(|hit| memory_uri(ctx, hit.memory).is_some())
            {
                format!(
                    "Append ?neighbor_edges={} to each uri.",
                    args.neighbor_edges.as_str()
                )
            } else {
                "Request fewer hits without bodies.".into()
            };
            omitted.push(format!("Some neighbor edges omitted. {how}"));
        }
        if !cuts.fields.is_empty() {
            omitted.push(format!(
                "Shortened or omitted on the first hit to fit the page: {}.",
                cuts.fields.join(", ")
            ));
        }
        let mut text = if !args.include_body && hits.clone().next().is_some() {
            "Bodies omitted. Request include_body=true.".to_owned()
        } else if hits.any(|hit| hit.body_truncated == Some(true)) {
            "Bodies marked body_truncated are prefixes.".to_owned()
        } else {
            String::new()
        };
        if readable && (!text.is_empty() || !cuts.fields.is_empty()) {
            if !text.is_empty() {
                text.push(' ');
            }
            text.push_str("Read each uri for the full version.");
        }
        if !text.is_empty() {
            omitted.push(text);
        }
    }
}

impl SearchMemoryOutput {
    /// Prefer a body prefix over dropping any metadata. A display field
    /// supplied by a schema or another store can itself exceed a whole page.
    fn shorten(
        &mut self,
        size: &mut JsonSize,
        changed: &mut Vec<&'static str>,
    ) -> Result<bool, ToolError> {
        if let Some(body) = &mut self.body
            && body.len() > 1024
        {
            body.truncate(body.floor_char_boundary(body.len() / 2));
            self.body_truncated = Some(true);
            return Ok(true);
        }
        if !changed.is_empty() {
            return Ok(false);
        }
        for (field, text) in [
            ("snippet", Some(&mut self.snippet)),
            ("title", self.title.as_mut()),
        ] {
            if let Some(text) = text
                && text.len() > 512
            {
                text.truncate(text.floor_char_boundary(512));
                changed.push(field);
            }
        }
        if size.measure(&self.tags)? > 2048 {
            self.tags.clear();
            changed.push("tags");
        }
        if let Some(turn) = &mut self.turn
            && size.measure(&turn.tool)? > 2048
        {
            turn.tool = None;
            changed.push("turn.tool");
        }
        if size.measure(&self.citation)? > 2048 {
            self.citation = None;
            changed.push("citation");
        }
        Ok(!changed.is_empty())
    }
}

fn too_wide(uri: Option<&str>) -> ToolError {
    let read = uri.map_or_else(String::new, |uri| format!(" Read the first hit at {uri}."));
    ToolError::InvalidInput(format!(
        "Search metadata or continuation exceeds the answer byte limit.{read} Narrow the spaces or stores and restart without a cursor."
    ))
}
