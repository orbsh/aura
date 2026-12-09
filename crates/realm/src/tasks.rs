//! The tasks a realm (or the engine) started, so a shutdown can end them.
//!
//! Every spawned task in this crate holds `Arc`s of the realm it serves — the mq store, the
//! instance table, the registries. Without a handle on those tasks there is no way to drop a
//! realm: dropping the [`Realm`](crate::Realm) value leaves its tasks running and its store locked
//! (fjall is one writer per path), which is exactly what a second boot in the same process runs
//! into.
//!
//! So every spawn goes through [`Tasks::spawn`], and [`Tasks::shutdown`] ends them all: aborted,
//! then awaited, so their captured `Arc`s are released before the caller drops the store.
//!
//! What this is NOT: a graceful top. A task's own protocol (a frame in flight, a child that should
//! be reaped) is not consulted — an abort is an abort, and a shutdown is for a process that is
//! about to stop serving, not for one that wants to keep its queues.

use std::sync::Mutex;
use std::sync::Arc;

use tokio::task::JoinHandle;

/// The tasks one owner started.
#[derive(Default)]
pub struct Tasks {
    joins: Mutex<Vec<JoinHandle<()>>>,
}

impl std::fmt::Debug for Tasks {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Tasks").field("live", &self.live()).finish()
    }
}

impl Tasks {
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    /// Spawn under this owner. Finished handles are pruned as we go: a per-job consumer is spawned
    /// for every call, so a long-lived realm would otherwise accumulate one handle per job it ever
    /// ran.
    pub fn spawn<F>(&self, fut: F)
    where
        F: std::future::Future<Output = ()> + Send + 'static,
    {
        let handle = tokio::spawn(fut);
        let mut joins = self.joins.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        joins.retain(|h| !h.is_finished());
        joins.push(handle);
    }

    /// How many tasks are still running (diagnostics, tests).
    pub fn live(&self) -> usize {
        let mut joins = self.joins.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        joins.retain(|h| !h.is_finished());
        joins.len()
    }

    /// End every task this owner started and wait for their captured state to be dropped.
    ///
    /// Abort first, then await: an aborted task releases what it captured when its future is
    /// dropped, and awaiting is what makes that ordering observable to the caller — the reason a
    /// shutdown can be followed by reopening the same store.
    pub async fn shutdown(&self) {
        let joins: Vec<JoinHandle<()>> = {
            let mut guard = self.joins.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            std::mem::take(&mut *guard)
        };
        for handle in &joins {
            handle.abort();
        }
        for handle in joins {
            let _ = handle.await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_shutdown_waits_for_what_the_tasks_held() {
        let tasks = Tasks::new();
        let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
        let record = Arc::clone(&seen);
        tasks.spawn(async move {
            record.lock().unwrap().push(1);
            futures_never().await;
        });
        tasks.spawn(async {
            futures_never().await;
        });
        // Give both a chance to start, so the abort lands mid-await rather than before it.
        tokio::task::yield_now().await;
        assert_eq!(tasks.live(), 2, "both are running");
        tasks.shutdown().await;
        assert_eq!(tasks.live(), 0, "and both are gone");
        assert_eq!(seen.lock().unwrap().len(), 1, "the one that got to run, ran");
    }

    async fn futures_never() {
        std::future::pending::<()>().await
    }
}