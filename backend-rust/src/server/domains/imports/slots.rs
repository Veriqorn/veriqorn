//! How many imports run at the same time, uploads included.

use super::busy;
use crate::server::error::HttpError;
use std::{
    collections::HashMap,
    sync::{Arc, Mutex, PoisonError},
    time::Duration,
};
use tokio::{
    sync::{OwnedSemaphorePermit, Semaphore},
    time::timeout,
};

/// How many imports the server has at the same time.
pub const PARALLEL: usize = 8;
/// How many of them one user has. An upload may be slow, and nobody may keep
/// the others from importing.
const PARALLEL_OF_USER: usize = 4;
/// How long an import waits for another one to end.
const QUEUE: Duration = Duration::from_secs(30);

pub struct Slots {
    all: Arc<Semaphore>,
    /// The users who have a slot or wait for one.
    users: Mutex<HashMap<i32, Arc<Semaphore>>>,
}

/// The right to import. It ends when this is dropped.
#[derive(Debug)]
pub struct Slot {
    _of_all: OwnedSemaphorePermit,
    _of_user: OwnedSemaphorePermit,
}

impl Default for Slots {
    fn default() -> Self {
        Self {
            all: Arc::new(Semaphore::new(PARALLEL)),
            users: Mutex::default(),
        }
    }
}

impl Slots {
    /// Call this after the check of the role, and before the import takes memory
    /// or disk.
    pub async fn take(&self, user: i32) -> Result<Slot, HttpError> {
        let of_user = self.of_user(user);
        let taking = async {
            // A user waits here first, so the queue of all has at most
            // `PARALLEL_OF_USER` requests of one user.
            let of_user = of_user.acquire_owned().await?;
            let of_all = self.all.clone().acquire_owned().await?;
            Ok(Slot {
                _of_all: of_all,
                _of_user: of_user,
            })
        };
        let taken: Result<Slot, tokio::sync::AcquireError> = timeout(QUEUE, taking)
            .await
            .map_err(|_| busy("Too many imports are running. Try again later"))?;
        taken.map_err(HttpError::internal)
    }

    fn of_user(&self, user: i32) -> Arc<Semaphore> {
        let mut users = self.users.lock().unwrap_or_else(PoisonError::into_inner);
        // Slots and those who wait hold a reference.
        users.retain(|_, slots| Arc::strong_count(slots) > 1);
        let slots = users.entry(user);
        let slots = slots.or_insert_with(|| Arc::new(Semaphore::new(PARALLEL_OF_USER)));
        slots.clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn a_user_waits_for_the_own_slots_and_is_forgotten_after_them() {
        let slots = Slots::default();
        let mut first = Vec::new();
        for _ in 0..PARALLEL_OF_USER {
            first.push(slots.take(1).await.unwrap());
        }
        assert_eq!(slots.take(1).await.unwrap_err().code, "IMPORT_BUSY");
        let second = slots.take(2).await.unwrap();
        first.pop();
        first.push(slots.take(1).await.unwrap());
        drop((first, second));
        let _third = slots.take(3).await.unwrap();
        assert_eq!(slots.users.lock().unwrap().len(), 1);
        assert_eq!(slots.all.available_permits(), PARALLEL - 1);
    }
}
