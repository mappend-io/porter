//! How much CPU Porter uses: about `cpus()` cores at once. CPU-heavy work
//! (decoding, decompressing, parsing, building) runs on tokio's blocking pool
//! through `run`, at most `cpus()` jobs at a time, however many requests want
//! it. The blocking pool itself isn't capped: it does file reads too, which
//! shouldn't wait behind CPU work.

use std::sync::{Arc, OnceLock};
use tokio::sync::Semaphore;
use tokio::task::JoinError;

static CPUS: OnceLock<usize> = OnceLock::new();
static GATE: OnceLock<Arc<Semaphore>> = OnceLock::new();

/// Set how many cores to use, once, before any work starts. Without it, every
/// core available to the process is used.
pub fn set_cpus(cpus: usize) {
    let _ = CPUS.set(cpus.max(1));
}

/// How many cores to use: for splitting one job's work across threads
pub fn cpus() -> usize {
    *CPUS.get_or_init(|| std::thread::available_parallelism().map_or(1, |n| n.get()))
}

/// Run CPU-heavy work on the blocking pool, waiting for one of the `cpus()`
/// turns first. The turn is kept until the work ends, even if the caller
/// stops waiting for it.
pub async fn run<F, T>(work: F) -> Result<T, JoinError>
where
    F: FnOnce() -> T + Send + 'static,
    T: Send + 'static,
{
    let gate = GATE.get_or_init(|| Arc::new(Semaphore::new(cpus())));
    let turn = gate.clone().acquire_owned().await.expect("never closed");
    tokio::task::spawn_blocking(move || {
        let result = work();
        drop(turn);
        result
    })
    .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[tokio::test(flavor = "multi_thread")]
    async fn no_more_jobs_run_at_once_than_cpus() {
        // Set before anything asks: this test binary's only use of the gate
        set_cpus(2);
        assert_eq!(cpus(), 2);
        static RUNNING: AtomicUsize = AtomicUsize::new(0);
        static MOST: AtomicUsize = AtomicUsize::new(0);
        let jobs: Vec<_> = (0..16)
            .map(|i| {
                tokio::spawn(run(move || {
                    let now = RUNNING.fetch_add(1, Ordering::SeqCst) + 1;
                    MOST.fetch_max(now, Ordering::SeqCst);
                    std::thread::sleep(std::time::Duration::from_millis(10));
                    RUNNING.fetch_sub(1, Ordering::SeqCst);
                    i
                }))
            })
            .collect();
        let mut sum = 0;
        for job in jobs {
            sum += job.await.unwrap().unwrap();
        }
        assert_eq!(sum, (0..16).sum::<i32>());
        assert_eq!(MOST.load(Ordering::SeqCst), 2);
    }
}
