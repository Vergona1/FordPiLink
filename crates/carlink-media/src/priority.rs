//! The priority of a single thread (Linux only; a no-op elsewhere).

/// Gives the calling thread this nice value. The programs that it starts get the same.
/// The service unit must allow it (`LimitNICE`); without that the thread keeps its value.
#[cfg(target_os = "linux")]
#[allow(unsafe_code)]
pub fn set_nice(nice: i32, thread: &'static str) {
    // SAFETY: setpriority has no memory preconditions. On Linux 0 means the calling thread.
    if unsafe { libc::setpriority(libc::PRIO_PROCESS, 0, nice) } != 0 {
        tracing::info!(
            error = %std::io::Error::last_os_error(),
            nice,
            thread,
            "the thread keeps its normal priority"
        );
    }
}

#[cfg(not(target_os = "linux"))]
pub fn set_nice(_nice: i32, _thread: &'static str) {}
