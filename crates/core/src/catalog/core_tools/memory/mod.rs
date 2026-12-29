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

pub(super) fn title_doc() -> String {
    format!("Short title, 1 to {AUTHORING_TITLE_MAX} characters after trimming.")
}

pub(super) fn body_doc() -> String {
    format!("Body text, 1 to {AUTHORING_BODY_MAX} characters after trimming.")
}

pub(super) fn tags_doc() -> String {
    format!(
        "Up to {} distinct search tags after trimming and lowercasing ASCII, 1 to {} characters each.",
        util::MAX_TAGS,
        util::MAX_TAG_CHARS
    )
}

pub(super) fn key_length_doc() -> String {
    format!(
        "1 to {} characters after trimming.",
        crate::IdempotencyKey::MAX_CHARS
    )
}

fn replay_key_doc() -> String {
    format!(
        "{} Reuse to replay. Changed content returns `idempotency_conflict`.",
        key_length_doc()
    )
}

pub(super) fn model_id_doc() -> String {
    format!(
        "Author label, up to {} characters after trimming. Omit or leave blank for the host's model ID.",
        crate::catalog::MAX_OPERATOR_LABEL_CHARS
    )
}

pub(super) const IF_HEAD_DOC: &str =
    "With `supersedes`: fails with `head_moved` unless it names the head.";
const LANGUAGE_DOC: &str = "For lexical search, use a PostgreSQL config, ISO or BCP-47 code or `auto`. Omission or uncertain detection uses the database default.";
const OBSERVED_AT_DOC: &str =
    "When it happened, if earlier (yesterday, on Tuesday, 3 November): RFC3339. Defaults to now.";
const SAID_AT_DOC: &str = "When it was said, also if just now: RFC3339. Omit if unknown.";
const SPACE_DOC: &str = "Space key from core_memory_spaces. Defaults to current.";
