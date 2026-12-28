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

pub(super) const IF_HEAD_DOC: &str =
    "With `supersedes`: fails with `head_moved` unless it names the head.";
const LANGUAGE_DOC: &str = "For lexical search, use a PostgreSQL config, ISO or BCP-47 code or `auto`. Omission or uncertain detection uses the database default.";
const OBSERVED_AT_DOC: &str = "When it happened, if earlier (yesterday, on Tuesday, 3 November): RFC3339. Defaults to now. Search with time_basis=observed.";
const SAID_AT_DOC: &str = "When it was said, also if just now: RFC3339. Omit if unknown. Search with time_basis=observed.";
const SPACE_DOC: &str = "Space key from core_memory_spaces. Defaults to current.";
