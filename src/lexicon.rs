//! The lexicon check: a port of elephant-cli's `JsonValidatorService` for the
//! county CAR path, on top of the `jsonschema` crate.
//!
//! A schema reference with `cid` names a target schema. Check relationship
//! links in the input, then resolve them and validate the linked objects.

use crate::report::Row;
use crate::schemas::{Schemas, Trouble};
use cid::Cid;
use jsonschema::error::{TypeKind, ValidationErrorKind};
use jsonschema::paths::Location;
use jsonschema::{Draft, Keyword, ValidationError, Validator};
use regex::bytes::Regex;
use serde_json::{json, Map, Value};
use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::sync::{LazyLock, OnceLock};

pub struct Finding {
    pub path: String,
    pub message: String,
    pub value: String,
}

/// A schema with its CID links replaced, and the paths where data may hold a pointer.
struct Linked {
    schema: Value,
    allowed: Vec<String>,
    /// The links (paths as in `allowed`) with only `ANCESTOR` keywords on every schema node above them.
    exact: Vec<String>,
}

/// How `Lexicon::resolve` writes a CID link.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum Links {
    /// As the schema it links to.
    Plain,
    /// As `anyOf: [{const: REPEAT}, <the schema it links to>]`: what `Group::validate` checks a data group
    /// against when it has left out, as `REPEAT`, every pointer it already resolved at the same path.
    Repeats,
}

/// What stands in for a pointer resolved a second time at the same path (see `Group::validate`): no file
/// or block holds it.
static REPEAT: LazyLock<String> = LazyLock::new(|| {
    use std::hash::{BuildHasher, Hasher};
    let nonce = std::collections::hash_map::RandomState::new().build_hasher().finish();
    format!("\u{0}elephant-cli: resolved before ({nonce:016x})")
});

/// The keywords a schema node above a link may use for the data at the link to be checked once per pointer
/// (see `Group::validate`): each says where a value sits (`properties`, an `items` object) or checks the
/// shape of the value it is on, never compares two values or picks a subschema by what another value holds.
const ANCESTOR: [&str; 14] = [
    "$schema",
    "$comment",
    "title",
    "description",
    "deprecated",
    "type",
    "properties",
    "required",
    "additionalProperties",
    "items",
    "minItems",
    "maxItems",
    "minProperties",
    "maxProperties",
];

/// Whether a schema node uses only `ANCESTOR` keywords.
fn ancestor(fields: &Map<String, Value>) -> bool {
    fields.iter().all(|(key, value)| match key.as_str() {
        "additionalProperties" => value.is_boolean(),
        "items" => value.is_object(),
        key => ANCESTOR.contains(&key),
    })
}

/// A data group schema, ready to validate data against.
pub enum Group {
    /// The schema could not be loaded; the reason.
    Missing(String),
    /// Not shaped like a data group schema (`label` and `relationships`, nothing else).
    Invalid,
    Broken(String),
    Ready {
        schema: Value,
        allowed: HashSet<String>,
        validator: Box<Validator>,
        /// What checks a pointer once where it repeats, when some link allows it.
        repeats: Option<Box<Repeats>>,
    },
}

/// The links whose data `Group::validate` checks once per pointer, and the schema (links written as
/// `Links::Repeats`) and validator it checks with, built the first time a data group repeats a pointer.
pub struct Repeats {
    once: HashSet<String>,
    schema: Value,
    validator: OnceLock<Option<Box<Validator>>>,
}

pub struct Lexicon {
    linked: HashMap<(String, Links), Arc<Linked>>,
    groups: HashMap<String, Arc<Group>>,
}

static URI: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?-u)^https?://([\w-]+@)?[\w-]+(\.[\w-]+)+([\w\-.,@?^=%&:/~+#]*[\w\-@?^=%&/~+#])?$").unwrap());
static IPFS: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^ipfs://[A-Za-z0-9]{46,64}$").unwrap());
static RATE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?-u)^\d+\.\d{3}$").unwrap());

fn ipfs_uri(value: &str) -> bool {
    if value.starts_with("./") {
        return value.len() > 2;
    }
    IPFS.is_match(value.as_bytes())
        && Cid::try_from(&value[7..]).is_ok_and(|cid| {
            cid.version() == cid::Version::V1 && [0x55, 0x70, 0x0129].contains(&cid.codec()) && cid.hash().code() == 0x12
        })
}

/// ajv formats apply to one type; `currency` is the only numeric one, so it
/// becomes a keyword of its own.
struct Currency;

fn currency(value: &Value) -> bool {
    let Some(number) = value.as_f64() else {
        return true;
    };
    // ponytail: counts decimals in Rust's shortest form; JavaScript switches to
    // exponent notation below 1e-6, where the original accepts some values
    // this rejects.
    number.is_finite() && number >= 0.0 && format!("{number}").split_once('.').is_none_or(|(_, decimals)| decimals.len() <= 2)
}

impl<'i> Keyword<'i> for Currency {
    fn validate(&self, instance: &'i Value) -> Result<(), ValidationError<'i>> {
        if currency(instance) {
            return Ok(());
        }
        Err(ValidationError::custom("must be a positive number with at most 2 decimal places"))
    }

    fn is_valid(&self, instance: &'i Value) -> bool {
        currency(instance)
    }
}

fn currency_keyword<'a>(
    _parent: &'a Map<String, Value>,
    _value: &'a Value,
    _path: Location,
) -> Result<Box<dyn for<'i> Keyword<'i>>, ValidationError<'a>> {
    Ok(Box::new(Currency))
}

fn truthy(value: &&Value) -> bool {
    !matches!(value, Value::Null | Value::Bool(false)) && value.as_str() != Some("")
}

/// Whether a schema node is a link to another schema.
fn cid_link(fields: &Map<String, Value>) -> Option<&str> {
    let cid = fields.get("cid")?.as_str().filter(|cid| !cid.is_empty())?;
    let kind = fields.get("type")?;
    // New catalogs describe the IPLD object. Older catalogs used a string placeholder.
    let reference = |kind: &Value| kind == "string" || kind == "object";
    (reference(kind) || kind.as_array().is_some_and(|kinds| kinds.iter().any(reference))).then_some(cid)
}

/// Paths grow as `a.b` for a property and `a[]` for items; re-root one recorded from ''.
fn join(base: &str, path: &str) -> String {
    if base.is_empty() || path.is_empty() {
        return format!("{base}{path}");
    }
    if path.starts_with('[') {
        return format!("{base}{path}");
    }
    format!("{base}.{path}")
}

/// A value as JavaScript's `String()` prints it.
fn text(value: &Value) -> String {
    match value {
        Value::Null => "null".to_string(),
        Value::String(text) => text.clone(),
        Value::Number(number) => match number.as_f64() {
            Some(float) if number.is_f64() && float.fract() == 0.0 && float.abs() < 1e21 => format!("{float:.0}"),
            _ => number.to_string(),
        },
        Value::Bool(flag) => flag.to_string(),
        other => other.to_string(),
    }
}

/// The messages of one error, worded as elephant-cli words them.
fn messages(kind: &ValidationErrorKind) -> Vec<String> {
    use ValidationErrorKind as K;
    let one = |message: String| vec![message];
    match kind {
        K::Format { format } => one(match format.as_str() {
            "date" => "must be a valid ISO date in YYYY-MM-DD format".to_string(),
            "date-time" => "must be a valid ISO date-time in YYYY-MM-DDTHH:mm:ss.sssZ format".to_string(),
            "time" => "must be a valid ISO time in HH:mm:ss format".to_string(),
            "email" => "must be a valid email address".to_string(),
            "hostname" => "must be a valid hostname".to_string(),
            "ipv4" => "must be a valid IPv4 address".to_string(),
            "ipv6" => "must be a valid IPv6 address".to_string(),
            "uri" => "must be a valid URI starting with http:// or https://".to_string(),
            "uri-reference" => "must be a valid URI reference".to_string(),
            "iri" => "must be a valid IRI (Internationalized Resource Identifier)".to_string(),
            "iri-reference" => "must be a valid IRI reference".to_string(),
            "uuid" => "must be a valid UUID".to_string(),
            "json-pointer" => "must be a valid JSON Pointer".to_string(),
            "relative-json-pointer" => "must be a valid relative JSON Pointer".to_string(),
            "regex" => "must be a valid regular expression".to_string(),
            "cid" => "must be a valid IPFS Content Identifier (CID)".to_string(),
            "ipfs_uri" => "must be a valid IPFS URI in format ipfs://[CID] with CIDv1 using raw, dag-pb, or dag-json codec and sha256 or a relative file path starting with ./".to_string(),
            "rate_percent" => "must be a percentage rate with exactly 3 decimal places (e.g., \"12.345\")".to_string(),
            other => format!("must match format \"{other}\""),
        }),
        K::Required { property } => one(format!("missing required property '{}'", text(property))),
        K::AdditionalProperties { unexpected } => {
            unexpected.iter().map(|name| format!("unexpected property '{name}'")).collect()
        }
        K::Type { kind: TypeKind::Single(kind) } => one(format!("must be {kind}")),
        K::Type { kind: TypeKind::Multiple(kinds) } => {
            one(format!("must be {}", kinds.iter().map(|kind| kind.to_string()).collect::<Vec<_>>().join(",")))
        }
        K::Enum { options } => {
            let listed = options.as_array().into_iter().flatten();
            let names: Vec<String> =
                listed.map(|option| if option.is_null() { String::new() } else { text(option) }).collect();
            one(format!("must be one of: {}", names.join(", ")))
        }
        K::AnyOf { .. } => one("must match a schema in anyOf".to_string()),
        K::OneOfNotValid { .. } | K::OneOfMultipleValid { .. } => {
            one("must match exactly one schema in oneOf".to_string())
        }
        K::Constant { .. } => one("must be equal to constant".to_string()),
        K::Pattern { pattern } => one(format!("must match pattern \"{pattern}\"")),
        K::MinLength { limit } => one(format!("must NOT have fewer than {limit} characters")),
        K::MaxLength { limit } => one(format!("must NOT have more than {limit} characters")),
        K::MinItems { limit } => one(format!("must NOT have fewer than {limit} items")),
        K::MaxItems { limit } => one(format!("must NOT have more than {limit} items")),
        K::Minimum { limit } => one(format!("must be >= {}", text(limit))),
        K::Maximum { limit } => one(format!("must be <= {}", text(limit))),
        K::ExclusiveMinimum { limit } => one(format!("must be > {}", text(limit))),
        K::ExclusiveMaximum { limit } => one(format!("must be < {}", text(limit))),
        K::Custom { message, .. } => one(message.clone()),
        other => one(format!("{other:?}")),
    }
}

/// Where each `then` or `else` on an error's schema path applies in the data:
/// the keyword, and how many segments of the error's instance path lead to
/// the value the `if` was asked about.
fn conditions(schema: &str) -> Vec<(&str, usize)> {
    let parts: Vec<&str> = schema.split('/').skip(1).collect();
    let (mut at, mut depth, mut found) = (0, 0, Vec::new());
    while at < parts.len() {
        // a keyword that ends the path is the one that failed; it names no place in the data
        let inner = at + 1 < parts.len();
        match parts[at] {
            "properties" | "patternProperties" | "prefixItems" if inner => {
                depth += 1;
                at += 2;
            }
            "$defs" | "definitions" | "dependentSchemas" | "allOf" | "anyOf" | "oneOf" if inner => at += 2,
            "items" | "additionalProperties" | "contains" | "unevaluatedProperties" | "unevaluatedItems" if inner => {
                depth += 1;
                // `items/3/...` is the fourth schema of a tuple
                at += if parts[at + 1].bytes().all(|byte| byte.is_ascii_digit()) { 2 } else { 1 };
            }
            keyword @ ("then" | "else") => {
                found.push((keyword, depth));
                at += 1;
            }
            _ => at += 1,
        }
    }
    found
}

/// Flatten an error and, like ajv with `allErrors`, the errors of every
/// `anyOf`/`oneOf` branch that did not match, and one row for every `then` or
/// `else` the error sits under. `seen` holds the conditions already reported.
fn collect(error: &ValidationError<'_>, schema: &Value, data: &Value, seen: &mut HashSet<String>, into: &mut Vec<Finding>) {
    use ValidationErrorKind as K;
    if let K::AnyOf { context } | K::OneOfNotValid { context } = error.kind() {
        context.iter().flatten().for_each(|inner| collect(inner, schema, data, seen, into));
    }
    let instance: &Value = error.instance();
    let pointer = instance.get("/").filter(|_| instance.is_object());
    let path = error.instance_path().as_str();
    // the types a value may have, in the order the schema lists them, as ajv prints them
    let listed = match error.kind() {
        K::Type { kind: TypeKind::Multiple(_) } => schema.pointer(error.schema_path().as_str()).and_then(Value::as_array),
        _ => None,
    };
    let listed = listed.map(|kinds| vec![format!("must be {}", kinds.iter().map(text).collect::<Vec<_>>().join(","))]);
    let schema_path = error.schema_path().as_str();
    let conditional_null = (schema_path.contains("/then/") || schema_path.contains("/else/")) && !schema_path.contains("/anyOf/");
    for message in listed.unwrap_or_else(|| messages(error.kind())) {
        // A pointer left in place where the schema wants a string, or a conditional
        // `then`/`else` rule forbidding a field (`type: "null"`), which `filter` would
        // otherwise drop as nullable-`anyOf` noise.
        let message = match pointer {
            Some(target) if message.contains("must be string") => {
                let target = text(target);
                if target.starts_with("./") {
                    format!("File {target} does not exist or is not a valid JSON file.")
                } else {
                    format!("Value {target} is not a valid CID or file path.")
                }
            }
            _ if conditional_null && message == "must be null" => "must be omitted or null".to_string(),
            _ => message,
        };
        into.push(Finding {
            path: if path.is_empty() { "/".to_string() } else { path.to_string() },
            message,
            value: text(instance),
        });
    }
    for (keyword, depth) in conditions(error.schema_path().as_str()) {
        let asked: String = path.split('/').skip(1).take(depth).map(|part| format!("/{part}")).collect();
        if seen.insert(format!("{keyword} {asked}")) {
            into.push(Finding {
                value: data.pointer(&asked).map(text).unwrap_or_default(),
                path: if asked.is_empty() { "/".to_string() } else { asked },
                message: format!("must match \"{keyword}\" schema"),
            });
        }
    }
}

/// The branches of a schema's `anyOf`.
fn options(schema: Option<&Value>) -> impl Iterator<Item = &Value> {
    schema.and_then(|schema| schema.get("anyOf")).and_then(Value::as_array).into_iter().flatten()
}

/// The schema of one named property.
fn property<'a>(schema: &'a Value, key: &str) -> Option<&'a Value> {
    schema.get("properties")?.get(key).filter(truthy)
}

/// What a pointer `{"/": "<cid or ./file>"}` names: the value to put in its
/// place, or why it cannot be had.
pub type Source<'s, 'a> = &'s dyn Fn(&str) -> Result<Cow<'a, Value>, String>;

/// The pointers already resolved, by pointer and path, when they are to be resolved once (see `Group::validate`).
struct Seen<'r> {
    /// The links where a pointer is resolved once.
    once: &'r HashSet<String>,
    resolved: HashSet<(String, String)>,
    /// Whether a pointer was left out as `REPEAT`.
    repeated: bool,
}

/// Replace the pointers the schema allows by the values they name.
fn pointers<'a>(
    data: &Value,
    schema: Option<&Value>,
    allowed: &HashSet<String>,
    path: &str,
    source: Source<'_, 'a>,
    resolved: bool,
) -> Result<Value, String> {
    walk(data, schema, allowed, path, source, resolved, &mut None)
}

/// `pointers`, leaving out as `REPEAT`, with `seen`, a pointer at a link already resolved at the same path.
fn walk<'a>(
    data: &Value,
    schema: Option<&Value>,
    allowed: &HashSet<String>,
    path: &str,
    source: Source<'_, 'a>,
    resolved: bool,
    seen: &mut Option<Seen<'_>>,
) -> Result<Value, String> {
    // Check the wire representation before replacing a link with its target.
    // A nullable singleton may be null, but an array element may never be null.
    if allowed.contains(path) && path.starts_with("relationships.") {
        if resolved {
            if !data.is_object() || crate::canonical::link(data).is_some() {
                return Err(format!("{path} must resolve to an object"));
            }
            crate::archive::require_link(data).map_err(|error| format!("{path}: {error}"))?;
        } else if data.is_null() && options(schema).any(|option| option["type"] == "null") {
            return Ok(Value::Null);
        } else if crate::canonical::link(data).is_none() {
            return Err(format!("{path} must be an IPLD link"));
        }
    }
    match data {
        Value::Object(fields) => {
            if let (1, Some(Value::String(pointer))) = (fields.len(), fields.get("/")) {
                let allows = allowed.contains(path)
                    || options(schema).any(|option| {
                        let kind = option.get("type");
                        kind.is_none_or(|kind| kind != "null")
                            && (kind.is_some_and(|kind| kind == "object")
                                || option.get("properties").as_ref().is_some_and(truthy)
                                || !kind.as_ref().is_some_and(truthy))
                    });
                // A property that is itself an IPLD link to a real block (`block_cid`) is checked as the link.
                let block = |schema: &Value| {
                    schema
                        .get("properties")
                        .and_then(Value::as_object)
                        .is_some_and(|named| named.len() == 1 && named.contains_key("/"))
                };
                if !allows || schema.is_some_and(block) || options(schema).any(block) {
                    return Ok(data.clone());
                }
                if pointer.is_empty() {
                    return Err("Failed to resolve pointer - empty string is not a valid CID or file path".to_string());
                }
                if let Some(seen) = seen.as_mut().filter(|seen| seen.once.contains(path)) {
                    if !seen.resolved.insert((pointer.clone(), path.to_string())) {
                        seen.repeated = true;
                        return Ok(Value::String(REPEAT.clone()));
                    }
                }
                let resolved = source(pointer).and_then(|value| walk(&value, schema, allowed, path, source, true, seen));
                if Cid::try_from(pointer.as_str()).is_err() {
                    return resolved;
                }
                return resolved.map_err(|error| format!("Failed to resolve CID pointer: {error}"));
            }
            let mut resolved = Map::with_capacity(fields.len());
            for (key, value) in fields {
                let next = if path.is_empty() { key.clone() } else { format!("{path}.{key}") };
                if !value.is_object() && !value.is_array() && !allowed.contains(&next) {
                    resolved.insert(key.clone(), value.clone());
                    continue;
                }
                let named = schema
                    .and_then(|schema| property(schema, key))
                    .or_else(|| options(schema).find_map(|option| property(option, key)));
                resolved.insert(key.clone(), walk(value, named, allowed, &next, source, false, seen)?);
            }
            Ok(Value::Object(resolved))
        }
        Value::Array(items) => {
            let item = schema.and_then(|schema| schema.get("items")).filter(truthy);
            let next = format!("{path}[]");
            items
                .iter()
                .map(|value| walk(value, item, allowed, &next, source, false, seen))
                .collect::<Result<_, _>>()
                .map(Value::Array)
        }
        other => Ok(other.clone()),
    }
}

impl Lexicon {
    pub fn new() -> Lexicon {
        Lexicon { linked: HashMap::new(), groups: HashMap::new() }
    }

    /// Replace every schema link below `schema`, noting the paths that hold one, and in `exact` those with
    /// only `ANCESTOR` keywords above them (`clean`: so far, on the nodes above `schema`).
    #[allow(clippy::too_many_arguments)]
    fn resolve(
        &mut self,
        schema: &Value,
        allowed: &mut Vec<String>,
        path: &str,
        schemas: &mut Schemas,
        links: Links,
        clean: bool,
        exact: &mut Vec<String>,
    ) -> Result<Value, Trouble> {
        match schema {
            Value::Object(fields) => {
                if let Some(cid) = cid_link(fields) {
                    allowed.push(path.to_string());
                    let linked = self.link(cid, schemas, links).map_err(|error| error.within("Failed to resolve schema CID"))?;
                    allowed.extend(linked.allowed.iter().map(|inner| join(path, inner)));
                    if clean {
                        exact.push(path.to_string());
                        exact.extend(linked.exact.iter().map(|inner| join(path, inner)));
                    }
                    let nullable =
                        fields["type"].as_array().is_some_and(|kinds| kinds.len() > 1 && kinds.iter().any(|kind| kind == "null"));
                    let written =
                        if nullable { json!({ "anyOf": [{ "type": "null" }, linked.schema] }) } else { linked.schema.clone() };
                    return Ok(match links {
                        Links::Plain => written,
                        Links::Repeats => json!({ "anyOf": [{ "const": *REPEAT }, written] }),
                    });
                }
                let clean = clean && ancestor(fields);
                let mut resolved = Map::with_capacity(fields.len());
                for (key, value) in fields {
                    let next = match (key.as_str(), value) {
                        ("properties", Value::Object(named)) => {
                            let mut properties = Map::with_capacity(named.len());
                            for (name, property) in named {
                                let inner = if path.is_empty() { name.clone() } else { format!("{path}.{name}") };
                                properties
                                    .insert(name.clone(), self.resolve(property, allowed, &inner, schemas, links, clean, exact)?);
                            }
                            Value::Object(properties)
                        }
                        ("items", _) => self.resolve(value, allowed, &format!("{path}[]"), schemas, links, clean, exact)?,
                        _ => self.resolve(value, allowed, path, schemas, links, clean, exact)?,
                    };
                    resolved.insert(key.clone(), next);
                }
                if fields.get("format").is_some_and(|format| format == "currency") {
                    resolved.insert("x-currency".to_string(), Value::Bool(true));
                }
                Ok(Value::Object(resolved))
            }
            Value::Array(items) => {
                let inner = format!("{path}[]");
                items
                    .iter()
                    .map(|item| self.resolve(item, allowed, &inner, schemas, links, clean, exact))
                    .collect::<Result<_, _>>()
                    .map(Value::Array)
            }
            other => Ok(other.clone()),
        }
    }

    /// A linked schema, resolved once per CID.
    fn link(&mut self, cid: &str, schemas: &mut Schemas, links: Links) -> Result<Arc<Linked>, Trouble> {
        if let Some(known) = self.linked.get(&(cid.to_string(), links)) {
            return Ok(known.clone());
        }
        let raw = schemas.get(cid).map_err(|error| error.within(&format!("Failed to load schema from CID {cid}")))?;
        let (mut allowed, mut exact) = (Vec::new(), Vec::new());
        let schema = self.resolve(&raw, &mut allowed, "", schemas, links, true, &mut exact)?;
        let linked = Arc::new(Linked { schema, allowed, exact });
        self.linked.insert((cid.to_string(), links), linked.clone());
        Ok(linked)
    }

    /// A data group schema resolved and compiled, once per CID. `Err` means it or a schema it links to is
    /// unavailable: nothing is kept then, and the next call asks again.
    pub fn group(&mut self, cid: &str, schemas: &mut Schemas) -> Result<Arc<Group>, Trouble> {
        if let Some(known) = self.groups.get(cid) {
            return Ok(known.clone());
        }
        let group = Arc::new(match schemas.get(cid) {
            Err(trouble) if trouble.unavailable => return Err(trouble),
            Err(trouble) => Group::Missing(trouble.reason),
            Ok(raw) => {
                let properties = raw.get("properties").and_then(Value::as_object);
                let shaped = raw.get("type").is_some_and(|kind| kind == "object")
                    && properties.is_some_and(|properties| {
                        properties.len() == 2
                            && properties.get("label").as_ref().is_some_and(truthy)
                            && properties.get("relationships").as_ref().is_some_and(truthy)
                    });
                let mut allowed = Vec::new();
                match self.resolve(&raw, &mut allowed, "", schemas, Links::Plain, true, &mut Vec::new()) {
                    _ if !shaped => Group::Invalid,
                    Err(trouble) if trouble.unavailable => return Err(trouble),
                    Err(trouble) => Group::Broken(trouble.reason),
                    Ok(schema) => {
                        // The same schema with its links written as `Links::Repeats`, for the links where that is exact.
                        let mut exact = Vec::new();
                        let repeats = self
                            .resolve(&raw, &mut Vec::new(), "", schemas, Links::Repeats, true, &mut exact)
                            .ok()
                            .filter(|_| !exact.is_empty())
                            .map(|schema| {
                                Box::new(Repeats { once: exact.into_iter().collect(), schema, validator: OnceLock::new() })
                            });
                        match compile(&schema) {
                            Err(error) => Group::Broken(error.to_string()),
                            Ok(validator) => Group::Ready {
                                schema,
                                allowed: allowed.into_iter().collect(),
                                validator: Box::new(validator),
                                repeats,
                            },
                        }
                    }
                }
            }
        });
        self.groups.insert(cid.to_string(), group.clone());
        Ok(group)
    }
}

/// A data group schema's validator.
fn compile(schema: &Value) -> Result<Validator, ValidationError<'_>> {
    jsonschema::options()
        .with_draft(Draft::Draft7)
        .should_validate_formats(true)
        .with_format("cid", |value: &str| Cid::try_from(value).is_ok())
        .with_format("ipfs_uri", ipfs_uri)
        .with_format("rate_percent", |value: &str| RATE.is_match(value.as_bytes()))
        .with_format("uri", |value: &str| URI.is_match(value.as_bytes()))
        .with_keyword("x-currency", currency_keyword)
        .build(schema)
}

impl Group {
    /// Validate one data group root. `None` when the schema cannot be used at
    /// all (`Missing` or `Invalid`); otherwise the schema errors found.
    pub fn validate<'a>(&self, data: &Value, source: Source<'_, 'a>) -> Option<Vec<Finding>> {
        let thrown =
            |error: &str| Finding { path: "root".to_string(), message: format!("Validation error: {error}"), value: text(data) };
        match self {
            Group::Missing(_) | Group::Invalid => None,
            Group::Broken(error) => Some(vec![thrown(error)]),
            Group::Ready { schema, allowed, validator, repeats } => {
                // Many relationships may link the same entity (every work record mapped from one capture links
                // its source_document, every one mapped on an entity links that entity): resolved at each, the
                // data would hold it once per relationship. At a link with only `ANCESTOR` keywords above it, a
                // pointer is resolved the first time and left out as `REPEAT` after, and the data is checked
                // against the schema that takes `REPEAT` at those links. That data is valid exactly when the
                // full data is: a left-out value is the one resolved, and checked by the same schema, at the same
                // path before, and nothing above it compares values or picks a schema by another value. Data
                // that is not valid is checked again in full, for the findings exactly as before.
                let mut seen =
                    repeats.as_ref().map(|repeats| Seen { once: &repeats.once, resolved: HashSet::new(), repeated: false });
                let once = walk(data, Some(schema), allowed, "", source, false, &mut seen);
                let repeated = seen.is_some_and(|seen| seen.repeated);
                let resolved = match (once, repeats) {
                    (Ok(once), Some(repeats)) if repeated => {
                        let fast = repeats.validator.get_or_init(|| compile(&repeats.schema).ok().map(Box::new));
                        if fast.as_ref().is_some_and(|fast| fast.is_valid(&once)) {
                            return Some(Vec::new());
                        }
                        pointers(data, Some(schema), allowed, "", source, false)
                    }
                    (Ok(once), _) => Ok(once),
                    (Err(_), _) => pointers(data, Some(schema), allowed, "", source, false),
                };
                let resolved = match resolved {
                    Err(error) => return Some(vec![thrown(&error)]),
                    Ok(resolved) => resolved,
                };
                let (mut findings, mut seen) = (Vec::new(), HashSet::new());
                validator.iter_errors(&resolved).for_each(|error| collect(&error, schema, &resolved, &mut seen, &mut findings));
                Some(findings)
            }
        }
    }
}

/// As in v1, suppress the nullable branch of an anyOf when its other branch gives the actual error,
/// fold address rows of a failed address into one, then dedupe within each group by
/// message and last path segment.
pub fn filter(entries: Vec<Row>) -> Vec<Row> {
    let mismatch = |message: &str| matches!(message, "must match a schema in anyOf" | "must match exactly one schema in oneOf");
    let address = |row: &Row| row.path.contains("property_has_address") && row.path.contains("/to");
    let mut failed = HashSet::new();
    let mut rows = Vec::new();
    let unions: HashSet<_> =
        entries.iter().filter(|row| mismatch(&row.message)).map(|row| (row.file.clone(), row.path.clone())).collect();
    let mut fallback = Vec::new();
    for row in entries {
        if row.message == "must be null" && unions.contains(&(row.file.clone(), row.path.clone())) {
            continue;
        }
        if address(&row) && mismatch(&row.message) {
            failed.insert(row.file.clone());
        }
        if mismatch(&row.message) {
            fallback.push(row);
        } else {
            rows.push(row);
        }
    }
    // Keep a generic mismatch if the group has no more specific finding.
    let mut reported: HashSet<_> = rows.iter().map(|row| row.file.clone()).collect();
    rows.extend(fallback.into_iter().filter(|row| reported.insert(row.file.clone())));
    let mut folded: Vec<Row> = Vec::new();
    let mut kept = Vec::new();
    for row in rows {
        if !(failed.contains(&row.file) && address(&row)) {
            kept.push(row);
            continue;
        }
        if folded.iter().all(|other| other.file != row.file) {
            folded.push(Row {
                path: "/relationships/property_has_address".to_string(),
                message: "Address should provide either unnormalized_address or normalized version distributed to other fields"
                    .to_string(),
                ..row
            });
        }
    }
    let mut seen = HashSet::new();
    kept.into_iter()
        .chain(folded)
        .filter(|row| {
            let last = row.path.split('/').rfind(|part| !part.is_empty()).unwrap_or("root");
            seen.insert((row.file.clone(), row.message.clone(), last.to_string()))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cids;

    fn row(path: &str, message: &str) -> Row {
        Row { file: "b".to_string(), path: path.to_string(), message: message.to_string(), ..Row::default() }
    }

    #[test]
    fn folds_a_failed_address_into_one_row_and_keeps_unrelated_type_errors() {
        let kept = filter(vec![
            row("/relationships/property_has_address/to", "must match exactly one schema in oneOf"),
            row("/relationships/property_has_address/to", "missing required property 'city'"),
            row("/relationships/property_has_address/to/zip", "must be null"),
            row("/units", "must be array"),
            row("/label", "must be one of: a, b"),
            row("/other/label", "must be one of: a, b"),
        ]);
        let found: Vec<_> = kept.iter().map(|row| (row.path.as_str(), row.message.as_str())).collect();
        assert_eq!(
            found,
            [
                ("/units", "must be array"),
                ("/label", "must be one of: a, b"),
                (
                    "/relationships/property_has_address",
                    "Address should provide either unnormalized_address or normalized version distributed to other fields"
                ),
            ]
        );
    }

    #[test]
    fn keeps_a_finding_for_each_group_with_the_same_invalid_source() {
        let error = |file: &str| Row {
            file: file.to_string(),
            ..row("/relationships", "missing required property 'source_http_request_has_source_document'")
        };
        let kept = filter(vec![error("seed.json"), error("county.json"), error("county.json")]);
        assert_eq!(kept.len(), 2);
    }

    #[test]
    fn replaces_a_pointer_only_where_the_schema_links() {
        let allowed: HashSet<String> = ["a".to_string()].into();
        let source = |_: &str| Ok(Cow::Owned(json!({ "x": 1 })));
        let cid = "bafkreihdwdcefgh4dqkjv67uzcmw7ojee6xedzdetojuzjevtenxquvyku";
        let data = json!({ "a": { "/": cid }, "b": { "/": cid } });
        let resolved = pointers(&data, None, &allowed, "", &source, false).unwrap();
        assert_eq!(resolved, json!({ "a": { "x": 1 }, "b": { "/": cid } }));
        let gone = |pointer: &str| Err(format!("block {pointer} is not in the car"));
        let missing = pointers(&data, None, &allowed, "", &gone, false).unwrap_err();
        assert_eq!(missing, format!("Failed to resolve CID pointer: block {cid} is not in the car"));
    }

    /// A data group of relationships `r` (`a` to `b`), with its schemas in a scratch cache; `conditional`
    /// adds a rule on `to` that depends on `from`, as `property_to_address` has.
    fn repeated(conditional: bool) -> (Arc<Group>, std::path::PathBuf) {
        let cid = |n: u8| cids::of_json(&json!({ "n": n }), &n.to_string()).to_string();
        let (group, relation, from, to) = (cid(1), cid(2), cid(3), cid(4));
        let dir = std::env::temp_dir().join(format!("elephant-cli-repeats-{}-{conditional}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut link = json!({
            "type": "object",
            "properties": { "from": { "cid": from, "type": "string" }, "to": { "cid": to, "type": "string" } },
            "required": ["from", "to"],
        });
        if conditional {
            link["allOf"] = json!([{
                "if": { "properties": { "from": { "properties": { "kind": { "const": "x" } }, "required": ["kind"] } } },
                "then": { "properties": { "to": { "required": ["needed"] } } },
            }]);
        }
        let schemas = [
            (
                &group,
                json!({
                    "type": "object",
                    "properties": {
                        "label": { "type": "string" },
                        "relationships": {
                            "type": "object",
                            "properties": { "r": { "type": "array", "items": { "cid": relation, "type": "string" } } },
                        },
                    },
                    "required": ["label", "relationships"],
                }),
            ),
            (&relation, link),
            (&from, json!({ "type": "object", "properties": { "kind": { "type": "string" } } })),
            (&to, json!({ "type": "object", "properties": { "needed": { "type": "string" } } })),
        ];
        for (cid, schema) in schemas {
            std::fs::write(dir.join(format!("{cid}.json")), schema.to_string()).unwrap();
        }
        let mut cache = Schemas::new(Some(dir.clone()), true);
        (Lexicon::new().group(&group, &mut cache).unwrap(), dir)
    }

    /// Findings as path and message.
    type Found = Vec<(String, String)>;

    /// What `Group::validate` found before it resolved a repeated pointer once: everything resolved and checked.
    fn in_full(group: &Group, data: &Value, source: Source<'_, '_>) -> Found {
        let Group::Ready { schema, allowed, validator, .. } = group else { panic!("not ready") };
        let resolved = pointers(data, Some(schema), allowed, "", source, false).unwrap();
        let (mut findings, mut seen) = (Vec::new(), HashSet::new());
        validator.iter_errors(&resolved).for_each(|error| collect(&error, schema, &resolved, &mut seen, &mut findings));
        findings.into_iter().map(|found| (found.path, found.message)).collect()
    }

    /// Two relationships, from `a1` and `a2`, to the same `b`.
    fn checked(group: &Group, a2: Value, b: Value) -> (Found, Found) {
        let files: HashMap<&str, Value> = [
            ("./r1.json", json!({ "from": { "/": "./a1.json" }, "to": { "/": "./b.json" } })),
            ("./r2.json", json!({ "from": { "/": "./a2.json" }, "to": { "/": "./b.json" } })),
            ("./a1.json", json!({ "kind": "y" })),
            ("./a2.json", a2),
            ("./b.json", b),
        ]
        .into();
        let source = |pointer: &str| files.get(pointer).map(Cow::Borrowed).ok_or_else(|| format!("no {pointer}"));
        let data = json!({ "label": "G", "relationships": { "r": [{ "/": "./r1.json" }, { "/": "./r2.json" }] } });
        let found = group.validate(&data, &source).unwrap().into_iter().map(|found| (found.path, found.message)).collect();
        (found, in_full(group, &data, &source))
    }

    #[test]
    fn a_pointer_repeated_at_a_link_is_checked_once_with_the_findings_it_had() {
        let (group, dir) = repeated(false);
        assert!(matches!(&*group, Group::Ready { repeats: Some(repeats), .. } if repeats.once.contains("relationships.r[].to")));
        // valid: the second `b` is left out, and nothing is found
        let (found, full) = checked(&group, json!({ "kind": "x" }), json!({ "needed": "yes" }));
        assert_eq!((found.as_slice(), full.as_slice()), (&[][..], &[][..]));
        // invalid where it repeats: found in full, at both relationships, as before
        let (found, full) = checked(&group, json!({ "kind": "x" }), json!({ "needed": 5 }));
        assert_eq!(found.len(), 2, "{found:?}");
        assert_eq!(found, full);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_link_under_a_rule_that_reads_another_value_is_resolved_every_time() {
        // `b` lacks `needed`, which only the relationship from a `kind: x` needs: left out there, it would pass
        let (group, dir) = repeated(true);
        let (found, full) = checked(&group, json!({ "kind": "x" }), json!({}));
        assert!(!found.is_empty());
        assert_eq!(found, full);
        let (found, full) = checked(&group, json!({ "kind": "y" }), json!({}));
        assert_eq!((found.as_slice(), full.as_slice()), (&[][..], &[][..]));
        assert!(
            matches!(&*group, Group::Ready { repeats, .. } if repeats.as_ref().is_none_or(|repeats| !repeats.once.contains("relationships.r[].to")))
        );
        std::fs::remove_dir_all(dir).unwrap();
    }
}
