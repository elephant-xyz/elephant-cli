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
use crate::car::{Car, Index, Place};
use crate::cids::{self, DAG_JSON, RAW};
use crate::hash::{Archive, IdentityOptions, SHARD};
use crate::ledger;
use crate::packed;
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
use std::sync::Mutex;

/// Summary counts for an identity-mode CAR build.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
pub struct Counts {
    pub total: u64,
    pub added: u64,
    pub updated: u64,
    pub unchanged: u64,
    pub preserved: u64,
    /// Copies left out because another record with their identity states the same facts.
    pub duplicates: u64,
    /// With a priority: records left out because their identity has one from a preferred source.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub outranked: Option<u64>,
    /// With a priority: input records left out because no rank can be given to the base record they would replace.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub protected: Option<u64>,
}

/// The sources of one data group, preferred first.
#[derive(Clone)]
pub struct Priority {
    /// The label every record has to carry: the priority of one group says nothing about another.
    pub label: String,
    pub entries: Vec<Preference>,
}

/// The place of a record's source in the priority, 0 first. `None`, a base record whose source is unknown, sorts before
/// every place, so that nothing replaces it. Without a priority all records share one tier.
type Tier = Option<usize>;

impl Priority {
    /// The place the URLs of all linked and embedded requests in a packed record agree on, or why there is none.
    fn place(&self, packed: &Value) -> Result<usize, String> {
        let mut found: Option<(usize, String)> = None;
        let entities = &packed["entities"];
        let linked = relations(packed)
            .flat_map(|(key, relation)| {
                let (from, to) = key.split_once("_has_").unwrap_or_default();
                [(from, &relation["from"]), (to, &relation["to"])]
            })
            .filter(|(class, _)| *class == "source_http_request")
            .map(|(_, cid)| &entities[cid.as_str().unwrap_or_default()]);
        // Earlier schemas store the request directly on the entity, or null for none. Check both forms
        // together so an unlisted or conflicting URL cannot be masked by a link.
        let embedded = entities
            .as_object()
            .into_iter()
            .flat_map(|map| map.values())
            .filter_map(|entity| entity.get("source_http_request").filter(|request| !request.is_null()));
        for request in linked.chain(embedded) {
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
/// source documents, the work ledgers of those documents and the relationships to either are left out. A link to one
/// of them under any other key stays, so a record that uses one in an unknown way never equals another.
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
        for (class, cid) in ends.into_iter().filter(|(_, cid)| !source(cid) && !ledger(cid)) {
            held.entry(class).or_default().insert(cid.to_owned());
        }
        if !(to == "source_document" && source(ends[1].1) || to == "work" && ledger(ends[1].1)) {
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

/// Verified baseline `DataGroupIndex` v2 CAR kept memory-mapped for zero-copy block reuse.
struct BaseCar {
    car: Car,
    /// Only blocks that were reached from the expected root and passed SHA-256 verification.
    verified: HashMap<Cid, Place>,
}

/// One newly hashed non-Seed record passed to [`Builder::add`].
pub struct Record<'a> {
    pub schema: &'a str,
    pub cid: Cid,
    pub bytes: &'a [u8],
    /// Individual source archive UnixFS root CIDs in sorted CID string order.
    pub archives: Vec<Cid>,
    pub item: usize,
    pub name: &'a str,
    pub file: String,
}

/// One re-materialized packed record and its source archives for an input property entry.
pub struct Materialized {
    pub schema: String,
    pub cid: Cid,
    pub bytes: Vec<u8>,
    pub archives: BTreeMap<String, Vec<u8>>,
}

/// Re-read non-Seed entries of one input property.
pub struct Loaded {
    pub name: String,
    pub entries: HashMap<String, Materialized>,
}

struct InputRef {
    item: usize,
    file: String,
}

enum Source {
    Base,
    Input(Box<InputRef>),
}

struct RecordRef {
    cid: Cid,
    /// Individual source archive UnixFS root CIDs in sorted CID string order.
    archives: Vec<Cid>,
    source: Source,
}

impl RecordRef {
    /// The lowest of the records with the same facts is the one kept, whatever order they come in: the one with the
    /// most source archives, then the lowest CID.
    fn rank(&self) -> (Reverse<usize>, Cid) {
        Self::rank_of(self.archives.len(), self.cid)
    }

    fn rank_of(archives: usize, cid: Cid) -> (Reverse<usize>, Cid) {
        (Reverse(archives), cid)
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

/// A verified base: its blocks, its schema, the one record each identity keeps, and what was left out.
struct Baseline {
    car: BaseCar,
    schema: String,
    records: BTreeMap<IdentityKey, (Tier, RecordRef)>,
    duplicates: u64,
    outranked: u64,
}

struct VerifiedRecord {
    key: IdentityKey,
    tier: Tier,
    cid: Cid,
    place: Place,
    label: String,
    archives: Vec<Cid>,
}

/// Load and verify a baseline `DataGroupIndex` v2 CAR against `expected_root`:
/// exact root CID, full referenced block integrity and completeness (root, shards,
/// packed records, UnixFS source trees), valid packed structure, schema consistency,
/// and non-ambiguous identities. Of the records that state the same facts for one identity only one is returned, and
/// with a priority only the one of the preferred source.
fn load_base(
    path: &Path,
    expected_root: Cid,
    fields: &[String],
    priority: Option<&Priority>,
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
    if car.roots.len() != 1 || car.roots[0] != expected_root {
        let actual = match car.roots.as_slice() {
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
    let root_bytes = car.bytes(root_place);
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
        let shard_bytes = car.bytes(shard_place);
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

    // Verify packed record integrity, structure, identity, and source links in parallel batches.
    let mut verified: HashMap<Cid, Place> = HashMap::with_capacity(located.len());
    let mut records: BTreeMap<(IdentityKey, Tier), RecordRef> = BTreeMap::new();
    let mut copies: Vec<RecordRef> = Vec::new();

    for batch in located.chunks(1 << 12) {
        let checked: Vec<Result<VerifiedRecord, String>> = crate::spread(batch, threads, |(cid, place)| {
            let bytes = car.bytes(*place);
            if bytes.len() > packed::LIMIT {
                return Err(format!("base CAR record {cid} exceeds the {}-byte packed block limit", packed::LIMIT));
            }
            if !cids::intact(cid, bytes) {
                return Err(format!("base CAR record {cid} bytes do not hash to its CID"));
            }
            let value: Value =
                serde_json::from_slice(bytes).map_err(|error| format!("base CAR record {cid} is not JSON: {error}"))?;
            if !cids::dag_json(&value) || packed::extra_links(&value) {
                return Err(format!("base CAR record {cid} is not a valid packed DAG-JSON block"));
            }
            let Some(unpacked) = packed::verify(&value) else {
                return Err(format!("base CAR record {cid} is not packed"));
            };
            if let Some((path, message)) = unpacked.findings.first() {
                return Err(format!("base CAR record {cid} at {path}: {message}"));
            }
            let label =
                value["label"].as_str().ok_or_else(|| format!("base CAR record {cid} is missing a string label"))?.to_owned();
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
            Ok(VerifiedRecord { key, tier, cid: *cid, place: *place, label, archives: archives.into_values().collect() })
        });
        for item in checked {
            let record = item?;
            let mapped = shared.lock().expect("shared state").schemas.group(&record.label)?;
            if mapped.as_deref() != Some(index.schema.as_str()) {
                return Err(format!(
                    "base CAR record {} has label '{}' which does not match index schema {}",
                    record.cid, record.label, index.schema
                )
                .into());
            }
            verified.insert(record.cid, record.place);
            let copy = RecordRef { cid: record.cid, archives: record.archives, source: Source::Base };
            match records.entry((record.key, record.tier)) {
                Entry::Vacant(free) => {
                    free.insert(copy);
                }
                Entry::Occupied(mut held) => {
                    same_facts(car.bytes(verified[&held.get().cid]), car.bytes(record.place)).map_err(|reason| {
                        format!(
                            "duplicate identity ({}) in base CAR: records {} and {} {reason}",
                            held.key().0,
                            held.get().cid,
                            copy.cid
                        )
                    })?;
                    copies.push(if copy.rank() < held.get().rank() { held.insert(copy) } else { copy });
                }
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
    for root in records.values().chain(&copies).flat_map(|record| &record.archives) {
        if seen.contains(root) {
            continue;
        }
        let mut total_bytes: usize = 0;
        let mut pending = vec![(*root, 0usize)];
        while let Some((cid, depth)) = pending.pop() {
            let place = *raw_index
                .get(&cid)
                .ok_or_else(|| format!("base CAR is missing referenced source block {cid} (under {root})"))?;
            let bytes = car.bytes(place);
            match cid.codec() {
                RAW => {
                    if bytes.len() > unixfs::CHUNK {
                        return Err(format!("base CAR source block {cid} exceeds the {}-byte chunk limit", unixfs::CHUNK).into());
                    }
                    total_bytes = total_bytes.saturating_add(bytes.len());
                    if total_bytes > archive::MAX_ARCHIVE_BYTES {
                        return Err(format!("base CAR source {root} exceeds the archive size limit").into());
                    }
                }
                DAG_PB if depth < 2 => {
                    let children = unixfs::links(bytes).map_err(|err| format!("base CAR source block {cid}: {err}"))?;
                    pending.extend(children.into_iter().rev().map(|child| (child, depth + 1)));
                }
                _ => return Err(format!("base CAR contains invalid UnixFS source block {cid}").into()),
            }
            if seen.insert(cid) {
                unixfs.push((cid, place));
            }
        }
    }
    if let Some(cid) = crate::county::broken(&car, &unixfs, threads).first() {
        return Err(format!("base CAR source block {cid} bytes do not hash to its CID").into());
    }
    verified.extend(unixfs);

    let (records, outranked) = preferred(records);
    Ok(Baseline { car: BaseCar { car, verified }, schema: index.schema, records, duplicates: copies.len() as u64, outranked })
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
    duplicates: u64,
    outranked: u64,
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
            duplicates: 0,
            outranked: 0,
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
        let base = load_base(path, expected_root, identity.fields, identity.priority.as_ref(), shared, threads)?;
        builder.base = Some(base.car);
        builder.schema = Some(base.schema);
        builder.records = base.records;
        builder.duplicates = base.duplicates;
        builder.outranked = base.outranked;
        Ok(builder)
    }

    pub fn add(&mut self, incoming: Record<'_>, load: impl Fn(usize) -> Result<Loaded, String>) -> Result<(), Fail> {
        let first = self.schema.get_or_insert_with(|| incoming.schema.to_owned());
        if first != incoming.schema {
            return Err(format!("a CAR can contain only one data-group schema, found {first} and {}", incoming.schema).into());
        }
        let origin = || format!("{}: {}", incoming.name, incoming.file);
        let value: Value = serde_json::from_slice(incoming.bytes)
            .map_err(|error| format!("{}: cannot parse packed record {}: {error}", origin(), incoming.cid))?;
        let key = identity(&value, &self.fields).map_err(|reason| format!("{}: {reason}", origin()))?;
        let place = match &self.priority {
            Some(priority) => {
                priority.owns(&value).and_then(|_| priority.place(&value)).map_err(|reason| format!("{}: {reason}", origin()))?
            }
            None => 0,
        };
        let slot = (key, Some(place));
        if let Some(held) = self.batch.get(&slot) {
            let checked = if held.cid == incoming.cid {
                same_facts(incoming.bytes, incoming.bytes)
            } else if let Some(bytes) = self.base.as_ref().and_then(|base| Some(base.car.bytes(*base.verified.get(&held.cid)?))) {
                same_facts(bytes, incoming.bytes)
            } else {
                let Source::Input(ref held_source) = held.source else {
                    return Err(format!("missing base block {}", held.cid).into());
                };
                let mut loaded = load(held_source.item)?;
                let prev = loaded.entries.remove(&held_source.file).ok_or_else(|| {
                    format!(
                        "{}: {}: input changed between passes: data group is no longer present",
                        loaded.name, held_source.file
                    )
                })?;
                if prev.cid != held.cid {
                    return Err(format!(
                        "{}: {}: input changed between passes: record CID changed from {} to {}",
                        loaded.name, held_source.file, held.cid, prev.cid
                    )
                    .into());
                }
                same_facts(&prev.bytes, incoming.bytes)
            };
            checked.map_err(|reason| {
                format!(
                    "duplicate identity ({}) in input batch at {}: records {} and {} {reason}",
                    slot.0,
                    origin(),
                    held.cid,
                    incoming.cid
                )
            })?;
            self.duplicates += 1;
            if held.rank() <= RecordRef::rank_of(incoming.archives.len(), incoming.cid) {
                return Ok(());
            }
        }
        self.batch.insert(
            slot,
            RecordRef {
                cid: incoming.cid,
                archives: incoming.archives,
                source: Source::Input(Box::new(InputRef { item: incoming.item, file: incoming.file })),
            },
        );
        Ok(())
    }

    pub fn finish(
        self,
        output_car: &Path,
        threads: usize,
        load: impl Fn(usize) -> Result<Loaded, String> + Sync,
    ) -> Result<((u64, String), Counts), Fail> {
        self.write(output_car, SHARD, threads, load)
    }

    fn write(
        mut self,
        output_car: &Path,
        shard_limit: usize,
        threads: usize,
        load: impl Fn(usize) -> Result<Loaded, String> + Sync,
    ) -> Result<((u64, String), Counts), Fail> {
        let schema = self.schema.take().ok_or("a CAR requires at least one non-Seed data group")?;
        if self.batch.is_empty() {
            return Err("a CAR requires at least one non-Seed data group".into());
        }
        let (batch, left) = preferred(self.batch);
        let mut counts = Counts { duplicates: self.duplicates, ..Counts::default() };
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

        let mut writer = Archive::with_shard_limit(output_car, shard_limit)?;
        let records: Vec<RecordRef> = self.records.into_values().map(|(_, record)| record).collect();
        let width = threads.max(1);
        let mut at = 0;
        while at < records.len() {
            if matches!(records[at].source, Source::Base) {
                emit_base(&records[at], self.base.as_ref().ok_or("missing base CAR")?, &mut writer)?;
                at += 1;
                continue;
            }
            let mut batch_items: Vec<usize> = Vec::with_capacity(width);
            let mut seen_items: HashSet<usize> = HashSet::with_capacity(width);
            let mut end = at;
            while end < records.len() {
                if let Source::Input(ref input) = records[end].source {
                    if !seen_items.contains(&input.item) {
                        if batch_items.len() == width {
                            break;
                        }
                        seen_items.insert(input.item);
                        batch_items.push(input.item);
                    }
                }
                end += 1;
            }
            let loaded: Vec<Result<Loaded, String>> = crate::spread(&batch_items, width, |item| load(*item));
            let mut ready: HashMap<usize, Loaded> = HashMap::with_capacity(batch_items.len());
            for (item, result) in batch_items.into_iter().zip(loaded) {
                ready.insert(item, result?);
            }
            for record in &records[at..end] {
                match &record.source {
                    Source::Base => {
                        emit_base(record, self.base.as_ref().ok_or("missing base CAR")?, &mut writer)?;
                    }
                    Source::Input(input) => {
                        let (name, entry) = {
                            let loaded =
                                ready.get_mut(&input.item).ok_or_else(|| format!("missing re-read input item {}", input.item))?;
                            let entry = loaded.entries.remove(&input.file).ok_or_else(|| {
                                format!(
                                    "{}: {}: input changed between passes: data group is no longer present",
                                    loaded.name, input.file
                                )
                            })?;
                            (loaded.name.clone(), entry)
                        };
                        emit_input(record, &schema, entry, &format!("{name}: {}", input.file), &mut writer)?;
                        if ready.get(&input.item).is_some_and(|loaded| loaded.entries.is_empty()) {
                            ready.remove(&input.item);
                        }
                    }
                }
            }
            at = end;
        }
        Ok((writer.finish(&schema)?, counts))
    }
}

fn emit_base(record: &RecordRef, base: &BaseCar, writer: &mut Archive) -> Result<(), Fail> {
    let place = *base.verified.get(&record.cid).ok_or_else(|| format!("missing base block {}", record.cid))?;
    writer.put_block(&record.cid, base.car.bytes(place))?;
    for archive_root in &record.archives {
        emit_unixfs(archive_root, base, writer)?;
    }
    writer.record_group(&record.cid.to_string())
}

fn emit_input(record: &RecordRef, schema: &str, entry: Materialized, origin: &str, writer: &mut Archive) -> Result<(), Fail> {
    if entry.schema != schema {
        return Err(format!("{origin}: input changed between passes: schema changed from {schema} to {}", entry.schema).into());
    }
    if entry.cid != record.cid {
        return Err(
            format!("{origin}: input changed between passes: record CID changed from {} to {}", record.cid, entry.cid).into()
        );
    }
    let actual_archives: Vec<Cid> = entry.archives.keys().map(|root| Cid::try_from(root.as_str())).collect::<Result<_, _>>()?;
    if actual_archives != record.archives {
        return Err(format!("{origin}: input changed between passes: source archives changed for record {}", record.cid).into());
    }
    writer.put_block(&record.cid, &entry.bytes)?;
    for (expected, tar_bytes) in record.archives.iter().zip(entry.archives.values()) {
        let root = unixfs::blocks(tar_bytes.as_slice(), |block_cid, chunk| {
            if writer.mark_written(*block_cid) {
                writer.put_block(block_cid, chunk)?;
            }
            Ok(())
        })?;
        if root != *expected {
            return Err(
                format!("{origin}: input changed between passes: source archive root changed from {expected} to {root}").into()
            );
        }
    }
    writer.record_group(&record.cid.to_string())
}

/// Emit all UnixFS blocks under `root` from the verified base CAR in bottom-up level order
/// (leaves first, ending with `root`), matching `unixfs::blocks` and deduplicating within the current shard.
fn emit_unixfs(root: &Cid, base: &BaseCar, writer: &mut Archive) -> Result<(), Fail> {
    let mut levels: Vec<Vec<Cid>> = vec![vec![*root]];
    while let Some(current) = levels.last() {
        let mut next = Vec::new();
        for cid in current {
            if cid.codec() == DAG_PB {
                let place = *base.verified.get(cid).ok_or_else(|| format!("missing base block {cid}"))?;
                let children = unixfs::links(base.car.bytes(place)).map_err(|err| format!("{cid}: {err}"))?;
                next.extend(children);
            }
        }
        if next.is_empty() {
            break;
        }
        levels.push(next);
    }
    for level in levels.into_iter().rev() {
        for cid in level {
            if writer.mark_written(cid) {
                let place = *base.verified.get(&cid).ok_or_else(|| format!("missing base block {cid}"))?;
                writer.put_block(&cid, base.car.bytes(place))?;
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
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
        let mut builder = Builder {
            fields: vec!["id".to_string()],
            priority: None,
            base: None,
            schema: None,
            records: BTreeMap::new(),
            batch: BTreeMap::new(),
            duplicates: 0,
            outranked: 0,
        };
        let mut stored: Vec<(Cid, Vec<u8>)> = Vec::new();
        for (item, id) in [5i64, 1, 4, 2, 3].into_iter().enumerate() {
            let val = json!({ "entities": { "e": { "id": id } }, "label": "County", "relationships": {} });
            let text = canonical(&val);
            let cid = cids::of_json(&val, &text);
            let bytes = text.into_bytes();
            builder
                .add(
                    Record {
                        schema,
                        cid,
                        bytes: &bytes,
                        archives: Vec::new(),
                        item,
                        name: "test",
                        file: "county.json".to_string(),
                    },
                    |_| Err("unexpected duplicate load".into()),
                )
                .unwrap();
            stored.push((cid, bytes));
        }
        let ((_, root), counts) = builder
            .write(&out, 2, 2, |item| {
                let (cid, bytes) = &stored[item];
                Ok(Loaded {
                    name: format!("item-{item}"),
                    entries: HashMap::from([(
                        "county.json".to_string(),
                        Materialized { schema: schema.to_string(), cid: *cid, bytes: bytes.clone(), archives: BTreeMap::new() },
                    )]),
                })
            })
            .unwrap();
        assert_eq!(counts.total, 5);
        let car = Car::open(&out).unwrap();
        assert_eq!(car.roots, vec![Cid::try_from(root.as_str()).unwrap()]);
        let blocks: HashMap<Cid, &[u8]> = car
            .blocks()
            .map(|r| {
                let (cid, place) = r.unwrap();
                (cid, car.bytes(place))
            })
            .collect();
        let index: Value = serde_json::from_slice(blocks[&car.roots[0]]).unwrap();
        let parsed = Index::read(&index).unwrap();
        assert_eq!(parsed.count, 5);
        // 5 records with shard limit 2 -> compact shards of [2, 2, 1].
        let shard_sizes: Vec<usize> = parsed
            .shards
            .iter()
            .map(|shard| Index::groups(&serde_json::from_slice(blocks[shard]).unwrap()).unwrap().len())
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
        let opts = IdentityOptions { fields: &fields, base: None, priority: None };
        let mut builder = Builder::new(&opts, [("--output-car", out.as_path())], &shared, 1).unwrap();
        let val = json!({ "entities": { "e": { "id": 1 } }, "label": "County", "relationships": {} });
        let text = canonical(&val);
        let cid = cids::of_json(&val, &text);
        let archive_bytes = vec![0xab; 512 * 1024];
        let archive_cid = unixfs::cid(archive_bytes.as_slice()).unwrap();
        builder
            .add(
                Record {
                    schema,
                    cid,
                    bytes: text.as_bytes(),
                    archives: vec![archive_cid],
                    item: 0,
                    name: "test",
                    file: "county.json".to_string(),
                },
                |_| Err("unexpected duplicate load".into()),
            )
            .unwrap();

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

    fn write_test_zip(path: &Path, files: &[(&str, &[u8])]) {
        let file = std::fs::File::create(path).unwrap();
        let mut zip = zip::ZipWriter::new(file);
        let options = zip::write::SimpleFileOptions::default();
        for (name, bytes) in files {
            zip.start_file(*name, options).unwrap();
            std::io::Write::write_all(&mut zip, bytes).unwrap();
        }
        zip.finish().unwrap();
    }

    fn make_tar_gz(bytes: &[u8]) -> Vec<u8> {
        archive::encode("deed", "application/pdf", bytes).unwrap()
    }

    fn write_county_zip(path: &Path, parcel_id: &str, legal: &str, tar_gz: Option<&[u8]>, root_name: &str) {
        let property = serde_json::to_vec(&json!({
            "parcel_identifier": parcel_id,
            "property_type": "SingleFamily",
            "property_legal_description_text": legal
        }))
        .unwrap();
        let address = serde_json::to_vec(&json!({
            "unnormalized_address": "100 Main St",
            "county_name": "Lee"
        }))
        .unwrap();
        let rel_pa = br#"{"from":{"/":"./property.json"},"to":{"/":"./address.json"}}"#;
        let mut owned: Vec<(&str, Vec<u8>)> =
            vec![("property.json", property), ("address.json", address), ("rel_pa.json", rel_pa.to_vec())];
        if let Some(archive_bytes) = tar_gz {
            let req = serde_json::to_vec(&json!({ "method": "GET", "url": "https://example.com/p" })).unwrap();
            let doc = serde_json::to_vec(&json!({
                "name": "deed",
                "scope": "individual",
                "content_type": "application/pdf",
                "content_encoding": "tar.gz",
                "content": { "/": "./capture.tar.gz" }
            }))
            .unwrap();
            let rel_ps = br#"{"from":{"/":"./property.json"},"to":{"/":"./source_req.json"}}"#;
            let rel_sd = br#"{"from":{"/":"./source_req.json"},"to":{"/":"./source_doc.json"}}"#;
            let root = br#"{"label":"County","relationships":{"property_has_address":{"/":"./rel_pa.json"},"property_has_source_http_request":[{"/":"./rel_ps.json"}],"source_http_request_has_source_document":[{"/":"./rel_sd.json"}]}}"#;
            owned.push(("source_req.json", req));
            owned.push(("source_doc.json", doc));
            owned.push(("capture.tar.gz", archive_bytes.to_vec()));
            owned.push(("rel_ps.json", rel_ps.to_vec()));
            owned.push(("rel_sd.json", rel_sd.to_vec()));
            owned.push((root_name, root.to_vec()));
        } else {
            let root = br#"{"label":"County","relationships":{"property_has_address":{"/":"./rel_pa.json"}}}"#;
            owned.push((root_name, root.to_vec()));
        }
        let refs: Vec<(&str, &[u8])> = owned.iter().map(|(name, bytes)| (*name, bytes.as_slice())).collect();
        write_test_zip(path, &refs);
    }

    fn test_shared() -> Mutex<Shared> {
        let cache = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/lexicon");
        Shared::new(crate::schemas::Schemas::new(Some(cache), true))
    }

    #[test]
    fn fails_cleanly_when_input_zip_disappears_or_changes_between_passes() {
        let shared = test_shared();
        let fields = vec!["parcel_identifier".to_string()];
        let opts = IdentityOptions { fields: &fields, base: None, priority: None };
        let pdf_a = make_tar_gz(b"%PDF-1.4\nalpha\n");
        let pdf_b = make_tar_gz(b"%PDF-1.4\nbeta\n");

        // Helper: run Pass 1 on two real ZIPs, mutate the first ZIP, then run Pass 2 and expect failure with no output change.
        let run_case = |mutate: &dyn Fn(&Path), expected_err: &str| {
            let dir = tempfile::TempDir::new().unwrap();
            let out_dir = dir.path().join("out");
            std::fs::create_dir_all(&out_dir).unwrap();
            let out = out_dir.join("county.car");
            std::fs::write(&out, b"prior-car-bytes").unwrap();
            let zip0 = dir.path().join("p0.zip");
            let zip1 = dir.path().join("p1.zip");
            write_county_zip(&zip0, "P-1", "LOT 1", Some(&pdf_a), "county.json");
            write_county_zip(&zip1, "P-2", "LOT 2", Some(&pdf_a), "county.json");

            let items = [zip0.clone(), zip1.clone()];
            let names = ["p0", "p1"];
            let load = |item: usize| crate::hash::load_property(&items[item], names[item], &shared);
            let mut builder = Builder::new(&opts, [("--output-car", out.as_path())], &shared, 2).unwrap();
            for (item, name) in names.iter().enumerate() {
                let loaded = load(item).unwrap();
                for (file, entry) in loaded.entries {
                    let archives =
                        entry.archives.keys().map(|root| Cid::try_from(root.as_str())).collect::<Result<Vec<_>, _>>().unwrap();
                    builder
                        .add(
                            Record { schema: &entry.schema, cid: entry.cid, bytes: &entry.bytes, archives, item, name, file },
                            load,
                        )
                        .unwrap();
                }
            }
            mutate(&zip0);
            let err = builder.finish(&out, 2, load).unwrap_err().to_string();
            assert!(err.contains(expected_err), "expected error containing {expected_err:?}, got: {err}");
            assert_eq!(std::fs::read(&out).unwrap(), b"prior-car-bytes", "existing output CAR must stay untouched");
            let entries: Vec<_> = std::fs::read_dir(&out_dir).unwrap().flatten().collect();
            assert_eq!(entries.len(), 1, "no temporary CAR file may remain after failure");
        };

        // 1. Disappears between passes.
        run_case(&|path| std::fs::remove_file(path).unwrap(), "input changed between passes");
        // 2. Record JSON changes between passes (CID mismatch).
        run_case(&|path| write_county_zip(path, "P-1", "LOT 1 TAMPERED", Some(&pdf_a), "county.json"), "record CID changed");
        // 3. Source archive changes between passes (changes packed record CID).
        run_case(&|path| write_county_zip(path, "P-1", "LOT 1", Some(&pdf_b), "county.json"), "record CID changed");
        // 4. Data-group root filename disappears between passes.
        run_case(&|path| write_county_zip(path, "P-1", "LOT 1", Some(&pdf_a), "renamed.json"), "data group is no longer present");
        // 5. ZIP becomes corrupt between passes.
        run_case(&|path| std::fs::write(path, b"not-a-zip").unwrap(), "input changed between passes");
    }

    #[test]
    fn fails_cleanly_when_materialized_schema_or_archive_root_mismatches() {
        let dir = tempfile::TempDir::new().unwrap();
        let out = dir.path().join("out.car");
        let schema = "bafkreia6tjziby3upxmidymud5iusd32urrztslgrudkwysc7ydmxoekuq";
        let other_schema = "bafkreif7ywbjxu3s6jfi6ginvmsufeux3cd5eujuivg2y7tmqt2qk4rsoe";
        let val = json!({ "entities": { "e": { "id": 1 } }, "label": "County", "relationships": {} });
        let text = canonical(&val);
        let cid = cids::of_json(&val, &text);
        let bytes = text.into_bytes();
        let archive_a = vec![1u8; 64];
        let archive_b = vec![2u8; 64];
        let cid_a = unixfs::cid(archive_a.as_slice()).unwrap();

        let make_builder = || {
            let mut builder = Builder {
                fields: vec!["id".to_string()],
                priority: None,
                base: None,
                schema: None,
                records: BTreeMap::new(),
                batch: BTreeMap::new(),
                duplicates: 0,
                outranked: 0,
            };
            builder
                .add(
                    Record {
                        schema,
                        cid,
                        bytes: &bytes,
                        archives: vec![cid_a],
                        item: 0,
                        name: "p0",
                        file: "county.json".to_string(),
                    },
                    |_| Err("unexpected".into()),
                )
                .unwrap();
            builder
        };

        // Schema changed in Pass 2.
        let err = make_builder()
            .write(&out, 2, 1, |_| {
                Ok(Loaded {
                    name: "p0".to_string(),
                    entries: HashMap::from([(
                        "county.json".to_string(),
                        Materialized {
                            schema: other_schema.to_string(),
                            cid,
                            bytes: bytes.clone(),
                            archives: BTreeMap::from([(cid_a.to_string(), archive_a.clone())]),
                        },
                    )]),
                })
            })
            .unwrap_err()
            .to_string();
        assert!(err.contains("schema changed"), "{err}");
        assert!(!out.exists());

        // Archive root CID key changed in Pass 2.
        let err = make_builder()
            .write(&out, 2, 1, |_| {
                Ok(Loaded {
                    name: "p0".to_string(),
                    entries: HashMap::from([(
                        "county.json".to_string(),
                        Materialized { schema: schema.to_string(), cid, bytes: bytes.clone(), archives: BTreeMap::new() },
                    )]),
                })
            })
            .unwrap_err()
            .to_string();
        assert!(err.contains("source archives changed"), "{err}");
        assert!(!out.exists());

        // Archive bytes under claimed root CID changed in Pass 2.
        let err = make_builder()
            .write(&out, 2, 1, |_| {
                Ok(Loaded {
                    name: "p0".to_string(),
                    entries: HashMap::from([(
                        "county.json".to_string(),
                        Materialized {
                            schema: schema.to_string(),
                            cid,
                            bytes: bytes.clone(),
                            archives: BTreeMap::from([(cid_a.to_string(), archive_b.clone())]),
                        },
                    )]),
                })
            })
            .unwrap_err()
            .to_string();
        assert!(err.contains("source archive root changed"), "{err}");
        assert!(!out.exists());
    }

    #[test]
    fn fails_cleanly_when_earlier_duplicate_zip_disappears_during_pass_one() {
        let shared = test_shared();
        let fields = vec!["parcel_identifier".to_string()];
        let opts = IdentityOptions { fields: &fields, base: None, priority: None };
        let dir = tempfile::TempDir::new().unwrap();
        let out = dir.path().join("out.car");
        let zip0 = dir.path().join("p0.zip");
        let zip1 = dir.path().join("p1.zip");
        write_county_zip(&zip0, "P-1", "LOT 1", Some(&make_tar_gz(b"%PDF-1.4\none\n")), "county.json");
        write_county_zip(&zip1, "P-1", "LOT 1", Some(&make_tar_gz(b"%PDF-1.4\ntwo\n")), "county.json");

        let items = [zip0.clone(), zip1.clone()];
        let names = ["p0", "p1"];
        let load = |item: usize| crate::hash::load_property(&items[item], names[item], &shared);
        let mut builder = Builder::new(&opts, [("--output-car", out.as_path())], &shared, 1).unwrap();

        let first = load(0).unwrap();
        let (file0, entry0) = first.entries.into_iter().next().unwrap();
        let archives0 = entry0.archives.keys().map(|r| Cid::try_from(r.as_str())).collect::<Result<Vec<_>, _>>().unwrap();
        builder
            .add(
                Record {
                    schema: &entry0.schema,
                    cid: entry0.cid,
                    bytes: &entry0.bytes,
                    archives: archives0,
                    item: 0,
                    name: "p0",
                    file: file0,
                },
                load,
            )
            .unwrap();

        // Delete p0.zip before p1.zip (same identity, different CID) arrives.
        std::fs::remove_file(&zip0).unwrap();
        let second = load(1).unwrap();
        let (file1, entry1) = second.entries.into_iter().next().unwrap();
        let archives1 = entry1.archives.keys().map(|r| Cid::try_from(r.as_str())).collect::<Result<Vec<_>, _>>().unwrap();
        let err = builder
            .add(
                Record {
                    schema: &entry1.schema,
                    cid: entry1.cid,
                    bytes: &entry1.bytes,
                    archives: archives1,
                    item: 1,
                    name: "p1",
                    file: file1,
                },
                load,
            )
            .unwrap_err()
            .to_string();
        assert!(err.contains("input changed between passes"), "{err}");
        assert!(!out.exists());
    }

    #[test]
    fn interleaves_base_and_multi_group_inputs_sharing_multi_chunk_blocks_across_shards() {
        let dir = tempfile::TempDir::new().unwrap();
        let shared = test_shared();
        let fields = vec!["parcel_identifier".to_string()];
        let base_car = dir.path().join("base.car");
        let merged_car = dir.path().join("merged.car");
        let fresh_car = dir.path().join("fresh.car");

        // Multi-chunk tar.gz shared across base and input records spanning shard boundaries (shard_limit = 2).
        let mut raw = b"%PDF-1.4\n".to_vec();
        let mut state = 99u64;
        while raw.len() < 320_000 {
            state = state.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            raw.push((state >> 33) as u8);
        }
        let shared_tar = make_tar_gz(&raw);
        assert!(shared_tar.len() > unixfs::CHUNK);

        let zip_p1 = dir.path().join("p1.zip");
        let zip_p3 = dir.path().join("p3.zip");
        let zip_p5 = dir.path().join("p5.zip");
        write_county_zip(&zip_p1, "P-1", "LOT 1", Some(&shared_tar), "county.json");
        write_county_zip(&zip_p3, "P-3", "LOT 3", Some(&shared_tar), "county.json");
        write_county_zip(&zip_p5, "P-5", "LOT 5", Some(&shared_tar), "county.json");

        // Build base CAR with P-1, P-3, P-5 and shard_limit = 2.
        let build = |zips: &[&Path], base: Option<(&Path, Cid)>, out: &Path| {
            let names: Vec<String> = (0..zips.len()).map(|i| format!("z{i}")).collect();
            let load = |item: usize| crate::hash::load_property(zips[item], &names[item], &shared);
            let opts = IdentityOptions { fields: &fields, base, priority: None };
            let mut builder = Builder::new(&opts, [("--output-car", out)], &shared, 2).unwrap();
            for (item, name) in names.iter().enumerate() {
                let loaded = load(item).unwrap();
                for (file, entry) in loaded.entries {
                    let archives =
                        entry.archives.keys().map(|r| Cid::try_from(r.as_str())).collect::<Result<Vec<_>, _>>().unwrap();
                    builder
                        .add(
                            Record { schema: &entry.schema, cid: entry.cid, bytes: &entry.bytes, archives, item, name, file },
                            load,
                        )
                        .unwrap();
                }
            }
            builder.write(out, 2, 2, load).unwrap()
        };

        let ((_, base_root), _) = build(&[zip_p1.as_path(), zip_p3.as_path(), zip_p5.as_path()], None, &base_car);
        let base_cid = Cid::try_from(base_root.as_str()).unwrap();

        // Create a single multi-group ZIP holding BOTH P-2 and P-4 sharing the same multi-chunk archive.
        let zip_p2_p4 = dir.path().join("p2_p4.zip");
        let prop2 = serde_json::to_vec(&json!({
            "parcel_identifier": "P-2",
            "property_type": "SingleFamily",
            "property_legal_description_text": "LOT 2"
        }))
        .unwrap();
        let prop4 = serde_json::to_vec(&json!({
            "parcel_identifier": "P-4",
            "property_type": "SingleFamily",
            "property_legal_description_text": "LOT 4"
        }))
        .unwrap();
        let addr = serde_json::to_vec(&json!({ "unnormalized_address": "100 Main St", "county_name": "Lee" })).unwrap();
        let req = serde_json::to_vec(&json!({ "method": "GET", "url": "https://example.com/p" })).unwrap();
        let doc = serde_json::to_vec(&json!({
            "name": "deed",
            "scope": "individual",
            "content_type": "application/pdf",
            "content_encoding": "tar.gz",
            "content": { "/": "./capture.tar.gz" }
        }))
        .unwrap();
        write_test_zip(
            &zip_p2_p4,
            &[
                ("prop2.json", &prop2),
                ("prop4.json", &prop4),
                ("address.json", &addr),
                ("source_req.json", &req),
                ("source_doc.json", &doc),
                ("capture.tar.gz", &shared_tar),
                ("rel_pa2.json", br#"{"from":{"/":"./prop2.json"},"to":{"/":"./address.json"}}"#),
                ("rel_ps2.json", br#"{"from":{"/":"./prop2.json"},"to":{"/":"./source_req.json"}}"#),
                ("rel_pa4.json", br#"{"from":{"/":"./prop4.json"},"to":{"/":"./address.json"}}"#),
                ("rel_ps4.json", br#"{"from":{"/":"./prop4.json"},"to":{"/":"./source_req.json"}}"#),
                ("rel_sd.json", br#"{"from":{"/":"./source_req.json"},"to":{"/":"./source_doc.json"}}"#),
                (
                    "g2.json",
                    br#"{"label":"County","relationships":{"property_has_address":{"/":"./rel_pa2.json"},"property_has_source_http_request":[{"/":"./rel_ps2.json"}],"source_http_request_has_source_document":[{"/":"./rel_sd.json"}]}}"#,
                ),
                (
                    "g4.json",
                    br#"{"label":"County","relationships":{"property_has_address":{"/":"./rel_pa4.json"},"property_has_source_http_request":[{"/":"./rel_ps4.json"}],"source_http_request_has_source_document":[{"/":"./rel_sd.json"}]}}"#,
                ),
            ],
        );

        let ((_, merged_root), counts) = build(&[zip_p2_p4.as_path()], Some((&base_car, base_cid)), &merged_car);
        assert_eq!(counts.total, 5);
        assert_eq!(counts.added, 2);
        assert_eq!(counts.preserved, 3);

        let ((_, fresh_root), _) =
            build(&[zip_p5.as_path(), zip_p2_p4.as_path(), zip_p1.as_path(), zip_p3.as_path()], None, &fresh_car);
        assert_eq!(merged_root, fresh_root);
        assert_eq!(std::fs::read(&merged_car).unwrap(), std::fs::read(&fresh_car).unwrap());
    }
}
