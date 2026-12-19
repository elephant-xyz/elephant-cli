//! County manifest v1 (`states/<ST>/<County>/manifest.yaml`) parser and validator.

use crate::Fail;
use saphyr_parser::{Event, Parser, ScalarStyle, Span};
use serde::Serialize;
use std::collections::{BTreeMap, BTreeSet};

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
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

#[derive(Debug)]
enum Node {
    Scalar(String, ScalarStyle),
    Seq(Vec<Node>),
    Map(BTreeMap<String, Node>),
}

/// Parse a single YAML 1.2 document into a strict tree with no duplicate keys, anchors, aliases, or tags.
fn parse_yaml(yaml: &str) -> Result<Node, Fail> {
    let mut events = Vec::new();
    for item in Parser::new_from_str(yaml) {
        let (event, span) = item.map_err(|error| format!("invalid YAML: {error}"))?;
        events.push((event, span));
    }
    let mut at = 0usize;
    let expect = |at: &mut usize| -> Result<&Event<'_>, Fail> {
        let (event, _) = events.get(*at).ok_or("unexpected end of YAML stream")?;
        *at += 1;
        Ok(event)
    };
    if !matches!(expect(&mut at)?, Event::StreamStart) {
        return Err("expected YAML stream start".into());
    }
    match expect(&mut at)? {
        Event::StreamEnd => return Err("manifest is empty".into()),
        Event::DocumentStart(_) => {}
        other => return Err(format!("unexpected YAML event: {other:?}").into()),
    }
    let root = read_node(&events, &mut at)?;
    if !matches!(expect(&mut at)?, Event::DocumentEnd) {
        return Err("expected YAML document end".into());
    }
    match expect(&mut at)? {
        Event::StreamEnd => Ok(root),
        Event::DocumentStart(_) => Err("manifest must contain a single YAML document".into()),
        other => Err(format!("unexpected trailing YAML event: {other:?}").into()),
    }
}

fn read_node(events: &[(Event<'_>, Span)], at: &mut usize) -> Result<Node, Fail> {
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
                items.push(read_node(events, at)?);
            }
            *at += 1;
            Ok(Node::Seq(items))
        }
        Event::MappingStart(anchor, tag) => {
            reject_meta(anchor, tag.is_some(), span)?;
            let mut map = BTreeMap::new();
            while !matches!(events.get(*at), Some((Event::MappingEnd, _))) {
                let key_span = events.get(*at).map(|(_, s)| *s).unwrap_or(span);
                let key = match read_node(events, at)? {
                    Node::Scalar(text, style) => {
                        if style == ScalarStyle::Plain && (text.is_empty() || text == "~" || text.eq_ignore_ascii_case("null")) {
                            return Err(format!("mapping key cannot be null (line {})", key_span.start.line()).into());
                        }
                        text
                    }
                    _ => return Err(format!("mapping keys must be strings (line {})", key_span.start.line()).into()),
                };
                let value = read_node(events, at)?;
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
        Node::Scalar(text, ScalarStyle::Plain)
            if text.is_empty()
                || text == "~"
                || text.eq_ignore_ascii_case("null")
                || text.eq_ignore_ascii_case("true")
                || text.eq_ignore_ascii_case("false") =>
        {
            Err(format!("{context} must be a string, got \"{text}\"").into())
        }
        Node::Scalar(text, _) => Ok(text.as_str()),
        _ => Err(format!("{context} must be a string").into()),
    }
}

fn as_u32(node: &Node, context: &str) -> Result<u32, Fail> {
    match node {
        Node::Scalar(text, ScalarStyle::Plain) => {
            text.parse::<u32>().map_err(|_| format!("{context} must be an integer, got \"{text}\"").into())
        }
        _ => Err(format!("{context} must be an integer").into()),
    }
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
pub fn valid_id(id: &str) -> bool {
    let bytes = id.as_bytes();
    (1..=64).contains(&bytes.len())
        && bytes[0].is_ascii_lowercase()
        && bytes[1..].iter().all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || matches!(byte, b'_' | b'-'))
}

/// Valid DNS hostname (at least two dot-separated RFC 1123 labels, non-numeric TLD).
pub fn valid_hostname(host: &str) -> bool {
    if host.is_empty() || host.len() > 253 || !host.is_ascii() || !host.contains('.') {
        return false;
    }
    let labels: Vec<&str> = host.split('.').collect();
    let label_ok = |label: &str| {
        let bytes = label.as_bytes();
        (1..=63).contains(&bytes.len())
            && bytes[0].is_ascii_alphanumeric()
            && bytes[bytes.len() - 1].is_ascii_alphanumeric()
            && bytes.iter().all(|byte| byte.is_ascii_alphanumeric() || *byte == b'-')
    };
    let Some(tld) = labels.last() else {
        return false;
    };
    labels.iter().all(|label| label_ok(label)) && tld.len() >= 2 && tld.bytes().any(|byte| byte.is_ascii_alphabetic())
}

fn canonical_group(group: &str) -> String {
    group.trim().replace('_', " ").to_ascii_lowercase()
}

fn valid_group_name(group: &str) -> bool {
    !group.is_empty()
        && group == group.trim()
        && group != "."
        && group != ".."
        && !group.contains("  ")
        && !group.contains("__")
        && group.bytes().any(|byte| byte.is_ascii_alphabetic())
        && group.chars().all(|ch| !ch.is_control() && ch != '/' && ch != '\\' && (!ch.is_whitespace() || ch == ' '))
}

impl Manifest {
    pub fn parse(yaml: &str) -> Result<Self, Fail> {
        let root_node = parse_yaml(yaml)?;
        let root = as_map(&root_node, "manifest")?;
        reject_unknown(root, &["version", "sources", "datasets", "transforms", "publications"], "manifest")?;

        let version_node = root.get("version").ok_or("manifest is missing required field \"version\"")?;
        let version = as_u32(version_node, "manifest version")?;
        if version != 1 {
            return Err(format!("unsupported manifest version {version}; only version 1 is supported").into());
        }

        let sources_map = as_map(root.get("sources").ok_or("manifest is missing required field \"sources\"")?, "sources")?;
        if sources_map.is_empty() {
            return Err("manifest sources must not be empty".into());
        }
        let mut sources = BTreeMap::new();
        for (id, node) in sources_map {
            if !valid_id(id) {
                return Err(format!("invalid source id \"{id}\"").into());
            }
            let fields = as_map(node, &format!("source \"{id}\""))?;
            reject_unknown(fields, &["mode", "host"], &format!("source \"{id}\""))?;
            let mode_text = as_str(
                fields.get("mode").ok_or(format!("source \"{id}\" is missing \"mode\""))?,
                &format!("source \"{id}\" mode"),
            )?;
            let mode = match mode_text {
                "direct" => SourceMode::Direct,
                "list" => SourceMode::List,
                "bulk" => SourceMode::Bulk,
                other => {
                    return Err(format!("source \"{id}\" has unsupported mode \"{other}\"; expected direct, list, or bulk").into())
                }
            };
            let host = as_str(
                fields.get("host").ok_or(format!("source \"{id}\" is missing \"host\""))?,
                &format!("source \"{id}\" host"),
            )?;
            if !valid_hostname(host) {
                return Err(format!("source \"{id}\" has invalid hostname \"{host}\"").into());
            }
            sources.insert(id.clone(), Source { mode, host: host.to_string() });
        }

        let datasets_map = as_map(root.get("datasets").ok_or("manifest is missing required field \"datasets\"")?, "datasets")?;
        if datasets_map.is_empty() {
            return Err("manifest datasets must not be empty".into());
        }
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
            let mut seen_sources = BTreeSet::new();
            for item in source_nodes {
                let source_id = as_str(item, &format!("dataset \"{id}\" source"))?;
                if !sources.contains_key(source_id) {
                    return Err(format!("dataset \"{id}\" references unknown source \"{source_id}\"").into());
                }
                if !seen_sources.insert(source_id.to_string()) {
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
        if transforms_map.is_empty() {
            return Err("manifest transforms must not be empty".into());
        }
        let mut transforms = BTreeMap::new();
        for (id, node) in transforms_map {
            if !valid_id(id) {
                return Err(format!("invalid transform id \"{id}\"").into());
            }
            let fields = as_map(node, &format!("transform \"{id}\""))?;
            reject_unknown(fields, &["dataset"], &format!("transform \"{id}\""))?;
            let dataset_id = as_str(
                fields.get("dataset").ok_or(format!("transform \"{id}\" is missing \"dataset\""))?,
                &format!("transform \"{id}\" dataset"),
            )?;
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
        let mut publications = BTreeMap::new();
        let mut seen_groups: BTreeMap<String, String> = BTreeMap::new();
        let mut owners: BTreeMap<String, String> = BTreeMap::new();
        for (group, node) in publications_map {
            if !valid_group_name(group) {
                return Err(format!("invalid publication data group \"{group}\"").into());
            }
            let norm = canonical_group(group);
            if let Some(existing) = seen_groups.insert(norm, group.clone()) {
                return Err(format!("ambiguous publication data groups \"{existing}\" and \"{group}\"").into());
            }
            let items = as_seq(node, &format!("publication \"{group}\""))?;
            if items.is_empty() {
                return Err(format!("publication \"{group}\" must list at least one transform").into());
            }
            let mut list = Vec::with_capacity(items.len());
            let mut seen_in_group = BTreeSet::new();
            for item in items {
                let transform_id = as_str(item, &format!("publication \"{group}\" transform"))?;
                if !transforms.contains_key(transform_id) {
                    return Err(format!("publication \"{group}\" references unknown transform \"{transform_id}\"").into());
                }
                if !seen_in_group.insert(transform_id.to_string()) {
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
}
