//! The Camoucat session of a source that requires it: started for one `prepare list` or `prepare fetch`,
//! driven over stdio through `camoucat.py`, and closed with the invocation.

use crate::frames::Frames;
use crate::Fail;
use serde_json::{json, Value};
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{channel, Receiver};
use std::time::{Duration, Instant};

pub const PYTHON: &str = "ELEPHANT_CAMOUCAT_PYTHON";

/// The source's required browser cannot run here. Nothing was requested from the source.
#[derive(Debug)]
pub struct Unavailable(pub String);

impl std::fmt::Display for Unavailable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "the source requires camoucat: {}", self.0)
    }
}

impl std::error::Error for Unavailable {}

pub struct Camoucat {
    child: Child,
    /// Closing it ends the session: `camoucat.py` then stops its whole process group, also when this process dies.
    stdin: Option<ChildStdin>,
    lines: Receiver<String>,
    stderr: std::fs::File,
    frames: Frames,
    deadline: Instant,
}

impl Camoucat {
    pub fn launch(python: Option<&str>, proxy: Option<u16>, deadline: Instant) -> Result<Self, Fail> {
        let unavailable = |reason: String| Unavailable(reason);
        let python = python.unwrap_or_default();
        if !Path::new(python).is_absolute() {
            let reason = format!("set {PYTHON} to the absolute path of a Python interpreter that has camoucat installed");
            return Err(unavailable(reason).into());
        }
        let stderr = tempfile::tempfile()?;
        let mut child = Command::new(python)
            // -I: no module from the working directory or PYTHONPATH can stand in for camoucat's.
            .args(["-I", "-u", "-c", include_str!("camoucat.py")])
            .args(proxy.map(|port| format!("socks5://127.0.0.1:{port}")))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(stderr.try_clone()?)
            .process_group(0)
            .spawn()
            .map_err(|error| unavailable(format!("cannot start {python} ({PYTHON}): {error}")))?;
        let stdin = child.stdin.take();
        let stdout = child.stdout.take().ok_or("missing camoucat stdout")?;
        let (send, lines) = channel();
        std::thread::spawn(move || BufReader::new(stdout).lines().map_while(Result::ok).try_for_each(|line| send.send(line)));
        let mut session = Self { child, stdin, lines, stderr, frames: Frames::default(), deadline };
        // The script reports once the browser is up.
        session.reply("launch").map_err(|error| unavailable(format!("{python}: {error}")))?;
        Ok(session)
    }

    /// Answer one of the browser calls of `prepare.js`.
    pub fn call(&mut self, method: &str, args: &Value) -> Result<Value, Fail> {
        let left = self.deadline.saturating_duration_since(Instant::now()).as_millis() as u64;
        let timeout = args[1].as_u64().unwrap_or(left).min(left).max(1);
        if method == "goto" {
            self.frames.clear_history();
        }
        let request = json!([method, args[0], timeout]);
        writeln!(self.stdin.as_ref().ok_or("camoucat is closed")?, "{request}")?;
        let result = self.reply(method)?;
        if method == "frames" {
            return Ok(self.frames.snapshot(args[0].as_u64().ok_or("Invalid since")?));
        }
        Ok(result)
    }

    fn reply(&mut self, method: &str) -> Result<Value, Fail> {
        loop {
            let left = self.deadline.saturating_duration_since(Instant::now());
            let line = match self.lines.recv_timeout(left) {
                Ok(line) => line,
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                    return Err(format!("camoucat timed out during {method}").into());
                }
                Err(_) => {
                    let mut log = Vec::new();
                    self.stderr.seek(SeekFrom::Start(0))?;
                    self.stderr.read_to_end(&mut log)?;
                    let log = String::from_utf8_lossy(&log);
                    let last = log.trim_end().lines().last().unwrap_or("no output");
                    return Err(format!("camoucat stopped during {method}: {last}").into());
                }
            };
            let mut message: Value = serde_json::from_str(&line).map_err(|error| format!("camoucat {method}: {error}"))?;
            if let Some(error) = message["error"].as_str() {
                return Err(error.into());
            }
            let event = &message["event"];
            if event.is_null() {
                return Ok(message["result"].take());
            }
            // A new document. Its sockets follow.
            if event["method"] == "reset" {
                self.frames.reset();
                continue;
            }
            self.frames.note(event);
        }
    }
}

impl Drop for Camoucat {
    fn drop(&mut self) {
        drop(self.stdin.take());
        // camoucat.py gives the browser five seconds to close before it kills what is left.
        let until = Instant::now() + Duration::from_secs(8);
        while Instant::now() < until {
            if !matches!(self.child.try_wait(), Ok(None)) {
                return;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}
