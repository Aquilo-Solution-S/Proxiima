use std::collections::HashSet;

use schemars::JsonSchema;
use serde::{Deserialize, Deserializer, Serialize, de::Error as _};

use super::{AUTHORING_BODY_MAX, PreparedTurn, RecordUtteranceArgs, RecordUtteranceOutput};
use crate::catalog::core_tools::memory_spaces::resolve_space_for_write;
use crate::{Replay, Tool, ToolCtx, ToolEffect, ToolError};

const MAX_TURNS: usize = crate::ledger!(Proxiima.Admission.utteranceBatchMax);
const MAX_BYTES: usize = crate::ledger!(Proxiima.Admission.utteranceBatchBytes);

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RecordUtteranceBatchArgs {
    #[schemars(
        description = "Distinct trimmed keys. The UTF-8 bytes of all decoded strings including space, before trimming, count toward x-proxiima-max-bytes."
    )]
    #[serde(deserialize_with = "decode_turns")]
    #[schemars(
        with = "Vec<BatchTurn>",
        length(min = 1, max = MAX_TURNS),
        extend("x-proxiima-max-bytes" = MAX_BYTES)
    )]
    turns: Vec<BatchTurn>,
    #[schemars(description = super::super::SPACE_DOC)]
    space: Option<String>,
}

// Keep the index even on structural errors such as a missing key or an unknown speaker.
// `Proxiima.Admission.admitUtteranceBatch` checks the count before decoding individual turns.
fn decode_turns<'de, D: Deserializer<'de>>(input: D) -> Result<Vec<BatchTurn>, D::Error> {
    let turns = Vec::<serde_json::Value>::deserialize(input)?;
    if !(1..=MAX_TURNS).contains(&turns.len()) {
        return Err(D::Error::custom(format!(
            "turns must contain 1 to {MAX_TURNS} items"
        )));
    }
    turns
        .into_iter()
        .enumerate()
        .map(|(index, turn)| {
            // Serde also accepts positional structs and externally tagged unit variants.
            // Neither representation belongs to the advertised JSON shape.
            if !turn.is_object() {
                return Err(D::Error::custom(format!(
                    "turns[{index}] must be an object"
                )));
            }
            if !turn["speaker"].is_string() {
                return Err(D::Error::custom(format!(
                    "turns[{index}].speaker must be a string"
                )));
            }
            serde_json::from_value(turn)
                .map_err(|error| D::Error::custom(format!("turns[{index}]: {error}")))
        })
        .collect()
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct BatchTurn {
    /// Turn author.
    speaker: crate::Speaker,
    /// Stable conversation ID, trimmed.
    #[schemars(length(min = 1))]
    conversation_id: String,
    /// Turn text, trimmed before measuring.
    #[schemars(length(min = 1, max = AUTHORING_BODY_MAX))]
    text: String,
    /// Same key as for a single turn.
    #[schemars(length(min = 1, max = crate::IdempotencyKey::MAX_CHARS))]
    idempotency_key: String,
    #[schemars(description = super::super::OBSERVED_AT_DOC)]
    observed_at: Option<String>,
    #[schemars(description = super::super::LANGUAGE_DOC)]
    language: Option<String>,
}

impl BatchTurn {
    fn into_single(self) -> RecordUtteranceArgs {
        RecordUtteranceArgs {
            speaker: self.speaker,
            conversation_id: self.conversation_id,
            text: self.text,
            idempotency_key: Some(self.idempotency_key),
            observed_at: self.observed_at,
            language: self.language,
            space: None,
        }
    }

    fn bytes(&self) -> usize {
        let Self {
            speaker,
            conversation_id,
            text,
            idempotency_key,
            observed_at,
            language,
        } = self;
        speaker.as_str().len()
            + conversation_id.len()
            + text.len()
            + idempotency_key.len()
            + observed_at.as_ref().map_or(0, String::len)
            + language.as_ref().map_or(0, String::len)
    }
}

impl RecordUtteranceBatchArgs {
    fn prepare(self) -> Result<Vec<PreparedTurn>, ToolError> {
        let bytes = self.space.as_ref().map_or(0, String::len)
            + self.turns.iter().map(BatchTurn::bytes).sum::<usize>();
        if bytes > MAX_BYTES {
            return Err(ToolError::InvalidInput(format!(
                "batch string values exceed {MAX_BYTES} UTF-8 bytes"
            )));
        }
        let turns = self
            .turns
            .into_iter()
            .enumerate()
            .map(|(index, turn)| {
                turn.into_single()
                    .prepare()
                    .map_err(|error| ToolError::InvalidInput(format!("turns[{index}]: {error}")))
            })
            .collect::<Result<Vec<_>, _>>()?;
        // `Proxiima.Admission.duplicate_turn_refused`. A conflict can only name a
        // previously committed handle, never an earlier turn in this transaction.
        let mut keys = HashSet::with_capacity(turns.len());
        for (index, turn) in turns.iter().enumerate() {
            if let Some(request) = &turn.request
                && !keys.insert(request.key())
            {
                return Err(ToolError::InvalidInput(format!(
                    "turns[{index}]: duplicate idempotency_key"
                )));
            }
        }
        Ok(turns)
    }
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct RecordUtteranceBatchOutput {
    /// One result per input turn, in the same order, after the whole batch commits.
    results: Vec<RecordUtteranceOutput>,
}

#[derive(Debug)]
pub struct RecordUtteranceBatchTool;

impl RecordUtteranceBatchTool {
    /// The `turns` keyword that serves the byte limit; the `extend` on
    /// [`RecordUtteranceBatchArgs`]'s `turns` spells the same name, and
    /// `the_served_byte_limit_is_the_enforced_one` reads it through this one.
    pub const MAX_BYTES_KEYWORD: &'static str = "x-proxiima-max-bytes";

    /// The one `x-` keyword a wire schema carries: the byte limit JSON Schema
    /// has no keyword for (a sum over every string of a batch), on this core
    /// tool. Every check of a served schema asks here. It only answers; no
    /// registration refuses a spiice's extension yet (#853).
    #[must_use]
    pub fn permits_wire_extension(origin: &crate::ToolOrigin, tool: &str, keyword: &str) -> bool {
        matches!(origin, crate::ToolOrigin::Substrate)
            && tool == Self::NAME
            && keyword == Self::MAX_BYTES_KEYWORD
    }
}

impl Tool for RecordUtteranceBatchTool {
    const OPEN_WORLD: bool = false;
    const NAME: &'static str = crate::protocol::tool::CORE_RECORD_UTTERANCE_BATCH;
    const TITLE: &'static str = "Record conversation turns";
    const DESCRIPTION: &'static str = "Import turns as separate Facts in one transaction. Retry with the same keys. Results follow input order. Errors use zero-based indexes.";
    const EFFECT: Option<ToolEffect> = Some(ToolEffect::Additive(Replay::Idempotent));
    type Args = RecordUtteranceBatchArgs;
    type Output = RecordUtteranceBatchOutput;

    fn call(
        ctx: ToolCtx,
        args: Self::Args,
    ) -> futures::future::BoxFuture<'static, Result<Self::Output, ToolError>> {
        Box::pin(async move {
            let (space, authz) = resolve_space_for_write(&ctx, args.space.as_deref())?;
            let turns = args.prepare()?;
            let engine = ctx.engine();
            let mut unit = engine.unit_of_work(&authz).await?;
            let mut results = Vec::with_capacity(turns.len());
            for (index, turn) in turns.iter().enumerate() {
                let outcome =
                    unit.ingest_fact(turn.fact(space.owner))
                        .await
                        .map_err(|mut error| {
                            error.message = format!("turns[{index}]: {}", error.message);
                            error
                        })?;
                results.push(outcome.into());
            }
            unit.commit().await?;
            Ok(RecordUtteranceBatchOutput { results })
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};

    fn turn(key: &str) -> Value {
        json!({"speaker":"user", "conversation_id":"c", "text":"a", "idempotency_key":key})
    }

    fn prepare(input: Value) -> Result<(), ToolError> {
        serde_json::from_value::<RecordUtteranceBatchArgs>(input)
            .map_err(|error| ToolError::InvalidInput(error.to_string()))?
            .prepare()
            .map(drop)
    }

    #[test]
    fn utterance_batch_matches_the_ledger() {
        let cases: Value =
            serde_json::from_str(include_str!("../../../../../tests/ledger_vectors.json")).unwrap();
        for row in cases["Proxiima.Admission.admitUtteranceBatch"]
            .as_array()
            .unwrap()
        {
            let count = if row["in"][0] == true {
                MAX_TURNS
            } else {
                MAX_TURNS + 1
            };
            let mut turns: Vec<_> = (0..count).map(|i| turn(&i.to_string())).collect();
            if row["in"][1] == false {
                turns[0]["text"] = json!(" ".repeat(MAX_BYTES) + "a");
            }
            if row["in"][2] == false {
                turns[1]["idempotency_key"] = json!(" 0 ");
            }
            assert_eq!(prepare(json!({"turns":turns})).is_ok(), row["out"], "{row}");
        }
        assert!(prepare(json!({"turns":[]})).is_err());
    }

    #[test]
    fn utterance_batch_counts_decoded_bytes_including_space_and_metadata_before_trimming() {
        let mut item = turn(" k ");
        let observed = "2021-01-01T00:00:00Z";
        item["observed_at"] = json!(observed);
        item["language"] = json!("en");
        let used = "space".len()
            + "user".len()
            + "c".len()
            + " k ".len()
            + observed.len()
            + "en".len()
            + "🌍".len();
        item["text"] = json!(" ".repeat(MAX_BYTES - used) + "🌍");
        let mut args = json!({"space":"space","turns":[item]});
        prepare(args.clone()).unwrap();
        args["space"] = json!("space ");
        assert!(prepare(args).unwrap_err().to_string().contains("UTF-8"));
    }

    #[test]
    fn the_served_byte_limit_is_the_enforced_one() {
        let registry = crate::SpiiceRegistry::default().freeze_or_panic_for_tests();
        let served = registry
            .list_mcp_tools()
            .iter()
            .find(|tool| tool.name == RecordUtteranceBatchTool::NAME)
            .expect("batch tool registered")
            .args_schema
            .pointer(&format!(
                "/properties/turns/{}",
                RecordUtteranceBatchTool::MAX_BYTES_KEYWORD
            ))
            .and_then(Value::as_u64)
            .and_then(|bytes| usize::try_from(bytes).ok())
            .expect("served byte limit");
        let at = |extra: usize| {
            let used = "user".len() + "c".len() + "k".len() + 1;
            let mut item = turn("k");
            item["text"] = json!(" ".repeat(served - used) + "a");
            json!({"space": "s".repeat(extra), "turns":[item]})
        };
        prepare(at(0)).expect("the served limit is accepted");
        assert!(prepare(at(1)).is_err(), "one byte past the served limit");
    }

    #[test]
    fn utterance_batch_rejects_positional_turns() {
        let positional = json!(["user", "c", "text", "second", null, null]);
        let error = prepare(json!({"turns":[turn("first"),positional]})).unwrap_err();
        assert!(error.to_string().contains("turns[1]"));
    }

    #[test]
    fn utterance_batch_requires_the_speaker_as_a_string() {
        let mut item = turn("second");
        item["speaker"] = json!({"user":null});
        let error = prepare(json!({"turns":[turn("first"),item]})).unwrap_err();
        assert!(error.to_string().contains("turns[1]"));
    }

    #[test]
    fn utterance_batch_reports_the_index_of_a_bad_turn() {
        for (field, bad) in [
            ("speaker", json!("system")),
            ("conversation_id", json!(" ")),
            ("text", json!(" ")),
            ("text", json!("x".repeat(AUTHORING_BODY_MAX + 1))),
            ("idempotency_key", json!(null)),
            ("idempotency_key", json!(" ")),
            (
                "idempotency_key",
                json!("k".repeat(crate::IdempotencyKey::MAX_CHARS + 1)),
            ),
            ("space", json!("other")),
            ("language", json!("?")),
            ("observed_at", json!("yesterday")),
        ] {
            let mut item = turn("second");
            item[field] = bad;
            let error = prepare(json!({"turns":[turn("first"),item]})).unwrap_err();
            assert!(error.to_string().contains("turns[1]"), "{field}: {error}");
        }
        let mut unkeyed = turn("second");
        unkeyed.as_object_mut().unwrap().remove("idempotency_key");
        let single = serde_json::from_value::<RecordUtteranceArgs>(unkeyed.clone()).unwrap();
        assert!(single.prepare().unwrap().request.is_none());
        let error = prepare(json!({"turns":[turn("first"),unkeyed]})).unwrap_err();
        assert!(error.to_string().contains("turns[1]"));
    }
}
