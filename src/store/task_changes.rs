//! Which projects' tasks were written, for the task board.

use std::collections::BTreeSet;
use std::sync::{Arc, Mutex, MutexGuard};

/// The projects whose task rows may have changed since someone last asked.
/// One caller waits for them.
#[derive(Default)]
pub(crate) struct TaskChanges {
    pending: Mutex<BTreeSet<String>>,
    wake: tokio::sync::Notify,
}

impl TaskChanges {
    pub(crate) fn mark(&self, namespace: &str) {
        self.pending().insert(namespace.to_string());
        self.wake.notify_one();
    }

    /// Marks when dropped: after the write, also when it failed or the caller
    /// gave up. A write that goes on without its caller holds the store's
    /// turn, so a read that starts after the mark waits for it.
    pub(crate) fn mark_after(self: &Arc<Self>, namespace: &str) -> MarkAfter {
        MarkAfter {
            changes: self.clone(),
            namespace: namespace.to_string(),
        }
    }

    pub(crate) fn take(&self) -> BTreeSet<String> {
        std::mem::take(&mut *self.pending())
    }

    /// Returns at once when something is pending.
    pub(crate) async fn changed(&self) {
        // A mark between the check and the wait leaves a permit behind.
        while self.pending().is_empty() {
            self.wake.notified().await;
        }
    }

    fn pending(&self) -> MutexGuard<'_, BTreeSet<String>> {
        self.pending.lock().unwrap_or_else(|e| e.into_inner())
    }
}

#[must_use = "it marks when dropped, so it has to live as long as the write"]
pub(crate) struct MarkAfter {
    changes: Arc<TaskChanges>,
    namespace: String,
}

impl Drop for MarkAfter {
    fn drop(&mut self) {
        self.changes.mark(&self.namespace);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    async fn is_pending(changes: &TaskChanges) -> bool {
        let wait = Duration::from_millis(50);
        tokio::time::timeout(wait, changes.changed()).await.is_ok()
    }

    #[tokio::test]
    async fn a_mark_before_waiting_is_not_lost() {
        let changes = TaskChanges::default();
        changes.mark("a");
        assert!(is_pending(&changes).await);
        assert!(is_pending(&changes).await, "waiting takes nothing");
        assert_eq!(changes.take(), BTreeSet::from(["a".to_string()]));
        assert!(!is_pending(&changes).await);

        let (_, came) = tokio::join!(async { changes.mark("b") }, is_pending(&changes));
        assert!(came);
    }

    #[test]
    fn marks_for_one_project_are_joined() {
        let changes = TaskChanges::default();
        for namespace in ["b", "a", "b"] {
            changes.mark(namespace);
        }
        let both = BTreeSet::from(["a".to_string(), "b".to_string()]);
        assert_eq!(changes.take(), both);
        assert!(changes.take().is_empty());
    }

    #[tokio::test]
    async fn a_dropped_write_still_marks() {
        let changes = Arc::new(TaskChanges::default());
        let write = async {
            let _mark = changes.mark_after("a");
            std::future::pending::<()>().await;
        };
        let gave_up = tokio::time::timeout(Duration::from_millis(10), write).await;
        assert!(gave_up.is_err());
        assert_eq!(changes.take().len(), 1);

        let mark = changes.mark_after("a");
        assert!(changes.take().is_empty(), "not before the write is over");
        drop(mark);
        assert_eq!(changes.take().len(), 1);
    }
}
