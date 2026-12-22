//! Request-scoped stderr capture for `serve`, falling back to process stderr in one-shot mode.

use std::cell::RefCell;
use std::panic::{catch_unwind, UnwindSafe};
use std::thread;

thread_local! {
    static SINK: RefCell<Option<String>> = const { RefCell::new(None) };
}

/// Write `text` to the active request-scoped stderr sink, or to process stderr if none is active.
pub fn write(text: &str) {
    if text.is_empty() {
        return;
    }
    if !SINK.with_borrow_mut(|slot| slot.as_mut().map(|buf| buf.push_str(text)).is_some()) {
        eprint!("{text}");
    }
}

/// Write `line` followed by a newline to the active request-scoped stderr sink, or to process stderr.
pub fn writeln(line: &str) {
    write(&format!("{line}\n"));
}

/// Run `f` while capturing all `diag::write` / `diag::writeln` output on this thread,
/// catching panics so the sink is always restored and partial logs are still returned.
pub fn capture_unwind<R>(f: impl FnOnce() -> R + UnwindSafe) -> (thread::Result<R>, String) {
    let previous = SINK.replace(Some(String::new()));
    let result = catch_unwind(f);
    let captured = SINK.replace(previous).unwrap_or_default();
    (result, captured)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn captures_logs_and_recovers_on_panic() {
        let (ok, out) = capture_unwind(|| {
            write("hello ");
            writeln("world");
            42
        });
        assert_eq!(ok.unwrap(), 42);
        assert_eq!(out, "hello world\n");

        let (err, out) = capture_unwind(|| {
            writeln("before panic");
            panic!("boom");
        });
        assert!(err.is_err());
        assert_eq!(out, "before panic\n");

        assert!(SINK.with_borrow(Option::is_none));
    }
}
