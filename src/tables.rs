//! `export-tables`: turn a validated county CAR into Parquet tables, one per
//! lexicon class, one per relationship type and a `properties` table from the
//! index, plus a `tables.json` recording every part by CID.
//!
//! Which table a block belongs to comes from the schemas, never from a file
//! name: a data-group schema names its relationship schemas, and each of those
//! names the class at either end. Table names, columns, row order and part
//! splitting follow elephant-cli 1.x; the Parquet encoder is different, so
//! part bytes (and with them part CIDs and the tables root) are not the same
//! as a 1.x export of the same archive.

use crate::canonical::{self, stringify};
use crate::capture;
use crate::car::{self, Car, Place};
use crate::cids::{self, DAG_JSON};
use crate::packed;
use crate::schemas::{manifest_url, Schemas};
use crate::space::{self, Checked, Output, Space};
use crate::split;
use crate::unixfs;
use crate::Fail;
use cid::Cid;
use parquet::basic::{Compression, ConvertedType, Repetition, Type as Physical, ZstdLevel};
use parquet::data_type::{BoolType, ByteArray, ByteArrayType, DoubleType, Int64Type};
use parquet::file::metadata::KeyValue;
use parquet::file::properties::WriterProperties;
use parquet::file::reader::{FileReader, SerializedFileReader};
use parquet::file::writer::SerializedFileWriter;
use parquet::record::Field;
use parquet::schema::types::Type;
use serde_json::{json, Map, Value};
use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fs::File;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};

/// Columns every class table ends with, unless its schema already defines them.
const EXTRAS: [&str; 3] = ["cid", "property_cid", "data_group_cid"];
/// Rows held by one writer before it flushes its own row group (keeps small tables from
/// getting fragmented whenever a large table like `source_document` fills up).
const WRITER_DRAIN: u64 = 16 << 20;
/// Total rows held across all writers before the largest writer flushes a row group.
const DRAIN: u64 = 64 << 20;

#[derive(Clone, Copy, PartialEq)]
enum Kind {
    Text,
    Double,
    Int,
    Bool,
}

impl Kind {
    fn name(self) -> &'static str {
        match self {
            Kind::Text => "STRING",
            Kind::Double => "DOUBLE",
            Kind::Int => "INT64",
            Kind::Bool => "BOOLEAN",
        }
    }
}

enum Cell {
    Null,
    Text(String),
    Double(f64),
    Int(i64),
    Bool(bool),
}

/// A table as the schemas define it.
#[derive(Clone)]
struct Table {
    name: String,
    columns: Vec<(String, Kind)>,
    /// What defined it, for the message when two definitions disagree.
    source: String,
}

struct Part {
    cid: Cid,
    rows: u64,
    bytes: u64,
}

struct Open<'a> {
    file: PathBuf,
    writer: SerializedFileWriter<Checked<'a>>,
    rows: u64,
    /// Row groups written so far; each adds metadata to the footer.
    groups: u64,
}

/// Footer bytes per column per row group (chunk metadata, min/max statistics truncated to 64
/// bytes) and per column per page (column and offset index entries), with room to spare.
const GROUP_FOOTER_PER_COLUMN: u64 = 512;
const PAGE_INDEX_PER_COLUMN: u64 = 160;

/// Rows of one table, streamed into `part-NNNNN.parquet` files.
struct Writer<'a> {
    space: &'a Space,
    table: Table,
    dir: PathBuf,
    cap: u64,
    meta: Vec<(String, String)>,
    rows: Vec<Vec<Cell>>,
    pending: u64,
    open: Option<Open<'a>>,
    parts: Vec<Part>,
    total: u64,
}

impl Writer<'_> {
    fn push(&mut self, values: Vec<Cell>) -> Result<(), Fail> {
        // An upper bound on the bytes a row adds: UTF-8 bytes plus the 4-byte length prefix for
        // text, 8 for everything else, plus a definition level. Compression only makes it smaller.
        let size = 9 + values.iter().fold(0, |sum, cell| {
            sum + match cell {
                Cell::Text(text) => text.len() as u64 + 4,
                _ => 8,
            }
        });
        // Near the cap, write the pending rows first so the check uses their compressed size.
        if self.pending > 0 && self.held() + size > self.cap {
            self.flush()?;
        }
        let held = self.held();
        if held > 0 && held + size > self.cap {
            self.seal()?;
        }
        self.rows.push(values);
        self.pending += size;
        self.total += 1;
        Ok(())
    }

    /// Bytes the open part would have if sealed now: what is written, the pending rows (an upper
    /// bound, with 1/256 for page headers and incompressible data), and the footer still to come.
    fn held(&self) -> u64 {
        let (written, groups, rows) =
            self.open.as_ref().map_or((0, 0, 0), |open| (open.writer.bytes_written() as u64, open.groups, open.rows));
        let pending = self.pending + self.pending / 256;
        if written + pending == 0 {
            return 0;
        }
        let columns = self.table.columns.len() as u64;
        let all_rows = rows + self.rows.len() as u64;
        // Pages end at 1 MiB or 20,000 rows, and every row group starts new ones.
        let pages = (written + pending) / (1 << 20) + all_rows / 20_000 + groups + 1;
        let footer = 4096 + columns * ((groups + 1) * GROUP_FOOTER_PER_COLUMN + pages * PAGE_INDEX_PER_COLUMN);
        written + pending + footer
    }

    /// Write the pending rows as one row group of the open part.
    fn flush(&mut self) -> Result<(), Fail> {
        if self.rows.is_empty() {
            return Ok(());
        }
        if self.open.is_none() {
            let dir = self.dir.join(&self.table.name);
            std::fs::create_dir_all(&dir)?;
            let file = dir.join(format!("part-{:05}.parquet", self.parts.len()));
            let fields = self.table.columns.iter().map(|(name, kind)| {
                let physical = match kind {
                    Kind::Text => Physical::BYTE_ARRAY,
                    Kind::Double => Physical::DOUBLE,
                    Kind::Int => Physical::INT64,
                    Kind::Bool => Physical::BOOLEAN,
                };
                let column = Type::primitive_type_builder(name, physical).with_repetition(Repetition::OPTIONAL);
                let column = if *kind == Kind::Text { column.with_converted_type(ConvertedType::UTF8) } else { column };
                column.build().map(Arc::new)
            });
            let schema = Type::group_type_builder("root").with_fields(fields.collect::<Result<_, _>>()?).build()?;
            let mut meta: Vec<KeyValue> =
                self.meta.iter().map(|(key, value)| KeyValue::new(key.clone(), value.clone())).collect();
            meta.push(KeyValue::new("elephant.table".to_string(), self.table.name.clone()));
            meta.push(KeyValue::new("elephant.part".to_string(), self.parts.len().to_string()));
            let properties = WriterProperties::builder()
                .set_compression(Compression::ZSTD(ZstdLevel::try_new(3)?))
                .set_created_by(format!("elephant-cli {}", env!("CARGO_PKG_VERSION")))
                .set_key_value_metadata(Some(meta))
                .build();
            let writer =
                SerializedFileWriter::new(self.space.checked(File::create(&file)?), Arc::new(schema), Arc::new(properties))?;
            self.open = Some(Open { file, writer, rows: 0, groups: 0 });
        }
        let open = self.open.as_mut().expect("just opened");
        let mut group = open.writer.next_row_group()?;
        let mut at = 0;
        while let Some(mut column) = group.next_column()? {
            let levels: Vec<i16> = self.rows.iter().map(|row| i16::from(!matches!(row[at], Cell::Null))).collect();
            let cells = self.rows.iter().map(|row| &row[at]);
            match self.table.columns[at].1 {
                Kind::Text => {
                    let values: Vec<ByteArray> = cells
                        .filter_map(|cell| match cell {
                            Cell::Text(text) => Some(ByteArray::from(text.as_str())),
                            _ => None,
                        })
                        .collect();
                    column.typed::<ByteArrayType>().write_batch(&values, Some(&levels), None)?;
                }
                Kind::Double => {
                    let values: Vec<f64> = cells
                        .filter_map(|cell| match cell {
                            Cell::Double(value) => Some(*value),
                            _ => None,
                        })
                        .collect();
                    column.typed::<DoubleType>().write_batch(&values, Some(&levels), None)?;
                }
                Kind::Int => {
                    let values: Vec<i64> = cells
                        .filter_map(|cell| match cell {
                            Cell::Int(value) => Some(*value),
                            _ => None,
                        })
                        .collect();
                    column.typed::<Int64Type>().write_batch(&values, Some(&levels), None)?;
                }
                Kind::Bool => {
                    let values: Vec<bool> = cells
                        .filter_map(|cell| match cell {
                            Cell::Bool(value) => Some(*value),
                            _ => None,
                        })
                        .collect();
                    column.typed::<BoolType>().write_batch(&values, Some(&levels), None)?;
                }
            }
            column.close()?;
            at += 1;
        }
        group.close()?;
        open.rows += self.rows.len() as u64;
        open.groups += 1;
        self.rows.clear();
        self.pending = 0;
        Ok(())
    }

    /// Finish the open part and record its CID.
    fn seal(&mut self) -> Result<(), Fail> {
        self.flush()?;
        let Some(open) = self.open.take() else {
            return Ok(());
        };
        open.writer.close()?;
        let cid = unixfs::cid(File::open(&open.file)?)?;
        let bytes = std::fs::metadata(&open.file)?.len();
        self.parts.push(Part { cid, rows: open.rows, bytes });
        Ok(())
    }
}

/// `Address` -> `address`, `Property Improvement` -> `property_improvement`.
fn snake(title: Option<&Value>) -> String {
    let title = title.and_then(Value::as_str).unwrap_or_default().trim();
    title.split_whitespace().collect::<Vec<_>>().join("_").to_lowercase()
}

fn kind(property: &Value) -> Kind {
    let named = &property["type"];
    let listed = named.as_array().map_or(std::slice::from_ref(named), Vec::as_slice);
    match listed.iter().filter_map(Value::as_str).find(|name| *name != "null") {
        Some("number") => Kind::Double,
        Some("integer") => Kind::Int,
        Some("boolean") => Kind::Bool,
        _ => Kind::Text,
    }
}

/// The CID a link `{"/": "<cid>"}` points at.
fn link(value: &Value) -> Option<Cid> {
    let text = value.as_object().filter(|fields| fields.len() == 1)?.get("/")?.as_str()?;
    Cid::try_from(text).ok().filter(|_| cids::parses(text))
}

fn cell(value: Option<&Value>, kind: Kind, place: impl Fn() -> String) -> Result<Cell, Fail> {
    let Some(value) = value.filter(|value| !value.is_null()) else {
        return Ok(Cell::Null);
    };
    let whole = |number: f64| number.fract() == 0.0 && number.abs() < 9.3e18;
    Ok(match (kind, value) {
        (Kind::Text, Value::String(text)) => Cell::Text(text.clone()),
        (Kind::Text, other) => Cell::Text(link(other).map(|cid| cid.to_string()).unwrap_or_else(|| stringify(other))),
        (Kind::Bool, Value::Bool(flag)) => Cell::Bool(*flag),
        (Kind::Double, Value::Number(number)) => Cell::Double(number.as_f64().unwrap_or(0.0)),
        (Kind::Int, Value::Number(number)) if number.as_f64().is_some_and(whole) => {
            Cell::Int(number.as_i64().unwrap_or_else(|| number.as_f64().unwrap_or(0.0) as i64))
        }
        (kind, other) => return Err(format!("{}: expects {}, got {}", place(), kind.name(), stringify(other)).into()),
    })
}

/// The Atlas county page `--atlas-page` creates or updates.
pub struct Atlas {
    pub page: PathBuf,
    pub county: Option<String>,
    pub state: Option<String>,
    pub fips: Option<String>,
}

/// What the tables were exported from.
#[derive(Clone)]
pub enum Roots {
    /// The root of one county CAR.
    County(String),
    /// The root of every package, by its name.
    Packages(BTreeMap<String, String>),
}

pub struct Exported {
    /// The finished files, until `publish`.
    staged: tempfile::TempDir,
    page: Option<Output>,
    /// The `CountyTables` root.
    pub root: String,
    pub roots: Roots,
    /// Each table with its rows and parts, in the order first written.
    pub tables: Vec<(String, u64, usize)>,
    /// The Atlas group key written, when a page was asked for.
    pub group: Option<String>,
    /// Binary source files (PDFs) written under `source_documents/` by `--decode-source-documents`.
    pub sources: usize,
}

/// Blocks between two shard boundaries, by CID.
type Segment = HashMap<Cid, Place>;

/// Read-only view of a CAR around one shard: the segments immediately before
/// and after the shard block, with a lazy whole-file index only if a link
/// escapes those two segments (same fast path as `validate`).
struct ShardView<'a> {
    car: &'a Car,
    previous: &'a Segment,
    current: &'a Segment,
    fallback: &'a OnceLock<Segment>,
}

impl<'a> ShardView<'a> {
    fn place(&self, cid: &Cid) -> Option<Place> {
        if let Some(&place) = self.current.get(cid).or_else(|| self.previous.get(cid)) {
            return Some(place);
        }
        let index = self.fallback.get_or_init(|| build_index(self.car));
        index.get(cid).copied()
    }

    fn contains(&self, cid: &Cid) -> bool {
        self.place(cid).is_some()
    }

    fn bytes(&self, cid: &Cid) -> Result<Option<Cow<'a, [u8]>>, Fail> {
        self.place(cid).map(|place| self.car.bytes(place)).transpose()
    }
}

fn build_index(car: &Car) -> Segment {
    let mut index = Segment::new();
    for (cid, place) in car.blocks().flatten() {
        index.entry(cid).or_insert(place);
    }
    index
}

/// Compact Bloom filter for Pass-1 CID census: ~1 bit per 2 bytes of CAR,
/// capped at 512 MiB (4 Gbit — the max uniformly addressed by 4-byte `spots()`
/// chunks), so 240M+ CIDs (e.g. large county CARs with `work` lineage) keep
/// <0.05% false positives and `repeated` stays tiny in RAM.
struct Bloom {
    bits: Vec<u8>,
    size: u64,
}

impl Bloom {
    fn bits_for(bytes: u64) -> u64 {
        (bytes / 2).clamp(1 << 20, 1 << 32)
    }

    fn new(bytes: u64) -> Self {
        let size = Self::bits_for(bytes);
        Self { bits: vec![0; size.div_ceil(8) as usize], size }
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

    fn add(&mut self, cid: &Cid) -> bool {
        let had = self.has(cid);
        for spot in self.spots(cid) {
            self.bits[(spot / 8) as usize] |= 1 << (spot % 8);
        }
        had
    }
}

struct Export<'a> {
    schemas: &'a mut Schemas,
    classes: HashMap<String, Table>,
    chains: HashMap<String, HashMap<String, (Table, Table)>>,
    writers: Vec<Writer<'a>>,
    space: &'a Space,
    output: &'a Path,
    cap: u64,
    meta: Vec<(String, String)>,
    /// CIDs seen in the current property (cleared per property).
    local_seen: HashSet<Cid>,
    /// CIDs that may appear across multiple properties (exact superset from Pass 1):
    /// `false` before first emission, `true` once emitted.
    repeated: HashMap<Cid, bool>,
    /// The relationship blocks and entities of the packed data group being exported.
    inline: HashMap<Cid, Value>,
    /// Decode individual `source_document` rows to UTF-8 (`identity`) in Parquet.
    decode_source_documents: bool,
    /// A shared PDF is written once per property, even when several requests point to it.
    copies: HashSet<(Cid, String)>,
    /// Reserve a unique filename per PDF even on case-insensitive filesystems.
    sources: HashSet<PathBuf>,
}

/// Decode text into its row and write PDFs to disk.
fn extract_source(
    (output, space): (&Path, &Space),
    property: &str,
    root: &Cid,
    block: &mut Value,
    sources: &mut HashSet<PathBuf>,
    view: &ShardView<'_>,
) -> Result<(), Fail> {
    let bytes = unixfs::read(root, |key| view.bytes(key))?;
    let mut raw = Vec::new();
    crate::archive::decode(crate::archive::member(block)?, &bytes, &mut raw)?;
    if block["content_type"] != capture::PDF {
        let text = String::from_utf8(raw).unwrap_or_else(|error| String::from_utf8_lossy(error.as_bytes()).into_owned());
        block["content"] = Value::String(text);
        block["content_encoding"] = Value::String("identity".into());
        return Ok(());
    }
    let name = block["name"].as_str().ok_or("missing source name")?;
    // A capture name is free text: keep it to a safe file name inside the property's directory.
    let safe: String =
        name.chars().map(|letter| if letter.is_ascii_alphanumeric() || "._-".contains(letter) { letter } else { '_' }).collect();
    let safe = safe.trim_start_matches('.');
    let stem = if safe.is_empty() { "document" } else { safe };
    let (stem, extension) =
        if stem.to_ascii_lowercase().ends_with(".pdf") { stem.split_at(stem.len() - 4) } else { (stem, ".pdf") };
    let dir = output.join("source_documents").join(property);
    std::fs::create_dir_all(&dir)?;
    let mut file = format!("{stem}{extension}");
    let mut suffix = 2;
    while !sources.insert(dir.join(file.to_ascii_lowercase())) {
        file = format!("{stem}-{suffix}{extension}");
        suffix += 1;
    }
    Ok(space.write(&dir.join(file), &raw)?)
}

/// Flush any single writer over `WRITER_DRAIN`, then flush the largest writer until total pending
/// stays below `DRAIN`, so large tables never fragment small tables into tiny row groups.
fn drain_writers(writers: &mut [Writer<'_>]) -> Result<(), Fail> {
    for writer in writers.iter_mut() {
        if writer.pending >= WRITER_DRAIN {
            writer.flush()?;
        }
    }
    while writers.iter().map(|writer| writer.pending).sum::<u64>() >= DRAIN {
        let Some(largest) = writers.iter_mut().max_by_key(|writer| writer.pending) else {
            break;
        };
        if largest.pending == 0 {
            break;
        }
        largest.flush()?;
    }
    Ok(())
}

impl<'a> Export<'a> {
    /// Returns true on the first occurrence of `cid` across the entire archive,
    /// matching an unbounded `HashSet<Cid>` with zero false positives.
    fn claim(&mut self, cid: Cid) -> bool {
        if !self.local_seen.insert(cid) {
            return false;
        }
        if let Some(emitted) = self.repeated.get_mut(&cid) {
            if *emitted {
                return false;
            }
            *emitted = true;
        }
        true
    }

    /// A block as a JSON object; anything else cannot be exported. A packed
    /// data group holds its blocks itself.
    fn block(&mut self, view: &ShardView<'_>, cid: &Cid) -> Result<Map<String, Value>, Fail> {
        // each is asked for once: `claim` keeps a relationship or an entity from being exported twice
        if let Some(Value::Object(fields)) = self.inline.remove(cid) {
            return Ok(fields);
        }
        let bytes = if cid.codec() == DAG_JSON { view.bytes(cid)? } else { None };
        match bytes.and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok()) {
            Some(Value::Object(fields)) => Ok(fields),
            _ => Err(format!("block {cid} is not a dag-json object in the car").into()),
        }
    }

    /// The table of a class schema: its properties, then those of its
    /// `oneOf`/`anyOf` variants (first definition wins), then the extras.
    fn class(&mut self, cid: &str) -> Result<Table, Fail> {
        if let Some(known) = self.classes.get(cid) {
            return Ok(known.clone());
        }
        let schema = self.schemas.get(cid)?;
        let name = snake(schema.get("title"));
        if name.is_empty() {
            return Err(format!("class schema {cid} has no title").into());
        }
        let mut columns: Vec<(String, Kind)> = Vec::new();
        let variants = ["oneOf", "anyOf"].into_iter().filter_map(|key| schema[key].as_array()).flatten();
        for holder in std::iter::once(&schema).chain(variants) {
            for (field, property) in holder["properties"].as_object().into_iter().flatten() {
                if columns.iter().all(|(known, _)| known != field) {
                    columns.push((field.clone(), kind(property)));
                }
            }
        }
        for extra in EXTRAS {
            if columns.iter().all(|(known, _)| known != extra) {
                columns.push((extra.to_string(), Kind::Text));
            }
        }
        let table = Table { name, columns, source: cid.to_string() };
        self.classes.insert(cid.to_string(), table.clone());
        Ok(table)
    }

    /// For a data-group schema: the classes at either end of every relationship it names.
    fn chain(&mut self, group: &str) -> Result<HashMap<String, (Table, Table)>, Fail> {
        if let Some(known) = self.chains.get(group) {
            return Ok(known.clone());
        }
        let schema = self.schemas.get(group)?;
        let mut ends = HashMap::new();
        for (key, reference) in schema["properties"]["relationships"]["properties"].as_object().into_iter().flatten() {
            let pointer = reference["cid"].as_str().or_else(|| reference["items"]["cid"].as_str());
            let relation = pointer.map(|pointer| self.schemas.get(pointer)).transpose()?.unwrap_or(Value::Null);
            let sides = (relation["properties"]["from"]["cid"].as_str(), relation["properties"]["to"]["cid"].as_str());
            let (Some(from), Some(to)) = sides else {
                return Err(format!("relationship {key} of data group {group} does not name from/to class schemas").into());
            };
            ends.insert(key.clone(), (self.class(from)?, self.class(to)?));
        }
        self.chains.insert(group.to_string(), ends.clone());
        Ok(ends)
    }

    /// The writer of a table, created on first use.
    fn writer(&mut self, table: &Table) -> Result<&mut Writer<'a>, Fail> {
        let signature = |table: &Table| {
            let columns: Vec<String> = table.columns.iter().map(|(name, kind)| format!("{name}:{}", kind.name())).collect();
            columns.join(",")
        };
        let found = self.writers.iter().position(|writer| writer.table.name == table.name);
        let at = match found {
            Some(at) if signature(&self.writers[at].table) != signature(table) => {
                return Err(format!(
                    "table {} has two schemas in this car: {} and {}",
                    table.name, self.writers[at].table.source, table.source
                )
                .into());
            }
            Some(at) => at,
            None => {
                self.writers.push(Writer {
                    space: self.space,
                    table: table.clone(),
                    dir: self.output.to_path_buf(),
                    cap: self.cap,
                    meta: self.meta.clone(),
                    rows: Vec::new(),
                    pending: 0,
                    open: None,
                    parts: Vec::new(),
                    total: 0,
                });
                self.writers.len() - 1
            }
        };
        Ok(&mut self.writers[at])
    }

    /// Write an entity block as a row of its class table, once.
    fn entity(&mut self, view: &ShardView<'_>, table: &Table, cid: &Cid, entry: &Entry, group: &str) -> Result<(), Fail> {
        let property = entry.property.as_str();
        let source = table.name == "source_document";
        let extract = source && self.decode_source_documents && !self.local_seen.contains(cid);
        let first = self.claim(*cid);
        if !first && !extract {
            return Ok(());
        }
        let mut block = Value::Object(self.block(view, cid)?);
        if source {
            let root = crate::archive::require_link(&block).map_err(|error| format!("source_document {cid}: {error}"))?;
            if let Some(root) = root.filter(|_| extract) {
                let pdf = block["content_type"] == capture::PDF;
                if pdf && self.repeated.contains_key(cid) && !self.copies.insert((*cid, property.to_string())) {
                    return Ok(());
                }
                if first || pdf {
                    extract_source((self.output, self.space), property, &root, &mut block, &mut self.sources, view)
                        .map_err(|error| format!("source_document {cid}: {error}"))?;
                }
            }
            if !first {
                return Ok(());
            }
        }
        let name = cid.to_string();
        let mut values = Vec::with_capacity(table.columns.len());
        for (column, kind) in &table.columns {
            let extra = match column.as_str() {
                "cid" => Some(Value::String(name.clone())),
                "property_cid" => entry.owner().map(|owner| Value::String(owner.to_string())),
                "data_group_cid" => Some(Value::String(group.to_string())),
                _ => None,
            };
            let value = extra.as_ref().or_else(|| block.get(column));
            values.push(cell(value, *kind, || format!("{} {name}: column {column}", table.name))?);
        }
        self.writer(table)?.push(values)
    }
}

fn relation() -> Vec<(String, Kind)> {
    ["relationship_cid", "from_cid", "to_cid", "property_cid", "data_group_cid"]
        .map(|name| (name.to_string(), Kind::Text))
        .to_vec()
}

struct Entry {
    /// The property CID, or a standalone group's own root CID (`group_cid`).
    property: String,
    seeded: bool,
    groups: Vec<(String, Cid)>,
}

impl Entry {
    /// What a row's `property_cid` column holds: nothing for a standalone group.
    fn owner(&self) -> Option<&str> {
        self.seeded.then_some(self.property.as_str())
    }
}

struct Head {
    schema: Option<String>,
    root: Cid,
    shards: Vec<Cid>,
    declared: Value,
}

/// Find and validate the archive root block without indexing the whole CAR.
fn read_head(car: &Car) -> Result<Head, Fail> {
    let [root] = car.roots[..] else {
        let listed: Vec<String> = car.roots.iter().map(Cid::to_string).collect();
        return Err(format!("root: expected exactly one root, found {} ({})", car.roots.len(), listed.join(" ")).into());
    };
    if root.codec() != DAG_JSON {
        return Err(format!("root: root must be a dag-json block ({root})").into());
    }
    let mut root_place = None;
    for block in car.blocks() {
        let (cid, place) = block?;
        if cid == root {
            root_place.get_or_insert(place);
        }
    }
    let Some(place) = root_place else {
        return Err(format!("root: root block is not in the car ({root})").into());
    };
    let head: Value =
        serde_json::from_slice(&car.bytes(place)?).map_err(|_| format!("root: root block is not dag-json ({root})"))?;
    if head["label"] == "DataGroupIndex" {
        let index = car::Index::read(&head).map_err(|e| format!("root: {e} ({root})"))?;
        return Ok(Head { root, schema: Some(index.schema), shards: index.shards, declared: index.count.into() });
    }
    let shards: Option<Vec<Cid>> = head["shards"].as_array().and_then(|shards| shards.iter().map(link).collect());
    let shape = [
        (head["label"] == "CountyIndex", "label must be \"CountyIndex\""),
        (head["version"].as_f64() == Some(1.0), "version must be 1"),
        (head["properties"].is_number(), "properties must be a number"),
        (shards.is_some(), "shards must be an array of links"),
    ];
    if let Some((_, message)) = shape.iter().find(|(ok, _)| !ok) {
        return Err(format!("root: {message} ({root})").into());
    }
    Ok(Head { root, schema: None, shards: shards.unwrap_or_default(), declared: head["properties"].clone() })
}

/// Parse one shard block and verify its property & data-group links exist in `view`.
fn parse_shard(head: &Head, shard: &Cid, place: Place, view: &ShardView<'_>) -> Result<Vec<Entry>, Fail> {
    let present = |to: &Cid, from: &Cid| -> Result<(), Fail> {
        match view.contains(to) {
            true => Ok(()),
            false => Err(format!("link {to} from {from} is not in the car").into()),
        }
    };
    let body: Value = serde_json::from_slice(&view.car.bytes(place)?).unwrap_or(Value::Null);
    if let Some(schema) = &head.schema {
        return car::Index::groups(&body)
            .map_err(|e| format!("index: {e} ({shard})"))?
            .into_iter()
            .map(|data| {
                present(&data, shard)?;
                Ok(Entry { property: data.to_string(), seeded: false, groups: vec![(schema.clone(), data)] })
            })
            .collect();
    }
    let Some(listed) = body["properties"].as_array() else {
        return Err(format!("index: shard must decode to {{\"properties\": [...]}} ({shard})").into());
    };
    let mut entries = Vec::with_capacity(listed.len());
    for item in listed {
        // A property is listed by property_cid; a standalone group by group_cid, its own root.
        let (property, seeded) = match (link(&item["property_cid"]), link(&item["group_cid"])) {
            (Some(property), None) => (property, true),
            (None, Some(group)) => (group, false),
            _ => {
                return Err(format!(
                    "index: shard entry must hold one property_cid or group_cid link and a data_groups object ({shard})"
                )
                .into())
            }
        };
        let Some(pointers) = item["data_groups"].as_object() else {
            return Err(format!(
                "index: shard entry must hold one property_cid or group_cid link and a data_groups object ({shard})"
            )
            .into());
        };
        present(&property, shard)?;
        let mut groups = Vec::with_capacity(pointers.len());
        for (schema, pointer) in pointers {
            let Some(data) = link(pointer) else {
                return Err(format!("index: data_groups.{schema} must be a link ({shard})").into());
            };
            present(&data, shard)?;
            groups.push((schema.clone(), data));
        }
        entries.push(Entry { property: property.to_string(), seeded, groups });
    }
    Ok(entries)
}

/// Walk `head.shards` in exact listed order, holding only the two segments
/// adjacent to each shard in memory (falling back to a lazy whole-file index
/// only if shards are duplicated, out of file order, or missing).
fn walk_shards<F>(car: &Car, head: &Head, fallback: &OnceLock<Segment>, mut visit: F) -> Result<(), Fail>
where
    F: FnMut(&Cid, Place, &ShardView<'_>) -> Result<(), Fail>,
{
    let mut shard_pos: HashMap<Cid, usize> = HashMap::with_capacity(head.shards.len());
    let mut unique_shards = true;
    for (idx, shard) in head.shards.iter().enumerate() {
        if shard_pos.insert(*shard, idx).is_some() {
            unique_shards = false;
            break;
        }
    }

    let mut visit_from = 0usize;
    if unique_shards && !head.shards.is_empty() {
        let mut next_idx = 0usize;
        let mut pending: Option<(Cid, Place)> = None;
        let mut previous = Segment::new();
        let mut current = Segment::new();
        let mut in_order = true;
        for block in car.blocks() {
            let (cid, place) = block?;
            current.entry(cid).or_insert(place);
            if let Some(&pos) = shard_pos.get(&cid) {
                if pos != next_idx {
                    in_order = false;
                    break;
                }
                if let Some((prev_shard, prev_place)) = pending {
                    let view = ShardView { car, previous: &previous, current: &current, fallback };
                    visit(&prev_shard, prev_place, &view)?;
                    visit_from = next_idx;
                }
                previous = std::mem::take(&mut current);
                pending = Some((cid, place));
                next_idx += 1;
            }
        }
        if in_order && next_idx == head.shards.len() {
            if let Some((last_shard, last_place)) = pending {
                let view = ShardView { car, previous: &previous, current: &current, fallback };
                visit(&last_shard, last_place, &view)?;
                visit_from = head.shards.len();
            }
        }
    }

    if visit_from < head.shards.len() {
        let index = fallback.get_or_init(|| build_index(car));
        let empty = Segment::new();
        let view = ShardView { car, previous: &empty, current: &empty, fallback };
        for shard in &head.shards[visit_from..] {
            let Some(&place) = index.get(shard) else {
                return Err(format!("link {shard} from {} is not in the car", head.root).into());
            };
            visit(shard, place, &view)?;
        }
    }
    Ok(())
}

/// Record one CID during Pass 1 census: intra-property duplicates are absorbed
/// by `local_seen`; any CID hitting the Bloom filter across two distinct
/// properties is recorded in `repeated` for exact Pass-2 deduplication.
fn census_cid(cid: Cid, local_seen: &mut HashSet<Cid>, bloom: &mut Bloom, repeated: &mut HashMap<Cid, bool>) {
    if local_seen.insert(cid) && bloom.add(&cid) {
        repeated.insert(cid, false);
    }
}

/// A split root (see `split`) as the linked root it stands for, its parts read
/// from the car; any other root as it is.
fn join(view: &ShardView<'_>, root: &Value) -> Result<Value, String> {
    let fetch = |pointer: &str| -> Result<Cow<'_, Value>, String> {
        let cid = Cid::try_from(pointer).map_err(|error| error.to_string())?;
        let bytes = if cid.codec() == DAG_JSON { view.bytes(&cid).map_err(|error| error.to_string())? } else { None };
        serde_json::from_slice(&bytes.ok_or("not a dag-json block in the car")?)
            .map(Cow::Owned)
            .map_err(|error| error.to_string())
    };
    let (joined, findings) = split::join(root, &fetch);
    match findings.first() {
        Some((path, message)) => Err(format!("{path}: {message}")),
        None => Ok(joined.into_owned()),
    }
}

/// Record all relationship and entity CIDs of one data group during Pass 1.
fn census_group(
    view: &ShardView<'_>,
    data: &Cid,
    local_seen: &mut HashSet<Cid>,
    bloom: &mut Bloom,
    repeated: &mut HashMap<Cid, bool>,
) {
    if data.codec() != DAG_JSON {
        return;
    }
    // The second pass reports a damaged block.
    let Ok(Some(bytes)) = view.bytes(data) else {
        return;
    };
    let Ok(Value::Object(mut root)) = serde_json::from_slice::<Value>(&bytes) else {
        return;
    };
    let is_packed = root.contains_key("entities");
    // A split root counts the relationships of its parts (see `split`).
    if !is_packed && root.get("relationships").is_some_and(split::held) {
        let Ok(Value::Object(joined)) = join(view, &Value::Object(root)) else {
            return;
        };
        root = joined;
    }
    let Some(relationships) = root.shift_remove("relationships") else {
        return;
    };
    if is_packed {
        // Packed data group: compute exact linked relationship CID + from/to entity CIDs
        // without parsing the `entities` map.
        if let Value::Object(listed) = relationships {
            for (_, value) in listed {
                let items = match value {
                    Value::Null => continue,
                    Value::Array(items) => items,
                    item => vec![item],
                };
                for mut block in items {
                    if block.is_null() {
                        continue;
                    }
                    let mut from_cid = None;
                    let mut to_cid = None;
                    for (end, slot) in [("from", &mut from_cid), ("to", &mut to_cid)] {
                        if let Some(Value::String(entity)) = block.get(end) {
                            *slot = Cid::try_from(entity.as_str()).ok().filter(|_| cids::parses(entity));
                            let entity = entity.clone();
                            block[end] = json!({ "/": entity });
                        }
                    }
                    let rel_cid = canonical::cid(&block);
                    census_cid(rel_cid, local_seen, bloom, repeated);
                    if let Some(c) = from_cid {
                        census_cid(c, local_seen, bloom, repeated);
                    }
                    if let Some(c) = to_cid {
                        census_cid(c, local_seen, bloom, repeated);
                    }
                }
            }
        }
        return;
    }

    // Linked data group: follow relationship links in `view`.
    let values: Vec<Value> = match relationships {
        Value::Object(fields) => fields.into_values().collect(),
        Value::Array(items) => items,
        _ => return,
    };
    for value in values {
        let items = value.as_array().map_or(std::slice::from_ref(&value), Vec::as_slice);
        for item in items {
            let Some(pointer) = link(item) else {
                continue;
            };
            census_cid(pointer, local_seen, bloom, repeated);
            if pointer.codec() != DAG_JSON {
                continue;
            }
            let Ok(Some(rel_bytes)) = view.bytes(&pointer) else {
                continue;
            };
            let Ok(Value::Object(rel)) = serde_json::from_slice::<Value>(&rel_bytes) else {
                continue;
            };
            if let Some(from) = rel.get("from").and_then(link) {
                census_cid(from, local_seen, bloom, repeated);
            }
            if let Some(to) = rel.get("to").and_then(link) {
                census_cid(to, local_seen, bloom, repeated);
            }
        }
    }
}

/// The page's county, state and FIPS code, checked against what is already there.
fn identity(atlas: &Atlas, page: Option<&Value>) -> Result<[String; 3], Fail> {
    let path = atlas.page.display();
    let mut named = Vec::new();
    for (key, flag) in [("county", &atlas.county), ("state", &atlas.state), ("fips", &atlas.fips)] {
        let stored = page.map(|page| &page[key]);
        let Some(value) = flag.clone().or_else(|| stored.and_then(Value::as_str).map(str::to_string)) else {
            return Err(format!("--{key} is required to create {path}").into());
        };
        if let Some(stored) = stored.filter(|stored| stored.as_str() != Some(value.as_str())) {
            return Err(format!("--{key} {value} does not match {key} {stored} in {path}").into());
        }
        named.push(value);
    }
    let [county, state, fips] = <[String; 3]>::try_from(named).expect("three keys");
    if fips.len() != 5 || !fips.bytes().all(|byte| byte.is_ascii_digit()) {
        return Err(format!("--fips must be five digits, got {fips}").into());
    }
    if state.len() != 2 || !state.bytes().all(|byte| byte.is_ascii_uppercase()) {
        return Err(format!("--state must be a two-letter code, got {state}").into());
    }
    Ok([county, state, fips])
}

/// A temporary directory that hides its files from other users: they may be meant for one only.
fn private(dir: &Path) -> std::io::Result<tempfile::TempDir> {
    tempfile::Builder::new().permissions(std::os::unix::fs::PermissionsExt::from_mode(0o700)).tempdir_in(dir)
}

/// Move finished files into a directory. The files they replace go to `aside`, and all others stay.
fn settle(from: &Path, to: &Path, aside: &Path, moved: &mut Vec<(PathBuf, PathBuf)>) -> Result<(), Fail> {
    for entry in std::fs::read_dir(from)? {
        let entry = entry?;
        let target = to.join(entry.file_name());
        let target = space::target(&target).map_err(|error| format!("cannot write {}: {error}", target.display()))?;
        let dir = entry.file_type()?.is_dir();
        if dir && target.is_dir() {
            settle(&entry.path(), &target, aside, moved)?;
            continue;
        }
        let exists = target.exists() && !target.is_dir();
        let earlier = (!dir && exists).then(|| (target.clone(), aside.join(moved.len().to_string())));
        space::writable(&target).map_err(|error| format!("cannot write {}: {error}", target.display()))?;
        if let Some(earlier) = earlier.as_ref().and_then(|(target, _)| target.metadata().ok()) {
            std::fs::set_permissions(entry.path(), earlier.permissions())?;
        }
        for (from, to) in earlier.into_iter().chain([(entry.path(), target.clone())]) {
            std::fs::rename(&from, &to).map_err(|error| format!("cannot write {}: {error}", target.display()))?;
            moved.push((from, to));
        }
    }
    Ok(())
}

impl Exported {
    /// Put the tables, the Atlas page and the summary in place: all of the tables, or none.
    pub fn publish(self, output: &Path, summary: Option<Output>, space: &Space) -> Result<(), Fail> {
        space.look()?;
        let aside = private(output)?;
        let mut moved = Vec::new();
        let done = settle(self.staged.path(), output, aside.path(), &mut moved)
            .and_then(|()| Ok(summary.into_iter().chain(self.page).try_for_each(Output::commit)?));
        let Err(error) = done else {
            return Ok(());
        };
        if moved.iter().rev().filter(|(from, to)| std::fs::rename(to, from).is_err()).count() > 0 {
            return Err(format!("{error}; the earlier tables are in {}", aside.keep().display()).into());
        }
        Err(error)
    }
}

pub fn export(
    file: &Path,
    output: &Path,
    cap: u64,
    atlas: Option<&Atlas>,
    decode_source_documents: bool,
    space: &Space,
    schemas: &mut Schemas,
) -> Result<Exported, Fail> {
    let car = Car::open(file)?;
    let head = read_head(&car)?;
    let root = head.root;
    let fallback: OnceLock<Segment> = OnceLock::new();

    // Pass 1: validate index shards, collect ordered data-group schema columns,
    // and identify CIDs that may recur across properties using a bounded Bloom
    // filter (<= 128 MiB) instead of indexing every block or CID in RAM.
    let mut groups: Vec<String> = Vec::new();
    let mut total_properties = 0u64;
    let mut repeated: HashMap<Cid, bool> = HashMap::new();
    {
        let mut bloom = Bloom::new(car.size());
        let mut local_seen: HashSet<Cid> = HashSet::new();
        walk_shards(&car, &head, &fallback, |shard, place, view| {
            let shard_entries = parse_shard(&head, shard, place, view)?;
            total_properties += shard_entries.len() as u64;
            for entry in &shard_entries {
                local_seen.clear();
                for (schema, data) in &entry.groups {
                    if !groups.contains(schema) {
                        groups.push(schema.clone());
                    }
                    census_group(view, data, &mut local_seen, &mut bloom, &mut repeated);
                }
            }
            Ok(())
        })?;
    }
    if head.declared.as_f64() != Some(total_properties as f64) {
        return Err(format!(
            "index: index declares {} {} but shards hold {total_properties} ({root})",
            head.declared,
            if head.schema.is_some() { "groups" } else { "properties" }
        )
        .into());
    }

    // The Atlas page is checked before anything is written.
    let page = atlas.map(read_page).transpose()?.flatten();
    let mut registered = None;
    if let Some(atlas) = atlas {
        let named = identity(atlas, page.as_ref())?;
        let mut labelled = Vec::new();
        for group in &groups {
            let label = snake(schemas.get(group)?.get("title"));
            if label != "seed" {
                labelled.push((label, group.clone()));
            }
        }
        let [(label, group)] = &labelled[..] else {
            return Err(format!("archive carries {} data groups; Atlas registers one group per archive", labelled.len()).into());
        };
        registered = Some((named, label.clone(), group.clone()));
    }

    std::fs::create_dir_all(output)?;
    // Earlier tables stay until all of these are written.
    let staged = private(output)?;
    let mut meta = vec![
        ("elephant.county_root".to_string(), root.to_string()),
        ("elephant.manifest_url".to_string(), manifest_url()),
        ("elephant.part_size_bytes".to_string(), cap.to_string()),
    ];
    if decode_source_documents {
        meta.push(("elephant.decode_source_documents".to_string(), "true".to_string()));
    }
    let dir = staged.path().to_path_buf();
    let mut export = Export {
        schemas,
        classes: HashMap::new(),
        chains: HashMap::new(),
        writers: Vec::new(),
        space,
        output: &dir,
        cap,
        meta,
        local_seen: HashSet::new(),
        repeated,
        inline: HashMap::new(),
        decode_source_documents,
        sources: HashSet::new(),
        copies: HashSet::new(),
    };

    let properties = Table {
        name: "properties".to_string(),
        columns: std::iter::once("property_cid")
            .chain(groups.iter().map(String::as_str))
            .map(|name| (name.to_string(), Kind::Text))
            .collect(),
        source: "the county index".to_string(),
    };
    export.writer(&properties)?;

    // Pass 2: stream shard by shard, exporting every table with exact deduplication.
    walk_shards(&car, &head, &fallback, |shard, place, view| {
        let shard_entries = parse_shard(&head, shard, place, view)?;
        for entry in &shard_entries {
            export.local_seen.clear();
            // Standalone groups have no row in `properties`.
            if entry.seeded {
                let mut row = vec![Cell::Text(entry.property.clone())];
                for group in &groups {
                    let data = entry.groups.iter().find(|(schema, _)| schema == group);
                    row.push(data.map_or(Cell::Null, |(_, data)| Cell::Text(data.to_string())));
                }
                export.writer(&properties)?.push(row)?;
            }
            for (group, data) in &entry.groups {
                export.inline.clear();
                // A packed root is exported as the linked root it stands for.
                let root = match packed::unpack(Value::Object(export.block(view, data)?)) {
                    Err(_) if head.schema.is_some() => {
                        return Err(format!("DataGroupIndex requires a packed data group ({data})").into())
                    }
                    Err(root) => root,
                    Ok(unpacked) => {
                        let held = unpacked.blocks.into_iter();
                        export.inline.extend(held.filter_map(|(cid, block)| Some((Cid::try_from(cid).ok()?, block))));
                        unpacked.root
                    }
                };
                // A split root is exported as the linked root its parts join into.
                let root = match split::is_split(&root) {
                    true => join(view, &root).map_err(|reason| format!("data group {data}: {reason}"))?,
                    false => root,
                };
                let ends = export.chain(group)?;
                let empty = Map::new();
                // a list of relationships has no keys the schema could name
                let listed: Map<String, Value> = match &root.get("relationships") {
                    Some(Value::Array(items)) => {
                        items.iter().enumerate().map(|(at, item)| (at.to_string(), item.clone())).collect()
                    }
                    _ => Map::new(),
                };
                let relationships = match root.get("relationships") {
                    Some(Value::Object(fields)) => fields,
                    Some(Value::Array(_)) => &listed,
                    _ => &empty,
                };
                for (key, value) in relationships {
                    let Some((from_class, to_class)) = ends.get(key) else {
                        return Err(format!("relationship {key} in {data} is not in data group schema {group}").into());
                    };
                    let items = value.as_array().map_or(std::slice::from_ref(value), Vec::as_slice);
                    for item in items {
                        let Some(pointer) = link(item) else { continue };
                        // A shared relationship still delivers its PDF to each property.
                        let revisit = decode_source_documents
                            && to_class.name == "source_document"
                            && !export.local_seen.contains(&pointer);
                        let first = export.claim(pointer);
                        if !first && !revisit {
                            continue;
                        }
                        let block = export.block(view, &pointer)?;
                        let ends = (block.get("from").and_then(link), block.get("to").and_then(link));
                        let (Some(from), Some(to)) = ends else {
                            return Err(format!("relationship {pointer} does not link from and to").into());
                        };
                        if first {
                            let table = Table { name: key.clone(), columns: relation(), source: format!("relationship {key}") };
                            let owner = entry.owner().map_or(Cell::Null, |owner| Cell::Text(owner.to_string()));
                            let ends = [pointer.to_string(), from.to_string(), to.to_string()].map(Cell::Text);
                            let row = ends.into_iter().chain([owner, Cell::Text(group.clone())]).collect();
                            export.writer(&table)?.push(row)?;
                            export.entity(view, from_class, &from, entry, group)?;
                        }
                        export.entity(view, to_class, &to, entry, group)?;
                    }
                }
            }
            drain_writers(&mut export.writers)?;
        }
        Ok(())
    })?;
    for writer in &mut export.writers {
        writer.seal()?;
    }

    let sources = export.sources.len();
    let writers = std::mem::take(&mut export.writers);
    drop(export);
    let named = registered.map(|(named, label, schema)| Named { page, county: named, label, schema });
    finish(staged, &writers, Roots::County(root.to_string()), cap, space, atlas.zip(named), sources)
}

/// The page an export is registered in, and the group it is registered as.
struct Named {
    page: Option<Value>,
    county: [String; 3],
    label: String,
    schema: String,
}

fn read_page(atlas: &Atlas) -> Result<Option<Value>, Fail> {
    match std::fs::read(&atlas.page) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(format!("cannot read {}: {error}", atlas.page.display()).into()),
        Ok(bytes) => Ok(Some(serde_json::from_slice(&bytes)?)),
    }
}

/// Write `tables.json`, its one-block CAR and the Atlas page of sealed writers.
fn finish(
    staged: tempfile::TempDir,
    writers: &[Writer<'_>],
    roots: Roots,
    cap: u64,
    space: &Space,
    atlas: Option<(&Atlas, Named)>,
    sources: usize,
) -> Result<Exported, Fail> {
    // A raw block keeps the JSON links out of the recursively pinned DAG.
    let tables: BTreeMap<&str, Value> = writers
        .iter()
        .map(|writer| {
            let parts: Vec<Value> = writer
                .parts
                .iter()
                .map(|part| json!({ "bytes": part.bytes, "cid": { "/": part.cid.to_string() }, "rows": part.rows }))
                .collect();
            (writer.table.name.as_str(), json!({ "parts": parts, "rows": writer.total }))
        })
        .collect();
    let (key, link, version) = match &roots {
        Roots::County(root) => ("county_root", json!({ "/": root }), 1),
        Roots::Packages(packages) => {
            let links = packages.iter().map(|(name, root)| (name.clone(), json!({ "/": root })));
            ("county_roots", Value::Object(links.collect()), 2)
        }
    };
    // in key order: the bytes are the CID
    let document = json!({
        "codec": "zstd",
        key: link,
        "label": "CountyTables",
        "part_size_bytes": cap,
        "tables": tables,
        "version": version,
    })
    .to_string();
    let tables_root = cids::of(cids::RAW, document.as_bytes());
    space.write(&staged.path().join("tables.json"), document.as_bytes())?;
    // Keep the one-block CAR for RPC import and consumers of the car field.
    let mut bytes = car::header(&[tables_root]);
    car::put(&mut bytes, &tables_root, document.as_bytes())?;
    space.write(&staged.path().join("tables.car"), &bytes)?;

    let mut group = None;
    let mut written = None;
    if let Some((atlas, Named { page, county: [county, state, fips], label, schema })) = atlas {
        let mut page = page.and_then(|page| page.as_object().cloned()).unwrap_or_default();
        page.insert("county".to_string(), json!(county));
        page.insert("state".to_string(), json!(state));
        page.insert("fips".to_string(), json!(fips));
        let mut groups: BTreeMap<String, Value> = page
            .get("groups")
            .and_then(Value::as_object)
            .into_iter()
            .flatten()
            .map(|(key, value)| (key.clone(), value.clone()))
            .collect();
        let tables = tables_root.to_string();
        let entry = match &roots {
            Roots::County(root) => json!({ "cid": root, "schema": schema, "tables": tables }),
            Roots::Packages(packages) => json!({ "packages": packages, "schema": schema, "tables": tables }),
        };
        groups.insert(label.clone(), entry);
        // ponytail: byte order of group keys; 1.x used locale collation, the same for snake_case labels
        page.insert("groups".to_string(), Value::Object(groups.into_iter().collect()));
        written = Some(space.output(&atlas.page, format!("{}\n", serde_json::to_string_pretty(&page)?).as_bytes())?);
        group = Some(label);
    }
    let tables = writers.iter().map(|writer| (writer.table.name.clone(), writer.total, writer.parts.len())).collect();
    Ok(Exported { root: tables_root.to_string(), roots, tables, group, sources, staged, page: written })
}

/// The tables directory of one package, as `export` wrote it.
struct Package {
    name: String,
    dir: PathBuf,
    root: String,
    tables: Map<String, Value>,
}

/// The packages in `input`, by name: every directory in it, each with a `tables.json`.
fn packages(input: &Path) -> Result<Vec<Package>, Fail> {
    let mut found = Vec::new();
    for entry in std::fs::read_dir(input)? {
        let entry = entry?;
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.starts_with('.') {
            continue;
        }
        let plain = |byte: u8| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-' || byte == b'_';
        if !name.bytes().all(plain) {
            return Err(format!("package name {name:?} may hold only a-z, 0-9, - and _").into());
        }
        let dir = entry.path();
        let path = dir.join("tables.json");
        let bytes = std::fs::read(&path).map_err(|error| format!("cannot read {}: {error}", path.display()))?;
        let document: Value = serde_json::from_slice(&bytes).map_err(|error| format!("{}: {error}", path.display()))?;
        let root = document["county_root"]["/"].as_str().filter(|_| document["label"] == "CountyTables");
        let (Some(root), Some(tables)) = (root, document["tables"].as_object()) else {
            return Err(format!("{} is not the CountyTables document of one county CAR", path.display()).into());
        };
        found.push(Package { name, root: root.to_string(), tables: tables.clone(), dir });
    }
    if found.is_empty() {
        return Err(format!("{} holds no tables directories", input.display()).into());
    }
    found.sort_by(|a, b| a.name.cmp(&b.name));
    let mut owners: HashMap<&str, &str> = HashMap::new();
    for package in &found {
        if let Some(owner) = owners.insert(&package.root, &package.name) {
            return Err(format!("packages {owner} and {} have the same root {}", package.name, package.root).into());
        }
    }
    Ok(found)
}

/// Open a part of a package's table, checked against the CID `tables.json` gives it.
fn open_part(package: &Package, table: &str, at: usize, part: &Value) -> Result<SerializedFileReader<File>, Fail> {
    let path = package.dir.join(table).join(format!("part-{at:05}.parquet"));
    let open = || File::open(&path).map_err(|error| format!("cannot read {}: {error}", path.display()));
    let cid = unixfs::cid(open()?)?.to_string();
    if part["cid"]["/"] != cid.as_str() {
        return Err(format!("{} is {cid}, but tables.json names {}", path.display(), part["cid"]["/"]).into());
    }
    Ok(SerializedFileReader::new(open()?)?)
}

/// The columns of a part `Writer` wrote.
fn columns(reader: &SerializedFileReader<File>) -> Result<Vec<(String, Kind)>, Fail> {
    let schema = reader.metadata().file_metadata().schema_descr_ptr();
    let read = |column: &parquet::schema::types::ColumnDescPtr| {
        let kind = match column.physical_type() {
            Physical::BYTE_ARRAY => Kind::Text,
            Physical::DOUBLE => Kind::Double,
            Physical::INT64 => Kind::Int,
            Physical::BOOLEAN => Kind::Bool,
            other => return Err(format!("column {} has the unknown type {other}", column.name()).into()),
        };
        Ok((column.name().to_string(), kind))
    };
    schema.columns().iter().map(read).collect()
}

/// Join the tables of several packages into one set, as if one county CAR held all their records:
/// a row that several packages have, such as a lender with loans in two years, is written once.
pub fn combine(
    input: &Path,
    output: &Path,
    cap: u64,
    atlas: Option<&Atlas>,
    space: &Space,
    schemas: &mut Schemas,
) -> Result<Exported, Fail> {
    let packages = packages(input)?;
    let page = atlas.map(read_page).transpose()?.flatten();
    let county = atlas.map(|atlas| identity(atlas, page.as_ref())).transpose()?;
    let roots: BTreeMap<String, String> = packages.iter().map(|package| (package.name.clone(), package.root.clone())).collect();

    std::fs::create_dir_all(output)?;
    let staged = private(output)?;
    let meta = vec![
        ("elephant.county_roots".to_string(), serde_json::to_string(&roots)?),
        ("elephant.manifest_url".to_string(), manifest_url()),
        ("elephant.part_size_bytes".to_string(), cap.to_string()),
    ];
    let names: BTreeSet<&String> = packages.iter().flat_map(|package| package.tables.keys()).collect();
    let mut writers: Vec<Writer<'_>> = Vec::new();
    let mut groups: BTreeSet<String> = BTreeSet::new();
    for name in names {
        let mut writer = Writer {
            space,
            table: Table { name: name.clone(), columns: Vec::new(), source: String::new() },
            dir: staged.path().to_path_buf(),
            cap,
            meta: meta.clone(),
            rows: Vec::new(),
            pending: 0,
            open: None,
            parts: Vec::new(),
            total: 0,
        };
        let mut seen: HashSet<String> = HashSet::new();
        for package in &packages {
            let Some(table) = package.tables.get(name) else { continue };
            let parts = table["parts"].as_array().map_or(&[][..], Vec::as_slice);
            let mut rows = 0u64;
            for (at, part) in parts.iter().enumerate() {
                let reader = open_part(package, name, at, part)?;
                let columns = columns(&reader)?;
                if writer.table.columns.is_empty() {
                    writer.table.columns = columns;
                    writer.table.source = package.name.clone();
                } else if writer.table.columns != columns {
                    return Err(format!(
                        "table {name} has other columns in package {} than in {}; build both with the same schema",
                        package.name, writer.table.source
                    )
                    .into());
                }
                // the first column of relationships and `properties` is their CID
                let place = |wanted: &str| writer.table.columns.iter().position(|(column, _)| column == wanted);
                let key = if place("relationship_cid") == Some(0) { 0 } else { place("cid").unwrap_or(0) };
                let schema = place("data_group_cid");
                for row in reader.get_row_iter(None)? {
                    rows += 1;
                    let cells = row?.into_columns().into_iter().map(|(column, field)| match field {
                        Field::Null => Ok(Cell::Null),
                        Field::Str(text) => Ok(Cell::Text(text)),
                        Field::Double(value) => Ok(Cell::Double(value)),
                        Field::Long(value) => Ok(Cell::Int(value)),
                        Field::Bool(value) => Ok(Cell::Bool(value)),
                        other => Err(format!("column {column} of {name} holds {other}")),
                    });
                    let cells = cells.collect::<Result<Vec<_>, _>>()?;
                    if let Some(Cell::Text(group)) = schema.map(|at| &cells[at]) {
                        if !groups.contains(group) {
                            groups.insert(group.clone());
                        }
                    }
                    let Cell::Text(cid) = &cells[key] else {
                        return Err(format!("table {name} of package {} has a row without a CID", package.name).into());
                    };
                    if seen.insert(cid.clone()) {
                        writer.push(cells)?;
                        drain_writers(std::slice::from_mut(&mut writer))?;
                    }
                }
            }
            if table["rows"] != rows {
                return Err(format!(
                    "table {name} of package {} has {rows} rows, but tables.json says {}",
                    package.name, table["rows"]
                )
                .into());
            }
        }
        writer.seal()?;
        writers.push(writer);
    }

    let named = match county {
        None => None,
        Some(county) => {
            let [group] = &Vec::from_iter(&groups)[..] else {
                let found = Vec::from_iter(groups).join(", ");
                return Err(format!("Atlas registers one schema per group, but the packages have [{found}]").into());
            };
            let label = snake(schemas.get(group)?.get("title"));
            Some(Named { page, county, label, schema: group.to_string() })
        }
    };
    finish(staged, &writers, Roots::Packages(roots), cap, space, atlas.zip(named), 0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_cid(label: &str) -> Cid {
        cids::of(DAG_JSON, label.as_bytes())
    }

    #[test]
    fn bloom_bits_scale_to_4gbit_cap() {
        assert_eq!(Bloom::bits_for(0), 1 << 20);
        assert_eq!(Bloom::bits_for(4 << 30), 1 << 31);
        assert_eq!(Bloom::bits_for(16 << 30), 1 << 32);
    }

    #[test]
    fn census_and_claim_dedup_exact_even_with_bloom_false_positives() {
        let shared = test_cid("shared-company");
        let intra = test_cid("prop-1-entity");
        let unique1 = test_cid("unique-1");
        let unique2 = test_cid("unique-2");

        // Tiny Bloom with every bit already set forces 100% false positives on Pass 1,
        // proving Pass 2 never falsely drops any unique CID and still dedups shared CIDs.
        let mut bloom = Bloom { bits: vec![0xff; 16], size: 128 };
        let mut repeated = HashMap::new();
        let mut local_seen = HashSet::new();

        // Property 1: intra appears twice, shared appears once, unique1 once.
        for c in [intra, intra, shared, unique1] {
            census_cid(c, &mut local_seen, &mut bloom, &mut repeated);
        }
        // Property 2: shared appears again, unique2 appears once.
        local_seen.clear();
        for c in [shared, unique2] {
            census_cid(c, &mut local_seen, &mut bloom, &mut repeated);
        }
        assert!(repeated.contains_key(&shared));

        // Simulate Pass 2 claim order:
        let mut emitted = Vec::new();
        let mut local2 = HashSet::new();
        let claim = |cid: Cid, local: &mut HashSet<Cid>, rep: &mut HashMap<Cid, bool>| -> bool {
            if !local.insert(cid) {
                return false;
            }
            if let Some(done) = rep.get_mut(&cid) {
                if *done {
                    return false;
                }
                *done = true;
            }
            true
        };
        for c in [intra, intra, shared, unique1] {
            if claim(c, &mut local2, &mut repeated) {
                emitted.push(c);
            }
        }
        local2.clear();
        for c in [shared, unique2] {
            if claim(c, &mut local2, &mut repeated) {
                emitted.push(c);
            }
        }
        assert_eq!(emitted, vec![intra, shared, unique1, unique2]);
    }

    #[test]
    fn walk_shards_streams_in_order_without_full_index_and_falls_back_out_of_order() {
        let dir = std::env::temp_dir().join(format!("elephant-tables-walk-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();

        let p0 = b"{\"k\":\"p0\"}";
        let p0_cid = cids::of(DAG_JSON, p0);
        let s0 = format!("{{\"properties\":[{{\"property_cid\":{{\"/\":\"{p0_cid}\"}},\"data_groups\":{{}}}}]}}");
        let s0_cid = cids::of(DAG_JSON, s0.as_bytes());

        let p1 = b"{\"k\":\"p1\"}";
        let p1_cid = cids::of(DAG_JSON, p1);
        let s1 = format!("{{\"properties\":[{{\"property_cid\":{{\"/\":\"{p1_cid}\"}},\"data_groups\":{{}}}}]}}");
        let s1_cid = cids::of(DAG_JSON, s1.as_bytes());

        let root_doc = format!(
            "{{\"label\":\"CountyIndex\",\"properties\":2,\"shards\":[{{\"/\":\"{s0_cid}\"}},{{\"/\":\"{s1_cid}\"}}],\"version\":1}}"
        );
        let root_cid = cids::of(DAG_JSON, root_doc.as_bytes());

        // 1. In-order CAR (hash --output-car layout: blocks before each shard): fallback stays unused.
        let ordered_path = dir.join("ordered.car");
        let mut bytes = car::header(&[root_cid]);
        car::put(&mut bytes, &p0_cid, p0).unwrap();
        car::put(&mut bytes, &s0_cid, s0.as_bytes()).unwrap();
        car::put(&mut bytes, &p1_cid, p1).unwrap();
        car::put(&mut bytes, &s1_cid, s1.as_bytes()).unwrap();
        car::put(&mut bytes, &root_cid, root_doc.as_bytes()).unwrap();
        std::fs::write(&ordered_path, &bytes).unwrap();

        let car = Car::open(&ordered_path).unwrap();
        let head = read_head(&car).unwrap();
        let fallback = OnceLock::new();
        let mut visited = Vec::new();
        walk_shards(&car, &head, &fallback, |shard, place, view| {
            let entries = parse_shard(&head, shard, place, view)?;
            visited.push((*shard, entries.len()));
            Ok(())
        })
        .unwrap();
        assert_eq!(visited, vec![(s0_cid, 1), (s1_cid, 1)]);
        assert!(fallback.get().is_none(), "in-order walk must not allocate full index");

        // 2. Out-of-order CAR (s1 written before s0): falls back and still visits [s0, s1].
        let reversed_path = dir.join("reversed.car");
        let mut rev = car::header(&[root_cid]);
        car::put(&mut rev, &p1_cid, p1).unwrap();
        car::put(&mut rev, &s1_cid, s1.as_bytes()).unwrap();
        car::put(&mut rev, &p0_cid, p0).unwrap();
        car::put(&mut rev, &s0_cid, s0.as_bytes()).unwrap();
        car::put(&mut rev, &root_cid, root_doc.as_bytes()).unwrap();
        std::fs::write(&reversed_path, &rev).unwrap();

        let car2 = Car::open(&reversed_path).unwrap();
        let head2 = read_head(&car2).unwrap();
        let fallback2 = OnceLock::new();
        let mut visited2 = Vec::new();
        walk_shards(&car2, &head2, &fallback2, |shard, place, view| {
            let entries = parse_shard(&head, shard, place, view)?;
            visited2.push((*shard, entries.len()));
            Ok(())
        })
        .unwrap();
        assert_eq!(visited2, vec![(s0_cid, 1), (s1_cid, 1)]);
        assert!(fallback2.get().is_some());

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Text that is mostly multi-byte and does not compress: counting characters instead of
    /// UTF-8 bytes put parts 2% over the cap (Bexar's and Denton's source_document parts).
    #[test]
    fn parts_stay_within_the_cap_for_multibyte_incompressible_text() {
        let dir = std::env::temp_dir().join(format!("elephant-tables-cap-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let cap: u64 = 4 << 20;
        let columns = ["cid", "name", "content", "url"];
        let space = Space::new(0, []).unwrap();
        let mut writer = Writer {
            space: &space,
            table: Table {
                name: "source_document".to_string(),
                columns: columns.iter().map(|name| (name.to_string(), Kind::Text)).collect(),
                source: "test".to_string(),
            },
            dir: dir.clone(),
            cap,
            meta: Vec::new(),
            rows: Vec::new(),
            pending: 0,
            open: None,
            parts: Vec::new(),
            total: 0,
        };
        let mut seed: u64 = 7;
        let mut text = |chars: usize| -> String {
            (0..chars)
                .map(|_| {
                    seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
                    char::from_u32(0x400 + ((seed >> 33) % 256) as u32).unwrap()
                })
                .collect()
        };
        for row in 0..20_000u64 {
            let content = if row % 3 == 0 { Cell::Null } else { Cell::Text(text(900)) };
            writer
                .push(vec![
                    Cell::Text(format!("bafkrei{}", text(20))),
                    Cell::Text(format!("page-{row}.html")),
                    content,
                    Cell::Text(format!("ipfs://{}/{row}", text(20))),
                ])
                .unwrap();
            if writer.pending >= 512 << 10 {
                writer.flush().unwrap();
            }
        }
        writer.seal().unwrap();
        assert!(writer.parts.len() > 2, "the test must fill several parts");
        assert_eq!(writer.parts.iter().map(|part| part.rows).sum::<u64>(), 20_000);
        for part in &writer.parts {
            assert!(part.bytes <= cap, "part of {} bytes is over the {cap}-byte cap", part.bytes);
        }
        // Parts other than the last stay close to the cap, not split early.
        let full = &writer.parts[..writer.parts.len() - 1];
        assert!(full.iter().all(|part| part.bytes > cap * 9 / 10), "{:?}", full.iter().map(|p| p.bytes).collect::<Vec<_>>());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn drain_writers_flushes_only_heavy_writer_without_fragmenting_small_tables() {
        let dir = std::env::temp_dir().join(format!("elephant-tables-drain-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let space = Space::new(0, []).unwrap();
        let make = |name: &str| Writer {
            space: &space,
            table: Table { name: name.to_string(), columns: vec![("v".to_string(), Kind::Text)], source: "test".to_string() },
            dir: dir.clone(),
            cap: 1 << 30,
            meta: Vec::new(),
            rows: Vec::new(),
            pending: 0,
            open: None,
            parts: Vec::new(),
            total: 0,
        };
        let mut writers = vec![make("property"), make("source_document")];
        writers[0].push(vec![Cell::Text("small".to_string())]).unwrap();
        // Exceed WRITER_DRAIN (16 MiB) on source_document only.
        let payload = "x".repeat(4 << 20);
        for _ in 0..5 {
            writers[1].push(vec![Cell::Text(payload.clone())]).unwrap();
        }
        assert!(writers[1].pending >= WRITER_DRAIN);
        assert!(writers[0].pending < WRITER_DRAIN);

        drain_writers(&mut writers).unwrap();
        assert_eq!(writers[1].pending, 0, "heavy writer must flush");
        assert!(writers[1].open.is_some(), "heavy writer wrote a row group");
        assert!(writers[0].pending > 0 && writers[0].open.is_none(), "small writer must stay buffered");

        let _ = std::fs::remove_dir_all(&dir);
    }
}
