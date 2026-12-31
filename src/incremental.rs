//! Incremental and identity-keyed county CAR building.
//!
//! Recovers a deterministic identity tuple from each packed record's `entities`,
//! optionally loads and verifies a baseline `DataGroupIndex` v2 CAR, keeps one
//! record per identity without spooling new blocks to disk so large batches stay
//! in bounded memory, reuses verified base blocks directly from mmap, re-reads
//! only needed input properties in final order on the second pass, and emits a
//! compact, deterministic `DataGroupIndex` v2 CAR sorted by identity. With a
//! `Priority`, an identity keeps the record of its preferred source, whatever
//! order the records come in.

use crate::archive;
use crate::canonical::canonical;
use crate::car::Car;
use crate::car::{Index, Place};
use crate::cids::{self, DAG_JSON, RAW};
use crate::hash::{Archive, IdentityOptions, Sources, Target, SHARD};
use crate::ledger;
use crate::lexicon::{self, Group};
use crate::packages::Gone;
use crate::packed::{self, Unpacked};
use crate::report::Row;
use crate::space::Space;
use crate::unixfs::{self, DAG_PB};
use crate::validate::Shared;
use crate::Fail;
use cid::Cid;
use elephant_cli::manifest::Preference;
use serde::Serialize;
use serde_json::Value;
use std::cmp::Reverse;
use std::collections::btree_map::Entry;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fmt;
use std::path::Path;
use std::sync::{Arc, Mutex};

/// Summary counts for an identity-mode CAR build.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct Counts {
    pub total: u64,
    pub added: u64,
    pub updated: u64,
    pub unchanged: u64,
    pub preserved: u64,
    /// Copies left out because another record with their identity states the same facts.
    pub duplicates: u64,
    /// Those of `duplicates` that a later capture in the base replaced, when there are any: their facts can differ.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub superseded: Option<u64>,
    /// With a priority: records left out because their identity has one from a preferred source.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub outranked: Option<u64>,
    /// With a priority: input records left out because no rank can be given to the base record they would replace.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub protected: Option<u64>,
    /// With `--missing-sources` or `--drop-sources`: records that are in the CAR without all their source archives, by
    /// their package.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub without_sources: Option<BTreeMap<String, u64>>,
}

/// The sources of one data group, preferred first.
#[derive(Clone)]
pub struct Priority {
    /// The label every record has to carry: the priority of one group says nothing about another.
    pub label: String,
    pub entries: Vec<Preference>,
}

/// The class of a request entity, and the field of older schemas that holds one.
const REQUEST: &str = "source_http_request";

/// The place of a record's source in the priority, 0 first. `None`, a base record whose source is unknown, sorts before
/// every place, so that nothing replaces it. Without a priority all records share one tier.
type Tier = Option<usize>;

impl Priority {
    /// The place the URLs of all linked and embedded requests in a packed record agree on, or why there is none.
    fn place(&self, packed: &Value) -> Result<usize, String> {
        let mut found: Option<(usize, String)> = None;
        for request in requests(packed) {
            let url = crate::assemble::validate_http_url(request["url"].as_str().unwrap_or_default(), "a source_http_request")?;
            let (host, path) = (url.host_str().unwrap_or_default(), url.path());
            let place = self
                .entries
                .iter()
                .position(|entry| {
                    entry.hosts.iter().any(|known| known == host) && entry.path.as_deref().is_none_or(|known| known == path)
                })
                .ok_or_else(|| format!("the publication priority of {} does not list source {host}{path}", self.label))?;
            match &found {
                Some((known, other)) if *known != place => {
                    return Err(format!("sources {other} and {host}{path} have different places in the publication priority"));
                }
                _ => found = Some((place, format!("{host}{path}"))),
            }
        }
        found.map(|(place, _)| place).ok_or_else(|| "no source_http_request is linked or embedded to identify the source".into())
    }

    fn owns(&self, packed: &Value) -> Result<(), String> {
        match packed["label"] == self.label.as_str() {
            true => Ok(()),
            false => Err(format!("label {} is not the data group {} of the publication priority", packed["label"], self.label)),
        }
    }
}

/// Every relationship of a packed record, with its key.
fn relations(packed: &Value) -> impl Iterator<Item = (&str, &Value)> {
    packed["relationships"].as_object().into_iter().flatten().flat_map(|(key, value)| {
        let items = value.as_array().map_or(std::slice::from_ref(value), Vec::as_slice);
        items.iter().filter(|item| !item.is_null()).map(move |item| (key.as_str(), item))
    })
}

/// Every request a packed record links or embeds.
fn requests(packed: &Value) -> impl Iterator<Item = &Value> {
    let entities = &packed["entities"];
    let linked = relations(packed)
        .flat_map(|(key, relation)| {
            let (from, to) = key.split_once("_has_").unwrap_or_default();
            [(from, &relation["from"]), (to, &relation["to"])]
        })
        .filter(|(class, _)| *class == REQUEST)
        .map(|(_, cid)| &entities[cid.as_str().unwrap_or_default()]);
    // Earlier schemas store the request directly on the entity, or null for none. Check both forms
    // together so an unlisted or conflicting URL cannot be masked by a link.
    let embedded = entities
        .as_object()
        .into_iter()
        .flat_map(|map| map.values())
        .filter_map(|entity| entity.get(REQUEST).filter(|request| !request.is_null()));
    linked.chain(embedded)
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
enum IdentityAtom {
    Int(i128),
    Str(String),
}

impl fmt::Display for IdentityAtom {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Int(n) => write!(f, "{n}"),
            Self::Str(s) => write!(f, "{s:?}"),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct IdentityKey(Vec<IdentityAtom>);

impl fmt::Display for IdentityKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for (at, atom) in self.0.iter().enumerate() {
            if at > 0 {
                f.write_str(", ")?;
            }
            write!(f, "{atom}")?;
        }
        Ok(())
    }
}

/// Recover the configured identity tuple from a packed record's `entities` map.
/// Each configured field must appear with exactly one distinct nonblank string or integer value.
pub fn identity(packed: &Value, fields: &[String]) -> Result<IdentityKey, String> {
    let entities = packed
        .get("entities")
        .and_then(Value::as_object)
        .ok_or_else(|| "packed record is missing an entities object".to_string())?;
    let mut atoms = Vec::with_capacity(fields.len());
    for field in fields {
        let mut found: Option<IdentityAtom> = None;
        for (entity_cid, entity) in entities {
            let Some(value) = entity.as_object().and_then(|obj| obj.get(field)) else {
                continue;
            };
            let atom = match value {
                Value::Null => continue,
                Value::String(text) => {
                    if text.trim().is_empty() {
                        return Err(format!("identity field '{field}' in entity {entity_cid} is blank"));
                    }
                    IdentityAtom::Str(text.clone())
                }
                Value::Number(number) => {
                    let int = number.as_i64().map(i128::from).or_else(|| number.as_u64().map(i128::from)).ok_or_else(|| {
                        format!(
                            "identity field '{field}' in entity {entity_cid} must be a nonblank string or integer, got {number}"
                        )
                    })?;
                    IdentityAtom::Int(int)
                }
                _ => {
                    return Err(format!("identity field '{field}' in entity {entity_cid} must be a nonblank string or integer"));
                }
            };
            match &found {
                None => found = Some(atom),
                Some(prev) if *prev == atom => {}
                Some(prev) => {
                    return Err(format!("ambiguous identity field '{field}': found conflicting values {prev} and {atom}"));
                }
            }
        }
        let atom = found.ok_or_else(|| format!("missing identity field '{field}' in packed record"))?;
        atoms.push(atom);
    }
    Ok(IdentityKey(atoms))
}

/// What a packed record states, by kind: the entities of each class and the relationships under each key. Individual
/// source documents, the work ledgers of those documents, the requests and the relationships to any of them are left
/// out: they tell how a fact was found, and a site can name one document differently on each visit. A link to one of
/// them under any other key stays, so a record that uses one in an unknown way never equals another.
fn facts(packed: &Value) -> BTreeMap<&str, BTreeSet<String>> {
    let entity = |cid: &str| &packed["entities"][cid];
    let source = |cid: &str| matches!(archive::require_link(entity(cid)), Ok(Some(_)));
    let ledger = |cid: &str| ledger::document(entity(cid)).is_some_and(source);
    let mut held: BTreeMap<&str, BTreeSet<String>> = BTreeMap::new();
    for (key, value) in
        packed.as_object().into_iter().flatten().filter(|(key, _)| !matches!(key.as_str(), "entities" | "relationships"))
    {
        held.entry(key).or_default().insert(canonical(value));
    }
    for (key, relation) in relations(packed) {
        let (from, to) = key.split_once("_has_").unwrap_or((key, key));
        let ends =
            [(from, &relation["from"]), (to, &relation["to"])].map(|(class, cid)| (class, cid.as_str().unwrap_or_default()));
        for (class, cid) in ends.into_iter().filter(|(class, cid)| *class != REQUEST && !source(cid) && !ledger(cid)) {
            held.entry(class).or_default().insert(cid.to_owned());
        }
        if !(to == REQUEST || to == "source_document" && source(ends[1].1) || to == "work" && ledger(ends[1].1)) {
            held.entry(key).or_default().insert(canonical(relation));
        }
    }
    held
}

/// Whether two packed records state the same facts. The error names the kinds that differ and no value.
fn same_facts(one: &[u8], other: &[u8]) -> Result<(), String> {
    let read = |bytes: &[u8]| -> Result<Value, String> {
        let value = serde_json::from_slice(bytes).map_err(|error| format!("cannot be compared: {error}"))?;
        // A block packed elsewhere can hold what no relationship names, or an entity under the CID of another.
        match packed::verify(&value).and_then(|unpacked| unpacked.findings.into_iter().next()) {
            Some((path, message)) => Err(format!("cannot be compared: {path}: {message}")),
            None => Ok(value),
        }
    };
    let (one, other) = (read(one)?, read(other)?);
    let (one, other) = (facts(&one), facts(&other));
    let kinds: BTreeSet<&str> = one.keys().chain(other.keys()).copied().filter(|kind| one.get(kind) != other.get(kind)).collect();
    if kinds.is_empty() {
        return Ok(());
    }
    Err(format!("state different facts in {}", kinds.into_iter().collect::<Vec<_>>().join(", ")))
}

/// The requests of a packed record, each in canonical form.
fn asked(bytes: &[u8]) -> Result<BTreeSet<String>, serde_json::Error> {
    Ok(requests(&serde_json::from_slice(bytes)?).map(canonical).collect())
}

/// The requests two records of one identity share if they are captures of one thing at two times: they come from the
/// same requests, and these name every value of the identity.
fn recaptured(key: &IdentityKey, one: &[u8], other: &[u8]) -> Result<Option<BTreeSet<String>>, serde_json::Error> {
    let requests = asked(one)?;
    let named = |atom: &IdentityAtom| {
        let text = match atom {
            IdentityAtom::Int(number) => number.to_string(),
            IdentityAtom::Str(text) => text.clone(),
        };
        // The parcel 20 is not in roll-2012.csv, roll%20.csv or the latitude 26.20.
        let inside = |next: char| next.is_alphanumeric() || matches!(next, '%' | '.');
        let whole = |(before, after): (&str, &str)| !before.ends_with(inside) && !after.starts_with(inside);
        requests
            .iter()
            .any(|request| request.match_indices(&text).any(|(at, _)| whole((&request[..at], &request[at + text.len()..]))))
    };
    let same = key.0.iter().all(named) && requests == asked(other)?;
    Ok(same.then_some(requests))
}

/// The requests that two records of one identity share and that are for the one document of that identity: the file name
/// without its extension, or a query value, is the identity. Their other requests can differ. A value can start with the
/// FIPS code of its county, as in `04013:20260708178`, which no request has.
fn same_document(key: &IdentityKey, one: &[u8], other: &[u8]) -> Result<BTreeSet<String>, serde_json::Error> {
    let other = asked(other)?;
    let one: Value = serde_json::from_slice(one)?;
    let names = |request: &Value, atom: &IdentityAtom| {
        let text = match atom {
            IdentityAtom::Int(number) => number.to_string(),
            IdentityAtom::Str(text) => text.clone(),
        };
        let text = match text.split_once(':') {
            Some((fips, local)) if fips.len() == 5 && fips.bytes().all(|byte| byte.is_ascii_digit()) => local,
            _ => &text,
        };
        let url = request["url"].as_str().unwrap_or_default();
        let file = url.split(['?', '#']).next().and_then(|path| path.rsplit('/').next()).unwrap_or_default();
        let query = request["multiValueQueryString"].as_object().into_iter().flat_map(|query| query.values());
        file == text
            || file.rsplit_once('.').is_some_and(|(stem, _)| stem == text)
            || query.filter_map(Value::as_array).flatten().any(|value| value == text)
    };
    let shared = requests(&one).filter(|request| key.0.iter().all(|atom| names(request, atom))).map(canonical);
    Ok(shared.filter(|request| other.contains(request)).collect())
}

/// Verified baseline `DataGroupIndex` v2 CAR kept memory-mapped for block reuse, without a copy if it is not compressed.
struct BaseCar {
    car: Car,
    /// Only blocks that were reached from the expected root and passed SHA-256 verification.
    verified: HashMap<Cid, Place>,
}

/// One re-materialized packed record and its source archives for an input property entry.
pub struct Materialized {
    pub bytes: Vec<u8>,
    pub archives: BTreeMap<String, Vec<u8>>,
}

/// Re-read non-Seed entries of one input property, keyed by packed record CID so
/// renaming files (such as `--output-zip` overwriting the input with `<cid>.json`)
/// does not break Pass 2 lookups.
pub struct Loaded {
    pub name: String,
    pub entries: HashMap<Cid, Materialized>,
}

impl Loaded {
    fn get(&self, cid: &Cid) -> Result<&Materialized, Fail> {
        self.entries
            .get(cid)
            .ok_or_else(|| format!("{}: input changed between passes: record {cid} is no longer present", self.name).into())
    }
}

struct RecordRef {
    cid: Cid,
    /// Individual source archive UnixFS root CIDs in sorted CID string order.
    archives: Vec<Cid>,
    /// `None` for verified `--base-car` records; `Some(index)` for input items re-read on demand.
    item: Option<usize>,
    /// Why a `--base-car` record fails the current schema. Always `None` when the base already names that one.
    fails: Option<Arc<str>>,
    /// The package of a `--base-car` record that can lack source archives.
    gone: Option<Arc<str>>,
    /// Whether that record leaves its source archives behind.
    drops: bool,
}

impl RecordRef {
    /// The lowest of the records with the same facts is the one kept, whatever order they come in: the one with the
    /// most source archives, then the lowest CID.
    fn rank(&self) -> impl Ord {
        (Reverse(self.archives.len()), self.cid)
    }
}

/// Keep the first tier of every identity. Returns how many records of later tiers were left out.
fn preferred(ranked: BTreeMap<(IdentityKey, Tier), RecordRef>) -> (BTreeMap<IdentityKey, (Tier, RecordRef)>, u64) {
    let all = ranked.len();
    let mut kept: BTreeMap<IdentityKey, (Tier, RecordRef)> = BTreeMap::new();
    for ((key, tier), record) in ranked {
        kept.entry(key).or_insert((tier, record));
    }
    let left = (all - kept.len()) as u64;
    (kept, left)
}

/// Two base records of one identity and one document that state different facts. Nothing tells which is right, so only a
/// new record from the input can take their place.
struct Conflict {
    tier: Tier,
    /// The records besides the one that `records` holds.
    copies: Vec<Cid>,
    reason: String,
}

/// A verified base: its blocks, the current schema of its data group, the one record each identity keeps, and what was
/// left out.
struct Baseline {
    car: BaseCar,
    schema: String,
    records: BTreeMap<IdentityKey, (Tier, RecordRef)>,
    duplicates: u64,
    superseded: Vec<String>,
    conflicts: BTreeMap<IdentityKey, Conflict>,
    outranked: u64,
}

struct VerifiedRecord {
    key: IdentityKey,
    tier: Tier,
    cid: Cid,
    place: Place,
    label: String,
    archives: Vec<Cid>,
    fails: Option<String>,
    gone: Option<String>,
    drops: bool,
}

/// The first finding of a packed record against a schema, as `validate` reports it without the value.
fn failure(group: &Group, record: &Unpacked) -> Option<String> {
    let Some(findings) = record.validate(group) else {
        return Some("root: the schema is not a valid data group schema".to_owned());
    };
    let rows = findings.into_iter().map(|found| Row { path: found.path, message: found.message, ..Row::default() });
    lexicon::filter(rows.collect()).first().map(|row| format!("{}: {}", row.path, row.message))
}

/// Load and verify a baseline `DataGroupIndex` v2 CAR against `expected_root`:
/// exact root CID, full referenced block integrity and completeness (root, shards,
/// packed records, UnixFS source trees), valid packed structure, one data group,
/// and non-ambiguous identities. Of the records that state the same facts for one identity only one is returned, of
/// several captures of one record the last in the CAR, and with a priority only the one of the preferred source.
/// If the base names another schema than the current one of its group, every record is also checked against the
/// current one, because the new root names that for all records.
fn load_base(
    path: &Path,
    expected_root: Cid,
    fields: &[String],
    priority: Option<&Priority>,
    sources: &Sources,
    shared: &Mutex<Shared>,
    threads: usize,
) -> Result<Baseline, Fail> {
    if !path.is_file() {
        return Err(format!("base CAR {} is not a readable file", path.display()).into());
    }
    if expected_root.codec() != DAG_JSON {
        return Err(format!("--base-cid {expected_root} must be a dag-json CID").into());
    }
    let car = Car::open(path).map_err(|error| format!("base CAR {}: {error}", path.display()))?;
    if car.roots != [expected_root] {
        let actual = match &car.roots[..] {
            [only] => only.to_string(),
            many => format!("{} roots", many.len()),
        };
        return Err(format!("base CAR root ({actual}) does not match --base-cid {expected_root}").into());
    }

    // Index all block locations without copying bytes out of the mmap.
    let mut raw_index: HashMap<Cid, Place> = HashMap::new();
    for block in car.blocks() {
        let (cid, place) = block.map_err(|error| format!("base CAR {}: {error}", path.display()))?;
        raw_index.entry(cid).or_insert(place);
    }

    // Verify root block integrity and DataGroupIndex v2 structure.
    let root_place = *raw_index.get(&expected_root).ok_or_else(|| format!("base CAR is missing root block {expected_root}"))?;
    let root_bytes = &*car.bytes(root_place)?;
    if !cids::intact(&expected_root, root_bytes) {
        return Err(format!("base CAR root block {expected_root} bytes do not hash to its CID").into());
    }
    let root_value: Value =
        serde_json::from_slice(root_bytes).map_err(|error| format!("base CAR root {expected_root} is not JSON: {error}"))?;
    if root_value["label"] != "DataGroupIndex" {
        return Err(format!("base CAR root {expected_root} must be a DataGroupIndex v2 archive").into());
    }
    let index = Index::read(&root_value).map_err(|error| format!("base CAR root {expected_root}: {error}"))?;

    // Verify all shard blocks and locate every listed packed record without trusting index.count for allocation.
    let mut located: Vec<(Cid, Place)> = Vec::new();
    for shard_cid in &index.shards {
        let shard_place = *raw_index.get(shard_cid).ok_or_else(|| format!("base CAR is missing shard block {shard_cid}"))?;
        let shard_bytes = &*car.bytes(shard_place)?;
        if !cids::intact(shard_cid, shard_bytes) {
            return Err(format!("base CAR shard block {shard_cid} bytes do not hash to its CID").into());
        }
        let shard_value: Value =
            serde_json::from_slice(shard_bytes).map_err(|error| format!("base CAR shard {shard_cid} is not JSON: {error}"))?;
        let groups = Index::groups(&shard_value).map_err(|error| format!("base CAR shard {shard_cid}: {error}"))?;
        for group_cid in groups {
            let place =
                *raw_index.get(&group_cid).ok_or_else(|| format!("base CAR is missing packed record block {group_cid}"))?;
            located.push((group_cid, place));
        }
    }
    if located.len() as u64 != index.count {
        return Err(format!("base CAR index declares {} records but shards hold {}", index.count, located.len()).into());
    }

    let read = |(cid, place): &(Cid, Place)| -> Result<(Value, String), String> {
        let bytes = &*car.bytes(*place).map_err(|error| error.to_string())?;
        if bytes.len() > packed::LIMIT {
            return Err(format!("base CAR record {cid} exceeds the {}-byte packed block limit", packed::LIMIT));
        }
        if !cids::intact(cid, bytes) {
            return Err(format!("base CAR record {cid} bytes do not hash to its CID"));
        }
        let value: Value =
            serde_json::from_slice(bytes).map_err(|error| format!("base CAR record {cid} is not JSON: {error}"))?;
        let label = value["label"].as_str().ok_or_else(|| format!("base CAR record {cid} is missing a string label"))?.to_owned();
        Ok((value, label))
    };

    // The first record names the data group, and the loop below holds every record to its schema. An index lists at least one.
    let (_, label) = read(&located[0])?;
    let (schema, changed) = {
        let Shared { lexicon, schemas } = &mut *shared.lock().expect("shared state");
        let schema = schemas.group(&label)?.ok_or_else(|| format!("base CAR label '{label}' names no data group"))?;
        let changed = (schema != index.schema).then(|| lexicon.group(&schema, schemas)).transpose()?;
        (schema, changed)
    };

    // Verify packed record integrity, structure, identity, and source links in parallel batches.
    let mut verified: HashMap<Cid, Place> = HashMap::with_capacity(located.len());
    let mut records: BTreeMap<(IdentityKey, Tier), RecordRef> = BTreeMap::new();
    let mut copies: Vec<RecordRef> = Vec::new();
    let mut superseded: Vec<String> = Vec::new();
    let mut captures: HashMap<BTreeSet<String>, IdentityKey> = HashMap::new();
    let mut conflicts: BTreeMap<IdentityKey, Conflict> = BTreeMap::new();
    let mut documents: HashMap<String, IdentityKey> = HashMap::new();
    // Identities with copies from different requests. Which of those a later capture replaces cannot be told.
    let mut mixed: HashSet<(IdentityKey, Tier)> = HashSet::new();
    // After a schema change, millions of records can fail for the same few reasons.
    let mut reasons: HashMap<String, Arc<str>> = HashMap::new();
    let mut names: HashMap<String, Arc<str>> = HashMap::new();

    for batch in located.chunks(1 << 12) {
        let checked: Vec<Result<VerifiedRecord, String>> = crate::spread(batch, threads, |entry| {
            let (cid, (value, label)) = (entry.0, read(entry)?);
            if !cids::dag_json(&value) || packed::extra_links(&value) {
                return Err(format!("base CAR record {cid} is not a valid packed DAG-JSON block"));
            }
            let Some(unpacked) = packed::verify(&value) else {
                return Err(format!("base CAR record {cid} is not packed"));
            };
            if let Some((path, message)) = unpacked.findings.first() {
                return Err(format!("base CAR record {cid} at {path}: {message}"));
            }
            let key = identity(&value, fields).map_err(|reason| format!("base CAR record {cid}: {reason}"))?;
            let tier = match priority {
                Some(priority) => {
                    priority.owns(&value).map_err(|reason| format!("base CAR record {cid}: {reason}"))?;
                    priority.place(&value).ok()
                }
                None => Some(0),
            };
            let mut archives: BTreeMap<String, Cid> = BTreeMap::new();
            for entity in value["entities"].as_object().into_iter().flat_map(|e| e.values()) {
                if let Some(root) = archive::require_link(entity).map_err(|error| format!("base CAR record {cid}: {error}"))? {
                    archive::member(entity).map_err(|error| format!("base CAR record {cid}: {error}"))?;
                    archives.insert(root.to_string(), root);
                }
            }
            let fails = changed.as_ref().and_then(|group| failure(group, &unpacked));
            let of = |gone: &Option<Gone>| -> Result<Option<String>, String> {
                let found = gone.as_ref().map(|gone| gone.of(&value)).transpose();
                Ok(found.map_err(|reason| format!("base CAR record {cid}: {reason}"))?.flatten())
            };
            let (gone, drop) = (of(&sources.missing)?, of(&sources.drop)?);
            let (drops, archives) = (drop.is_some(), archives.into_values().collect());
            Ok(VerifiedRecord { key, tier, cid, place: entry.1, label, archives, fails, gone: drop.or(gone), drops })
        });
        for item in checked {
            let record = item?;
            let mapped = shared.lock().expect("shared state").schemas.group(&record.label)?;
            if mapped.as_ref() != Some(&schema) {
                return Err(format!(
                    "base CAR record {} has label '{}' which does not name the data group of the base",
                    record.cid, record.label
                )
                .into());
            }
            verified.insert(record.cid, record.place);
            let fails = record.fails.map(|reason| reasons.entry(reason).or_insert_with_key(|new| new.as_str().into()).clone());
            let gone = record.gone.map(|name| names.entry(name).or_insert_with_key(|new| new.as_str().into()).clone());
            let copy = RecordRef { cid: record.cid, archives: record.archives, item: None, fails, gone, drops: record.drops };
            let copy_tier = record.tier;
            match records.entry((record.key, record.tier)) {
                Entry::Vacant(free) => {
                    free.insert(copy);
                }
                Entry::Occupied(mut held) => {
                    let (one, other) = (&*car.bytes(verified[&held.get().cid])?, &*car.bytes(record.place)?);
                    let replaces = match same_facts(one, other) {
                        Ok(()) => {
                            if asked(one)? != asked(other)? {
                                mixed.insert(held.key().clone());
                            }
                            copy.rank() < held.get().rank()
                        }
                        Err(reason) => {
                            let key = &held.key().0;
                            // Records with the same sources come from one response, not from two captures.
                            let apart = held.get().archives != copy.archives && !mixed.contains(held.key());
                            if let Some(requests) = recaptured(key, one, other)?.filter(|_| apart && !conflicts.contains_key(key))
                            {
                                captures.insert(requests, key.clone());
                                // A record does not tell when it was captured. A build without identities adds its inputs in
                                // order, so the later place in the CAR is the only sign of the newer capture.
                                superseded.push(format!("({key}): {} replaced by {}", held.get().cid, copy.cid));
                                true
                            } else {
                                let shared = same_document(key, one, other)?;
                                let reason = format!(
                                    "duplicate identity ({key}) in base CAR: records {} and {} {reason}",
                                    held.get().cid,
                                    copy.cid
                                );
                                if shared.is_empty() || !apart {
                                    return Err(reason.into());
                                }
                                documents.extend(shared.into_iter().map(|request| (request, key.clone())));
                                let new = || Conflict { tier: copy_tier, copies: Vec::new(), reason };
                                conflicts.entry(key.clone()).or_insert_with(new).copies.push(copy.cid);
                                false
                            }
                        }
                    };
                    copies.push(if replaces { held.insert(copy) } else { copy });
                }
            }
        }
    }

    // A request that also gave records of other identities, such as a bulk file, does not tell which are one record.
    for (cid, place) in located.iter().filter(|_| !captures.is_empty()) {
        let bytes = &*car.bytes(*place)?;
        let Some(key) = captures.get(&asked(bytes)?) else { continue };
        let other = identity(&serde_json::from_slice(bytes)?, fields)?;
        if other != *key {
            return Err(format!(
                "duplicate identity ({key}) in base CAR: its records state different facts, and record {cid} of ({other}) \
                 comes from the same requests"
            )
            .into());
        }
    }

    // Nor does a document that also gave records of other identities.
    for (cid, place) in located.iter().filter(|_| !documents.is_empty()) {
        let bytes = &*car.bytes(*place)?;
        let asked = asked(bytes)?;
        for key in asked.iter().filter_map(|request| documents.get(request)) {
            if identity(&serde_json::from_slice(bytes)?, fields)? != *key {
                let reason = &conflicts[key].reason;
                return Err(format!("{reason}, and record {cid} of another identity comes from the same document").into());
            }
        }
    }

    // Two records of one identity are compared by their places. Without one, neither can be left out.
    for (((key, tier), one), ((next, _), other)) in records.iter().zip(records.iter().skip(1)) {
        if tier.is_none() && key == next {
            return Err(format!(
                "duplicate identity ({key}) in base CAR: the publication priority gives record {} no place, so it cannot be \
                 compared with {}",
                one.cid, other.cid
            )
            .into());
        }
    }

    // Walk every referenced UnixFS source tree for structural completeness, then verify SHA-256 in parallel.
    let mut unixfs: Vec<(Cid, Place)> = Vec::new();
    let mut seen: HashSet<Cid> = HashSet::new();
    let listed = records.values().chain(&copies).flat_map(|record| record.archives.iter().map(move |root| (root, record)));
    for (root, record) in listed {
        // A source archive is in the CAR as a whole or not at all.
        if seen.contains(root) || record.gone.is_some() && !raw_index.contains_key(root) {
            continue;
        }
        let mut total_bytes: usize = 0;
        let mut pending = vec![(*root, 0usize)];
        while let Some((cid, depth)) = pending.pop() {
            let place = *raw_index
                .get(&cid)
                .ok_or_else(|| format!("base CAR is missing referenced source block {cid} (under {root})"))?;
            match cid.codec() {
                RAW => {
                    let length = place.1 - place.0;
                    if length > unixfs::CHUNK {
                        return Err(format!("base CAR source block {cid} exceeds the {}-byte chunk limit", unixfs::CHUNK).into());
                    }
                    total_bytes = total_bytes.saturating_add(length);
                    if total_bytes > archive::MAX_ARCHIVE_BYTES {
                        return Err(format!("base CAR source {root} exceeds the archive size limit").into());
                    }
                }
                DAG_PB if depth < 2 => {
                    let children =
                        unixfs::links(&car.bytes(place)?).map_err(|err| format!("base CAR source block {cid}: {err}"))?;
                    pending.extend(children.into_iter().rev().map(|child| (child, depth + 1)));
                }
                _ => return Err(format!("base CAR contains invalid UnixFS source block {cid}").into()),
            }
            if seen.insert(cid) {
                unixfs.push((cid, place));
            }
        }
    }
    for intact in crate::spread(&unixfs, threads, |(cid, place)| match cids::intact(cid, &car.bytes(*place)?) {
        true => Ok(()),
        false => Err(Fail::from(format!("base CAR source block {cid} bytes do not hash to its CID"))),
    }) {
        intact?;
    }
    verified.extend(unixfs);

    let (records, outranked) = preferred(records);
    let (car, duplicates) = (BaseCar { car, verified }, copies.len() as u64);
    Ok(Baseline { car, schema, records, duplicates, superseded, conflicts, outranked })
}

/// Accumulates identity-keyed packed record metadata (optionally over a verified
/// baseline CAR) in the first pass and emits a deterministic, compact County CAR
/// on the second pass by streaming base blocks from mmap and re-reading needed
/// input properties in final order.
pub struct Builder {
    fields: Vec<String>,
    priority: Option<Priority>,
    base: Option<BaseCar>,
    schema: Option<String>,
    /// The record the base keeps for each identity.
    records: BTreeMap<IdentityKey, (Tier, RecordRef)>,
    /// The record the input keeps for each identity and tier: a conflict within a tier shows whatever outranks it.
    batch: BTreeMap<(IdentityKey, Tier), RecordRef>,
    /// One-slot cache of the last reloaded input property during duplicate checks in `add`.
    cached: Option<(usize, Loaded)>,
    duplicates: u64,
    /// The base records that a later capture or, after `settle`, the input replaced, by identity and CIDs.
    pub superseded: Vec<String>,
    /// What only the input can settle. See `settle`.
    conflicts: BTreeMap<IdentityKey, Conflict>,
    outranked: u64,
    /// See `Sources`.
    partial: bool,
    drops: bool,
}

impl Builder {
    pub fn new<'a>(
        identity: &IdentityOptions<'_>,
        outputs: impl IntoIterator<Item = (&'static str, &'a Path)>,
        shared: &Mutex<Shared>,
        threads: usize,
    ) -> Result<Self, Fail> {
        let mut builder = Self {
            fields: identity.fields.to_vec(),
            priority: identity.priority.clone(),
            base: None,
            schema: None,
            records: BTreeMap::new(),
            batch: BTreeMap::new(),
            cached: None,
            duplicates: 0,
            superseded: Vec::new(),
            conflicts: BTreeMap::new(),
            outranked: 0,
            partial: false,
            drops: false,
        };
        let Some((path, expected_root)) = identity.base else {
            return Ok(builder);
        };
        if let Ok(base_canon) = path.canonicalize() {
            for (flag, out) in outputs {
                if out.canonicalize().ok().as_ref() == Some(&base_canon) {
                    return Err(format!(
                        "{flag} ({}) must not point to the same file as --base-car ({})",
                        out.display(),
                        path.display()
                    )
                    .into());
                }
            }
        }
        let Sources { drop, .. } = &identity.sources;
        builder.partial = identity.sources.partial();
        builder.drops = drop.is_some();
        let base =
            load_base(path, expected_root, identity.fields, identity.priority.as_ref(), &identity.sources, shared, threads)?;
        builder.base = Some(base.car);
        builder.schema = Some(base.schema);
        builder.records = base.records;
        builder.duplicates = base.duplicates;
        builder.superseded = base.superseded;
        builder.conflicts = base.conflicts;
        builder.outranked = base.outranked;
        Ok(builder)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn add(
        &mut self,
        schema: &str,
        cid: Cid,
        packed_bytes: &[u8],
        archives: &BTreeMap<String, Vec<u8>>,
        item: usize,
        origin: &str,
        load: impl Fn(usize) -> Result<Loaded, String>,
    ) -> Result<(), Fail> {
        let first = self.schema.get_or_insert_with(|| schema.to_owned());
        if first != schema {
            return Err(format!("a CAR can contain only one data-group schema, found {first} and {schema}").into());
        }
        let value: Value = serde_json::from_slice(packed_bytes)
            .map_err(|error| format!("{origin}: cannot parse packed record {cid}: {error}"))?;
        let key = identity(&value, &self.fields).map_err(|reason| format!("{origin}: {reason}"))?;
        let place = match &self.priority {
            Some(priority) => {
                priority.owns(&value).and_then(|_| priority.place(&value)).map_err(|reason| format!("{origin}: {reason}"))?
            }
            None => 0,
        };
        let slot = (key, Some(place));
        let roots = archives.keys().map(|root| Cid::try_from(root.as_str())).collect::<Result<_, _>>()?;
        let record = RecordRef { cid, archives: roots, item: Some(item), fails: None, gone: None, drops: false };
        if let Some(held) = self.batch.get(&slot) {
            let checked = if held.cid == cid {
                same_facts(packed_bytes, packed_bytes)
            } else if let Some((base, place)) = self.base.as_ref().and_then(|base| Some((base, base.verified.get(&held.cid)?))) {
                same_facts(&base.car.bytes(*place)?, packed_bytes)
            } else {
                let held_item = held.item.ok_or_else(|| format!("missing base block {}", held.cid))?;
                let loaded = match &mut self.cached {
                    Some((cached_item, loaded)) if *cached_item == held_item => loaded,
                    entry => &entry.insert((held_item, load(held_item)?)).1,
                };
                same_facts(&loaded.get(&held.cid)?.bytes, packed_bytes)
            };
            checked.map_err(|reason| {
                format!("duplicate identity ({}) in input batch at {origin}: records {} and {cid} {reason}", slot.0, held.cid)
            })?;
            self.duplicates += 1;
            if held.rank() <= record.rank() {
                return Ok(());
            }
        }
        self.batch.insert(slot, record);
        Ok(())
    }

    /// Check that the input has a record for every identity whose base records contradict each other. Call it after the
    /// last `add`. With a priority, the input record must not be of a less preferred source than they are.
    pub fn settle(&mut self) -> Result<(), Fail> {
        for (key, conflict) in std::mem::take(&mut self.conflicts) {
            let first = self.batch.range((key.clone(), None)..).next().filter(|((new, _), _)| *new == key);
            let Some((_, record)) = first.filter(|((_, tier), _)| conflict.tier.is_some() && *tier <= conflict.tier) else {
                return Err(conflict.reason.into());
            };
            let left = conflict.copies.iter().filter(|cid| **cid != record.cid);
            self.superseded.extend(left.map(|cid| format!("({key}): {cid} replaced by {}", record.cid)));
        }
        Ok(())
    }

    pub fn finish(
        self,
        output_car: Target<'_>,
        space: &Space,
        threads: usize,
        load: impl Fn(usize) -> Result<Loaded, String> + Sync,
    ) -> Result<((u64, String), Counts), Fail> {
        self.write(output_car, SHARD, space, threads, load)
    }

    fn write(
        mut self,
        output_car: Target<'_>,
        shard_limit: usize,
        space: &Space,
        threads: usize,
        load: impl Fn(usize) -> Result<Loaded, String> + Sync,
    ) -> Result<((u64, String), Counts), Fail> {
        self.cached = None;
        let schema = self.schema.take().ok_or("a CAR requires at least one non-Seed data group")?;
        if self.batch.is_empty() && !self.drops {
            return Err("a CAR requires at least one non-Seed data group".into());
        }
        let (batch, left) = preferred(self.batch);
        let superseded = Some(self.superseded.len() as u64).filter(|count| *count > 0);
        let mut counts = Counts { duplicates: self.duplicates, superseded, ..Counts::default() };
        let (mut outranked, mut protected) = (self.outranked + left, 0);
        for (key, (tier, record)) in batch {
            match self.records.get(&key) {
                None => counts.added += 1,
                Some((_, held)) if held.cid == record.cid => {
                    counts.unchanged += 1;
                    continue;
                }
                Some((None, _)) => {
                    protected += 1;
                    continue;
                }
                Some((place, _)) if *place < tier => {
                    outranked += 1;
                    continue;
                }
                Some(_) => counts.updated += 1,
            }
            self.records.insert(key, (tier, record));
        }
        counts.total = self.records.len() as u64;
        counts.preserved = counts.total - (counts.added + counts.updated + counts.unchanged);
        if self.priority.is_some() {
            (counts.outranked, counts.protected) = (Some(outranked), Some(protected));
        }

        let failing = || self.records.iter().filter_map(|(key, (_, record))| Some((key, record.cid, record.fails.as_ref()?)));
        let named: Vec<String> =
            failing().take(3).map(|(key, cid, reason)| format!("({key}): record {cid} at {reason}")).collect();
        if !named.is_empty() {
            return Err(format!(
                "the base CAR names an earlier schema, and records to keep from it fail the current one, {schema}. \
                 Count: {}. First: {}. Transform these records again and add their outputs to the input, \
                 or build without --base-car",
                failing().count(),
                named.join("; ")
            )
            .into());
        }

        let mut records: Vec<RecordRef> = self.records.into_values().map(|(_, record)| record).collect();
        if let Some(base) = self.base.as_ref().filter(|_| self.partial) {
            counts.without_sources = Some(leave(&mut records, base));
        }
        let target = (output_car.0, self.partial);
        let base = self.base.as_ref().filter(|_| output_car.1);
        let over = base.map(|base| over(base, &records, target, shard_limit, space)).transpose()?.flatten();
        let mut writer = match over {
            Some(writer) => writer,
            None => {
                space.whole()?;
                // `whole` has no estimate for a base that loses sources.
                if let Some(base) = self.base.as_ref().filter(|_| self.drops) {
                    let kept = staying(&records, base)?;
                    let bytes = |cid: &Cid| base.verified.get(cid).map_or(0, |place| place.1 - place.0);
                    space.room(output_car.0, kept.iter().map(bytes).sum::<usize>() as u64)?;
                }
                Archive::with_shard_limit(output_car, shard_limit, space)?
            }
        };
        let width = threads.max(1);
        let mut at = 0;
        // ponytail: properties normally hold one or a few groups; many groups interleaved
        // across more inputs than `width` will reload a property in each window where it appears.
        while at < records.len() {
            let mut batch_items: Vec<usize> = Vec::with_capacity(width);
            let mut end = at;
            while end < records.len() {
                if let Some(item) = records[end].item {
                    if !batch_items.contains(&item) {
                        if batch_items.len() == width {
                            break;
                        }
                        batch_items.push(item);
                    }
                }
                end += 1;
            }
            let loaded = crate::spread(&batch_items, width, |item| load(*item));
            let ready: HashMap<usize, Loaded> =
                batch_items.into_iter().zip(loaded).map(|(item, result)| Ok((item, result?))).collect::<Result<_, String>>()?;
            for record in &records[at..end] {
                match record.item {
                    None => emit_base(record, self.base.as_ref().ok_or("missing base CAR")?, &mut writer)?,
                    Some(item) => {
                        let loaded = ready.get(&item).ok_or_else(|| format!("missing re-read input item {item}"))?;
                        emit_input(&record.cid, loaded.get(&record.cid)?, &mut writer)?;
                    }
                }
            }
            at = end;
        }
        Ok((writer.finish(&schema)?, counts))
    }
}

/// Take the source archives that will not be in the CAR out of the `records`, and count the records that lack one by
/// their package. One that another record keeps stays for all.
fn leave(records: &mut [RecordRef], base: &BaseCar) -> BTreeMap<String, u64> {
    let stays = |record: &RecordRef, root: &Cid| record.item.is_some() || !record.drops && base.verified.contains_key(root);
    let kept = records.iter().flat_map(|record| record.archives.iter().filter(|root| stays(record, root)).copied());
    let kept: HashSet<Cid> = kept.collect();
    let mut without = BTreeMap::new();
    for record in records {
        let Some(name) = &record.gone else { continue };
        if record.archives.iter().any(|root| !kept.contains(root)) {
            *without.entry(name.to_string()).or_default() += 1;
        }
        // One that only an input record brings is written with that record.
        record.archives.retain(|root| kept.contains(root) && base.verified.contains_key(root));
    }
    without
}

/// The blocks of the records that stay from the base.
fn staying(records: &[RecordRef], base: &BaseCar) -> Result<HashSet<Cid>, Fail> {
    let mut keep = HashSet::new();
    for record in records.iter().filter(|record| record.item.is_none()) {
        keep.insert(record.cid);
        for root in &record.archives {
            keep.extend(tree(root, base)?.into_iter().flatten());
        }
    }
    Ok(keep)
}

/// See `Archive::over`: `base` with only the blocks of the `records` that stay from it.
fn over<'a>(
    base: &BaseCar,
    records: &[RecordRef],
    output_car: (&Path, bool),
    shard_limit: usize,
    space: &'a Space,
) -> Result<Option<Archive<'a>>, Fail> {
    let keep = staying(records, base)?;
    // Only the first copy of a block was verified.
    let intact = |cid: &Cid, place: Place| {
        let first = base.verified[cid];
        first == place
            || first.1 - first.0 == place.1 - place.0 && base.car.bytes(place).is_ok_and(|bytes| cids::intact(cid, &bytes))
    };
    Archive::over(&base.car, keep, intact, output_car, shard_limit, space)
}

fn emit_base(record: &RecordRef, base: &BaseCar, writer: &mut Archive<'_>) -> Result<(), Fail> {
    if writer.has(&record.cid) {
        return writer.record_group(&record.cid.to_string());
    }
    let place = *base.verified.get(&record.cid).ok_or_else(|| format!("missing base block {}", record.cid))?;
    writer.put_block(&record.cid, &base.car.bytes(place)?)?;
    for archive_root in &record.archives {
        emit_unixfs(archive_root, base, writer)?;
    }
    writer.record_group(&record.cid.to_string())
}

fn emit_input(cid: &Cid, entry: &Materialized, writer: &mut Archive<'_>) -> Result<(), Fail> {
    writer.put_block(cid, &entry.bytes)?;
    for tar_bytes in entry.archives.values() {
        unixfs::blocks(tar_bytes.as_slice(), |block_cid, chunk| {
            if writer.mark_written(*block_cid) {
                writer.put_block(block_cid, chunk)?;
            }
            Ok(())
        })?;
    }
    writer.record_group(&cid.to_string())
}

/// All UnixFS blocks under `root` in the verified base CAR, by level, `root` first.
fn tree(root: &Cid, base: &BaseCar) -> Result<Vec<Vec<Cid>>, Fail> {
    let mut levels: Vec<Vec<Cid>> = vec![vec![*root]];
    while let Some(current) = levels.last() {
        let mut next = Vec::new();
        for cid in current {
            if cid.codec() == DAG_PB {
                let place = *base.verified.get(cid).ok_or_else(|| format!("missing base block {cid}"))?;
                let children = unixfs::links(&base.car.bytes(place)?).map_err(|err| format!("{cid}: {err}"))?;
                next.extend(children);
            }
        }
        if next.is_empty() {
            break;
        }
        levels.push(next);
    }
    Ok(levels)
}

/// Emit all UnixFS blocks under `root` from the verified base CAR in bottom-up level order
/// (leaves first, ending with `root`), matching `unixfs::blocks` and deduplicating within the current shard.
fn emit_unixfs(root: &Cid, base: &BaseCar, writer: &mut Archive<'_>) -> Result<(), Fail> {
    for level in tree(root, base)?.into_iter().rev() {
        for cid in level {
            if writer.mark_written(cid) {
                let place = *base.verified.get(&cid).ok_or_else(|| format!("missing base block {cid}"))?;
                writer.put_block(&cid, &base.car.bytes(place)?)?;
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::car::Car;
    use serde_json::json;

    #[test]
    fn extracts_negative_and_large_unsigned_integers_and_distinguishes_types_and_case() {
        let packed = json!({
            "entities": {
                "a": { "id": -42, "big": u64::MAX, "code": "AbC", "opt": null },
                "b": { "id": -42, "big": u64::MAX, "code": "AbC" }
            },
            "label": "County",
            "relationships": {}
        });
        let fields = vec!["id".to_string(), "big".to_string(), "code".to_string()];
        let key = identity(&packed, &fields).unwrap();
        assert_eq!(
            key,
            IdentityKey(vec![IdentityAtom::Int(-42), IdentityAtom::Int(i128::from(u64::MAX)), IdentityAtom::Str("AbC".into())])
        );

        let diff_case = json!({
            "entities": { "a": { "code": "AbC" }, "b": { "code": "abc" } },
            "label": "County",
            "relationships": {}
        });
        assert!(identity(&diff_case, &["code".to_string()]).is_err());

        let int_vs_str = json!({
            "entities": { "a": { "id": 7 }, "b": { "id": "7" } },
            "label": "County",
            "relationships": {}
        });
        assert!(identity(&int_vs_str, &["id".to_string()]).is_err());
    }

    #[test]
    fn compacts_records_across_multi_shard_boundaries() {
        let dir = tempfile::TempDir::new().unwrap();
        let out = dir.path().join("multi.car");
        let schema = "bafkreia6tjziby3upxmidymud5iusd32urrztslgrudkwysc7ydmxoekuq";
        let fields = vec!["id".to_string()];
        let opts = IdentityOptions { fields: &fields, base: None, priority: None, sources: Sources::default() };
        let mut builder = Builder::new(&opts, [], &test_shared(), 1).unwrap();
        let mut stored: Vec<(Cid, Vec<u8>)> = Vec::new();
        for (item, id) in [5i64, 1, 4, 2, 3].into_iter().enumerate() {
            let val = json!({ "entities": { "e": { "id": id } }, "label": "County", "relationships": {} });
            let text = canonical(&val);
            let cid = cids::of_json(&val, &text);
            let bytes = text.into_bytes();
            builder.add(schema, cid, &bytes, &BTreeMap::new(), item, "test", |_| Err("unexpected".into())).unwrap();
            stored.push((cid, bytes));
        }
        let ((_, root), counts) = builder
            .write((&out, false), 2, &Space::new(0, []).unwrap(), 2, |item| {
                let (cid, bytes) = &stored[item];
                Ok(Loaded {
                    name: format!("item-{item}"),
                    entries: HashMap::from([(*cid, Materialized { bytes: bytes.clone(), archives: BTreeMap::new() })]),
                })
            })
            .unwrap();
        assert_eq!(counts.total, 5);
        let car = Car::open(&out).unwrap();
        assert_eq!(car.roots, vec![Cid::try_from(root.as_str()).unwrap()]);
        let blocks: HashMap<Cid, std::borrow::Cow<'_, [u8]>> = car
            .blocks()
            .map(|r| {
                let (cid, place) = r.unwrap();
                (cid, car.bytes(place).unwrap())
            })
            .collect();
        let index: Value = serde_json::from_slice(&blocks[&car.roots[0]]).unwrap();
        let parsed = Index::read(&index).unwrap();
        assert_eq!(parsed.count, 5);
        // 5 records with shard limit 2 -> compact shards of [2, 2, 1].
        let shard_sizes: Vec<usize> = parsed
            .shards
            .iter()
            .map(|shard| Index::groups(&serde_json::from_slice(&blocks[shard]).unwrap()).unwrap().len())
            .collect();
        assert_eq!(shard_sizes, vec![2, 2, 1]);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn does_not_spool_new_blocks_to_temporary_file_before_finish() {
        let dir = tempfile::TempDir::new().unwrap();
        let out_dir = dir.path().canonicalize().unwrap();
        let out = out_dir.join("out.car");
        let schema = "bafkreia6tjziby3upxmidymud5iusd32urrztslgrudkwysc7ydmxoekuq";
        let shared = Shared::new(crate::schemas::Schemas::new(None, true));
        let fields = vec!["id".to_string()];
        let opts = IdentityOptions { fields: &fields, base: None, priority: None, sources: Sources::default() };
        let mut builder = Builder::new(&opts, [("--output-car", out.as_path())], &shared, 1).unwrap();
        let val = json!({ "entities": { "e": { "id": 1 } }, "label": "County", "relationships": {} });
        let text = canonical(&val);
        let cid = cids::of_json(&val, &text);
        let archive_bytes = vec![0xab; 512 * 1024];
        let archive_cid = unixfs::cid(archive_bytes.as_slice()).unwrap().to_string();
        let archives = BTreeMap::from([(archive_cid, archive_bytes)]);
        builder.add(schema, cid, text.as_bytes(), &archives, 0, "test", |_| Err("unexpected".into())).unwrap();

        let prefix = out_dir.to_string_lossy().into_owned();
        let spooled: Vec<String> = std::fs::read_dir("/proc/self/fd")
            .unwrap()
            .flatten()
            .filter_map(|entry| std::fs::read_link(entry.path()).ok())
            .map(|target| target.to_string_lossy().into_owned())
            .filter(|target| target.starts_with(&prefix))
            .collect();
        assert!(spooled.is_empty(), "expected no temporary block spool file in output dir, found: {spooled:?}");
    }

    fn make_tar_gz(bytes: &[u8]) -> Vec<u8> {
        archive::encode("deed", "application/pdf", bytes).unwrap()
    }

    fn write_county_zip(path: &Path, parcel_id: &str, legal: &str, tar_gz: &[u8]) {
        let property = serde_json::to_vec(&json!({
            "parcel_identifier": parcel_id,
            "property_type": "SingleFamily",
            "property_legal_description_text": legal
        }))
        .unwrap();
        let address = serde_json::to_vec(&json!({ "unnormalized_address": "100 Main St", "county_name": "Lee" })).unwrap();
        let req = serde_json::to_vec(&json!({ "method": "GET", "url": "https://example.com/p" })).unwrap();
        let doc = serde_json::to_vec(&json!({
            "name": "deed",
            "scope": "individual",
            "content_type": "application/pdf",
            "content_encoding": "tar.gz",
            "content": { "/": "./capture.tar.gz" }
        }))
        .unwrap();
        let files: [(&str, &[u8]); 9] = [
            ("property.json", &property),
            ("address.json", &address),
            ("rel_pa.json", br#"{"from":{"/":"./property.json"},"to":{"/":"./address.json"}}"#),
            ("source_req.json", &req),
            ("source_doc.json", &doc),
            ("capture.tar.gz", tar_gz),
            ("rel_ps.json", br#"{"from":{"/":"./property.json"},"to":{"/":"./source_req.json"}}"#),
            ("rel_sd.json", br#"{"from":{"/":"./source_req.json"},"to":{"/":"./source_doc.json"}}"#),
            (
                "county.json",
                br#"{"label":"County","relationships":{"property_has_address":{"/":"./rel_pa.json"},"property_has_source_http_request":[{"/":"./rel_ps.json"}],"source_http_request_has_source_document":[{"/":"./rel_sd.json"}]}}"#,
            ),
        ];
        let mut zip = zip::ZipWriter::new(std::fs::File::create(path).unwrap());
        let options = zip::write::SimpleFileOptions::default();
        for (name, bytes) in files {
            zip.start_file(name, options).unwrap();
            std::io::Write::write_all(&mut zip, bytes).unwrap();
        }
        zip.finish().unwrap();
    }

    fn test_shared() -> Mutex<Shared> {
        let cache = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/lexicon");
        Shared::new(crate::schemas::Schemas::new(Some(cache), true))
    }

    fn add_loaded(
        builder: &mut Builder,
        schema: &str,
        item: usize,
        loaded: Loaded,
        load: impl Fn(usize) -> Result<Loaded, String>,
    ) -> Result<(), Fail> {
        for (cid, entry) in loaded.entries {
            builder.add(schema, cid, &entry.bytes, &entry.archives, item, &loaded.name, &load)?;
        }
        Ok(())
    }

    #[test]
    fn fails_cleanly_when_input_zip_disappears_or_changes_between_passes() {
        let shared = test_shared();
        let schema = shared.lock().unwrap().schemas.group("County").unwrap().unwrap();
        let fields = vec!["parcel_identifier".to_string()];
        let opts = IdentityOptions { fields: &fields, base: None, priority: None, sources: Sources::default() };
        let pdf_a = make_tar_gz(b"%PDF-1.4\nalpha\n");
        let pdf_b = make_tar_gz(b"%PDF-1.4\nbeta\n");

        let run_case = |mutate: &dyn Fn(&Path), expected_err: &str| {
            let dir = tempfile::TempDir::new().unwrap();
            let out_dir = dir.path().join("out");
            std::fs::create_dir_all(&out_dir).unwrap();
            let out = out_dir.join("county.car");
            std::fs::write(&out, b"prior-car-bytes").unwrap();
            let zip0 = dir.path().join("p0.zip");
            let zip1 = dir.path().join("p1.zip");
            write_county_zip(&zip0, "P-1", "LOT 1", &pdf_a);
            write_county_zip(&zip1, "P-2", "LOT 2", &pdf_a);

            let items = [zip0.clone(), zip1.clone()];
            let names = ["p0", "p1"];
            let load = |item: usize| crate::hash::load_property(&items[item], names[item], &shared);
            let mut builder = Builder::new(&opts, [("--output-car", out.as_path())], &shared, 2).unwrap();
            for item in 0..items.len() {
                add_loaded(&mut builder, &schema, item, load(item).unwrap(), load).unwrap();
            }
            mutate(&zip0);
            let err = builder.finish((&out, false), &Space::new(0, []).unwrap(), 2, load).unwrap_err().to_string();
            assert!(err.contains(expected_err), "expected error containing {expected_err:?}, got: {err}");
            assert_eq!(std::fs::read(&out).unwrap(), b"prior-car-bytes", "existing output CAR must stay untouched");
            assert_eq!(std::fs::read_dir(&out_dir).unwrap().flatten().count(), 1, "no temporary CAR file may remain");
        };

        run_case(&|path| std::fs::remove_file(path).unwrap(), "input changed between passes");
        run_case(&|path| write_county_zip(path, "P-1", "LOT 1 TAMPERED", &pdf_a), "is no longer present");
        run_case(&|path| write_county_zip(path, "P-1", "LOT 1", &pdf_b), "is no longer present");
        run_case(&|path| std::fs::write(path, b"not-a-zip").unwrap(), "input changed between passes");
    }

    #[test]
    fn duplicate_pass_one_check_detects_missing_zip_and_caches_last_reloaded_item() {
        let shared = test_shared();
        let schema = shared.lock().unwrap().schemas.group("County").unwrap().unwrap();
        let fields = vec!["parcel_identifier".to_string()];
        let opts = IdentityOptions { fields: &fields, base: None, priority: None, sources: Sources::default() };
        let dir = tempfile::TempDir::new().unwrap();
        let out = dir.path().join("out.car");
        let zip0 = dir.path().join("p0.zip");
        let zip1 = dir.path().join("p1.zip");
        write_county_zip(&zip0, "P-1", "LOT 1", &make_tar_gz(b"%PDF-1.4\none\n"));
        write_county_zip(&zip1, "P-1", "LOT 1", &make_tar_gz(b"%PDF-1.4\ntwo\n"));

        let items = [zip0.clone(), zip1.clone()];
        let names = ["p0", "p1"];
        let load = |item: usize| crate::hash::load_property(&items[item], names[item], &shared);
        let mut builder = Builder::new(&opts, [("--output-car", out.as_path())], &shared, 1).unwrap();
        add_loaded(&mut builder, &schema, 0, load(0).unwrap(), load).unwrap();

        // Delete p0.zip before p1.zip (same identity, different CID) arrives.
        std::fs::remove_file(&zip0).unwrap();
        let err = add_loaded(&mut builder, &schema, 1, load(1).unwrap(), load).unwrap_err().to_string();
        assert!(err.contains("input changed between passes"), "{err}");
        assert!(!out.exists());

        // One-slot cache: multiple duplicates referencing the same earlier item reload it only once.
        let loads = std::sync::atomic::AtomicUsize::new(0);
        let id_fields = vec!["id".to_string()];
        let id_opts = IdentityOptions { fields: &id_fields, base: None, priority: None, sources: Sources::default() };
        let mut builder = Builder::new(&id_opts, [], &shared, 1).unwrap();
        let make = |id: i64, tag: &str| {
            let doc = json!({"name": "deed", "scope": "individual", "content_type": "application/pdf", "content_encoding": "tar.gz", "content": {"/": unixfs::cid(tag.as_bytes()).unwrap().to_string()}});
            let prop = json!({"id": id});
            let (doc_cid, prop_cid) =
                (cids::of_json(&doc, &canonical(&doc)).to_string(), cids::of_json(&prop, &canonical(&prop)).to_string());
            let val = json!({
                "entities": { &prop_cid: prop, &doc_cid: doc },
                "label": "County",
                "relationships": { "property_has_source_document": { "from": prop_cid, "to": doc_cid } }
            });
            let text = canonical(&val);
            (cids::of_json(&val, &text), text.into_bytes())
        };
        let mut item0 = HashMap::new();
        for id in 0..5 {
            let (cid, bytes) = make(id, "first");
            builder.add(&schema, cid, &bytes, &BTreeMap::new(), 0, "p0", |_| Err("unexpected".into())).unwrap();
            item0.insert(cid, Materialized { bytes, archives: BTreeMap::new() });
        }
        let cached_load = |item: usize| {
            assert_eq!(item, 0);
            loads.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok(Loaded {
                name: "p0".to_string(),
                entries: item0
                    .iter()
                    .map(|(cid, m)| (*cid, Materialized { bytes: m.bytes.clone(), archives: BTreeMap::new() }))
                    .collect(),
            })
        };
        for id in 0..5 {
            let (cid, bytes) = make(id, "second");
            builder.add(&schema, cid, &bytes, &BTreeMap::new(), 1, "p1", cached_load).unwrap();
        }
        assert_eq!(loads.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    #[test]
    fn interleaves_base_and_inputs_sharing_multi_chunk_blocks_across_shards() {
        let dir = tempfile::TempDir::new().unwrap();
        let shared = test_shared();
        let schema = shared.lock().unwrap().schemas.group("County").unwrap().unwrap();
        let fields = vec!["parcel_identifier".to_string()];
        let base_car = dir.path().join("base.car");
        let merged_car = dir.path().join("merged.car");
        let fresh_car = dir.path().join("fresh.car");

        let mut raw = b"%PDF-1.4\n".to_vec();
        let mut state = 99u64;
        while raw.len() < 320_000 {
            state = state.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            raw.push((state >> 33) as u8);
        }
        let shared_tar = make_tar_gz(&raw);
        assert!(shared_tar.len() > unixfs::CHUNK);

        let zips: Vec<std::path::PathBuf> = (1..=5)
            .map(|n| {
                let path = dir.path().join(format!("p{n}.zip"));
                write_county_zip(&path, &format!("P-{n}"), &format!("LOT {n}"), &shared_tar);
                path
            })
            .collect();

        let build = |indices: &[usize], base: Option<(&Path, Cid)>, out: &Path| {
            let names: Vec<String> = indices.iter().map(|i| format!("p{}", i + 1)).collect();
            let load = |item: usize| crate::hash::load_property(&zips[indices[item]], &names[item], &shared);
            let opts = IdentityOptions { fields: &fields, base, priority: None, sources: Sources::default() };
            let mut builder = Builder::new(&opts, [("--output-car", out)], &shared, 2).unwrap();
            for item in 0..indices.len() {
                add_loaded(&mut builder, &schema, item, load(item).unwrap(), load).unwrap();
            }
            builder.write((out, false), 2, &Space::new(0, []).unwrap(), 2, load).unwrap()
        };

        let ((_, base_root), _) = build(&[0, 2, 4], None, &base_car);
        let base_cid = Cid::try_from(base_root.as_str()).unwrap();
        let ((_, merged_root), counts) = build(&[1, 3], Some((&base_car, base_cid)), &merged_car);
        assert_eq!((counts.total, counts.added, counts.preserved), (5, 2, 3));

        let ((_, fresh_root), _) = build(&[4, 1, 0, 3, 2], None, &fresh_car);
        assert_eq!(merged_root, fresh_root);
        assert_eq!(std::fs::read(&merged_car).unwrap(), std::fs::read(&fresh_car).unwrap());
    }
}
