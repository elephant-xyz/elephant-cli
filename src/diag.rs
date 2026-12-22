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
    let captured = SINK.with(|cell| {
        if let Some(buf) = cell.borrow_mut().as_mut() {
            buf.push_str(text);
            true
        } else {
            false
        }
    });
    if !captured {
        eprint!("{text}");
    }
}

/// Write `line` followed by a newline to the active request-scoped stderr sink, or to process stderr.
pub fn writeln(line: &str) {
    let captured = SINK.with(|cell| {
        if let Some(buf) = cell.borrow_mut().as_mut() {
            buf.push_str(line);
            buf.push('\n');
            true
        } else {
            false
        }
    });
    if !captured {
        eprintln!("{line}");
    }
}

/// Run `f` while capturing all `diag::write` / `diag::writeln` output on this thread,
/// catching panics so the sink is always restored and partial logs are still returned.
pub fn capture_unwind<R>(f: impl FnOnce() -> R + UnwindSafe) -> (thread::Result<R>, String) {
    struct Guard(Option<String>);
    impl Drop for Guard {
        fn drop(&mut self) {
            SINK.with(|cell| {
                *cell.borrow_mut() = self.0.take();
            });
        }
    }
    let previous = SINK.with(|cell| cell.borrow_mut().replace(String::new()));
    let _guard = Guard(previous);
    let result = catch_unwind(f);
    let captured = SINK.with(|cell| cell.borrow_mut().take().unwrap_or_default());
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

        // Sink must be cleared after unwind.
        let active = SINK.with(|cell| cell.borrow().is_some());
        assert!(!active);
    }
}
