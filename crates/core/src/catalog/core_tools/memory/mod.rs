pub mod chosen;
pub mod decide;
pub mod derive;
pub mod forget;
pub mod fork;
pub mod interpret;
pub mod record_utterance;
pub mod remember;
pub mod restore;
pub mod search;
pub(crate) mod util;

pub use decide::DecideTool;
pub use derive::DeriveTool;
pub use forget::ForgetTool;
pub use fork::ForkTool;
pub use interpret::InterpretTool;
pub use record_utterance::{RecordUtteranceBatchTool, RecordUtteranceTool};
pub use remember::RememberTool;
pub use restore::RestoreTool;

pub(super) const AUTHORING_TITLE_MAX: usize = crate::ledger!(Proxiima.Memory.titleMax);
pub(super) const AUTHORING_BODY_MAX: usize = crate::ledger!(Proxiima.Memory.bodyMax);

pub(super) fn trimmed_doc(max: usize) -> String {
    format!("1-{max} trimmed chars.")
}

pub(super) fn title_doc() -> String {
    format!("Short title. {}", trimmed_doc(AUTHORING_TITLE_MAX))
}

pub(super) fn tags_doc() -> String {
    format!(
        "Up to {} distinct search tags after trimming and ASCII lowercasing, 1-{} chars each.",
        util::MAX_TAGS,
        util::MAX_TAG_CHARS
    )
}

pub(super) fn key_length_doc() -> String {
    trimmed_doc(crate::IdempotencyKey::MAX_CHARS)
}

fn replay_key_doc() -> String {
    format!(
        "{} Reuse to replay. Changed content returns `idempotency_conflict`.",
        key_length_doc()
    )
}

pub(super) fn model_id_doc() -> String {
    format!(
        "Author label, up to {} trimmed chars. Omit or leave blank for host model ID.",
        crate::catalog::MAX_OPERATOR_LABEL_CHARS
    )
}

pub(super) const IF_HEAD_DOC: &str =
    "With `supersedes`: fails with `head_moved` unless it names the head.";
const LANGUAGE_DOC: &str = "Lexical search (PostgreSQL config, ISO, BCP-47 or `auto`). DB default if omitted or uncertain.";
const OBSERVED_AT_DOC: &str = "When it happened, if earlier (yesterday, on Tuesday, 3 November): day or RFC3339. Omit for now.";
const SAID_AT_DOC: &str = "When it was said, also if just now: RFC3339. Omit if unknown.";
const WORKING_GOAL_DOC: &str = "Goal handle for collaboration. Excludes `space`.";
const SPACE_DOC: &str = "Space key from core_memory_spaces. Defaults to current.";
