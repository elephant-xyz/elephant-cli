//! Manifest sources with `browser: {required: true, engine: camoucat}`: the CLI launches Camoucat itself.

mod support;

use serde_json::json;
use support::{entries, http, write_file, Ran, Scratch};

fn county(dir: &Scratch, browser: &str) {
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

fn plan(dir: &Scratch) -> Ran {
    let conf = dir.path("conf");
    let args =
        ["--json", "prepare", "--plan", "--state", "AZ", "--county", "Pinal", "--data-group", "Permit", "--data-group", "County"];
    dir.run_with(&args, &[("ELEPHANT_CLI_CONFIGURATIONS", conf.to_str().unwrap())])
}

#[test]
fn plan_carries_the_required_browser_only_on_the_source_that_declares_it() {
    let dir = Scratch::new();
    county(&dir, ", browser: {required: true, engine: camoucat}");
    let ran = plan(&dir);
    assert_eq!(ran.code, 0, "{}", ran.stderr);
    assert_eq!(
        ran.json()["sources"],
        json!({
            "assessor": {"mode": "direct", "host": "assessor.example.org"},
            "reports": {
                "mode": "list",
                "host": "reports.example.org",
                "browser": {"required": true, "engine": "camoucat"}
            }
        })
    );
}

#[test]
fn rejects_every_other_browser_declaration() {
    for (browser, reason) in [
        ("", "must be a mapping"),
        ("camoucat", "must be a mapping"),
        ("{}", "missing \"required\""),
        ("{required: true}", "missing \"engine\""),
        ("{engine: camoucat}", "missing \"required\""),
        ("{required: false, engine: camoucat}", "required must be true"),
        ("{required: \"true\", engine: camoucat}", "required must be true"),
        ("{required: true, engine: chrome}", "unsupported engine \"chrome\"; expected camoucat"),
        ("{required: true, engine: Camoucat}", "unsupported engine \"Camoucat\""),
        ("{required: true, engine: camoucat, pythonPath: /opt/python}", "unknown field \"pythonPath\""),
        ("{required: true, engine: camoucat, proxy: x}", "unknown field \"proxy\""),
    ] {
        let dir = Scratch::new();
        county(&dir, &format!(", browser: {browser}"));
        let ran = plan(&dir);
        assert_eq!(ran.code, 2, "{browser}: {}", ran.stdout);
        assert!(ran.stderr.contains("source \"reports\" browser"), "{browser}: {}", ran.stderr);
        assert!(ran.stderr.contains(reason), "{browser}: {}", ran.stderr);
    }
}

const REQUIRED: &str = ", browser: {required: true, engine: camoucat}";
const WORKBOOK: [u8; 6] = [0x50, 0x4b, 0x03, 0x04, 0x00, 0xff];

/// The index opens a session. Only that session gets the workbook.
fn site() -> http::Server {
    http::serve(|request| match request.path.as_str() {
        "/index" => http::Reply {
            status: 200,
            headers: vec![("content-type".into(), "text/html".into()), ("set-cookie".into(), "session=1; Path=/".into())],
            body: b"<html><body><a href=\"/report.xlsx\">October</a></body></html>".to_vec(),
        },
        "/report.xlsx" if request.header("cookie") == Some("session=1") => http::Reply {
            status: 200,
            headers: vec![("content-type".into(), "application/vnd.ms-excel".into())],
            body: WORKBOOK.to_vec(),
        },
        _ => http::status(403),
    })
}

/// Run one operation of the `reports` source with `handler`, in the fake Camoucat, or in the one
/// ELEPHANT_CAMOUCAT_PYTHON names. The fake logs to browser.log.
fn prepare(dir: &Scratch, operation: &str, handler: &str, flags: &[&str], env: &[(&str, &str)]) -> Ran {
    county(dir, REQUIRED);
    write_file(&dir.0, "conf/states/AZ/Pinal/sources/reports/prepare/handler.js", handler);
    let mut args = vec!["--json", "prepare", operation, "--state", "AZ", "--county", "Pinal", "--source", "reports"];
    args.extend(match operation {
        "list" => ["--from", "2026-10-01", "--to", "2026-10-31", "--output-jsonl", "rows.jsonl"].as_slice(),
        _ => ["--input", "row.json", "--output-zip", "out.zip"].as_slice(),
    });
    args.extend(flags);
    let (conf, log) = (dir.path("conf"), dir.path("browser.log"));
    let python = python();
    let mut vars = vec![
        ("ELEPHANT_CLI_CONFIGURATIONS", conf.to_str().unwrap()),
        ("ELEPHANT_CAMOUCAT_PYTHON", python.as_str()),
        ("CAMOUCAT_LOG", log.to_str().unwrap()),
    ];
    vars.extend(env);
    dir.run_with(&args, &vars)
}

fn python() -> String {
    std::env::var("ELEPHANT_CAMOUCAT_PYTHON")
        .unwrap_or_else(|_| support::fixtures().join("camoucat/python").to_str().unwrap().to_owned())
}

/// What the fake Camoucat logged: `launch` with its options, then `close`. `None` with a real one.
fn log(dir: &Scratch) -> Option<Vec<String>> {
    if std::env::var_os("ELEPHANT_CAMOUCAT_PYTHON").is_some() {
        return None;
    }
    let text = std::fs::read_to_string(dir.path("browser.log")).unwrap_or_default();
    Some(text.lines().map(|line| line.split(' ').next().unwrap_or_default().to_owned()).collect())
}

#[test]
fn list_and_fetch_run_in_one_managed_session_each() {
    let site = site();
    let dir = Scratch::new();
    let index = format!("{}/index", site.url);
    let ran = prepare(
        &dir,
        "list",
        &format!(
            "export async function list({{ tools: {{ page }} }}) {{
                const reply = await page.goto('{index}');
                if (reply.status !== 200 || await page.url() !== '{index}' || !reply.text().includes('October')
                    || !(await page.content()).includes('October')) throw Error('wrong page');
                return [{{ url: '{}/report.xlsx' }}];
            }}",
            site.url
        ),
        &[],
        &[],
    );
    assert_eq!(ran.code, 0, "{}", ran.stderr);
    assert_eq!(ran.json()["script"]["browser"], json!({"required": true, "engine": "camoucat"}));
    if let Some(log) = log(&dir) {
        assert_eq!(log, ["launch", "close"]);
    }

    let row = dir.text("rows.jsonl");
    let ran = prepare(
        &dir,
        "fetch",
        &format!(
            "export async function fetch({{ tools: {{ page, capture }} }}) {{
                await page.goto('{index}');
                await capture.save('october', await page.fetch({row}.url));
            }}"
        ),
        &[],
        &[],
    );
    assert_eq!(ran.code, 0, "{}", ran.stderr);
    assert_eq!(entries(&dir.path("out.zip"))["captures/october.bin"], WORKBOOK);
    if let Some(log) = log(&dir) {
        assert_eq!(log, ["launch", "close", "launch", "close"]);
    }
    let seen = site.requests();
    let paths: Vec<_> = seen.iter().map(|request| request.path.as_str()).filter(|path| *path != "/favicon.ico").collect();
    assert_eq!(paths, ["/index", "/index", "/report.xlsx"]);
    assert!(seen.iter().all(|request| request.header("user-agent").unwrap().contains("Firefox")));
}

/// A handler that visits the site first, so a request there proves that it ran.
fn visit(site: &http::Server) -> String {
    format!(
        "export async function fetch({{ tools }}) {{
            if (!tools.page) await tools.http.get('{0}/index');
            await tools.page.goto('{0}/index');
            await tools.capture.html('page');
        }}",
        site.url
    )
}

#[test]
fn fails_before_the_handler_runs_when_the_browser_is_unavailable() {
    let site = site();
    for (flags, python, reason) in [
        ([].as_slice(), "", "set ELEPHANT_CAMOUCAT_PYTHON to the absolute path"),
        (&[], "python3", "set ELEPHANT_CAMOUCAT_PYTHON to the absolute path"),
        (&[], "/no/such/python", "cannot start /no/such/python"),
        (&[], "/bin/echo", "camoucat"),
        (&["--cdp-url", "ws://127.0.0.1:9"], "/bin/echo", "--cdp-url"),
        (&["--bidi-url", "ws://127.0.0.1:9", "--target-id", "tab"], "/bin/echo", "--bidi-url"),
    ] {
        let dir = Scratch::new();
        let ran = prepare(&dir, "fetch", &visit(&site), flags, &[("ELEPHANT_CAMOUCAT_PYTHON", python)]);
        assert_eq!(ran.code, 2, "{python}: {}", ran.stdout);
        let report = ran.json();
        assert_eq!(report["error_kind"], "browser_unavailable", "{python}: {report}");
        assert!(report["error"].as_str().unwrap().contains(reason), "{python}: {report}");
        assert_eq!(report["script"]["browser"]["engine"], "camoucat");
        assert!(!dir.path("out.zip").exists());
    }
    assert!(site.requests().is_empty());
}

#[test]
fn a_missing_browser_build_is_reported_and_not_downloaded() {
    let dir = Scratch::new();
    if log(&dir).is_none() {
        return;
    }
    let site = site();
    let ran = prepare(&dir, "fetch", &visit(&site), &[], &[("CAMOUCAT_MISSING", "1")]);
    assert_eq!(ran.code, 2);
    assert_eq!(ran.json()["error_kind"], "browser_unavailable");
    assert!(ran.stderr.contains("Camoucat is not installed"), "{}", ran.stderr);
    assert!(site.requests().is_empty());
}

#[test]
fn plain_http_cannot_replace_the_required_browser() {
    let site = site();
    for call in ["http.get('URL')", "http.request({ url: 'URL', method: 'POST', body: 'a=b' })", "capture.download('a', { url: 'URL' })"]
    {
        let dir = Scratch::new();
        let handler =
            format!("export async function fetch({{ tools: {{ http, capture }} }}) {{ await {}; }}", call.replace("URL", &site.url));
        let ran = prepare(&dir, "fetch", &handler, &[], &[]);
        assert_eq!(ran.code, 2, "{call}");
        assert!(ran.stderr.contains("requires camoucat"), "{call}: {}", ran.stderr);
        assert!(ran.stderr.contains("tools.page"), "{call}: {}", ran.stderr);
    }
    assert!(site.requests().is_empty());
}

#[test]
fn a_source_without_the_field_needs_no_browser() {
    let site = site();
    let dir = Scratch::new();
    county(&dir, REQUIRED);
    let handler = format!(
        "export async function fetch({{ tools }}) {{
            if (tools.page) throw Error('unexpected page');
            await tools.capture.save('page', await tools.http.get('{}/index'));
        }}",
        site.url
    );
    write_file(&dir.0, "conf/states/AZ/Pinal/sources/assessor/prepare/handler.js", &handler);
    let args = "--json prepare fetch --state AZ --county Pinal --source assessor --input row.json --output-zip out.zip";
    let ran =
        dir.run_with(&args.split(' ').collect::<Vec<_>>(), &[("ELEPHANT_CLI_CONFIGURATIONS", dir.path("conf").to_str().unwrap())]);
    assert_eq!(ran.code, 0, "{}", ran.stderr);
    assert!(ran.json()["script"].get("browser").is_none());
}
