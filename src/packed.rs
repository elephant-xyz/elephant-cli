//! Packed data groups: one block holding a data group's root, its
//! relationships and the entities they link, instead of one block each.
//!
//! ```text
//! { "entities":      { "<entity cid>": <entity>, ... },
//!   "label":         <label>,
//!   "relationships": { "<key>": null | REL | [REL, ...] } }
//! ```
//!
//! A REL is a relationship block whose `from` and `to` hold the CID of an
//! entity as a plain string: `{"/": ...}` would be a real link in dag-json,
//! and the entity is not a block of its own. A root is packed when it is an
//! object with an `entities` member; `unpack` gives back the linked form,
//! with the CIDs the linked layout has, for the code that reads that, and
//! `validate` checks a root of either layout against its schema.

use crate::canonical::{canonical, cid, link};
use crate::cids;
use crate::lexicon::{Finding, Group, Source};
use serde_json::{json, Map, Value};
use std::borrow::Cow;
use std::collections::{BTreeMap, HashMap, HashSet};

/// Bitswap peers must support up to 2 MiB of block data, excluding CAR framing.
pub const LIMIT: usize = 2 << 20;

/// Whether a value holds a link anywhere.
fn linked(value: &Value) -> bool {
    match value {
        Value::Array(items) => items.iter().any(linked),
        Value::Object(fields) => link(value).is_some() || fields.values().any(linked),
        _ => false,
    }
}

/// An individual source's content is the only link that can leave a packed group.
pub fn extra_links(value: &Value) -> bool {
    let extra_link = |entity: &Value| {
        if crate::archive::individual(entity) && link(&entity["content"]).is_some() {
            return entity.as_object().is_some_and(|fields| fields.iter().any(|(key, v)| key != "content" && linked(v)));
        }
        linked(entity)
    };
    value.as_object().is_some_and(|root| {
        root.iter().any(|(key, v)| match (key.as_str(), v) {
            ("entities", Value::Object(entities)) => link(v).is_some() || entities.values().any(extra_link),
            _ => linked(v),
        })
    })
}

/// Encode a packed root, including one supplied already packed.
pub fn encode(value: &Value) -> Result<(String, Vec<u8>), String> {
    if !cids::dag_json(value) {
        return Err("packed root is not dag-json".into());
    }
    if extra_links(value) {
        return Err("packed root contains an extra link".into());
    }
    let text = canonical(value);
    if text.len() > LIMIT {
        return Err(format!("packed root is {} bytes, exceeding the {LIMIT}-byte limit", text.len()));
    }
    Ok((cids::of_json(value, &text).to_string(), text.into_bytes()))
}

/// Read each block under its canonical CID so unpacking recovers the same identities.
pub fn pack(root: &str, blocks: &BTreeMap<String, Vec<u8>>) -> Result<(String, Vec<u8>), String> {
    let read = |key: &str| {
        let bytes = blocks.get(key).ok_or_else(|| format!("missing block {key}"))?;
        let value: Value = serde_json::from_slice(bytes).map_err(|error| format!("{key}: {error}"))?;
        if cid(&value).to_string() != key {
            return Err(format!("block {key} does not match its canonical JSON"));
        }
        Ok(value)
    };
    let top = read(root)?;
    let fields = top.as_object().filter(|fields| fields.len() == 2).ok_or("expected label and relationships")?;
    let label = fields.get("label").filter(|label| *label != "Seed").ok_or("expected a non-Seed label")?;
    let mut entities = Map::new();
    let mut pack = |item: &Value| -> Result<Value, String> {
        let target = link(item).ok_or("expected a relationship link")?;
        let mut relation = read(target)?;
        for end in ["from", "to"] {
            let side = relation.get_mut(end).ok_or_else(|| format!("relationship {target} is missing {end}"))?;
            let cid = link(side).ok_or_else(|| format!("relationship {target} needs a link at {end}"))?.to_string();
            if !entities.contains_key(&cid) {
                entities.insert(cid.clone(), read(&cid)?);
            }
            *side = Value::String(cid);
        }
        Ok(relation)
    };
    let mut relationships = Map::new();
    let listed = fields.get("relationships").and_then(Value::as_object).ok_or("expected a relationships object")?;
    for (key, value) in listed {
        let packed = match value {
            Value::Null => Value::Null,
            Value::Array(items) => Value::Array(items.iter().map(&mut pack).collect::<Result<_, _>>()?),
            item => pack(item)?,
        };
        relationships.insert(key.clone(), packed);
    }
    encode(&json!({ "entities": entities, "label": label, "relationships": relationships }))
}

/// A packed data group as the linked layout holds it.
pub struct Unpacked {
    /// The data-group root, linking to its relationship blocks.
    pub root: Value,
    /// What the links below the root name: relationship blocks by CID, entities by key.
    pub blocks: HashMap<String, Value>,
    /// What is wrong with the packing itself: the JSON path and the message.
    pub findings: Vec<(String, String)>,
}

impl Unpacked {
    /// What `Group::validate` says, with nothing below the root looked up outside the block.
    pub fn validate(&self, group: &Group) -> Option<Vec<Finding>> {
        let inline = |pointer: &str| {
            self.blocks.get(pointer).map(Cow::Borrowed).ok_or_else(|| format!("{pointer} is not in the packed data group"))
        };
        group.validate(&self.root, &inline)
    }
}

/// The linked form of a packed data-group root; a root that is not packed comes back as it is.
pub fn unpack(packed: Value) -> Result<Unpacked, Value> {
    let Value::Object(mut root) = packed else {
        return Err(packed);
    };
    let Some(held) = root.shift_remove("entities") else {
        return Err(Value::Object(root));
    };
    let mut findings = Vec::new();
    let entities = match held {
        Value::Object(entities) => Some(entities),
        _ => {
            findings.push(("/entities".to_string(), "entities must be an object".to_string()));
            None
        }
    };
    let mut blocks = HashMap::new();
    let mut used = HashSet::new();
    // A REL back as a relationship block, and the link to it.
    let mut link = |mut block: Value, path: String| -> Value {
        for end in ["from", "to"] {
            let Some(target) = block.get(end) else { continue };
            let Value::String(entity) = target else {
                findings.push((format!("{path}/{end}"), format!("{end} must be a string key of entities")));
                continue;
            };
            if entities.as_ref().is_some_and(|entities| !entities.contains_key(entity)) {
                findings.push((format!("{path}/{end}"), format!("{end} {entity} is not a key of entities")));
            }
            used.insert(entity.clone());
            block[end] = json!({ "/": entity });
        }
        let cid = cid(&block).to_string();
        blocks.insert(cid.clone(), block);
        json!({ "/": cid })
    };
    if let Some(Value::Object(listed)) = root.get_mut("relationships") {
        for (key, value) in listed {
            let path = format!("/relationships/{key}");
            *value = match value.take() {
                Value::Null => continue,
                Value::Array(items) => {
                    items.into_iter().enumerate().map(|(at, item)| link(item, format!("{path}/{at}"))).collect()
                }
                item => link(item, path),
            };
        }
    }
    for (key, entity) in entities.into_iter().flatten() {
        if !used.contains(&key) {
            findings.push((format!("/entities/{key}"), format!("entity {key} is not referenced by any relationship")));
        }
        blocks.entry(key).or_insert(entity);
    }
    Ok(Unpacked { root: Value::Object(root), blocks, findings })
}

/// `unpack` for a root that is checked: also the finding only hashing shows,
/// an entity filed under a key that is not its CID. `None` when the root is not packed.
pub(crate) fn verify(packed: &Value) -> Option<Unpacked> {
    let held = packed.as_object()?.get("entities")?;
    let mut renamed = Vec::new();
    for (key, entity) in held.as_object().into_iter().flatten() {
        let own = cid(entity).to_string();
        if own != *key {
            renamed.push((format!("/entities/{key}"), format!("entity key {key} is not the CID of its value, {own}")));
        }
    }
    let mut unpacked = unpack(packed.clone()).ok()?;
    unpacked.findings.extend(renamed);
    Some(unpacked)
}

/// Validate a data-group root against its schema, a packed one as the linked
/// root it stands for, with nothing below it looked up outside the block, and a
/// split one (see `split`) as the linked root its parts join into.
/// Returns the findings about the packing or the split (JSON path and message) and what
/// `Group::validate` says.
pub fn validate<'a>(group: &Group, root: &Value, source: Source<'_, 'a>) -> (Vec<(String, String)>, Option<Vec<Finding>>) {
    let Some(unpacked) = verify(root) else {
        // A split root is checked as the linked root it stands for, its parts read through `source`.
        let (joined, mut findings) = crate::split::join(root, source);
        // Only the canonical split of a legacy root is valid.
        if findings.is_empty() && crate::split::is_split(root) {
            findings.extend(crate::split::canonical_split(root, &joined));
        }
        return (findings, group.validate(&joined, source));
    };
    let found = unpacked.validate(group);
    (unpacked.findings, found)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The packed blocks and the CIDs of their linked roots came from
    /// elephant-cli 1.x and a reference packer (tests/packed.rs).
    #[test]
    fn unpacks_to_the_linked_root_elephant_cli_1_wrote() {
        for (packed, linked) in [
            (
                include_str!("../tests/fixtures/packed/vector-1/packed.json"),
                "baguqeerad7ribhalqwds5cm4l4mpclt7cr4qbuyrv3rxex4n5bwvga4pewja",
            ),
            (
                include_str!("../tests/fixtures/packed/vector-2/packed.json"),
                "baguqeerap73zkcd4lmiy2blzhbmh6hwdivicucv7nfi5kqvrh5y2kvg4z5mq",
            ),
        ] {
            let unpacked = verify(&serde_json::from_str(packed).unwrap()).unwrap();
            assert_eq!(cid(&unpacked.root).to_string(), linked);
            assert!(unpacked.findings.is_empty(), "{:?}", unpacked.findings);
        }
    }
}
