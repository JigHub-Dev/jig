//! What is computed for a caller that only reads stops once it has left.

use jig_git::stoppable;

use crate::events::left;
use crate::server::Server;
use crate::util::Result;

impl Server {
    /// Runs `work`, which changes nothing but caches, for as long as its caller is there.
    pub(crate) fn while_asked<T>(&self, work: impl FnOnce() -> Result<T>) -> Result<T> {
        #[cfg(test)]
        let (steps, delay) = self.stop_probe.armed();
        let stop = move || {
            #[cfg(test)]
            {
                steps.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                std::thread::sleep(delay);
            }
            left()
        };
        stoppable(stop, work)
    }
}

/// How often the loops of [`Server::while_asked`] asked, and how long a test makes each ask last.
#[derive(Default)]
pub(crate) struct Probe {
    #[cfg(test)]
    pub(crate) steps: std::sync::Arc<std::sync::atomic::AtomicU64>,
    #[cfg(test)]
    pub(crate) delay_ms: std::sync::atomic::AtomicU64,
}

#[cfg(test)]
impl Probe {
    fn armed(
        &self,
    ) -> (
        std::sync::Arc<std::sync::atomic::AtomicU64>,
        std::time::Duration,
    ) {
        let delay = self.delay_ms.load(std::sync::atomic::Ordering::SeqCst);
        let delay = std::time::Duration::from_millis(delay);
        (std::sync::Arc::clone(&self.steps), delay)
    }
}

#[cfg(test)]
mod tests;
