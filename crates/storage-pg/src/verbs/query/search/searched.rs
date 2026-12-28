//! What a search reads: the memories, or the Goals.

use proxiima_core::verbs::query::EntityKind;
use proxiima_core::verbs::schema::PayloadKind;

/// One author writes every search statement, for the memories and for the Goals.
/// This names what differs: where the versions and their heads are, and which
/// owners a scope reads them of. Row security decides about each row in both.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Searched {
    Memories,
    Goals,
}

impl Searched {
    pub(crate) const fn of(kind: Option<EntityKind>) -> Self {
        match kind {
            Some(EntityKind::Goal) => Self::Goals,
            None | Some(EntityKind::Fact | EntityKind::Abstraction | EntityKind::Perspective) => {
                Self::Memories
            }
        }
    }

    pub(crate) const fn declared(kind: PayloadKind) -> Self {
        match kind {
            PayloadKind::Goal => Self::Goals,
            PayloadKind::Fact
            | PayloadKind::Abstraction
            | PayloadKind::Perspective
            | PayloadKind::CitedObject => Self::Memories,
        }
    }

    /// The versions a search can answer with. A Goal has no layer and no time of
    /// observing, and no verb forgets one.
    pub(crate) const fn versions(self) -> &'static str {
        match self {
            Self::Memories => "proxiima_core.live_memory",
            Self::Goals => {
                "(SELECT t, handle, NULL::proxiima_core.memory_kind AS kind, owner_id, schema_id, \
                 NULL::timestamptz AS occurred_at, \"by\", via FROM proxiima_core.goal)"
            }
        }
    }

    /// The table under [`Self::versions`].
    pub(crate) const fn version_table(self) -> &'static str {
        match self {
            Self::Memories => "proxiima_core.memory",
            Self::Goals => "proxiima_core.goal",
        }
    }

    pub(crate) const fn heads(self) -> &'static str {
        match self {
            Self::Memories => "proxiima_core.memory_head",
            Self::Goals => "proxiima_core.goal_head",
        }
    }

    /// The owners the scope may name in a search.
    pub(crate) const fn owner_ids(self) -> &'static str {
        match self {
            Self::Memories => "proxiima_core.search_owner_ids()",
            Self::Goals => "proxiima_core.goal_search_owner_ids()",
        }
    }

    /// The function that refuses a search of any other owner.
    pub(crate) const fn assert_scope(self) -> &'static str {
        match self {
            Self::Memories => "proxiima_core.assert_search_scope",
            Self::Goals => "proxiima_core.assert_goal_search_scope",
        }
    }

    /// Whether the reader reads everything of `p`'s owner that is searched here.
    pub(crate) const fn owner_read_in_full(self) -> &'static str {
        match self {
            Self::Memories => {
                "(p.owner_id = ANY((SELECT COALESCE(NULLIF(current_setting('app.read_abstraction', true), '')::uuid[], '{}'))::uuid[])
                 AND p.owner_id = ANY((SELECT COALESCE(NULLIF(current_setting('app.read_perspective', true), '')::uuid[], '{}'))::uuid[]))"
            }
            Self::Goals => {
                "(p.owner_id = ANY((SELECT COALESCE(NULLIF(current_setting('app.read_goal', true), '')::uuid[], '{}'))::uuid[]))"
            }
        }
    }
}
