//! The work ledger (`transform`): what a handler mapped from one source document and which of the document's
//! source units the strip kept, as one `work` per source document.
//!
//! ```text
//! { "version": 1, "source_document": "<cid>",
//!   "counts": { "extracted": n, "retained": n, "mapped": n, "mapped_retained": n },
//!   "labels": { "<class>": { "entities": [<cid>, ...], "fields": { "<field>": [<cell per entity>] } } },
//!   "paths":  <prefix tree of the source-unit paths>,
//!   "shapes": [<subtrees "paths" shares>] }
//! ```
//!
//! The rules are those of the reference encoder `columns.py` (commit 10e78383), byte for byte:
//! - A path ID is the position of a path among all extracted and mapped paths, sorted by UTF-8 bytes.
//! - A cell is null (nothing mapped), one path ID, or the sorted path IDs of several.
//! - `paths` is a prefix tree: keys concatenate to a path; the key `""` marks a path ending inside the tree. A
//!   terminal is `1` (extracted and retained), `0` (extracted, stripped) or `null` (mapped, never extracted).
//!   `[n]` stands for `shapes[n]`; a shape refers only to earlier shapes.
//! - In keys, `{{` is a literal `{` and `{1,4:7}` stands for 1, 4, 5 and 6: numeric siblings whose subtrees
//!   are the same, merged.

use regex::Regex;
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::LazyLock;

const VERSION: u64 = 1;
/// Objects and shape references a reader follows down from `paths`: the deepest that still parses as JSON (serde_json
/// reads 128 levels) inside a packed data group.
const MAX_DEPTH: usize = 124;
/// Steps in one path: building the tree recurses once per step.
const MAX_STEPS: usize = 1024;

/// One mapping: (class, entity CID, source-unit path, field).
pub type Mapping = (String, String, String, String);

/// What a ledger holds.
#[derive(Debug, Default, PartialEq)]
pub struct Decoded {
    pub maps: BTreeSet<Mapping>,
    pub extracted: BTreeSet<String>,
    pub retained: BTreeSet<String>,
}

/// A path cut into steps: an XPath step with its position, a JSONPath index or key, a run of other text.
static TOKEN: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"/[^/\[]*(?:\[[0-9]+\])?|\[[0-9]+\]|\.[^./\[]*|[^./\[]+|\[").expect("valid token regex"));
/// A step ending in a number: stem, number (no leading zero, at most 15 digits), an optional `]`.
static NUMBER: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?s)^(.*?)(0|[1-9][0-9]{0,14})(\]?)$").expect("valid number regex"));
/// What Python's `str.isdigit` calls a digit: Unicode Nd and the Numeric_Type=Digit characters (superscripts,
/// circled digits). ponytail: Python 3.12's Unicode 15 table; a digit a later Unicode adds may differ.
static DIGIT: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"^[\p{Nd}\x{B2}\x{B3}\x{B9}\x{1369}-\x{1371}\x{19DA}\x{2070}\x{2074}-\x{2079}\x{2080}-\x{2089}\x{2460}-\x{2468}\x{2474}-\x{247C}\x{2488}-\x{2490}\x{24EA}\x{24F5}-\x{24FD}\x{24FF}\x{2776}-\x{277E}\x{2780}-\x{2788}\x{278A}-\x{2792}\x{10A40}-\x{10A43}\x{10E60}-\x{10E68}\x{11052}-\x{1105A}\x{1F100}-\x{1F10A}]$",
    )
    .expect("valid digit regex")
});

/// The paths as a trie of steps; `end` is the terminal of a path ending here.
#[derive(Default, PartialEq, Eq, PartialOrd, Ord)]
struct Trie {
    end: Option<Option<u8>>,
    kids: BTreeMap<String, Trie>,
}

enum Packed {
    Leaf(Option<u8>),
    Node(BTreeMap<String, Packed>),
}

#[derive(Clone, PartialEq, Eq, Hash)]
enum Edge {
    Leaf(Option<u8>),
    Node(usize),
}

/// `{1,2,4:7}`: runs of three or more as half-open ranges.
fn selector(mut numbers: Vec<u64>) -> String {
    numbers.sort_unstable();
    let mut parts = Vec::new();
    let mut at = 0;
    while at < numbers.len() {
        let mut end = at;
        while end + 1 < numbers.len() && numbers[end + 1] == numbers[end] + 1 {
            end += 1;
        }
        match end - at >= 2 {
            true => parts.push(format!("{}:{}", numbers[at], numbers[end] + 1)),
            false => parts.extend(numbers[at..=end].iter().map(u64::to_string)),
        }
        at = end + 1;
    }
    format!("{{{}}}", parts.join(","))
}

fn put(out: &mut BTreeMap<String, Packed>, key: String, value: Packed) -> Result<(), String> {
    // A key with one child and no terminal takes the child's key: a chain of steps is one key.
    let (key, value) = match value {
        Packed::Node(inner) if !key.is_empty() && inner.len() == 1 && !inner.contains_key("") => {
            let (tail, value) = inner.into_iter().next().expect("one entry");
            (key + &tail, value)
        }
        value => (key, value),
    };
    if out.contains_key(&key) {
        return Err(format!("path collision at {key}"));
    }
    out.insert(key, value);
    Ok(())
}

fn pack(node: &Trie) -> Result<Packed, String> {
    if let (Some(end), true) = (node.end, node.kids.is_empty()) {
        return Ok(Packed::Leaf(end));
    }
    let mut out = BTreeMap::new();
    if let Some(end) = node.end {
        put(&mut out, String::new(), Packed::Leaf(end))?;
    }
    // Numeric siblings by stem, end and subtree.
    let mut groups: BTreeMap<(&str, &str, &Trie), Vec<u64>> = BTreeMap::new();
    for (key, kid) in &node.kids {
        // Never reinterpret leading zeros or split very large integers.
        let number = NUMBER.captures(key).map(|found| found.extract::<3>().1);
        let number = number.filter(|[stem, ..]| !stem.chars().last().is_some_and(|last| DIGIT.is_match(&last.to_string())));
        let Some([stem, digits, end]) = number else {
            put(&mut out, key.replace('{', "{{"), pack(kid)?)?;
            continue;
        };
        let value = digits.parse().map_err(|_| format!("bad number in {key}"))?;
        groups.entry((stem, end, kid)).or_default().push(value);
    }
    for ((stem, end, kid), numbers) in groups {
        let index = match numbers.as_slice() {
            [one] => one.to_string(),
            _ => selector(numbers),
        };
        put(&mut out, format!("{}{index}{end}", stem.replace('{', "{{")), pack(kid)?)?;
    }
    Ok(Packed::Node(out))
}

/// Share each subtree more than one key refers to (counted once per distinct parent) as a shape, numbered in
/// the order a sorted-key postorder walk first meets it.
fn intern(root: Packed) -> Result<(Value, Vec<Value>), String> {
    struct Table {
        seen: HashMap<Vec<(String, Edge)>, usize>,
        nodes: Vec<Vec<(String, Edge)>>,
        used: Vec<usize>,
    }
    fn identify(node: Packed, table: &mut Table) -> Edge {
        let kids = match node {
            Packed::Leaf(value) => return Edge::Leaf(value),
            Packed::Node(kids) => kids,
        };
        let edges: Vec<(String, Edge)> = kids.into_iter().map(|(key, kid)| (key, identify(kid, table))).collect();
        if let Some(id) = table.seen.get(&edges) {
            return Edge::Node(*id);
        }
        for (_, edge) in &edges {
            if let Edge::Node(kid) = edge {
                table.used[*kid] += 1;
            }
        }
        let id = table.nodes.len();
        table.seen.insert(edges.clone(), id);
        table.nodes.push(edges);
        table.used.push(0);
        Edge::Node(id)
    }
    let mut table = Table { seen: HashMap::new(), nodes: Vec::new(), used: Vec::new() };
    let Edge::Node(top) = identify(root, &mut table) else {
        return Err("a ledger of the empty path alone has no tree".to_string());
    };
    let Table { nodes, used, .. } = table;
    let mut refs: Vec<Value> = Vec::with_capacity(nodes.len());
    let mut shapes = Vec::new();
    for (id, edges) in nodes.into_iter().enumerate() {
        let object: Map<String, Value> = edges
            .into_iter()
            .map(|(key, edge)| match edge {
                Edge::Leaf(value) => (key, json!(value)),
                // A subtree referred to once is written in place, and only there.
                Edge::Node(kid) if used[kid] <= 1 => (key, refs[kid].take()),
                Edge::Node(kid) => (key, refs[kid].clone()),
            })
            .collect();
        if used[id] > 1 {
            refs.push(json!([shapes.len()]));
            shapes.push(Value::Object(object));
            continue;
        }
        refs.push(Value::Object(object));
    }
    Ok((refs[top].take(), shapes))
}

/// The ledger of one source document (`document`, its CID): its mappings and its extracted and retained units.
fn encode(Decoded { maps, extracted, retained }: &Decoded, document: &str) -> Result<Value, String> {
    if let Some(path) = retained.difference(extracted).next() {
        return Err(format!("the retained source unit {path} was not extracted"));
    }
    let sources: BTreeSet<&str> = maps.iter().map(|(_, _, path, _)| path.as_str()).collect();
    let names: BTreeSet<&str> = extracted.iter().map(String::as_str).chain(sources.iter().copied()).collect();
    let ids: HashMap<&str, usize> = names.iter().enumerate().map(|(id, name)| (*name, id)).collect();
    if let Some(path) = names.iter().find(|name| TOKEN.find_iter(name).count() > MAX_STEPS) {
        return Err(format!("a source unit has more than {MAX_STEPS} steps: {path}"));
    }
    let mut root = Trie::default();
    for name in &names {
        let node = TOKEN.find_iter(name).fold(&mut root, |node, step| node.kids.entry(step.as_str().to_string()).or_default());
        node.end = Some(extracted.contains(*name).then(|| u8::from(retained.contains(*name))));
    }
    let mut targets: BTreeMap<&str, BTreeMap<&str, BTreeMap<&str, BTreeSet<usize>>>> = BTreeMap::new();
    for (label, cid, path, field) in maps {
        targets.entry(label).or_default().entry(field).or_default().entry(cid).or_default().insert(ids[path.as_str()]);
    }
    let labels: Map<String, Value> = targets
        .into_iter()
        .map(|(label, fields)| {
            let cids: BTreeSet<&str> = fields.values().flat_map(|column| column.keys().copied()).collect();
            let columns: Map<String, Value> = fields
                .into_iter()
                .map(|(field, column)| {
                    let cells = cids.iter().map(|cid| match column.get(cid).map(|ids| ids.iter().collect::<Vec<_>>()) {
                        None => Value::Null,
                        Some(ids) if ids.len() == 1 => json!(ids[0]),
                        Some(ids) => json!(ids),
                    });
                    (field.to_string(), cells.collect())
                })
                .collect();
            (label.to_string(), json!({ "entities": cids, "fields": columns }))
        })
        .collect();
    let (paths, shapes) = intern(pack(&root)?)?;
    Ok(json!({
        "version": VERSION,
        "source_document": document,
        "counts": {
            "extracted": extracted.len(),
            "retained": retained.len(),
            "mapped": sources.len(),
            "mapped_retained": sources.iter().filter(|path| retained.contains(**path)).count(),
        },
        "paths": paths,
        "shapes": shapes,
        "labels": labels,
    }))
}

/// Every path a key stands for; None when a selector in it is malformed.
fn expand(key: &str) -> Option<Vec<String>> {
    let mut choices = vec![String::new()];
    let mut rest = key;
    while let Some((stem, after)) = rest.split_once('{') {
        let mut values = Vec::new();
        rest = match after.strip_prefix('{') {
            Some(next) => {
                values.push("{".to_string());
                next
            }
            None => {
                let (body, next) = after.split_once('}')?;
                for part in body.split(',') {
                    let (from, to) = part.split_once(':').unwrap_or((part, part));
                    let (from, to) = (from.parse::<u64>().ok()?, to.parse::<u64>().ok()?);
                    values.extend((from..to.max(from + 1)).map(|value| value.to_string()));
                }
                next
            }
        };
        choices = choices.iter().flat_map(|choice| values.iter().map(move |value| format!("{choice}{stem}{value}"))).collect();
    }
    Some(choices.into_iter().map(|choice| choice + rest).collect())
}

fn unpack(
    node: &Value,
    shapes: &Value,
    prefix: &str,
    depth: usize,
    out: &mut BTreeMap<String, Option<u64>>,
) -> Result<(), String> {
    if depth > MAX_DEPTH {
        return Err(format!("the ledger's paths nest deeper than {MAX_DEPTH}"));
    }
    if let Some(index) = node[0].as_u64() {
        return unpack(&shapes[index as usize], shapes, prefix, depth + 1, out);
    }
    let Some(fields) = node.as_object() else {
        out.insert(prefix.to_string(), node.as_u64());
        return Ok(());
    };
    for (key, value) in fields {
        for path in expand(key).ok_or(format!("malformed selector in {key}"))? {
            unpack(value, shapes, &format!("{prefix}{path}"), depth + 1, out)?;
        }
    }
    Ok(())
}

/// Read back a ledger `encode` wrote. The caller compares the result with what it encoded.
fn decode(ledger: &Value) -> Result<Decoded, String> {
    let mut status = BTreeMap::new();
    unpack(&ledger["paths"], &ledger["shapes"], "", 0, &mut status)?;
    let names: Vec<&String> = status.keys().collect();
    let mut maps = BTreeSet::new();
    for (label, group) in ledger["labels"].as_object().ok_or("labels is an object")? {
        for (field, column) in group["fields"].as_object().ok_or(format!("label {label} has fields"))? {
            let cells = column.as_array().into_iter().flatten();
            for (cid, cell) in group["entities"].as_array().into_iter().flatten().zip(cells) {
                let ids = cell.as_array().map_or(std::slice::from_ref(cell), Vec::as_slice);
                for id in ids.iter().filter_map(Value::as_u64) {
                    let name = names.get(id as usize).ok_or(format!("bad cell {cell} in {label}.{field}"))?;
                    maps.insert((label.clone(), cid.as_str().unwrap_or_default().to_string(), name.to_string(), field.clone()));
                }
            }
        }
    }
    let pick = |wanted: fn(&Option<u64>) -> bool| -> BTreeSet<String> {
        status.iter().filter(|(_, terminal)| wanted(terminal)).map(|(name, _)| name.clone()).collect()
    };
    let (extracted, retained) = (pick(Option::is_some), pick(|terminal| *terminal == Some(1)));
    Ok(Decoded { maps, extracted, retained })
}

/// Never publish a ledger whose paths and field columns cannot be read back.
pub fn checked(held: &Decoded, document: &str) -> Result<Value, String> {
    let value = encode(held, document)?;
    if decode(&value)? != *held {
        return Err("ledger did not round trip".into());
    }
    Ok(value)
}

/// The CID of the source document an entity is the ledger of. `None` for anything else, also for a ledger with a
/// member this version does not write: it could say more than how the document was mapped. The one optional
/// member is `configuration`, the CID of the uploaded Configuration data group that ran.
pub fn document(entity: &Value) -> Option<&str> {
    let optional = match entity.get("configuration") {
        None => 0,
        Some(Value::String(_)) => 1,
        Some(_) => return None,
    };
    let fields =
        entity.as_object().filter(|fields| fields.len() == 6 + optional && fields.get("version") == Some(&json!(VERSION)))?;
    ["counts", "labels", "paths", "shapes"]
        .iter()
        .all(|key| fields.contains_key(*key))
        .then(|| fields.get("source_document")?.as_str())?
}

/// The encoder held to the reference encoder (`columns.py`) on its reference cases from 10e78383.
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encodes_every_case_byte_for_byte_as_columns_py_and_reads_it_back() {
        let file = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/ledger/cases.json");
        let cases: Vec<Value> = serde_json::from_str(&std::fs::read_to_string(file).unwrap()).unwrap();
        for case in &cases {
            let name = &case["name"];
            let maps: BTreeSet<Mapping> = serde_json::from_value(case["maps"].clone()).unwrap();
            let [extracted, retained] =
                ["extracted", "retained"].map(|key| serde_json::from_value::<BTreeSet<String>>(case[key].clone()).unwrap());
            let document = case["doc"].as_str().unwrap();
            let held = Decoded { maps, extracted, retained };
            let encoded = encode(&held, document);
            if case.get("error").is_some() {
                assert!(encoded.is_err(), "{name}: columns.py refuses it");
                continue;
            }
            let encoded = encoded.unwrap_or_else(|error| panic!("{name}: {error}"));
            // Equal values are equal bytes: the bundle writes both through the same canonical JSON.
            assert_eq!(encoded, case["ledger"], "{name}");
            let back = decode(&case["ledger"]).unwrap_or_else(|error| panic!("{name}: {error}"));
            assert_eq!(back, held, "{name}");
        }
    }
}
