//! Shared, bounded helpers for CPU rasterization and MPEG reconstruction.
//! Keep the caller busy and never depend on another subsystem for progress.
use rayon_core::{ThreadPool, ThreadPoolBuilder};
use std::sync::OnceLock;

pub(crate) const LANES: usize = 4;

fn helpers() -> Option<&'static ThreadPool> {
    static POOL: OnceLock<Option<ThreadPool>> = OnceLock::new();
    POOL.get_or_init(|| {
        let n = std::thread::available_parallelism().ok()?.get().min(LANES);
        if n < 2 {
            return None;
        }
        ThreadPoolBuilder::new()
            .num_threads(n - 1)
            .thread_name(|i| format!("ps2-render-{i}"))
            .build()
            .ok()
    })
    .as_ref()
}

// The slice lives until the last job joins, including on unwind. No worker
// retains pointers to guest data between batches.
pub(crate) fn run<T: Send>(jobs: &mut [T], execute: impl Fn(&mut T) + Sync) {
    if jobs.len() > 1
        && let Some(pool) = helpers()
    {
        let (local, others) = jobs.split_first_mut().unwrap();
        pool.in_place_scope(|s| {
            for job in others {
                s.spawn(|_| execute(job));
            }
            execute(local);
        });
    } else {
        jobs.iter_mut().for_each(execute);
    }
}
