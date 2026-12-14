//! A spiice that depends on the SDK alone writes a noted closure and reads
//! back what a Goal version did and whether its reader may close it: every
//! name below comes from `proxiima_spiice`.

use proxiima_spiice::{
    GoalCompletion, GoalNote, GoalRevisionChange, GoalRow, GoalTransitionKind, InvalidGoalNote,
};

/// The note a closing version carries, read from the row a spiice is given.
fn closing_note(row: &GoalRow) -> Option<&GoalNote> {
    closing_note_of(&row.change)
}

fn closing_note_of(change: &GoalRevisionChange) -> Option<&GoalNote> {
    match change {
        GoalRevisionChange::Abandon { note } | GoalRevisionChange::Achieve { note } => {
            note.as_ref()
        }
        GoalRevisionChange::Unrecorded
        | GoalRevisionChange::Set
        | GoalRevisionChange::Modify
        | GoalRevisionChange::DecomposeChild
        | GoalRevisionChange::Start
        | GoalRevisionChange::Release
        | GoalRevisionChange::Pause { .. }
        | GoalRevisionChange::Resume => None,
    }
}

fn may_close(row: &GoalRow) -> bool {
    let completion: GoalCompletion = row.completion;
    completion.may_mark_achieved()
}

fn noted_abandon(why: &str) -> Result<GoalTransitionKind, InvalidGoalNote> {
    Ok(GoalTransitionKind::Abandon {
        note: Some(GoalNote::new(why)?),
    })
}

#[test]
fn a_noted_abandon_reads_back_as_its_revision() {
    let GoalTransitionKind::Abandon { note: Some(note) } =
        noted_abandon("  superseded by the second plan ").expect("a note")
    else {
        panic!("a noted abandon");
    };
    let stored: GoalRevisionChange = serde_json::from_value(serde_json::json!({
        "kind": "abandon",
        "note": "superseded by the second plan",
    }))
    .expect("a stored abandon");
    assert_eq!(closing_note_of(&stored), Some(&note));
    assert_eq!(closing_note_of(&GoalRevisionChange::Resume), None);
    assert!(noted_abandon("   ").is_err());

    let told: GoalCompletion = serde_json::from_value(serde_json::json!(false)).expect("an answer");
    assert!(!told.may_mark_achieved());
    // What a spiice does with the row it is given; a row is the engine's to build.
    let _: fn(&GoalRow) -> Option<&GoalNote> = closing_note;
    let _: fn(&GoalRow) -> bool = may_close;
}
