use super::{fixtures, write_file, zip_of, Ran, Scratch};
use serde_json::{json, Value};
use std::net::TcpListener;
use std::thread;
use tungstenite::Message;

pub fn endpoint(mut reply: impl FnMut(&Value) -> Value + Send + 'static) -> (String, thread::JoinHandle<Vec<Value>>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("ws://{}/session/abc", listener.local_addr().unwrap());
    let calls = thread::spawn(move || {
        let mut socket = tungstenite::accept(listener.accept().unwrap().0).unwrap();
        let mut calls = vec![];
        while let Ok(Message::Text(text)) = socket.read() {
            let request: Value = serde_json::from_str(&text).unwrap();
            let result = reply(&request);
            // Navigation events can arrive before the command's reply.
            for event in result["events"].as_array().into_iter().flatten() {
                socket.send(Message::Text(event.to_string().into())).unwrap();
            }
            if result["noReply"] == true {
                calls.push(request);
                continue;
            }
            let answer = if let Some(reason) = result.as_str() {
                json!({"id":request["id"],"type":"error","error":"no such frame","message":reason})
            } else {
                json!({"id":request["id"],"type":"success","result":result})
            };
            calls.push(request);
            let _ = socket.send(Message::Text(answer.to_string().into()));
        }
        calls
    });
    (url, calls)
}

pub fn list(dir: &Scratch, js: &str, flags: &[&str]) -> Ran {
    let source = format!("export async function list({{ tools: {{ page }} }}) {{ {js} }}");
    zip_of(&[("handler.js", &source)], &dir.path("handler.zip"));
    let mut args = vec![
        "prepare",
        "list",
        "--prepare-zip",
        "handler.zip",
        "--from",
        "2026-01-01",
        "--to",
        "2026-01-01",
        "--output-jsonl",
        "rows.jsonl",
    ];
    args.extend(flags);
    dir.run(&args)
}

pub fn fetch(dir: &Scratch, js: &str, flags: &[&str]) -> Ran {
    zip_of(&[("handler.js", js)], &dir.path("handler.zip"));
    std::fs::write(dir.path("row.json"), r#"{"request_identifier":"1234"}"#).unwrap();
    let mut args = vec!["prepare", "fetch", "--prepare-zip", "handler.zip", "--input", "row.json", "--output-zip", "out.zip"];
    args.extend(flags);
    dir.run(&args)
}

/// An isolated Chrome profile for tests that need a real DOM.
pub struct Chrome {
    pub url: String,
    child: std::process::Child,
    profile: Scratch,
}

impl Drop for Chrome {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Chrome {
    pub fn start() -> Option<Self> {
        use std::process::Command;
        use std::time::{Duration, Instant};
        let Some(binary) = std::env::var_os("ELEPHANT_CHROME_BIN") else {
            eprintln!("skipped: set ELEPHANT_CHROME_BIN to run browser tests with Chrome");
            return None;
        };
        let profile = Scratch::new();
        let log = profile.path("chrome.log");
        let child = Command::new(binary)
            .arg(format!("--user-data-dir={}", profile.0.display()))
            .args([
                "--headless",
                "--disable-background-networking",
                "--no-first-run",
                "--disable-component-update",
                "--host-resolver-rules=MAP * ~NOTFOUND, EXCLUDE 127.0.0.1, EXCLUDE localhost",
                "--remote-debugging-port=0",
                "about:blank",
            ])
            .stderr(std::fs::File::create(&log).unwrap())
            .spawn()
            .unwrap();
        let mut chrome = Self { url: String::new(), child, profile };
        let start = Instant::now();
        loop {
            if let Ok(address) = std::fs::read_to_string(chrome.profile.path("DevToolsActivePort")) {
                if let Some((port, path)) = address.trim().split_once('\n') {
                    chrome.url = format!("ws://127.0.0.1:{port}{path}");
                    return Some(chrome);
                }
            }
            // The first Chrome launch on a fresh Ubuntu runner can take over ten seconds.
            let status = chrome.child.try_wait().unwrap();
            if status.is_some() || start.elapsed() >= Duration::from_secs(60) {
                let reason = status.map_or_else(|| "timed out".to_owned(), |s| s.to_string());
                let stderr = std::fs::read_to_string(&log).unwrap_or_default();
                panic!("Chrome did not start ({reason}) after {:?}\n{stderr}", start.elapsed());
            }
            thread::sleep(Duration::from_millis(20));
        }
    }
}

pub const REQUIRED: &str = ", browser: {required: true, engine: camoucat}";

/// A county whose `reports` source has the given extra manifest fields.
pub fn county(dir: &Scratch, browser: &str) {
    let base = "conf/states/AZ/Pinal";
    write_file(
        &dir.0,
        &format!("{base}/manifest.yaml"),
        &format!(
            "\
version: 1
sources:
  reports: {{mode: list, host: reports.example.org{browser}}}
  assessor: {{mode: direct, host: assessor.example.org}}
datasets:
  permits: {{sources: [reports]}}
  parcels: {{sources: [assessor]}}
transforms:
  permit: {{dataset: permits}}
  property: {{dataset: parcels}}
publications:
  Permit: [permit]
  County: [property]
"
        ),
    );
    write_file(&dir.0, "row.json", "{}");
    for path in ["sources/assessor/prepare", "sources/reports/prepare", "transforms/permit", "transforms/property"] {
        write_file(&dir.0, &format!("{base}/{path}/handler.js"), "export async function fetch() {}\n");
    }
}

/// The county with `handler` as its `reports` source, which requires the browser.
pub fn reports(dir: &Scratch, handler: &str) {
    county(dir, REQUIRED);
    write_file(&dir.0, "conf/states/AZ/Pinal/sources/reports/prepare/handler.js", handler);
}

/// The interpreter ELEPHANT_CAMOUCAT_PYTHON names, for a real Camoucat, or the fake one.
pub fn python() -> String {
    std::env::var("ELEPHANT_CAMOUCAT_PYTHON").unwrap_or_else(|_| fixtures().join("camoucat/python").to_str().unwrap().to_owned())
}

/// Run a list handler in each real browser there is: Chrome over CDP and the Camoucat the CLI starts itself.
pub fn list_in_real_browsers(js: &str, mut check: impl FnMut(&Scratch, Ran)) {
    if let Some(chrome) = Chrome::start() {
        let dir = Scratch::new();
        let ran = list(&dir, js, &["--cdp-url", &chrome.url, "--timeout-ms", "10000"]);
        check(&dir, ran);
    }
    if std::env::var_os("ELEPHANT_CAMOUCAT_PYTHON").is_none() {
        eprintln!("skipped: set ELEPHANT_CAMOUCAT_PYTHON to run browser tests with Camoucat");
        return;
    }
    let dir = Scratch::new();
    reports(&dir, &format!("export async function list({{ tools: {{ page }} }}) {{ {js} }}"));
    let args =
        "prepare list --state AZ --county Pinal --source reports --from 2026-01-01 --to 2026-01-01 --output-jsonl rows.jsonl";
    let conf = dir.path("conf");
    let ran = dir.run_with(&args.split(' ').collect::<Vec<_>>(), &[("ELEPHANT_CLI_CONFIGURATIONS", conf.to_str().unwrap())]);
    check(&dir, ran);
}
