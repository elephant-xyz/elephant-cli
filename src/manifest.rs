//! County manifest v1 (`states/<ST>/<County>/manifest.yaml`) parser and validator.

use crate::Fail;
use saphyr_parser::{Event, Parser, ScalarStyle, Span};
use serde::Serialize;
use std::collections::BTreeMap;

const MAX_YAML_DEPTH: usize = 32;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Manifest {
    pub version: u32,
    pub sources: BTreeMap<String, Source>,
    pub datasets: BTreeMap<String, Dataset>,
    pub transforms: BTreeMap<String, Transform>,
    pub publications: BTreeMap<String, Vec<String>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum SourceMode {
    Direct,
    List,
    Bulk,
}

impl SourceMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Direct => "direct",
            Self::List => "list",
            Self::Bulk => "bulk",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Source {
    pub mode: SourceMode,
    pub host: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Dataset {
    pub sources: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub assemble: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Transform {
    pub dataset: String,
}

enum Node {
    Scalar(String, ScalarStyle),
    Seq(Vec<Node>),
    Map(BTreeMap<String, Node>),
}

fn plain_non_string(text: &str, style: ScalarStyle) -> bool {
    style == ScalarStyle::Plain
        && (text.is_empty()
            || text == "~"
            || text.eq_ignore_ascii_case("null")
            || text.eq_ignore_ascii_case("true")
            || text.eq_ignore_ascii_case("false"))
}

/// Parse a single YAML 1.2 document into a strict tree with no duplicate keys, anchors, aliases, or tags.
fn parse_yaml(yaml: &str) -> Result<Node, Fail> {
    let events: Vec<(Event<'_>, Span)> =
        Parser::new_from_str(yaml).collect::<Result<_, _>>().map_err(|error| format!("invalid YAML: {error}"))?;
    if !matches!(events.get(1), Some((Event::DocumentStart(_), _))) {
        return Err("manifest is empty".into());
    }
    let mut at = 2;
    let root = read_node(&events, &mut at, 0)?;
    match events.get(at + 1) {
        Some((Event::StreamEnd, _)) => Ok(root),
        _ => Err("manifest must contain a single YAML document".into()),
    }
}

fn read_node(events: &[(Event<'_>, Span)], at: &mut usize, depth: usize) -> Result<Node, Fail> {
    if depth > MAX_YAML_DEPTH {
        return Err("manifest YAML nesting exceeds maximum depth".into());
    }
    let (event, span) = events.get(*at).cloned().ok_or("unexpected end of YAML document")?;
    *at += 1;
    let reject_meta = |anchor: usize, has_tag: bool, span: Span| -> Result<(), Fail> {
        if anchor != 0 {
            return Err(format!("YAML anchors are not allowed (line {})", span.start.line()).into());
        }
        if has_tag {
            return Err(format!("YAML tags are not allowed (line {})", span.start.line()).into());
        }
        Ok(())
    };
    match event {
        Event::Scalar(value, style, anchor, tag) => {
            reject_meta(anchor, tag.is_some(), span)?;
            Ok(Node::Scalar(value.into_owned(), style))
        }
        Event::SequenceStart(anchor, tag) => {
            reject_meta(anchor, tag.is_some(), span)?;
            let mut items = Vec::new();
            while !matches!(events.get(*at), Some((Event::SequenceEnd, _))) {
                items.push(read_node(events, at, depth + 1)?);
            }
            *at += 1;
            Ok(Node::Seq(items))
        }
        Event::MappingStart(anchor, tag) => {
            reject_meta(anchor, tag.is_some(), span)?;
            let mut map = BTreeMap::new();
            while !matches!(events.get(*at), Some((Event::MappingEnd, _))) {
                let key_span = events.get(*at).map(|(_, s)| *s).unwrap_or(span);
                let key = match read_node(events, at, depth + 1)? {
                    Node::Scalar(text, style) if !plain_non_string(&text, style) => text,
                    _ => return Err(format!("mapping keys must be strings (line {})", key_span.start.line()).into()),
                };
                let value = read_node(events, at, depth + 1)?;
                if map.insert(key.clone(), value).is_some() {
                    return Err(format!("duplicate key \"{key}\" (line {})", key_span.start.line()).into());
                }
            }
            *at += 1;
            Ok(Node::Map(map))
        }
        Event::Alias(_) => Err(format!("YAML aliases are not allowed (line {})", span.start.line()).into()),
        other => Err(format!("unexpected YAML token {other:?} (line {})", span.start.line()).into()),
    }
}

fn as_map<'a>(node: &'a Node, context: &str) -> Result<&'a BTreeMap<String, Node>, Fail> {
    match node {
        Node::Map(map) => Ok(map),
        _ => Err(format!("{context} must be a mapping").into()),
    }
}

fn as_seq<'a>(node: &'a Node, context: &str) -> Result<&'a [Node], Fail> {
    match node {
        Node::Seq(items) => Ok(items),
        _ => Err(format!("{context} must be a list").into()),
    }
}

fn as_str<'a>(node: &'a Node, context: &str) -> Result<&'a str, Fail> {
    match node {
        Node::Scalar(text, style) if plain_non_string(text, *style) => {
            Err(format!("{context} must be a string, got \"{text}\"").into())
        }
        Node::Scalar(text, _) => Ok(text.as_str()),
        _ => Err(format!("{context} must be a string").into()),
    }
}

fn text<'a>(fields: &'a BTreeMap<String, Node>, key: &str, owner: &str) -> Result<&'a str, Fail> {
    as_str(fields.get(key).ok_or_else(|| format!("{owner} is missing \"{key}\""))?, &format!("{owner} {key}"))
}

fn reject_unknown(map: &BTreeMap<String, Node>, allowed: &[&str], context: &str) -> Result<(), Fail> {
    for key in map.keys() {
        if !allowed.contains(&key.as_str()) {
            return Err(format!("unknown field \"{key}\" in {context}").into());
        }
    }
    Ok(())
}

/// Logical ID: lowercase ASCII starting with a letter, followed by letters, digits, `_`, or `-` (max 64).
fn valid_id(id: &str) -> bool {
    let bytes = id.as_bytes();
    (1..=64).contains(&bytes.len())
        && bytes[0].is_ascii_lowercase()
        && bytes[1..].iter().all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || matches!(byte, b'_' | b'-'))
}

/// Lowercase ASCII FQDN matching manifest v1 (`4..=253` chars, at least two labels, alphabetic TLD).
fn valid_hostname(host: &str) -> bool {
    let is_alnum = |byte: u8| byte.is_ascii_lowercase() || byte.is_ascii_digit();
    let label_ok = |label: &str| {
        let bytes = label.as_bytes();
        (1..=63).contains(&bytes.len())
            && is_alnum(bytes[0])
            && is_alnum(bytes[bytes.len() - 1])
            && bytes.iter().all(|&byte| is_alnum(byte) || byte == b'-')
    };
    let Some((prefix, tld)) = host.rsplit_once('.') else {
        return false;
    };
    (4..=253).contains(&host.len())
        && (2..=63).contains(&tld.len())
        && tld.bytes().all(|byte| byte.is_ascii_lowercase())
        && prefix.split('.').all(label_ok)
}

fn canonical_group(group: &str) -> String {
    group.trim().replace('_', " ").to_ascii_lowercase()
}

fn valid_group_name(group: &str) -> bool {
    let bytes = group.as_bytes();
    (1..=64).contains(&bytes.len())
        && bytes[0].is_ascii_alphabetic()
        && !group.eq_ignore_ascii_case("seed")
        && group.split(' ').all(|word| !word.is_empty() && word.bytes().all(|byte| byte.is_ascii_alphanumeric()))
}

impl Manifest {
    pub fn parse(yaml: &str) -> Result<Self, Fail> {
        let root_node = parse_yaml(yaml)?;
        let root = as_map(&root_node, "manifest")?;
        reject_unknown(root, &["version", "sources", "datasets", "transforms", "publications"], "manifest")?;

        let version = match root.get("version").ok_or("manifest is missing required field \"version\"")? {
            Node::Scalar(text, ScalarStyle::Plain) => {
                text.parse::<u32>().map_err(|_| format!("manifest version must be an integer, got \"{text}\""))?
            }
            _ => return Err("manifest version must be an integer".into()),
        };
        if version != 1 {
            return Err(format!("unsupported manifest version {version}; only version 1 is supported").into());
        }

        let sources_map = as_map(root.get("sources").ok_or("manifest is missing required field \"sources\"")?, "sources")?;
        let mut sources = BTreeMap::new();
        for (id, node) in sources_map {
            if !valid_id(id) {
                return Err(format!("invalid source id \"{id}\"").into());
            }
            let owner = format!("source \"{id}\"");
            let fields = as_map(node, &owner)?;
            reject_unknown(fields, &["mode", "host"], &owner)?;
            let mode = match text(fields, "mode", &owner)? {
                "direct" => SourceMode::Direct,
                "list" => SourceMode::List,
                "bulk" => SourceMode::Bulk,
                other => return Err(format!("{owner} has unsupported mode \"{other}\"; expected direct, list, or bulk").into()),
            };
            let host = text(fields, "host", &owner)?;
            if !valid_hostname(host) {
                return Err(format!("{owner} has invalid hostname \"{host}\"").into());
            }
            sources.insert(id.clone(), Source { mode, host: host.to_string() });
        }

        let datasets_map = as_map(root.get("datasets").ok_or("manifest is missing required field \"datasets\"")?, "datasets")?;
        let mut datasets = BTreeMap::new();
        for (id, node) in datasets_map {
            if !valid_id(id) {
                return Err(format!("invalid dataset id \"{id}\"").into());
            }
            let fields = as_map(node, &format!("dataset \"{id}\""))?;
            reject_unknown(fields, &["sources", "assemble"], &format!("dataset \"{id}\""))?;
            let source_nodes = as_seq(
                fields.get("sources").ok_or(format!("dataset \"{id}\" is missing \"sources\""))?,
                &format!("dataset \"{id}\" sources"),
            )?;
            if source_nodes.is_empty() {
                return Err(format!("dataset \"{id}\" sources must not be empty").into());
            }
            let mut dataset_sources = Vec::with_capacity(source_nodes.len());
            for item in source_nodes {
                let source_id = as_str(item, &format!("dataset \"{id}\" source"))?;
                if !sources.contains_key(source_id) {
                    return Err(format!("dataset \"{id}\" references unknown source \"{source_id}\"").into());
                }
                if dataset_sources.iter().any(|known| known == source_id) {
                    return Err(format!("dataset \"{id}\" lists duplicate source \"{source_id}\"").into());
                }
                dataset_sources.push(source_id.to_string());
            }
            let assemble = match fields.get("assemble") {
                Some(node) => {
                    let assembler_id = as_str(node, &format!("dataset \"{id}\" assemble"))?;
                    if !valid_id(assembler_id) {
                        return Err(format!("dataset \"{id}\" has invalid assemble id \"{assembler_id}\"").into());
                    }
                    Some(assembler_id.to_string())
                }
                None => None,
            };
            if dataset_sources.len() > 1 && assemble.is_none() {
                return Err(format!("dataset \"{id}\" has multiple sources and requires an assemble handler").into());
            }
            datasets.insert(id.clone(), Dataset { sources: dataset_sources, assemble });
        }

        let transforms_map =
            as_map(root.get("transforms").ok_or("manifest is missing required field \"transforms\"")?, "transforms")?;
        let mut transforms = BTreeMap::new();
        for (id, node) in transforms_map {
            if !valid_id(id) {
                return Err(format!("invalid transform id \"{id}\"").into());
            }
            let owner = format!("transform \"{id}\"");
            let fields = as_map(node, &owner)?;
            reject_unknown(fields, &["dataset"], &owner)?;
            let dataset_id = text(fields, "dataset", &owner)?;
            if !datasets.contains_key(dataset_id) {
                return Err(format!("transform \"{id}\" references unknown dataset \"{dataset_id}\"").into());
            }
            transforms.insert(id.clone(), Transform { dataset: dataset_id.to_string() });
        }

        let publications_map =
            as_map(root.get("publications").ok_or("manifest is missing required field \"publications\"")?, "publications")?;
        if publications_map.is_empty() {
            return Err("manifest publications must not be empty".into());
        }
        let mut publications: BTreeMap<String, Vec<String>> = BTreeMap::new();
        let mut owners: BTreeMap<String, String> = BTreeMap::new();
        for (group, node) in publications_map {
            if !valid_group_name(group) {
                return Err(format!("invalid publication data group \"{group}\"").into());
            }
            if let Some(existing) = publications.keys().find(|known| canonical_group(known) == canonical_group(group)) {
                return Err(format!("ambiguous publication data groups \"{existing}\" and \"{group}\"").into());
            }
            let items = as_seq(node, &format!("publication \"{group}\""))?;
            if items.is_empty() {
                return Err(format!("publication \"{group}\" must list at least one transform").into());
            }
            let mut list = Vec::with_capacity(items.len());
            for item in items {
                let transform_id = as_str(item, &format!("publication \"{group}\" transform"))?;
                if !transforms.contains_key(transform_id) {
                    return Err(format!("publication \"{group}\" references unknown transform \"{transform_id}\"").into());
                }
                if list.iter().any(|known| known == transform_id) {
                    return Err(format!("publication \"{group}\" lists duplicate transform \"{transform_id}\"").into());
                }
                if let Some(other) = owners.insert(transform_id.to_string(), group.clone()) {
                    return Err(format!(
                        "transform \"{transform_id}\" is bound to multiple publications: \"{other}\" and \"{group}\""
                    )
                    .into());
                }
                list.push(transform_id.to_string());
            }
            publications.insert(group.clone(), list);
        }

        for source_id in sources.keys() {
            if !datasets.values().any(|dataset| dataset.sources.contains(source_id)) {
                return Err(format!("source \"{source_id}\" is not referenced by any dataset").into());
            }
        }
        for dataset_id in datasets.keys() {
            if !transforms.values().any(|transform| transform.dataset == *dataset_id) {
                return Err(format!("dataset \"{dataset_id}\" is not referenced by any transform").into());
            }
        }
        for transform_id in transforms.keys() {
            if !owners.contains_key(transform_id) {
                return Err(format!("transform \"{transform_id}\" is not bound to any publication").into());
            }
        }

        Ok(Self { version, sources, datasets, transforms, publications })
    }

    /// Resolve a publication key matching `group` (case-insensitive, spaces and `_` interchangeable).
    pub fn publication(&self, group: &str) -> Option<(&str, &[String])> {
        let needle = canonical_group(group);
        self.publications
            .iter()
            .find(|(name, _)| canonical_group(name) == needle)
            .map(|(name, transforms)| (name.as_str(), transforms.as_slice()))
    }

    /// The single publication group name that owns `transform_id`.
    pub fn publication_for_transform(&self, transform_id: &str) -> Option<&str> {
        self.publications
            .iter()
            .find(|(_, transforms)| transforms.iter().any(|id| id == transform_id))
            .map(|(group, _)| group.as_str())
    }

    /// Return the transitive dependency subgraph for the requested publication `groups`.
    pub fn select<S: AsRef<str>>(&self, groups: &[S]) -> Result<Self, Fail> {
        if groups.is_empty() {
            return Err("at least one data group is required".into());
        }
        let mut sources = BTreeMap::new();
        let mut datasets = BTreeMap::new();
        let mut transforms = BTreeMap::new();
        let mut publications = BTreeMap::new();
        for group in groups {
            let raw = group.as_ref();
            if !valid_group_name(&raw.replace('_', " ")) {
                return Err(format!("invalid data group \"{raw}\"").into());
            }
            let Some((name, transform_ids)) = self.publication(raw) else {
                let known: Vec<&str> = self.publications.keys().map(String::as_str).collect();
                return Err(format!("has no publication data group \"{raw}\"; it has: {}", known.join(", ")).into());
            };
            publications.insert(name.to_string(), transform_ids.to_vec());
            for transform_id in transform_ids {
                let transform =
                    self.transforms.get(transform_id).ok_or_else(|| format!("unknown transform \"{transform_id}\""))?;
                transforms.insert(transform_id.clone(), transform.clone());
                let dataset =
                    self.datasets.get(&transform.dataset).ok_or_else(|| format!("unknown dataset \"{}\"", transform.dataset))?;
                datasets.insert(transform.dataset.clone(), dataset.clone());
                for source_id in &dataset.sources {
                    let source = self.sources.get(source_id).ok_or_else(|| format!("unknown source \"{source_id}\""))?;
                    sources.insert(source_id.clone(), source.clone());
                }
            }
        }
        Ok(Self { version: self.version, sources, datasets, transforms, publications })
    }
}
