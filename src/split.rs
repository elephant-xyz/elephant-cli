//! Split data-group roots: a linked root too big for one IPFS block keeps its
//! longest relationship lists in part blocks instead of in itself.
//!
//! ```text
//! { "label":         <label>,
//!   "relationships": { "<key>": { "parts": [ {"/": <part cid>}, ... ] }, ... } }
//! part: [ {"/": <relationship cid>}, ... ]
//! ```
//!
//! Only a root whose canonical bytes pass `ROOT_LIMIT` (2 MiB, the largest
//! block Kubo and bitswap take) is split, so every root that fits in one block
//! keeps its bytes and its CID. Lists move out longest first, until the root is
//! at most `PART_LIMIT`; each part holds the next links of the list, in order,
//! in at most `PART_LIMIT` bytes. `join` gives back the linked root, the one
//! the data-group schema describes, for the code that reads it.
//!
//! An entity over `ROOT_LIMIT` (a `work` record listing every source unit of
//! a big capture) is split the same way, its own longest lists moving out:
//!
//! ```text
//! { "stage": "extracted", "source_units": { "parts": [ {"/": <part cid>}, ... ] } }
//! part: { "index": <n>, "items": [ "<source unit path>", ... ] }
//! ```
//!
//! Canonical JSON sorts a list of links by target, so `parts` loses the order
//! of the parts; a root's links are sorted again when joined, but an entity's
//! list keeps its order, so each of its parts says where it goes: `index` 0,
//! 1, ... in the order of the list.
//!
//! `join_entity` gives back the entity the class schema describes.

use crate::canonical::canonical;
use crate::cids;
use serde_json::{json, Map, Value};
use std::borrow::Cow;

/// A root over this many canonical bytes is split.
pub const ROOT_LIMIT: usize = 2 * 1024 * 1024;
/// The most canonical bytes of a part block, and of a split root where it can be done.
pub const PART_LIMIT: usize = 1 << 20;

/// Blocks by CID: their canonical bytes.
type Blocks = Vec<(String, Vec<u8>)>;

/// A root, split: its CID and canonical bytes, and every part block by CID.
pub struct Split {
    pub cid: String,
    pub bytes: Vec<u8>,
    pub parts: Blocks,
}

fn block(value: &Value) -> (String, Vec<u8>) {
    let text = canonical(value);
    (cids::of_json(value, &text).to_string(), text.into_bytes())
}

/// The value a split list stands in for: `{"parts": [link, ...]}`, nothing else.
fn parts(value: &Value) -> Option<&Vec<Value>> {
    value.as_object().filter(|fields| fields.len() == 1)?.get("parts")?.as_array()
}

/// Whether any relationship list of a root sits in part blocks.
pub fn is_split(root: &Value) -> bool {
    root.get("relationships").is_some_and(held)
}

/// Whether any list of a root's `relationships` sits in part blocks.
pub fn held(relationships: &Value) -> bool {
    relationships.as_object().is_some_and(|listed| listed.values().any(|value| parts(value).is_some()))
}

/// Split the linked root whose canonical bytes are `bytes` when they pass `ROOT_LIMIT`.
/// `None` when it fits, is not a linked root, or is split already. The lists are
/// cut in their canonical (sorted) order, so each part holds a run of them and
/// the joined parts give back the root byte for byte.
pub fn split(bytes: &[u8]) -> Option<Split> {
    if bytes.len() <= ROOT_LIMIT {
        return None;
    }
    let root: Value = serde_json::from_slice(bytes).ok()?;
    if root.get("entities").is_some() || is_split(&root) {
        return None;
    }
    let listed = root.get("relationships")?.as_object()?;
    let (relationships, blocks) = cut(listed, bytes.len(), false);
    let mut value = root.as_object()?.clone();
    value.insert("relationships".to_string(), Value::Object(relationships));
    let value = Value::Object(value);
    let (cid, bytes) = block(&value);
    Some(Split { cid, bytes, parts: blocks })
}

/// The lists of `listed` (those of more than one item) moved into part blocks, longest first, until the
/// block holding them, `size` canonical bytes as it was, is at most `PART_LIMIT`: `listed` with each moved
/// list replaced by `{"parts": [link, ...]}`, and the part blocks by CID. A part is the list of its items,
/// or with `ordered` `{"index": <n>, "items": [...]}`: canonical JSON sorts a list of links by target, so
/// the `parts` of a list whose order counts (an entity's) say where each part goes.
fn cut(listed: &Map<String, Value>, size: usize, ordered: bool) -> (Map<String, Value>, Blocks) {
    // `{"index":`, at most 20 digits, `,"items":` and `}` around the list of an ordered part.
    let frame = if ordered { 40 } else { 0 };
    let part = |index: usize, chunk: Vec<Value>| match ordered {
        true => block(&json!({ "index": index, "items": chunk })),
        false => block(&Value::Array(chunk)),
    };
    // Longest first; equal lengths in key order, so the same block always splits the same way.
    let mut lists: Vec<(&String, &Vec<Value>, usize)> = listed
        .iter()
        .filter_map(|(key, value)| {
            value.as_array().filter(|items| items.len() > 1).map(|items| (key, items, canonical(value).len()))
        })
        .collect();
    lists.sort_by(|a, b| b.2.cmp(&a.2).then_with(|| a.0.cmp(b.0)));
    let mut moved: Map<String, Value> = listed.clone();
    let mut blocks = Vec::new();
    let mut size = size;
    for (key, items, length) in lists {
        if size <= PART_LIMIT {
            break;
        }
        let mut links = Vec::new();
        let mut chunk: Vec<Value> = Vec::new();
        // "[" and "]", then each item and the comma before every item but the first.
        let mut used = 2 + frame;
        for item in items {
            let length = canonical(item).len();
            let more = length + usize::from(!chunk.is_empty());
            if !chunk.is_empty() && used + more > PART_LIMIT {
                let (cid, bytes) = part(links.len(), std::mem::take(&mut chunk));
                links.push(json!({ "/": cid }));
                blocks.push((cid, bytes));
                used = 2 + frame;
            }
            used += length + usize::from(!chunk.is_empty());
            chunk.push(item.clone());
        }
        let (cid, bytes) = part(links.len(), chunk);
        links.push(json!({ "/": cid }));
        blocks.push((cid, bytes));
        let stand_in = json!({ "parts": links });
        size = size - length + canonical(&stand_in).len();
        moved.insert(key.clone(), stand_in);
    }
    (moved, blocks)
}

/// A split root joined back into the linked root it stands for, with each part
/// read through `fetch` (given the link's target as written); a root that is not
/// split comes back unchanged. Also gives what is wrong with the split: the JSON path and the message.
pub fn join<'r, 'f>(
    root: &'r Value,
    fetch: &dyn Fn(&str) -> Result<Cow<'f, Value>, String>,
) -> (Cow<'r, Value>, Vec<(String, String)>) {
    if !is_split(root) {
        return (Cow::Borrowed(root), Vec::new());
    }
    let mut findings = Vec::new();
    let mut value = root.clone();
    if let Some(Value::Object(listed)) = value.get_mut("relationships") {
        gather(listed, "/relationships", false, fetch, &mut findings);
    }
    (Cow::Owned(value), findings)
}

/// Each list of `listed` held in parts replaced by the items of its parts, read through `fetch`: in the
/// order listed, or with `ordered` in the order of each part's `index` (see `cut`). What is wrong, by JSON
/// path under `at`.
fn gather<'f>(
    listed: &mut Map<String, Value>,
    at: &str,
    ordered: bool,
    fetch: &dyn Fn(&str) -> Result<Cow<'f, Value>, String>,
    findings: &mut Vec<(String, String)>,
) {
    // A part read twice would let a small block stand for any number of items.
    let mut seen = std::collections::HashSet::new();
    for (key, list) in listed.iter_mut() {
        let Some(links) = parts(list) else {
            continue;
        };
        let mut held: Vec<(usize, Vec<Value>)> = Vec::new();
        for (index, link) in links.iter().enumerate() {
            let path = format!("{at}/{key}/parts/{index}");
            let Some(target) = link.as_object().filter(|fields| fields.len() == 1).and_then(|fields| fields.get("/")?.as_str())
            else {
                findings.push((path, "a part must be a link".to_string()));
                continue;
            };
            if !seen.insert(target.to_string()) {
                findings.push((path, format!("part {target} is listed more than once")));
                continue;
            }
            let part = match fetch(target) {
                Ok(part) => part,
                Err(reason) => {
                    findings.push((path, format!("part {target} could not be read: {reason}")));
                    continue;
                }
            };
            let read = match ordered {
                true => part.as_object().filter(|fields| fields.len() == 2).and_then(|fields| {
                    Some((usize::try_from(fields.get("index")?.as_u64()?).ok()?, fields.get("items")?.as_array()?))
                }),
                false => part.as_array().map(|items| (index, items)),
            };
            match read {
                Some((place, items)) => held.push((place, items.clone())),
                None if ordered => {
                    findings.push((path, format!("part {target} is not an object of an index and a list of items")))
                }
                None => findings.push((path, format!("part {target} is not a list of links"))),
            }
        }
        held.sort_by_key(|(place, _)| *place);
        if ordered && held.iter().enumerate().any(|(index, (place, _))| index != *place) && held.len() == links.len() {
            findings.push((
                format!("{at}/{key}/parts"),
                "the parts' indexes are not 0 to one less than the number of parts".to_string(),
            ));
        }
        *list = Value::Array(held.into_iter().flat_map(|(_, items)| items).collect());
    }
}

/// Whether `root` is the split `hash` writes for the linked root `joined`: none
/// when that root is at most `ROOT_LIMIT` bytes, longest lists first otherwise.
/// Only for roots whose links are CIDs; the finding when it is not.
pub fn canonical_split(root: &Value, joined: &Value) -> Option<(String, String)> {
    let again = split(canonical(joined).as_bytes()).map(|done| done.bytes);
    (again != Some(canonical(root).into_bytes())).then(|| {
        (
            "/relationships".to_string(),
            format!("the parts are not the split hash writes: a root of at most {ROOT_LIMIT} bytes is not split, and a bigger one moves its longest lists first, in parts of at most {PART_LIMIT} bytes"),
        )
    })
}

/// The link targets of a split root's parts, as written.
pub fn targets(root: &Value) -> Vec<&str> {
    let listed = root.get("relationships").and_then(Value::as_object);
    listed
        .into_iter()
        .flat_map(|listed| listed.values())
        .filter_map(parts)
        .flatten()
        .filter_map(|link| link.get("/")?.as_str())
        .collect()
}

/// The value of an entity field held in parts: `{"parts": [link, ...]}` with at least one link and
/// nothing else, so no value an entity writes itself is taken for one.
fn held_parts(value: &Value) -> Option<&Vec<Value>> {
    parts(value).filter(|links| !links.is_empty() && links.iter().all(|link| crate::canonical::link(link).is_some()))
}

/// Whether an entity keeps any list in part blocks (see `entity`).
pub fn is_split_entity(entity: &Value) -> bool {
    entity.as_object().is_some_and(split_fields)
}

/// `is_split_entity` for the fields of an entity.
pub fn split_fields(fields: &Map<String, Value>) -> bool {
    !fields.contains_key("relationships") && fields.values().any(|value| held_parts(value).is_some())
}

/// Split the entity whose canonical bytes are `bytes` when they pass `ROOT_LIMIT`, as `split` does a root:
/// its longest lists (a `work` record's `source_units`) move to part blocks of at most `PART_LIMIT` bytes,
/// `"<field>": {"parts": [link, ...]}`, until the entity is at most `PART_LIMIT`. `None` when it fits, is
/// not an object, is a data-group root or is split already; an entity with no list to move is left as it is.
pub fn entity(bytes: &[u8]) -> Option<Split> {
    if bytes.len() <= ROOT_LIMIT {
        return None;
    }
    let value: Value = serde_json::from_slice(bytes).ok()?;
    let fields = value.as_object()?;
    if fields.contains_key("relationships") || fields.contains_key("entities") || is_split_entity(&value) {
        return None;
    }
    let (moved, blocks) = cut(fields, bytes.len(), true);
    if blocks.is_empty() {
        return None;
    }
    let (cid, bytes) = block(&Value::Object(moved));
    Some(Split { cid, bytes, parts: blocks })
}

/// A split entity joined back into the entity it stands for, each part read through `fetch`; an entity
/// that is not split comes back unchanged. Also what is wrong with the split: the JSON path and the message.
pub fn join_entity<'r, 'f>(
    entity: &'r Value,
    fetch: &dyn Fn(&str) -> Result<Cow<'f, Value>, String>,
) -> (Cow<'r, Value>, Vec<(String, String)>) {
    if !is_split_entity(entity) {
        return (Cow::Borrowed(entity), Vec::new());
    }
    let mut findings = Vec::new();
    let mut value = entity.clone();
    if let Value::Object(fields) = &mut value {
        gather(fields, "", true, fetch, &mut findings);
    }
    (Cow::Owned(value), findings)
}

/// Whether `entity` is the split `hash` writes for the entity `joined`: none when that entity is at
/// most `ROOT_LIMIT` bytes, longest lists first otherwise. The finding when it is not.
pub fn canonical_entity(entity: &Value, joined: &Value) -> Option<(String, String)> {
    let again = self::entity(canonical(joined).as_bytes()).map(|done| done.bytes);
    (again != Some(canonical(entity).into_bytes())).then(|| {
        (
            String::new(),
            format!("the parts are not the split hash writes: an entity of at most {ROOT_LIMIT} bytes is not split, and a bigger one moves its longest lists first, in parts of at most {PART_LIMIT} bytes"),
        )
    })
}

/// The link targets of a split entity's parts, as written.
pub fn entity_targets(entity: &Value) -> Vec<&str> {
    entity
        .as_object()
        .into_iter()
        .flat_map(|fields| fields.values())
        .filter_map(held_parts)
        .flatten()
        .filter_map(|link| link.get("/")?.as_str())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    /// A linked root with `counts[i]` relationships under key `k<i>`, each a distinct dag-json link.
    fn root(counts: &[usize]) -> Value {
        let mut listed = Map::new();
        for (at, count) in counts.iter().enumerate() {
            let links: Vec<Value> = (0..*count)
                .map(|n| json!({ "/": cids::of_json(&json!({"k": at, "n": n}), &format!("{at}-{n}")).to_string() }))
                .collect();
            listed.insert(format!("k{at}"), Value::Array(links));
        }
        listed.insert("one".to_string(), json!({ "/": "bafkreibvbfvy4kp3isu76fy7n63rlrqqb3xskyf2iv5lxzvy7ntlexbw3m" }));
        json!({ "label": "County", "relationships": listed })
    }

    fn bytes(value: &Value) -> Vec<u8> {
        canonical(value).into_bytes()
    }

    #[test]
    fn leaves_a_root_that_fits_alone() {
        let value = root(&[100, 5]);
        assert!(split(&bytes(&value)).is_none());
        // Up to the limit itself.
        let bare = bytes(&json!({ "label": "", "relationships": value["relationships"] })).len();
        let padded = json!({ "label": "x".repeat(ROOT_LIMIT - bare), "relationships": value["relationships"] });
        assert_eq!(bytes(&padded).len(), ROOT_LIMIT);
        assert!(split(&bytes(&padded)).is_none());
    }

    #[test]
    fn splits_the_longest_lists_until_the_root_fits_and_joins_back() {
        // About 2.8 MB, like Fulton 14 007800070969: four long lists and two short ones.
        let value = root(&[11_116, 11_116, 8_892, 8_892, 8, 2]);
        let total = bytes(&value);
        assert!(total.len() > ROOT_LIMIT, "{}", total.len());
        let done = split(&total).expect("split");
        let split_root: Value = serde_json::from_slice(&done.bytes).unwrap();
        assert!(done.bytes.len() <= PART_LIMIT, "root {}", done.bytes.len());
        assert_eq!(done.bytes, canonical(&split_root).into_bytes());
        assert!(done.parts.iter().all(|(_, part)| part.len() <= PART_LIMIT));
        // The short lists and the single link stay in the root as they were.
        let canon: Value = serde_json::from_slice(&total).unwrap();
        for key in ["k4", "k5", "one"] {
            assert_eq!(split_root["relationships"][key], canon["relationships"][key]);
        }
        let held: HashMap<String, Value> =
            done.parts.iter().map(|(cid, bytes)| (cid.clone(), serde_json::from_slice(bytes).unwrap())).collect();
        for (cid, bytes) in &done.parts {
            let value: Value = serde_json::from_slice(bytes).unwrap();
            assert_eq!(cids::of_json(&value, std::str::from_utf8(bytes).unwrap()).to_string(), *cid);
        }
        let fetch = |target: &str| held.get(target).map(|value| Cow::Owned(value.clone())).ok_or_else(|| "absent".to_string());
        let (joined, findings) = join(&split_root, &fetch);
        assert!(findings.is_empty(), "{findings:?}");
        // Byte for byte the linked root, so it has the linked root's CID.
        assert_eq!(bytes(&joined), total);
    }

    #[test]
    fn splits_the_same_way_every_time_and_not_twice() {
        let value = root(&[20_000, 20_000]);
        let first = split(&bytes(&value)).unwrap();
        let again = split(&bytes(&value)).unwrap();
        assert_eq!(first.cid, again.cid);
        assert_eq!(first.parts, again.parts);
        let split_root: Value = serde_json::from_slice(&first.bytes).unwrap();
        assert!(is_split(&split_root));
        // Not twice, however big: a root with parts is never split again.
        let padded = json!({ "label": "x".repeat(ROOT_LIMIT), "relationships": split_root["relationships"] });
        assert!(split(&bytes(&padded)).is_none());
    }

    #[test]
    fn a_long_list_takes_several_parts_in_order() {
        let value = root(&[40_000]);
        let done = split(&bytes(&value)).unwrap();
        let split_root: Value = serde_json::from_slice(&done.bytes).unwrap();
        let listed = split_root["relationships"]["k0"]["parts"].as_array().unwrap();
        assert_eq!(listed.len(), done.parts.len());
        assert!(listed.len() >= 3, "{}", listed.len());
        assert_eq!(targets(&split_root).len(), listed.len());
    }

    #[test]
    fn join_reports_a_missing_or_malformed_part() {
        let value = json!({ "label": "County", "relationships": {
            "a": { "parts": [ { "/": "bafkreibvbfvy4kp3isu76fy7n63rlrqqb3xskyf2iv5lxzvy7ntlexbw3m" } ] },
            "b": { "parts": [ "not a link" ] } } });
        let fetch = |_: &str| -> Result<Cow<'_, Value>, String> { Ok(Cow::Owned(json!({"x": 1}))) };
        let (_, findings) = join(&value, &fetch);
        assert_eq!(findings.len(), 2, "{findings:?}");
        assert!(findings[0].1.contains("is not a list of links"));
        assert_eq!(findings[1].0, "/relationships/b/parts/0");
    }

    #[test]
    fn join_reads_a_part_once() {
        let part = "bafkreibvbfvy4kp3isu76fy7n63rlrqqb3xskyf2iv5lxzvy7ntlexbw3m";
        let value = json!({ "label": "County", "relationships": {
            "a": { "parts": [ { "/": part }, { "/": part } ] }, "b": { "parts": [ { "/": part } ] } } });
        let fetch = |_: &str| -> Result<Cow<'_, Value>, String> { Ok(Cow::Owned(json!([{ "/": part }]))) };
        let (joined, findings) = join(&value, &fetch);
        assert_eq!(findings.len(), 2, "{findings:?}");
        assert!(findings.iter().all(|finding| finding.1.contains("listed more than once")), "{findings:?}");
        assert_eq!(joined["relationships"]["a"].as_array().map(Vec::len), Some(1));
        assert_eq!(joined["relationships"]["b"].as_array().map(Vec::len), Some(0));
    }

    #[test]
    fn accepts_only_the_split_hash_writes() {
        let value = root(&[20_000, 20_000]);
        let done = split(&bytes(&value)).unwrap();
        let written: Value = serde_json::from_slice(&done.bytes).unwrap();
        assert_eq!(canonical_split(&written, &value), None);
        // A small root that was split anyway.
        let small = root(&[3, 2]);
        let (cid, _) = block(&small["relationships"]["k0"]);
        let mut forged = small.clone();
        forged["relationships"]["k0"] = json!({ "parts": [ { "/": cid } ] });
        assert!(canonical_split(&forged, &small).is_some());
        // A big root cut another way: one list moved where hash moves both.
        let mut other = value.clone();
        let (cid, _) = block(&value["relationships"]["k1"]);
        other["relationships"]["k1"] = json!({ "parts": [ { "/": cid } ] });
        assert!(canonical_split(&other, &value).is_some());
    }

    /// A `work` record listing `count` source-unit paths, like the extracted work of a big CAMA capture.
    fn work(count: usize) -> Value {
        let units: Vec<Value> =
            (0..count).map(|n| json!(format!("$.sales[{}].details['sale-row'].values[{}]", n / 7, n % 7))).collect();
        json!({ "stage": "extracted", "source_units": units })
    }

    fn fetcher<'h>(held: &'h HashMap<String, Value>) -> impl Fn(&str) -> Result<Cow<'h, Value>, String> + 'h {
        move |target: &str| held.get(target).map(Cow::Borrowed).ok_or_else(|| "absent".to_string())
    }

    #[test]
    fn leaves_an_entity_that_fits_byte_for_byte() {
        let small = work(1_000);
        assert!(entity(&bytes(&small)).is_none());
        // Up to the limit itself, and a byte over it is split.
        let bare = bytes(&json!({ "stage": "extracted", "source_units": ["", "x"] })).len();
        let at = json!({ "stage": "extracted", "source_units": ["", "x".repeat(ROOT_LIMIT - bare + 1)] });
        assert_eq!(bytes(&at).len(), ROOT_LIMIT);
        assert!(entity(&bytes(&at)).is_none());
        let over = json!({ "stage": "extracted", "source_units": ["", "x".repeat(ROOT_LIMIT - bare + 2)] });
        assert!(entity(&bytes(&over)).is_some());
        // Not an entity: a root, a packed root, a list.
        let listed = Value::Array(vec![json!("x".repeat(ROOT_LIMIT)), json!("y")]);
        assert!(entity(&bytes(&listed)).is_none());
        let root = json!({ "label": "x".repeat(ROOT_LIMIT), "relationships": {} });
        assert!(entity(&bytes(&root)).is_none());
        // Nothing to move: one huge string stays as it is, and is refused as too large later.
        assert!(entity(&bytes(&json!({ "text": "x".repeat(ROOT_LIMIT + 1) }))).is_none());
    }

    #[test]
    fn splits_a_big_work_record_into_parts_and_joins_back() {
        // 60,000 paths, about 3 MB, like the Fulton 14 007800070969 work record that failed as one block.
        let value = work(60_000);
        let total = bytes(&value);
        assert!(total.len() > ROOT_LIMIT, "{}", total.len());
        let done = entity(&total).expect("split");
        let split: Value = serde_json::from_slice(&done.bytes).unwrap();
        assert!(done.bytes.len() <= PART_LIMIT, "entity {}", done.bytes.len());
        assert!(done.parts.len() >= 3, "{}", done.parts.len());
        assert!(done.parts.iter().all(|(_, part)| part.len() <= PART_LIMIT));
        assert_eq!(split["stage"], json!("extracted"));
        assert!(is_split_entity(&split));
        assert_eq!(entity_targets(&split).len(), done.parts.len());
        for (cid, bytes) in &done.parts {
            let value: Value = serde_json::from_slice(bytes).unwrap();
            assert_eq!(cids::of_json(&value, std::str::from_utf8(bytes).unwrap()).to_string(), *cid);
        }
        let held: HashMap<String, Value> =
            done.parts.iter().map(|(cid, bytes)| (cid.clone(), serde_json::from_slice(bytes).unwrap())).collect();
        let (joined, findings) = join_entity(&split, &fetcher(&held));
        assert!(findings.is_empty(), "{findings:?}");
        // The paths in their order, byte for byte the entity as it was.
        assert_eq!(bytes(&joined), total);
        assert_eq!(canonical_entity(&split, &joined), None);
        // The same way every time, and never twice.
        let again = entity(&total).unwrap();
        assert_eq!((again.cid, again.parts), (done.cid, done.parts));
        assert!(entity(&bytes(&json!({ "pad": "x".repeat(ROOT_LIMIT), "source_units": split["source_units"] }))).is_none());
    }

    #[test]
    fn join_entity_leaves_others_and_reports_a_bad_split() {
        // A field shaped like parts but holding no link is the entity's own value.
        let own = json!({ "parts": ["a", "b"] });
        assert!(!is_split_entity(&json!({ "notes": own })));
        let fetch = |_: &str| -> Result<Cow<'_, Value>, String> { Err("absent".to_string()) };
        let plain = work(3);
        assert!(matches!(join_entity(&plain, &fetch).0, Cow::Borrowed(_)));
        let part = "bafkreibvbfvy4kp3isu76fy7n63rlrqqb3xskyf2iv5lxzvy7ntlexbw3m";
        let broken = json!({ "stage": "extracted", "source_units": { "parts": [ { "/": part }, { "/": part } ] } });
        let (_, findings) = join_entity(&broken, &fetch);
        assert_eq!(findings.len(), 2, "{findings:?}");
        assert_eq!(findings[0].0, "/source_units/parts/0");
        assert!(findings[0].1.contains("could not be read"));
        assert!(findings[1].1.contains("listed more than once"));
        // A small entity split anyway is not the split hash writes.
        let (cid, part_bytes) = block(&json!({ "index": 0, "items": plain["source_units"] }));
        let forged = json!({ "stage": "extracted", "source_units": { "parts": [ { "/": cid.clone() } ] } });
        let held = HashMap::from([(cid, serde_json::from_slice::<Value>(&part_bytes).unwrap())]);
        let (joined, findings) = join_entity(&forged, &fetcher(&held));
        assert!(findings.is_empty(), "{findings:?}");
        assert_eq!(*joined, plain);
        assert!(canonical_entity(&forged, &joined).is_some());
        // A part that is a bare list, or parts whose indexes skip one, are findings.
        let (bare, bare_bytes) = block(&plain["source_units"]);
        let (late, late_bytes) = block(&json!({ "index": 2, "items": ["a"] }));
        let held: HashMap<String, Value> = [(bare.clone(), bare_bytes), (late.clone(), late_bytes)]
            .into_iter()
            .map(|(cid, bytes)| (cid, serde_json::from_slice(&bytes).unwrap()))
            .collect();
        let odd = json!({ "stage": "extracted", "source_units": { "parts": [ { "/": bare } ] } });
        let (_, findings) = join_entity(&odd, &fetcher(&held));
        assert!(findings[0].1.contains("not an object of an index and a list of items"), "{findings:?}");
        let skipped = json!({ "stage": "extracted", "source_units": { "parts": [ { "/": late } ] } });
        let (_, findings) = join_entity(&skipped, &fetcher(&held));
        assert_eq!(
            findings,
            vec![(
                "/source_units/parts".to_string(),
                "the parts' indexes are not 0 to one less than the number of parts".to_string()
            )]
        );
    }
}
