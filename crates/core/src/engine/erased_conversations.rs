//! Recording the person's yes when deleting a conversation, so the store
//! remembers the bound and store clock time and later writes stay above it
//! (`Proxiima.Erased.idOfTheYes`, `Proxiima.Erased.idOfALaterMessage`,
//! `Proxiima.Erased.beforeTheYesIsJudgedBy`).

use super::Engine;
use super::unit_of_work::erase_storage_error;
use crate::OwnerId;
use crate::authz::SystemAuthority;
use crate::error::ProtocolError;
use crate::verbs::own_erase::{ConversationErasure, SeriesEraseError};

impl Engine {
    /// Record that `owner` chose to delete `conversation_id` and return the
    /// memory id and database-clock timestamp made at the yes
    /// (`Proxiima.Erased.idOfTheYes`,
    /// `Proxiima.Erased.the_yes_passes_what_was_stored_before`,
    /// `Proxiima.Erased.beforeTheYesIsJudgedBy`,
    /// `Proxiima.Erased.a_message_after_the_yes_is_not_refused_by_a_fast_id`).
    ///
    /// Takes `owner`'s exclusive fence first, so any write under way commits
    /// before the id and database `clock_timestamp()` are read and any write
    /// that waits is judged by the stored row. `until` stands strictly above
    /// every memory id the store holds, regardless of clock skew
    /// (`Proxiima.Erased.standsAgainstTheEarlier`, `Proxiima.Erased.MadeFrom`,
    /// `Proxiima.Erased.OwnClock`, `Proxiima.Erased.Stands`), while
    /// `said_until` judges whether a new message was said before the yes.
    /// Pass the returned [`ConversationErasure`] whole in
    /// [`crate::SeriesSelection::ConversationTurnsUntil`] to
    /// [`Self::given_words_of`], [`Self::take_back_given_words`] and
    /// [`crate::UnitOfWork::erase_conversation_turns`].
    ///
    /// # Errors
    /// [`SeriesEraseError::Protocol`] when `authority` belongs to another
    /// engine boot, when `conversation_id` is blank, when `owner` was removed,
    /// or for storage faults; [`SeriesEraseError::Retryable`] on transient
    /// lock contention.
    pub async fn begin_conversation_erase(
        &self,
        authority: &SystemAuthority,
        owner: OwnerId,
        conversation_id: &str,
    ) -> Result<ConversationErasure, SeriesEraseError> {
        if !authority.authorizes(&self.system_authority_binding) {
            return Err(ProtocolError::forbidden(
                "system authority belongs to a different engine boot",
            )
            .into());
        }
        let conversation_id = conversation_id.trim();
        if conversation_id.is_empty() {
            return Err(ProtocolError::invalid_argument(
                "conversation_id",
                "conversation_id must be non-empty",
            )
            .into());
        }
        self.storage
            .owner_inverse
            .owner_erase
            .begin_conversation_erase(owner, conversation_id)
            .await
            .map_err(erase_storage_error)
    }
}
