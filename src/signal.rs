//! Minimal POSIX SIGTERM/SIGINT handler for one-shot transforms so `mac-ocr` is killed and
//! temporary workspaces are dropped before exiting.

use std::ffi::{c_int, c_uint};
use std::sync::atomic::{AtomicI32, Ordering};

const SIGINT: c_int = 2;
const SIGTERM: c_int = 15;
const SIG_IGN: usize = 1;
/// Fallback bound if a caught signal lands during an unpolled blocking call.
const GRACE_SECONDS: c_uint = 2;

static SIGNAL: AtomicI32 = AtomicI32::new(0);

extern "C" {
    fn alarm(seconds: c_uint) -> c_uint;
    fn signal(sig: c_int, handler: usize) -> usize;
}

extern "C" fn handle(sig: c_int) {
    if SIGNAL.swap(sig, Ordering::SeqCst) == 0 {
        unsafe { alarm(GRACE_SECONDS) };
    }
}

/// Install async-signal-safe handlers for SIGINT and SIGTERM, preserving SIG_IGN.
pub fn install() {
    for sig in [SIGINT, SIGTERM] {
        unsafe {
            if signal(sig, handle as *const () as usize) == SIG_IGN {
                signal(sig, SIG_IGN);
            }
        }
    }
}

pub fn interrupted() -> bool {
    SIGNAL.load(Ordering::Relaxed) != 0
}

pub fn caught() -> Option<i32> {
    Some(SIGNAL.load(Ordering::Relaxed)).filter(|&sig| sig != 0)
}

pub fn name() -> &'static str {
    match SIGNAL.load(Ordering::Relaxed) {
        SIGINT => "SIGINT",
        SIGTERM => "SIGTERM",
        _ => "signal",
    }
}
