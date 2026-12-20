//! Startup-registered host-state participant for [`super::write_session`].

use proxiima_core::StorageError;
use proxiima_core::storage_ports::{
    HostStateReply, HostStateRequest, HostStateWritePermit, StateSurfaceName,
};
use std::sync::Arc;

use super::PgHostStateSession;

/// Trusted host/backend code that mutates declared state surfaces on the
/// write session's live transaction.
///
/// Registered once at boot on [`crate::PgStorage`]. Spiice tools never
/// receive this trait, the transaction, or a generic SQL hole.
#[async_trait::async_trait]
pub trait PgHostStateParticipant: Send + Sync {
    /// Stable id matched against [`proxiima_core::storage_ports::HostStateCommand::PARTICIPANT_ID`].
    fn participant_id(&self) -> proxiima_core::storage_ports::HostStateParticipantId;

    /// Tables this participant is allowed to touch. Must be a subset of
    /// some linked spiice's `state_surfaces`.
    fn declared_tables(&self) -> &'static [StateSurfaceName];

    /// Optional typed erase/export port for the lifecycle-managed subset of
    /// this participant's host state. Storage captures this once with the
    /// normal participant descriptor at boot. A frozen managed table set
    /// requires this port and an exact table match.
    fn lifecycle_port(&self) -> Option<Arc<dyn super::PgHostStateLifecyclePort>> {
        None
    }

    /// Optional port asked, for each step that moves a Goal series' current
    /// head, which rows to insert into [`Self::declared_tables`] on the
    /// transaction that moves it, or whether to refuse the step. Storage
    /// captures this once with the participant descriptor at boot; none
    /// leaves every Goal step as it is.
    fn goal_head_port(&self) -> Option<Arc<dyn super::PgGoalHeadPort>> {
        None
    }

    /// Run `request` on `session`. The write session has already checked the
    /// participant id and declared tables; SQL must stamp the permit's owner.
    ///
    /// # Errors
    ///
    /// Storage faults from the host-owned statements. Returning `Err` after
    /// SQL has succeeded is a real failure: the unit of work poisons and
    /// will not commit.
    async fn apply(
        &self,
        session: &mut PgHostStateSession<'_, '_>,
        permit: &HostStateWritePermit,
        request: HostStateRequest,
    ) -> Result<HostStateReply, StorageError>;
}
