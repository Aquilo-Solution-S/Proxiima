//! Unit tests for the erased-conversation wire answers and floor vectors
//! (`Proxiima.Erased`). The PostgreSQL tests in `proxiima-storage-pg` replay
//! `answers`, `keptOfAnErase`, `afterYesJudgedBy` and `earlierAgainstBound`
//! against the real store.

use serde_json::{Value, json};
use uuid::Uuid;

use super::RecordUtteranceOutput;
use super::batch::RecordUtteranceBatchOutput;
use crate::catalog::schema::mcp_output_schema;
use crate::verbs::own_erase::{ConversationErasure, SeriesSelection};
use crate::{FactIngestOutcome, FactPayload as _, MemoryId, UtteranceV1};

fn vectors() -> Value {
    serde_json::from_str(include_str!("../../../../../tests/ledger_vectors.json"))
        .expect("ledger vectors are valid JSON")
}

#[test]
fn erased_output_serializes_without_handle_for_single_and_batch() {
    let erased = serde_json::to_value(RecordUtteranceOutput::erased()).expect("erased json");
    assert_eq!(erased, json!({"erased": true}));
    assert!(erased.get("handle").is_none());

    let id = MemoryId::new(Uuid::now_v7());
    let stored = RecordUtteranceOutput::from(FactIngestOutcome {
        receipt_id: None,
        memory_id: id,
        handle: id.into_inner(),
        idempotent_replay: false,
        cited_object_id: None,
        forgotten: false,
        displaced: None,
    });
    let stored_json = serde_json::to_value(&stored).expect("stored json");
    assert_eq!(
        stored_json,
        json!({"handle": id.into_inner().to_string(), "idempotent_replay": false})
    );
    assert!(stored_json.get("erased").is_none());

    let batch = serde_json::to_value(RecordUtteranceBatchOutput {
        results: vec![stored, RecordUtteranceOutput::erased()],
    })
    .expect("batch json");
    assert_eq!(
        batch,
        json!({
            "results": [
                {"handle": id.into_inner().to_string(), "idempotent_replay": false},
                {"erased": true}
            ]
        })
    );
}

#[test]
fn utterance_output_schemas_normalize_as_object_root() {
    let single = mcp_output_schema::<RecordUtteranceOutput>().expect("single output schema");
    assert_eq!(single["type"], "object");
    let batch = mcp_output_schema::<RecordUtteranceBatchOutput>().expect("batch output schema");
    assert_eq!(batch["type"], "object");
}

#[test]
fn conversation_turns_until_names_the_conversation_and_its_bound() {
    let until = MemoryId::new(Uuid::now_v7());
    let said_until = time::OffsetDateTime::UNIX_EPOCH;
    let selection = SeriesSelection::ConversationTurnsUntil {
        conversation_id: " codex/harbour ".into(),
        erasure: ConversationErasure { until, said_until },
    };
    assert_eq!(selection.schema(), Some(UtteranceV1::SCHEMA_ID));
    assert!(selection.names_conversation_turns());
    let named = selection.conversation().expect("named conversation");
    assert_eq!(named.conversation_id, "codex/harbour");
    assert_eq!(named.until, Some(until));
}

#[test]
fn erased_floor_ledger_vectors_match_core_rules() {
    let all = vectors();

    // `Proxiima.Erased.standsAgainstTheEarlier`, `Proxiima.Erased.MadeFrom`,
    // `Proxiima.Erased.OwnClock`, `Proxiima.Erased.Stands`,
    // `Proxiima.Erased.idOfTheYes`, `Proxiima.Erased.idOfALaterMessage`,
    // `Proxiima.Erased.what_is_stored_after_the_yes_stays`,
    // `Proxiima.Erased.the_yes_passes_what_was_stored_before`.
    let floor_rows = all["Proxiima.Erased.standsAgainstTheEarlier"]
        .as_array()
        .expect("standsAgainstTheEarlier vectors");
    assert_eq!(floor_rows.len(), 4);
    for row in floor_rows {
        let made_from = row["in"][0].as_str().expect("madeFrom");
        let clock = row["in"][1].as_str().expect("clock");
        let floor = crate::MemoryUuidGenerator::with_clock_offset_for_tests(time::Duration::ZERO)
            .new_uuid(3);
        let generator = match clock {
            "ahead" => {
                crate::MemoryUuidGenerator::with_clock_offset_for_tests(time::Duration::hours(1))
            }
            "atOrBehind" => {
                crate::MemoryUuidGenerator::with_clock_offset_for_tests(time::Duration::hours(-1))
            }
            other => panic!("unknown clock {other}"),
        };
        let minted = match made_from {
            "itsClockAlone" => generator.new_uuid(3),
            "theStoreAsItsFloor" => generator
                .new_uuid_after(3, floor)
                .expect("floored mint fits"),
            other => panic!("unknown madeFrom {other}"),
        };
        let stands = if minted > floor { "above" } else { "below" };
        assert_eq!(row["out"], stands, "{row}");
    }
}
