//! A test seam, compiled only with the `testkit` feature: hold one stage
//! between reading the transfer copy and publishing it, so a test can
//! complete the same upload in between.

use std::sync::{Arc, Mutex, PoisonError};

use tokio::sync::Notify;

use super::CitedBlobStore;

/// The pause one stage takes, shared by every clone of the store.
#[derive(Debug, Clone, Default)]
pub(super) struct PauseSlot(Arc<Mutex<Option<PublicationPause>>>);

/// A stage held before it publishes its transfer copy.
#[derive(Debug, Clone, Default)]
pub struct PublicationPause {
    reached: Arc<Notify>,
    resume: Arc<Notify>,
}

impl PublicationPause {
    /// Wait until the held stage has read its transfer copy.
    pub async fn reached(&self) {
        self.reached.notified().await;
    }

    /// Let the held stage publish.
    pub fn resume(&self) {
        self.resume.notify_one();
    }
}

impl CitedBlobStore {
    /// Hold the next stage that publishes a transfer copy, after its read
    /// and before its publication, until [`PublicationPause::resume`].
    #[must_use]
    pub fn pause_next_publication_for_tests(&self) -> PublicationPause {
        let pause = PublicationPause::default();
        *self
            .publication_pause
            .0
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some(pause.clone());
        pause
    }

    pub(super) async fn wait_if_publication_paused(&self) {
        let pause = self
            .publication_pause
            .0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        if let Some(pause) = pause {
            pause.reached.notify_one();
            pause.resume.notified().await;
        }
    }
}
