//! Minimal POSIX SIGTERM/SIGINT handler so long-running transforms and OCR can unwind
//! cleanly, terminate child processes, and drop temporary workspaces before exiting.

#[cfg(unix)]
mod imp {
    use std::ffi::c_int;
    use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};

    const SIGINT: c_int = 2;
    const SIGTERM: c_int = 15;
    const SIG_DFL: usize = 0;
    const SIG_IGN: usize = 1;

    static INTERRUPTED: AtomicBool = AtomicBool::new(false);
    static SIGNAL: AtomicI32 = AtomicI32::new(0);

    extern "C" {
        fn signal(sig: c_int, handler: usize) -> usize;
        fn raise(sig: c_int) -> c_int;
    }

    extern "C" fn handle(sig: c_int) {
        SIGNAL.store(sig, Ordering::Relaxed);
        if INTERRUPTED.swap(true, Ordering::SeqCst) {
            // Second signal: restore default disposition and re-raise so a blocked process can still stop.
            unsafe {
                signal(sig, SIG_DFL);
                raise(sig);
            }
        }
    }

    /// Install async-signal-safe handlers for SIGINT and SIGTERM, preserving SIG_IGN.
    pub fn install() {
        for sig in [SIGINT, SIGTERM] {
            unsafe {
                let previous = signal(sig, handle as *const () as usize);
                if previous == SIG_IGN {
                    signal(sig, SIG_IGN);
                }
            }
        }
    }

    pub fn interrupted() -> bool {
        INTERRUPTED.load(Ordering::Relaxed)
    }

    pub fn caught() -> Option<i32> {
        interrupted().then(|| SIGNAL.load(Ordering::Relaxed)).filter(|&sig| sig > 0)
    }

    pub fn label(sig: i32) -> &'static str {
        match sig {
            SIGINT => "SIGINT",
            SIGTERM => "SIGTERM",
            _ => "signal",
        }
    }
}

#[cfg(not(unix))]
mod imp {
    pub fn install() {}

    pub fn interrupted() -> bool {
        false
    }

    pub fn caught() -> Option<i32> {
        None
    }

    pub fn label(_sig: i32) -> &'static str {
        "signal"
    }
}

pub use imp::{caught, install, interrupted, label};
