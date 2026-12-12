//! Deduplicate art jobs by subject and bound concurrent provider requests.

use std::collections::HashSet;
use std::sync::{Arc, Mutex};
use tokio::sync::{Semaphore, SemaphorePermit, watch};

/// Subjects (per universe) with an image queued or being generated.
#[derive(Debug, Clone)]
pub struct ImageJobs {
    running: Arc<Mutex<HashSet<(String, String)>>>,
    changes: watch::Sender<()>,
    concurrent: Arc<Semaphore>,
}

impl Default for ImageJobs {
    fn default() -> Self {
        Self {
            running: Default::default(),
            changes: watch::Sender::new(()),
            concurrent: Arc::new(Semaphore::new(3)),
        }
    }
}
/// A started job; dropping it (however the job ends) frees the room
#[derive(Debug)]
pub struct ImageJob {
    jobs: ImageJobs,
    key: (String, String),
}

impl ImageJobs {
    pub fn new() -> Self {
        Self::default()
    }

    /// Start a job for a room, or None if one is already running
    pub fn try_start(&self, universe_id: &str, room_id: &str) -> Option<ImageJob> {
        let key = (universe_id.to_string(), room_id.to_string());
        let mut running = self.running.lock().unwrap_or_else(|e| e.into_inner());
        if !running.insert(key.clone()) {
            return None;
        }
        self.changes.send_replace(());
        Some(ImageJob {
            jobs: self.clone(),
            key,
        })
    }

    pub(crate) fn contains(&self, universe_id: &str, id: &str) -> bool {
        self.running
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .contains(&(universe_id.to_owned(), id.to_owned()))
    }

    pub(crate) fn changes(&self) -> watch::Receiver<()> {
        self.changes.subscribe()
    }

    pub(crate) async fn provider_slot(&self) -> SemaphorePermit<'_> {
        self.concurrent
            .acquire()
            .await
            .expect("image semaphore is never closed")
    }
}

impl Drop for ImageJob {
    fn drop(&mut self) {
        let mut running = self.jobs.running.lock().unwrap_or_else(|e| e.into_inner());
        running.remove(&self.key);
        self.jobs.changes.send_replace(());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_one_job_per_room() {
        let jobs = ImageJobs::new();
        let job = jobs.try_start("u1", "/rooms/a").expect("first starts");
        assert!(jobs.try_start("u1", "/rooms/a").is_none(), "a duplicate");
        // Other rooms, and the same path in another universe, are separate
        assert!(jobs.try_start("u1", "/rooms/b").is_some());
        assert!(jobs.try_start("u2", "/rooms/a").is_some());
        drop(job);
        assert!(jobs.try_start("u1", "/rooms/a").is_some(), "freed on drop");
    }
}
