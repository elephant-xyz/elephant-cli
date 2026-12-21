//! Incremental and identity-keyed county CAR building.
//!
//! Recovers a deterministic identity tuple from each packed record's `entities`,
//! optionally loads and verifies a baseline `DataGroupIndex` v2 CAR, validates
//! uniqueness across base and batch, spills only new blocks to a temporary file
//! so large batches stay in bounded memory, reuses verified base blocks directly
//! from mmap, and emits a compact, deterministic `DataGroupIndex` v2 CAR sorted
//! by identity.

use crate::archive;
use crate::car::{Car, Index, Place};
use crate::cids::{self, DAG_JSON, RAW};
use crate::hash::{Archive, SHARD};
use crate::packed;
use crate::unixfs::{self, DAG_PB};
use crate::validate::Shared;
use crate::Fail;
use cid::Cid;
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::borrow::Cow;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fmt;
use std::fs::File;
use std::io::{BufWriter, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

const UNIXFS_CHUNK: usize = 262_144;
/// The Seed data group schema elephant-cli 1.x hard-coded.
const SEED: &str = "bafkreif7ywbjxu3s6jfi6ginvmsufeux3cd5eujuivg2y7tmqt2qk4rsoe";

/// Summary counts for an identity-mode CAR build.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Counts {
    pub total: u64,
    pub added: u64,
    pub updated: u64,
    pub unchanged: u64,
    pub preserved: u64,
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
pub fn extract_identity(packed: &Value, fields: &[String]) -> Result<IdentityKey, String> {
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

/// Check whether `bytes` SHA-256 hash matches `cid`.
fn intact(cid: &Cid, bytes: &[u8]) -> bool {
    let hash = cid.hash();
    hash.code() == 0x12 && hash.digest() == Sha256::digest(bytes).as_slice()
}

/// Canonicalize a path even when its final filename does not exist yet.
fn resolve_path(path: &Path) -> PathBuf {
    if let Ok(canon) = path.canonicalize() {
        return canon;
    }
    let abs = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
    match (abs.parent().and_then(|p| p.canonicalize().ok()), abs.file_name()) {
        (Some(parent), Some(name)) => parent.join(name),
        _ => abs,
    }
}

/// Check that `--output-car` does not point to the same file as `--base-car`.
pub fn check_distinct_paths(base_car: &Path, output_car: &Path) -> Result<(), Fail> {
    if resolve_path(base_car) == resolve_path(output_car) {
        return Err(format!(
            "--output-car ({}) must not point to the same file as --base-car ({})",
            output_car.display(),
            base_car.display()
        )
        .into());
    }
    Ok(())
}

/// Verified baseline `DataGroupIndex` v2 CAR kept memory-mapped for zero-copy block reuse.
struct BaseCar {
    car: Car,
    /// Only blocks that were reached from the expected root and passed SHA-256 verification.
    verified: HashMap<Cid, Place>,
}

/// Bounded-memory temporary store for newly hashed blocks before final sorted CAR emission.
struct Staging {
    writer: BufWriter<File>,
    len: u64,
    blocks: HashMap<Cid, (u64, usize)>,
}

impl Staging {
    fn new() -> Result<Self, Fail> {
        Ok(Self { writer: BufWriter::new(tempfile::tempfile()?), len: 0, blocks: HashMap::new() })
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

    fn into_reader(mut self) -> Result<StagedReader, Fail> {
        self.writer.flush()?;
        let file = self.writer.into_inner().map_err(|e| e.into_error())?;
        Ok(StagedReader { file, blocks: self.blocks })
    }
}

struct StagedReader {
    file: File,
    blocks: HashMap<Cid, (u64, usize)>,
}

impl StagedReader {
    fn read<'a>(&mut self, cid: &Cid, buf: &'a mut Vec<u8>) -> Result<&'a [u8], Fail> {
        let (offset, size) = *self.blocks.get(cid).ok_or_else(|| format!("missing staged block {cid}"))?;
        buf.resize(size, 0);
        self.file.seek(SeekFrom::Start(offset))?;
        self.file.read_exact(buf)?;
        Ok(buf.as_slice())
    }
}

struct BlockSource<'a> {
    base: Option<&'a BaseCar>,
    staged: StagedReader,
}

impl<'a> BlockSource<'a> {
    fn read<'b>(&mut self, cid: &Cid, buf: &'b mut Vec<u8>) -> Result<Cow<'b, [u8]>, Fail>
    where
        'a: 'b,
    {
        if let Some(base) = self.base {
            if let Some(place) = base.verified.get(cid) {
                return Ok(Cow::Borrowed(base.car.bytes(*place)));
            }
        }
        Ok(Cow::Borrowed(self.staged.read(cid, buf)?))
    }
}

struct RecordRef {
    cid: Cid,
    /// Individual source archive UnixFS root CIDs in sorted CID string order.
    archives: Vec<Cid>,
}

struct VerifiedRecord {
    key: IdentityKey,
    cid: Cid,
    place: Place,
    label: String,
    archives: Vec<Cid>,
}

/// Load and verify a baseline `DataGroupIndex` v2 CAR against `expected_root`:
/// exact root CID, full referenced block integrity and completeness (root, shards,
/// packed records, UnixFS source trees), valid packed structure, schema consistency,
/// and unique non-ambiguous identities.
fn load_base(
    path: &Path,
    expected_root: Cid,
    fields: &[String],
    shared: &Mutex<Shared>,
    threads: usize,
) -> Result<(BaseCar, String, BTreeMap<IdentityKey, RecordRef>), Fail> {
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
    if !intact(&expected_root, root_bytes) {
        return Err(format!("base CAR root block {expected_root} bytes do not hash to its CID").into());
    }
    let root_value: Value =
        serde_json::from_slice(root_bytes).map_err(|error| format!("base CAR root {expected_root} is not JSON: {error}"))?;
    if root_value["label"] != "DataGroupIndex" {
        return Err(format!("base CAR root {expected_root} must be a DataGroupIndex v2 archive").into());
    }
    let index = Index::read(&root_value).map_err(|error| format!("base CAR root {expected_root}: {error}"))?;
    let seed_schema = shared.lock().expect("shared state").schemas.group("Seed")?;
    if index.schema == SEED || Some(index.schema.as_str()) == seed_schema.as_deref() {
        return Err(format!("base CAR schema {} cannot be Seed", index.schema).into());
    }

    // Verify all shard blocks and collect listed group CIDs.
    let mut group_cids = Vec::with_capacity(usize::try_from(index.count).unwrap_or(0));
    for shard_cid in &index.shards {
        let shard_place = *raw_index.get(shard_cid).ok_or_else(|| format!("base CAR is missing shard block {shard_cid}"))?;
        let shard_bytes = car.bytes(shard_place);
        if !intact(shard_cid, shard_bytes) {
            return Err(format!("base CAR shard block {shard_cid} bytes do not hash to its CID").into());
        }
        let shard_value: Value =
            serde_json::from_slice(shard_bytes).map_err(|error| format!("base CAR shard {shard_cid} is not JSON: {error}"))?;
        let groups = Index::groups(&shard_value).map_err(|error| format!("base CAR shard {shard_cid}: {error}"))?;
        group_cids.extend(groups);
    }
    if group_cids.len() as u64 != index.count {
        return Err(format!("base CAR index declares {} records but shards hold {}", index.count, group_cids.len()).into());
    }

    // Locate every listed packed record block before parallel verification.
    let mut located: Vec<(Cid, Place)> = Vec::with_capacity(group_cids.len());
    for group_cid in &group_cids {
        let place = *raw_index.get(group_cid).ok_or_else(|| format!("base CAR is missing packed record block {group_cid}"))?;
        located.push((*group_cid, place));
    }

    // Verify packed record integrity, structure, identity, and source links in parallel batches.
    let mut verified: HashMap<Cid, Place> = HashMap::with_capacity(located.len());
    let mut records: BTreeMap<IdentityKey, RecordRef> = BTreeMap::new();
    let mut label_schemas: HashMap<String, Option<String>> = HashMap::new();
    let mut source_roots: Vec<Cid> = Vec::new();
    let mut seen_source_roots: HashSet<Cid> = HashSet::new();

    for batch in located.chunks(1 << 12) {
        let checked: Vec<Result<VerifiedRecord, String>> = crate::spread(batch, threads, |(cid, place)| {
            let bytes = car.bytes(*place);
            if cid.codec() != DAG_JSON {
                return Err(format!("base CAR record {cid} is not a dag-json block"));
            }
            if bytes.len() > packed::LIMIT {
                return Err(format!("base CAR record {cid} exceeds the {}-byte packed block limit", packed::LIMIT));
            }
            if !intact(cid, bytes) {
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
            let key = extract_identity(&value, fields).map_err(|reason| format!("base CAR record {cid}: {reason}"))?;
            let mut archives: BTreeMap<String, Cid> = BTreeMap::new();
            for entity in value["entities"].as_object().into_iter().flat_map(|e| e.values()) {
                if archive::individual(entity) {
                    let root = archive::require_link(entity)
                        .map_err(|error| format!("base CAR record {cid}: {error}"))?
                        .ok_or_else(|| format!("base CAR record {cid}: individual source missing content link"))?;
                    archive::member(entity).map_err(|error| format!("base CAR record {cid}: {error}"))?;
                    archives.insert(root.to_string(), root);
                }
            }
            Ok(VerifiedRecord { key, cid: *cid, place: *place, label, archives: archives.into_values().collect() })
        });
        for item in checked {
            let record = item?;
            let mapped = match label_schemas.get(&record.label) {
                Some(cached) => cached.clone(),
                None => {
                    let resolved = shared.lock().expect("shared state").schemas.group(&record.label)?;
                    label_schemas.insert(record.label.clone(), resolved.clone());
                    resolved
                }
            };
            if mapped.as_deref() != Some(index.schema.as_str()) {
                return Err(format!(
                    "base CAR record {} has label '{}' which does not match index schema {}",
                    record.cid, record.label, index.schema
                )
                .into());
            }
            if records.contains_key(&record.key) {
                return Err(format!("duplicate identity ({}) in base CAR", record.key).into());
            }
            for root in &record.archives {
                if seen_source_roots.insert(*root) {
                    source_roots.push(*root);
                }
            }
            verified.insert(record.cid, record.place);
            records.insert(record.key, RecordRef { cid: record.cid, archives: record.archives });
        }
    }

    // Walk every referenced UnixFS source tree for structural completeness, then verify SHA-256 in parallel.
    let mut unixfs_to_hash: Vec<(Cid, Place)> = Vec::new();
    let mut unixfs_seen: HashSet<Cid> = HashSet::new();
    for root in &source_roots {
        let mut total_bytes: usize = 0;
        let mut pending = vec![(*root, 0usize)];
        while let Some((cid, depth)) = pending.pop() {
            let place = *raw_index
                .get(&cid)
                .ok_or_else(|| format!("base CAR is missing referenced source block {cid} (under {root})"))?;
            let bytes = car.bytes(place);
            match cid.codec() {
                RAW => {
                    if bytes.len() > UNIXFS_CHUNK {
                        return Err(format!("base CAR source block {cid} exceeds the {UNIXFS_CHUNK}-byte chunk limit").into());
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
            if unixfs_seen.insert(cid) {
                unixfs_to_hash.push((cid, place));
            }
        }
    }
    for batch in unixfs_to_hash.chunks(1 << 14) {
        let bad: Vec<Cid> = crate::spread(batch, threads, |(cid, place)| (!intact(cid, car.bytes(*place))).then_some(*cid))
            .into_iter()
            .flatten()
            .collect();
        if let Some(cid) = bad.first() {
            return Err(format!("base CAR source block {cid} bytes do not hash to its CID").into());
        }
        for (cid, place) in batch {
            verified.insert(*cid, *place);
        }
    }

    Ok((BaseCar { car, verified }, index.schema, records))
}

/// Accumulates identity-keyed packed records (optionally over a verified baseline CAR)
/// and emits a deterministic, compact County CAR.
pub struct Builder {
    fields: Vec<String>,
    base: Option<BaseCar>,
    schema: Option<String>,
    records: BTreeMap<IdentityKey, RecordRef>,
    batch_seen: HashSet<IdentityKey>,
    staging: Staging,
    counts: Counts,
}

impl Builder {
    pub fn new(
        fields: Vec<String>,
        base: Option<(&Path, Cid)>,
        output_car: &Path,
        shared: &Mutex<Shared>,
        threads: usize,
    ) -> Result<Self, Fail> {
        let (base_car, schema, records) = match base {
            Some((path, expected_root)) => {
                check_distinct_paths(path, output_car)?;
                let (loaded, schema, records) = load_base(path, expected_root, &fields, shared, threads)?;
                (Some(loaded), Some(schema), records)
            }
            None => (None, None, BTreeMap::new()),
        };
        Ok(Self {
            fields,
            base: base_car,
            schema,
            records,
            batch_seen: HashSet::new(),
            staging: Staging::new()?,
            counts: Counts::default(),
        })
    }

    fn base_has(&self, cid: &Cid) -> bool {
        self.base.as_ref().is_some_and(|base| base.verified.contains_key(cid))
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
        let key = extract_identity(&value, &self.fields).map_err(|reason| format!("{origin}: {reason}"))?;
        if !self.batch_seen.insert(key.clone()) {
            return Err(format!("duplicate identity ({key}) in input batch at {origin}").into());
        }
        match self.records.get(&key) {
            Some(existing) if existing.cid == cid => {
                self.counts.unchanged += 1;
                return Ok(());
            }
            Some(_) => self.counts.updated += 1,
            None => self.counts.added += 1,
        }
        if !self.base_has(&cid) {
            self.staging.put(cid, packed_bytes)?;
        }
        let mut archive_roots = Vec::with_capacity(archives.len());
        for (root_str, tar_bytes) in archives {
            let root = Cid::try_from(root_str.as_str())?;
            let base = self.base.as_ref();
            let staging = &mut self.staging;
            unixfs::blocks(tar_bytes.as_slice(), |block_cid, chunk| {
                if base.is_some_and(|loaded| loaded.verified.contains_key(block_cid)) {
                    return Ok(());
                }
                staging.put(*block_cid, chunk)
            })?;
            archive_roots.push(root);
        }
        self.records.insert(key, RecordRef { cid, archives: archive_roots });
        Ok(())
    }

    pub fn finish(self, output_car: &Path) -> Result<((u64, String), Counts), Fail> {
        self.finish_with_shard_limit(output_car, SHARD)
    }

    fn finish_with_shard_limit(mut self, output_car: &Path, shard_limit: usize) -> Result<((u64, String), Counts), Fail> {
        let schema = self.schema.take().ok_or("a CAR requires at least one non-Seed data group")?;
        if self.batch_seen.is_empty() || self.records.is_empty() {
            return Err("a CAR requires at least one non-Seed data group".into());
        }
        let staged = self.staging.into_reader()?;
        let mut source = BlockSource { base: self.base.as_ref(), staged };
        let mut writer = Archive::with_shard_limit(output_car, shard_limit)?;
        let mut buf = Vec::new();
        for record in self.records.values() {
            let bytes = source.read(&record.cid, &mut buf)?;
            writer.put_block(&record.cid, &bytes)?;
            for archive_root in &record.archives {
                emit_unixfs(archive_root, &mut source, &mut writer)?;
            }
            writer.record_group(&record.cid.to_string())?;
        }
        let written = writer.close_with_schema(&schema)?;
        self.counts.total = self.records.len() as u64;
        self.counts.preserved = self.counts.total.saturating_sub(self.counts.added + self.counts.updated + self.counts.unchanged);
        Ok((written, self.counts))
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
                let children = unixfs::links(&bytes).map_err(|err| format!("{cid}: {err}"))?;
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
                writer.put_block(&cid, &bytes)?;
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::canonical::canonical;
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
        let key = extract_identity(&packed, &fields).unwrap();
        assert_eq!(
            key,
            IdentityKey(vec![IdentityAtom::Int(-42), IdentityAtom::Int(i128::from(u64::MAX)), IdentityAtom::Str("AbC".into())])
        );

        let diff_case = json!({
            "entities": { "a": { "code": "AbC" }, "b": { "code": "abc" } },
            "label": "County",
            "relationships": {}
        });
        assert!(extract_identity(&diff_case, &["code".to_string()]).is_err());

        let int_vs_str = json!({
            "entities": { "a": { "id": 7 }, "b": { "id": "7" } },
            "label": "County",
            "relationships": {}
        });
        assert!(extract_identity(&int_vs_str, &["id".to_string()]).is_err());
    }

    #[test]
    fn compacts_records_across_multi_shard_boundaries() {
        let dir = tempfile::TempDir::new().unwrap();
        let out = dir.path().join("multi.car");
        let schema = "bafkreia6tjziby3upxmidymud5iusd32urrztslgrudkwysc7ydmxoekuq";
        let mut builder = Builder {
            fields: vec!["id".to_string()],
            base: None,
            schema: None,
            records: BTreeMap::new(),
            batch_seen: HashSet::new(),
            staging: Staging::new().unwrap(),
            counts: Counts::default(),
        };
        for id in [5i64, 1, 4, 2, 3] {
            let val = json!({ "entities": { "e": { "id": id } }, "label": "County", "relationships": {} });
            let text = canonical(&val);
            let cid = cids::of_json(&val, &text);
            builder.add(schema, cid, text.as_bytes(), &BTreeMap::new(), "test").unwrap();
        }
        let ((_, root), counts) = builder.finish_with_shard_limit(&out, 2).unwrap();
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
