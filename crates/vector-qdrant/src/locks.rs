//! One process's writes of a key take turns.
//!
//! Every write is correct against any other writer, in this process or
//! another, through the conditions Qdrant checks inside each request (the
//! `index` module). The turns keep one process's puts, deletes and metadata
//! updates of a key from interleaving their requests, so they do not stage
//! chunks only to drop them again.

use tokio::sync::{Mutex, MutexGuard};
use uuid::Uuid;

const STRIPES: usize = 1024;

#[derive(Debug)]
pub(crate) struct KeyLocks {
    stripes: Box<[Mutex<()>]>,
}

impl Default for KeyLocks {
    fn default() -> Self {
        Self {
            stripes: (0..STRIPES).map(|_| Mutex::new(())).collect(),
        }
    }
}

impl KeyLocks {
    /// Hold the stripes of every entity in `entities` until the guards drop.
    /// Stripes are taken in ascending order, so two calls never wait on each
    /// other in a cycle.
    pub(crate) async fn lock(
        &self,
        entities: impl IntoIterator<Item = Uuid>,
    ) -> Vec<MutexGuard<'_, ()>> {
        let mut stripes: Vec<usize> = entities.into_iter().map(stripe).collect();
        stripes.sort_unstable();
        stripes.dedup();
        let mut guards = Vec::with_capacity(stripes.len());
        for index in stripes {
            guards.push(self.stripes[index].lock().await);
        }
        guards
    }
}

fn stripe(entity: Uuid) -> usize {
    // The modulus is below `usize::MAX`, so the cast keeps the value.
    #[allow(clippy::cast_possible_truncation)]
    let index = (entity.as_u128() % STRIPES as u128) as usize;
    index
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn overlapping_calls_take_turns_and_disjoint_calls_do_not() {
        let locks = KeyLocks::default();
        let a = Uuid::from_u128(1);
        let b = Uuid::from_u128(2);
        let held = locks.lock([b, a, a]).await;
        assert_eq!(held.len(), 2);
        assert!(locks.stripes[stripe(a)].try_lock().is_err());
        assert!(locks.stripes[stripe(Uuid::from_u128(3))].try_lock().is_ok());
        drop(held);
        assert!(locks.stripes[stripe(a)].try_lock().is_ok());
    }
}
