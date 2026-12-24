use super::animated;
use indicatif::{ProgressBar, ProgressDrawTarget};
use std::time::Duration;
use tokio::task::JoinHandle;

/// How long an operation runs before its spinner appears, so that fast calls do not flicker.
const SPINNER_DELAY: Duration = Duration::from_millis(250);

/// A spinner on stderr for the length of a wait. It is cleared when dropped, so that nothing is
/// left on the line the next output starts on, whether the wait ended, failed or was interrupted.
/// Must be started inside a Tokio runtime.
pub struct Spinner {
    bar: ProgressBar,
    reveal: Option<JoinHandle<()>>,
}

impl Spinner {
    /// A spinner that is not `shown` draws nothing, and neither does one whose stderr is not a
    /// terminal.
    pub fn start(message: &str, shown: bool) -> Self {
        let bar = animated(
            ProgressBar::hidden().with_message(message.to_string()),
            "{spinner} {msg} {elapsed}",
        );
        let reveal = shown.then(|| {
            let bar = bar.clone();
            tokio::spawn(async move {
                tokio::time::sleep(SPINNER_DELAY).await;
                bar.set_draw_target(ProgressDrawTarget::stderr());
            })
        });
        Self { bar, reveal }
    }
}

impl Drop for Spinner {
    fn drop(&mut self) {
        if let Some(reveal) = self.reveal.take() {
            reveal.abort();
        }
        self.bar.finish_and_clear();
    }
}
