//! `validate <property>`: check one property's data groups against the
//! lexicon, or every property of a batch directory.
//!
//! A data-group root is a JSON file holding exactly `label` and
//! `relationships`; the manifest maps its label to a schema CID. Everything a
//! root links to (`{"/": "./file.json"}`) is validated through it. A JSON
//! file no root reaches is reported as unused. A packed root (see `packed`)
//! also holds `entities` and is validated as the linked root it stands for.

use crate::lexicon::{self, Group, Lexicon};
use crate::packed;
use crate::property::Property;
use crate::report::Row;
use crate::schemas::{Schemas, Trouble};
use crate::split;
use crate::{archive, canonical};
use cid::Cid;
use serde_json::{json, Value};
use std::borrow::Cow;
use std::cell::RefCell;
use std::collections::{BTreeMap, HashSet};
use std::path::PathBuf;
use std::sync::{Mutex, OnceLock};

/// What every property of a run shares: compiled schemas and where they come from.
pub struct Shared {
    pub lexicon: Lexicon,
    pub schemas: Schemas,
}

pub struct Checked {
    /// Data groups found in the property.
    pub groups: usize,
    /// Findings, after the same filter every `validate` path applies.
    pub rows: Vec<Row>,
}

impl Checked {
    pub fn to_json(&self) -> Value {
        let errors: Vec<Value> = self
            .rows
            .iter()
            .map(|row| {
                json!({
                    "property_cid": row.property,
                    "data_group_cid": row.group,
                    "file_path": row.file,
                    "error_path": row.path,
                    "error_message": row.message,
                    "current_value": row.value,
                })
            })
            .collect();
        json!({
            "valid": self.rows.is_empty(),
            "data_groups": self.groups,
            "error_count": self.rows.len(),
            "errors": errors,
        })
    }
}

/// The files of a property a data group may link to that are exempt from the unused check.
const SEEDS: [&str; 3] = ["parcel.json", "property_seed.json", "unnormalized_address.json"];

/// The file a pointer `{"/": "./name"}` names.
fn target(value: &Value) -> Option<&str> {
    value.get("/")?.as_str()?.strip_prefix("./")
}

/// A data-group root: an object holding exactly a string `label` and
/// `relationships`, and `entities` next to them when it is packed.
fn root(value: &Value) -> Option<&str> {
    let fields = value.as_object().filter(|fields| fields.len() == 2 + usize::from(fields.contains_key("entities")))?;
    fields.get("relationships").filter(|links| links.is_object() || links.is_array())?;
    fields.get("label")?.as_str()
}

/// The JSON files of a property and which of them are data-group roots.
pub struct Scan {
    /// Every `.json` file directly in the property, in byte order.
    pub names: Vec<String>,
    /// Those that parse.
    pub parsed: BTreeMap<String, Value>,
    /// Data-group roots the manifest knows: file name and schema CID.
    pub roots: Vec<(String, String)>,
}

/// Find a property's data-group roots. `Err` means it has none to work on.
pub fn scan(property: &Property, shared: &Mutex<Shared>) -> Result<Scan, Trouble> {
    let names: Vec<String> = property.names().into_iter().filter(|name| name.ends_with(".json")).collect();
    if names.is_empty() {
        return Err("No data group JSON files found in the property directory".to_string().into());
    }
    let parsed: BTreeMap<String, Value> =
        names.iter().filter_map(|name| Some((name.clone(), serde_json::from_slice(&property.read(name)?).ok()?))).collect();
    let mut roots = Vec::new();
    for (name, value) in &parsed {
        let Some(label) = root(value) else {
            continue;
        };
        if let Some(cid) = shared.lock().unwrap_or_else(|e| e.into_inner()).schemas.group(label)? {
            roots.push((name.clone(), cid));
        }
    }
    if roots.is_empty() {
        return Err("No files found to validate".to_string().into());
    }
    Ok(Scan { names, parsed, roots })
}

/// Validate one property. `Err` means it could not be checked at all, or not in full because a schema or
/// a linked block is unavailable.
pub fn property(property: &Property, shared: &Mutex<Shared>) -> Result<Checked, Trouble> {
    let Scan { names, mut parsed, roots } = scan(property, shared)?;
    // The lexicon checks the published link. Resolve local archive paths without writing back.
    let archives = |name: &str, value: &mut Value| {
        let mut rows = Vec::new();
        let mut resolved = None;
        for doc in archive::documents(value).filter(|doc| archive::individual(doc)) {
            let Some(pointer) = canonical::link(&doc["content"]) else { continue };
            let folder = name.rfind('/').map_or("", |at| &name[..=at]);
            let checked = archive::local(property, pointer, folder).and_then(|(cid, bytes)| {
                if archive::individual(value) {
                    resolved = Some(cid);
                }
                archive::check(archive::member(doc)?, &bytes)
            });
            if let Err(message) = checked {
                rows.push(Row { file: property.path(name), path: "/content".into(), message, ..Row::default() });
            }
        }
        if let Some(cid) = resolved {
            value["content"]["/"] = Value::String(cid);
        }
        rows
    };
    let mut rows: Vec<_> = parsed.iter_mut().flat_map(|(name, value)| archives(name, value)).collect();
    // A part of a split root (see `split`) is a file of the property, by pointer or by CID.
    let part = |pointer: &str| -> Option<(&String, &Value)> {
        let name = pointer.strip_prefix("./").unwrap_or(pointer);
        parsed.get_key_value(name).or_else(|| parsed.get_key_value(&format!("{name}.json")))
    };
    let fetch = |pointer: &str| -> Result<Cow<'_, Value>, String> {
        part(pointer).map(|(_, value)| Cow::Borrowed(value)).ok_or_else(|| format!("{pointer} is not a file of the property"))
    };
    let mut splitting = Vec::new();
    let mut used: HashSet<&str> = HashSet::new();
    let roots: Vec<(&str, Cow<'_, Value>, &String)> = roots
        .iter()
        .map(|(name, cid)| {
            let value = &parsed[name];
            used.extend(split::targets(value).into_iter().filter_map(|pointer| part(pointer).map(|(name, _)| name.as_str())));
            let (joined, found) = split::join(value, &fetch);
            splitting.extend(found.into_iter().map(|(path, message)| (name.as_str(), cid, path, message)));
            (name.as_str(), joined, cid)
        })
        .collect();

    // Files reached from a root: its relationship files and the two entities each one links.
    used.extend(roots.iter().map(|root| root.0));
    for (_, value, _) in &roots {
        let links = value["relationships"].as_object().into_iter().flat_map(|links| links.values());
        let listed = links.flat_map(|link| link.as_array().map_or(std::slice::from_ref(link), Vec::as_slice));
        let local = |value: &Value| part(canonical::link(value)?);
        for (name, relation) in listed.filter_map(local) {
            used.insert(name.as_str());
            used.extend([&relation["from"], &relation["to"]].into_iter().filter_map(local).map(|(file, _)| file.as_str()));
        }
    }
    for name in &names {
        let relation =
            parsed.get(name.as_str()).is_some_and(|value| target(&value["from"]).is_some() && target(&value["to"]).is_some());
        if used.contains(name.as_str()) || SEEDS.contains(&name.as_str()) || relation {
            continue;
        }
        rows.push(Row {
            file: property.path(name),
            path: "root".to_string(),
            message: format!(
                "Unused data JSON file detected: {name} is not referenced by any relationship included in the datagroup."
            ),
            ..Row::default()
        });
    }

    let missing = RefCell::new(None);
    let source = |pointer: &str| -> Result<Cow<'_, Value>, String> {
        // A file of the property is already parsed: a target many relationships link to is not read again for each.
        let cid = Cid::try_from(pointer).ok();
        let name = match cid {
            Some(_) => Cow::Owned(format!("{pointer}.json")),
            None => Cow::Borrowed(pointer.strip_prefix("./").unwrap_or(pointer)),
        };
        if let Some(value) = parsed.get(name.as_ref()) {
            if cid.is_some_and(|cid| canonical::cid(value) != cid) {
                return Err(format!("{name} does not match its CID"));
            }
            return Ok(Cow::Borrowed(value));
        }
        let bytes = match cid {
            Some(_) => shared.lock().unwrap_or_else(|e| e.into_inner()).schemas.fetch(pointer).inspect_err(|trouble| {
                missing.replace(Some(trouble.clone()));
            })?,
            None if pointer.starts_with("./") => property
                .read(pointer)
                .ok_or_else(|| format!("Failed to resolve pointer - not a valid CID or accessible file path: {pointer}"))?
                .into_owned(),
            None => return Err(format!("Invalid IPLD link: {pointer}")),
        };
        let mut value =
            serde_json::from_slice(&bytes).unwrap_or_else(|_| Value::String(String::from_utf8_lossy(&bytes).into_owned()));
        // Nested ZIP files are read on demand, outside the top-level scan.
        if cid.is_none() {
            if let Some(error) = archives(&name, &mut value).into_iter().next() {
                return Err(format!("{name}: {}", error.message));
            }
        }
        Ok(Cow::Owned(value))
    };
    let mut packing: Vec<Row> = splitting
        .into_iter()
        .map(|(name, cid, path, message)| Row {
            property: property.name.clone(),
            group: cid.clone(),
            file: property.path(name),
            path,
            message,
            ..Row::default()
        })
        .collect();
    for (name, value, cid) in &roots {
        let group = {
            let mut guard = shared.lock().unwrap_or_else(|e| e.into_inner());
            let Shared { lexicon, schemas } = &mut *guard;
            lexicon.group(cid, schemas)?
        };
        let row = |path: &str, message: String| Row {
            property: property.name.clone(),
            group: (*cid).clone(),
            file: property.path(name),
            path: path.to_string(),
            message,
            ..Row::default()
        };
        let (found, checked) = packed::validate(&group, value, &source);
        if let Some(trouble) = missing.take() {
            return Err(trouble);
        }
        packing.extend(found.into_iter().map(|(path, message)| row(&path, message)));
        match (&*group, checked) {
            (_, Some(errors)) => {
                rows.extend(errors.into_iter().map(|error| Row { value: error.value, ..row(&error.path, error.message) }));
            }
            (Group::Missing(reason), _) => rows.push(row("root", format!("Processing error: {reason}"))),
            _ => rows.push(row(
                "root",
                format!("Schema CID {cid} is not a valid data group schema. Data group schemas must describe an object with exactly two properties: \"label\" and \"relationships\". For valid data group schemas, please visit https://lexicon.elephant.xyz"),
            )),
        }
    }
    // Findings about the packing are not lexicon rows: none is folded into another.
    let rows = packing.into_iter().chain(lexicon::filter(rows)).collect();
    Ok(Checked { groups: roots.len(), rows })
}

/// Validate every property of a batch on `threads` cores, in the order given. The first unavailable
/// schema or block ends the batch: without it there is no verdict.
// ponytail: a gateway that hangs costs each running thread its own timeouts, one after another, because a
// fetch holds the lock on `shared`. Share the failure with the threads that wait if outages get slow.
pub fn batch(children: &[PathBuf], shared: &Mutex<Shared>, threads: usize) -> Result<Vec<Result<Checked, String>>, Trouble> {
    let outage = OnceLock::new();
    let results = crate::spread(children, threads, |child| {
        if outage.get().is_some() {
            return Err(String::new());
        }
        property(&Property::open(child)?, shared).map_err(|trouble| {
            if trouble.unavailable {
                let _ = outage.set(trouble.clone());
            }
            trouble.reason
        })
    });
    outage.into_inner().map_or(Ok(results), Err)
}

impl Shared {
    pub fn new(schemas: Schemas) -> Mutex<Shared> {
        Mutex::new(Shared { lexicon: Lexicon::new(), schemas })
    }
}
