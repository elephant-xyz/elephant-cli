//! DataGroupIndex v3: a county CAR's index as the lexicon's Upload data group.
//!
//! The index, its shards and their references are lexicon records (`data_group_index`,
//! `data_group_index_shard`, `data_group_reference`) written in the packed layout every other group
//! uses: entities by the CID they have in the linked layout, relationships with `from` and `to` as
//! plain CID strings. A county does not fit in one 2 MiB block, so the shard-to-reference
//! relationships move to parts, one per shard:
//!
//! ```text
//! root  {"entities": {<index>, <shard>...}, "label": "Upload",
//!        "relationships": {"data_group_index_has_data_group_index_shard": [{"from", "to"}...],
//!                          "data_group_index_shard_has_data_group_reference": {"parts": [{"/": <part>}...]}}}
//! part  {"entities": {<reference>...}, "relationships": [{"from": <shard>, "to": <reference>}...]}
//! ```
//!
//! A reference is `{"block_cid": {"/": <group>}, "position"}`: its link is what reaches the data
//! group, so pinning the root pins every group. `merkle_cid` is computed exactly as
//! `scripts/upload-merkle-cid.mjs` in the lexicon computes it. Parts are listed in canonical link
//! order; each names its shard in `from`.

use crate::canonical::{canonical, cid as block_cid, link};
use crate::cids::{self, DAG_JSON, RAW};
use cid::Cid;
use serde_json::{json, Map, Value};
use std::collections::{HashMap, HashSet};

pub const LABEL: &str = "Upload";
pub const VERSION: &str = "3";
pub const SHARDS: &str = "data_group_index_has_data_group_index_shard";
pub const REFERENCES: &str = "data_group_index_shard_has_data_group_reference";
/// The lexicon's `data_group_reference.position` maximum is 4999.
pub const SHARD: usize = 5000;
const LIMIT: usize = 2_097_152;

/// The merkle_cid of a record with one many-relationship: raw sha2-256 CID of the canonical
/// `{class, properties, children}`. `children` are already in position order.
pub fn merkle(class: &str, properties: &Value, relationship: &str, children: &[String]) -> String {
    merkle_of(class, properties, json!({ relationship: children }))
}

/// The merkle_cid of a record whose `children` are already in their lexicon order: an id string for
/// a single relationship, a list for a many-relationship.
pub fn merkle_of(class: &str, properties: &Value, children: Value) -> String {
    let preimage = json!({ "children": children, "class": class, "properties": properties });
    cids::of(RAW, canonical(&preimage).as_bytes()).to_string()
}

/// The packed form of a relationship, and the CID of its linked block, which orders a list.
fn relationship(from: &str, to: &str) -> (String, Value) {
    let linked = block_cid(&json!({ "from": { "/": from }, "to": { "/": to } })).to_string();
    (linked, json!({ "from": from, "to": to }))
}

fn sorted(mut relationships: Vec<(String, Value)>) -> Vec<Value> {
    relationships.sort_by(|a, b| a.0.cmp(&b.0));
    relationships.into_iter().map(|(_, value)| value).collect()
}

/// One shard: its entity, the entity's key, its merkle_cid and its part block.
pub struct Part {
    pub entity: Value,
    pub key: String,
    pub merkle: String,
    pub bytes: String,
}

/// The shard at `position` listing `groups` in order, and its part block.
pub fn part(position: usize, groups: &[String]) -> Result<Part, String> {
    if groups.is_empty() || groups.len() > SHARD {
        return Err(format!("a shard holds 1 to {SHARD} data groups, not {}", groups.len()));
    }
    let merkle = merkle("data_group_index_shard", &json!({ "position": position }), REFERENCES, groups);
    let entity = json!({ "merkle_cid": merkle, "position": position });
    let key = block_cid(&entity).to_string();
    let mut entities = Map::new();
    let mut relationships = Vec::with_capacity(groups.len());
    for (at, group) in groups.iter().enumerate() {
        let reference = json!({ "block_cid": { "/": group }, "position": at });
        let to = block_cid(&reference).to_string();
        relationships.push(relationship(&key, &to));
        entities.insert(to, reference);
    }
    let bytes = canonical(&json!({ "entities": entities, "relationships": sorted(relationships) }));
    if bytes.len() > LIMIT {
        return Err(format!("shard {position} is {} bytes, over the {LIMIT}-byte block limit", bytes.len()));
    }
    Ok(Part { entity, key, merkle, bytes })
}

/// The root block over `parts` (in shard order) and the CIDs of their blocks.
pub fn root(schema: &str, count: u64, configuration: Option<&str>, parts: &[(Part, String)]) -> Result<String, String> {
    let mut properties = json!({ "count": count, "format_version": VERSION, "label": "DataGroupIndex", "schema": schema });
    if let Some(configuration) = configuration {
        properties["configuration"] = json!(configuration);
    }
    let merkles: Vec<String> = parts.iter().map(|(part, _)| part.merkle.clone()).collect();
    let mut index = properties.clone();
    index["merkle_cid"] = json!(merkle("data_group_index", &properties, SHARDS, &merkles));
    let key = block_cid(&index).to_string();
    let mut entities = Map::new();
    entities.insert(key.clone(), index);
    let mut relationships = Vec::with_capacity(parts.len());
    for (part, _) in parts {
        relationships.push(relationship(&key, &part.key));
        entities.insert(part.key.clone(), part.entity.clone());
    }
    let links: Vec<Value> = parts.iter().map(|(_, cid)| json!({ "/": cid })).collect();
    let bytes = canonical(&json!({
        "entities": entities,
        "label": LABEL,
        "relationships": { SHARDS: sorted(relationships), REFERENCES: { "parts": links } },
    }));
    if bytes.len() > LIMIT {
        return Err(format!("the index is {} bytes, over the {LIMIT}-byte block limit", bytes.len()));
    }
    Ok(bytes)
}

/// A shard as the root declares it.
struct Head {
    position: usize,
    merkle: String,
    entity: Value,
}

/// What the root of a v3 CAR says, checked.
pub struct Upload {
    pub schema: String,
    pub count: u64,
    pub parts: Vec<Cid>,
    heads: HashMap<String, Head>,
    /// The index entity under its key.
    index: (String, Value),
}

fn key_of(key: &str, entity: &Value) -> Result<(), String> {
    match block_cid(entity).to_string() == key {
        true => Ok(()),
        false => Err(format!("entity {key} is not under the CID of its canonical JSON")),
    }
}

fn dag_json(value: &Value) -> Option<Cid> {
    Cid::try_from(link(value)?).ok().filter(|cid| cid.codec() == DAG_JSON)
}

fn exact(value: &Value, keys: &[&str]) -> bool {
    value.as_object().is_some_and(|fields| fields.len() == keys.len() && keys.iter().all(|key| fields.contains_key(*key)))
}

fn cid_text(value: &Value) -> Option<String> {
    value.as_str().filter(|text| cids::parses(text)).map(str::to_owned)
}

/// The packed relationships of a list, each `{"from", "to"}` of two strings.
fn pairs(value: &Value) -> Result<Vec<(&str, &str)>, String> {
    let items = value.as_array().filter(|items| !items.is_empty()).ok_or("a relationship list must be a nonempty array")?;
    items
        .iter()
        .map(|item| match (exact(item, &["from", "to"]), item["from"].as_str(), item["to"].as_str()) {
            (true, Some(from), Some(to)) => Ok((from, to)),
            _ => Err("a relationship must hold only from and to, as CID strings".to_string()),
        })
        .collect()
}

impl Upload {
    pub fn read(root: &Value) -> Result<Self, String> {
        if !exact(root, &["entities", "label", "relationships"]) || root["label"] != LABEL {
            return Err("an Upload root holds only entities, label \"Upload\" and relationships".into());
        }
        let entities = root["entities"].as_object().ok_or("entities must be an object")?;
        let relationships = &root["relationships"];
        if !exact(relationships, &[SHARDS, REFERENCES]) || !exact(&relationships[REFERENCES], &["parts"]) {
            return Err(format!("relationships hold only {SHARDS} and {REFERENCES} as {{\"parts\": [...]}}"));
        }
        let parts: Vec<Cid> = relationships[REFERENCES]["parts"]
            .as_array()
            .filter(|parts| !parts.is_empty())
            .and_then(|parts| parts.iter().map(dag_json).collect())
            .ok_or("parts must be a nonempty array of DAG-JSON links")?;
        if parts.iter().collect::<HashSet<_>>().len() != parts.len() {
            return Err("a part is listed twice".into());
        }
        let edges = pairs(&relationships[SHARDS])?;
        let index = edges[0].0;
        if edges.iter().any(|(from, _)| *from != index) {
            return Err("every shard relationship must come from the one index".into());
        }
        let record = entities.get(index).ok_or("the index entity is missing")?;
        key_of(index, record)?;
        let mut fields = vec!["count", "format_version", "label", "merkle_cid", "schema"];
        if record.get("configuration").is_some() {
            fields.push("configuration");
        }
        if !exact(record, &fields) || record["label"] != "DataGroupIndex" || record["format_version"] != VERSION {
            return Err("the index must be a data_group_index with label DataGroupIndex and format_version \"3\"".into());
        }
        let schema = cid_text(&record["schema"]).ok_or("schema must be a CID string")?;
        let count = record["count"].as_u64().filter(|count| *count > 0).ok_or("count must be a positive integer")?;
        if record.get("configuration").is_some_and(|value| cid_text(value).is_none()) {
            return Err("configuration must be a CID string".into());
        }
        let mut heads = HashMap::new();
        let mut merkles = vec![None; edges.len()];
        for (_, shard) in &edges {
            let entity = entities.get(*shard).ok_or_else(|| format!("shard {shard} is missing"))?;
            key_of(shard, entity)?;
            let position = entity["position"].as_u64().and_then(|at| usize::try_from(at).ok());
            let merkle = cid_text(&entity["merkle_cid"]);
            let (Some(position), Some(merkle), true) = (position, merkle, exact(entity, &["merkle_cid", "position"])) else {
                return Err(format!("shard {shard} must hold only merkle_cid and position"));
            };
            match merkles.get_mut(position) {
                Some(slot @ None) => *slot = Some(merkle.clone()),
                _ => return Err(format!("shard positions must run 0 to {} once each", edges.len() - 1)),
            }
            heads.insert(shard.to_string(), Head { position, merkle, entity: entity.clone() });
        }
        if entities.len() != edges.len() + 1 {
            return Err("entities hold only the index and its shards".into());
        }
        if parts.len() != edges.len() {
            return Err(format!("{} shards need {} parts, found {}", edges.len(), edges.len(), parts.len()));
        }
        let merkles: Vec<String> = merkles.into_iter().flatten().collect();
        let mut properties = record.clone();
        properties.as_object_mut().map(|fields| fields.remove("merkle_cid"));
        if merkle("data_group_index", &properties, SHARDS, &merkles) != record["merkle_cid"] {
            return Err("the index merkle_cid does not match its properties and shards".into());
        }
        let index = (index.to_string(), record.clone());
        Ok(Upload { schema, count, parts, heads, index })
    }

    /// The index entity, which the county's v2 tables root carries.
    pub fn entity(&self) -> &Value {
        &self.index.1
    }

    /// One part as a packed Upload data group of its own: the index, the part's shard and its references.
    /// Every part is checked against the lexicon this way, a whole county never held at once.
    pub fn slice(&self, part: &Value) -> Option<Value> {
        let shard = part["relationships"].get(0)?["from"].as_str()?;
        let head = self.heads.get(shard)?;
        let mut entities = part["entities"].as_object()?.clone();
        entities.insert(self.index.0.clone(), self.index.1.clone());
        entities.insert(shard.to_string(), head.entity.clone());
        Some(json!({
            "entities": entities,
            "label": LABEL,
            "relationships": {
                SHARDS: [{ "from": self.index.0, "to": shard }],
                REFERENCES: part["relationships"],
            },
        }))
    }

    /// The data groups of the part block `cid`, in position order, after checking it against its shard.
    /// A part must be canonical: then its bytes follow from its shard and references, the root's
    /// distinct parts belong to distinct shards, and every shard has its part.
    pub fn groups(&self, cid: &Cid, part: &Value) -> Result<Vec<Cid>, String> {
        if !exact(part, &["entities", "relationships"]) {
            return Err("a part holds only entities and relationships".into());
        }
        if block_cid(part) != *cid {
            return Err("a part must be canonical DAG-JSON".into());
        }
        let entities = part["entities"].as_object().ok_or("entities must be an object")?;
        let edges = pairs(&part["relationships"])?;
        let shard = edges[0].0;
        let head = self.heads.get(shard).ok_or_else(|| format!("{shard} is not a shard of this index"))?;
        if edges.iter().any(|(from, _)| *from != shard) {
            return Err("every relationship of a part must come from its one shard".into());
        }
        if edges.len() > SHARD || entities.len() != edges.len() {
            return Err(format!("a part holds 1 to {SHARD} references, each linked once"));
        }
        let mut groups = vec![None; edges.len()];
        for (_, to) in &edges {
            let reference = entities.get(*to).ok_or_else(|| format!("reference {to} is missing"))?;
            key_of(to, reference)?;
            let position = reference["position"].as_u64().and_then(|at| usize::try_from(at).ok());
            let (Some(position), Some(group), true) =
                (position, dag_json(&reference["block_cid"]), exact(reference, &["block_cid", "position"]))
            else {
                return Err(format!("reference {to} must hold only a block_cid DAG-JSON link and a position"));
            };
            match groups.get_mut(position) {
                Some(slot @ None) => *slot = Some(group),
                _ => return Err(format!("reference positions must run 0 to {} once each", edges.len() - 1)),
            }
        }
        let groups: Vec<Cid> = groups.into_iter().flatten().collect();
        let children: Vec<String> = groups.iter().map(Cid::to_string).collect();
        if merkle("data_group_index_shard", &json!({ "position": head.position }), REFERENCES, &children) != head.merkle {
            return Err(format!("shard {} merkle_cid does not match its references", head.position));
        }
        Ok(groups)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// tests/fixtures/upload-merkle-cid.json in elephant-xyz/lexicon.
    #[test]
    fn computes_the_lexicon_test_vector() {
        let shard = |position: usize, groups: &[&str]| {
            let groups: Vec<String> = groups.iter().map(|group| group.to_string()).collect();
            merkle("data_group_index_shard", &json!({ "position": position }), REFERENCES, &groups)
        };
        let zero = shard(
            0,
            &[
                "bafkreifilgw376aevd5uvzq6mrle3lcd5oafdihsoc5gw73qp2jlha4kei",
                "bafkreicjnsultzl5dhgsca3dyuwwvkr5idp6jj5wm5umguj2u5msg2buga",
            ],
        );
        let one = shard(1, &["bafkreibvy73gyrfbnddqusgz5muwlwtsnikc32qzlov3cmcwc2cojhsuty"]);
        assert_eq!(zero, "bafkreibdeocxcijnca5a46xmekrrl7gsdkc3yktysxznyiufhejsixplj4");
        assert_eq!(one, "bafkreibxw2kph265zq7speky46tz3voyz76xob7t66ulkfqoz2sk573hda");
        let properties = json!({
            "label": "DataGroupIndex", "format_version": "3", "count": 3,
            "schema": "bafkreifdvot4shlwnxaopvugvs2ig7ap3bddmg433kqxddjlv63bka4mue",
            "configuration": "bafkreieipkfiiprx74nj4ffqg762mn5fgzya37sgbr3her25ykjddtmkzu",
        });
        assert_eq!(
            merkle("data_group_index", &properties, SHARDS, &[zero, one]),
            "bafkreigzxrdg72oqzh7zpvsfe3y5aaf2zfivz4rduwlysnhfuixv5kanfi"
        );
    }

    fn group(n: u8) -> String {
        cids::of(DAG_JSON, &[n]).to_string()
    }

    fn upload(shards: &[&[String]]) -> (Value, Vec<(Value, String)>) {
        let parts: Vec<(Part, String)> = shards
            .iter()
            .enumerate()
            .map(|(at, groups)| {
                let part = part(at, groups).unwrap();
                let cid = cids::of(DAG_JSON, part.bytes.as_bytes()).to_string();
                (part, cid)
            })
            .collect();
        let count = shards.iter().map(|groups| groups.len() as u64).sum();
        let root: Value = serde_json::from_str(
            &root("bafkreifdvot4shlwnxaopvugvs2ig7ap3bddmg433kqxddjlv63bka4mue", count, None, &parts).unwrap(),
        )
        .unwrap();
        let blocks = parts.into_iter().map(|(part, cid)| (serde_json::from_str(&part.bytes).unwrap(), cid)).collect();
        (root, blocks)
    }

    #[test]
    fn reads_back_what_it_writes() {
        let (first, second) = ([group(1), group(2), group(3)], [group(4)]);
        let (root, parts) = upload(&[&first, &second]);
        let read = Upload::read(&root).unwrap();
        assert_eq!(read.count, 4);
        assert_eq!(read.parts.len(), 2);
        let mut all: Vec<String> = parts
            .iter()
            .flat_map(|(part, cid)| read.groups(&Cid::try_from(cid.as_str()).unwrap(), part).unwrap())
            .map(|cid| cid.to_string())
            .collect();
        all.sort();
        let mut expected = [first.to_vec(), second.to_vec()].concat();
        expected.sort();
        assert_eq!(all, expected);
        let mut twice = root.clone();
        let parts_of = &mut twice["relationships"][REFERENCES]["parts"];
        parts_of[1] = parts_of[0].clone();
        assert!(Upload::read(&twice).err().unwrap().contains("listed twice"));
    }

    #[test]
    fn refuses_a_changed_reference_or_index() {
        let groups = [group(1), group(2)];
        let (root, parts) = upload(&[&groups]);
        let read = Upload::read(&root).unwrap();
        let mut part = parts[0].0.clone();
        let (key, mut reference) =
            part["entities"].as_object().unwrap().iter().next().map(|(k, v)| (k.clone(), v.clone())).unwrap();
        reference["block_cid"] = json!({ "/": group(9) });
        part["entities"][&key] = reference;
        let cid = block_cid(&part);
        assert!(read.groups(&cid, &part).unwrap_err().contains("canonical JSON"));
        let mut changed = root.clone();
        let index = changed["relationships"][SHARDS][0]["from"].as_str().unwrap().to_string();
        changed["entities"][&index]["count"] = json!(3);
        assert!(Upload::read(&changed).err().unwrap().contains("canonical JSON"));
    }
}
