//! Waits for SIGINT or SIGTERM, so the program can send mDNS goodbyes and
//! stop its Cast session before it exits.

#[cfg(unix)]
fn signal_set() -> libc::sigset_t {
    // SAFETY: sigemptyset and sigaddset only write to the set that we own.
    unsafe {
        let mut set = std::mem::zeroed::<libc::sigset_t>();
        libc::sigemptyset(&mut set);
        libc::sigaddset(&mut set, libc::SIGINT);
        libc::sigaddset(&mut set, libc::SIGTERM);
        set
    }
}

/// Blocks SIGINT and SIGTERM in this thread and in every thread that it
/// starts later. Call it first in `main`.
pub fn block_signals() {
    #[cfg(unix)]
    {
        let set = signal_set();
        // SAFETY: the set is valid, and a null old-set pointer is allowed.
        unsafe {
            libc::pthread_sigmask(libc::SIG_BLOCK, &set, std::ptr::null_mut());
        }
    }
}

/// Returns when SIGINT or SIGTERM arrives. Needs [`block_signals`] first.
pub fn wait() {
    #[cfg(unix)]
    {
        let set = signal_set();
        let mut signal = 0;
        // SAFETY: the set is valid and `signal` is a valid out pointer.
        unsafe {
            libc::sigwait(&set, &mut signal);
        }
    }
    #[cfg(not(unix))]
    loop {
        std::thread::park();
    }
}
