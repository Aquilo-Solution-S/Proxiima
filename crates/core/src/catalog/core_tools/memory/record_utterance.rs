use super::AUTHORING_BODY_MAX;
use crate::catalog::validate_trimmed_len;
use crate::catalog::{Replay, ToolEffect};
use crate::protocol::tool as protocol_tool;
use crate::verbs::fact_ingest::{Turn, TurnOutcome};
use crate::{Tool, ToolCtx, ToolError};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::{FactIngestOutcome, RequestKey, Speaker, UtteranceV1};

mod batch;
#[cfg(test)]
mod erased_tests;
pub use batch::RecordUtteranceBatchTool;

const SOURCE_ID: &str = crate::ledger!(Proxiima.Admission.utteranceSource);
const UTTERANCE_NAMESPACE: uuid::Uuid = uuid::Uuid::from_bytes([
    0x23, 0xa5, 0x64, 0x58, 0x2b, 0x71, 0x49, 0x29, 0x8b, 0x7d, 0xb9, 0x49, 0xd2, 0x52, 0xe2, 0x11,
]);

fn turn_text_doc() -> String {
    format!("Turn text, 1 to {AUTHORING_BODY_MAX} characters after trimming.")
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct RecordUtteranceArgs {
    #[schemars(description = "Turn author.")]
    pub speaker: Speaker,
    #[schemars(length(min = 1), description = "Stable conversation ID, trimmed.")]
    pub conversation_id: String,
    #[schemars(
        length(min = 1, max = AUTHORING_BODY_MAX),
        description = turn_text_doc()
    )]
    pub text: String,
    #[schemars(
        length(min = 1, max = crate::IdempotencyKey::MAX_CHARS),
        description = super::replay_key_doc()
    )]
    pub idempotency_key: Option<String>,
    #[serde(default)]
    #[schemars(description = super::SPACE_DOC)]
    pub space: Option<String>,
    #[serde(default)]
    #[schemars(description = super::SAID_AT_DOC)]
    pub observed_at: Option<String>,
    #[serde(default)]
    #[schemars(description = super::LANGUAGE_DOC)]
    pub language: Option<String>,
}

/// Outcome of recording one conversation turn (`Proxiima.Erased.Answered`,
/// `Proxiima.Erased.answers`).
///
/// A turn that was stored (or replayed) carries its `handle`; one not stored
/// because its person deleted it or its conversation answers `{"erased": true}`
/// without a `handle`.
#[derive(Debug, PartialEq, Eq, Serialize, JsonSchema)]
#[serde(untagged)]
pub enum RecordUtteranceOutput {
    Stored {
        handle: String,
        idempotent_replay: bool,
        /// Present (true) only on a replay of an utterance that has been
        /// forgotten: the write was not repeated and the Fact stays forgotten.
        #[serde(skip_serializing_if = "std::ops::Not::not")]
        forgotten: bool,
    },
    /// Present (`{"erased": true}`, with no `handle`) only when the turn was
    /// not stored because its person deleted it or its conversation.
    Erased { erased: bool },
}

impl RecordUtteranceOutput {
    #[must_use]
    pub(crate) const fn erased() -> Self {
        Self::Erased { erased: true }
    }
}

#[derive(Debug)]
pub struct RecordUtteranceTool;

impl Tool for RecordUtteranceTool {
    const OPEN_WORLD: bool = false;
    const NAME: &'static str = protocol_tool::CORE_RECORD_UTTERANCE;
    const TITLE: &'static str = "Record an utterance";
    const DESCRIPTION: &'static str = "Record one verbatim conversation turn as a Fact. Use core_remember for a distilled observation.";
    const EFFECT: Option<ToolEffect> = Some(ToolEffect::Additive(Replay::NonIdempotent));
    type Args = RecordUtteranceArgs;
    type Output = RecordUtteranceOutput;

    fn call(
        ctx: ToolCtx,
        args: RecordUtteranceArgs,
    ) -> futures::future::BoxFuture<'static, Result<RecordUtteranceOutput, ToolError>> {
        Box::pin(async move {
            let turn = args.prepare()?;
            let (space, authz) =
                super::super::memory_spaces::resolve_space_for_write(&ctx, args.space.as_deref())?;
            let [outcome]: [TurnOutcome; 1] = ctx
                .engine()
                .record_turns(&authz, space.owner, vec![turn])
                .await
                .map_err(|refused| refused.refusal)?
                .try_into()
                .map_err(|_| crate::ProtocolError::internal("one turn answers one outcome"))?;

            Ok(outcome.into())
        })
    }
}

impl From<FactIngestOutcome> for RecordUtteranceOutput {
    fn from(outcome: FactIngestOutcome) -> Self {
        Self::Stored {
            handle: outcome.memory_id.into_inner().to_string(),
            idempotent_replay: outcome.idempotent_replay,
            forgotten: outcome.forgotten,
        }
    }
}

impl From<TurnOutcome> for RecordUtteranceOutput {
    fn from(outcome: TurnOutcome) -> Self {
        match outcome {
            TurnOutcome::Stored(stored) => stored.into(),
            TurnOutcome::Erased => Self::erased(),
        }
    }
}

impl RecordUtteranceArgs {
    fn prepare(&self) -> Result<Turn, ToolError> {
        let conversation_id = super::util::parse_conversation_id(&self.conversation_id)?;
        let text = validate_trimmed_len("text", &self.text, AUTHORING_BODY_MAX)?;
        let idempotency_key = super::util::parse_idempotency_key(self.idempotency_key.as_deref())?;

        let payload = UtteranceV1 {
            speaker: self.speaker.clone(),
            conversation_id: conversation_id.to_string(),
            text: text.to_string(),
        };
        let source_instance_id = idempotency_key
            .as_ref()
            .map_or_else(uuid::Uuid::now_v7, |key| {
                uuid::Uuid::new_v5(&UTTERANCE_NAMESPACE, key.as_str().as_bytes())
            });
        let source_id = format!("{SOURCE_ID}/{source_instance_id}");

        // The engine bounds it and defaults it to the write time.
        let occurred_at = super::util::parse_observed_at(self.observed_at.as_deref())?;
        let lexical_language =
            crate::lexical_language::resolve_lexical_language(self.language.as_deref(), text)
                .map_err(|err| ToolError::InvalidInput(err.to_string()))?;
        let request = idempotency_key.map(|key| {
            let fp = crate::ContentFingerprint::builder(crate::KeyScope::Utterance)
                .text("body", text)
                .bytes("speaker", payload.speaker.as_str().as_bytes())
                .text("conversation_id", conversation_id)
                .tags(std::iter::empty::<&str>())
                .build();
            RequestKey::new(crate::KeyScope::Utterance, key, fp)
        });
        Ok(Turn {
            source_id,
            payload,
            occurred_at,
            lexical_language,
            request,
        })
    }
}
