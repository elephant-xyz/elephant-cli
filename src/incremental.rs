//! Incremental and identity-keyed county CAR building.
//!
//! Recovers a deterministic identity tuple from each packed record's `entities`,
//! optionally loads and verifies a baseline `DataGroupIndex` v2 CAR, keeps one
//! record per identity, spills only new blocks alongside the output CAR so large
//! batches stay in bounded memory, reuses verified base blocks directly from
//! mmap, and emits a compact, deterministic `DataGroupIndex` v2 CAR sorted by
//! identity. With a `Priority`, an identity keeps the record of its preferred
//! source, whatever order the records come in.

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
use std::fs::File;
use std::io::{BufWriter, Read, Seek, SeekFrom, Write};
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
    /// The place all linked and embedded request hosts in a packed record agree on, or why there is none.
    fn place(&self, packed: &Value) -> Result<usize, String> {
        let mut requests: BTreeSet<&str> = BTreeSet::new();
        for (key, relation) in relations(packed) {
            let (from, to) = key.split_once("_has_").unwrap_or_default();
            let ends = [(from, &relation["from"]), (to, &relation["to"])];
            requests.extend(
                ends.iter().filter(|(class, _)| *class == "source_http_request").map(|(_, cid)| cid.as_str().unwrap_or_default()),
            );
        }
        let mut found: Option<(usize, String)> = None;
        let entities = &packed["entities"];
        let linked = requests.into_iter().map(|cid| &entities[cid]);
        // Earlier schemas store the request directly on the entity. Check both forms
        // together so an unlisted or conflicting host cannot be masked by a link.
        let embedded =
            entities.as_object().into_iter().flat_map(|map| map.values()).filter_map(|entity| entity.get("source_http_request"));
        for request in linked.chain(embedded) {
            let url = request["url"].as_str().unwrap_or_default();
            let invalid = "a source_http_request has no valid http(s) url";
            let parsed = crate::assemble::validate_http_url(url, "").map_err(|_| invalid)?;
            let host = parsed.host_str().ok_or(invalid)?.to_owned();
            let place = self
                .entries
                .iter()
                .position(|entry| entry.hosts.contains(&host) && entry.path.as_deref().is_none_or(|path| path == parsed.path()))
                .ok_or_else(|| format!("the publication priority of {} does not list source host {host}", self.label))?;
            match &found {
                Some((known, other)) if *known != place => {
                    return Err(format!("source hosts {other} and {host} have different places in the publication priority"));
                }
                _ => found = Some((place, host)),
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

/// Bounded-memory temporary store for newly hashed blocks alongside `--output-car`.
struct Staging {
    writer: BufWriter<File>,
    len: u64,
    blocks: HashMap<Cid, (u64, usize)>,
}

impl Staging {
    fn new(output_car: &Path) -> Result<Self, Fail> {
        let file = crate::temporary(output_car)
            .map_err(|error| format!("cannot create staging file for {}: {error}", output_car.display()))?
            .into_file();
        Ok(Self { writer: BufWriter::new(file), len: 0, blocks: HashMap::new() })
    }

    fn put(&mut self, cid: Cid, bytes: &[u8]) -> Result<(), Fail> {
        if self.blocks.contains_key(&cid) {
            return Ok(());
        }
        let offset = self.len;
        self.writer.write_all(bytes)?;
        self.len += bytes.len() as u64;
        self.blocks.insert(cid, (offset, bytes.len()));
        Ok(())
    }

    fn read<'a>(&mut self, cid: &Cid, buf: &'a mut Vec<u8>) -> Result<&'a [u8], Fail> {
        let (offset, size) = *self.blocks.get(cid).ok_or_else(|| format!("missing staged block {cid}"))?;
        buf.resize(size, 0);
        self.writer.seek(SeekFrom::Start(offset))?;
        self.writer.get_mut().read_exact(buf)?;
        // The next block is appended.
        self.writer.seek(SeekFrom::Start(self.len))?;
        Ok(buf.as_slice())
    }
}

struct BlockSource<'a> {
    base: Option<&'a BaseCar>,
    staged: &'a mut Staging,
}

impl<'a> BlockSource<'a> {
    fn read<'b>(&mut self, cid: &Cid, buf: &'b mut Vec<u8>) -> Result<&'b [u8], Fail>
    where
        'a: 'b,
    {
        if let Some(base) = self.base {
            if let Some(place) = base.verified.get(cid) {
                return Ok(base.car.bytes(*place));
            }
        }
        self.staged.read(cid, buf)
    }
}

struct RecordRef {
    cid: Cid,
    /// Individual source archive UnixFS root CIDs in sorted CID string order.
    archives: Vec<Cid>,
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
            let copy = RecordRef { cid: record.cid, archives: record.archives };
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

/// Accumulates identity-keyed packed records (optionally over a verified baseline CAR)
/// and emits a deterministic, compact County CAR.
pub struct Builder {
    fields: Vec<String>,
    priority: Option<Priority>,
    base: Option<BaseCar>,
    schema: Option<String>,
    /// The record the base keeps for each identity.
    records: BTreeMap<IdentityKey, (Tier, RecordRef)>,
    /// The record the input keeps for each identity and tier: a conflict within a tier shows whatever outranks it.
    batch: BTreeMap<(IdentityKey, Tier), RecordRef>,
    staging: Staging,
    duplicates: u64,
    outranked: u64,
}

impl Builder {
    pub fn new<'a>(
        identity: &IdentityOptions<'_>,
        output_car: &Path,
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
            staging: Staging::new(output_car)?,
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

    pub fn add(
        &mut self,
        schema: &str,
        cid: Cid,
        packed_bytes: &[u8],
        archives: &BTreeMap<String, Vec<u8>>,
        origin: &str,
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
        let record = RecordRef { cid, archives: roots };
        if let Some(held) = self.batch.get(&slot) {
            let mut buf = Vec::new();
            let bytes = BlockSource { base: self.base.as_ref(), staged: &mut self.staging }.read(&held.cid, &mut buf)?;
            same_facts(bytes, packed_bytes).map_err(|reason| {
                format!("duplicate identity ({}) in input batch at {origin}: records {} and {cid} {reason}", slot.0, held.cid)
            })?;
            self.duplicates += 1;
            if held.rank() <= record.rank() {
                return Ok(());
            }
        }
        self.batch.insert(slot, record);
        // The base already holds this record and its sources.
        if self.base.as_ref().is_some_and(|base| base.verified.contains_key(&cid)) {
            return Ok(());
        }
        self.staging.put(cid, packed_bytes)?;
        for tar_bytes in archives.values() {
            let base = self.base.as_ref();
            let staging = &mut self.staging;
            unixfs::blocks(tar_bytes.as_slice(), |block_cid, chunk| {
                if base.is_some_and(|loaded| loaded.verified.contains_key(block_cid)) {
                    return Ok(());
                }
                staging.put(*block_cid, chunk)
            })?;
        }
        Ok(())
    }

    pub fn finish(self, output_car: &Path) -> Result<((u64, String), Counts), Fail> {
        self.write(output_car, SHARD)
    }

    fn write(mut self, output_car: &Path, shard_limit: usize) -> Result<((u64, String), Counts), Fail> {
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

        let mut source = BlockSource { base: self.base.as_ref(), staged: &mut self.staging };
        let mut writer = Archive::with_shard_limit(output_car, shard_limit)?;
        let mut buf = Vec::new();
        for (_, record) in self.records.values() {
            let bytes = source.read(&record.cid, &mut buf)?;
            writer.put_block(&record.cid, bytes)?;
            for archive_root in &record.archives {
                emit_unixfs(archive_root, &mut source, &mut writer)?;
            }
            writer.record_group(&record.cid.to_string())?;
        }
        Ok((writer.finish(&schema)?, counts))
    }
}

/// Emit all UnixFS blocks under `root` in bottom-up level order (leaves first, ending with `root`),
/// matching `unixfs::blocks` and deduplicating within the current shard.
fn emit_unixfs(root: &Cid, source: &mut BlockSource<'_>, writer: &mut Archive) -> Result<(), Fail> {
    let mut levels: Vec<Vec<Cid>> = vec![vec![*root]];
    let mut buf = Vec::new();
    while let Some(current) = levels.last() {
        let mut next = Vec::new();
        for cid in current {
            if cid.codec() == DAG_PB {
                let bytes = source.read(cid, &mut buf)?;
                let children = unixfs::links(bytes).map_err(|err| format!("{cid}: {err}"))?;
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
                let bytes = source.read(&cid, &mut buf)?;
                writer.put_block(&cid, bytes)?;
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
            staging: Staging::new(&out).unwrap(),
            duplicates: 0,
            outranked: 0,
        };
        for id in [5i64, 1, 4, 2, 3] {
            let val = json!({ "entities": { "e": { "id": id } }, "label": "County", "relationships": {} });
            let text = canonical(&val);
            let cid = cids::of_json(&val, &text);
            builder.add(schema, cid, text.as_bytes(), &BTreeMap::new(), "test").unwrap();
        }
        let ((_, root), counts) = builder.write(&out, 2).unwrap();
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
}
