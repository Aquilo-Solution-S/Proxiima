//! Whose words an answer shows.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::{EntityKind, OwnerId, ToolCtx};

/// Said of what another member of a shared space wrote, whose "I" and "my" are
/// not the asker's. The wire value says so in words: agents read past a UUID
/// or a flag in its place.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub enum WrittenBy {
    #[serde(rename = "another member, not your user")]
    AnotherMember,
}

/// The person an answer is for.
#[derive(Debug, Clone, Copy)]
pub(super) struct Asker {
    own_space: Option<OwnerId>,
    writer: Uuid,
}

impl Asker {
    /// The person `n`, who asks from their own space.
    #[cfg(test)]
    pub(super) fn person(n: u128) -> Self {
        Self {
            own_space: Some(crate::UserId::new(Uuid::from_u128(n)).into()),
            writer: Uuid::from_u128(n),
        }
    }

    pub(super) fn of(ctx: &ToolCtx) -> Self {
        Self {
            own_space: ctx.authz().own_space().map(crate::OwnSpace::owner),
            writer: ctx.authz().writer().by,
        }
    }

    /// What an answer says of a memory `by` wrote in `owner`'s space
    /// (`Proxiima.Query.writtenByAnother`). Of a Goal it says nothing: `by` is
    /// who last changed it, not who wrote its text.
    pub(super) fn written_by(
        self,
        kind: EntityKind,
        owner: OwnerId,
        by: Uuid,
    ) -> Option<WrittenBy> {
        match kind {
            EntityKind::Goal => None,
            EntityKind::Fact | EntityKind::Abstraction | EntityKind::Perspective => {
                (self.own_space != Some(owner) && self.writer != by)
                    .then_some(WrittenBy::AnotherMember)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn written_by_another_matches_ledger_vectors() {
        let vectors: serde_json::Value =
            serde_json::from_str(include_str!("../../../tests/ledger_vectors.json"))
                .expect("generated ledger vectors");
        let [person, colleague, group] =
            [1, 2, 3].map(|n| crate::UserId::new(Uuid::from_u128(n)).into());
        let asker = Asker::person(1);
        for row in vectors["Proxiima.Query.writtenByAnother"]
            .as_array()
            .expect("writer vectors")
        {
            let said = |n: usize| row["in"][n].as_bool().expect("a yes or no");
            let owner = if said(0) { person } else { group };
            let by: OwnerId = if said(1) { person } else { colleague };
            let said = |kind| asker.written_by(kind, owner, by.into_inner()).is_some();
            assert_eq!(
                said(EntityKind::Fact),
                row["out"].as_bool().expect("a yes or no")
            );
            assert!(!said(EntityKind::Goal), "a Goal says nothing");
        }
    }

    #[test]
    fn the_wire_value_says_whose_words_they_are_not() {
        assert_eq!(
            serde_json::json!(WrittenBy::AnotherMember),
            "another member, not your user"
        );
    }
}
