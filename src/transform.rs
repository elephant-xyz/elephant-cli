//! `transform`: turn what `prepare` captured for one parcel into lexicon
//! data-group files, ready for `validate` and `hash`.
//!
//! Three modes, chosen by the options given:
//! - **seed** (`--input-zip` only): a `seed.csv` row becomes the seed records.
//! - **scripts** (`--scripts-zip`): the five county scripts run on QuickJS;
//!   the CLI stamps request metadata on what they wrote, links entities to
//!   the property, and builds the County and Seed data-group roots.
//! - **handler** (`--transform-zip`): a Transform v2 handler package writes
//!   entities and relationships through a small API, and the CLI builds the
//!   data-group root from the relationships it was given.

use crate::canonical::stringify;
use crate::capture;
use crate::js::{self, Sandbox, Start};
use crate::property::{load, names, unzip, Work};
use crate::schemas::Schemas;
use crate::Fail;
use serde_json::{json, Map, Value};
use std::borrow::Cow;
use std::collections::{BTreeMap, HashSet};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

const MAPPERS: [&str; 4] = ["ownerMapping.js", "structureMapping.js", "layoutMapping.js", "utilityMapping.js"];
const SEEDS: [&str; 4] = ["address.json", "parcel.json", "unnormalized_address.json", "property_seed.json"];

pub struct Options<'a> {
    pub input: &'a Path,
    pub output: &'a Path,
    pub scripts: Option<&'a Path>,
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
    if let Some(parent) = output.parent().filter(|parent| !parent.as_os_str().is_empty()) {
        std::fs::create_dir_all(parent)?;
    }
    let file = std::fs::File::create(output).map_err(|error| format!("cannot write {}: {error}", output.display()))?;
    let mut writer = zip::ZipWriter::new(file);
    let options = zip::write::SimpleFileOptions::default().compression_method(zip::CompressionMethod::Deflated);
    let listed = names(data);
    for name in &listed {
        writer.start_file(format!("data/{name}"), options)?;
        writer.write_all(&std::fs::read(data.join(name))?)?;
    }
    writer.finish()?;
    Ok(listed)
}

/// The Seed data group: its root and the relationship from the address to the
/// parcel, when both are there. Files already present are left as they are.
fn seed(data: &Path, schemas: &mut Schemas) -> Result<(), Fail> {
    if !data.join("address.json").is_file() || !data.join("parcel.json").is_file() {
        eprintln!("warning: address.json or parcel.json is missing, so no Seed data group was written; `hash` needs one");
        return Ok(());
    }
    let cid = schemas.group("Seed")?.ok_or("Schema not found for data group type: Seed")?;
    let root = data.join(format!("{cid}.json"));
    if !root.exists() {
        save(&root, &json!({ "label": "Seed", "relationships": { "address_has_parcel": link("address_has_parcel.json") } }))?;
    }
    let relation = data.join("address_has_parcel.json");
    if !relation.exists() {
        save(&relation, &json!({ "from": link("address.json"), "to": link("parcel.json") }))?;
    }
    Ok(())
}

/// Seed mode: the first row of `seed.csv` as the four seed records.
fn seeded(input: &Path, data: &Path) -> Result<(), Fail> {
    let text = std::fs::read(input.join("seed.csv"))
        .map_err(|_| "seed.csv is required in the input ZIP when no scripts or handler package is given")?;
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
    Ok(())
}

/// The first file of that name anywhere under a directory.
fn find(dir: &Path, name: &str) -> Option<PathBuf> {
    let mut entries: Vec<PathBuf> = std::fs::read_dir(dir).ok()?.flatten().map(|entry| entry.path()).collect();
    entries.sort();
    for entry in &entries {
        if entry.is_file() && entry.file_name().is_some_and(|found| found == name) {
            return Some(entry.clone());
        }
    }
    entries.iter().filter(|entry| entry.is_dir()).find_map(|entry| find(entry, name))
}

/// The last lines of what a script printed.
fn tail(text: &str) -> String {
    let lines: Vec<&str> = text.trim_end().lines().collect();
    lines[lines.len().saturating_sub(60)..].join("\n")
}

/// Run county scripts by name, one after the other, in the work directory.
fn scripts(work: &Path, wanted: &[&str], network: bool) -> Result<(), Fail> {
    let found: Vec<(&str, PathBuf)> = wanted
        .iter()
        .map(|name| {
            find(&work.join("scripts"), name).map(|file| (*name, file)).ok_or(format!("Required script not found: {name}"))
        })
        .collect::<Result<_, _>>()?;
    for (name, file) in found {
        let began = Instant::now();
        let sandbox = Sandbox { root: work.to_path_buf(), cwd: work.to_path_buf(), timeout: Duration::from_secs(120), network };
        let Err(failed) = js::run(Start::Script(&file), &sandbox, None) else {
            continue;
        };
        let captured = match (failed.stderr.trim().is_empty(), failed.stdout.trim().is_empty()) {
            (false, _) => format!("\n--- stderr (tail) ---\n{}", tail(&failed.stderr)),
            (true, false) => format!("\n--- stdout (tail) ---\n{}", tail(&failed.stdout)),
            (true, true) => "\n(no output captured)".to_string(),
        };
        let stopped = if failed.timed_out { " timedOut=true" } else { "" };
        return Err(format!(
            "Script failed (script={name} code={}{stopped} durationMs={}).{captured}",
            failed.code,
            began.elapsed().as_millis()
        )
        .into());
    }
    Ok(())
}

/// The County root: each relationship file filed under the key its name
/// stands for. The rules, their order and the key order are those of 1.x.
fn county(files: &[String]) -> Value {
    const SINGLE: [&str; 6] = [
        "property_has_address",
        "property_has_lot",
        "property_has_flood_storm_information",
        "address_has_geometry",
        "property_has_structure",
        "property_has_utility",
    ];
    const ORDER: [&str; 26] = [
        "person_has_mailing_address",
        "company_has_mailing_address",
        "property_has_address",
        "property_has_lot",
        "property_has_tax",
        "property_has_sales_history",
        "property_has_layout",
        "property_has_flood_storm_information",
        "parcel_has_geometry",
        "address_has_geometry",
        "layout_has_geometry",
        "property_has_file",
        "property_has_structure",
        "property_has_utility",
        "property_has_property_improvement",
        "sales_history_has_person",
        "sales_history_has_company",
        "deed_has_file",
        "sales_history_has_deed",
        "layout_has_layout",
        "layout_has_utility",
        "layout_has_structure",
        "tax_has_tax_jurisdiction",
        "tax_jurisdiction_has_tax_exemption",
        "property_has_source_http_request",
        "source_http_request_has_source_document",
    ];
    let mut filed: BTreeMap<&str, Vec<Value>> = BTreeMap::new();
    for file in files {
        let name = file.to_lowercase();
        let has = |part: &str| name.contains(part);
        let key = match () {
            _ if has("source_http_request") && has("source_document") => "source_http_request_has_source_document",
            _ if has("property") && has("source_http_request") => "property_has_source_http_request",
            _ if has("property_address") => "property_has_address",
            _ if has("property_lot") => "property_has_lot",
            _ if has("exemption") => "tax_jurisdiction_has_tax_exemption",
            _ if has("tax") && has("jurisdiction") => "tax_has_tax_jurisdiction",
            _ if has("property_tax") => "property_has_tax",
            _ if has("property_sales") => "property_has_sales_history",
            _ if has("property_layout") => "property_has_layout",
            _ if has("property_flood_storm_information") => "property_has_flood_storm_information",
            _ if has("property_has_utility") || has("property_utility") => "property_has_utility",
            _ if has("property_has_structure") || has("property_structure") => "property_has_structure",
            _ if has("parcel_geometry") || (has("parcel") && has("geometry") && !has("property")) => "parcel_has_geometry",
            _ if has("address_geometry") || (has("address") && has("geometry")) => "address_has_geometry",
            _ if has("layout_geometry") || (has("layout") && has("geometry") && !has("property")) => "layout_has_geometry",
            _ if has("property_file") => "property_has_file",
            _ if has("property_improvement") => "property_has_property_improvement",
            _ if has("relationship_sales") && has("person") => "sales_history_has_person",
            _ if has("relationship_sales") && has("company") => "sales_history_has_company",
            _ if has("relationship_deed") && has("file") => "deed_has_file",
            _ if has("relationship_sales") && has("deed") => "sales_history_has_deed",
            _ if has("person") && has("mailing_address") && has("relationship") => "person_has_mailing_address",
            _ if has("company") && has("mailing_address") && has("relationship") => "company_has_mailing_address",
            _ if has("relationship") && name.matches("layout").count() >= 2 => "layout_has_layout",
            _ if has("relationship") && has("layout") && has("utility") => "layout_has_utility",
            _ if has("relationship") && has("layout") && has("structure") => "layout_has_structure",
            _ => continue,
        };
        filed.entry(key).or_default().push(link(file));
    }
    let mut relationships = Map::new();
    for key in ORDER {
        let Some(mut links) = filed.remove(key) else {
            continue;
        };
        // a key that holds one relationship keeps the last file that claimed it
        let value = if SINGLE.contains(&key) { links.pop().unwrap_or(Value::Null) } else { Value::Array(links) };
        relationships.insert(key.to_string(), value);
    }
    json!({ "label": "County", "relationships": relationships })
}

/// File extensions embedded as `source_document` entities when `--embed-captures`
/// is passed in scripts mode without a `captures.json` manifest.
const SCRIPT_CAPTURE_EXTENSIONS: [&str; 8] = ["html", "htm", "json", "ndjson", "csv", "tsv", "xml", "txt"];

fn is_script_capture_file(name: &str) -> bool {
    if SEEDS.contains(&name) || matches!(name, "source_http_request.json" | "seed.csv" | "captures.json") {
        return false;
    }
    name.rsplit_once('.').is_some_and(|(_, ext)| SCRIPT_CAPTURE_EXTENSIONS.contains(&ext.to_ascii_lowercase().as_str()))
}

/// Stage captures from a scripts-mode input directory into `data/` and append
/// `property_has_source_http_request` + `source_http_request_has_source_document`
/// relationships so legacy 5-script counties embed `source_document` cleanly.
fn embed_script_captures(input: &Path, data: &Path, schema: &Value, relations: &mut Vec<String>) -> Result<(), Fail> {
    if !schema["properties"]["relationships"]["properties"]["source_http_request_has_source_document"].is_object() {
        return Err(
            "Data group \"County\" schema does not declare \"source_http_request_has_source_document\"; update the lexicon schema cache to use --embed-captures"
                .into(),
        );
    }

    let mut used: HashSet<String> =
        names(data).into_iter().filter_map(|name| name.strip_suffix(".json").map(str::to_string)).collect();
    let mut reserved = used.clone();
    let mut entities = used.clone();

    let captures_manifest = if input.join("captures.json").is_file() { Some(load(&input.join("captures.json"))?) } else { None };

    let doc_stems: Vec<String> = if let Some(captures) = &captures_manifest {
        capture::stage_manifest(captures, &mut &*data, &mut reserved, &mut entities, |path| {
            let inside = !path.starts_with('/') && !path.split(['/', '\\']).any(|part| part == "..");
            let bytes = inside.then_some(path).and_then(|path| std::fs::read(input.join(path)).ok());
            bytes.map(Cow::Owned).ok_or_else(|| format!("Invalid capture path: {path}"))
        })
        .map_err(Fail::from)?
        .stems
    } else {
        let capture_files: Vec<String> = names(input).into_iter().filter(|name| is_script_capture_file(name)).collect();
        if capture_files.is_empty() {
            return Err("--embed-captures found no capture files in the input ZIP".into());
        }
        let mut stems = Vec::with_capacity(capture_files.len());
        for file in capture_files {
            let bytes = std::fs::read(input.join(&file))?;
            for doc in capture::encode_individual(&file, None, &file, &bytes).map_err(Fail::from)? {
                let stem = capture::entity_stem(doc["name"].as_str().unwrap_or(&file), &mut used);
                save(&data.join(format!("{stem}.json")), &doc)?;
                stems.push(stem);
            }
        }
        stems
    };

    // Ensure data/source_http_request.json exists.
    if !data.join("source_http_request.json").is_file() {
        let request = if input.join("source_http_request.json").is_file() {
            Some(load(&input.join("source_http_request.json"))?)
        } else if input.join("property_seed.json").is_file() {
            let seed = load(&input.join("property_seed.json"))?;
            seed.get("source_http_request").filter(|value| value.is_object()).cloned()
        } else {
            None
        };
        let request = match request {
            Some(doc) => doc,
            None => {
                let raw_url = captures_manifest
                    .as_ref()
                    .and_then(|manifest| manifest["sourceUrl"].as_str())
                    .ok_or(
                        "Cannot embed captures in scripts mode: no source_http_request found in data/source_http_request.json, source_http_request.json, property_seed.json, or captures.json",
                    )?;
                capture::source_request_from_url(raw_url).map_err(Fail::from)?
            }
        };
        save(&data.join("source_http_request.json"), &request)?;
    }

    if data.join("property.json").is_file()
        && schema["properties"]["relationships"]["properties"]["property_has_source_http_request"].is_object()
        && !relations.iter().any(|name| {
            let lower = name.to_lowercase();
            lower.contains("property") && lower.contains("source_http_request")
        })
    {
        let rel = "relationship_property_has_source_http_request.json".to_string();
        save(&data.join(&rel), &json!({ "from": link("property.json"), "to": link("source_http_request.json") }))?;
        relations.push(rel);
    }

    for stem in doc_stems {
        let rel = format!("relationship_source_http_request_has_{stem}.json");
        save(&data.join(&rel), &json!({ "from": link("source_http_request.json"), "to": link(&format!("{stem}.json")) }))?;
        relations.push(rel);
    }
    Ok(())
}

/// Scripts mode, after the scripts ran: link entities and build the County root.
fn finish(work: &Path, embed_captures: bool, schemas: &mut Schemas) -> Result<(), Fail> {
    let data = work.join("data");
    if !data.is_dir() {
        return Err("The scripts wrote no data/ directory".into());
    }
    let written = names(&data);
    // Seed records travel with the output; only a script's own address.json is kept.
    for name in SEEDS {
        let kept = name == "address.json" && data.join(name).exists();
        if work.join(name).is_file() && !kept {
            std::fs::copy(work.join(name), data.join(name))?;
        }
    }
    let mut relations = Vec::new();
    for name in &written {
        if !name.ends_with(".json")
            || name.starts_with("relationship")
            || name.ends_with("data.json")
            || name == "source_http_request.json"
        {
            continue;
        }
        let file = data.join(name);
        let entity = load(&file)?;
        if !entity.is_object() {
            continue;
        }
        save(&file, &entity)?;
        // These are linked by relationships the scripts write themselves.
        let own = name.ends_with("property.json")
            || ["person", "company", "structure", "utility", "mailing_address"].iter().any(|prefix| name.starts_with(prefix))
            || name.contains("exemption")
            || name.contains("jurisdiction");
        if !own {
            let relation = format!("relationship_property_{name}");
            save(&data.join(&relation), &json!({ "from": link("property.json"), "to": link(name) }))?;
            relations.push(relation);
        }
    }
    for name in names(&data) {
        if name.starts_with("relationship_") && name.ends_with(".json") && !relations.contains(&name) {
            relations.push(name);
        }
    }
    let cid = schemas.group("County")?.ok_or("Schema not found for data group type: County")?;
    if embed_captures {
        let schema = schemas.get(&cid)?;
        embed_script_captures(&work.join("input"), &data, &schema, &mut relations)?;
    }
    save(&data.join(format!("{cid}.json")), &county(&relations))?;
    self::seed(&data, schemas)
}

/// What a Transform v2 handler is given, built around `call` into the CLI.
///
/// `map(capture, selector, { entity, field, class })` reads one value of a capture and, when the run records
/// work (`package --record-work`), remembers which source units it came from: their paths come from
/// `units.within` (HTML, a CSS selector) or `units.withinJson` (JSON, an array of keys), the functions
/// `elephant-cli units` lists a page with. After the handler returns, each remembered unit is written as a
/// `work` record (`stage: mapped`, `from` the path, `to` the field) linked from the entity by
/// `<class>_has_work` and to the capture's `source_document` by `work_has_source_document`.
pub(crate) const HANDLER: &str = r#"(async (module, call, clampLimit, builtin) => {
  const exported = module && typeof module.handler === 'function' ? module : (module && module.default) || {};
  if (typeof exported.handler !== 'function') throw new Error('Transform v2 package must export a handler function');
  const limit = ((exported && exported.config) || (module && module.config) || {}).timeoutMs;
  clampLimit(call('limit', limit === undefined ? null : limit));
  const input = call('input');
  const recording = call('recordWork') === true;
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
  const mapped = [];
  const seen = new Set();
  const map = (capture, selector, target) => {
    const { entity, field } = target || {};
    if (typeof capture !== 'string') throw new TypeError('map needs the name of a capture');
    if (typeof entity !== 'string' || typeof field !== 'string' || !/^[A-Za-z_][A-Za-z0-9_]*$/.test(field)) {
      throw new TypeError('map needs a target { entity, field } with the output name of the entity and a lexicon field name');
    }
    const found = page(capture);
    let value;
    let paths = [];
    if (Array.isArray(selector)) {
      if (!found.json) throw new TypeError(`map: capture ${capture} is HTML; select in it with a CSS selector`);
      value = selector.reduce((node, step) => (own(node, step) ? node[step] : undefined), found.json);
      if (recording) paths = builtin('units').withinJson(found.json, selector);
    } else if (typeof selector === 'string') {
      if (!found.$) throw new TypeError(`map: capture ${capture} is JSON; select in it with an array of keys`);
      const selection = walk(found, selector) || found.$(selector);
      value = selection.text().trim();
      if (recording) paths = builtin('units').within(selection);
    } else {
      throw new TypeError('map needs a selector: a CSS selector for HTML, an array of keys for JSON');
    }
    const kind = target.class || entity.replace(/(_\d+)+$/, '');
    for (const from of paths) {
      const key = [capture, from, field, entity].join('\u0000');
      if (seen.has(key)) continue;
      seen.add(key);
      mapped.push({ capture, from, field, entity, kind });
    }
    return value;
  };
  const logger = Object.fromEntries(['info', 'success', 'error', 'warn', 'log', 'debug', 'technical', 'progress'].map((level) => [level, (...args) => console.log(...args)]));
  await exported.handler({ input: { ...input, readCapture, readCaptureBytes, ocr }, readCapture, readCaptureBytes, ocr, writeJson, writeRelationship, map, logger });
  // one work record per unit and field, linked from every entity the field was mapped on: the CLI writes
  // `work_mapped_<n>` (stage mapped, from the unit, to the field), its `work_has_source_document` to the
  // capture's source_document and `<class>_has_work_mapped_<at>` from the entity, a chunk of records per call
  for (let at = 0; at < mapped.length; at += 1000) {
    call('writeMapped', mapped.slice(at, at + 1000).map((one) => [one.capture, one.from, one.field, one.entity, `${one.kind}`]));
  }
})"#;

/// A snake_case stem: `property`, `tax_2024`.
pub(crate) fn stem(name: &str) -> bool {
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
    // A Mortgage group may go without a Seed (a loan secured by an address no parcel is known for): its input may
    // hold no seed files, and the handler gets `input.address` and `input.parcel` as null. Every other group needs them.
    let seed = |name: &str| -> Result<Value, Fail> {
        let path = input.join(name);
        if label == "Mortgage" && !path.exists() {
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
    let mut entities: HashSet<String> = HashSet::new();
    let staged_captures = if embed_captures {
        Some(
            capture::stage_manifest(&captures, &mut data.as_path(), &mut reserved, &mut entities, |path| {
                let inside = !path.starts_with('/') && !path.split(['/', '\\']).any(|part| part == "..");
                let bytes = inside.then_some(path).and_then(|path| std::fs::read(input.join(path)).ok());
                bytes.map(Cow::Owned).ok_or_else(|| format!("Invalid capture path: {path}"))
            })
            .map_err(Fail::from)?,
        )
    } else {
        None
    };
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
                let inside = !path.starts_with('/') && !path.split(['/', '\\']).any(|part| part == "..");
                let bytes = inside.then_some(path).and_then(|path| std::fs::read(input.join(path)).ok());
                let bytes = bytes.ok_or(format!("Invalid capture path: {path}"))?;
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
            // `transform` does not record work: `map` only reads
            "recordWork" => Ok(json!(false)),
            other => Err(format!("{other} is not part of the transform v2 API")),
        }
    };
    let sandbox = Sandbox {
        root: work.to_path_buf(),
        cwd: work.join("handler"),
        timeout: Duration::from_secs(600),
        network: !schemas.offline(),
    };
    let ran = js::run(Start::Call { file: &entry, entry: HANDLER }, &sandbox, Some(&mut bridge));
    // what the handler logged is not the result: it goes to stderr, as the CLI rules ask
    if let Ok(done) = &ran {
        eprint!("{}{}", done.stdout, done.stderr);
    }
    if let Err(failed) = ran {
        if failed.timed_out {
            return Err(format!("Transform v2 timed out after {timeout}ms").into());
        }
        // the error's own line first, then whatever the handler printed
        let reason =
            failed.stderr.trim_end().rsplit("\n\n").next().unwrap_or_default().lines().next().unwrap_or("the handler failed");
        return Err(format!("{}\n--- stderr (tail) ---\n{}", reason.trim_start_matches("Error: "), tail(&failed.stderr)).into());
    }
    if relations.is_empty() && staged_captures.is_none() {
        return Ok(());
    }
    let cid = schemas.group(label)?.ok_or(format!("Schema not found for data group type: {label}"))?;
    let schema = schemas.get(&cid)?;
    if let Some(staged) = &staged_captures {
        capture::autolink(
            staged,
            &mut data.as_path(),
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
    if options.scripts.is_some() && options.package.is_some() {
        return Err("--scripts-zip cannot be used with --transform-zip".into());
    }
    let work = Work::new("transform")?;
    let (input, data) = (work.0.join("input"), work.0.join("data"));
    unzip(options.input, &input)?;
    let mode = match (options.scripts, options.package) {
        (_, Some(package)) => {
            unzip(package, &work.0.join("handler"))?;
            handled(&work.0, options.group.unwrap_or("County"), options.embed_captures, schemas)?;
            "handler"
        }
        (Some(bundle), None) => {
            unzip(bundle, &work.0.join("scripts"))?;
            // What the scripts expect in their working directory: the seed
            // records, one source document, and any CSV.
            let listed = names(&input);
            for name in listed.iter().filter(|name| SEEDS.contains(&name.as_str()) || name.ends_with(".csv")) {
                std::fs::copy(input.join(name), work.0.join(name))?;
            }
            let page = listed.iter().find(|name| name.to_lowercase().ends_with(".html") || name.to_lowercase().ends_with(".htm"));
            let record = listed.iter().find(|name| name.ends_with(".json") && !SEEDS.contains(&name.as_str()));
            match (page, record) {
                (Some(page), _) => std::fs::copy(input.join(page), work.0.join("input.html")).map(|_| ())?,
                (None, Some(record)) => std::fs::copy(input.join(record), work.0.join("input.json")).map(|_| ())?,
                (None, None) => {}
            }
            scripts(&work.0, &MAPPERS, !schemas.offline())?;
            scripts(&work.0, &["data_extractor.js"], !schemas.offline())?;
            finish(&work.0, options.embed_captures, schemas)?;
            "scripts"
        }
        (None, None) => {
            std::fs::create_dir_all(&data)?;
            seeded(&input, &data)?;
            seed(&data, schemas)?;
            "seed"
        }
    };
    Ok(Done { mode, files: pack(&data, options.output)? })
}
