//! The work ledger (`package`): what a handler mapped from one source document and which of the document's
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
//! The rules are those of the reference encoder `columns.py` (tests/fixtures/ledger), byte for byte:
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

pub const VERSION: u64 = 1;
/// Objects and shape references a reader follows down from `paths`: the deepest that still parses as JSON (serde_json
/// reads 128 levels) inside a packed data group. `package` reads each ledger back, so a deeper one fails the parcel.
const MAX_DEPTH: usize = 124;
/// Steps in one path: building the tree recurses once per step.
const MAX_STEPS: usize = 1024;
/// Keys expanded and terminals read in one ledger: a selector such as `{0:999999999999}` costs what it expands to.
const MAX_EXPANSION: usize = 1 << 20;

/// One mapping: (class, entity CID, source-unit path, field).
pub type Mapping = (String, String, String, String);

/// What a ledger holds.
#[derive(Debug, PartialEq)]
pub struct Decoded {
    pub maps: BTreeSet<Mapping>,
    pub extracted: BTreeSet<String>,
    pub retained: BTreeSet<String>,
    pub document: String,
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
#[derive(Default, PartialEq, Eq, Hash)]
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
    // Numeric siblings by stem, end and subtree, in the order first met.
    type Group<'a> = (&'a str, &'a str, &'a Trie);
    let mut groups: Vec<(Group, Vec<u64>)> = Vec::new();
    let mut known: HashMap<Group, usize> = HashMap::new();
    for (key, kid) in &node.kids {
        // Never reinterpret leading zeros or split very large integers.
        let number = NUMBER.captures(key).map(|found| found.extract::<3>().1);
        let number = number.filter(|[stem, ..]| !stem.chars().last().is_some_and(|last| DIGIT.is_match(&last.to_string())));
        let Some([stem, digits, end]) = number else {
            put(&mut out, key.replace('{', "{{"), pack(kid)?)?;
            continue;
        };
        let value = digits.parse().map_err(|_| format!("bad number in {key}"))?;
        let group = (stem, end, kid);
        let at = *known.entry(group).or_insert_with(|| {
            groups.push((group, Vec::new()));
            groups.len() - 1
        });
        groups[at].1.push(value);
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
pub fn encode(
    maps: &BTreeSet<Mapping>,
    extracted: &BTreeSet<String>,
    retained: &BTreeSet<String>,
    document: &str,
) -> Result<Value, String> {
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

fn spend(budget: &mut usize, cost: usize) -> Result<(), String> {
    *budget = budget.checked_sub(cost).ok_or(format!("the ledger expands past {MAX_EXPANSION} keys and paths"))?;
    Ok(())
}

/// The values of a selector body such as `1,4:7`: canonical integers, ranges half-open and not empty.
fn numbers(body: &str, budget: &mut usize) -> Result<Vec<String>, String> {
    let malformed = || format!("malformed selector {{{body}}}");
    let number = |text: &str| -> Result<u64, String> {
        let canonical =
            !text.is_empty() && text.bytes().all(|byte| byte.is_ascii_digit()) && (text == "0" || !text.starts_with('0'));
        canonical.then(|| text.parse().ok()).flatten().ok_or_else(malformed)
    };
    let mut values = Vec::new();
    for part in body.split(',') {
        let Some((from, to)) = part.split_once(':') else {
            spend(budget, 1)?;
            values.push(number(part)?.to_string());
            continue;
        };
        let (from, to) = (number(from)?, number(to)?);
        if from >= to {
            return Err(malformed());
        }
        spend(budget, usize::try_from(to - from).map_err(|_| malformed())?)?;
        values.extend((from..to).map(|value| value.to_string()));
    }
    Ok(values)
}

/// Every path a key stands for.
fn expand(key: &str, budget: &mut usize) -> Result<Vec<String>, String> {
    let mut choices = vec![String::new()];
    let mut rest = key;
    while let Some(open) = rest.find('{') {
        let (stem, after) = (&rest[..open], &rest[open + 1..]);
        let (values, next) = match after.strip_prefix('{') {
            Some(next) => (vec!["{".to_string()], next),
            None => {
                let close = after.find('}').ok_or(format!("malformed selector in {key}"))?;
                (numbers(&after[..close], budget)?, &after[close + 1..])
            }
        };
        spend(budget, choices.len().saturating_mul(values.len()))?;
        choices = choices.iter().flat_map(|choice| values.iter().map(move |value| format!("{choice}{stem}{value}"))).collect();
        rest = next;
    }
    Ok(choices.into_iter().map(|choice| choice + rest).collect())
}

fn unpack(
    node: &Value,
    shapes: &[Value],
    prefix: &str,
    (limit, depth): (usize, usize),
    budget: &mut usize,
    out: &mut Vec<(String, Option<u8>)>,
) -> Result<(), String> {
    if depth > MAX_DEPTH {
        return Err(format!("the ledger's paths nest deeper than {MAX_DEPTH}"));
    }
    spend(budget, 1)?;
    match node {
        Value::Array(items) => {
            let index = match items.as_slice() {
                [Value::Number(index)] => index.as_u64().and_then(|index| usize::try_from(index).ok()),
                _ => None,
            };
            let index = index.filter(|index| *index < limit).ok_or(format!("bad shape reference {node}"))?;
            unpack(&shapes[index], shapes, prefix, (index, depth + 1), budget, out)
        }
        Value::Object(fields) => {
            for (key, value) in fields {
                for path in expand(key, budget)? {
                    unpack(value, shapes, &format!("{prefix}{path}"), (limit, depth + 1), budget, out)?;
                }
            }
            Ok(())
        }
        Value::Null => {
            out.push((prefix.to_string(), None));
            Ok(())
        }
        terminal => match terminal.as_u64() {
            Some(status @ (0 | 1)) => {
                out.push((prefix.to_string(), Some(status as u8)));
                Ok(())
            }
            _ => Err(format!("bad path status {terminal} at {prefix}")),
        },
    }
}

/// Read a ledger back, refusing anything `encode` would not write the same: bounded first, then written again.
pub fn decode(ledger: &Value) -> Result<Decoded, String> {
    if ledger["version"] != VERSION {
        return Err(format!("not a version {VERSION} ledger"));
    }
    let document = ledger["source_document"].as_str().ok_or("source_document is a CID")?.to_string();
    let shapes = ledger["shapes"].as_array().filter(|shapes| shapes.iter().all(Value::is_object)).ok_or("shapes are objects")?;
    let mut rows = Vec::new();
    let mut budget = MAX_EXPANSION;
    unpack(&ledger["paths"], shapes, "", (shapes.len(), 0), &mut budget, &mut rows)?;
    let status: BTreeMap<String, Option<u8>> = rows.into_iter().collect();
    let names: Vec<&String> = status.keys().collect();
    let mut maps = BTreeSet::new();
    for (label, group) in ledger["labels"].as_object().ok_or("labels is an object")? {
        let entities = group["entities"].as_array().and_then(|cids| cids.iter().map(Value::as_str).collect::<Option<Vec<_>>>());
        let (Some(fields), Some(entities)) = (group["fields"].as_object(), entities) else {
            return Err(format!("label {label} has entities (CIDs) and fields"));
        };
        for (field, column) in fields {
            for (cid, cell) in entities.iter().zip(column.as_array().into_iter().flatten()) {
                let ids = match cell {
                    Value::Array(ids) => ids.iter().collect(),
                    one => vec![one],
                };
                for id in ids.into_iter().filter(|id| !id.is_null()) {
                    let name = id.as_u64().and_then(|id| names.get(usize::try_from(id).ok()?));
                    let name = name.ok_or(format!("bad cell {cell} in {label}.{field}"))?;
                    maps.insert((label.clone(), cid.to_string(), name.to_string(), field.clone()));
                }
            }
        }
    }
    let pick = |wanted: fn(&Option<u8>) -> bool| -> BTreeSet<String> {
        status.iter().filter(|(_, terminal)| wanted(terminal)).map(|(name, _)| name.clone()).collect()
    };
    let (extracted, retained) = (pick(|terminal| terminal.is_some()), pick(|terminal| *terminal == Some(1)));
    if encode(&maps, &extracted, &retained, &document)? != *ledger {
        return Err("the ledger is not as encode writes it".to_string());
    }
    Ok(Decoded { maps, extracted, retained, document })
}

/// The encoder held to the reference encoder (`columns.py`) on the cases `tests/fixtures/ledger/generate.py` wrote,
/// and the reader to what it refuses.
#[cfg(test)]
mod tests {
    use super::*;

    fn strings(value: &Value) -> BTreeSet<String> {
        value.as_array().unwrap().iter().map(|item| item.as_str().unwrap().to_string()).collect()
    }

    #[test]
    fn encodes_every_case_byte_for_byte_as_columns_py_and_reads_it_back() {
        let file = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/ledger/cases.json");
        let cases: Vec<Value> = serde_json::from_str(&std::fs::read_to_string(file).unwrap()).unwrap();
        for case in &cases {
            let name = &case["name"];
            let maps: BTreeSet<Mapping> = case["maps"]
                .as_array()
                .unwrap()
                .iter()
                .map(|row| {
                    let at = |index: usize| row[index].as_str().unwrap().to_string();
                    (at(0), at(1), at(2), at(3))
                })
                .collect();
            let (extracted, retained, document) =
                (strings(&case["extracted"]), strings(&case["retained"]), case["doc"].as_str().unwrap());
            let encoded = encode(&maps, &extracted, &retained, document);
            if case.get("error").is_some() {
                assert!(encoded.is_err(), "{name}: columns.py refuses it");
                continue;
            }
            let encoded = encoded.unwrap_or_else(|error| panic!("{name}: {error}"));
            // Equal values are equal bytes: the bundle writes both through the same canonical JSON.
            assert_eq!(encoded, case["ledger"], "{name}");
            let back = decode(&case["ledger"]).unwrap_or_else(|error| panic!("{name}: {error}"));
            assert_eq!(back, Decoded { maps, extracted, retained, document: document.to_string() }, "{name}");
        }
    }

    /// A small ledger to break: mapped, retained, stripped and never-extracted paths.
    fn good() -> Value {
        let maps = [("property", "c1", "$.a[1]", "f"), ("property", "c2", "$.b", "g"), ("lot", "c1", "$.a[2]", "f")];
        let maps = maps.iter().map(|(a, b, c, d)| (a.to_string(), b.to_string(), c.to_string(), d.to_string())).collect();
        let extracted = ["$.a[1]", "$.a[2]", "$.a[3]", "$.c"].map(str::to_string).into();
        let retained = ["$.a[1]"].map(str::to_string).into();
        encode(&maps, &extracted, &retained, "doc").unwrap()
    }

    #[test]
    fn refuses_what_encode_would_not_write() {
        let good = good();
        assert!(decode(&good).is_ok());
        let with = |pointer: &str, value: Value| {
            let mut bad = good.clone();
            let (parent, key) = pointer.rsplit_once('/').unwrap();
            bad.pointer_mut(parent).unwrap()[key] = value;
            bad
        };
        let without = |key: &str| {
            let mut bad = good.clone();
            bad.as_object_mut().unwrap().remove(key);
            bad
        };
        let tree = |paths: Value, shapes: Value| {
            let mut bad = good.clone();
            bad["paths"] = paths;
            bad["shapes"] = shapes;
            bad
        };
        // A shape per level, each expanding 1024 times what the next holds.
        let bomb: Vec<Value> =
            (0..5).map(|at| if at == 0 { json!({"{0:1024}": 1}) } else { json!({"{0:1024}": [at - 1]}) }).collect();
        let mut deep = json!(1);
        for _ in 0..300 {
            deep = json!({ "a": deep });
        }
        let cases = [
            (tree(json!({"$.a{": 1}), json!([])), "malformed selector"),
            (tree(json!({"$.a{1,}": 1}), json!([])), "malformed selector"),
            (tree(json!({"$.a{:3}": 1}), json!([])), "malformed selector"),
            (tree(json!({"$.a{3:1}": 1}), json!([])), "malformed selector"),
            (tree(json!({"$.a{2:2}": 1}), json!([])), "malformed selector"),
            (tree(json!({"$.a{01,2}": 1}), json!([])), "malformed selector"),
            (tree(json!({"$.a{1:2:3}": 1}), json!([])), "malformed selector"),
            (tree(json!({"$.a{}": 1}), json!([])), "malformed selector"),
            (tree(json!({"$.a{x}": 1}), json!([])), "malformed selector"),
            (tree(json!({"$.a{99999999999999999999}": 1}), json!([])), "malformed selector"),
            (tree(json!({"$.a{0:99999999999}": 1}), json!([])), "expands past"),
            (tree(json!({"$.a1": 1, "$.a{1,2}": 0}), json!([])), "bad cell"),
            (tree(json!({"$.a": true}), json!([])), "bad path status"),
            (tree(json!({"$.a": 2}), json!([])), "bad path status"),
            (tree(json!({"$.a": "1"}), json!([])), "bad path status"),
            (tree(json!({"$.a": 1.0}), json!([])), "bad path status"),
            (tree(deep, json!([])), "nest deeper"),
            (tree(json!([0]), json!([])), "bad shape reference"),
            (tree(json!([0]), json!([{"a": [0]}])), "bad shape reference"),
            (tree(json!({"a": [0, 1]}), json!([])), "bad shape reference"),
            (tree(json!({"a": [-1]}), json!([])), "bad shape reference"),
            (with("/labels", json!({})), "not as encode writes it"),
            (with("/counts/extracted", json!(99)), "not as encode writes it"),
            (with("/version", json!(2)), "version 1 ledger"),
            (with("/stage", json!("mapped")), "not as encode writes it"),
            (with("/extra", json!(1)), "not as encode writes it"),
            (without("shapes"), "shapes are objects"),
            (with("/source_document", json!(1)), "source_document"),
            (with("/shapes", json!([1])), "shapes are objects"),
            (with("/labels/property/entities", json!(["c2", "c1"])), "not as encode writes it"),
            (with("/labels/property/entities", json!(["c1", "c1"])), "not as encode writes it"),
            (with("/labels/property/fields/f", json!([0])), "not as encode writes it"),
            (with("/labels/property/fields/f", json!([99, null])), "bad cell"),
            (with("/labels/property/fields/f", json!([0.0, null])), "bad cell"),
            (with("/labels/property/fields/f", json!([[], null])), "not as encode writes it"),
            (with("/labels/property/fields/f", json!([[1, 0], null])), "not as encode writes it"),
            (with("/labels/property/fields/f", json!([[0, 0], null])), "not as encode writes it"),
            (with("/labels/property/more", json!({})), "not as encode writes it"),
            (tree(json!([4]), Value::Array(bomb)), "expands past"),
        ];
        for (bad, why) in cases {
            let error = decode(&bad).expect_err(&format!("{why}: {bad}"));
            assert!(error.contains(why), "{why}: got {error}");
        }
    }
}
