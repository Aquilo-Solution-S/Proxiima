//! What other spaces were given of a conversation, before the person deletes
//! it (docs/data-and-erasure.md).

use super::Engine;
use super::unit_of_work::{admit_turn_selection, erase_storage_error, system_erase_permit};
use crate::authz::SystemAuthority;
use crate::error::ProtocolError;
use crate::verbs::own_erase::{
    GIVEN_WORDS_PAGE, GivenWordsPage, GivenWordsTaken, SeriesEraseError, SeriesSelection,
    TurnSelection,
};
use crate::{OwnerId, SeriesHandle};

impl Engine {
    /// The decisions other spaces hold with sentences of the conversation
    /// turns `selection` names in `owner`'s space, for the host to show the
    /// person before it deletes them. Exactly the words an erase of the same
    /// selection would refuse to leave behind under
    /// [`crate::GivenWords::TakeBack`]
    /// (`Proxiima.Decisions.the_read_names_what_would_refuse`).
    ///
    /// Takes the selections [`crate::UnitOfWork::erase_conversation_turns`]
    /// takes. Pass [`GivenWordsPage::next`] as `after` until it is `None`.
    ///
    /// # Errors
    /// [`SeriesEraseError::Protocol`] when `authority` belongs to another
    /// engine boot, when the selection names no turns, and for storage faults.
    pub async fn given_words_of(
        &self,
        authority: &SystemAuthority,
        owner: OwnerId,
        selection: &SeriesSelection,
        after: Option<SeriesHandle>,
    ) -> Result<GivenWordsPage, SeriesEraseError> {
        let turns = self.admit_given_words(authority, selection)?;
        self.storage
            .owner_inverse
            .owner_erase
            .given_words(owner, &turns, after)
            .await
            .map_err(erase_storage_error)
    }

    /// Take back the words other spaces were given of the conversation turns
    /// `selection` names in `owner`'s space: exactly those
    /// [`Self::given_words_of`] counts, in every version and in the search.
    /// The person's own copies stay until
    /// [`crate::UnitOfWork::erase_conversation_turns`] erases them.
    ///
    /// Call again while [`GivenWordsTaken::more_remaining`]. It asks for no
    /// role in the other space and is refused by none
    /// (`Proxiima.Decisions.the_sayers_take_back_is_never_refused`). Commits
    /// decision by decision. A host that stopped after any commit, of this
    /// call or of the erase, starts again here with the same selection
    /// (`Proxiima.Decisions.a_deletion_takes_the_words_back`,
    /// `Proxiima.Decisions.no_stop_leaves_the_words_with_the_group`).
    ///
    /// # Errors
    /// As [`Self::given_words_of`]. What was taken back before a storage fault
    /// stays taken back.
    // `Proxiima.Decisions.DeletionCall`.
    pub async fn take_back_given_words(
        &self,
        authority: &SystemAuthority,
        owner: OwnerId,
        selection: &SeriesSelection,
    ) -> Result<GivenWordsTaken, SeriesEraseError> {
        let turns = self.admit_given_words(authority, selection)?;
        let permit = system_erase_permit(self, authority, owner).await?;
        let mut given = self
            .storage
            .owner_inverse
            .owner_erase
            .given_sentences(owner, &turns, GIVEN_WORDS_PAGE + 1)
            .await
            .map_err(erase_storage_error)?;
        let more_remaining = given.len() > GIVEN_WORDS_PAGE;
        given.truncate(GIVEN_WORDS_PAGE);
        let taken = self
            .storage
            .access_admin
            .owner_transfer
            .take_back_sentences(&permit, &given)
            .await
            .map_err(erase_storage_error)?;
        Ok(GivenWordsTaken {
            sentences: taken.len(),
            more_remaining,
        })
    }

    fn admit_given_words<'a>(
        &self,
        authority: &SystemAuthority,
        selection: &'a SeriesSelection,
    ) -> Result<TurnSelection<'a>, SeriesEraseError> {
        if !authority.authorizes(&self.system_authority_binding) {
            return Err(ProtocolError::forbidden(
                "system authority belongs to a different engine boot",
            )
            .into());
        }
        let (_, sidecar_table) = admit_turn_selection(selection)?;
        Ok(TurnSelection {
            selection,
            sidecar_table,
        })
    }
}
