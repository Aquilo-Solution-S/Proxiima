//! Server self-documentation: the profile-aware `instructions` string
//! returned at `initialize` and the `proxiima://how-to` resource body.
//!
//! Both are generated from the *resolved* tool/resource set — the same
//! caller- and deployment-filtered descriptor lists that
//! `list_tools`, `resources/list`, and `resources/templates/list` advertise —
//! so the How-To never references a surface a given deployment profile
//! (`PROXIIMA_TOOL_PROFILE` plus allow/deny) does not expose. A `memory`
//! deployment that drops the goal tools drops their guidance
//! too, automatically.
//!
//! The generators are pure functions of the advertised canonical tool-id and
//! resource scope-key sets, which makes them unit-testable without a database
//! or transport.

use std::collections::BTreeSet;
use std::fmt::Write as _;

use proxiima_core::Tool;
use proxiima_core::catalog::core_tools::{
    CoreGoalTool, CorePreviewShareTool, CoreShareTool, CoreUploadTool, DecideTool, DeriveTool,
    EpisodeCommitTool, ForgetTool, InterpretTool, MemorySpacesTool, RecallTool,
    RecordUtteranceBatchTool, RecordUtteranceTool, RememberTool, RestoreTool, SearchMemoriesTool,
    ThinkTool,
};
use proxiima_core::protocol::action as protocol_action;
use proxiima_core::protocol::resource as protocol_resource;
use proxiima_core::spiice::spiice0::resource as core_resource;

use crate::host_tools::MAX_HOST_INSTRUCTIONS_CHARS;

/// Canonical URI of the on-demand How-To resource.
pub const HOW_TO_URI: &str = "proxiima://how-to";
/// Machine name of the How-To resource (used in `resources/list`).
pub const HOW_TO_NAME: &str = "proxiima-how-to";
/// Human title of the How-To resource.
pub const HOW_TO_TITLE: &str = "Proxiima shared-brain: how to use it";
/// One-line description of the How-To resource.
pub const HOW_TO_DESCRIPTION: &str = "The Proxiima memory contract in depth: the Fact/Abstraction/Perspective \
     layering law, remember-vs-derive-vs-interpret, worked examples, the edge-kind \
     table, and the read-resource decision guide.";
/// MIME type of the How-To resource body.
pub const HOW_TO_MIME: &str = "text/markdown";

/// The advertised surface, distilled to the booleans the generators key off.
/// Computed once from the resolved tool-id and resource scope-key sets so
/// `build_instructions` and `how_to_markdown` agree on what is exposed. The
/// fields are independent surface-presence flags, not a state machine — an
/// enum would not model them.
#[allow(clippy::struct_excessive_bools)]
#[derive(Clone, Copy)]
struct Surface {
    how_to: bool,
    remember: bool,
    decide: bool,
    share: bool,
    share_give: bool,
    share_preview: bool,
    share_take_back: bool,
    record_utterance: bool,
    record_utterance_batch: bool,
    derive: bool,
    interpret: bool,
    recall: bool,
    think: bool,
    search: bool,
    memory_spaces: bool,
    forget: bool,
    get_memory: bool,
    get_memories: bool,
    retracted_grounds: bool,
    /// The list of what was forgotten, and the tool that brings it back.
    undo_forget: bool,
    lineage: bool,
    impact: bool,
    conversation: bool,
    why: bool,
    get_goals: bool,
    get_goal: bool,
    goal_surroundings: bool,
    goal_versions: bool,
    goals: bool,
    goal_set: bool,
    goal_decompose: bool,
    goal_mark_achieved: bool,
    /// The actions that put a Goal without the words in the place of one that
    /// is not over, so that the old one can be forgotten.
    goal_replace: bool,
    episode_commit: bool,
    upload: bool,
    schemas: bool,
}

impl Surface {
    fn from_advertised(
        advertised_tools: &BTreeSet<&str>,
        advertised_resources: &BTreeSet<&str>,
    ) -> Self {
        let has_tool = |id: &str| advertised_tools.contains(id);
        // An action counts only with its tool: the tool's id is what the texts name.
        let has_goal_action = |key: &str| has_tool(CoreGoalTool::NAME) && has_tool(key);
        let has_share_action = |key: &str| has_tool(CoreShareTool::NAME) && has_tool(key);
        let has_resource = |id: &str| advertised_resources.contains(id);
        Self {
            how_to: has_resource(protocol_resource::HOW_TO),
            remember: has_tool(RememberTool::NAME),
            decide: has_tool(DecideTool::NAME),
            share: has_share_action(protocol_action::CORE_SHARE_SHARE),
            share_give: has_share_action(protocol_action::CORE_SHARE_GIVE),
            share_preview: has_tool(CorePreviewShareTool::NAME),
            share_take_back: has_share_action(protocol_action::CORE_SHARE_TAKE_BACK),
            record_utterance: has_tool(RecordUtteranceTool::NAME),
            record_utterance_batch: has_tool(RecordUtteranceBatchTool::NAME),
            derive: has_tool(DeriveTool::NAME),
            interpret: has_tool(InterpretTool::NAME),
            recall: has_tool(RecallTool::NAME),
            think: has_tool(ThinkTool::NAME),
            search: has_tool(SearchMemoriesTool::NAME),
            memory_spaces: has_tool(MemorySpacesTool::NAME),
            forget: has_tool(ForgetTool::NAME),
            get_memory: has_resource(protocol_resource::MEMORY),
            get_memories: has_resource(protocol_resource::MEMORIES),
            retracted_grounds: has_resource(protocol_resource::MEMORY_RETRACTED_GROUNDS),
            undo_forget: has_tool(RestoreTool::NAME)
                && has_resource(protocol_resource::MEMORY_FORGOTTEN),
            lineage: has_resource(protocol_resource::MEMORY_LINEAGE),
            impact: has_resource(protocol_resource::MEMORY_IMPACT),
            conversation: has_resource(protocol_resource::CONVERSATION),
            why: has_resource(protocol_resource::MEMORY_WHY),
            get_goals: has_resource(protocol_resource::GOALS),
            get_goal: has_resource(protocol_resource::GOAL),
            goal_surroundings: has_resource(protocol_resource::GOAL_SURROUNDINGS),
            goal_versions: has_resource(protocol_resource::GOAL_VERSIONS),
            goals: has_tool(CoreGoalTool::NAME),
            goal_set: has_goal_action(protocol_action::CORE_GOAL_SET),
            goal_decompose: has_goal_action(protocol_action::CORE_GOAL_DECOMPOSE),
            goal_mark_achieved: has_goal_action(protocol_action::CORE_GOAL_MARK_ACHIEVED),
            goal_replace: [
                protocol_action::CORE_GOAL_SET,
                protocol_action::CORE_GOAL_MODIFY,
                protocol_action::CORE_GOAL_ABANDON,
            ]
            .into_iter()
            .all(has_goal_action),
            episode_commit: has_tool(EpisodeCommitTool::NAME),
            upload: has_tool(CoreUploadTool::NAME),
            schemas: has_resource(protocol_resource::SCHEMAS),
        }
    }

    const fn has_goal_reads(self) -> bool {
        self.get_goals || self.get_goal || self.goal_surroundings || self.goal_versions
    }
}

/// The memory-spaces guidance about where a `space` key goes. It names only
/// the write, search and memory-read surfaces the caller sees, so nothing a
/// behavior hides is recommended.
fn space_key_guidance(s: Surface) -> String {
    let accepting: Vec<&str> = [
        (s.remember, RememberTool::NAME),
        (s.record_utterance, RecordUtteranceTool::NAME),
        (s.record_utterance_batch, RecordUtteranceBatchTool::NAME),
        (s.recall, RecallTool::NAME),
        (s.search, SearchMemoriesTool::NAME),
        (s.derive, DeriveTool::NAME),
        (s.interpret, InterpretTool::NAME),
    ]
    .into_iter()
    .filter_map(|(advertised, name)| advertised.then_some(name))
    .collect();
    let hydrate = if s.get_memory {
        Some("hydrate a memory by reading `proxiima://memory/{id}`")
    } else if s.get_memories {
        Some("hydrate memories by reading `proxiima://memories?ids=…`")
    } else {
        None
    };
    match (accepting.is_empty(), hydrate) {
        (true, None) => String::new(),
        (true, Some(clause)) => {
            let mut chars = clause.chars();
            let first = chars.next().map(|ch| ch.to_ascii_uppercase());
            format!(
                "{}{}.",
                first.into_iter().collect::<String>(),
                chars.as_str()
            )
        }
        (false, None) => format!(
            "Use a returned `space` key in {}.",
            backticked_and_list(&accepting)
        ),
        (false, Some(clause)) => format!(
            "Use a returned `space` key in {}; {clause}.",
            backticked_and_list(&accepting)
        ),
    }
}

/// The read that returns memories found by id whole: the batch read where it
/// is advertised, else the read of one; `None` where neither is, so no
/// sentence asks for a read the caller cannot make.
fn hydrate_read(s: Surface) -> Option<&'static str> {
    if s.get_memories {
        Some("`proxiima://memories?ids=…`")
    } else if s.get_memory {
        Some("`proxiima://memory/{id}`")
    } else {
        None
    }
}

/// `a`, `a and b`, or `a, b, and c`.
fn and_list(items: &[&str]) -> String {
    match items {
        [] => String::new(),
        [only] => (*only).to_owned(),
        [first, second] => format!("{first} and {second}"),
        [init @ .., last] => format!("{}, and {last}", init.join(", ")),
    }
}

/// `` `a` ``, `` `a` and `b` ``, or `` `a`, `b`, and `c` ``.
fn backticked_and_list(names: &[&str]) -> String {
    let wrapped: Vec<String> = names.iter().map(|name| format!("`{name}`")).collect();
    let refs: Vec<&str> = wrapped.iter().map(String::as_str).collect();
    and_list(&refs)
}

/// Build the tight `initialize` instructions string for the given advertised
/// tool/resource set. One–two dense paragraphs; sections appear only when
/// their surfaces are exposed. Returns an empty string when no memory-authoring
/// or search tools are advertised (nothing useful to say).
#[must_use]
pub fn build_instructions(
    advertised_tools: &BTreeSet<&str>,
    advertised_resources: &BTreeSet<&str>,
) -> String {
    let s = Surface::from_advertised(advertised_tools, advertised_resources);
    if !(s.remember || s.decide || s.derive || s.interpret || s.search || s.recall || s.think) {
        return String::new();
    }

    let mut out = String::new();
    // The usage loop opens the text: a client that cuts long instructions keeps it.
    out.push_str(
        "Proxiima is the user's memory, shared by all their agents. Use it without being asked:",
    );
    if s.recall {
        out.push_str(" before you start a task, recall what it holds about it (`core_recall`);");
    } else if s.search {
        out.push_str(" before you start a task, search it for that (`core_search_memories`);");
    }
    if s.decide {
        let _ = write!(
            out,
            " when the user decides something, or states a new rule or change of their own from now \
             on or from a date, even without saying \"decide\", record it in that turn with \
             `core_decide`{};",
            if s.remember {
                ", not `core_remember`"
            } else {
                ""
            }
        );
    }
    if s.remember {
        let _ = write!(
            out,
            " before you answer, store with `core_remember` each preference,{} who does what or other lasting \
             fact about a person, customer, project or process that the user states, even in passing;",
            if s.decide { "" } else { " decision," }
        );
        out.push_str(
            " when work is done or the user ends the session, first store what a later session \
             needs: `core_remember` each finding with its numbers, what was ruled out and why, who \
             does what, what is open and by when;",
        );
    } else if s.derive {
        out.push_str(
            " when a piece of work is done, consolidate what it established: `core_derive` an \
             Abstraction over the Facts it rests on;",
        );
    }
    out.push_str(
        " when a memory shaped your answer, say so in one line; for words from another \
         tool, name tool and day if known; re-save a memory only if asked. ",
    );
    if s.decide {
        out.push_str(
            "Quote a decision's choice and its reason, also from an earlier message. An idea, a \
             wish, an open question, a supposition, a one-time exception, a task or somebody \
             else's decision is none. ",
        );
    }
    if let Some(what) = match (s.remember, s.decide) {
        (true, true) => Some("note or decision"),
        (true, false) => Some("note"),
        (false, true) => Some("decision"),
        (false, false) => None,
    } {
        let _ = write!(out, "Supersede a {what} that no longer holds. ");
    }

    if let Some(read) = hydrate_read(s) {
        let _ = write!(out, "Read a memory whole at {read}. ");
    }
    if s.remember {
        out.push_str("One Fact per observation: short title, self-contained body. ");
    }
    if s.derive {
        out.push_str("Store a conclusion with `core_derive`, never as a Fact. ");
    }
    if s.interpret {
        out.push_str("Store an assessment and its confidence with `core_interpret`. ");
    }
    if (s.remember || s.derive) && s.memory_spaces {
        out.push_str(
            "With several spaces, call `core_memory_spaces` before the first write and pass its \
             `space` key. ",
        );
    }
    if s.remember || s.derive {
        out.push_str("Pass `idempotency_key` on a write you might replay. ");
    }
    if s.how_to {
        out.push_str("Read `proxiima://how-to`.");
    }
    let trimmed = out.trim_end().len();
    out.truncate(trimmed);

    out
}

/// The `instructions` served to one caller: the `generated` text, then the
/// host's own contribution after a blank line, or the host's alone when
/// nothing is generated. `None` when there is neither.
///
/// A contribution longer than [`MAX_HOST_INSTRUCTIONS_CHARS`] is omitted with
/// a warning, as an invalid host tool is: it is host text, and an unbounded
/// one would push Proxiima's own guidance out of the client's context.
#[must_use]
pub(crate) fn compose_instructions(generated: &str, host: Option<&str>) -> Option<String> {
    // `Proxiima.ToolSurface.instructionOrder`.
    let host = host.filter(|text| !text.trim().is_empty());
    let host = host.filter(|text| {
        let chars = text.chars().count();
        let fits = chars <= MAX_HOST_INSTRUCTIONS_CHARS;
        if !fits {
            tracing::warn!(
                chars,
                max = MAX_HOST_INSTRUCTIONS_CHARS,
                "host instructions over the length cap; not served"
            );
        }
        fits
    });
    match (generated.is_empty(), host) {
        (true, None) => None,
        (true, Some(host)) => Some(host.to_owned()),
        (false, None) => Some(generated.to_owned()),
        (false, Some(host)) => Some(format!("{generated}\n\n{host}")),
    }
}

/// Build the fuller How-To playbook (the `proxiima://how-to` resource body),
/// profile-trimmed to the advertised tool/resource set.
#[must_use]
pub fn how_to_markdown(
    advertised_tools: &BTreeSet<&str>,
    advertised_resources: &BTreeSet<&str>,
) -> String {
    let s = Surface::from_advertised(advertised_tools, advertised_resources);
    let mut out = String::new();

    out.push_str("# Proxiima shared-brain — how to use it\n\n");
    out.push_str(
        "Proxiima is the **substrate**: storage, embeddings, the \
         Fact → Abstraction → Perspective structure, goals, retrieval. **You are the \
         cognition.** There is no autonomous engine deriving things for you — when you remember, \
         abstract, or reflect, *you* are the operator. The brain only helps if you query it \
         before acting and feed it as you learn.\n\n",
    );
    out.push_str("## The model: three layers\n\n");
    out.push_str(
        "- **Fact** — an immutable observation; something that happened or that you learned. \
         Wire handle `<uuid>`.\n\
         - **Abstraction** — a conclusion over a nonempty set of Facts or Abstractions. Wire handle \
         `<uuid>`.\n\
         - **Perspective** — a stance or self-model (\"how I see X\", \"who I am\"). Wire handle \
         `<uuid>`.\n\n",
    );

    push_law(&mut out, s);
    if s.memory_spaces {
        out.push_str("## Memory spaces\n\nIn multi-space hosts, call `core_memory_spaces` before durable memory writes. ");
        let guidance = space_key_guidance(s);
        if !guidance.is_empty() {
            out.push_str(&guidance);
            out.push(' ');
        }
        out.push_str("Omitted `space` preserves the current bound owner");
        if s.recall {
            out.push_str(
                ", except in a `core_recall` query, which then asks every space you may read",
            );
        }
        out.push_str(". Space keys are selectors only; every write/read is re-authorized by the server. A cross-space derivation or interpretation may ground in readable handles outside the selected write space. A memory `written_by` another member is theirs: its \"I\" and \"my\" are not your user's.\n\n");
    }
    push_capture_table(&mut out, s);
    push_deciding(&mut out, s);
    push_sharing(&mut out, s);
    push_edges(&mut out, s);
    if s.record_utterance_batch {
        out.push_str("## Importing conversations\n\nUse `core_record_utterance_batch` to import conversation history into one space. Give each turn a distinct stable key and its original `observed_at` when known. Results follow input order. If a turn fails, the whole batch rolls back. After a lost reply, retry with the same keys even if you regroup the turns.\n\n");
    }
    push_idempotency(&mut out, s);
    push_conditional_revision(&mut out, s);
    push_worked_example(&mut out, s);
    push_goals(&mut out, s, advertised_tools);
    push_episode_commit(&mut out, s);
    push_consolidating(&mut out, s);
    push_reading(&mut out, s);
    push_tiered_recall(&mut out, s);
    push_conversations(&mut out, s);
    push_search_arguments(&mut out, s);
    push_forgetting(&mut out, s);
    push_undo_forget(&mut out, s);
    push_upload(&mut out, s, advertised_tools);

    out.push_str("## Recall before acting\n\n");
    out.push_str(
        "Before architectural decisions, domain shifts, or debugging unfamiliar areas, search \
         the brain first and pull your Perspective plus the relevant Facts. Memory you never \
         query is dead weight. Consolidate at natural breaks: remember the key Facts, derive an \
         Abstraction when a pattern recurred, update your Perspective when your stance shifts.\n",
    );

    out
}

fn push_law(out: &mut String, s: Surface) {
    if !s.derive {
        return;
    }
    out.push_str("## The one hard law for agent-authored connections\n\n");
    out.push_str(
        "**No tool writes a connection.** An edge carries no information beyond its existence, \
         so every edge is a consequence of what some node says: an `origin` entry from the \
         handles a write declares it was made from, a `reference` entry from a schema-declared \
         payload field. Nothing you call takes an edge kind as an argument.\n\n",
    );
    out.push_str("**To semantically relate Facts, derive over them:**\n\n");
    out.push_str("```\n");
    out.push_str(
        "core_derive(kind=\"Abstraction\", title=..., body=...,\n\
        \x20           source_handles=[\"00000000-0000-8000-8000-000000000001\", \"00000000-0000-8000-8000-000000000002\", \"00000000-0000-8000-8000-000000000003\"])\n",
    );
    out.push_str("```\n\n");
    out.push_str(
        "`source_handles` lands `origin` entries from the new Abstraction/Perspective down to \
         each source. **That is the graph.** Wanting to connect two Fact UUIDs is the signal \
         to *abstract*. An Abstraction can also derive from Abstractions, alone or together \
         with Facts. A derived Perspective requires Abstraction origins.",
    );
    if s.interpret {
        out.push_str(
            "\n\n**A claim about memories that already exist is a Perspective, not an edge:**\n\n",
        );
        out.push_str("```\n");
        out.push_str(
            "core_interpret(claim=\"the outage followed the deploy\", confidence=80,\n\
            \x20              subjects=[\"00000000-0000-8000-8000-000000000001\", \"00000000-0000-8000-8000-000000000004\"])\n",
        );
        out.push_str("```\n\n");
        out.push_str(
            "It returns a Perspective UUID. A reason and a confidence are a judgment, and a judgment \
             is a Perspective. Subjects may be Facts, Abstractions, or Perspectives; the new \
             Perspective declares references, not derivation origins.",
        );
    }
    out.push_str("\n\n");
}

fn push_capture_table(out: &mut String, s: Surface) {
    out.push_str("## What to capture → which tool\n\n");
    out.push_str("| You want to… | Use |\n|---|---|\n");
    if s.remember {
        out.push_str(
            "| Record an observation / something that happened / a fact you learned | \
             `core_remember` → Fact |\n",
        );
    }
    if s.decide {
        out.push_str(
            "| Record a decision the user made, or a rule or change of their own | `core_decide` → \
             Fact, with the exact sentences of the choice and its reason |\n",
        );
    }
    if s.share {
        out.push_str(
            "| Hand a decision to a group | `core_share`, after the user ticked its sentences |\n",
        );
    } else if s.share_take_back {
        out.push_str(
            "| Take a sentence of the user back from a group | `core_share` `take_back` |\n",
        );
    }
    if s.derive {
        out.push_str(
            "| Derive a conclusion from Facts or prior Abstractions | \
             `core_derive` kind=**Abstraction**, `source_handles`=a nonempty set of Facts and/or Abstractions |\n\
             | Record or update a stance / self-model (\"how I see X\", \"who I am\") | \
             `core_derive` kind=**Perspective**, `source_handles`=Abstractions |\n\
             | **Relate / connect memories** | derive an Abstraction/Perspective over them — \
             there is no connect verb |\n",
        );
    }
    if s.interpret {
        out.push_str(
            "| Claim what existing memories mean, with a confidence | `core_interpret` → \
             interpretation Perspective |\n",
        );
    }
    if s.goal_set {
        out.push_str("| Set an intent / objective to pursue | `core_goal` action=set");
        if s.goal_decompose {
            out.push_str(" (+ action=decompose)");
        }
        out.push_str(" |\n");
    }
    if s.has_goal_reads() {
        let mut reads = Vec::new();
        if s.get_goals {
            reads.push("`proxiima://goals?include_text=true` (`&state=…&space=…`)");
        }
        if s.get_goal {
            reads.push("`proxiima://goal/{id}`");
        }
        if s.goal_surroundings {
            reads.push("`proxiima://goal/{id}/surroundings`");
        }
        if s.goal_versions {
            reads.push("`proxiima://goal/{id}/versions`");
        }
        let scope = if s.goal_surroundings && !(s.get_goal || s.get_goals || s.goal_versions) {
            "links, children, bound work"
        } else if s.get_goal || s.goal_surroundings {
            "prompt text, state, evidence, motivations, children, bound work"
        } else {
            "prompt text, state, evidence, motivations"
        };
        let _ = writeln!(
            out,
            "| List or read goals ({scope}) | {} |",
            reads.join(" / ")
        );
    }
    if s.recall {
        out.push_str(
            "| Retrieve Self / situation-conditioned sketches | `core_recall` (`query` ∪ \
             `subjects`; no sidecar) |\n",
        );
    }
    if s.think {
        out.push_str(
            "| Walk provenance / episode siblings | `core_think` (cursor pages, not a stream) |\n",
        );
    }
    if s.search {
        out.push_str("| Precision search (tags/schema/words) | `core_search_memories`");
        if s.get_memory {
            out.push_str(" → `proxiima://memory/{id}` (`?neighbor_edges=structural`)");
        }
        out.push_str(" |\n");
    }
    out.push_str(
        "\nA generalization stored as a Fact flattens the hierarchy and loses its grounding — \
         derive it instead.\n\n",
    );
}

fn push_deciding(out: &mut String, s: Surface) {
    if !s.decide {
        return;
    }
    out.push_str("## Recording a decision\n\n");
    out.push_str(
        "When the user decides something, call `core_decide` in the same turn, without asking \
         first. A new rule or a change of the user's own is a decision too when it holds from now \
         on or from a date, even if they never say \"decide\"",
    );
    if s.remember {
        out.push_str(": it goes here, not to `core_remember`");
    }
    out.push_str(
        ". Say the decision in one sentence as it holds, and give in `rests_on` the choice and \
         its reason, word for word, with their `speaker`. The reason often stands in an earlier \
         message: look for it there. If the user gave none, quote the choice alone. Add the \
         `conversation_id` only when you know it, never a made-up one. After a \"yes\" to your \
         question, give your question first and the \"yes\" with `answers`. A sentence that \
         stands in a stored turn is marked `proven`, any other `noted`; with a `conversation_id`, \
         it is `proven` once its turn is stored. An exchange an agent started by itself is never \
         stored, so its sentences stay `noted`. A turn recorded in a group's space cannot be \
         quoted by its ID, and its words become `noted`.\n\n\
         - **Not a decision:** an idea, a wish, an open question, a supposition, an exception for \
         one time, a task you are given, what somebody else decided and the user only passes on, a \
         preference about style, or something already recorded.\n\
         - **A changed mind** names the earlier decision in `supersedes`. Its sentences are kept \
         unless `drop` lists them.\n\
         - **A decision taken back** is replaced the same way: say what holds now, or that it no \
         longer holds.\n\
         - **A decision a group holds** is corrected in your own space. The group sees nothing \
         of it.\n\
         - **A refusal** writes nothing and names the item to mend. When \
         `too_many_sentences` counts kept sentences you cannot read, write a new decision without \
         `supersedes`.\n\n",
    );
}

fn push_sharing(out: &mut String, s: Surface) {
    if !s.share {
        if s.share_take_back {
            out.push_str("## Taking a sentence back\n\n");
            out.push_str(
                "A decision the user shared shows a group the sentences they gave. `core_share` \
                 `take_back` removes one from every version, and always works.",
            );
            if s.why {
                out.push_str(" `proxiima://memory/{id}/why` names their sentences.");
            }
            out.push_str("\n\n");
        }
        return;
    }
    out.push_str("## Sharing a decision\n\n");
    out.push_str(
        "A decision stays in the user's own space until they share it. The group then reads \
         the statement and only the sentences the user ticked. It also sees who wrote each \
         version, with which app and when, and how many sentences each version has.\n\n",
    );
    let look = "`core_preview_share` shows the sentences and what stands in the way. Without `to` it \
                lists the groups.";
    let steps = [
        s.share_preview.then_some(look),
        Some("Show the user every sentence and let them choose. Never choose for them."),
        Some(
            "`core_share` `share` with the group they saw in `to` and exactly the ids they ticked \
             in `give`; `[]` gives none.",
        ),
    ];
    for (n, step) in (1..).zip(steps.into_iter().flatten()) {
        let _ = writeln!(out, "{n}. {step}");
    }
    out.push_str("\n- **A question and its answer** go together.\n");
    out.push_str(match (s.share_give, s.share_take_back) {
        (true, true) => {
            "- **Later:** `give` adds one sentence, `take_back` removes one from every version. \
             Taking back always works.\n"
        }
        (true, false) => "- **Later:** `give` adds one sentence.\n",
        (false, true) => {
            "- **Later:** `take_back` removes one sentence from every version, and always works.\n"
        }
        (false, false) => "",
    });
    out.push_str(
        "- **A private correction** becomes the group's next version. On `head_moved` show the \
         user the newer statement first, then name it in `over`.\n\n",
    );
}

fn push_edges(out: &mut String, s: Surface) {
    if !s.derive && !s.interpret {
        return;
    }
    out.push_str(
        "## Edge kinds\n\nThe kind follows the write that produced the row; nobody picks one.\n\n",
    );
    out.push_str("| Kind | Written by | Direction |\n|---|---|---|\n");
    if s.derive {
        out.push_str(
            "| `origin` | the write that declares what it was made from — `source_handles` on \
             `core_derive` | new Abstraction/Perspective → each source memory |\n",
        );
    }
    out.push_str(
        "| `reference` | a schema-declared payload field of the node itself | referrer → \
         referent |\n",
    );
    out.push_str(
        "| `read` | your host, from the memories your session read before the write; no tool \
         argument | new memory → each memory read |\n",
    );
    if s.interpret {
        out.push_str(
            "\n`core_interpret` writes no edge of its own: its `subjects` are payload fields of \
             the interpretation Perspective, so they arrive as `reference` entries.\n",
        );
    }
    out.push('\n');
}

fn push_idempotency(out: &mut String, s: Surface) {
    // Any keyed write advertises the rule; name only tools this surface has.
    if !(s.remember || s.record_utterance || s.derive || s.goals || s.episode_commit) {
        return;
    }
    out.push_str(
        "## Idempotency\n\nAn `idempotency_key` names one request: the same key with the same content replays and returns the same handle; with changed content it fails with `idempotency_conflict` naming that handle; use a new key for a new write",
    );
    let mut named = Vec::new();
    if s.remember {
        named.push("`core_remember`");
    }
    if s.derive {
        named.push("`core_derive`");
    }
    // Episode remember shares core_remember's key space; name it only when
    // both tools are advertised.
    if s.remember && s.episode_commit {
        named.push("episode remember");
    }
    if named.is_empty() {
        out.push_str(".\n\n");
    } else {
        out.push_str(", and name that handle in `supersedes` to revise it (");
        out.push_str(&named.join(", "));
        out.push_str(").\n\n");
    }
}

fn push_conditional_revision(out: &mut String, s: Surface) {
    if s.remember || s.derive || s.interpret || s.episode_commit {
        out.push_str(
            "## Conditional revision\n\n`if_head: true` beside `supersedes` admits the write only \
             while the version named there is the head, the newest live version of its series. \
             Otherwise nothing is written and `head_moved` names the head: read it before you \
             revise it.\n\n",
        );
    }
}

fn push_worked_example(out: &mut String, s: Surface) {
    if !(s.remember && s.derive) {
        return;
    }
    out.push_str("## Worked example: turning the wheel\n\n");
    let _ = writeln!(
        out,
        "1. **Observe.** `core_remember(title=..., body=...)` for each distinct thing that \
         happened → Facts `fact-a`, `fact-b`, `fact-c`. Tag consistently (domain + kind)."
    );
    let _ = writeln!(
        out,
        "2. **Abstract.** Once a pattern recurs across those Facts: \
         `core_derive(kind=\"Abstraction\", source_handles=[\"fact-a\",\"fact-b\",\"fact-c\"], …)` → \
         `abstraction-d`, with an `origin` entry to each Fact."
    );
    let _ = writeln!(
        out,
        "3. **Take a stance.** When your view genuinely shifts: \
         `core_derive(kind=\"Perspective\", source_handles=[\"abstraction-d\"], …)` → `perspective-e`."
    );
    if s.goal_set {
        out.push_str("4. **Wire intent.** `core_goal` action=set to record what to pursue");
        if s.goal_decompose {
            out.push_str("; action=decompose to break it down");
        }
        out.push_str(". ");
        out.push_str(match (s.goal_decompose, s.goal_mark_achieved) {
            (true, true) => {
                "Close children before their parent, then mark the parent achieved when its work \
                 is done."
            }
            (true, false) => "Close children before their parent.",
            (false, true) => "Mark the goal achieved when its work is done.",
            (false, false) => "",
        });
        out.push('\n');
    }
    out.push('\n');
}

/// The paragraphs of a dispatcher's guide whose action `advertised` holds, in
/// order: a caller is never taught an action it cannot run.
fn push_actions(out: &mut String, advertised: &BTreeSet<&str>, guide: &[(&str, String)]) {
    for (action, paragraph) in guide {
        if advertised.contains(action) {
            out.push_str(paragraph);
            out.push('\n');
        }
    }
}

/// The lifecycle actions' paragraphs, each keyed by its action's scope key.
fn goal_lifecycle_guide(s: Surface) -> Vec<(&'static str, String)> {
    use protocol_action as a;
    let schemas = if s.schemas {
        ", listed at `proxiima://schemas?kind=Goal`"
    } else {
        ""
    };
    vec![
        (
            a::CORE_GOAL_SET,
            format!(
                "- **set** creates an Active goal from a Goal schema (`schema_id`, e.g. \
                 `core/simple-text-v1`{schemas}; an omitted `schema_version` is the registered one), a `title`, a \
                 `text` and an optional `body` payload (`{{}}` by default). `evidence` cites \
                 supporting Facts or Abstractions by UUID; `motivated_by` names the exact \
                 Perspective versions behind the goal. An omitted `space` is the session default."
            ),
        ),
        (
            a::CORE_GOAL_MODIFY,
            "- **modify** changes an Active or InProgress goal. Send only what changes: an omitted \
             `title`, `text` or `schema_id` stays as it is, and a schema with a `body` of its own \
             needs the whole `body` on every modify. An \
             omitted `evidence` or `motivated_by` keeps the links the goal has, and kept evidence \
             is not read again; a list replaces them and an empty list removes them. An omitted \
             `space` is the Goal's owner."
                .to_owned(),
        ),
        (
            a::CORE_GOAL_START,
            "- **start** claims an Active goal as InProgress. The head-handle check enforces \
             compare-and-swap so concurrent callers cannot both start the same head. An omitted \
             `space` is the Goal's owner."
                .to_owned(),
        ),
        (
            a::CORE_GOAL_RELEASE,
            "- **release** returns an InProgress goal to Active. An omitted `space` is the Goal's \
             owner."
                .to_owned(),
        ),
        (
            a::CORE_GOAL_PAUSE,
            "- **pause** holds an Active or InProgress goal with a non-blank `reason` saying why: \
             `pending=keep` makes the scheduler hold the queued work and run it after a resume; \
             `pending=discard` drops it, ready or waiting to retry. Running work finishes either \
             way. An omitted `space` is the Goal's owner."
                .to_owned(),
        ),
        (
            a::CORE_GOAL_RESUME,
            "- **resume** takes a Paused goal back. An omitted `space` is the Goal's owner."
                .to_owned(),
        ),
        (
            a::CORE_GOAL_ABANDON,
            "- **abandon** ends an Active, InProgress or Paused goal and is refused while a child \
             goal is open. An omitted `space` is the Goal's owner."
                .to_owned(),
        ),
        (
            a::CORE_GOAL_MARK_ACHIEVED,
            "- **mark_achieved** closes an Active or InProgress goal and may cite completion \
             `evidence` (Fact or Abstraction UUIDs), added after the evidence the goal has. A \
             goal with child goals needs every child \
             Achieved or Abandoned, so close children before the parent. An omitted `space` is \
             the Goal's owner."
                .to_owned(),
        ),
        (
            a::CORE_GOAL_DECOMPOSE,
            "- **decompose** creates Active child Goals under `goal`, which must be an \
             Active or InProgress goal. A child \
             carries payload fields (`schema_id`, `schema_version`, `title`, `text`, `body`) and `evidence`; \
             `motivated_by`, `space` and `idempotency_key` belong to the call, and \
             each child's key derives from that key. The parent keeps its head; the reply holds \
             one head per child. A parent closes only after its children close. An omitted \
             `space` is the parent's owner."
                .to_owned(),
        ),
    ]
}

/// The sharing, publishing and binding actions' paragraphs.
fn goal_collaboration_guide() -> Vec<(&'static str, String)> {
    use protocol_action as a;
    vec![
        (
            a::CORE_GOAL_GRANT_ACCESS,
            "- **grant_access** gives a `subject` (a person or group UUID) bounded access: \
             `read_ceiling` is the published memory the guest reads, by kind (`None`, `Fact`, \
             `Abstraction`, `Perspective`), and the guest reads the Goal itself whatever it is; \
             `write_ceiling` is the Goal work memory the guest writes, by kind. `works_goals` \
             lets the guest edit the Goal's title, text and progress, and `manage` lets it \
             change the Goal's grants. A group's members hold the grant as their own role \
             allows, and a group grant carries no `manage`: it is refused. `expires_at` ends \
             the grant; omit it for one that does not expire."
                .to_owned(),
        ),
        (
            a::CORE_GOAL_REVOKE_ACCESS,
            "- **revoke_access** removes a subject's access.".to_owned(),
        ),
        (
            a::CORE_GOAL_PUBLISH,
            "- **publish** makes one exact memory version (`memory`) readable, with \
             `permitted_use` `Read` or `Fork`."
                .to_owned(),
        ),
        (
            a::CORE_GOAL_UNPUBLISH,
            "- **unpublish** withdraws that exact publication.".to_owned(),
        ),
        (
            a::CORE_GOAL_BIND_WORK,
            "- **bind_work** attaches the series of a `memory`, named by its own UUID or by any \
             version."
                .to_owned(),
        ),
        (
            a::CORE_GOAL_UNBIND_WORK,
            "- **unbind_work** removes that binding.".to_owned(),
        ),
    ]
}

fn push_goals(out: &mut String, s: Surface, advertised: &BTreeSet<&str>) {
    let (lifecycle, collaboration) = (goal_lifecycle_guide(s), goal_collaboration_guide());
    let any =
        |guide: &[(&str, String)]| guide.iter().any(|(action, _)| advertised.contains(action));
    let has_writes = s.goals && (any(&lifecycle) || any(&collaboration));
    if !has_writes && !s.has_goal_reads() {
        return;
    }
    out.push_str("## Goals\n\n");
    if has_writes {
        out.push_str(
            "`core_goal` writes a Goal and its lifecycle. Each `action` takes only the fields the \
             schema lists for it, and every field's bounds are in the schema. A lifecycle action \
             takes any UUID an answer gives for the Goal: that of the series stands for the \
             current version, and an older version is refused for a new request. `idempotency_key` is optional unless the schema requires it for the action; see Idempotency.\n\n",
        );
        push_actions(out, advertised, &lifecycle);
        if any(&collaboration) {
            out.push_str(
                "\nSharing, publishing and binding take the series or any version of a Goal as \
                 `goal`, and return the series:\n\n",
            );
            push_actions(out, advertised, &collaboration);
        }
    }
    if s.has_goal_reads() {
        if has_writes {
            out.push_str("\nReading goals uses MCP resources, not `core_goal`:\n\n");
        } else {
            out.push_str("Read accessible goals through MCP resources:\n\n");
        }
        if s.get_goals {
            let space_key = if s.memory_spaces {
                "a `core_memory_spaces` key"
            } else {
                "a space key"
            };
            let template = core_resource(protocol_resource::GOALS).uri_template;
            let _ = writeln!(
                out,
                "- `{template}` — list readable goal heads \
                 across accessible spaces. Use `include_text=true` for full rows with the head \
                 version UUID `goal`, prompt `text`, `space`, evidence, motivations and readiness. \
                 Filter with comma-separated \
                 `state` (`Active`, `InProgress`, `Paused`, `Achieved`, `Abandoned`; omit for all \
                 states) and optional `space` ({space_key} for a space you hold a role in; omit \
                 for all readable goals, including shared ones)."
            );
        }
        if s.get_goal {
            out.push_str(
                "- `proxiima://goal/{id}` — read one Goal's current head by its series `handle` \
                 or any version UUID, together with its readable `children` (decomposed \
                 sub-goals) and bound `work` series (each with its series `handle` and readable \
                 `head`).\n",
            );
        }
        if s.goal_surroundings {
            let template = core_resource(protocol_resource::GOAL_SURROUNDINGS).uri_template;
            let _ = writeln!(
                out,
                "- `{template}` — walk declared Goal and memory links in both directions around \
                 the current head (optional `version=head`). The default is one hop. Set \
                 `depth=2` through `8` to go further. Each page includes `children` and bound `work`."
            );
        }
        if s.goal_versions {
            out.push_str(
                "- `proxiima://goal/{id}/versions{?limit,cursor}` — the series' readable \
                 versions, newest first, each as at that version: its `evidence` is the evidence \
                 in force then, and `evidence_declared` pairs each handle with the version that \
                 put it in force (`declared_by`).\n",
            );
        }
    }
    out.push('\n');
}

fn push_episode_commit(out: &mut String, s: Surface) {
    if !s.episode_commit {
        return;
    }
    out.push_str("## Episode commit\n\n");
    out.push_str(
        "`core_episode_commit` writes one episode in a call: Facts (`remember`), an optional \
         Abstraction (`derive`), interpretation Perspectives (`stance`, each a `claim` over \
         `subjects`) and Active Goals (`goal`). Items in the call name each other by 0-based \
         keys: `remember:N`, `derive`, `stance:N`, `goal:N`. `derive`'s `source_handles` take \
         Facts or Abstractions by UUID, or a `remember:N` key; a stance's `subjects` take memory \
         UUIDs, `remember:N`, `derive` or an earlier `stance:N`; a goal's `evidence` takes a \
         Fact or Abstraction `<uuid>`, `remember:N` or `derive`, and its `motivated_by` exact \
         Perspective versions. `bind` links items to the call's write-act Fact by those keys; a \
         bound item must be new, and one that replays an existing write fails the call.\n\n",
    );
    out.push_str(
        "Each item's `idempotency_key` is unique among items of its kind and follows the rules \
         under Idempotency; `supersedes` revises a live agent-note Fact (`remember`) or a live \
         Abstraction (`derive`) and requires a new `idempotency_key`; with `if_head`, an item \
         whose series an earlier item of the call revises is refused as invalid input. Tags are \
         stored lowercase. A stance's `confidence` defaults to 80. `model_id` omitted records the \
         host-supplied one. `derive`'s `language` is a PostgreSQL text-search config (e.g. \
         `german`), an ISO 639 / BCP-47 code (e.g. `de`) or `auto`; omitted, the database \
         default. `space` applies to every item; omitted, the current owner.\n\n",
    );
}

fn push_search_arguments(out: &mut String, s: Surface) {
    if !s.search {
        return;
    }
    out.push_str("## Searching and listing\n\n");
    out.push_str(
        "`core_search_memories` defaults to relevance with a `query`. Omit `query` to list \
         memories newest first. A listing takes only recency order and no `mode`. A \
         listing's `skip` starts it after the newest `skip` memories it would list. `mode` \
         defaults to hybrid, which falls back to lexical search without embeddings; `semantic` \
         requires them. A `limit` above the page maximum is clamped. `supersession` is \
         `heads_only` (the default, the latest version of each memory) or `all` (older versions \
         too).\n\n",
    );
    let schemas = if s.schemas {
        " (ids at `proxiima://schemas`)"
    } else {
        ""
    };
    let _ = write!(
        out,
        "Filters: `kind` (omit for all kinds), `schema_id`{schemas}, \
         `exclude_schema_ids` (removed before paging), `tags` (matched in stored form, trimmed \
         and lowercased, so `Rust` and `rust` filter alike; empty means no tag filter) with \
         `tag_match` `any` or `all`, and `since` and `until` (inclusive RFC 3339 bounds). \
         Both, and recency, go by the day a memory is about: a Fact's `occurred_at`, when it \
         happened or was said, and any other memory's `created_at`. With `time_basis` set to \
         `created` they go by `created_at` alone: use it to take up what was stored since you \
         last read. Bounds accept up to nine fractional digits. `min_score` (0..=1, needs a query) is the raw relevance floor, applied to \
         either leg before hybrid fusion or to the sole leg in lexical or semantic mode. \
         `semantic_weight` (0..=1, default 0.5, needs a hybrid query) puts the complement on \
         the lexical leg.\n\n",
    );
    let _ = write!(
        out,
        "`neighbor_edges` adds one-hop pins (source, target, kind) touching the exact \
         result versions: `none` (default), `structural` (`origin` and `reference` pins), or \
         `all` (structural first, then session `read` pins). Each body is cut at \
         `body_max_chars` (default {}, larger values clamped): a cut body sets \
         `body_truncated=true`",
        proxiima_core::MAX_TEXT_CAP_CHARS
    );
    if let Some(read) = hydrate_read(s) {
        let _ = write!(out, ", and {read} returns the full text");
    }
    out.push_str(".\n\n");
    out.push_str("`spaces` ");
    if s.memory_spaces {
        out.push_str("takes keys from `core_memory_spaces`; ");
    } else {
        out.push_str("takes space keys; ");
    }
    out.push_str(
        "empty or omitted, the host chooses: to search one space, name it (`current` is this \
         session's space). `all_spaces: true`, `spaces` empty, searches all you may \
         read. Pass `next_cursor` as `cursor` for the next local page, even after an empty \
         page. Keep query, mode, filters, order, spaces, score arguments and `skip` unchanged. \
         `limit`, `body_max_chars` and `neighbor_edges` may vary. Other stores answer only on \
         the first page.\n\n\
         Check `omitted` on every page, even when `has_more` is `false`. At the relevance \
         depth limit, restart without `cursor` and narrow the query or set `order: \"recency\"`. \
         For exhaustive coverage, list directly on each store without `query` or `mode`.\n\n",
    );
}

fn push_upload(out: &mut String, s: Surface, advertised: &BTreeSet<&str>) {
    use protocol_action as a;
    if !s.upload {
        return;
    }
    let found = if s.search {
        ", which `core_search_memories` finds by file name"
    } else {
        ""
    };
    let guide = [
        (
            a::CORE_UPLOAD_PREPARE,
            "- **prepare** with `filename` (e.g. `handbuch.pdf`), `mime` (e.g. \
             `application/pdf`) and the exact `byte_len` mints the `PUT` and records the pending \
             upload. Send the bytes to the returned URL yourself."
                .to_owned(),
        ),
        (
            a::CORE_UPLOAD_COMPLETE,
            format!(
                "- **complete** with the `upload_id` from `prepare` verifies the uploaded length \
                 against `byte_len`, persists the canonical cited object and records the upload \
                 as a `core/upload-v1` Fact citing it{found}."
            ),
        ),
        (
            a::CORE_UPLOAD_ABORT,
            "- **abort** with the `upload_id` discards a pending upload and its pending object."
                .to_owned(),
        ),
    ];
    if !guide.iter().any(|(action, _)| advertised.contains(action)) {
        return;
    }
    out.push_str("## Uploading a file\n\n");
    out.push_str(
        "Artefact bytes never travel through a tool call: `core_upload` hands out a presigned \
         S3 `PUT` and records the arrival. `space` selects where the upload is recorded; \
         omitted, the current owner.\n\n",
    );
    push_actions(out, advertised, &guide);
    out.push('\n');
}

fn push_reading(out: &mut String, s: Surface) {
    if !(s.search || s.recall || s.get_memories || s.has_goal_reads() || s.impact || s.conversation)
    {
        return;
    }
    out.push_str("## Reading: which surface first\n\n");
    let mut n = 1u8;
    if s.recall {
        let search_first = if s.search {
            " A sketch is cut short: search before you rely on one. When `has_more`, a search over \
             the same spaces with `schema_id: \"core/utterance-v1\"` pages through the matches, \
             one wording at a time (`all_spaces: true` where you named none)."
        } else {
            ""
        };
        let _ = writeln!(
            out,
            "{n}. `core_recall` — cue packet (`query` ∪ `subjects`): query matches come from \
             every space you may read, or from the one you name, up to two newer memories near \
             the best two, two that share a name with the best, and the Goals it finds, in any `state`; `kind: \"Goal\"` shows \
             Goals alone. The subjects' Perspectives and other Active or InProgress Goals come \
             from the selected space (default `current`, echoed in `space`). Each sketch's \
             `space` names its own home; `text`, where it says more, is the start of a memory or, \
             of a long one, the passage that matches, `…` where words are left out. This is how Self is retrieved. When query matches fill the packet, \
             the first eligible Goal motivated by a supplied current Perspective takes the last \
             of their slots, unless a Goal the query found stands there. Conversation \
             turns stand apart in `conversations`, newest first: the best few, up to two later ones near the best and two named in `said_later_near_this`.{search_first}"
        );
        n += 1;
    }
    if s.search {
        let _ = writeln!(
            out,
            "{n}. `core_search_memories` — precision search (tags/schema/words); neighbors default off. \
             With a `query`, conversation turns stand apart in `conversations.turns` and take no \
             memory's place; `schema_id: \"core/utterance-v1\"` pages them in `memories`, and a \
             listing keeps them there."
        );
        n += 1;
    }
    if s.get_memory {
        let _ = writeln!(
            out,
            "{n}. `proxiima://memory/{{id}}` — fetch one entity after search locates it; add \
             `?neighbor_edges=structural` for immediate authored edges (`all` adds `read` pins)."
        );
        n += 1;
    }
    if s.conversation {
        let _ = writeln!(
            out,
            "{n}. `proxiima://conversation?from=<memory>` — one conversation's turns in the \
             order they were said, from that turn on; `?id=<conversation_id>` starts at the \
             beginning (percent-encode `&` and `%`). Read on from a hit when the answer is beside \
             it. Follow `next_cursor` as `cursor`."
        );
        n += 1;
    }
    if s.think {
        let _ = writeln!(
            out,
            "{n}. `core_think` — paged pin walk (ancestors/descendants/episode_siblings; \
             `edges=structural` by default, `edges=all` adds `read` pins)."
        );
        n += 1;
    }
    if s.lineage {
        let _ = writeln!(
            out,
            "{n}. `proxiima://memory/{{id}}/lineage` — with `direction=ancestors&depth=1` its \
             `origin` edges name the memories a summary was made from; \
             `direction=descendants` reaches what was made from a memory (add `&edges=all` to \
             include `read` pins)."
        );
        n += 1;
    }
    push_goal_reading(out, s, &mut n);
    if s.why {
        let _ = writeln!(
            out,
            "{n}. `proxiima://memory/{{id}}/why` — why a decision was made: the sentences it \
             rests on that you may read, what it replaced and what came of it."
        );
        n += 1;
    }
    if s.impact {
        let _ = writeln!(
            out,
            "{n}. `proxiima://memory/{{id}}/impact` — Preview which local memories and current Goals rely on this exact version. Follow `next_cursor` for more links. The preview shows the readable head that would remain after forgetting."
        );
    }
    push_read_discovery(out, s);
}

fn push_read_discovery(out: &mut String, s: Surface) {
    if s.get_memories {
        out.push_str(
            "\nRead exact versions with `proxiima://memories?ids=…`. Add `&version=head` for the \
             latest readable version of each series.\n",
        );
    }
    out.push_str(
        "\nDiscover available reads with `resources/list` and `resources/templates/list`.",
    );
    if s.search || s.recall {
        out.push_str(
            " Semantic ranking needs embeddings; a space with no embedding client degrades to \
             lexical search. When the searched spaces score on different scales the result says \
             `ranking: \"rank\"`: compare `score` only within one `space`.",
        );
    }
    out.push_str("\n\n");
}

/// The Goal reads in the numbered reading order, continuing at `n`.
fn push_goal_reading(out: &mut String, s: Surface, n: &mut u8) {
    if s.get_goals {
        let _ = writeln!(
            out,
            "{n}. `proxiima://goals` — list readable goal heads across spaces or in one `space`, \
             optionally filtered by `state`. Add `include_text=true` for full rows."
        );
        *n += 1;
    }
    if s.get_goal {
        let _ = writeln!(
            out,
            "{n}. `proxiima://goal/{{id}}` — read one Goal's full prompt `text`, `evidence`, \
             `motivated_by`, `dependencies`, `children`, and bound `work` by series `handle` or \
             version UUID."
        );
        *n += 1;
    }
    if s.goal_surroundings {
        let depth: u8 = proxiima_core::ledger!(Proxiima.Goals.defaultSurroundingsDepth);
        let _ = writeln!(
            out,
            "{n}. `proxiima://goal/{{id}}/surroundings` — page through declared Goal and memory \
             links in both directions, {depth} hop by default (`depth`, `limit`, `cursor`, \
             optional `version=head`)."
        );
        *n += 1;
    }
    if s.goal_versions {
        let _ = writeln!(
            out,
            "{n}. `proxiima://goal/{{id}}/versions` — a Goal's versions, newest first, each with \
             the evidence in force at it and the version that put each handle in force \
             (`limit`, `cursor`)."
        );
        *n += 1;
    }
}

fn push_consolidating(out: &mut String, s: Surface) {
    if !s.derive {
        return;
    }
    out.push_str("## Consolidating\n\n");
    out.push_str(
        "**Supersede only a real change.** Pass `supersedes` when the earlier Abstraction or \
         Perspective no longer holds: a state or policy that changed, said outright or implied \
         by a new state that cannot stand beside the old one. Name the earlier state in the \
         replacement's body, so a question framed around it still finds the replacement: \
         \"deploys now go out on Thursdays; until March they went out on Fridays\". Evidence \
         that only adds to a conclusion gets an Abstraction of its own beside it, or nothing.\n\n",
    );
    out.push_str(
        "**Many categories, one Abstraction each.** When a session captures many distinct \
         categories, rules or entities, derive one Abstraction per category, grounded in the \
         Facts that define or exemplify it, then one compact Perspective over those \
         Abstractions as the overview. A search finds each category on its own, and the \
         overview leads to all of them; one Abstraction listing every category would be found \
         for any of them and ground none.\n\n",
    );
}

fn push_tiered_recall(out: &mut String, s: Surface) {
    if !s.search {
        return;
    }
    out.push_str("## Recall in tiers\n\n");
    out.push_str(
        "**Facts and derived memories in separate lanes.** Abstractions and Perspectives match \
         a question's words more broadly than the dated Facts under them, so in one small \
         `limit` they push those Facts out. Search each `kind` on its own — one \
         `core_search_memories` call with `kind: \"Fact\"`, one with `kind: \"Abstraction\"`, \
         and one with `kind: \"Perspective\"` when a stance matters — each with its own \
         bounded `limit`. When time matters, read the Facts in the order they occurred \
         (`occurred_at`; an imported Fact's `created_at` is only when it was written): a \
         later Fact may change what an earlier one said. The current Abstractions and \
         Perspectives, which a search returns by default, are the reconciled synthesis over \
         them.\n\n",
    );
    if let (true, Some(read)) = (s.lineage, hydrate_read(s)) {
        let _ = write!(
            out,
            "**Ground a summary in its Facts.** An Abstraction keeps a conclusion and often \
             drops the exact names, numbers and dates of the Facts it was made from, and a \
             similarity search often misses those Facts. When a retrieved Abstraction bears on \
             a multi-step or detail-sensitive question, read \
             `proxiima://memory/{{id}}/lineage?direction=ancestors&depth=1` and take the targets \
             of the `origin` edges whose source is that Abstraction: the memories it was made \
             from. Hydrate the readable Fact targets (no `status`) the search did not \
             return, through {read}. Keep it bounded: the top two or three Abstractions, \
             about five to ten extra Facts. Example: \"the team moved deploys to Thursdays\" \
             says when; its Facts say which release moved and who decided.\n\n"
        );
    }
}

fn push_conversations(out: &mut String, s: Surface) {
    let reads = match (s.search, s.recall) {
        (true, true) => {
            "A `core_search_memories` query without `schema_id` and a `core_recall` query show"
        }
        (true, false) => "A `core_search_memories` query without `schema_id` shows",
        (false, true) => "A `core_recall` query shows",
        (false, false) => return,
    };
    let _ = write!(
        out,
        "## What was said in another tool\n\n\
         {reads} matching turns in `conversations.turns`, apart from the memories. "
    );
    if s.search {
        out.push_str(
            "In search results, including listings, `schema_id: \"core/utterance-v1\"` identifies a \
             turn. Check `omitted` before grouping turns by `conversation_id` or attributing them. ",
        );
        if let Some(read) = hydrate_read(s) {
            let _ = write!(
                out,
                "If `turn` is missing, read that exact version at {read}. "
            );
        }
        out.push_str(
            "If `turn` is unavailable, report the gap and ask for exact read access before using it. ",
        );
    }
    out.push_str(
        "Read `speaker`, `tool` and `said_at` from `turn`. Name the tool and day \
         when known, as in \"You told Codex on 16 December that …\". A `null` value is unknown. \
         Leave it out. `created_at` is only when the turn was stored, and so is `occurred_at` \
         where `said_at` is `null`. When turns disagree, the one with the latest `said_at` \
         holds. `copies` names the other turns that store the same message.",
    );
    if s.recall {
        out.push_str(
            " In a recall `said_later_near_this` names a later turn that may have changed what \
             this one says.",
        );
    }
    if s.conversation {
        out.push_str(
            " The answer can stand beside the turn that matched: read on from it with \
             `proxiima://conversation?from=<memory>`.",
        );
    }
    out.push_str("\n\n");
}

/// The first step of a forget.
fn push_finding_every_version(out: &mut String, s: Surface) {
    out.push_str(
        "1. **Find every version that holds the subject.** Search the requested `spaces` for \
         each word of its name, one call per word, with `mode: \"lexical\"`, \
         `order: \"recency\"` and `supersession: \"all\"`: this lists every version that has \
         the word, with no depth limit. In a call of several words a filler word, as `Will` is, \
         counts for nothing. Send the same calls with `schema_id: \"core/utterance-v1\"` for \
         the conversation turns, and take the memories that a turn's `copies` name too. Search \
         every other name and spelling the same way, also those the hits show. Then look for \
         what says it in other words: one search per `kind` (`Fact`, `Abstraction`, \
         `Perspective`) with `supersession: \"all\"`, without `mode` and `order`",
    );
    if s.conversation {
        out.push_str(
            ", and the replies after each turn you found, in each copy's conversation \
             (`proxiima://conversation?from=<memory>`)",
        );
    }
    out.push_str(
        ". Other words, a misspelt name or one glued into a longer word can still stay \
         unfound. Only a listing with `supersession: \"all\"` and neither `query` nor `mode` \
         shows everything, and it reads the whole space: keep it for a small space, for a \
         subject that no word names, or for a user who asks for it, and otherwise say what \
         may be left. Where `stores` is offered, select this store alone. Follow every \
         `next_cursor`, even after an empty page. Check `omitted` even when `has_more` is \
         `false` and recover missing details before forgetting anything. Keep the later \
         replies that repeated the subject in other words",
    );
    if let Some(read) = hydrate_read(s) {
        let _ = write!(
            out,
            ", and read each candidate whole, title and tags included, through {read}"
        );
    }
    out.push_str(".\n");
}

fn push_forgetting(out: &mut String, s: Surface) {
    if !(s.forget && s.search && s.lineage) {
        return;
    }
    out.push_str("## Forgetting a subject\n\n");
    out.push_str(
        "`core_forget` hides one memory version from search, recall, walks and other stores \
         until it is restored; it erases nothing. It reaches neither the memory's other \
         versions, as forgetting a head makes the newest version left the head again, nor what \
         was made from it: an Abstraction over a forgotten Fact stays readable, its body may \
         still say what the Fact said, and its lineage shows the Fact as `forgotten`. A walk \
         stops at a forgotten memory, so find everything before you forget anything:\n\n",
    );
    push_finding_every_version(out, s);
    out.push_str(
        "2. **Walk what grew from them.** For each memory from step 1 read \
         `proxiima://memory/{id}/lineage?direction=descendants&edges=all` and follow \
         `next_cursor` until \
         it is absent. The walk goes three hops unless `depth` asks for more, at most eight, so \
         walk again from each memory at the last depth reached, skipping memories already \
         seen. With `edges=all`, it reaches what was made from a memory (`origin`) and what was \
         written after \
         reading it (`read`), across every readable space: keep only memories in the requested \
         spaces whose content carries the subject, and note any match outside those spaces to \
         report apart. It does not follow `reference` pins, so an interpretation whose text \
         omits the subject is not on it: ",
    );
    if s.get_memory {
        out.push_str(
            "`proxiima://memory/{id}?neighbor_edges=structural` lists a memory's inbound \
             `reference` \
             edges, but only as a newest-first sample; for complete coverage enumerate every \
             Perspective version in the requested spaces (`kind: \"Perspective\"`, \
             `supersession: \"all\"`, `order: \"recency\"`) and read each one with \
             `?neighbor_edges=structural`, as its own `reference` edges name every subject it has",
        );
    } else {
        out.push_str(
            "for complete coverage enumerate every Perspective version in the requested spaces \
             (`kind: \"Perspective\"`, `supersession: \"all\"`, `order: \"recency\"`) and read \
             each one's `proxiima://memory/{id}/lineage?direction=ancestors&depth=1` across \
             every `next_cursor` page for `reference` edges pointing to a target",
        );
    }
    out.push_str(".\n");
    out.push_str(
        "3. **Record what each rests on.** Before forgetting, note for every Abstraction and \
         Perspective you will forget its `space` and its grounds: every target of its `origin` \
         edges (`proxiima://memory/{id}/lineage?direction=ancestors&depth=1`, following \
         `next_cursor` through every page), or an interpretation's subjects (`reference` edges \
         from the same paged walk",
    );
    if s.get_memory {
        out.push_str(" or `?neighbor_edges=structural`");
    }
    out.push_str(").\n");
    out.push_str(
        "4. **Forget them.** For each requested writable space make one `core_forget` with \
         that `space` and the list of every selected memory that lives in it, or one for every \
         100. `refused` names those it left and why. A match in another store, \
         outside the requested spaces, or in a space you cannot write is not yours to forget: \
         report it apart from what you forgot.\n",
    );
    push_forget_replacement(out, s);
    push_forget_goals(out, s);
    if s.retracted_grounds {
        out.push_str(
            "\nTo audit existing live heads whose direct grounds were already forgotten or \
             erased (for example during consolidation or after a partial forget), read \
             `proxiima://memories/retracted-grounds` (optional `space`, `kind`, `limit`, \
             `cursor`). Each entry names its readable `forgotten` ground UUIDs, counts any \
             `erased` grounds without identities, and reports total `grounds`. Detection is \
             one hop: forgetting a stale head surfaces any downstream head that rested on it \
             on the next pass, while superseding leaves the older version live.\n",
        );
    }
    out.push('\n');
}

fn push_undo_forget(out: &mut String, s: Surface) {
    if !s.undo_forget {
        return;
    }
    out.push_str(
        "## Undoing a forget\n\n\
         To bring back what was forgotten, also in an earlier session, find it in \
         `proxiima://memories/forgotten` (last forgotten first; page with `cursor`) by title, \
         kind and time, since not every entry has a title, and name the `memory` of each in one \
         `core_restore`, or one for every 100. \
         Read that list only when the user asks what was forgotten or wants it back.\n\n",
    );
}

fn push_forget_goals(out: &mut String, s: Surface) {
    if !s.get_goals {
        return;
    }
    out.push_str(
        "\n**Goals can hold the subject too.** Read every page of \
         `proxiima://goals?include_text=true` and look for it in each title, text and the \
         `reason` or `note` of `change`.",
    );
    if s.goal_versions {
        out.push_str(
            " The list shows the current version alone: where an earlier one may hold the \
             subject, read `proxiima://goal/{id}/versions`.",
        );
    }
    out.push_str(
        " `core_forget` with a Goal's `handle` hides an Achieved or Abandoned Goal whole: every \
         version of it, and to its guests the memories they read through it.",
    );
    if s.goal_replace {
        out.push_str(
            " A Goal that is still open has to end first, because its earlier versions keep the \
             subject whatever `modify` writes. Where the user still wants what it asks for, \
             `core_goal` `set` a new one without the subject; then `abandon` the old one, its \
             open children before it, and forget it. Ask the user before you end a Goal they did \
             not name. Where the refusal of `core_forget` names open Goals that wait on it, \
             `modify` their `prerequisites` and forget it then.",
        );
    } else {
        out.push_str(" A Goal that is still open cannot be forgotten: name it to the user.");
    }
    out.push('\n');
}

fn push_forget_replacement(out: &mut String, s: Surface) {
    if !(s.derive || s.interpret) {
        return;
    }
    match (s.derive, s.interpret) {
        (true, true) => out.push_str(
            "5. **Replace what still holds.** For each forgotten Abstraction or Perspective in \
             the requested spaces whose recorded grounds still support it without the subject, \
             write a fresh one in the same `space` over the surviving grounds only, Abstractions \
             before the Perspectives that may rest on them: `core_derive` for an Abstraction, or \
             for a Perspective over Abstractions; `core_interpret` over the surviving subjects \
             for an interpretation.",
        ),
        (true, false) => out.push_str(
            "5. **Replace what still holds.** For each forgotten Abstraction or derived \
             Perspective in the requested spaces whose recorded origins still support it without \
             the subject, write a fresh one in the same `space` over the surviving origins only, \
             Abstractions before the Perspectives that may rest on them: `core_derive` for an \
             Abstraction, or for a derived Perspective over Abstractions.",
        ),
        (false, true) => out.push_str(
            "5. **Replace what still holds.** For each forgotten interpretation in the requested \
             spaces whose recorded subjects still support it without the subject, write a fresh \
             one in the same `space` with `core_interpret` over the surviving subjects only.",
        ),
        (false, false) => unreachable!(),
    }
    out.push_str(
        " Keep the subject out of its title, body and tags, and never send a forgotten memory's \
         content again: under its old key it replays and stays forgotten, under a new key it is \
         a live copy. Use no `supersedes`, which takes only a live memory. What no surviving \
         ground supports stays forgotten.\n",
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What a caller who may run every action advertises: each tool id and
    /// the scope key of each of its core actions.
    fn with_actions(tools: BTreeSet<&'static str>) -> BTreeSet<&'static str> {
        let actions = proxiima_core::all_core_actions()
            .filter(|meta| tools.contains(meta.tool))
            .map(|meta| meta.scope_key)
            .collect::<Vec<_>>();
        tools.into_iter().chain(actions).collect()
    }

    fn full_tool_set() -> BTreeSet<&'static str> {
        with_actions(
            [
                RememberTool::NAME,
                DeriveTool::NAME,
                InterpretTool::NAME,
                SearchMemoriesTool::NAME,
                RecallTool::NAME,
                ThinkTool::NAME,
                CoreGoalTool::NAME,
            ]
            .into_iter()
            .collect(),
        )
    }

    fn full_resource_set() -> BTreeSet<&'static str> {
        [
            protocol_resource::MEMORY,
            protocol_resource::MEMORIES,
            protocol_resource::MEMORY_RETRACTED_GROUNDS,
            protocol_resource::MEMORY_FORGOTTEN,
            protocol_resource::MEMORY_LINEAGE,
            protocol_resource::MEMORY_IMPACT,
            protocol_resource::CONVERSATION,
            protocol_resource::MEMORY_WHY,
            protocol_resource::GOALS,
            protocol_resource::GOAL,
            protocol_resource::GOAL_SURROUNDINGS,
            protocol_resource::GOAL_VERSIONS,
            protocol_resource::SCHEMAS,
            protocol_resource::HOW_TO,
        ]
        .into_iter()
        .collect()
    }

    #[test]
    fn instructions_name_the_guide_only_when_its_resource_is_advertised() {
        let tools = full_tool_set();
        let mut resources = full_resource_set();
        assert!(build_instructions(&tools, &resources).contains(HOW_TO_URI));
        resources.remove(protocol_resource::HOW_TO);
        assert!(!build_instructions(&tools, &resources).contains(HOW_TO_URI));
    }

    /// A caller who can take a sentence back and not share one is told of the
    /// one and not of the other.
    #[test]
    fn share_guide_names_the_served_actions_alone() {
        let resources = full_resource_set();
        for (served, named) in [
            (
                &["share", "give", "take_back"][..],
                &["`share`", "`give` adds", "`take_back`"][..],
            ),
            (&["share", "give"], &["`share`", "`give` adds"]),
            (&["share", "take_back"], &["`share`", "`take_back`"]),
            (&["take_back"], &["`take_back`"]),
            (&[], &[]),
        ] {
            let mut tools = whole_surface();
            tools.retain(|key| {
                key.strip_prefix("core_share:")
                    .is_none_or(|action| served.contains(&action))
            });
            let guide = how_to_markdown(&tools, &resources);
            assert_eq!(
                guide.contains("1. `core_preview_share`"),
                served.contains(&"share"),
                "{served:?}"
            );
            tools.remove(CorePreviewShareTool::NAME);
            let blind = how_to_markdown(&tools, &resources);
            assert!(!blind.contains("preview_share"), "{served:?}");
            assert_eq!(
                blind.contains("1. Show the user every sentence"),
                served.contains(&"share"),
                "{served:?}"
            );
            for text in ["`share`", "`give` adds", "`take_back`"] {
                assert_eq!(
                    guide.contains(text),
                    named.contains(&text),
                    "{served:?}: {text}"
                );
            }
            assert_eq!(guide.contains("`core_share`"), !served.is_empty());
        }
    }

    /// A `memory`-style profile that keeps authoring + retrieval but, for the
    /// sake of the test, has had goal tools denied.
    fn memory_minus_goals_tool_set() -> BTreeSet<&'static str> {
        [
            RememberTool::NAME,
            DeriveTool::NAME,
            InterpretTool::NAME,
            SearchMemoriesTool::NAME,
            RecallTool::NAME,
            ThinkTool::NAME,
        ]
        .into_iter()
        .collect()
    }

    fn memory_minus_goals_resource_set() -> BTreeSet<&'static str> {
        let mut resources = full_resource_set();
        resources.remove(protocol_resource::GOALS);
        resources.remove(protocol_resource::GOAL);
        resources.remove(protocol_resource::GOAL_SURROUNDINGS);
        resources.remove(protocol_resource::GOAL_VERSIONS);
        resources
    }

    /// Every tool id the generated texts can name.
    const NAMEABLE_TOOLS: [&str; 17] = [
        "core_remember",
        "core_decide",
        "core_preview_share",
        "core_share",
        "core_record_utterance",
        "core_record_utterance_batch",
        "core_derive",
        "core_interpret",
        "core_search_memories",
        "core_recall",
        "core_think",
        "core_goal",
        "core_memory_spaces",
        "core_forget",
        "core_restore",
        "core_episode_commit",
        "core_upload",
    ];

    /// The whole surface, every nameable tool advertised.
    fn whole_surface() -> BTreeSet<&'static str> {
        with_actions(NAMEABLE_TOOLS.into_iter().collect())
    }

    /// The list of what was forgotten is taught to whoever has it and the restore,
    /// whatever else they have.
    #[test]
    fn undoing_a_forget_needs_the_restore_and_its_list_alone() {
        const LIST: &str = "proxiima://memories/forgotten";
        let restore = || BTreeSet::from([RestoreTool::NAME]);
        let list = || BTreeSet::from([protocol_resource::MEMORY_FORGOTTEN]);
        for (tools, resources, taught) in [
            (restore(), list(), true),
            (whole_surface(), full_resource_set(), true),
            (BTreeSet::new(), list(), false),
            (restore(), BTreeSet::new(), false),
        ] {
            let guide = how_to_markdown(&tools, &resources);
            assert_eq!(guide.contains(LIST), taught, "{tools:?} {resources:?}");
        }
    }

    #[test]
    fn if_head_is_taught_only_beside_a_tool_that_takes_it() {
        let taught = |tool| {
            let tools = with_actions(BTreeSet::from([tool]));
            how_to_markdown(&tools, &full_resource_set()).contains("`if_head: true`")
        };
        for tool in [
            RememberTool::NAME,
            DeriveTool::NAME,
            InterpretTool::NAME,
            EpisodeCommitTool::NAME,
        ] {
            assert!(taught(tool), "{tool}");
        }
        assert!(!taught(SearchMemoriesTool::NAME));
    }

    #[test]
    fn goal_lookup_offers_full_rows_with_only_the_list() {
        let guide = how_to_markdown(
            &BTreeSet::new(),
            &BTreeSet::from([protocol_resource::GOALS]),
        );
        let row = guide
            .lines()
            .find(|line| line.starts_with("| List or read goals"))
            .expect("goal lookup");
        assert!(row.contains("proxiima://goals?include_text=true"), "{row}");
        assert!(!guide.contains("proxiima://goal/"));
        assert!(!row.contains("children"));

        let links = how_to_markdown(
            &BTreeSet::new(),
            &BTreeSet::from([protocol_resource::GOAL_SURROUNDINGS]),
        );
        assert!(!links.contains("proxiima://goals"));
        assert!(!links.contains("prompt text"));
    }

    #[test]
    fn missing_turn_guidance_uses_only_advertised_exact_reads() {
        let search = BTreeSet::from([SearchMemoriesTool::NAME]);
        let recovery = "read that exact version at `proxiima://memor";
        for read in [
            None,
            Some(protocol_resource::MEMORY),
            Some(protocol_resource::MEMORIES),
        ] {
            let resources = read.into_iter().collect();
            let guide = how_to_markdown(&search, &resources);
            assert!(guide.contains("ask for exact read access"));
            assert_eq!(guide.contains(recovery), read.is_some(), "{read:?}");
        }
        let recall = how_to_markdown(&BTreeSet::from([RecallTool::NAME]), &full_resource_set());
        assert!(!recall.contains(recovery));
        assert!(!recall.contains("ask for exact read access"));
    }

    /// An action the caller may not run is taught nowhere, and a resource
    /// that is not served is linked nowhere; the actions beside it stay.
    #[test]
    fn a_guide_follows_the_advertised_actions_and_resources() {
        let resources = full_resource_set();
        for (hidden, kept) in [
            ("core_goal:revoke_access", "grant_access"),
            ("core_goal:decompose", "mark_achieved"),
            ("core_upload:abort", "**complete**"),
        ] {
            let mut tools = whole_surface();
            assert!(tools.remove(hidden), "{hidden}");
            let how_to = how_to_markdown(&tools, &resources);
            let (_, action) = hidden.split_once(':').unwrap();
            assert!(!how_to.contains(&format!("**{action}**")), "{hidden}");
            assert!(how_to.contains(kept), "{kept}");
        }
        let mut tools = whole_surface();
        for action in proxiima_core::all_core_actions()
            .filter(|meta| meta.tool == CoreGoalTool::NAME)
            .map(|meta| meta.scope_key)
        {
            tools.remove(action);
        }
        tools.remove(CoreGoalTool::NAME);
        // Without write actions, goal read resources still populate `## Goals`
        // without naming `core_goal`; removing those resources too drops `## Goals`.
        let mut read_only_goal_resources = resources.clone();
        read_only_goal_resources.remove(protocol_resource::GOAL_SURROUNDINGS);
        read_only_goal_resources.remove(protocol_resource::GOAL_VERSIONS);
        let read_only_how_to = how_to_markdown(&tools, &read_only_goal_resources);
        assert!(read_only_how_to.contains("## Goals"));
        assert!(read_only_how_to.contains("proxiima://goals"));
        assert!(read_only_how_to.contains("proxiima://goal/{id}"));
        assert!(!read_only_how_to.contains("core_goal"));
        assert!(!read_only_how_to.contains("proxiima://goal/{id}/surroundings"));

        // A goals-read-only caller sees the reading guide without search-ranking prose.
        let goals_only_how_to = how_to_markdown(&BTreeSet::new(), &read_only_goal_resources);
        assert!(goals_only_how_to.contains("## Reading: which surface first"));
        assert!(goals_only_how_to.contains("proxiima://goals"));
        assert!(!goals_only_how_to.contains("Semantic ranking"));

        let mut without_goal_resources = resources.clone();
        without_goal_resources.remove(protocol_resource::GOALS);
        without_goal_resources.remove(protocol_resource::GOAL);
        without_goal_resources.remove(protocol_resource::GOAL_SURROUNDINGS);
        without_goal_resources.remove(protocol_resource::GOAL_VERSIONS);
        assert!(!how_to_markdown(&tools, &without_goal_resources).contains("## Goals"));

        for (hidden_key, hidden_uri, kept_uri) in [
            (
                protocol_resource::GOALS,
                "proxiima://goals",
                "proxiima://goal/{id}",
            ),
            (
                protocol_resource::GOAL,
                "`proxiima://goal/{id}`",
                "proxiima://goals",
            ),
            (
                protocol_resource::GOAL_SURROUNDINGS,
                "proxiima://goal/{id}/surroundings",
                "`proxiima://goal/{id}`",
            ),
            (
                protocol_resource::GOAL_VERSIONS,
                "proxiima://goal/{id}/versions",
                "`proxiima://goal/{id}`",
            ),
        ] {
            let mut trimmed = resources.clone();
            assert!(trimmed.remove(hidden_key), "{hidden_key}");
            let instructions = build_instructions(&whole_surface(), &trimmed);
            let how_to = how_to_markdown(&whole_surface(), &trimmed);
            for (what, text) in [("instructions", &instructions), ("how-to", &how_to)] {
                assert!(
                    !text.contains(hidden_uri),
                    "{what} leaked {hidden_uri} when {hidden_key} was hidden"
                );
            }
            // Goal reads are taught by the how-to; the instructions point to it.
            assert!(
                how_to.contains(kept_uri),
                "how-to dropped {kept_uri} when only {hidden_key} was hidden"
            );
        }

        let mut served = resources.clone();
        assert!(how_to_markdown(&whole_surface(), &served).contains("proxiima://schemas"));
        served.remove(protocol_resource::SCHEMAS);
        assert!(!how_to_markdown(&whole_surface(), &served).contains("proxiima://schemas"));
        assert!(
            how_to_markdown(&whole_surface(), &served)
                .contains("proxiima://memories/retracted-grounds")
        );
        served.remove(protocol_resource::MEMORY_RETRACTED_GROUNDS);
        assert!(
            !how_to_markdown(&whole_surface(), &served)
                .contains("proxiima://memories/retracted-grounds")
        );
    }

    /// A tool that is not advertised is named by neither text, whichever one
    /// it is: no sentence, table row or example recommends what the caller
    /// cannot call. (A literal tool name outside a gate fails here.)
    #[test]
    fn a_tool_that_is_not_advertised_is_named_nowhere() {
        let resources = full_resource_set();
        for hidden in NAMEABLE_TOOLS {
            let mut tools = whole_surface();
            tools.remove(hidden);
            let instructions = build_instructions(&tools, &resources);
            let how_to = how_to_markdown(&tools, &resources);
            assert!(!instructions.is_empty(), "{hidden}");
            for (what, text) in [("instructions", &instructions), ("how-to", &how_to)] {
                assert!(
                    !text
                        .split(|ch: char| !ch.is_ascii_alphanumeric() && ch != '_')
                        .any(|name| name == hidden),
                    "{what} names {hidden} without it being advertised"
                );
            }
        }
    }

    /// A recall returns sketches, so a client that never opens the how-to still
    /// needs the address of the whole text, and only one its host serves.
    #[test]
    fn the_instructions_say_how_to_read_a_memory_whole_where_it_can_be_read() {
        const WHOLE: &str = "Read a memory whole at ";
        let without = |hidden: &[&str]| {
            let mut resources = full_resource_set();
            for uri in hidden {
                assert!(resources.remove(uri), "{uri}");
            }
            build_instructions(&whole_surface(), &resources)
        };
        let (one, many) = (protocol_resource::MEMORY, protocol_resource::MEMORIES);
        for (hidden, read) in [
            (&[][..], "`proxiima://memories?ids=…`. "),
            (&[one], "`proxiima://memories?ids=…`. "),
            (&[many], "`proxiima://memory/{id}`. "),
        ] {
            let text = without(hidden);
            assert!(text.contains(&format!("{WHOLE}{read}")), "{text}");
        }
        let text = without(&[one, many]);
        assert!(!text.contains(WHOLE), "{text}");
        assert!(!text.contains("proxiima://memor"), "{text}");
    }

    /// An action needs the surface that takes it: replacement steps follow
    /// `core_derive` and `core_interpret` independently, and memory-read URIs
    /// follow the advertised single/batch read resources in both texts.
    #[test]
    fn a_step_is_asked_for_only_where_its_surface_is_advertised() {
        let hydrate_steps = ["Ground a summary in its Facts", "read each candidate whole"];
        let texts = |tools: &BTreeSet<&str>, resources: &BTreeSet<&str>| {
            build_instructions(tools, resources) + &how_to_markdown(tools, resources)
        };
        let whole = texts(&whole_surface(), &full_resource_set());
        assert!(whole.contains("Replace what still holds"));
        for step in hydrate_steps {
            assert!(whole.contains(step), "{step}");
        }

        // Interpret-only: `core_derive` hidden, `core_interpret` still advertised.
        let mut interpret_only_tools = whole_surface();
        interpret_only_tools.remove(DeriveTool::NAME);
        let interpret_only = texts(&interpret_only_tools, &full_resource_set());
        assert!(interpret_only.contains("`core_forget`"));
        assert!(interpret_only.contains("Replace what still holds"));
        assert!(interpret_only.contains("`core_interpret`"));
        assert!(!interpret_only.contains("derive replacements"));
        assert!(!interpret_only.contains("derive or interpret"));
        assert!(!interpret_only.contains("`core_derive`"));

        // Derive-only: `core_interpret` hidden, `core_derive` still advertised.
        let mut derive_only_tools = whole_surface();
        derive_only_tools.remove(InterpretTool::NAME);
        let derive_only = texts(&derive_only_tools, &full_resource_set());
        assert!(derive_only.contains("Replace what still holds"));
        assert!(derive_only.contains("Abstraction or derived Perspective"));
        assert!(!derive_only.contains("`core_interpret`"));

        // Neither derive nor interpret: replacement step disappears completely.
        let mut neither_tools = whole_surface();
        neither_tools.remove(DeriveTool::NAME);
        neither_tools.remove(InterpretTool::NAME);
        let neither = texts(&neither_tools, &full_resource_set());
        assert!(neither.contains("`core_forget`"));
        assert!(!neither.contains("Replace what still holds"));
        assert!(!neither.contains("replacements"));

        // A Goal is looked at where the list is advertised, and replaced where its
        // tool is.
        let replace = "`set` a new one without the subject";
        assert!(whole.contains("**Goals can hold the subject too.**"));
        assert!(whole.contains(replace));
        for hidden in [
            CoreGoalTool::NAME,
            protocol_action::CORE_GOAL_MODIFY,
            protocol_action::CORE_GOAL_SET,
            protocol_action::CORE_GOAL_ABANDON,
        ] {
            let mut tools = whole_surface();
            assert!(tools.remove(hidden), "{hidden}");
            let read_only = texts(&tools, &full_resource_set());
            assert!(read_only.contains("**Goals can hold the subject too.**"));
            assert!(!read_only.contains(replace), "{hidden}");
        }
        let mut no_versions = full_resource_set();
        no_versions.remove(protocol_resource::GOAL_VERSIONS);
        assert!(!texts(&whole_surface(), &no_versions).contains("proxiima://goal/{id}/versions"));
        let mut no_goal_list = full_resource_set();
        no_goal_list.remove(protocol_resource::GOALS);
        assert!(!texts(&whole_surface(), &no_goal_list).contains("Goals can hold"));

        // Single-read hidden, batch-read advertised: never names single-memory URI,
        // uses batch URI in both space guidance and grounding, and uses ancestor walk
        // for interpretation discovery.
        let mut batch_only = full_resource_set();
        batch_only.remove(protocol_resource::MEMORY);
        let with_batch_only = texts(&whole_surface(), &batch_only);
        assert!(
            space_key_guidance(Surface::from_advertised(&whole_surface(), &batch_only))
                .contains("hydrate memories by reading `proxiima://memories?ids=…`")
        );
        assert!(with_batch_only.contains("`proxiima://memories?ids=…`"));
        assert!(with_batch_only.contains("enumerate every Perspective version"));
        assert!(!with_batch_only.contains("`proxiima://memory/{id}`"));
        assert!(!with_batch_only.contains("?neighbor_edges=structural"));

        // Batch-read hidden, single-read advertised: never names batch URI, uses single URI
        // in space guidance directly.
        let mut single_only = full_resource_set();
        single_only.remove(protocol_resource::MEMORIES);
        let with_single_only = texts(&whole_surface(), &single_only);
        assert!(
            space_key_guidance(Surface::from_advertised(&whole_surface(), &single_only))
                .contains("hydrate a memory by reading `proxiima://memory/{id}`")
        );
        assert!(with_single_only.contains("hydrate a memory by reading `proxiima://memory/{id}`"));
        assert!(!with_single_only.contains("`proxiima://memories?ids=…`"));

        // Neither read advertised: neither read URI appears anywhere, including space guidance.
        let mut no_reads = full_resource_set();
        no_reads.remove(protocol_resource::MEMORY);
        no_reads.remove(protocol_resource::MEMORIES);
        let without_reads = texts(&whole_surface(), &no_reads);
        assert!(
            !space_key_guidance(Surface::from_advertised(&whole_surface(), &no_reads))
                .contains("hydrate")
        );
        assert!(without_reads.contains("## Forgetting a subject"));
        assert!(without_reads.contains("enumerate every Perspective version"));
        assert!(!without_reads.contains("`proxiima://memory/{id}`"));
        assert!(!without_reads.contains("`proxiima://memories?ids=…`"));
        assert!(!without_reads.contains("?neighbor_edges=structural"));
        assert!(!without_reads.contains("hydrate a memory by reading"));
        assert!(!without_reads.contains("hydrate memories by reading"));
        for step in hydrate_steps {
            assert!(!without_reads.contains(step), "{step}");
        }
    }

    const SPACES_CLAUSE_FULL: &str = "Use a returned `space` key in `core_remember`, \
        `core_record_utterance`, `core_record_utterance_batch`, `core_recall`, `core_search_memories`, `core_derive`, and \
        `core_interpret`; hydrate a memory by reading `proxiima://memory/{id}`.";

    /// With the whole surface the memory-spaces clause is the one the docs
    /// quote (docs/15 §MCP, docs/agent/quickstart.md), word for word.
    #[test]
    fn the_whole_surface_keeps_the_memory_spaces_clause() {
        let tools = whole_surface();
        let resources = full_resource_set();
        let instructions = build_instructions(&tools, &resources);
        let how_to = how_to_markdown(&tools, &resources);
        assert!(
            instructions.contains(
                "With several spaces, call `core_memory_spaces` before the first write and pass its \
                 `space` key. "
            ),
            "{instructions}"
        );
        assert!(
            how_to.contains(&format!(
                "## Memory spaces\n\nIn multi-space hosts, call `core_memory_spaces` before \
                 durable memory writes. {SPACES_CLAUSE_FULL} Omitted `space` preserves the \
                 current bound owner, except in a `core_recall` query, which then asks every \
                 space you may read. Space keys are selectors only;"
            )),
            "{how_to}"
        );
    }

    /// The `space` clause lists the advertised tools that take a `space`
    /// (`and` between two, a serial comma from three), and with none left is
    /// only the hydrate step.
    #[test]
    fn the_memory_spaces_clause_lists_what_is_advertised() {
        let resources = full_resource_set();
        for (tools, clause) in [
            (
                vec!["core_memory_spaces", "core_search_memories"],
                "Use a returned `space` key in `core_search_memories`; hydrate",
            ),
            (
                vec!["core_memory_spaces", "core_derive", "core_interpret"],
                "Use a returned `space` key in `core_derive` and `core_interpret`; hydrate",
            ),
            (
                vec![
                    "core_memory_spaces",
                    "core_remember",
                    "core_derive",
                    "core_search_memories",
                ],
                "Use a returned `space` key in `core_remember`, `core_search_memories`, and \
                 `core_derive`; hydrate",
            ),
            (
                vec!["core_memory_spaces", "core_recall", "core_think"],
                "Use a returned `space` key in `core_recall`; hydrate",
            ),
            (
                vec!["core_memory_spaces", "core_think"],
                "durable memory writes. Hydrate a memory by reading `proxiima://memory/{id}`. \
                 Omitted",
            ),
        ] {
            let tools: BTreeSet<&str> = tools.into_iter().collect();
            let how_to = how_to_markdown(&tools, &resources);
            assert!(how_to.contains(clause), "{clause}\n{how_to}");
        }
    }

    /// The instructions and how-to for a core-only host, byte for byte. A
    /// change to the generated guidance must update these snapshots on
    /// purpose; dropping a spiice's gated text must leave them alone.
    #[test]
    fn core_only_surface_instructions_are_unchanged() {
        let tools = with_actions(
            NAMEABLE_TOOLS
                .into_iter()
                .filter(|name| name.starts_with("core_"))
                .collect(),
        );
        let resources = full_resource_set();
        let instructions = build_instructions(&tools, &resources);
        let how_to = how_to_markdown(&tools, &resources);
        if std::env::var("UPDATE_GOLDEN").is_ok() {
            std::fs::write(
                concat!(
                    env!("CARGO_MANIFEST_DIR"),
                    "/tests/golden/selfdoc_core_instructions.txt"
                ),
                &instructions,
            )
            .unwrap();
            std::fs::write(
                concat!(
                    env!("CARGO_MANIFEST_DIR"),
                    "/tests/golden/selfdoc_core_how_to.txt"
                ),
                &how_to,
            )
            .unwrap();
            return;
        }
        assert_eq!(
            instructions,
            include_str!("../tests/golden/selfdoc_core_instructions.txt")
        );
        assert_eq!(
            how_to,
            include_str!("../tests/golden/selfdoc_core_how_to.txt")
        );
    }

    /// The generated text, a blank line and the longest host contribution fit what
    /// `Proxiima.ToolSurface.clientInstructionsChars` says a client shows whole, so no client
    /// cuts the usage loop or the host's text.
    #[test]
    fn the_whole_text_fits_what_clients_show() {
        let shown: usize = proxiima_core::ledger!(Proxiima.ToolSurface.clientInstructionsChars);
        let whole = whole_surface();
        let less_one = whole.iter().map(|left_out| {
            let mut tools = whole.clone();
            tools.remove(left_out);
            tools
        });
        // A sentence can name another tool where the first one is not served.
        for tools in std::iter::once(whole.clone()).chain(less_one) {
            let generated = build_instructions(&tools, &full_resource_set());
            assert!(
                generated.chars().count() + 2 + MAX_HOST_INSTRUCTIONS_CHARS <= shown,
                "{} generated characters leave too little room without {:?}",
                generated.chars().count(),
                whole.difference(&tools).collect::<Vec<_>>()
            );
        }
    }

    /// A caller served no other write still reads which tool takes an assessment.
    #[test]
    fn a_lone_assessment_tool_is_named() {
        let tools = [InterpretTool::NAME].into_iter().collect();
        assert!(build_instructions(&tools, &BTreeSet::new()).contains("`core_interpret`"));
    }

    /// The text opens with when to use memory, before anything about its structure.
    #[test]
    fn the_instructions_open_with_the_usage_loop() {
        let instructions = build_instructions(&whole_surface(), &full_resource_set());
        assert!(instructions.starts_with(
            "Proxiima is the user's memory, shared by all their agents. Use it without being asked:"
        ));
        let loop_end = instructions
            .find("re-save a memory only if asked.")
            .expect("the loop's last step");
        assert!(loop_end < instructions.find("One Fact per").expect("the structure"));
    }

    #[test]
    fn host_instructions_follow_the_generated_text() {
        assert_eq!(
            compose_instructions("Proxiima text.", Some("Host text.")).as_deref(),
            Some("Proxiima text.\n\nHost text.")
        );
        assert_eq!(
            compose_instructions("Proxiima text.", None).as_deref(),
            Some("Proxiima text.")
        );
    }

    #[test]
    fn host_instructions_stand_alone_when_nothing_is_generated() {
        assert_eq!(
            compose_instructions("", Some("Host text.")).as_deref(),
            Some("Host text.")
        );
        assert_eq!(compose_instructions("", None), None);
    }

    #[test]
    fn blank_host_instructions_add_nothing() {
        assert_eq!(compose_instructions("", Some(" \n")), None);
        assert_eq!(
            compose_instructions("Proxiima text.", Some("")).as_deref(),
            Some("Proxiima text.")
        );
    }

    /// The cap counts characters, not bytes, and omits the whole
    /// contribution rather than cutting it.
    #[test]
    fn host_instructions_over_the_cap_are_omitted() {
        let fits = "é".repeat(MAX_HOST_INSTRUCTIONS_CHARS);
        assert_eq!(
            compose_instructions("", Some(&fits)).as_deref(),
            Some(fits.as_str())
        );
        let over = "é".repeat(MAX_HOST_INSTRUCTIONS_CHARS + 1);
        assert_eq!(compose_instructions("", Some(&over)), None);
        assert_eq!(
            compose_instructions("Proxiima text.", Some(&over)).as_deref(),
            Some("Proxiima text.")
        );
    }

    /// An agent records a decision in its turn, and only where it can.
    #[test]
    fn instructions_teach_the_decision_only_beside_its_tool() {
        let resources = full_resource_set();
        let with = build_instructions(&whole_surface(), &resources);
        assert!(
            with.contains("record it in that turn with `core_decide`, not `core_remember`;"),
            "{with}"
        );
        assert!(!with.contains("decision, who does what"), "{with}");
        assert!(
            with.contains("its reason, also from an earlier message"),
            "{with}"
        );
        let mut tools = whole_surface();
        tools.remove(DecideTool::NAME);
        let without = build_instructions(&tools, &resources);
        assert!(
            without.contains("each preference, decision, who does what or other lasting fact"),
            "{without}"
        );
    }

    /// The text asks to supersede what the caller's tools write, and nothing else.
    #[test]
    fn instructions_supersede_what_the_tools_write() {
        let asks = |tools: &[&'static str]| {
            let tools = tools.iter().copied().collect();
            let text = build_instructions(&tools, &BTreeSet::new());
            let start = text.find("Supersede ")?;
            text[start..].split_inclusive('.').next().map(str::to_owned)
        };
        let (note, decision) = (RememberTool::NAME, DecideTool::NAME);
        for (tools, sentence) in [
            (
                vec![note, decision],
                "Supersede a note or decision that no longer holds.",
            ),
            (vec![note], "Supersede a note that no longer holds."),
            (vec![decision], "Supersede a decision that no longer holds."),
        ] {
            assert_eq!(asks(&tools).as_deref(), Some(sentence), "{tools:?}");
        }
        assert_eq!(asks(&[RecallTool::NAME]), None);
    }

    #[test]
    fn instructions_never_name_retired_or_denied_tools() {
        // Regression guard for acceptance #2: no profile's instructions may
        // reference tools outside the memory contract.
        for (tools, resources) in [
            (full_tool_set(), full_resource_set()),
            (
                memory_minus_goals_tool_set(),
                memory_minus_goals_resource_set(),
            ),
        ] {
            let s = build_instructions(&tools, &resources);
            for forbidden in [
                "instantiate_personality",
                "emit_execution_request",
                "wake_execute",
                concat!("I", ":"),
                concat!("W", ":"),
            ] {
                assert!(!s.contains(forbidden), "instructions leaked {forbidden}");
            }
        }
    }
}
