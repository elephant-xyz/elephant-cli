//! CountyTables v2: the tables root `export-tables` writes, as the lexicon's Upload Tables data group.
//!
//! A `tabular_export`, its `tabular_export_table`s and their `tabular_export_part`s, with the
//! `data_group_index` of the county CAR they were read from, in the packed layout every other group
//! uses. One block holds them all:
//!
//! ```text
//! {"entities": {<export>, <index>, <table>..., <part>...}, "label": "Upload Tables",
//!  "relationships": {"tabular_export_has_data_group_index": {"from": <export>, "to": <index>},
//!                    "tabular_export_has_tabular_export_table": [{"from", "to"}...],
//!                    "tabular_export_table_has_tabular_export_part": [{"from", "to"}...]}}
//! ```
//!
//! A part is `{"block_cid": {"/": <UnixFS CID>}, "bytes", "position", "rows"}`. Like v1, the block is
//! stored raw (codec 0x55): the parts are pinned one by one, and the county CAR on its own, so
//! nothing should try to walk to them through the root. The index is the v3 root's own entity, so
//! the tables name the county by its `merkle_cid`. A table without rows has no part and is left out.

use crate::canonical::{canonical, cid as block_cid, link};
use crate::index::merkle_of;
use cid::Cid;
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, HashMap};

pub const LABEL: &str = "Upload Tables";
pub const VERSION: &str = "2";
pub const INDEX: &str = "tabular_export_has_data_group_index";
pub const TABLES: &str = "tabular_export_has_tabular_export_table";
pub const PARTS: &str = "tabular_export_table_has_tabular_export_part";

/// One table as `export-tables` wrote it: its rows, and each part's UnixFS CID, bytes and rows.
pub struct Table {
    pub name: String,
    pub rows: u64,
    pub parts: Vec<(String, u64, u64)>,
}

fn relationship(from: &str, to: &str) -> (String, Value) {
    let linked = block_cid(&json!({ "from": { "/": from }, "to": { "/": to } })).to_string();
    (linked, json!({ "from": from, "to": to }))
}

fn sorted(mut relationships: Vec<(String, Value)>) -> Vec<Value> {
    relationships.sort_by(|a, b| a.0.cmp(&b.0));
    relationships.into_iter().map(|(_, value)| value).collect()
}

/// The canonical bytes of the tables root over the county's v3 `index` entity.
pub fn root(index: &Value, cap: u64, tables: &[Table]) -> Result<String, String> {
    let index_merkle = index["merkle_cid"].as_str().ok_or("the county index has no merkle_cid")?;
    let index_key = block_cid(index).to_string();
    let mut entities = Map::new();
    entities.insert(index_key.clone(), index.clone());
    let (mut table_edges, mut part_edges) = (Vec::new(), Vec::new());
    let mut by_name: BTreeMap<&str, (String, String)> = BTreeMap::new();
    // A table with no rows has no part, and the lexicon gives every table one or more: it is left out.
    for table in tables.iter().filter(|table| !table.parts.is_empty()) {
        let mut parts = Vec::with_capacity(table.parts.len());
        let mut keys = Vec::with_capacity(table.parts.len());
        for (position, (cid, bytes, rows)) in table.parts.iter().enumerate() {
            let part = json!({ "block_cid": { "/": cid }, "bytes": bytes, "position": position, "rows": rows });
            let key = block_cid(&part).to_string();
            entities.insert(key.clone(), part);
            parts.push(cid.clone());
            keys.push(key);
        }
        let properties = json!({ "name": table.name, "rows": table.rows });
        let merkle = merkle_of("tabular_export_table", &properties, json!({ PARTS: parts }));
        let mut entity = properties;
        entity["merkle_cid"] = json!(merkle);
        let key = block_cid(&entity).to_string();
        part_edges.extend(keys.iter().map(|part| relationship(&key, part)));
        entities.insert(key.clone(), entity);
        if by_name.insert(&table.name, (key, merkle)).is_some() {
            return Err(format!("table {} is listed twice", table.name));
        }
    }
    let merkles: Vec<&String> = by_name.values().map(|(_, merkle)| merkle).collect();
    let properties = json!({ "codec": "zstd", "format_version": VERSION, "label": "CountyTables", "part_size_bytes": cap });
    let mut export = properties.clone();
    export["merkle_cid"] = json!(merkle_of("tabular_export", &properties, json!({ INDEX: index_merkle, TABLES: merkles })));
    let export_key = block_cid(&export).to_string();
    entities.insert(export_key.clone(), export);
    table_edges.extend(by_name.values().map(|(table, _)| relationship(&export_key, table)));
    Ok(canonical(&json!({
        "entities": entities,
        "label": LABEL,
        "relationships": {
            INDEX: { "from": export_key, "to": index_key },
            TABLES: sorted(table_edges),
            PARTS: sorted(part_edges),
        },
    })))
}

/// What a v2 tables root lists, checked: the county index's merkle_cid and each table's parts in order.
pub struct Listed {
    pub index: String,
    pub tables: Vec<(String, Vec<(Cid, u64)>)>,
}

fn exact(value: &Value, keys: &[&str]) -> bool {
    value.as_object().is_some_and(|fields| fields.len() == keys.len() && keys.iter().all(|key| fields.contains_key(*key)))
}

fn pair(value: &Value) -> Result<(&str, &str), String> {
    match (exact(value, &["from", "to"]), value["from"].as_str(), value["to"].as_str()) {
        (true, Some(from), Some(to)) => Ok((from, to)),
        _ => Err("a relationship must hold only from and to, as CID strings".into()),
    }
}

fn pairs(value: &Value) -> Result<Vec<(&str, &str)>, String> {
    value
        .as_array()
        .filter(|items| !items.is_empty())
        .ok_or("a relationship list must be a nonempty array")?
        .iter()
        .map(pair)
        .collect()
}

fn count(value: &Value) -> Option<u64> {
    value.as_u64()
}

/// Read and check a v2 tables root.
pub fn read(root: &Value) -> Result<Listed, String> {
    if !exact(root, &["entities", "label", "relationships"]) || root["label"] != LABEL {
        return Err("an Upload Tables root holds only entities, label \"Upload Tables\" and relationships".into());
    }
    let entities = root["entities"].as_object().ok_or("entities must be an object")?;
    for (key, entity) in entities {
        if block_cid(entity).to_string() != *key {
            return Err(format!("entity {key} is not under the CID of its canonical JSON"));
        }
    }
    let relationships = &root["relationships"];
    if !exact(relationships, &[INDEX, TABLES, PARTS]) {
        return Err(format!("relationships hold only {INDEX}, {TABLES} and {PARTS}"));
    }
    let (export_key, index_key) = pair(&relationships[INDEX])?;
    let export = entities.get(export_key).ok_or("the tabular_export entity is missing")?;
    let index = entities.get(index_key).ok_or("the data_group_index entity is missing")?;
    if !exact(export, &["codec", "format_version", "label", "merkle_cid", "part_size_bytes"])
        || export["label"] != "CountyTables"
        || export["format_version"] != VERSION
        || export["codec"] != "zstd"
        || export["part_size_bytes"].as_u64().is_none_or(|cap| cap == 0)
    {
        return Err("the export must be a tabular_export with label CountyTables, format_version \"2\" and codec zstd".into());
    }
    let index_merkle =
        index["merkle_cid"].as_str().filter(|_| index["label"] == "DataGroupIndex" && index["format_version"] == "3");
    let index_merkle = index_merkle.ok_or("the index must be a DataGroupIndex v3 entity")?.to_string();
    let mut parts_of: HashMap<&str, Vec<&str>> = HashMap::new();
    for (table, part) in pairs(&relationships[PARTS])? {
        parts_of.entry(table).or_default().push(part);
    }
    let mut tables = BTreeMap::new();
    for (from, key) in pairs(&relationships[TABLES])? {
        if from != export_key {
            return Err("every table must come from the one export".into());
        }
        let table = entities.get(key).ok_or_else(|| format!("table {key} is missing"))?;
        let (Some(name), Some(rows), true) =
            (table["name"].as_str(), count(&table["rows"]), exact(table, &["merkle_cid", "name", "rows"]))
        else {
            return Err(format!("table {key} must hold only merkle_cid, name and rows"));
        };
        let listed = parts_of.remove(key).ok_or_else(|| format!("table {name} has no parts"))?;
        let mut parts = vec![None; listed.len()];
        for part_key in listed {
            let part = entities.get(part_key).ok_or_else(|| format!("part {part_key} is missing"))?;
            let cid = link(&part["block_cid"]).and_then(|text| Cid::try_from(text).ok());
            let position = count(&part["position"]).and_then(|at| usize::try_from(at).ok());
            let (Some(cid), Some(position), Some(bytes), Some(_), true) = (
                cid,
                position,
                count(&part["bytes"]).filter(|bytes| *bytes > 0),
                count(&part["rows"]),
                exact(part, &["block_cid", "bytes", "position", "rows"]),
            ) else {
                return Err(format!("part {part_key} of {name} must hold only block_cid, bytes, position and rows"));
            };
            match parts.get_mut(position) {
                Some(slot @ None) => *slot = Some((cid, bytes)),
                _ => return Err(format!("the part positions of {name} must run from 0 once each")),
            }
        }
        let parts: Vec<(Cid, u64)> = parts.into_iter().flatten().collect();
        let children: Vec<String> = parts.iter().map(|(cid, _)| cid.to_string()).collect();
        if merkle_of("tabular_export_table", &json!({ "name": name, "rows": rows }), json!({ PARTS: children }))
            != table["merkle_cid"]
        {
            return Err(format!("table {name} merkle_cid does not match its parts"));
        }
        if tables.insert(name.to_string(), (table["merkle_cid"].clone(), parts)).is_some() {
            return Err(format!("table {name} is listed twice"));
        }
    }
    if !parts_of.is_empty() {
        return Err("a part belongs to no table of the export".into());
    }
    if entities.len() != 2 + tables.len() + tables.values().map(|(_, parts)| parts.len()).sum::<usize>() {
        return Err("entities hold only the export, the index, the tables and their parts".into());
    }
    let mut properties = export.clone();
    properties.as_object_mut().map(|fields| fields.remove("merkle_cid"));
    let merkles: Vec<&Value> = tables.values().map(|(merkle, _)| merkle).collect();
    if merkle_of("tabular_export", &properties, json!({ INDEX: index_merkle, TABLES: merkles })) != export["merkle_cid"] {
        return Err("the export merkle_cid does not match its index and tables".into());
    }
    Ok(Listed { index: index_merkle, tables: tables.into_iter().map(|(name, (_, parts))| (name, parts)).collect() })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// tests/fixtures/upload-merkle-cid.json in elephant-xyz/lexicon.
    #[test]
    fn computes_the_lexicon_test_vector() {
        let table = |name: &str, rows: u64, parts: &[&str]| {
            merkle_of("tabular_export_table", &json!({ "name": name, "rows": rows }), json!({ PARTS: parts }))
        };
        let parcel = table(
            "parcel",
            3,
            &[
                "bafkreid3snd7x5ljcs4adug37m5gygwaydglol4x4x22am2kayfaa6ebey",
                "bafkreieynnrjjk7rv57al3wjomeu3okfpyomkrsc5fhczjfewva7ophyii",
            ],
        );
        let sales = table("sales_history", 4, &["bafkreier5ctbxytyq65jty6p7mllvgjp2jkxciqnbzh45fh7ynx3utz7bu"]);
        assert_eq!(parcel, "bafkreiadg663fb2ej3kyiokz242op52qqw6jzfgiar573vxj5i63nefo24");
        assert_eq!(sales, "bafkreie4hh65lpllutg26wwu2n52iomnjrqjln3atdbosp4zcrs36xmr5i");
        let properties = json!({ "label": "CountyTables", "format_version": "2", "codec": "zstd", "part_size_bytes": 1048576 });
        let children = json!({ INDEX: "bafkreigzxrdg72oqzh7zpvsfe3y5aaf2zfivz4rduwlysnhfuixv5kanfi", TABLES: [parcel, sales] });
        assert_eq!(
            merkle_of("tabular_export", &properties, children),
            "bafkreighum6r2fujyo2ctvudg4erhrpqb3bi3nmobb2nxdkuu6yr2gkjsi"
        );
    }

    fn index() -> Value {
        json!({ "count": 2, "format_version": "3", "label": "DataGroupIndex", "merkle_cid": "bafkreigzxrdg72oqzh7zpvsfe3y5aaf2zfivz4rduwlysnhfuixv5kanfi", "schema": "bafkreifdvot4shlwnxaopvugvs2ig7ap3bddmg433kqxddjlv63bka4mue" })
    }

    fn tables() -> Vec<Table> {
        let part = |n: u8| crate::cids::of(crate::cids::RAW, &[n]).to_string();
        vec![
            Table { name: "sales_history".into(), rows: 4, parts: vec![(part(3), 900, 4)] },
            Table { name: "parcel".into(), rows: 3, parts: vec![(part(1), 1200, 2), (part(2), 600, 1)] },
        ]
    }

    #[test]
    fn reads_back_what_it_writes() {
        let root: Value = serde_json::from_str(&root(&index(), 1 << 20, &tables()).unwrap()).unwrap();
        let listed = read(&root).unwrap();
        assert_eq!(listed.index, "bafkreigzxrdg72oqzh7zpvsfe3y5aaf2zfivz4rduwlysnhfuixv5kanfi");
        let names: Vec<&str> = listed.tables.iter().map(|(name, _)| name.as_str()).collect();
        assert_eq!(names, ["parcel", "sales_history"]);
        assert_eq!(listed.tables[0].1.iter().map(|(_, bytes)| *bytes).collect::<Vec<_>>(), [1200, 600]);
    }

    #[test]
    fn refuses_a_changed_count() {
        let mut root: Value = serde_json::from_str(&root(&index(), 1 << 20, &tables()).unwrap()).unwrap();
        let key = root["relationships"][TABLES][0]["to"].as_str().unwrap().to_string();
        let mut table = root["entities"][&key].clone();
        table["rows"] = json!(99);
        let renamed = block_cid(&table).to_string();
        root["entities"].as_object_mut().unwrap().remove(&key);
        root["entities"][&renamed] = table;
        for list in [TABLES, PARTS] {
            for edge in root["relationships"][list].as_array_mut().unwrap() {
                for end in ["from", "to"] {
                    if edge[end] == key {
                        edge[end] = json!(renamed);
                    }
                }
            }
        }
        assert!(read(&root).err().unwrap().contains("merkle_cid"));
    }
}
