//! Real-time CPU scheduling for the threads a frame waits on.
//!
//! An application that is starting up keeps every CPU busy for a while, and a compositor
//! thread that then has to queue for one misses its frame. The lowest real-time priority
//! puts these threads ahead of ordinary programs and still behind audio, which asks for a
//! higher one. A higher nice value was measured too and did not help enough.
//!
//! Only the main thread and the thread the config runs on get it: they spend most of a
//! frame's time and wait for each other. It needs `CAP_SYS_NICE`, see
//! [`crate::gpu_priority`]; without it everything runs as usual.

use tracing::{info, warn};

/// Set to `0` to keep ordinary scheduling, e.g. while a config hogs the CPU.
const ENV: &str = "SHOJI_REALTIME";

/// Schedule the calling thread ahead of ordinary programs, if this process may do that.
/// `thread` names it in the log. Threads and programs it starts do not inherit this.
pub fn raise_current_thread(thread: &str) {
    if std::env::var_os(ENV).is_some_and(|value| value == "0") {
        info!(thread, "real-time CPU scheduling is off ({ENV}=0)");
        return;
    }
    if !crate::gpu_priority::is_permitted() {
        info!(
            thread,
            "ordinary CPU scheduling: ShojiWM does not have CAP_SYS_NICE"
        );
        return;
    }
    match crate::gpu_priority::with_privilege(set_realtime) {
        Ok(()) => info!(thread, "real-time CPU scheduling with CAP_SYS_NICE"),
        Err(error) => warn!(thread, ?error, "failed to get real-time CPU scheduling"),
    }
}

fn set_realtime() -> std::io::Result<()> {
    // SAFETY: plain system calls; 0 is the calling thread, and `param` outlives the call.
    let result = unsafe {
        let param = libc::sched_param {
            sched_priority: libc::sched_get_priority_min(libc::SCHED_RR),
        };
        // The kernel gives whatever this thread forks or clones ordinary scheduling.
        libc::sched_setscheduler(0, libc::SCHED_RR | libc::SCHED_RESET_ON_FORK, &param)
    };
    if result == 0 {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn policy() -> i32 {
        unsafe { libc::sched_getscheduler(0) }
    }

    #[test]
    fn children_of_a_raised_thread_are_scheduled_normally() {
        // In a thread of its own, to leave the test runner's alone.
        std::thread::spawn(|| {
            if set_realtime().is_err() {
                // Not permitted, which is the usual case: nothing may have changed.
                assert_eq!(policy(), libc::SCHED_OTHER);
                return;
            }
            assert_eq!(policy(), libc::SCHED_RR | libc::SCHED_RESET_ON_FORK);
            let child = std::thread::spawn(policy).join().unwrap();
            assert_eq!(child, libc::SCHED_OTHER);
        })
        .join()
        .unwrap();
    }
}
