//! What the daemon's checkpoint loops print about a checkpoint that did not
//! run: a failure, or a skip because checkpoints are latched off.

use crate::store::ladybug::checkpoint::is_checkpoint_skip;
use crate::util::stderr_line;
use std::time::Duration;

/// The periodic loop's running count of failures, and whether it has noted
/// that checkpoints are skipped.
#[derive(Default)]
pub(super) struct PeriodicNotes {
    failures: u32,
    skip_noted: bool,
}

impl PeriodicNotes {
    /// A checkpoint succeeded: say so if earlier ones failed, and start over.
    pub(super) fn succeeded(&mut self) {
        if self.failures > 0 {
            stderr_line(format_args!(
                "Checkpoint succeeded after {} failed attempts; those writes are on disk now.",
                self.failures
            ));
        }
        self.failures = 0;
        self.skip_noted = false;
    }

    /// A checkpoint returned an error: note it and return how long to wait.
    ///
    /// A latch skip is not a failure: nothing was attempted, and the latch
    /// printed its warning. It is noted once and keeps the normal interval.
    pub(super) fn failed(
        &mut self,
        e: &anyhow::Error,
        interval: Duration,
        backoff: fn(u32) -> Duration,
    ) -> Duration {
        if is_checkpoint_skip(e) {
            if !self.skip_noted {
                stderr_line(format_args!(
                    "Periodic checkpoints are skipped until a restart: {e}"
                ));
                self.skip_noted = true;
            }
            return interval;
        }
        self.failures += 1;
        // Say it once, then only occasionally: a busy database can refuse the
        // quiet moment for a while, and a warning per attempt would bury the
        // log without adding anything.
        if self.failures == 1 {
            stderr_line(format_args!(
                "WARNING: checkpoint failed, so recent writes stay in the log until one succeeds. Retrying: {e}"
            ));
        } else if self.failures % 10 == 0 {
            stderr_line(format_args!(
                "WARNING: {} checkpoints in a row have failed -- everything written since the last success would be lost to a hard kill: {e}",
                self.failures
            ));
        }
        backoff(self.failures)
    }
}

/// The final checkpoint was skipped because checkpoints are latched off:
/// every retry would be skipped the same way, so the error to return now.
/// `None` for any other error, which is retried.
pub(super) fn final_skip(e: &anyhow::Error) -> Option<anyhow::Error> {
    if !is_checkpoint_skip(e) {
        return None;
    }
    stderr_line(format_args!(
        "Final checkpoint skipped, because checkpoints are stopped: {e}"
    ));
    Some(anyhow::anyhow!("final checkpoint skipped: {e}"))
}
