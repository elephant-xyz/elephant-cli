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
/// Objects and shape references a reader follows down from the root.
const MAX_DEPTH: usize = 256;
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
    fn part<'a>(found: &regex::Captures<'a>, at: usize) -> &'a str {
        found.get(at).map_or("", |part| part.as_str())
    }
    // Numeric siblings by stem, end and subtree, in the order first met.
    type Group<'a> = (&'a str, &'a str, &'a Trie);
    let mut groups: Vec<(Group, Vec<u64>)> = Vec::new();
    let mut known: HashMap<Group, usize> = HashMap::new();
    for (key, kid) in &node.kids {
        // Never reinterpret leading zeros or split very large integers.
        let number = NUMBER
            .captures(key)
            .filter(|found| !part(found, 1).chars().last().is_some_and(|last| DIGIT.is_match(&last.to_string())));
        let Some(found) = number else {
            put(&mut out, key.replace('{', "{{"), pack(kid)?)?;
            continue;
        };
        let value = part(&found, 2).parse().map_err(|_| format!("bad number in {key}"))?;
        let group = (part(&found, 1), part(&found, 3), kid);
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
    if !retained.is_subset(extracted) {
        return Err("a retained source unit was not extracted".to_string());
    }
    let sources: BTreeSet<&str> = maps.iter().map(|(_, _, path, _)| path.as_str()).collect();
    let names: BTreeSet<&str> = extracted.iter().map(String::as_str).chain(sources.iter().copied()).collect();
    let ids: HashMap<&str, usize> = names.iter().enumerate().map(|(id, name)| (*name, id)).collect();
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

/// Read a ledger back, refusing anything `encode` could not have written.
pub fn decode(ledger: &Value) -> Result<Decoded, String> {
    let keys: BTreeSet<&str> = ledger.as_object().ok_or("a ledger is an object")?.keys().map(String::as_str).collect();
    if keys != BTreeSet::from(["counts", "labels", "paths", "shapes", "source_document", "version"]) {
        return Err(format!("a ledger has exactly counts, labels, paths, shapes, source_document and version, not {keys:?}"));
    }
    if ledger["version"] != VERSION {
        return Err(format!("not a version {VERSION} ledger"));
    }
    let document = ledger["source_document"].as_str().ok_or("source_document is a CID")?.to_string();
    let shapes = ledger["shapes"].as_array().filter(|shapes| shapes.iter().all(Value::is_object)).ok_or("shapes are objects")?;
    let mut rows = Vec::new();
    let mut budget = MAX_EXPANSION;
    unpack(&ledger["paths"], shapes, "", (shapes.len(), 0), &mut budget, &mut rows)?;
    let status: BTreeMap<String, Option<u8>> = rows.iter().cloned().collect();
    if status.len() != rows.len() {
        return Err("a path is listed twice".to_string());
    }
    let names: Vec<&String> = status.keys().collect();
    let mut maps = BTreeSet::new();
    for (label, group) in ledger["labels"].as_object().ok_or("labels is an object")? {
        let fields = group.as_object().filter(|group| group.len() == 2).and_then(|group| group.get("fields")?.as_object());
        let entities = group["entities"].as_array().and_then(|cids| cids.iter().map(Value::as_str).collect::<Option<Vec<_>>>());
        let (Some(fields), Some(entities)) = (fields, entities) else {
            return Err(format!("label {label} has exactly entities (CIDs) and fields"));
        };
        if !entities.windows(2).all(|pair| pair[0] < pair[1]) {
            return Err(format!("the entities of {label} are not sorted and unique"));
        }
        for (field, column) in fields {
            let cells = column.as_array().filter(|cells| cells.len() == entities.len());
            let cells = cells.ok_or(format!("{label}.{field} has one cell per entity"))?;
            for (cid, cell) in entities.iter().zip(cells) {
                let ids: Vec<Option<u64>> = match cell {
                    Value::Null => continue,
                    Value::Array(ids) => ids.iter().map(Value::as_u64).collect(),
                    one => vec![one.as_u64()],
                };
                let ids: Option<Vec<usize>> = ids.into_iter().map(|id| id.and_then(|id| usize::try_from(id).ok())).collect();
                let ids = ids.filter(|ids| !ids.is_empty() && ids.windows(2).all(|pair| pair[0] < pair[1]));
                let ids = ids
                    .filter(|ids| ids.iter().all(|id| *id < names.len()))
                    .ok_or(format!("bad cell {cell} in {label}.{field}"))?;
                maps.extend(ids.into_iter().map(|id| (label.clone(), cid.to_string(), names[id].clone(), field.clone())));
            }
        }
    }
    let pick = |wanted: fn(&Option<u8>) -> bool| -> BTreeSet<String> {
        status.iter().filter(|(_, terminal)| wanted(terminal)).map(|(name, _)| name.clone()).collect()
    };
    let (extracted, retained) = (pick(|terminal| terminal.is_some()), pick(|terminal| *terminal == Some(1)));
    let sources: BTreeSet<&String> = maps.iter().map(|(_, _, path, _)| path).collect();
    if let Some(path) = status.iter().find(|(name, terminal)| terminal.is_none() && !sources.contains(name)) {
        return Err(format!("{} is neither extracted nor mapped", path.0));
    }
    let counts = json!({
        "extracted": extracted.len(),
        "retained": retained.len(),
        "mapped": sources.len(),
        "mapped_retained": sources.iter().filter(|path| retained.contains(**path)).count(),
    });
    if ledger["counts"] != counts {
        return Err(format!("counts {} are not {counts}", ledger["counts"]));
    }
    Ok(Decoded { maps, extracted, retained, document })
}
