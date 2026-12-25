use super::AUTHORING_BODY_MAX;
use crate::catalog::validate_trimmed_len;
use crate::catalog::{Replay, ToolEffect};
use crate::protocol::tool as protocol_tool;
use crate::verbs::fact_ingest::FactWriteCommand;
use crate::{Tool, ToolCtx, ToolError};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::engine::unit_of_work::UtteranceIngestOutcome;
use crate::{
    FactIngestOutcome, FactWrite, OwnerId, RequestKey, SidecarPayload, Speaker, UtteranceV1,
};

mod batch;
#[cfg(test)]
mod erased_tests;
pub use batch::RecordUtteranceBatchTool;

const SOURCE_ID: &str = crate::ledger!(Proxiima.Admission.utteranceSource);
const UTTERANCE_NAMESPACE: uuid::Uuid = uuid::Uuid::from_bytes([
    0x23, 0xa5, 0x64, 0x58, 0x2b, 0x71, 0x49, 0x29, 0x8b, 0x7d, 0xb9, 0x49, 0xd2, 0x52, 0xe2, 0x11,
]);

#[derive(Debug, Deserialize, JsonSchema)]
pub struct RecordUtteranceArgs {
    #[schemars(description = "Turn author.")]
    pub speaker: Speaker,
    #[schemars(length(min = 1), description = "Stable conversation ID, trimmed.")]
    pub conversation_id: String,
    #[schemars(
        length(min = 1, max = AUTHORING_BODY_MAX),
        description = "Turn text, trimmed before measuring."
    )]
    pub text: String,
    #[schemars(
        length(min = 1, max = crate::IdempotencyKey::MAX_CHARS),
        description = "Reuse to replay. Changed content returns `idempotency_conflict`."
    )]
    pub idempotency_key: Option<String>,
    #[serde(default)]
    #[schemars(description = super::SPACE_DOC)]
    pub space: Option<String>,
    #[serde(default)]
    #[schemars(description = super::OBSERVED_AT_DOC)]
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
            let (_, authz) =
                super::super::memory_spaces::resolve_space_for_write(&ctx, args.space.as_deref())?;
            // Keep the single-write port and its transaction retry policy.
            let mut draft = FactWriteCommand {
                occurred_at: turn.occurred_at,
                ..FactWriteCommand::from_payload(turn.source_id, &turn.payload)
            }
            .with_lexical_language(Some(turn.lexical_language));
            if let Some(request) = turn.request {
                draft = draft.request_key(request);
            }
            let engine = ctx.engine();
            let sidecars = [SidecarPayload::fact(turn.payload)];
            let authorized = engine
                .authorize_fact_ingest(&authz, draft, &sidecars)
                .await?;
            match engine.ingest_authorized_utterance(&authorized).await? {
                UtteranceIngestOutcome::Stored(outcome) => Ok(outcome.into()),
                UtteranceIngestOutcome::Erased => Ok(RecordUtteranceOutput::erased()),
            }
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

struct PreparedTurn {
    source_id: String,
    payload: UtteranceV1,
    occurred_at: Option<time::OffsetDateTime>,
    lexical_language: String,
    request: Option<RequestKey>,
}

impl RecordUtteranceArgs {
    fn prepare(&self) -> Result<PreparedTurn, ToolError> {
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
        Ok(PreparedTurn {
            source_id,
            payload,
            occurred_at,
            lexical_language,
            request,
        })
    }
}

impl PreparedTurn {
    fn fact(&self, owner: OwnerId) -> FactWrite<'_, UtteranceV1> {
        let mut write = FactWrite::new(owner, &self.source_id, &self.payload)
            .lexical_language(&self.lexical_language);
        if let Some(at) = self.occurred_at {
            write = write.observed_at(at);
        }
        if let Some(request) = &self.request {
            write = write.request_key(request.clone());
        }
        write
    }
}
