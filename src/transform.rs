//! `transform`: turn what `prepare` captured for one parcel into lexicon
//! data-group files, ready for `validate` and `hash`.
//!
//! Two modes, chosen by the options given:
//! - **seed** (`--input-zip` only): a `seed.csv` row becomes the seed records.
//! - **handler** (`--transform-zip`): a Transform v2 handler package writes
//!   entities and relationships through a small API, and the CLI builds the
//!   data-group root from the relationships it was given.

use crate::canonical::stringify;
use crate::capture;
use crate::js::{self, Sandbox};
use crate::property::{load, names, unzip, Work};
use crate::schemas::Schemas;
use crate::Fail;
use serde_json::{json, Map, Value};
use std::collections::HashSet;
use std::io::Write;
use std::path::Path;
use std::time::Duration;

pub struct Options<'a> {
    pub input: &'a Path,
    pub output: &'a Path,
    pub package: Option<&'a Path>,
    pub group: Option<&'a str>,
    pub embed_captures: bool,
}

pub struct Done {
    pub mode: &'static str,
    /// The files written under `data/` in the output ZIP.
    pub files: Vec<String>,
}

/// Write a value the way 1.x did: compact, as `JSON.stringify` prints it.
fn save(file: &Path, value: &Value) -> Result<(), Fail> {
    Ok(std::fs::write(file, stringify(value))?)
}

fn link(name: &str) -> Value {
    json!({ "/": format!("./{name}") })
}

/// Pack the files of `data/` as the output ZIP, each under `data/`.
fn pack(data: &Path, output: &Path) -> Result<Vec<String>, Fail> {
    let listed = names(data);
    for name in listed.iter().filter(|name| name.ends_with(".json")) {
        for doc in crate::archive::documents(&load(&data.join(name))?) {
            crate::archive::pointer(doc).map_err(|error| format!("{name}: {error}"))?;
        }
    }
    if let Some(parent) = output.parent().filter(|parent| !parent.as_os_str().is_empty()) {
        std::fs::create_dir_all(parent)?;
    }
    let file = std::fs::File::create(output).map_err(|error| format!("cannot write {}: {error}", output.display()))?;
    let mut writer = zip::ZipWriter::new(file);
    let options = zip::write::SimpleFileOptions::default().compression_method(zip::CompressionMethod::Deflated);
    for name in &listed {
        writer.start_file(format!("data/{name}"), options)?;
        writer.write_all(&std::fs::read(data.join(name))?)?;
    }
    writer.finish()?;
    Ok(listed)
}

/// Seed mode: turn the first row of seed.csv into the Seed records and data-group root.
fn seed(input: &Path, data: &Path, schemas: &mut Schemas) -> Result<(), Fail> {
    let text = std::fs::read(input.join("seed.csv"))
        .map_err(|_| "seed.csv is required in the input ZIP when --transform-zip is omitted")?;
    let mut reader = csv::Reader::from_reader(text.as_slice());
    let headers = reader.headers()?.clone();
    let row = reader.records().next().ok_or("seed.csv has no data row")??;
    let field =
        |name: &str| headers.iter().position(|header| header == name).and_then(|at| row.get(at)).unwrap_or("").to_string();
    let filled = |name: &str| Some(field(name)).filter(|value| !value.is_empty());
    let county = filled("county").ok_or("County field is required in seed.csv and cannot be empty")?;
    // `{'a':['b']}` is accepted as well as JSON
    let query = match filled("multiValueQueryString") {
        None => json!({}),
        Some(text) => serde_json::from_str(&text)
            .or_else(|_| serde_json::from_str::<Value>(&text.replace("\\'", "\u{0}").replace('\'', "\"").replace('\u{0}', "'")))
            .map_err(|error| format!("multiValueQueryString in seed.csv is not JSON: {error}"))?,
    };
    let mut request = Map::new();
    request.insert("url".to_string(), json!(field("url")));
    request.insert("method".to_string(), json!(field("method")));
    request.insert("multiValueQueryString".to_string(), query);
    if let Some(headers) = filled("headers") {
        request.insert(
            "headers".to_string(),
            serde_json::from_str(&headers).map_err(|error| format!("headers in seed.csv is not JSON: {error}"))?,
        );
    }
    match (filled("json"), filled("body")) {
        (Some(_), Some(_)) => {
            return Err(
                "Both json and body fields are present in seed.csv. Only one of these fields can be processed at a time.".into()
            )
        }
        (Some(text), None) => {
            let parsed: Value = serde_json::from_str(&text).map_err(|error| format!("json in seed.csv is not JSON: {error}"))?;
            let mut headers = request.get("headers").and_then(Value::as_object).cloned().unwrap_or_default();
            headers.insert("content-type".to_string(), json!("application/json"));
            request.insert("headers".to_string(), Value::Object(headers));
            request.insert("json".to_string(), parsed);
        }
        (None, Some(text)) => {
            request.insert("body".to_string(), json!(text));
        }
        (None, None) => {}
    }
    let request = Value::Object(request);
    let street: Vec<String> =
        ["street_pre_directional", "street_number", "street_name", "street_suffix", "street_post_directional", "unit_identifier"]
            .iter()
            .filter_map(|name| filled(name))
            .collect();
    let zip = filled("postal_code").map(|code| match filled("plus_four_postal_code") {
        Some(plus) => format!("{code}-{plus}"),
        None => code,
    });
    let region: Vec<String> = [filled("state_code"), zip].into_iter().flatten().collect();
    let locality: Vec<String> =
        [filled("city_name"), Some(region.join(" ")).filter(|region| !region.is_empty())].into_iter().flatten().collect();
    let composed: Vec<String> = [street.join(" "), locality.join(", ")].into_iter().filter(|part| !part.is_empty()).collect();
    let address = filled("address").unwrap_or_else(|| composed.join(", "));
    let place = match (filled("longitude"), filled("latitude")) {
        (Some(longitude), Some(latitude)) => longitude.trim().parse::<f64>().ok().zip(latitude.trim().parse::<f64>().ok()),
        _ => None,
    };
    let coordinate = |at: usize| place.map_or(Value::Null, |place| json!([place.0, place.1][at]));
    save(
        &data.join("address.json"),
        &json!({
            "county_name": county,
            "unnormalized_address": address, "longitude": coordinate(0), "latitude": coordinate(1),
        }),
    )?;
    save(&data.join("parcel.json"), &json!({ "parcel_identifier": field("parcel_id") }))?;
    let mut unnormalized = json!({ "full_address": address, "county_jurisdiction": county });
    if place.is_some() {
        unnormalized["longitude"] = coordinate(0);
        unnormalized["latitude"] = coordinate(1);
    }
    save(&data.join("unnormalized_address.json"), &unnormalized)?;
    save(&data.join("property_seed.json"), &json!({ "parcel_id": field("parcel_id") }))?;
    save(&data.join("source_http_request.json"), &request)?;
    let cid = schemas.group("Seed")?.ok_or("Schema not found for data group type: Seed")?;
    let root = json!({ "label": "Seed", "relationships": { "address_has_parcel": link("address_has_parcel.json") } });
    save(&data.join(format!("{cid}.json")), &root)?;
    save(&data.join("address_has_parcel.json"), &json!({ "from": link("address.json"), "to": link("parcel.json") }))
}

/// What a Transform v2 handler is given, built around `call` into the CLI.
const HANDLER: &str = r#"(async (module, call, clampLimit, builtin) => {
  const exported = module && typeof module.handler === 'function' ? module : (module && module.default) || {};
  if (typeof exported.handler !== 'function') throw new Error('Transform v2 package must export a handler function');
  const limit = ((exported && exported.config) || (module && module.config) || {}).timeoutMs;
  clampLimit(call('limit', limit === undefined ? null : limit));
  const input = call('input');
  const readCapture = async (name) => call('readCapture', name);
  // the bytes of a capture as they are on disk, for a PDF or an image; `ocr(bytes)` reads its text, page by page
  const readCaptureBytes = (name) => Buffer.from(call('readCaptureBytes', name), 'base64');
  const ocr = builtin('ocr');
  const writeJson = async (name, value) => {
    if (!value || typeof value !== 'object' || Array.isArray(value)) {
      throw new TypeError('writeJson value must be a JSON object');
    }
    call('writeJson', name, value);
  };
  const writeRelationship = async (relationship) => void call('writeRelationship', relationship);
  const pages = new Map();
  const page = (name) => {
    if (!pages.has(name)) {
      const text = call('readCapture', name);
      pages.set(name, /^\s*[[{]/.test(text) ? { json: JSON.parse(text) } : { $: builtin('cheerio').load(text) });
    }
    return pages.get(name);
  };
  const own = (node, step) => node !== null && typeof node === 'object' && Object.prototype.hasOwnProperty.call(node, step);
  // A selector made only of a leading `#id` (or `html`) and `>` child steps (`name`, `name:nth-of-type(n)`,
  // `name:nth-child(n)`), as a script builds from an element it already holds, is walked down the tree from
  // its start instead of searched for: a search tests every element of the page that matches its last step,
  // which on a page with thousands of table cells costs tens of milliseconds per call. Any other selector
  // is searched as before. The walk selects exactly the elements the search would, in document order.
  const STEP = /^(?:#([A-Za-z][A-Za-z0-9_-]*)|([a-z][a-z0-9-]*)(?::nth-(of-type|child)\((\d+)\))?)$/;
  const isElement = (node) => node && (node.type === 'tag' || node.type === 'script' || node.type === 'style');
  const ids = (found) => {
    if (!found.ids) {
      found.ids = new Map();
      found.$('[id]').each((_, el) => {
        const list = found.ids.get(el.attribs.id);
        if (list) list.push(el);
        else found.ids.set(el.attribs.id, [el]);
      });
    }
    return found.ids;
  };
  const walk = (found, selector) => {
    const steps = selector.split('>').map((part) => part.trim());
    if (steps.some((part) => !STEP.test(part))) return null;
    // A first step other than an id or `html` matches anywhere in the page, not only at its top: search it.
    if (!steps[0].startsWith('#') && steps[0] !== 'html') return null;
    let nodes = null;
    for (const [at, part] of steps.entries()) {
      const [, id, name, kind, nth] = STEP.exec(part);
      if (id) {
        if (at !== 0) return null;
        nodes = ids(found).get(id) || [];
        continue;
      }
      const roots = nodes === null ? [found.$.root()[0]] : nodes;
      const next = [];
      for (const parent of roots) {
        let index = 0;
        let typed = 0;
        for (const child of parent.children || []) {
          if (!isElement(child)) continue;
          index += 1;
          if (child.name !== name) continue;
          typed += 1;
          if (!kind || Number(nth) === (kind === 'of-type' ? typed : index)) next.push(child);
        }
      }
      nodes = next;
    }
    return found.$(nodes || []);
  };
  const map = (capture, selector, target) => {
    const { entity, field } = target || {};
    if (typeof capture !== 'string') throw new TypeError('map needs the name of a capture');
    if (typeof entity !== 'string' || typeof field !== 'string' || !/^[A-Za-z_][A-Za-z0-9_]*$/.test(field)) {
      throw new TypeError('map needs a target { entity, field } with the output name of the entity and a lexicon field name');
    }
    const found = page(capture);
    if (Array.isArray(selector)) {
      if (!found.json) throw new TypeError(`map: capture ${capture} is HTML; select in it with a CSS selector`);
      return selector.reduce((node, step) => (own(node, step) ? node[step] : undefined), found.json);
    }
    if (typeof selector !== 'string') throw new TypeError('map needs a selector: a CSS selector for HTML, an array of keys for JSON');
    if (!found.$) throw new TypeError(`map: capture ${capture} is JSON; select in it with an array of keys`);
    const selection = walk(found, selector) || found.$(selector);
    return selection.text().trim();
  };
  const logger = Object.fromEntries(['info', 'success', 'error', 'warn', 'log', 'debug', 'technical', 'progress'].map((level) => [level, (...args) => console.log(...args)]));
  await exported.handler({ input: { ...input, readCapture, readCaptureBytes, ocr }, readCapture, readCaptureBytes, ocr, writeJson, writeRelationship, map, logger });
})"#;

/// A snake_case stem: `property`, `tax_2024`.
fn stem(name: &str) -> bool {
    let part = |part: &str| !part.is_empty() && part.bytes().all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit());
    name.starts_with(|first: char| first.is_ascii_lowercase()) && name.split('_').all(part)
}

/// Handler mode: run the package's handler and build the data-group root from the relationships it wrote.
fn handled(work: &Path, label: &str, embed_captures: bool, schemas: &mut Schemas) -> Result<(), Fail> {
    let (input, data) = (work.join("input"), work.join("data"));
    let entry = work.join("handler").join("handler.js");
    if !entry.is_file() {
        return Err("The transform package has no handler.js at its root".into());
    }
    let captures = std::fs::read(input.join("captures.json")).map_err(|_| "captures.json is required for transform v2")?;
    let captures: Value = serde_json::from_slice(&captures).map_err(|_| "captures.json is invalid JSON")?;
    // Handlers can use either record when available, independently of the group label.
    let seed = |name: &str| -> Result<Value, Fail> {
        let path = input.join(name);
        if !path.try_exists().map_err(|error| format!("{}: {error}", path.display()))? {
            return Ok(Value::Null);
        }
        load(&path)
    };
    let address = seed("address.json")?;
    let parcel = seed("parcel.json")?;
    let source_path = input.join("source_http_request.json");
    let source_http_request = if source_path.is_file() { Some(load(&source_path)?) } else { None };
    std::fs::create_dir_all(&data)?;
    let mut reserved: HashSet<String> = HashSet::new();
    let mut written: HashSet<String> = HashSet::new();
    let staged_captures = embed_captures.then(|| capture::stage_manifest(&captures, &input, &data, &mut reserved)).transpose()?;
    let mut entities = reserved.clone();
    let mut relations: Vec<(String, Vec<String>)> = Vec::new();
    let mut timeout = 120_000u64;
    let mut bridge = |name: &str, arguments: Value| -> Result<Value, String> {
        let text = |at: usize| arguments[at].as_str().unwrap_or_default().to_string();
        let mut claim = |name: String| -> Result<String, String> {
            if !stem(&name) {
                return Err(format!("Invalid output name \"{name}\". Output names must be snake_case stems."));
            }
            if reserved.contains(&name) {
                return Err(format!("Reserved output name: {name}"));
            }
            if written.contains(&name) {
                return Err(format!("Duplicate output name: {name}"));
            }
            written.insert(name.clone());
            Ok(name)
        };
        match name {
            "limit" => {
                let asked = arguments[0].as_f64();
                if asked.is_some_and(|asked| asked.fract() != 0.0 || !(1000.0..=600_000.0).contains(&asked))
                    || !(arguments[0].is_null() || asked.is_some())
                {
                    return Err("Transform v2 timeoutMs must be between 1000ms and 600000ms".to_string());
                }
                timeout = asked.map_or(timeout, |asked| asked as u64);
                Ok(json!(timeout))
            }
            "input" => {
                let mut payload = json!({
                    "address": address,
                    "parcel": parcel,
                    "captures": captures,
                });
                if let Some(source) = &source_http_request {
                    payload["source_http_request"] = source.clone();
                }
                if let Some(staged) = &staged_captures {
                    payload["capture_documents"] = json!(staged.by_name);
                }
                Ok(payload)
            }
            "readCapture" | "readCaptureBytes" => {
                let wanted = text(0);
                let listed = captures["captures"].as_array().into_iter().flatten();
                let found = listed.clone().find(|capture| capture["name"] == wanted.as_str());
                let path = found.and_then(|capture| capture["path"].as_str()).ok_or(format!("Unknown capture: {wanted}"))?;
                let bytes = capture::read(&input, path)?;
                if name == "readCaptureBytes" {
                    return Ok(json!(cid::multibase::Base::Base64Pad.encode(&bytes)));
                }
                Ok(json!(String::from_utf8_lossy(&bytes)))
            }
            "writeJson" => {
                let name = claim(text(0))?;
                if !arguments[1].is_object() {
                    return Err("writeJson value must be a JSON object".to_string());
                }
                let pretty = crate::canonical::pretty(&arguments[1]);
                std::fs::write(data.join(format!("{name}.json")), pretty).map_err(|error| error.to_string())?;
                entities.insert(name);
                Ok(Value::Null)
            }
            "writeRelationship" => {
                let field = |key: &str| arguments[0][key].as_str().unwrap_or_default().to_string();
                let name = claim(field("name"))?;
                let (from, to, kind) = (field("from"), field("to"), field("type"));
                if !entities.contains(&from) {
                    return Err(format!("Unknown relationship source: {from}"));
                }
                if !entities.contains(&to) {
                    return Err(format!("Unknown relationship target: {to}"));
                }
                let body = json!({ "from": link(&format!("{from}.json")), "to": link(&format!("{to}.json")) });
                let pretty = serde_json::to_string_pretty(&body).map_err(|error| error.to_string())?;
                std::fs::write(data.join(format!("{name}.json")), pretty).map_err(|error| error.to_string())?;
                match relations.iter_mut().find(|(known, _)| *known == kind) {
                    Some((_, files)) => files.push(format!("{name}.json")),
                    None => relations.push((kind, vec![format!("{name}.json")])),
                }
                Ok(Value::Null)
            }
            other => Err(format!("{other} is not part of the transform v2 API")),
        }
    };
    let sandbox = Sandbox {
        root: work.to_path_buf(),
        cwd: work.join("handler"),
        timeout: Duration::from_secs(600),
        network: !schemas.offline(),
    };
    let ran = js::run(&entry, HANDLER, &sandbox, &mut bridge);
    // what the handler logged is not the result: it goes to stderr, as the CLI rules ask
    if let Ok(done) = &ran {
        eprint!("{}{}", done.stdout, done.stderr);
    }
    if let Err(failed) = ran {
        if failed.timed_out {
            return Err(format!("Transform v2 timed out after {timeout}ms").into());
        }
        // the error's own line first, then whatever the handler printed
        let stderr = failed.stderr.trim_end();
        let reason = stderr.rsplit("\n\n").next().unwrap_or_default().lines().next().unwrap_or("the handler failed");
        let lines: Vec<_> = stderr.lines().collect();
        let tail = lines[lines.len().saturating_sub(60)..].join("\n");
        return Err(format!("{}\n--- stderr (tail) ---\n{tail}", reason.trim_start_matches("Error: ")).into());
    }
    if relations.is_empty() && staged_captures.is_none() {
        return Ok(());
    }
    let cid = schemas.group(label)?.ok_or(format!("Schema not found for data group type: {label}"))?;
    let schema = schemas.get(&cid)?;
    if let Some(staged) = &staged_captures {
        capture::autolink(
            staged,
            &data,
            label,
            &schema,
            &captures,
            source_http_request.as_ref(),
            &mut written,
            &mut entities,
            &mut relations,
        )?;
    }
    if relations.is_empty() {
        return Ok(());
    }
    let mut relationships = Map::new();
    for (kind, files) in relations {
        let declared = &schema["properties"]["relationships"]["properties"][&kind];
        if !declared.is_object() {
            return Err(format!("Relationship type \"{kind}\" is not valid for {label}").into());
        }
        let many = declared["type"] == "array"
            || declared["type"].as_array().is_some_and(|kinds| kinds.iter().any(|kind| kind == "array"));
        if !many && files.len() > 1 {
            return Err(format!("Relationship type \"{kind}\" only allows one relationship").into());
        }
        let links: Vec<Value> = files.iter().map(|file| link(file)).collect();
        relationships.insert(kind, if many { Value::Array(links) } else { links[0].clone() });
    }
    let root = json!({ "label": label, "relationships": relationships });
    Ok(std::fs::write(data.join(format!("{cid}.json")), serde_json::to_string_pretty(&root)?)?)
}

pub fn run(options: &Options, schemas: &mut Schemas) -> Result<Done, Fail> {
    if !options.input.is_file() {
        return Err(format!("input-zip not found: {}", options.input.display()).into());
    }
    let work = Work::new("transform")?;
    let (input, data) = (work.0.join("input"), work.0.join("data"));
    unzip(options.input, &input)?;
    let mode = if let Some(package) = options.package {
        unzip(package, &work.0.join("handler"))?;
        handled(&work.0, options.group.unwrap_or("County"), options.embed_captures, schemas)?;
        "handler"
    } else {
        std::fs::create_dir_all(&data)?;
        seed(&input, &data, schemas)?;
        "seed"
    };
    Ok(Done { mode, files: pack(&data, options.output)? })
}
