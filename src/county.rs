//! `validate <county.car>`: prove a county archive before its root is registered.
//!
//! Six checks: block bytes hash to their CIDs (integrity), the single root is
//! a `DataGroupIndex` or legacy `CountyIndex` (root), every shard entry resolves (index), every link
//! below the root resolves (graph), every data group validates against its
//! schema (lexicon), and every block is reachable from the root (orphans).
//!
//! The file is read start to end twice and never indexed as a whole. The
//! first read hashes every block. The second cuts the file into segments at
//! the shard blocks and checks each shard against the segment before it and
//! the segment after it: `hash --output-car` writes a shard's blocks right
//! before the shard block, and a gateway export (`?format=car`) writes them
//! right after. A link that leaves those two segments is looked up in an
//! index of the whole file, built on first use; that is the slow path.

use crate::car::{Car, Index, Place};
use crate::cids::{DAG_JSON, RAW};
use crate::lexicon::{self, Group, Lexicon};
use crate::packages::Gone;
use crate::packed;
use crate::report::{Report, Row};
use crate::schemas::Schemas;
use crate::Fail;
use cid::Cid;
use serde_json::Value;
use std::borrow::Cow;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::Path;
use std::sync::{Arc, OnceLock};

pub const CHECKS: [&str; 6] = ["integrity", "root", "index", "graph", "lexicon", "orphans"];
/// Default ceiling on distinct `archive_ipfs_url` values across a county CAR (`0` disables).
/// Bulk counties share a handful of county-wide archives; exceeding this catches accidental
/// 1-IPFS-object-per-property misuse of `scope: "archive"`.
pub const DEFAULT_MAX_ARCHIVE_URIS: u64 = 1000;
const INTEGRITY: usize = 0;
const ROOT: usize = 1;
const INDEX: usize = 2;
const GRAPH: usize = 3;
const LEXICON: usize = 4;
const ORPHANS: usize = 5;

#[derive(Default)]
pub struct Summary {
    pub root: Option<Cid>,
    pub blocks: u64,
    pub properties: u64,
    pub groups: u64,
    /// Blocks looked up by CID because they are stored away from the shard
    /// that links to them; 0 for the two layouts described above.
    pub lookups: u64,
    pub errors: [u64; 6],
    /// Records of `Limits::gone` that lack a source archive, by their package.
    pub without_sources: BTreeMap<String, u64>,
}

/// What a check allows or expects.
pub struct Limits {
    /// 0 allows any number.
    pub max_archive_uris: u64,
    pub expected_root: Option<Cid>,
    /// The packages whose records may lack their source archives.
    pub gone: Option<Gone>,
}

/// A Bloom filter of every CID in the file, one bit per 16 bytes of file. It
/// says for certain that a block is absent, so a link to a missing block is
/// settled without an index of the whole file.
struct Bloom {
    bits: Vec<u8>,
    size: u64,
}

impl Bloom {
    fn new(bytes: u64) -> Bloom {
        let size = (bytes / 16).clamp(1 << 20, 1 << 32);
        Bloom { bits: vec![0; (size as usize).div_ceil(8)], size }
    }

    fn spots(&self, cid: &Cid) -> [u64; 8] {
        let digest = cid.hash().digest();
        std::array::from_fn(|cut| {
            (0..4).fold(0u64, |sum, step| {
                let at = (cut * 4 + step) % digest.len().max(1);
                sum * 256 + u64::from(digest.get(at).copied().unwrap_or(0))
            }) % self.size
        })
    }

    fn has(&self, cid: &Cid) -> bool {
        self.spots(cid).iter().all(|spot| self.bits[(spot / 8) as usize] & (1 << (spot % 8)) != 0)
    }

    /// Adds the CID; true when the filter already had it.
    fn add(&mut self, cid: &Cid) -> bool {
        let had = self.has(cid);
        for spot in self.spots(cid) {
            self.bits[(spot / 8) as usize] |= 1 << (spot % 8);
        }
        had
    }
}

/// The blocks between two shard blocks, by CID.
type Segment = HashMap<Cid, Place>;

enum Found {
    /// In one of the two segments held for the shard being checked.
    Near(Place),
    /// Elsewhere in the file, found through the index of the whole file.
    Far(Place),
    Absent,
}

/// The blocks a check may read. Shared by the threads that check properties.
struct View<'a> {
    car: &'a Car,
    previous: &'a Segment,
    current: &'a Segment,
    top: (Cid, Place),
    bloom: &'a Bloom,
    index: &'a OnceLock<Segment>,
}

impl View<'_> {
    fn near(&self, cid: &Cid) -> Option<Place> {
        let place = self.current.get(cid).or_else(|| self.previous.get(cid));
        place.or_else(|| (*cid == self.top.0).then_some(&self.top.1)).copied()
    }

    fn bytes(&self, place: Place) -> Cow<'_, [u8]> {
        self.car.bytes(place).expect("the first read unpacked every block")
    }

    fn find(&self, cid: &Cid) -> Found {
        if let Some(place) = self.near(cid) {
            return Found::Near(place);
        }
        if !self.bloom.has(cid) {
            return Found::Absent;
        }
        let index = self.index.get_or_init(|| {
            eprintln!(
                "warning: block {cid} is not stored next to the shard that links to it; indexing the whole file to look blocks up by CID, which is slower and takes more memory"
            );
            let mut index = Segment::new();
            for (cid, place) in self.car.blocks().flatten() {
                index.entry(cid).or_insert(place);
            }
            index
        });
        match index.get(cid) {
            Some(place) => Found::Far(*place),
            None => Found::Absent,
        }
    }
}

/// The CID a dag-json link `{"/": "<cid>"}` points at.
fn link(value: &Value) -> Option<Cid> {
    let object = value.as_object()?;
    if object.len() != 1 {
        return None;
    }
    Cid::try_from(object.get("/")?.as_str()?).ok()
}

/// Every link in a value, in document order.
fn links(value: &Value, into: &mut Vec<Cid>) {
    if let Some(cid) = link(value) {
        into.push(cid);
        return;
    }
    match value {
        Value::Array(items) => items.iter().for_each(|item| links(item, into)),
        Value::Object(fields) => fields.values().for_each(|item| links(item, into)),
        _ => {}
    }
}

/// Follow both metadata links and the chunk links of an archived source.
fn children(cid: &Cid, bytes: &[u8], into: &mut Vec<Cid>) -> Result<Option<Value>, String> {
    into.clear();
    match cid.codec() {
        RAW => (),
        crate::unixfs::DAG_PB => into.extend(crate::unixfs::links(bytes)?),
        DAG_JSON => {
            let value = serde_json::from_slice(bytes).map_err(|_| "block is not dag-json")?;
            links(&value, into);
            return Ok(Some(value));
        }
        codec => return Err(format!("unsupported codec 0x{codec:x}")),
    }
    Ok(None)
}

struct Entry {
    /// The property CID, or a standalone group's own root CID (`group_cid`).
    property: Cid,
    groups: Vec<(String, Cid)>,
}

/// What checking one shard entry found, for the main thread to merge.
#[derive(Default)]
struct Checked {
    reached: Vec<Cid>,
    far: Vec<Cid>,
    /// Links to blocks that are not in the file, with the block that links to each.
    dangling: Vec<(Cid, Cid)>,
    flagged: Vec<(Cid, String)>,
    rows: Vec<Row>,
    validated: u64,
    /// Distinct `archive_ipfs_url` values seen in `scope: "archive"` `source_document` entities.
    archives: HashSet<String>,
    /// UnixFS roots and the member names their source documents require.
    sources: Vec<(Cid, &'static str)>,
    /// The package of each record that may lack a source archive and does.
    without: Vec<String>,
}

/// Check one shard entry and collect its source links for the whole shard to verify.
fn property(
    (groups, gone): (&HashMap<String, Arc<Group>>, Option<&Gone>),
    view: &View,
    shard: &Cid,
    item: &Value,
    entry: Option<&Entry>,
    times: usize,
    packed_only: bool,
) -> Checked {
    let mut found = Checked::default();
    let mut seen = HashSet::new();
    let mut values: HashMap<Cid, Value> = HashMap::new();
    let mut stack = Vec::new();
    let mut below = Vec::new();
    links(item, &mut below);
    stack.extend(below.iter().map(|to| (*to, *shard)));
    while let Some((cid, from)) = stack.pop() {
        if seen.contains(&cid) {
            continue;
        }
        let place = match view.find(&cid) {
            Found::Near(place) => place,
            Found::Far(place) => {
                found.far.push(cid);
                place
            }
            Found::Absent => {
                found.dangling.push((cid, from));
                continue;
            }
        };
        seen.insert(cid);
        found.reached.push(cid);
        // A raw block has no links. To unpack a compressed one takes time.
        if cid.codec() == RAW {
            continue;
        }
        let bytes = view.bytes(place);
        match children(&cid, &bytes, &mut below) {
            Ok(value) => {
                stack.extend(below.iter().map(|to| (*to, cid)));
                if let Some(value) = value {
                    if packed_only
                        && (bytes.len() > packed::LIMIT || !crate::cids::dag_json(&value) || packed::extra_links(&value))
                    {
                        found.flagged.push((cid, "packed record must be DAG-JSON up to 2 MiB without extra links".to_string()));
                    }
                    values.insert(cid, value);
                }
            }
            Err(message) => found.flagged.push((cid, message)),
        }
    }
    let source = |pointer: &str| -> Result<Cow<'_, Value>, String> {
        let Ok(cid) = Cid::try_from(pointer) else {
            return Err(format!(
                "Failed to resolve pointer - not a valid CID and no base directory provided for relative path: {pointer}"
            ));
        };
        if let Some(value) = values.get(&cid) {
            return Ok(Cow::Borrowed(value));
        }
        let (Found::Near(place) | Found::Far(place)) = view.find(&cid) else {
            return Err(format!("block {pointer} is not in the car"));
        };
        let bytes = view.bytes(place);
        let value =
            serde_json::from_slice(&bytes).unwrap_or_else(|_| Value::String(String::from_utf8_lossy(&bytes).into_owned()));
        if crate::archive::individual(&value) {
            return Err(format!("individual source {cid} must be a dag-json block"));
        }
        Ok(Cow::Owned(value))
    };
    // Once per listing: an index that names a shard twice holds its properties twice.
    for entry in entry.into_iter().flat_map(|entry| std::iter::repeat_n(entry, times)) {
        let mut rows = Vec::new();
        let name = entry.property.to_string();
        for (schema, data) in &entry.groups {
            let row = |path: &str, message: String| Row {
                property: name.clone(),
                group: schema.clone(),
                file: data.to_string(),
                path: path.to_string(),
                message,
                ..Row::default()
            };
            let Some(value) = values.get(data) else {
                let message = match view.find(data) {
                    Found::Absent => "data-group root is not in the car",
                    _ => "data-group root is not a dag-json block",
                };
                found.rows.push(row("lexicon", message.to_string()));
                continue;
            };
            if packed_only && !value["entities"].is_object() {
                found.rows.push(row("lexicon", "DataGroupIndex requires a packed data group".into()));
                continue;
            }
            let group = &groups[schema];
            let (packing, checked) = packed::validate(group, value, &source);
            found.rows.extend(packing.into_iter().map(|(path, message)| row(&path, message)));
            match checked {
                None if matches!(**group, Group::Invalid) => {
                    found.rows.push(row("lexicon", format!("schema {schema} is not a valid data group schema")));
                }
                None => found.rows.push(row("lexicon", format!("could not load schema {schema}"))),
                Some(errors) => {
                    found.validated += 1;
                    rows.extend(errors.into_iter().map(|error| Row { value: error.value, ..row(&error.path, error.message) }));
                }
            }
        }
        found.rows.extend(lexicon::filter(rows));
    }
    for cid in &found.reached {
        let Some(value) = values.get(cid) else { continue };
        // A record without a usable date is held to have its sources.
        let gone = gone.and_then(|gone| gone.of(value).ok().flatten());
        let mut without = HashSet::new();
        for doc in crate::archive::documents(value) {
            if doc["scope"] == "archive" {
                if let Some(uri) = doc["archive_ipfs_url"].as_str().filter(|uri| !uri.is_empty()) {
                    found.archives.insert(uri.to_string());
                }
            } else if crate::archive::individual(doc) {
                let Some(root) = link(&doc["content"]) else { continue };
                if gone.is_some() && matches!(view.find(&root), Found::Absent) {
                    without.insert(root);
                }
                match crate::archive::member(doc) {
                    Ok(member) => found.sources.push((root, member)),
                    Err(message) => found.flagged.push((*cid, message)),
                }
            }
        }
        if let Some(name) = gone.filter(|_| !without.is_empty()) {
            found.dangling.retain(|(to, from)| from != cid || !without.contains(to));
            found.sources.retain(|(root, _)| !without.contains(root));
            found.without.push(name);
        }
    }
    found
}

/// What the main thread keeps across the whole file.
struct Check<'a> {
    schema: Option<String>,
    report: &'a mut Report,
    errors: [u64; 6],
    twins: &'a HashSet<Cid>,
    /// Links to blocks that are not in the file: the block a graph walk found
    /// linking to each, or nothing once the index check has reported it.
    absent: HashMap<Cid, Option<Cid>>,
    order: Vec<Cid>,
    flagged: HashSet<Cid>,
    /// Blocks written more than once that a walk has reached.
    met: HashSet<Cid>,
    /// Blocks reached through the index of the whole file.
    far: HashSet<Cid>,
    /// Blocks no walk has reached so far: orphans when the file ends.
    loose: HashSet<Cid>,
    candidates: Vec<Cid>,
    properties: u64,
    groups: u64,
    /// Distinct `archive_ipfs_url` values across all `scope: "archive"` `source_document` entities.
    archives: HashSet<String>,
    gone: Option<&'a Gone>,
    without: BTreeMap<String, u64>,
}

impl Check<'_> {
    fn write(&mut self, check: usize, row: Row) -> Result<(), Fail> {
        self.errors[check] += 1;
        self.report.write(&row)
    }

    fn note(&mut self, check: usize, file: &str, message: String) -> Result<(), Fail> {
        self.listed(check, ("", ""), file, message)
    }

    /// A finding about what a shard lists: `listed` names the property and the data group.
    fn listed(&mut self, check: usize, listed: (&str, &str), file: &str, message: String) -> Result<(), Fail> {
        let (property, group) = (listed.0.to_string(), listed.1.to_string());
        self.write(
            check,
            Row { property, group, file: file.to_string(), path: CHECKS[check].to_string(), message, ..Row::default() },
        )
    }

    /// Whether the linked block is in the file. A missing one is an index
    /// finding when a shard lists it (`listed` names the property and the data
    /// group); a graph walk only notes it for the end.
    fn resolve(&mut self, view: &View, to: &Cid, from: &Cid, listed: Option<(&str, &str)>) -> Result<bool, Fail> {
        match view.find(to) {
            Found::Near(_) => return Ok(true),
            Found::Far(_) => {
                self.far.insert(*to);
                return Ok(true);
            }
            Found::Absent => {}
        }
        let known = self.absent.contains_key(to);
        if !known {
            self.order.push(*to);
        }
        let Some((property, group)) = listed else {
            if !known {
                self.absent.insert(*to, Some(*from));
            }
            return Ok(false);
        };
        if !known || self.absent[to].is_some() {
            self.absent.insert(*to, None);
            self.listed(INDEX, (property, group), &from.to_string(), format!("link {to} is not in the car"))?;
        }
        Ok(false)
    }

    fn flag(&mut self, cid: &Cid, message: String) -> Result<(), Fail> {
        if self.flagged.insert(*cid) {
            self.note(GRAPH, &cid.to_string(), message)?;
        }
        Ok(())
    }

    fn reach(&mut self, cid: Cid, seen: &mut HashSet<Cid>) {
        if self.twins.contains(&cid) {
            self.met.insert(cid);
        }
        self.loose.remove(&cid);
        seen.insert(cid);
    }

    /// Follow every link below `start`; each block reached lands in `seen`.
    fn walk(&mut self, view: &View, start: (Cid, Cid), seen: &mut HashSet<Cid>) -> Result<(), Fail> {
        let mut stack = vec![start];
        let mut found = Vec::new();
        while let Some((cid, from)) = stack.pop() {
            if seen.contains(&cid) || !self.resolve(view, &cid, &from, None)? {
                continue;
            }
            self.reach(cid, seen);
            if let Found::Near(place) | Found::Far(place) = view.find(&cid) {
                match children(&cid, &view.bytes(place), &mut found) {
                    Ok(_) => stack.extend(found.iter().map(|to| (*to, cid))),
                    Err(message) => self.flag(&cid, message)?,
                }
            }
        }
        Ok(())
    }

    /// Read one shard's entries, reporting every malformed piece under index.
    fn entries(&mut self, view: &View, shard: &Cid, body: Option<&Value>) -> Result<Vec<Option<Entry>>, Fail> {
        if let Some(schema) = self.schema.clone() {
            let groups = match Index::groups(body.unwrap_or(&Value::Null)) {
                Ok(groups) => groups,
                Err(message) => {
                    self.note(INDEX, &shard.to_string(), message.to_owned())?;
                    return Ok(Vec::new());
                }
            };
            let mut entries = Vec::with_capacity(groups.len());
            for data in groups {
                self.resolve(view, &data, shard, Some((&data.to_string(), &schema)))?;
                entries.push(Some(Entry { property: data, groups: vec![(schema.clone(), data)] }));
            }
            return Ok(entries);
        }
        let Some(listed) = body.and_then(|body| body.get("properties")).and_then(Value::as_array) else {
            self.note(INDEX, &shard.to_string(), "shard must decode to {\"properties\": [...]}".to_string())?;
            return Ok(Vec::new());
        };
        let mut entries = Vec::with_capacity(listed.len());
        for item in listed {
            // A property is listed by property_cid; a standalone group by group_cid, its own root.
            let keys = (item.get("property_cid").and_then(link), item.get("group_cid").and_then(link));
            let pointers = item.get("data_groups").and_then(Value::as_object);
            let (property, seeded) = match keys {
                (Some(property), None) => (property, true),
                (None, Some(group)) => (group, false),
                _ => {
                    self.note(
                        INDEX,
                        &shard.to_string(),
                        "shard entry must hold one property_cid or group_cid link and a data_groups object".to_string(),
                    )?;
                    entries.push(None);
                    continue;
                }
            };
            let Some(pointers) = pointers else {
                self.note(
                    INDEX,
                    &shard.to_string(),
                    "shard entry must hold one property_cid or group_cid link and a data_groups object".to_string(),
                )?;
                entries.push(None);
                continue;
            };
            if !seeded && (pointers.len() != 1 || pointers.values().any(|pointer| link(pointer) != Some(property))) {
                self.note(
                    INDEX,
                    &shard.to_string(),
                    format!("shard entry for group_cid {property} must list exactly that data group in data_groups"),
                )?;
            }
            let name = property.to_string();
            self.resolve(view, &property, shard, Some((&name, "")))?;
            let mut groups = Vec::with_capacity(pointers.len());
            for (schema, pointer) in pointers {
                let Some(data) = link(pointer) else {
                    self.listed(INDEX, (&name, schema), &shard.to_string(), format!("data_groups.{schema} must be a link"))?;
                    continue;
                };
                self.resolve(view, &data, shard, Some((&name, schema)))?;
                groups.push((schema.clone(), data));
            }
            entries.push(Some(Entry { property, groups }));
        }
        Ok(entries)
    }

    /// Check one shard: its entries, every link below it, and each property's
    /// data groups. Returns the blocks its walk reached.
    fn shard(
        &mut self,
        view: &View,
        lexicon: &mut Lexicon,
        schemas: &mut Schemas,
        cid: &Cid,
        times: usize,
        threads: usize,
    ) -> Result<HashSet<Cid>, Fail> {
        let top = view.top.0;
        let body: Option<Value> = view.near(cid).and_then(|place| serde_json::from_slice(&view.bytes(place)).ok());
        // Once per listing, as in `property`; the entries are the same each time.
        let mut entries = Vec::new();
        for _ in 0..times {
            entries = self.entries(view, cid, body.as_ref())?;
        }
        self.properties += (entries.iter().flatten().count() * times) as u64;
        let mut groups = HashMap::new();
        for (schema, _) in entries.iter().flatten().flat_map(|entry| &entry.groups) {
            if !groups.contains_key(schema) {
                groups.insert(schema.clone(), lexicon.group(schema, schemas)?);
            }
        }
        let context = (&groups, self.gone);
        let field = if self.schema.is_some() { "groups" } else { "properties" };
        let items = body.as_ref().and_then(|body| body.get(field)).and_then(Value::as_array);
        let listed = items.map_or(&[][..], Vec::as_slice);
        // Last entry first: the order of one depth-first walk from the shard block.
        let work: Vec<(&Value, Option<&Entry>)> = listed.iter().zip(entries.iter().map(Option::as_ref)).rev().collect();
        let checked = crate::spread(&work, threads, |(item, entry)| {
            property(context, view, cid, item, *entry, times, self.schema.is_some())
        });
        let mut sources = Vec::new();
        let mut seen = HashSet::new();
        for found in checked {
            for (to, from) in found.dangling {
                if let std::collections::hash_map::Entry::Vacant(slot) = self.absent.entry(to) {
                    slot.insert(Some(from));
                    self.order.push(to);
                }
            }
            for (block, message) in found.flagged {
                self.flag(&block, message)?;
            }
            self.far.extend(found.far);
            for block in found.reached {
                self.reach(block, &mut seen);
            }
            self.groups += found.validated;
            self.archives.extend(found.archives);
            sources.extend(found.sources);
            for name in found.without {
                *self.without.entry(name).or_default() += 1;
            }
            for row in found.rows {
                self.write(LEXICON, row)?;
            }
        }
        // Check each expectation once. A CID gets one finding, so keep the same first
        // error regardless of worker order or whether the metadata was packed.
        sources.sort_unstable();
        sources.dedup();
        // In file order, because the sources in one frame of a compressed CAR are unpacked together.
        sources.sort_by_key(|(root, _)| match view.find(root) {
            Found::Near(place) | Found::Far(place) => place,
            Found::Absent => (0, 0),
        });
        let errors = crate::spread(&sources, threads, |(root, member)| {
            let mut read = Vec::new();
            let file = crate::unixfs::read(root, |key| match view.find(key) {
                Found::Near(place) | Found::Far(place) => {
                    // Small blocks share their pages with others, and go with the shard.
                    if place.1 - place.0 >= 1 << 16 {
                        view.car.ahead(place);
                        read.push(place);
                    }
                    view.car.bytes(place).map(Some)
                }
                Found::Absent => Ok(None),
            });
            read.into_iter().for_each(|place| view.car.done(place));
            file.and_then(|bytes| crate::archive::check(member, &bytes)).err().map(|message| (*root, message))
        });
        let mut errors: Vec<_> = errors.into_iter().flatten().collect();
        errors.sort_by_key(|(root, _)| *root);
        for (root, message) in errors {
            self.flag(&root, message)?;
        }
        // The shard block itself and any link it holds outside its entries.
        if items.is_some() {
            let mut other = Vec::new();
            for (key, field) in body.as_ref().and_then(Value::as_object).into_iter().flatten() {
                if key != field {
                    links(field, &mut other);
                }
            }
            for to in other.iter().rev() {
                self.walk(view, (*to, *cid), &mut seen)?;
            }
            self.reach(*cid, &mut seen);
        }
        // A shard that does not decode is flagged here.
        self.walk(view, (*cid, top), &mut seen)?;
        Ok(seen)
    }

    /// Let go of a segment after both shards next to it were checked. A block
    /// neither walk reached is an orphan unless another walk reaches it: an
    /// earlier walk can only have done so through the index or a second copy,
    /// and a later walk takes it back out.
    fn release(&mut self, segment: &Segment, seen: [&HashSet<Cid>; 2]) {
        for cid in segment.keys() {
            let reached = seen[0].contains(cid) || seen[1].contains(cid) || self.met.contains(cid) || self.far.contains(cid);
            if !reached && self.loose.insert(*cid) {
                self.candidates.push(*cid);
            }
        }
    }
}

struct Head {
    root: Cid,
    shards: Vec<Option<Cid>>,
    declared: Option<f64>,
}

/// Check the county index block at the single CAR root.
fn head(roots: &[Cid], bytes: Option<&[u8]>, expected_root: Option<Cid>, check: &mut Check) -> Result<Option<Head>, Fail> {
    if roots.len() != 1 {
        let listed = roots.iter().map(Cid::to_string).collect::<Vec<_>>().join(" ");
        check.note(ROOT, &listed, format!("expected exactly one root, found {}", roots.len()))?;
        return Ok(None);
    }
    let root = roots[0];
    if let Some(expected) = expected_root.filter(|expected| *expected != root) {
        check.note(ROOT, &root.to_string(), format!("CAR root {root} does not match --expected-root {expected}"))?;
        return Ok(None);
    }
    if root.codec() != DAG_JSON {
        check.note(ROOT, &root.to_string(), "root must be a dag-json block".to_string())?;
        return Ok(None);
    }
    let index: Option<Value> = bytes.and_then(|bytes| serde_json::from_slice(bytes).ok());
    let Some(index) = index.filter(|index| index.is_object() || index.is_array()) else {
        let message = if bytes.is_some() { "root block is not dag-json" } else { "root block is not in the car" };
        check.note(ROOT, &root.to_string(), message.to_string())?;
        return Ok(None);
    };
    if index["label"] == "DataGroupIndex" {
        let index = match Index::read(&index) {
            Ok(index) => index,
            Err(message) => {
                check.note(ROOT, &root.to_string(), message.to_string())?;
                return Ok(None);
            }
        };
        check.schema = Some(index.schema);
        return Ok(Some(Head { root, shards: index.shards.into_iter().map(Some).collect(), declared: Some(index.count as f64) }));
    }
    let listed = index.get("shards").and_then(Value::as_array);
    let shards: Vec<Option<Cid>> = listed.into_iter().flatten().map(link).collect();
    let declared = index.get("properties").and_then(Value::as_f64);
    let shape = [
        (index.get("label").and_then(Value::as_str) == Some("CountyIndex"), "label must be \"CountyIndex\""),
        (index.get("version").and_then(Value::as_f64) == Some(1.0), "version must be 1"),
        (declared.is_some(), "properties must be a number"),
        (listed.is_some() && shards.iter().all(Option::is_some), "shards must be an array of links"),
    ];
    for (ok, message) in shape {
        if !ok {
            check.note(ROOT, &root.to_string(), message.to_string())?;
        }
    }
    Ok(Some(Head { root, shards, declared }))
}

/// The CIDs among `blocks` whose bytes do not hash to them, checked on `threads` cores.
fn broken(car: &Car, blocks: &[(Cid, Place)], threads: usize) -> Result<Vec<Cid>, Fail> {
    // Together, the blocks that start in the same MiB of the file.
    let runs: Vec<_> = blocks.chunk_by(|(_, a), (_, b)| a.0 >> 20 == b.0 >> 20).collect();
    let altered = crate::spread(&runs, threads, |run| {
        let (from, to) = (run[0].1 .0, run[run.len() - 1].1 .1);
        car.ahead((from, to));
        let mut altered = Vec::new();
        for (cid, place) in *run {
            if !crate::cids::intact(cid, &car.bytes(*place)?) {
                altered.push(*cid);
            }
        }
        car.done((from, to));
        Ok(altered)
    });
    Ok(altered.into_iter().collect::<Result<Vec<_>, Fail>>()?.concat())
}

pub fn validate(
    file: &Path,
    schemas: &mut Schemas,
    report: &mut Report,
    threads: usize,
    limits: &Limits,
) -> Result<Summary, Fail> {
    let Limits { max_archive_uris, expected_root, .. } = *limits;
    // With an expected root the caller can recover a corrupt cached CAR.
    // A malformed header or block is a finding. I/O and schema failures
    // still propagate as operational errors, so they never trigger recovery.
    let mut malformed = |error: Fail| -> Result<Summary, Fail> {
        if expected_root.is_none() || error.is::<std::io::Error>() {
            return Err(error);
        }
        report.write(&Row {
            file: file.display().to_string(),
            path: CHECKS[INTEGRITY].into(),
            message: error.to_string(),
            ..Row::default()
        })?;
        let mut summary = Summary::default();
        summary.errors[INTEGRITY] = 1;
        Ok(summary)
    };
    let mut car = match Car::open(file) {
        Ok(car) => car,
        Err(error) => return malformed(error),
    };
    car.sync();
    let roots = car.roots.clone();
    let mut bloom = Bloom::new(car.size());
    let mut twins = HashSet::new();

    // First read: hash every block, note every CID, find the county index.
    let mut blocks = 0u64;
    let mut top = None;
    let mut altered = Vec::new();
    let mut batch: Vec<(Cid, Place)> = Vec::new();
    let mut all = car.blocks();
    loop {
        let next = match all.next().transpose() {
            Ok(next) => next,
            Err(error) => return malformed(error),
        };
        if let Some((cid, place)) = next {
            blocks += 1;
            if bloom.add(&cid) {
                twins.insert(cid);
            }
            if roots.len() == 1 && cid == roots[0] {
                top.get_or_insert(place);
            }
            batch.push((cid, place));
        }
        // Few enough bytes that the frames of a compressed CAR are still unpacked.
        if batch.len() == 1 << 16 || batch.last().is_some_and(|(_, last)| last.1 - batch[0].1 .0 >= 1 << 26) || next.is_none() {
            match broken(&car, &batch, threads) {
                Ok(found) => altered.extend(found),
                Err(error) => return malformed(error),
            }
            batch.clear();
        }
        if next.is_none() {
            break;
        }
    }
    let mut check = Check {
        report,
        errors: [0; 6],
        twins: &twins,
        absent: HashMap::new(),
        order: Vec::new(),
        flagged: HashSet::new(),
        met: HashSet::new(),
        far: HashSet::new(),
        loose: HashSet::new(),
        candidates: Vec::new(),
        schema: None,
        properties: 0,
        groups: 0,
        archives: HashSet::new(),
        gone: limits.gone.as_ref(),
        without: BTreeMap::new(),
    };
    for cid in altered {
        check.note(INTEGRITY, &cid.to_string(), "block bytes do not hash to their cid".to_string())?;
    }
    let mut summary = Summary { root: (roots.len() == 1).then(|| roots[0]), blocks, ..Summary::default() };
    let Some(head) = head(&roots, top.map(|place| car.bytes(place)).transpose()?.as_deref(), expected_root, &mut check)? else {
        summary.errors = check.errors;
        return Ok(summary);
    };
    let top = (head.root, top.unwrap_or_default());

    // Second read: a shard is checked once the segments on both sides of its block are known.
    let mut lexicon = Lexicon::new();
    let index = OnceLock::new();
    let mut waiting: HashSet<Cid> = head.shards.iter().flatten().copied().collect();
    let times = |shard: &Cid| head.shards.iter().filter(|listed| **listed == Some(*shard)).count();
    let mut done = HashSet::new();
    let mut pending: Option<Cid> = None;
    let mut previous = Segment::new();
    let mut current = Segment::new();
    let mut last = HashSet::new();
    // Where the segments start in the file.
    let mut starts = (0, 0);
    for block in car.blocks() {
        let (cid, place) = block?;
        // A second copy in the same segment adds nothing.
        current.entry(cid).or_insert(place);
        if !waiting.remove(&cid) {
            continue;
        }
        if let Some(shard) = pending {
            let view = View { car: &car, previous: &previous, current: &current, top, bloom: &bloom, index: &index };
            let seen = check.shard(&view, &mut lexicon, schemas, &shard, times(&shard), threads)?;
            check.release(&previous, [&last, &seen]);
            last = seen;
            done.insert(shard);
            car.done(starts);
        }
        starts = (starts.1, place.1);
        previous = std::mem::take(&mut current);
        pending = Some(cid);
    }
    let view = View { car: &car, previous: &previous, current: &current, top, bloom: &bloom, index: &index };
    let mut seen = HashSet::new();
    if let Some(shard) = pending {
        seen = check.shard(&view, &mut lexicon, schemas, &shard, times(&shard), threads)?;
        done.insert(shard);
    }
    // The whole file went by without these shard blocks.
    for shard in head.shards.iter().flatten() {
        if waiting.contains(shard) {
            check.resolve(&view, shard, &head.root, Some(("", "")))?;
        }
    }
    // The index itself and anything else it links to.
    seen.extend(done);
    check.walk(&view, (head.root, head.root), &mut seen)?;
    check.release(&previous, [&last, &seen]);
    check.release(&current, [&seen, &seen]);
    car.done((starts.0, car.size() as usize));
    if let Some(declared) = head.declared.filter(|declared| *declared != check.properties as f64) {
        check.note(
            INDEX,
            &head.root.to_string(),
            format!(
                "index declares {declared} {} but shards hold {}",
                if check.schema.is_some() { "groups" } else { "properties" },
                check.properties
            ),
        )?;
    }
    for cid in std::mem::take(&mut check.order) {
        if let Some(from) = check.absent[&cid] {
            check.note(GRAPH, &from.to_string(), format!("link {cid} is not in the car"))?;
        }
    }
    for cid in std::mem::take(&mut check.candidates) {
        if check.loose.contains(&cid) {
            check.note(ORPHANS, &cid.to_string(), "block is not reachable from the root".to_string())?;
        }
    }
    if max_archive_uris > 0 && check.archives.len() as u64 > max_archive_uris {
        check.write(
            LEXICON,
            Row {
                file: head.root.to_string(),
                path: "archive_ipfs_url".to_string(),
                message: format!(
                    "archive references {} distinct archive_ipfs_url values, over --max-archive-uris {max_archive_uris}; use scope \"individual\" for per-parcel captures instead of separate IPFS objects",
                    check.archives.len()
                ),
                ..Row::default()
            },
        )?;
    }
    summary.properties = check.properties;
    summary.groups = check.groups;
    summary.lookups = check.far.len() as u64;
    summary.errors = check.errors;
    summary.without_sources = check.without;
    Ok(summary)
}
