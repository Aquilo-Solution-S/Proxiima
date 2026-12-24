//! The object `turn`, which every read of a conversation turn carries.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::storage_ports::other_stores::RemoteMemory;
use crate::{ConversationTool, FactPayload, PayloadProjection, SaidAt, Speaker, TurnWords};

/// Who said a conversation turn, in which conversation, with which tool and
/// when. Every member is always present; `null` means not known, and a
/// missing one is refused, never read as unknown.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct Turn {
    pub speaker: Speaker,
    pub conversation_id: String,
    /// The tool the conversation ID names by its prefix
    /// (`Proxiima.Memory.conversationTool`).
    #[serde(deserialize_with = "Option::deserialize")]
    #[schemars(required, schema_with = "nullable_string")]
    pub tool: Option<String>,
    /// The time sent with the turn (`Proxiima.Memory.saidAt`): `null` where
    /// none was sent, never the time of storing.
    #[serde(
        serialize_with = "time::serde::rfc3339::option::serialize",
        deserialize_with = "time::serde::rfc3339::option::deserialize"
    )]
    #[schemars(required, schema_with = "nullable_date_time")]
    pub said_at: Option<time::OffsetDateTime>,
}

impl Turn {
    /// A stored turn's words and its two times.
    pub(super) fn of(
        words: &TurnWords,
        occurred_at: Option<time::OffsetDateTime>,
        created_at: time::OffsetDateTime,
    ) -> Self {
        Self {
            speaker: words.speaker().clone(),
            conversation_id: words.conversation_id().to_owned(),
            tool: ConversationTool::of_conversation(words.conversation_id())
                .name()
                .map(str::to_owned),
            said_at: occurred_at.and_then(|at| SaidAt::of(at, created_at).known()),
        }
    }

    /// Another store's memory, whose payload arrives as protocol JSON: `None`
    /// when it is no turn this build reads.
    pub(super) fn of_remote(memory: &RemoteMemory) -> Option<Self> {
        if memory.schema_id != crate::UtteranceV1::SCHEMA_ID
            || memory.schema_version.into_inner() != crate::UtteranceV1::SCHEMA_VERSION
        {
            return None;
        }
        let words = serde_json::from_value::<crate::UtteranceV1>(memory.payload.clone())
            .map_err(|err| {
                tracing::warn!(
                    store = crate::memory_store_number(memory.handle),
                    error = %err,
                    "another store's turn does not decode as core/utterance-v1",
                );
            })
            .ok()?
            .display()
            .turn?;
        Some(Self::of(&words, memory.occurred_at, memory.created_at))
    }
}

fn nullable_string(_: &mut schemars::SchemaGenerator) -> schemars::Schema {
    schemars::json_schema!({ "type": ["string", "null"] })
}

fn nullable_date_time(_: &mut schemars::SchemaGenerator) -> schemars::Schema {
    schemars::json_schema!({ "type": ["string", "null"], "format": "date-time" })
}

#[cfg(test)]
mod tests {
    use super::Turn;

    #[test]
    fn tool_and_said_at_are_required_and_nullable() {
        let wire = serde_json::json!({
            "speaker": "agent", "conversation_id": "export-november",
            "tool": null, "said_at": null,
        });
        let turn: Turn = serde_json::from_value(wire.clone()).expect("a turn with unknowns");
        assert_eq!(serde_json::to_value(&turn).expect("wire"), wire);
        for member in ["tool", "said_at"] {
            let mut missing = wire.clone();
            missing.as_object_mut().expect("object").remove(member);
            assert!(
                serde_json::from_value::<Turn>(missing).is_err(),
                "a missing `{member}` is refused"
            );
        }
        let schema = serde_json::to_value(schemars::schema_for!(Turn)).expect("schema");
        assert_eq!(
            schema["required"],
            serde_json::json!(["speaker", "conversation_id", "tool", "said_at"]),
        );
        assert_eq!(schema["properties"]["said_at"]["format"], "date-time");
    }
}
