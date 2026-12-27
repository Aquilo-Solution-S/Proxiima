use crate::{
    DurablePayloadBuilder, FactPayload, KeyField, PayloadDisplay, PayloadKeyBuilder,
    PayloadProjection,
};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum Speaker {
    User,
    Agent,
}

impl Speaker {
    #[must_use]
    pub const fn as_str(&self) -> &'static str {
        match self {
            Self::User => "user",
            Self::Agent => "agent",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct UtteranceV1 {
    pub speaker: Speaker,
    pub conversation_id: String,
    pub text: String,
}

/// The tool a conversation turn was typed in. `Proxiima.Memory.conversationTool`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ConversationTool {
    ClaudeCode,
    Codex,
    Grok,
    T3Code,
    Unknown,
}

impl ConversationTool {
    /// The name the senders of its conversations write, or `None` for an
    /// unknown tool.
    #[must_use]
    pub const fn name(self) -> Option<&'static str> {
        const NAMES: [&str; 4] = crate::ledger!(Proxiima.Memory.conversationTools);
        match self {
            Self::ClaudeCode => Some(NAMES[0]),
            Self::Codex => Some(NAMES[1]),
            Self::Grok => Some(NAMES[2]),
            Self::T3Code => Some(NAMES[3]),
            Self::Unknown => None,
        }
    }

    /// The listed tool with this name.
    #[must_use]
    pub fn named(name: &str) -> Self {
        [Self::ClaudeCode, Self::Codex, Self::Grok, Self::T3Code]
            .into_iter()
            .find(|tool| tool.name() == Some(name))
            .unwrap_or(Self::Unknown)
    }

    /// The tool a conversation ID names: the text before its first `/`, where
    /// that is a listed tool (`Proxiima.Memory.no_prefix_is_unknown`,
    /// `Proxiima.Memory.unlisted_prefix_is_unknown`).
    #[must_use]
    pub fn of_conversation(conversation_id: &str) -> Self {
        conversation_id
            .split_once('/')
            .map_or(Self::Unknown, |(prefix, _)| Self::named(prefix))
    }
}

impl From<ConversationTool> for Option<String> {
    fn from(tool: ConversationTool) -> Self {
        tool.name().map(str::to_owned)
    }
}

impl From<Option<String>> for ConversationTool {
    fn from(name: Option<String>) -> Self {
        name.as_deref().map_or(Self::Unknown, Self::named)
    }
}

impl UtteranceV1 {
    /// The tool this turn was typed in
    /// ([`ConversationTool::of_conversation`]).
    #[must_use]
    pub fn tool(&self) -> ConversationTool {
        ConversationTool::of_conversation(&self.conversation_id)
    }
}

/// Who said a conversation turn, and in which conversation: what the turn's
/// display offers a read. Only core builds one, from [`UtteranceV1`], so no
/// host payload can pose as a turn.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TurnWords {
    speaker: Speaker,
    conversation_id: String,
}

impl TurnWords {
    #[must_use]
    pub const fn speaker(&self) -> &Speaker {
        &self.speaker
    }

    #[must_use]
    pub fn conversation_id(&self) -> &str {
        &self.conversation_id
    }
}

/// The first line of the turn said after a found one: in a question's hit,
/// the start of its answer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct NextTurn {
    pub speaker: Speaker,
    /// At most `Proxiima.Search.nextTurnLineMaxChars` characters.
    pub line: String,
}

impl NextTurn {
    /// The first line of `text` that says something, cut to
    /// `Proxiima.Search.nextTurnLineMaxChars`.
    #[must_use]
    pub fn of(speaker: Speaker, text: &str) -> Self {
        const MAX_CHARS: usize = crate::ledger!(Proxiima.Search.nextTurnLineMaxChars);
        let first = text.trim_start().lines().next().unwrap_or_default();
        Self {
            speaker,
            line: first.trim_end().chars().take(MAX_CHARS).collect(),
        }
    }
}

/// When a stored turn was said, or that nobody supplied the time.
/// `Proxiima.Memory.saidAt`, `Proxiima.Memory.storing_time_is_never_a_said_time`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SaidAt {
    Known(time::OffsetDateTime),
    Unknown,
}

impl SaidAt {
    /// Reads the two times of a stored Fact. The store fills an occurrence
    /// time that was not supplied with the time of storing, so two equal
    /// times mean that nobody supplied one.
    ///
    /// Turns have one schema version today. A schema evolution that copied
    /// `occurred_at` and minted a new id would make a time that was never
    /// supplied look supplied.
    #[must_use]
    pub fn of(occurred_at: time::OffsetDateTime, created_at: time::OffsetDateTime) -> Self {
        if occurred_at == created_at {
            Self::Unknown
        } else {
            Self::Known(occurred_at)
        }
    }

    #[must_use]
    pub const fn known(self) -> Option<time::OffsetDateTime> {
        match self {
            Self::Known(at) => Some(at),
            Self::Unknown => None,
        }
    }
}

impl FactPayload for UtteranceV1 {
    const SCHEMA_ID: &'static str = "core/utterance-v1";
    const SCHEMA_VERSION: u32 = 1;

    fn receipt_key(&self) -> Vec<u8> {
        let mut key = PayloadKeyBuilder::new(Self::SCHEMA_ID, Self::SCHEMA_VERSION);
        key.field_str("speaker", self.speaker.as_str());
        key.field_str("conversation_id", &self.conversation_id);
        key.field_str("text", &self.text);
        key.finish()
    }

    fn render(&self) -> String {
        format!(
            "[{}] conversation:{}\n{}",
            self.speaker.as_str(),
            self.conversation_id,
            self.text
        )
    }

    fn sidecar_table() -> Option<&'static str> {
        Some("proxiima_core.utterance_v1")
    }
}

impl PayloadProjection for UtteranceV1 {
    const KEY_FIELDS: &'static [KeyField<Self>] = &[];
    fn display(&self) -> PayloadDisplay {
        let title = self
            .text
            .lines()
            .next()
            .map(str::trim)
            .filter(|line| !line.is_empty())
            .map(crate::cut_title);
        PayloadDisplay {
            title,
            body: Some(self.text.clone()),
            sketch: Some(self.text.clone()),
            turn: Some(TurnWords {
                speaker: self.speaker.clone(),
                conversation_id: self.conversation_id.clone(),
            }),
            ..PayloadDisplay::default()
        }
    }
    fn durable(&self) -> Result<crate::DurablePayload, String> {
        let mut fields = DurablePayloadBuilder::new();
        fields
            .field("speaker", &self.speaker.as_str())?
            .field("conversation_id", &self.conversation_id)?
            .field("text", &self.text)?;
        Ok(fields.finish())
    }
}

#[cfg(test)]
mod projection_tests {
    use super::*;

    #[test]
    fn display_is_headed_by_its_text_not_its_conversation_id() {
        let display = UtteranceV1 {
            speaker: Speaker::User,
            conversation_id: "conversation".into(),
            text: "what the person said".into(),
        }
        .display();
        assert_eq!(display.title.as_deref(), Some("what the person said"));
        assert_eq!(display.body.as_deref(), Some("what the person said"));
        assert_eq!(display.sketch.as_deref(), Some("what the person said"));
    }
    #[test]
    fn display_offers_its_speaker_and_conversation_to_a_hit() {
        let display = UtteranceV1 {
            speaker: Speaker::Agent,
            conversation_id: "conversation".into(),
            text: "what the agent said".into(),
        }
        .display();
        let words = display.turn.expect("a turn's words");
        assert_eq!(words.speaker(), &Speaker::Agent);
        assert_eq!(words.conversation_id(), "conversation");
    }
    #[test]
    fn title_is_the_first_line_cut_to_the_title_limit() {
        let utterance = |text: String| UtteranceV1 {
            speaker: Speaker::User,
            conversation_id: "conversation".into(),
            text,
        };
        let multi_line = utterance("  first line \nsecond line".into()).display();
        assert_eq!(multi_line.title.as_deref(), Some("first line"));
        let max = crate::ledger!(Proxiima.Memory.titleMax);
        let long = utterance("é".repeat(max + 1)).display();
        assert_eq!(long.title, Some("é".repeat(max)));
    }
    #[test]
    fn durable_matches_current_wire_encoding() {
        let value = UtteranceV1 {
            speaker: Speaker::Agent,
            conversation_id: "conversation".into(),
            text: "text".into(),
        };
        assert_eq!(
            value.durable().expect("durable").canonical_bytes(),
            crate::canonical_json_bytes(&serde_json::to_value(&value).expect("wire"))
        );
    }
}

#[cfg(test)]
mod origin_tests {
    use super::*;

    fn rows(rule: &str) -> Vec<serde_json::Value> {
        let vectors: serde_json::Value =
            serde_json::from_str(include_str!("../../../tests/ledger_vectors.json"))
                .expect("ledger vectors are valid JSON");
        vectors[rule].as_array().expect("ledger rows").clone()
    }

    #[test]
    fn a_turns_tool_matches_ledger_vectors() {
        for row in rows("Proxiima.Memory.conversationTool") {
            let id = match row["in"][0].as_str().expect("a prefix") {
                "claudeCode" => "claude-code/7f3a",
                "codex" => "codex/7f3a/claude-code",
                "grok" => "grok/7f3a",
                "t3Code" => "t3-code/7f3a",
                "unlisted" => "Codex/7f3a",
                "absent" => "codex",
                other => panic!("unknown prefix {other}"),
            };
            let turn = UtteranceV1 {
                speaker: Speaker::User,
                conversation_id: id.into(),
                text: "Make it 15.".into(),
            };
            let tool = match turn.tool() {
                ConversationTool::ClaudeCode => "claudeCode",
                ConversationTool::Codex => "codex",
                ConversationTool::Grok => "grok",
                ConversationTool::T3Code => "t3Code",
                ConversationTool::Unknown => "unknown",
            };
            assert_eq!(row["out"], tool, "{id}");
        }
    }

    #[test]
    fn a_turns_said_time_matches_ledger_vectors() {
        let stored = time::OffsetDateTime::UNIX_EPOCH + time::Duration::days(1);
        let supplied = time::OffsetDateTime::UNIX_EPOCH;
        for row in rows("Proxiima.Memory.saidAt") {
            let said = match row["in"][0].as_str().expect("a source") {
                "supplied" => SaidAt::of(supplied, stored),
                "admissionTime" => SaidAt::of(stored, stored),
                other => panic!("unknown source {other}"),
            };
            let expected = row["out"].as_str().map(|_| supplied);
            assert_eq!(said.known(), expected, "{row}");
        }
    }
}
