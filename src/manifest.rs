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
    pub publication_identities: BTreeMap<String, Vec<String>>,
    /// Transforms of a publication, preferred first.
    pub publication_priority: BTreeMap<String, Vec<Preference>>,
}

/// One transform in a publication's priority, recognised by the URLs of the requests its records link or embed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Preference {
    pub transform: String,
    pub hosts: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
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
    #[serde(skip_serializing_if = "Option::is_none")]
    pub browser: Option<Browser>,
}

/// The browser `prepare list` and `prepare fetch` must run this source in.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Browser {
    /// Always `true`: an optional browser has no meaning in v1.
    pub required: bool,
    /// Always `camoucat`.
    pub engine: String,
}

impl Browser {
    fn parse(node: &Node, owner: &str) -> Result<Self, Fail> {
        let owner = format!("{owner} browser");
        let fields = as_map(node, &owner)?;
        reject_unknown(fields, &["required", "engine"], &owner)?;
        let required = fields.get("required").ok_or_else(|| format!("{owner} is missing \"required\""))?;
        if !matches!(required, Node::Scalar(text, ScalarStyle::Plain) if matches!(text.as_str(), "true" | "True" | "TRUE")) {
            return Err(format!("{owner} required must be true").into());
        }
        let engine = text(fields, "engine", &owner)?;
        if engine != "camoucat" {
            return Err(format!("{owner} has unsupported engine \"{engine}\"; expected camoucat").into());
        }
        Ok(Self { required: true, engine: engine.to_string() })
    }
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

fn plain_yaml_number(text: &str) -> bool {
    if text.eq_ignore_ascii_case(".nan") {
        return true;
    }
    if let Some(oct) = text.strip_prefix("0o") {
        return !oct.is_empty() && oct.bytes().all(|byte| matches!(byte, b'0'..=b'7'));
    }
    if let Some(hex) = text.strip_prefix("0x") {
        return !hex.is_empty() && hex.bytes().all(|byte| byte.is_ascii_hexdigit());
    }
    let unsigned = text.strip_prefix(['+', '-']).unwrap_or(text);
    if unsigned.eq_ignore_ascii_case(".inf") {
        return true;
    }
    let (mantissa, exponent) = unsigned.split_once(['e', 'E']).map_or((unsigned, None), |(m, e)| (m, Some(e)));
    let digits = |s: &str| !s.is_empty() && s.bytes().all(|byte| byte.is_ascii_digit());
    let mantissa_ok = match mantissa.split_once('.') {
        Some(("", frac)) => digits(frac),
        Some((whole, frac)) => digits(whole) && frac.bytes().all(|byte| byte.is_ascii_digit()),
        None => digits(mantissa),
    };
    let exponent_ok = exponent.is_none_or(|exp| digits(exp.strip_prefix(['+', '-']).unwrap_or(exp)));
    mantissa_ok && exponent_ok
}

fn plain_non_string(text: &str, style: ScalarStyle) -> bool {
    style == ScalarStyle::Plain
        && (text.is_empty()
            || text == "~"
            || text.eq_ignore_ascii_case("null")
            || text.eq_ignore_ascii_case("true")
            || text.eq_ignore_ascii_case("false")
            || plain_yaml_number(text))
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
pub fn valid_id(id: &str) -> bool {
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

fn valid_identity_field(field: &str) -> bool {
    let bytes = field.as_bytes();
    (1..=128).contains(&bytes.len()) && bytes.iter().all(|byte| byte.is_ascii_alphanumeric() || *byte == b'_')
}

impl Manifest {
    pub fn parse(yaml: &str) -> Result<Self, Fail> {
        let root_node = parse_yaml(yaml)?;
        let root = as_map(&root_node, "manifest")?;
        reject_unknown(
            root,
            &["version", "sources", "datasets", "transforms", "publications", "publication_identities", "publication_priority"],
            "manifest",
        )?;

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
            reject_unknown(fields, &["mode", "host", "browser"], &owner)?;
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
            let browser = fields.get("browser").map(|node| Browser::parse(node, &owner)).transpose()?;
            sources.insert(id.clone(), Source { mode, host: host.to_string(), browser });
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

        // A key of `field` has to spell its publication exactly.
        let declared = |field: &str, group: &str| -> Result<(), Fail> {
            if publications.contains_key(group) {
                return Ok(());
            }
            if let Some(declared) = publications.keys().find(|known| canonical_group(known) == canonical_group(group)) {
                return Err(format!("{field} key \"{group}\" must exactly match declared publication \"{declared}\"").into());
            }
            Err(format!("{field} references unknown publication \"{group}\"").into())
        };

        let mut publication_identities: BTreeMap<String, Vec<String>> = BTreeMap::new();
        if let Some(identities_node) = root.get("publication_identities") {
            let identities_map = as_map(identities_node, "publication_identities")?;
            if identities_map.is_empty() {
                return Err("manifest publication_identities must not be empty".into());
            }
            for (group, node) in identities_map {
                declared("publication_identities", group)?;
                let owner = format!("publication_identities \"{group}\"");
                let items = as_seq(node, &owner)?;
                if items.is_empty() {
                    return Err(format!("{owner} must list at least one field").into());
                }
                let mut fields = Vec::with_capacity(items.len());
                for item in items {
                    let field = as_str(item, &format!("{owner} field"))?;
                    if !valid_identity_field(field) {
                        return Err(format!("{owner} has invalid identity field \"{field}\"").into());
                    }
                    if fields.iter().any(|known| known == field) {
                        return Err(format!("{owner} lists duplicate identity field \"{field}\"").into());
                    }
                    fields.push(field.to_string());
                }
                publication_identities.insert(group.clone(), fields);
            }
        }

        let mut publication_priority: BTreeMap<String, Vec<Preference>> = BTreeMap::new();
        if let Some(priority_node) = root.get("publication_priority") {
            let priority_map = as_map(priority_node, "publication_priority")?;
            if priority_map.is_empty() {
                return Err("manifest publication_priority must not be empty".into());
            }
            for (group, node) in priority_map {
                declared("publication_priority", group)?;
                let owner = format!("publication_priority \"{group}\"");
                let items = as_seq(node, &owner)?;
                if items.len() < 2 {
                    return Err(format!("{owner} must rank at least two transforms").into());
                }
                let mut entries: Vec<Preference> = Vec::with_capacity(items.len());
                for item in items {
                    let fields = as_map(item, &format!("{owner} entry"))?;
                    reject_unknown(fields, &["transform", "hosts", "path"], &format!("{owner} entry"))?;
                    let transform = text(fields, "transform", &format!("{owner} entry"))?;
                    if !publications[group].iter().any(|known| known == transform) {
                        return Err(format!("{owner} transform \"{transform}\" is not in publication \"{group}\"").into());
                    }
                    if entries.iter().any(|known| known.transform == transform) {
                        return Err(format!("{owner} lists duplicate transform \"{transform}\"").into());
                    }
                    let owner = format!("{owner} transform \"{transform}\"");
                    let nodes = as_seq(
                        fields.get("hosts").ok_or_else(|| format!("{owner} is missing \"hosts\""))?,
                        &format!("{owner} hosts"),
                    )?;
                    if nodes.is_empty() {
                        return Err(format!("{owner} must list at least one host").into());
                    }
                    let path = fields.get("path").map(|v| as_str(v, &format!("{owner} path"))).transpose()?;
                    if let Some(route) = path {
                        if route.len() > 1024
                            || !route.starts_with('/')
                            || route[1..].split('/').any(|segment| {
                                segment.is_empty()
                                    || segment.starts_with('.')
                                    || !segment.bytes().all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
                            })
                        {
                            return Err(format!("{owner} has invalid request path").into());
                        }
                    }
                    let mut hosts: Vec<String> = Vec::with_capacity(nodes.len());
                    for node in nodes {
                        let host = as_str(node, &format!("{owner} host"))?;
                        if !valid_hostname(host) {
                            return Err(format!("{owner} has invalid hostname \"{host}\"").into());
                        }
                        // A rule without a path owns the entire host.
                        if hosts.iter().any(|h| h == host)
                            || entries.iter().any(|known| {
                                known.hosts.iter().any(|h| h == host)
                                    && (path.is_none() || known.path.is_none() || known.path.as_deref() == path)
                            })
                        {
                            return Err(format!("publication_priority \"{group}\" lists host \"{host}\" twice").into());
                        }
                        hosts.push(host.to_string());
                    }
                    entries.push(Preference { transform: transform.to_string(), hosts, path: path.map(str::to_owned) });
                }
                if let Some(missing) = publications[group].iter().find(|id| !entries.iter().any(|entry| entry.transform == **id))
                {
                    return Err(format!("{owner} does not rank transform \"{missing}\"").into());
                }
                if !publication_identities.contains_key(group) {
                    return Err(format!("{owner} requires publication_identities for \"{group}\"").into());
                }
                publication_priority.insert(group.clone(), entries);
            }
        }

        Ok(Self { version, sources, datasets, transforms, publications, publication_identities, publication_priority })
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
    pub fn select(&self, path: &str, groups: &[String]) -> Result<Self, Fail> {
        let mut plan = Self { publications: BTreeMap::new(), ..self.clone() };
        for raw in groups {
            if !valid_group_name(&raw.replace('_', " ")) {
                return Err(format!("invalid data group \"{raw}\"").into());
            }
            let Some((name, ids)) = self.publication(raw) else {
                let known: Vec<&str> = self.publications.keys().map(String::as_str).collect();
                return Err(format!("{path} has no publication data group \"{raw}\"; it has: {}", known.join(", ")).into());
            };
            plan.publications.insert(name.to_string(), ids.to_vec());
        }
        plan.publication_identities.retain(|group, _| plan.publications.contains_key(group));
        plan.publication_priority.retain(|group, _| plan.publications.contains_key(group));
        plan.transforms.retain(|id, _| plan.publications.values().flatten().any(|used| used == id));
        plan.datasets.retain(|id, _| plan.transforms.values().any(|transform| transform.dataset == *id));
        plan.sources.retain(|id, _| plan.datasets.values().any(|dataset| dataset.sources.contains(id)));
        Ok(plan)
    }
}
