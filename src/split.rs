//! Reading legacy split data-group roots: a linked root too big for one IPFS block keeps its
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

use crate::canonical::canonical;
use crate::cids;
use serde_json::{json, Map, Value};
use std::borrow::Cow;

/// A root over this many canonical bytes is split.
pub const ROOT_LIMIT: usize = 2 * 1024 * 1024;
/// The most canonical bytes of a part block, and of a split root where it can be done.
pub const PART_LIMIT: usize = 1 << 20;

/// Only tests need the part bodies to exercise joining. Validation compares the root bytes.
struct Split {
    bytes: Vec<u8>,
    #[cfg(test)]
    parts: Vec<(String, Vec<u8>)>,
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
fn split(bytes: &[u8]) -> Option<Split> {
    if bytes.len() <= ROOT_LIMIT {
        return None;
    }
    let root: Value = serde_json::from_slice(bytes).ok()?;
    if root.get("entities").is_some() || is_split(&root) {
        return None;
    }
    let size = bytes.len();
    let listed = root.get("relationships")?.as_object()?;
    // Longest first; equal lengths in key order, so the same root always splits the same way.
    let mut lists: Vec<(&String, &Vec<Value>, usize)> = listed
        .iter()
        .filter_map(|(key, value)| {
            value.as_array().filter(|items| items.len() > 1).map(|items| (key, items, canonical(value).len()))
        })
        .collect();
    lists.sort_by(|a, b| b.2.cmp(&a.2).then_with(|| a.0.cmp(b.0)));
    let mut relationships: Map<String, Value> = listed.clone();
    #[cfg(test)]
    let mut blocks = Vec::new();
    let mut size = size;
    for (key, items, bytes) in lists {
        if size <= PART_LIMIT {
            break;
        }
        let mut links = Vec::new();
        let mut chunk: Vec<Value> = Vec::new();
        // "[" and "]", then each link and the comma before every link but the first.
        let mut used = 2;
        for item in items {
            let length = canonical(item).len();
            let more = length + usize::from(!chunk.is_empty());
            if !chunk.is_empty() && used + more > PART_LIMIT {
                let (cid, _part) = block(&Value::Array(std::mem::take(&mut chunk)));
                links.push(json!({ "/": cid }));
                #[cfg(test)]
                blocks.push((cid, _part));
                used = 2;
            }
            used += length + usize::from(!chunk.is_empty());
            chunk.push(item.clone());
        }
        let (cid, _part) = block(&Value::Array(chunk));
        links.push(json!({ "/": cid }));
        #[cfg(test)]
        blocks.push((cid, _part));
        let stand_in = json!({ "parts": links });
        size = size - bytes + canonical(&stand_in).len();
        relationships.insert(key.clone(), stand_in);
    }
    let mut value = root.as_object()?.clone();
    value.insert("relationships".to_string(), Value::Object(relationships));
    let value = Value::Object(value);
    Some(Split {
        bytes: canonical(&value).into_bytes(),
        #[cfg(test)]
        parts: blocks,
    })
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
    // A part read twice would let a small root stand for any number of links.
    let mut seen = std::collections::HashSet::new();
    let mut value = root.clone();
    if let Some(Value::Object(listed)) = value.get_mut("relationships") {
        for (key, list) in listed.iter_mut() {
            let Some(links) = parts(list) else {
                continue;
            };
            let mut items = Vec::new();
            for (at, link) in links.iter().enumerate() {
                let path = format!("/relationships/{key}/parts/{at}");
                let Some(target) =
                    link.as_object().filter(|fields| fields.len() == 1).and_then(|fields| fields.get("/")?.as_str())
                else {
                    findings.push((path, "a part must be a link".to_string()));
                    continue;
                };
                if !seen.insert(target.to_string()) {
                    findings.push((path, format!("part {target} is listed more than once")));
                    continue;
                }
                match fetch(target) {
                    Ok(part) => match part.as_array() {
                        Some(held) => items.extend(held.iter().cloned()),
                        None => findings.push((path, format!("part {target} is not a list of links"))),
                    },
                    Err(reason) => findings.push((path, format!("part {target} could not be read: {reason}"))),
                }
            }
            *list = Value::Array(items);
        }
    }
    (Cow::Owned(value), findings)
}

/// Whether `root` is the canonical split for the linked root `joined`: none
/// when that root is at most `ROOT_LIMIT` bytes, longest lists first otherwise.
/// Only for roots whose links are CIDs; the finding when it is not.
pub fn canonical_split(root: &Value, joined: &Value) -> Option<(String, String)> {
    let again = split(canonical(joined).as_bytes()).map(|done| done.bytes);
    (again != Some(canonical(root).into_bytes())).then(|| {
        (
            "/relationships".to_string(),
            format!("the parts are not the canonical split: a root of at most {ROOT_LIMIT} bytes is not split, and a bigger one moves its longest lists first, in parts of at most {PART_LIMIT} bytes"),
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
        assert_eq!(first.bytes, again.bytes);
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
    fn accepts_only_the_canonical_split() {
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
        // A big root cut another way: one list moved where the canonical split moves both.
        let mut other = value.clone();
        let (cid, _) = block(&value["relationships"]["k1"]);
        other["relationships"]["k1"] = json!({ "parts": [ { "/": cid } ] });
        assert!(canonical_split(&other, &value).is_some());
    }
}
