//! Compare the embedded engine with Node. Each case under tests/fixtures/transform/engine
//! is a CommonJS handler that writes a probe with its observations. The corresponding
//! JSON file holds Node's answers, recorded with golden.sh.

mod support;

use serde_json::json;
use serde_json::Value;
use support::http::{self, Reply};
use support::{entries, fixtures, zip_of, Scratch};

/// What Node reported for a case.
fn node(case: &str) -> Value {
    let file = fixtures().join("transform/engine").join(format!("{case}.json"));
    serde_json::from_slice::<Value>(&std::fs::read(file).unwrap()).unwrap()["checks"].clone()
}

/// Run a handler and return the checks it wrote to data/probe.json.
fn probe(scratch: &Scratch, source: &str, extra: &[&str], env: &[(&str, &str)]) -> Value {
    zip_of(&[("handler.js", source)], &scratch.path("handler.zip"));
    let mut args = vec!["transform", "--input-zip", "prepared.zip", "--transform-zip", "handler.zip", "--output-zip", "out.zip"];
    args.extend(extra);
    let mut vars = vec![("TZ", "UTC")];
    vars.extend(env);
    let ran = scratch.run_with(&args, &vars);
    assert_eq!(ran.code, 0, "{}", ran.stderr);
    serde_json::from_slice::<Value>(&entries(&scratch.path("out.zip"))["data/probe.json"]).unwrap()["checks"].clone()
}

/// Every check of a case, compared one by one so a failure names the check.
fn same(case: &str) {
    alike(case, &[]);
}

/// As `same`, leaving out entries of a check that are known to differ: `(check, entry)`.
fn alike(case: &str, known: &[(&str, &str)]) {
    let scratch = Scratch::new();
    prepared(&scratch, "");
    let source = std::fs::read_to_string(fixtures().join("transform/engine").join(format!("{case}.js"))).unwrap();
    let mut found = probe(&scratch, &source, &[], &[]);
    let mut wanted = node(case);
    for (check, entry) in known {
        for side in [&mut found, &mut wanted] {
            assert!(side[check].as_object_mut().unwrap().remove(*entry).is_some(), "{check} has no entry {entry}");
        }
    }
    let differing: Vec<String> = wanted
        .as_object()
        .unwrap()
        .iter()
        .filter(|(name, value)| found.get(name.as_str()) != Some(value))
        .map(|(name, value)| {
            format!("{name}:\n  node    {value}\n  engine  {}", found.get(name.as_str()).unwrap_or(&Value::Null))
        })
        .collect();
    assert!(differing.is_empty(), "{case} differs from Node:\n{}", differing.join("\n"));
}

#[test]
fn runs_the_main_function_a_script_guards_with_require_main() {
    same("main");
}

#[test]
fn formats_numbers_for_en_us_as_node_does() {
    same("numbers");
}

#[test]
fn orders_strings_with_locale_compare_as_node_does() {
    same("collation");
}

#[test]
fn reads_and_prints_dates_as_node_does() {
    // Three texts no county prints keep the engine's own reading; V8 gives
    // Invalid Date for the first two and 1976-07-03T22:00:00Z for the third.
    alike("dates", &[("parsed", r#""Q1 2020""#), ("parsed", r#""x2020-01-05""#), ("parsed", r#""Jul 4, 1976 GMT+2""#)]);
}

#[test]
fn takes_urls_and_their_queries_apart_as_node_does() {
    same("urls");
}

#[test]
fn offers_the_node_modules_and_globals_scripts_use() {
    same("modules");
}

/// Ask the local server named in the endpoint capture.
const ASKS: &str = r#"
const http = require('http');
const get = (url, options) =>
  new Promise((resolve) => {
    const heard = (res) => {
      let body = '';
      res.on('data', (chunk) => (body += chunk));
      res.on('end', () => resolve({ status: res.statusCode, type: res.headers['content-type'] || null, body }));
    };
    (options ? http.get(url, options, heard) : http.get(url, heard)).on('error', (error) => resolve({ error: error.code }));
  });
exports.handler = async ({ readCapture, writeJson }) => {
  const base = await readCapture('endpoint');
  const checks = { https: typeof require('https').get };
  checks.get = await get(`${base}/polygon?id=12`);
  checks.missing = await get(`${base}/missing`);
  checks.moved = await get(`${base}/moved`);
  checks.refused = await get('http://127.0.0.1:1/none');
  checks.headers = await get(`${base}/echo`, { headers: { 'X-County': 'volusia' } });
  await writeJson('probe', { checks });
};
"#;

fn prepared(scratch: &Scratch, endpoint: &str) {
    let manifest = r#"{"version":2,"captures":[{"name":"endpoint","path":"captures/endpoint.txt"}]}"#;
    zip_of(&[("captures.json", manifest), ("captures/endpoint.txt", endpoint)], &scratch.path("prepared.zip"));
}

fn county_server() -> http::Server {
    http::serve(|request| match request.path.as_str() {
        "/polygon?id=12" => Reply {
            status: 200,
            headers: vec![("Content-Type".into(), "application/json".into())],
            body: br#"{"rings":[[1,2]]}"#.to_vec(),
        },
        "/echo" => {
            let said = json!({ "method": request.method, "county": request.header("x-county") });
            Reply {
                status: 200,
                headers: vec![("content-type".into(), "application/json".into())],
                body: said.to_string().into_bytes(),
            }
        }
        "/moved" => {
            Reply { status: 302, headers: vec![("Location".into(), "/polygon?id=12".into())], body: b"over there".to_vec() }
        }
        _ => Reply { status: 404, headers: Vec::new(), body: b"gone".to_vec() },
    })
}

#[test]
fn lets_a_handler_ask_a_server_with_http_get() {
    let server = county_server();
    let scratch = Scratch::new();
    prepared(&scratch, &server.url);
    let online = [("ELEPHANT_OFFLINE", "0")];
    let found = probe(&scratch, ASKS, &[], &online);
    assert_eq!(
        found,
        json!({
            "https": "function",
            "get": { "status": 200, "type": "application/json", "body": r#"{"rings":[[1,2]]}"# },
            "missing": { "status": 404, "type": null, "body": "gone" },
            // a redirect is handed to the script, as in Node
            "moved": { "status": 302, "type": null, "body": "over there" },
            "refused": { "error": "ECONNREFUSED" },
            "headers": { "status": 200, "type": "application/json", "body": r#"{"method":"GET","county":"volusia"}"# },
        })
    );
}

#[test]
fn keeps_handlers_off_the_network_when_offline() {
    let server = county_server();
    let scratch = Scratch::new();
    prepared(&scratch, &server.url);
    let asks = r#"
exports.handler = async ({ readCapture, writeJson }) => {
  const base = await readCapture('endpoint');
  const get = await new Promise((resolve) => require('http')
    .get(`${base}/polygon?id=12`, () => resolve('sent'))
    .on('error', (error) => resolve(error.code)));
  await writeJson('probe', { checks: { get } });
};
"#;
    let found = probe(&scratch, asks, &["--offline"], &[]);
    assert_eq!(found, json!({ "get": "EOFFLINE" }));
    assert!(server.requests().is_empty(), "{:?}", server.requests());
}

/// What the engine cannot answer as Node does, it refuses: a wrong answer would end up in county data unseen.
#[test]
fn refuses_what_it_cannot_answer_as_node_does() {
    let scratch = Scratch::new();
    prepared(&scratch, "");
    let asks = r#"
const tryit = (run) => {
  try {
    return run();
  } catch (error) {
    return error.name;
  }
};
const url = new URL('https://ex.com/a?b=1');
url.pathname = '/changed';
const checks = {
  date_text: [tryit(() => new Date(0).toLocaleDateString()), tryit(() => new Date(0).toLocaleTimeString()), tryit(() => new Date(0).toLocaleString('en-US'))],
  // padded base64 is read as Node reads it (modules.js); what Node reads leniently is refused
  encodings: [tryit(() => Buffer.from('aGk', 'base64')), tryit(() => Buffer.from('hi').toString('base64'))],
  url_kept: url.href,
  absent: ['fetch', 'URLSearchParams', 'TextDecoder', 'setInterval', 'structuredClone'].filter((name) => typeof globalThis[name] !== 'undefined'),
  modules: ['util', 'assert', 'os', 'events', 'child_process'].map((name) => tryit(() => require(name)).code || tryit(() => require(name))),
};
exports.handler = ({ writeJson }) => writeJson('probe', { checks });
"#;
    let found = probe(&scratch, asks, &[], &[]);
    assert_eq!(
        found,
        json!({
            "date_text": ["RangeError", "RangeError", "RangeError"],
            "encodings": ["Error", "TypeError"],
            "url_kept": "https://ex.com/a?b=1",
            "absent": [],
            "modules": ["Error", "Error", "Error", "Error", "Error"],
        })
    );
}
