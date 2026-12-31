//! Shared, bounded helpers for CPU rasterization and MPEG reconstruction.
//! Keep the caller busy and never depend on another subsystem for progress.
use rayon_core::{ThreadPool, ThreadPoolBuilder};
use std::sync::OnceLock;

pub(crate) const LANES: usize = 4;

#[cfg(target_os = "macos")]
const QOS_CLASS_USER_INITIATED: u32 = 0x19; // <sys/qos.h>

/// Set once on workers whose results can block the next field.
pub(crate) fn set_worker_qos() {
    #[cfg(target_os = "macos")]
    {
        unsafe extern "C" {
            fn pthread_set_qos_class_self_np(class: u32, relative_priority: i32) -> i32;
        }
        // SAFETY: only affects the calling thread. If macOS declines the
        // request, the worker can continue at its existing priority.
        unsafe {
            pthread_set_qos_class_self_np(QOS_CLASS_USER_INITIATED, 0);
        }
    }
}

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
            .start_handler(|_| set_worker_qos())
            .build()
            .ok()
    })
    .as_ref()
}

#[cfg(all(test, target_os = "macos"))]
#[test]
fn render_workers_request_user_initiated_qos() {
    unsafe extern "C" {
        fn qos_class_self() -> u32;
    }
    if let Some(pool) = helpers() {
        // SAFETY: reads the QoS class of the current pool thread.
        let classes = pool.broadcast(|_| unsafe { qos_class_self() });
        assert_eq!(
            classes,
            vec![QOS_CLASS_USER_INITIATED; pool.current_num_threads()]
        );
    }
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
