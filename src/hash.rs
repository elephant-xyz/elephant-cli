//! `hash`: give every JSON file a data group reaches its canonical bytes and
//! CID, and pack the result as a hashed ZIP per property, a CSV of data-group
//! CIDs and a county CAR.
//!
//! Bytes and CIDs are those elephant-cli 1.x produced: links
//! `{"/": "./file.json"}` become `{"/": "<cid>"}` depth first, JSON is
//! canonicalised (see `canonical`), and the CAR holds each packed block
//! right before the shard block that lists it, unless it stays where it was in
//! the base of an update (see `Archive::over`). Each eligible data group
//! becomes one block (see `packed`).

use crate::archive;
use crate::canonical::canonical;
use crate::car::{self, Car};
use crate::cids::{self, RAW};
use crate::compressed;
use crate::incremental;
use crate::packages::Gone;
use crate::property::Property;
use crate::space::{hollow, replaceable, stored, target, Output, Space, PAGE};
use crate::validate::{scan, Shared};
use crate::Fail;
use serde_json::{Map, Value};
use std::borrow::Cow;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::File;
use std::io::{BufWriter, Seek, SeekFrom, Write};
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use tempfile::NamedTempFile;

/// The Seed data group schema elephant-cli 1.x hard-coded, next to the manifest's `Seed`.
const SEED: &str = "bafkreif7ywbjxu3s6jfi6ginvmsufeux3cd5eujuivg2y7tmqt2qk4rsoe";
const IMAGES: [&str; 6] = ["png", "jpg", "jpeg", "gif", "svg", "webp"];
/// Records per shard of the data-group index.
pub(crate) const SHARD: usize = 5000;
/// An update keeps its base in place while at most 1 in this many of its bytes are dead or have to be written again.
const SHARE: usize = 10;
/// Packing failures that a run names; a county may have one per property.
const NAMED: usize = 20;

fn image(name: &str) -> bool {
    name.rsplit_once('.').is_some_and(|(_, extension)| IMAGES.contains(&extension.to_lowercase().as_str()))
}

/// One independent record. Seed entries only participate in the ZIP and CSV.
struct Entry {
    schema: String,
    cid: String,
    file: String,
    seed: bool,
    blocks: BTreeMap<String, Vec<u8>>,
    /// Complete tar.gz files by UnixFS root. The ZIP keeps these whole and the CAR stores their blocks.
    archives: BTreeMap<String, Vec<u8>>,
}

#[derive(Default)]
struct Hashed {
    entries: Vec<Entry>,
    property_cid: Option<String>,
    /// Roots that could not be hashed: file name and reason.
    errors: Vec<(String, String)>,
    /// Data groups written packed.
    packed: usize,
    /// Roots that could not be packed, by file name; a Seed is not one of them.
    left: Vec<String>,
    /// The hashed ZIP, put in place after the CAR.
    zip: Option<Output>,
}

struct Work<'a> {
    property: &'a Property,
    /// The files directly in the property that parse, already parsed by `scan`.
    parsed: &'a BTreeMap<String, Value>,
    blocks: BTreeMap<String, Vec<u8>>,
    archives: BTreeMap<String, Vec<u8>>,
    /// The files being hashed, outermost first, to stop a cycle of links.
    open: Vec<String>,
    /// The CID of every JSON file already hashed, by name: a file many relationships link to (a capture's
    /// `source_document`, linked from multiple requests) is read and hashed once.
    done: HashMap<String, String>,
}

#[derive(Clone, Copy)]
enum Field {
    Document,
    Entities,
    IpfsUrl,
    Other,
}

/// Resolve the local links exactly as hash will before naming an entity in a work ledger.
pub fn entity_cid(property: &Property, name: &str) -> Result<String, String> {
    Work::new(property, &BTreeMap::new()).file(&format!("{name}.json"), "")
}

impl<'a> Work<'a> {
    fn new(property: &'a Property, parsed: &'a BTreeMap<String, Value>) -> Self {
        Self { property, parsed, blocks: BTreeMap::new(), archives: BTreeMap::new(), open: Vec::new(), done: HashMap::new() }
    }

    /// The CID a pointer to a file resolves to; a JSON file becomes a block.
    fn file(&mut self, pointer: &str, folder: &str) -> Result<String, String> {
        let name = format!("{folder}{}", pointer.strip_prefix("./").unwrap_or(pointer));
        let json = name.to_lowercase().ends_with(".json");
        if !image(&name) && !json {
            return Err(format!("cannot link {pointer}: only JSON and image files can be linked"));
        }
        if let Some(cid) = self.done.get(&name) {
            return Ok(cid.clone());
        }
        let missing = || format!("ENOENT: no such file or directory, open '{}'", self.property.path(&name));
        let bytes = self.property.read(&name).ok_or_else(missing)?;
        if !json {
            return Ok(cids::of(RAW, &bytes).to_string());
        }
        if self.open.contains(&name) {
            return Err(format!("{name} links back to itself through {}", self.open.join(" -> ")));
        }
        let parsed = self.parsed;
        let value: Cow<'_, Value> = match parsed.get(&name) {
            Some(value) => Cow::Borrowed(value),
            None => Cow::Owned(serde_json::from_slice(&bytes).map_err(|error| format!("{name}: {error}"))?),
        };
        self.open.push(name.clone());
        let folder = name.rsplit_once('/').map_or(String::new(), |(folder, _)| format!("{folder}/"));
        let resolved = self.resolve(&value, Field::Document, &folder)?;
        self.open.pop();
        let cid = self.block(&resolved);
        self.done.insert(name, cid.clone());
        Ok(cid)
    }

    fn block(&mut self, value: &Value) -> String {
        let text = canonical(value);
        let cid = cids::of_json(value, &text).to_string();
        self.blocks.insert(cid.clone(), text.into_bytes());
        cid
    }

    /// Replace file pointers by CIDs, and `ipfs_url` values by `ipfs://` URIs.
    fn resolve(&mut self, value: &Value, field: Field, folder: &str) -> Result<Value, String> {
        match value {
            Value::String(text) if matches!(field, Field::IpfsUrl) => Ok(Value::String(match text {
                text if text.starts_with("ipfs://") => text.clone(),
                text if cids::parses(text) => format!("ipfs://{text}"),
                text if image(text) => format!("ipfs://{}", self.file(text, folder)?),
                text => text.clone(),
            })),
            Value::Array(items) => {
                items.iter().map(|item| self.resolve(item, field, folder)).collect::<Result<_, _>>().map(Value::Array)
            }
            Value::Object(fields) => {
                if let (1, Some(Value::String(pointer))) = (fields.len(), fields.get("/")) {
                    if cids::parses(pointer) {
                        // Rehashing a ZIP must retain the blocks the Seed links to.
                        let name = format!("{pointer}.json");
                        if self.parsed.contains_key(&name) && self.file(&name, "")? != *pointer {
                            return Err(format!("{name} does not match its CID"));
                        }
                        return Ok(value.clone());
                    }
                    let mut link = Map::new();
                    link.insert("/".to_string(), Value::String(self.file(pointer, folder)?));
                    return Ok(Value::Object(link));
                }
                let mut resolved = Map::with_capacity(fields.len());
                let document = match field {
                    Field::Document => archive::pointer(value)?,
                    _ => None,
                };
                if let Some(pointer) = document {
                    let (cid, bytes) = archive::local(self.property, pointer, folder)?;
                    self.archives.entry(cid.clone()).or_insert_with(|| bytes.into_owned());
                    resolved.insert("content".into(), serde_json::json!({"/":cid}));
                }
                for (key, inner) in fields {
                    if document.is_none() || key != "content" {
                        let next = match (field, key.as_str()) {
                            (Field::Document, "entities") => Field::Entities,
                            (Field::Entities, _) => Field::Document,
                            (_, "ipfs_url") => Field::IpfsUrl,
                            _ => Field::Other,
                        };
                        resolved.insert(key.clone(), self.resolve(inner, next, folder)?);
                    }
                }
                Ok(Value::Object(resolved))
            }
            other => Ok(other.clone()),
        }
    }
}

/// Hash one property. `Err` means nothing could be hashed. Pack every eligible non-Seed group.
fn property(property: &Property, shared: &Mutex<Shared>) -> Result<Hashed, String> {
    let found = scan(property, shared)?;
    let seed = shared.lock().expect("shared state").schemas.group("Seed")?;
    let seeded = |cid: &str| cid == SEED || Some(cid) == seed.as_deref();
    let position = found.roots.iter().position(|(_, cid)| seeded(cid));
    // A damaged Seed must not silently change the identity of every other group.
    if position.is_none() {
        for name in &found.names {
            let stem = name.strip_suffix(".json").unwrap_or(name);
            if seeded(stem)
                || found.parsed.get(name).map_or_else(|| stem.eq_ignore_ascii_case("seed"), |value| value["label"] == "Seed")
            {
                return Err(format!("Cannot read the Seed data group in {name}"));
            }
        }
    }
    // The CID of the linked Seed root is the property CID: a packed one would give the property another.
    if let Some((name, _)) = found.roots.iter().find(|(name, cid)| seeded(cid) && found.parsed[name].get("entities").is_some()) {
        return Err(format!("Property CID could not be determined: the Seed data group in {name} is packed"));
    }
    let mut hashed = Hashed {
        property_cid: position.map(|first| crate::canonical::cid(&found.parsed[&found.roots[first].0]).to_string()),
        ..Hashed::default()
    };
    let order = position.into_iter().chain((0..found.roots.len()).filter(|at| Some(*at) != position));
    for at in order {
        let (name, group) = &found.roots[at];
        let value = &found.parsed[name];
        // A root that came packed is written as it is. It has to be final:
        // resolving a pointer inside an entity would change the entity under the CID it is filed by.
        let ready = value.get("entities").is_some();
        let mut work = Work::new(property, &found.parsed);
        work.open.push(name.clone());
        let resolved = work.resolve(value, Field::Document, "").and_then(|resolved| match ready && resolved != *value {
            true => Err("a packed root has to be final, and this one holds a file pointer or an ipfs_url to resolve".to_string()),
            false => Ok(resolved),
        });
        let resolved = match resolved {
            Ok(resolved) => resolved,
            Err(reason) => {
                hashed.errors.push((name.clone(), format!("Processing error: {reason}")));
                continue;
            }
        };
        // The optional Seed root identifies the property. Every other group must pack.
        let cid = if seeded(group) {
            work.block(&resolved)
        } else {
            let packed = if ready {
                crate::packed::encode(&resolved)
            } else {
                let root = work.block(&resolved);
                crate::packed::pack(&root, &work.blocks)
            };
            let (cid, bytes) = match packed {
                Ok(block) => block,
                Err(reason) => {
                    hashed.left.push(name.clone());
                    hashed.errors.push((name.clone(), format!("cannot pack data group: {reason}")));
                    continue;
                }
            };
            work.blocks = BTreeMap::from([(cid.clone(), bytes)]);
            hashed.packed += 1;
            cid
        };
        if Some(at) == position {
            hashed.property_cid = Some(cid.clone());
        }
        hashed.entries.push(Entry {
            schema: group.clone(),
            cid,
            file: name.clone(),
            seed: seeded(group),
            blocks: work.blocks,
            archives: work.archives,
        });
    }
    Ok(hashed)
}

/// Only a single index entry has a common CID for the ZIP's wrapping folder.
/// Multiple standalone groups share a flat set of CID-named blocks, readable by Property::open.
fn zip(file: &Path, property: &Property, hashed: &Hashed, space: &Space) -> Result<Output, String> {
    let prefix = match (&hashed.property_cid, hashed.entries.as_slice()) {
        (Some(cid), _) => format!("{cid}/"),
        (_, [entry]) => format!("{}/", entry.cid),
        _ => String::new(),
    };
    let mut entries: BTreeMap<String, Cow<'_, [u8]>> = hashed
        .entries
        .iter()
        .flat_map(|entry| &entry.blocks)
        .map(|(cid, bytes)| (format!("{prefix}{cid}.json"), Cow::Borrowed(bytes.as_slice())))
        .collect();
    for (cid, bytes) in hashed.entries.iter().flat_map(|entry| &entry.archives) {
        entries.insert(format!("{prefix}{cid}.tar.gz"), Cow::Borrowed(bytes));
    }
    for name in property.names().into_iter().filter(|name| image(name)) {
        let bytes = property.read(&name).ok_or_else(|| format!("cannot read {name}"))?;
        entries.insert(format!("{prefix}{name}"), bytes);
    }
    let failed = |error: &dyn std::fmt::Display| format!("cannot write {}: {error}", file.display());
    // Build in memory and write once because the writer seeks back over every entry it finishes.
    let mut writer = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
    let fixed_epoch = zip::DateTime::from_date_and_time(1980, 1, 1, 0, 0, 0).expect("valid DOS epoch");
    let options = zip::write::SimpleFileOptions::default()
        .compression_method(zip::CompressionMethod::Deflated)
        .last_modified_time(fixed_epoch)
        .unix_permissions(0o644);
    for (name, bytes) in entries {
        writer.start_file(name, options).map_err(|error| failed(&error))?;
        writer.write_all(&bytes).map_err(|error| failed(&error))?;
    }
    let bytes = writer.finish().map_err(|error| failed(&error))?.into_inner();
    space.output(file, &bytes)
}

/// The CAR to write, and whether to compress it.
pub type Target<'a> = (&'a Path, bool);

/// Publish only after all records have agreed on a single schema.
pub(crate) struct Archive<'a> {
    space: &'a Space,
    path: PathBuf,
    out: BufWriter<NamedTempFile>,
    /// For a compressed CAR, the bytes for the next frames.
    frames: Option<Vec<u8>>,
    threads: usize,
    schema: Option<String>,
    pending: Vec<String>,
    /// Blocks that stay where they are in the base (see `over`).
    kept: HashSet<cid::Cid>,
    /// UnixFS blocks already written for this shard.
    written: HashSet<cid::Cid>,
    shards: Vec<String>,
    shard_limit: usize,
    count: u64,
    blocks: u64,
}

fn folder(file: &Path) -> &Path {
    file.parent().filter(|parent| !parent.as_os_str().is_empty()).unwrap_or(Path::new("."))
}

pub(crate) fn linked(cid: &str) -> String {
    format!("{{\"/\":\"{cid}\"}}")
}

/// The JSON of a shard over the linked records.
pub(crate) fn shard(links: &[String]) -> String {
    format!("{{\"groups\":[{}]}}", links.join(","))
}

/// The JSON of the `DataGroupIndex` v2 over the linked shards.
pub(crate) fn index(count: u64, schema: &str, links: &[String]) -> String {
    let shards = links.join(",");
    format!("{{\"count\":{count},\"label\":\"DataGroupIndex\",\"schema\":\"{schema}\",\"shards\":[{shards}],\"version\":2}}")
}

impl<'a> Archive<'a> {
    pub(crate) fn create(to: Target<'_>, space: &'a Space) -> Result<Self, Fail> {
        Self::with_shard_limit(to, SHARD, space)
    }

    pub(crate) fn with_shard_limit(to: Target<'_>, shard_limit: usize, space: &'a Space) -> Result<Self, Fail> {
        std::fs::create_dir_all(folder(to.0))?;
        let file = NamedTempFile::new_in(folder(to.0)).map_err(|error| format!("cannot write {}: {error}", to.0.display()))?;
        let mut archive = Self::on(file, to, shard_limit, space);
        // The root is only known at the end: a placeholder of the same length holds its place.
        archive.header(cids::of(cids::DAG_JSON, b"{}"))?;
        Ok(archive)
    }

    fn on(file: NamedTempFile, (path, compress): Target<'_>, shard_limit: usize, space: &'a Space) -> Self {
        Archive {
            space,
            path: path.to_path_buf(),
            out: BufWriter::new(file),
            frames: compress.then(Vec::new),
            threads: crate::threads(),
            schema: None,
            pending: Vec::new(),
            kept: HashSet::new(),
            written: HashSet::new(),
            shards: Vec::new(),
            shard_limit,
            count: 0,
            blocks: 0,
        }
    }

    /// A CAR that starts as a clone of `base` without the blocks that are not in `keep`, so that only what is new takes
    /// disk space. What it leaves out stays in the file as bytes that no reader looks at, or with `holes` as holes, which
    /// take no disk space. Each copy of a block has to pass `intact`. `None` when that is not possible or would keep more
    /// than a `SHARE` of dead and rewritten bytes.
    pub(crate) fn over(
        base: &Car,
        keep: HashSet<cid::Cid>,
        intact: impl Fn(&cid::Cid, car::Place) -> bool,
        (path, holes): (&Path, bool),
        shard_limit: usize,
        space: &'a Space,
    ) -> Result<Option<Self>, Fail> {
        let Some(slots) = base.slots()? else {
            return Ok(None);
        };
        // The sections to keep, in the uncompressed CAR. Neighbours are one part.
        let (mut parts, mut blocks, mut at): (Vec<car::Place>, _, _) = (Vec::new(), 0, base.start());
        for block in base.blocks() {
            let (cid, place) = block?;
            if keep.contains(&cid) && intact(&cid, place) {
                blocks += 1;
                match parts.last_mut().filter(|part| part.1 == at) {
                    Some(part) => part.1 = place.1,
                    None => parts.push((at, place.1)),
                }
            }
            at = place.1;
        }
        // What each slot after the header keeps.
        let size = slots.last().map_or(0, |slot| slot.place.1);
        let (mut plan, mut start, mut next) = (Vec::new(), base.start(), 0);
        for slot in slots.into_iter().skip(1) {
            let end = start + slot.holds;
            while parts.get(next).is_some_and(|part| part.1 <= start) {
                next += 1;
            }
            let inside = parts[next..].iter().take_while(|part| part.0 < end);
            let pieces: Vec<_> = inside.map(|part| (part.0.max(start), part.1.min(end))).collect();
            plan.push((slot, pieces));
            start = end;
        }
        // The file goes on from the last slot with something to keep, whose bytes join the new ones.
        while plan.last().is_some_and(|(_, pieces)| pieces.is_empty()) {
            plan.pop();
        }
        let Some((tail, pieces)) = plan.pop() else {
            return Ok(None);
        };
        let read = |pieces: &[car::Place]| -> Result<Vec<u8>, Fail> {
            Ok(pieces.iter().map(|piece| base.bytes(*piece)).collect::<Result<Vec<_>, _>>()?.concat())
        };
        let kept = |pieces: &[car::Place]| pieces.iter().map(|piece| piece.1 - piece.0).sum::<usize>();
        let costs = plan.iter().map(|(slot, pieces)| match kept(pieces) == slot.holds {
            true => slot.dead,
            // What is kept can take a little more space than before, in pages of its own.
            false if holes => (kept(pieces) + 2 * PAGE).min(slot.place.1 - slot.place.0),
            false => slot.place.1 - slot.place.0,
        });
        let idle = if holes { base.holes()? } else { 0 };
        // The new index takes about as much as the old one, which is most of what follows.
        let cost = costs.sum::<usize>().saturating_sub(idle) + size - tail.place.0;
        if cost > (size - idle) / SHARE {
            return Ok(None);
        }
        if holes {
            space.room(path, cost as u64)?;
        }
        let Ok(file) = base.clone(folder(path)) else {
            return Ok(None);
        };
        for (slot, pieces) in plan.iter().filter(|(slot, pieces)| kept(pieces) < slot.holds) {
            let Some(bytes) = compressed::patch(&read(pieces)?, slot.place.1 - slot.place.0)? else {
                return Ok(None);
            };
            file.as_file().write_all_at(&bytes, slot.place.0 as u64)?;
            space.wrote(bytes.len() as u64)?;
            if holes && hollow(file.as_file(), (slot.place.0 + bytes.len(), slot.place.1)).is_err() {
                return Ok(None);
            }
        }
        file.as_file().set_len(tail.place.0 as u64)?;
        let mut archive = Self::on(file, (path, true), shard_limit, space);
        archive.out.seek(SeekFrom::End(0))?;
        archive.frames = Some(read(&pieces)?);
        (archive.kept, archive.blocks) = (keep, blocks);
        Ok(Some(archive))
    }

    fn header(&mut self, root: cid::Cid) -> Result<(), Fail> {
        let header = car::header(&[root]);
        Ok(self.out.write_all(&if self.frames.is_some() { compressed::front(&header)? } else { header })?)
    }

    /// Whether the block is in the part of the base that stays.
    pub(crate) fn has(&self, cid: &cid::Cid) -> bool {
        self.kept.contains(cid)
    }

    pub(crate) fn put_block(&mut self, cid: &cid::Cid, bytes: &[u8]) -> Result<(), Fail> {
        if self.has(cid) {
            return Ok(());
        }
        self.blocks += 1;
        let Some(pending) = &mut self.frames else {
            car::put(&mut self.out, cid, bytes)?;
            return Ok(self.space.wrote(bytes.len() as u64)?);
        };
        car::put(pending, cid, bytes)?;
        // At least one frame per thread at a time.
        let full = pending.len() / compressed::PIECE * compressed::PIECE;
        if full >= self.threads * compressed::PIECE {
            let rest = pending.split_off(full);
            let frames = compressed::pack(&std::mem::replace(pending, rest), self.threads)?;
            self.out.write_all(&frames)?;
            self.space.wrote(frames.len() as u64)?;
        }
        Ok(())
    }

    pub(crate) fn mark_written(&mut self, cid: cid::Cid) -> bool {
        self.written.insert(cid)
    }

    fn put(&mut self, json: String) -> Result<String, Fail> {
        let cid = cids::of(cids::DAG_JSON, json.as_bytes());
        self.put_block(&cid, json.as_bytes())?;
        Ok(cid.to_string())
    }

    fn shard(&mut self) -> Result<(), Fail> {
        let shard = self.put(shard(&self.pending))?;
        self.shards.push(shard);
        self.pending.clear();
        self.written.clear();
        Ok(())
    }

    pub(crate) fn record_group(&mut self, cid: &str) -> Result<(), Fail> {
        self.pending.push(linked(cid));
        self.count += 1;
        if self.pending.len() == self.shard_limit {
            self.shard()?;
        }
        Ok(())
    }

    fn add(&mut self, entry: &Entry) -> Result<(), Fail> {
        let Entry { schema, cid, file, blocks, archives, .. } = entry;
        let first = self.schema.get_or_insert_with(|| schema.clone());
        if first != schema {
            return Err(format!(
                "{}: a CAR can contain only one data-group schema, found {first} and {schema}",
                self.path.display()
            )
            .into());
        }
        let bytes = blocks.get(cid).ok_or_else(|| format!("missing packed block {cid} for {file}"))?;
        self.put_block(&cid::Cid::try_from(cid.as_str())?, bytes)?;
        for bytes in archives.values() {
            crate::unixfs::blocks(bytes.as_slice(), |cid, chunk| {
                if self.mark_written(*cid) {
                    self.put_block(cid, chunk)?;
                }
                Ok(())
            })?;
        }
        self.record_group(cid)
    }

    /// Write the last shard and the index, and put the index CID in the header.
    /// Returns the number of blocks in the file and the root.
    pub(crate) fn finish(mut self, schema: &str) -> Result<(u64, String), Fail> {
        if !self.pending.is_empty() {
            self.shard()?;
        }
        let shards: Vec<String> = self.shards.iter().map(|shard| linked(shard)).collect();
        let root = self.put(index(self.count, schema, &shards))?;
        if let Some(pending) = &self.frames {
            self.out.write_all(&compressed::pack(pending, self.threads)?)?;
        }
        self.out.seek(SeekFrom::Start(0))?;
        self.header(cid::Cid::try_from(root.as_str())?)?;
        self.out.flush()?;
        self.space.look()?;
        self.out
            .into_inner()
            .map_err(|e| e.into_error())?
            .persist(&self.path)
            .map_err(|e| format!("cannot write {}: {e}", self.path.display()))?;
        Ok((self.blocks, root))
    }

    pub fn close(mut self) -> Result<(u64, String), Fail> {
        let schema = self.schema.take().ok_or("a CAR requires at least one non-Seed data group")?;
        self.finish(&schema)
    }
}

/// What a `hash` run produced.
#[derive(Default)]
pub struct Outcome {
    pub properties: usize,
    /// Properties that failed entirely or had a root that could not be hashed.
    pub failed: Vec<String>,
    /// `<property>: <file>: <reason>` for everything that went wrong.
    pub errors: Vec<String>,
    pub groups: usize,
    /// Whether the input was a directory of properties.
    pub batch: bool,
    /// Identities for a single input. Batch identities are recorded in the CSV.
    pub property_cid: Option<String>,
    pub group_cids: Vec<String>,
    /// Blocks in the CAR and its root, when one was asked for.
    pub car: Option<(u64, String)>,
    /// Record-level counts when running in identity mode.
    pub records: Option<incremental::Counts>,
    /// The first `NAMED` base records that a later capture replaced, by identity and CIDs.
    pub superseded: Vec<String>,
    /// Data groups written packed.
    pub packed: usize,
    /// Data groups that could not be packed, and `<property>: <file>` for the first `NAMED` of them.
    pub left: usize,
    pub first: Vec<String>,
}

/// Optional identity-mode settings for `hash`.
pub struct IdentityOptions<'a> {
    pub fields: &'a [String],
    pub base: Option<(&'a Path, cid::Cid)>,
    /// The `publication_priority` of the selected data group.
    pub priority: Option<incremental::Priority>,
    pub sources: Sources,
}

/// Which records of the base may lack their source archives, and which leave them behind.
#[derive(Default)]
pub struct Sources {
    pub missing: Option<Gone>,
    pub drop: Option<Gone>,
}

impl Sources {
    /// The CAR is one that is not published as a whole, so it can have holes.
    pub fn partial(&self) -> bool {
        self.missing.is_some() || self.drop.is_some()
    }
}

/// Whether there is one input, the names of the inputs, and each input with its hashed ZIP.
pub type HashInputs = (bool, Vec<String>, Vec<(PathBuf, Option<PathBuf>)>);

/// The names and paths of a list, in the order in which a folder would give ZIPs with these names.
fn listed(list: &Path) -> Result<(Vec<String>, Vec<PathBuf>), Fail> {
    let text = std::fs::read_to_string(list).map_err(|error| format!("cannot read {}: {error}", list.display()))?;
    let mut lines = Vec::new();
    for (at, line) in text.lines().enumerate() {
        // What a folder would leave out must not get lost here without a word.
        let zip =
            |name: &str| name.to_lowercase().ends_with(".zip") && !name.contains(['/', '\\']) && !crate::property::ignored(name);
        let parts = line.split_once('\t').filter(|(name, path)| zip(name) && !path.is_empty());
        lines.push(parts.ok_or_else(|| {
            format!("{} line {}: expected the name of a visible .zip file, a tab and a path", list.display(), at + 1)
        })?);
    }
    if lines.is_empty() {
        return Err(format!("{} names no input", list.display()).into());
    }
    lines.sort_unstable();
    let names = lines.iter().map(|(name, _)| name[..name.len() - ".zip".len()].to_string()).collect();
    let names = crate::property::unique(names, list)?;
    Ok((names, lines.into_iter().map(|(_, path)| PathBuf::from(path)).collect()))
}

/// The inputs of a run that only leaves source archives of its base behind.
pub fn no_inputs() -> HashInputs {
    (false, Vec::new(), Vec::new())
}

/// `list` tells whether `input` is a list of inputs.
pub fn inputs(input: &Path, list: bool, output_zip: Option<&Path>) -> Result<HashInputs, Fail> {
    let (names, children) = match list {
        true => listed(input)?,
        false => {
            let children = crate::property::children(input);
            (crate::property::stems(&children, input)?, children)
        }
    };
    let single = children.is_empty();
    let names = if single { vec![crate::property::stem(input)] } else { names };
    if let Some(zip_dir) = output_zip.filter(|zip_dir| !single && zip_dir.is_file()) {
        return Err(format!(
            "Output ZIP path {} is a file; with a directory input it must be a directory that receives one ZIP per property",
            zip_dir.display()
        )
        .into());
    }
    let items = match single {
        true => vec![(input.to_path_buf(), output_zip.map(Path::to_path_buf))],
        false => children
            .into_iter()
            .zip(&names)
            .map(|(child, name)| (child, output_zip.map(|dir| dir.join(format!("{name}.zip")))))
            .collect(),
    };
    Ok((single, names, items))
}

/// Bytes added to the CAR and taken as a hashed ZIP.
type Sizes = (u64, u64);

fn total(sizes: impl Iterator<Item = Sizes>) -> Sizes {
    sizes.fold((0, 0), |sum, one| (sum.0.saturating_add(one.0), sum.1.saturating_add(one.1)))
}

/// The most bytes a file adds, by its name, its size and its size in a ZIP. The blocks of a packed record
/// and of a chunked source, and the entries of a ZIP, add something to it: its CID wherever it is named,
/// and the chunk CIDs or DEFLATE headers of a large one.
fn adds(name: &str, unpacked: u64, stored: u64, compress: bool) -> Sizes {
    let lower = name.to_lowercase();
    let zip = stored.saturating_add(stored / 2048 + 256);
    // zstd makes a file about as small as the ZIP of the input does.
    let car = if compress { zip } else { unpacked.saturating_add(unpacked / 2048 + 128) };
    match lower.ends_with(".json") || lower.ends_with(".tar.gz") {
        true => (car, zip),
        false if image(name) => (0, zip),
        false => (0, 0),
    }
}

fn held(dir: &Path, compress: bool) -> Sizes {
    let entries = std::fs::read_dir(dir).into_iter().flatten().flatten();
    total(entries.map(|entry| {
        if entry.file_type().is_ok_and(|kind| kind.is_dir()) {
            return held(&entry.path(), compress);
        }
        let bytes = std::fs::metadata(entry.path()).map_or(0, |meta| meta.len());
        adds(&entry.file_name().to_string_lossy(), bytes, bytes, compress)
    }))
}

/// The most bytes one input adds, from file sizes and the ZIP's directory alone. An input that cannot be
/// read counts as empty: reading it later names the reason.
fn most(input: &Path, compress: bool) -> Sizes {
    // Opening a pipe would take its bytes away from the run.
    if input.is_file() {
        let opened = File::open(input).ok().and_then(|file| zip::ZipArchive::new(file).ok());
        return opened.map_or_else(|| held(input, compress), |archive| listed(&archive, compress));
    }
    if input.is_dir() {
        return held(input, compress);
    }
    // A record of a batch archive.
    let opened = crate::property::bytes(input).ok().and_then(|bytes| zip::ZipArchive::new(std::io::Cursor::new(bytes)).ok());
    opened.map_or((0, 0), |archive| listed(&archive, compress))
}

fn listed<R: std::io::Read + Seek>(archive: &zip::ZipArchive<R>, compress: bool) -> Sizes {
    total((0..archive.len()).filter_map(|at| {
        let entry = archive.by_index_data(at).ok()?;
        let name = entry.name().ok().filter(|name| !crate::property::ignored(name))?;
        Some(adds(&name, entry.size(), entry.compressed_size(), compress))
    }))
}

/// Check that the CAR and the hashed ZIPs of the inputs fit next to what is there.
pub fn space(
    keep: u64,
    (_, _, items): &HashInputs,
    output_car: Option<Target<'_>>,
    base: Option<(&Path, bool)>,
    threads: usize,
) -> Result<Space, Fail> {
    if output_car.is_none() && items.iter().all(|(_, to)| to.is_none()) {
        return Space::new(keep, []);
    }
    let compress = output_car.is_some_and(|(_, compress)| compress);
    let sizes = crate::spread(items, threads, |(from, _)| most(from, compress));
    // The kept base blocks are copied, or stay in place in a clone of the base. A base that cannot be read is
    // reported when it is verified. How much a base that loses sources keeps is only known then.
    let base = base.filter(|(base, drops)| base.is_file() && !drops).map(|(base, _)| base);
    let kept = output_car.zip(base).and_then(|((path, _), base)| {
        let car = Car::open(base).ok()?;
        if !compress {
            return Some((car.size(), car.size()));
        }
        let all = stored(&base.metadata().ok()?);
        let dir = folder(path).ancestors().find(|dir| dir.is_dir()).unwrap_or(Path::new("."));
        let stays = car.slots().is_ok_and(|slots| slots.is_some()) && car.clone(dir).is_ok();
        Some((if stays { all / SHARE as u64 } else { all }, all))
    });
    let (part, all) = kept.unwrap_or_default();
    let added = total(sizes.iter().copied()).0;
    let car = output_car.map(|(path, _)| (path.to_path_buf(), added.saturating_add(part)));
    let zips = items.iter().zip(&sizes).filter_map(|((_, to), (_, bytes))| {
        let to = to.as_deref().filter(|to| replaceable(to))?;
        // A link that cannot be followed fails when the ZIP is written.
        Some((target(to).ok()?, *bytes))
    });
    let whole = car.clone().map(|(path, _)| (path, added.saturating_add(all)));
    let mut space = Space::new(keep, car.into_iter().chain(zips))?;
    space.whole = whole;
    Ok(space)
}

fn hash_one((from, to): &(PathBuf, Option<PathBuf>), space: &Space, shared: &Mutex<Shared>) -> Result<Hashed, String> {
    let opened = Property::open(from)?;
    let hashed = property(&opened, shared)?;
    let zip = to.as_ref().map(|to| zip(to, &opened, &hashed, space)).transpose()?;
    Ok(Hashed { zip, ..hashed })
}

/// Hash a single property or every property of a batch directory.
pub fn run(
    inputs: &HashInputs,
    output_csv: &Path,
    output_car: Option<Target<'_>>,
    identity: Option<&IdentityOptions<'_>>,
    space: &Space,
    shared: &Mutex<Shared>,
    threads: usize,
) -> Result<Outcome, Fail> {
    let zips = inputs.2.iter().filter_map(|(_, to)| to.as_deref());
    let mut seen = HashSet::new();
    for path in output_car.map(|(path, _)| path).into_iter().chain([output_csv]).chain(zips).filter(|path| replaceable(path)) {
        let resolved = target(path).map_err(|error| format!("cannot write {}: {error}", path.display()))?;
        if !seen.insert(std::path::absolute(resolved)?) {
            return Err(format!("{} is given for two outputs", path.display()).into());
        }
    }
    if let Some(identity) = identity {
        let output_car = output_car.ok_or("--identity-field requires --output-car")?;
        return run_identity(inputs, output_csv, output_car, identity, space, shared, threads);
    }
    let &(single, ref names, ref items) = inputs;
    let (file, output) = Output::create(output_csv)?;
    let mut csv = BufWriter::new(space.checked(file));
    let mut zips = Vec::new();
    writeln!(csv, "propertyCid,dataGroupCid,dataCid,filePath,uploadedAt")?;
    let mut archive = output_car.map(|to| Archive::create(to, space)).transpose()?;
    let mut outcome = Outcome { properties: names.len(), batch: !single, ..Default::default() };
    let mut done = 0;
    // Each result holds its source archives until written. Keep only one
    // property per worker in memory, preserving the order of the inputs.
    for slice in items.chunks(threads) {
        let results: Vec<Result<Hashed, String>> = crate::spread(slice, threads, |item| hash_one(item, space, shared));
        for result in results {
            let name = &names[done];
            done += 1;
            let hashed = match result {
                Ok(hashed) => hashed,
                Err(reason) if single || space.ended(&reason) => return Err(reason.into()),
                Err(reason) => {
                    outcome.errors.push(format!("{name}: {reason}"));
                    outcome.failed.push(name.clone());
                    continue;
                }
            };
            zips.extend(hashed.zip);
            let owner = hashed.property_cid.as_deref().unwrap_or_default();
            outcome.groups += hashed.entries.len();
            for entry in hashed.entries {
                writeln!(csv, "{owner},{},{},{},", entry.schema, entry.cid, entry.file)?;
                if let Some(archive) = archive.as_mut().filter(|_| !entry.seed) {
                    archive.add(&entry)?;
                }
                if single && hashed.property_cid.is_none() {
                    outcome.group_cids.push(entry.cid);
                }
            }
            if single {
                outcome.property_cid = hashed.property_cid;
            }
            outcome.packed += hashed.packed;
            outcome.left += hashed.left.len();
            let room = NAMED.saturating_sub(outcome.first.len());
            outcome.first.extend(hashed.left.iter().take(room).map(|file| format!("{name}: {file}")));
            outcome.errors.extend(hashed.errors.iter().map(|(file, reason)| format!("{name}: {file}: {reason}")));
            if !hashed.errors.is_empty() {
                outcome.failed.push(name.clone());
            }
        }
    }
    csv.flush()?;
    space.look()?;
    if let Some(archive) = archive.filter(|a| a.count > 0 || outcome.failed.is_empty()) {
        outcome.car = Some(archive.close()?);
    }
    zips.into_iter().chain([output]).try_for_each(Output::commit)?;
    Ok(outcome)
}

pub(crate) fn load_property(path: &Path, name: &str, shared: &Mutex<Shared>) -> Result<incremental::Loaded, String> {
    let opened = Property::open(path).map_err(|reason| format!("{name}: input changed between passes: {reason}"))?;
    let hashed = property(&opened, shared).map_err(|reason| format!("{name}: input changed between passes: {reason}"))?;
    if let Some((file, reason)) = hashed.errors.first() {
        return Err(format!("{name}: input changed between passes: {file}: {reason}"));
    }
    let mut entries = HashMap::new();
    for mut entry in hashed.entries {
        if entry.seed {
            continue;
        }
        let bytes = entry
            .blocks
            .remove(&entry.cid)
            .ok_or_else(|| format!("{name}: missing packed block {} for {}", entry.cid, entry.file))?;
        let cid = cid::Cid::try_from(entry.cid.as_str()).map_err(|error| format!("{name}: {error}"))?;
        entries.insert(cid, incremental::Materialized { bytes, archives: entry.archives });
    }
    Ok(incremental::Loaded { name: name.to_owned(), entries })
}

/// Fail when an output would replace the base or another output. All their folders exist by now, so this also sees
/// paths such as `missing/../base.car`.
fn apart<'a>(base: Option<&'a Path>, outputs: impl Iterator<Item = &'a Path>) -> Result<(), Fail> {
    let mut seen = HashSet::new();
    for path in base.into_iter().chain(outputs).filter(|path| replaceable(path)) {
        let to = target(path)?;
        if !seen.insert(folder(&to).canonicalize()?.join(to.file_name().unwrap_or_default())) {
            return Err(format!("{} is the same file as --base-car or another output", path.display()).into());
        }
    }
    Ok(())
}

/// Fail-safe identity-keyed CAR build: any invalid input, identity error, identity with different facts,
/// or schema mismatch aborts before persisting the output CAR or CSV.
fn run_identity(
    &(single, ref names, ref items): &HashInputs,
    output_csv: &Path,
    output_car: Target<'_>,
    identity: &IdentityOptions<'_>,
    space: &Space,
    shared: &Mutex<Shared>,
    threads: usize,
) -> Result<Outcome, Fail> {
    let outputs = [("--output-car", output_car.0), ("--output-csv", output_csv)]
        .into_iter()
        .chain(items.iter().filter_map(|(_, to)| to.as_deref().map(|path| ("--output-zip", path))));
    let mut builder = incremental::Builder::new(identity, outputs, shared, threads)?;
    // Fail before Pass 1 (and any --output-zip writes) if --output-car's directory is not writable.
    drop(crate::temporary(output_car.0).map_err(|error| format!("cannot write {}: {error}", output_car.0.display()))?);
    let (file, output) = Output::create(output_csv)?;
    let mut csv = BufWriter::new(space.checked(file));
    let mut zips = Vec::new();
    writeln!(csv, "propertyCid,dataGroupCid,dataCid,filePath,uploadedAt")?;
    let load_item = |item: usize| load_property(&items[item].0, &names[item], shared);
    let mut outcome = Outcome { properties: names.len(), batch: !single, ..Default::default() };
    let mut done = 0;
    for slice in items.chunks(threads) {
        let results: Vec<Result<Hashed, String>> = crate::spread(slice, threads, |item| hash_one(item, space, shared));
        for result in results {
            let item = done;
            let name = &names[item];
            done += 1;
            let hashed = result.map_err(|reason| format!("{name}: {reason}"))?;
            if let Some((file, reason)) = hashed.errors.first() {
                return Err(format!("{name}: {file}: {reason}").into());
            }
            zips.extend(hashed.zip);
            let owner = hashed.property_cid.as_deref().unwrap_or_default();
            outcome.groups += hashed.entries.len();
            for entry in hashed.entries {
                writeln!(csv, "{owner},{},{},{},", entry.schema, entry.cid, entry.file)?;
                if !entry.seed {
                    let bytes = entry
                        .blocks
                        .get(&entry.cid)
                        .ok_or_else(|| format!("missing packed block {} for {}", entry.cid, entry.file))?;
                    let cid = cid::Cid::try_from(entry.cid.as_str())?;
                    builder.add(
                        &entry.schema,
                        cid,
                        bytes,
                        &entry.archives,
                        item,
                        &format!("{name}: {}", entry.file),
                        load_item,
                    )?;
                }
                if single && hashed.property_cid.is_none() {
                    outcome.group_cids.push(entry.cid);
                }
            }
            if single {
                outcome.property_cid = hashed.property_cid;
            }
            outcome.packed += hashed.packed;
        }
    }
    csv.flush()?;
    outcome.superseded = builder.superseded.iter().take(NAMED).cloned().collect();
    let zipped = items.iter().filter_map(|(_, to)| to.as_deref());
    apart(identity.base.map(|(base, _)| base), [output_car.0, output_csv].into_iter().chain(zipped))?;
    let (car, counts) = builder.finish(output_car, space, threads, load_item)?;
    zips.into_iter().chain([output]).try_for_each(Output::commit)?;
    outcome.car = Some(car);
    outcome.records = Some(counts);
    Ok(outcome)
}
