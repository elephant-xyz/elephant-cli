//! elephant-cli: validate, hash, export, upload, prepare and transform
//! Elephant county data.
//!
//! Conventions every command follows, so the CLI is easy to script:
//! - stdout carries the result: a short text report, or with `--json` exactly
//!   one JSON document. Progress, warnings and errors go to stderr.
//! - Exit code 0 means success, 1 means the input was checked and found
//!   wanting, 2 means the command could not run (bad arguments, unreadable
//!   input, network failure).
//! - Nothing prompts, nothing needs a terminal.

mod browser;
mod canonical;
mod capture;
mod car;
mod cids;
mod county;
mod flow;
mod hash;
mod js;
mod ledger;
mod lexicon;
mod ocr;
mod package;
mod packed;
mod prepare;
mod property;
mod report;
mod schemas;
mod split;
mod tables;
mod transform;
mod units;
mod unixfs;
mod upload;
mod validate;

use clap::parser::ValueSource;
use clap::{ArgMatches, Args, CommandFactory, FromArgMatches, Parser, Subcommand};
use serde_json::{json, Value};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

pub type Fail = Box<dyn std::error::Error + Send + Sync>;

/// Every binary uses mimalloc, and QuickJS in it does too (`rust-alloc` in
/// Cargo.toml), so all targets run and are tested with one allocator. The
/// static binaries need it: in musl's own allocator threads wait for each
/// other, and validating a county CAR took 20 s instead of 6 s.
#[global_allocator]
static ALLOCATOR: mimalloc::MiMalloc = mimalloc::MiMalloc;

#[derive(Parser)]
#[command(name = "elephant-cli", version, about = "Validate, hash, export, upload, prepare and transform Elephant county data.")]
#[command(
    after_help = "Exit codes: 0 success, 1 the input failed its checks, 2 the command could not run.\nWith --json, stdout is exactly one JSON document; everything else goes to stderr."
)]
struct Cli {
    /// Print one JSON document describing the result on stdout instead of text
    #[arg(long, global = true)]
    json: bool,
    /// Directory holding lexicon schemas, one <cid>.json per schema [default: ~/.elephant-cli/schema-cache]
    #[arg(long, global = true, value_name = "DIR", env = "ELEPHANT_SCHEMA_CACHE_DIR")]
    schema_cache: Option<PathBuf>,
    /// Fetch no schemas (one missing from the cache is an error) and keep transform scripts off the network
    #[arg(long, global = true, env = "ELEPHANT_OFFLINE", value_parser = clap::builder::BoolishValueParser::new())]
    offline: bool,
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Fetch the source content for a parcel and add it to its seed ZIP
    Prepare(Prepare),
    /// Turn prepared source content into lexicon data-group files with county scripts or a handler package
    Transform(Transform),
    /// Transform, validate, hash (packed), and self-verify one property in a single strict sandbox process
    Package(Package),
    /// Check property outputs or a county CAR against the lexicon
    Validate(Validate),
    /// Give property outputs their CIDs and pack them into hashed ZIPs, a CSV and a county CAR
    Hash(Hash),
    /// Turn a county CAR into Parquet tables and, optionally, its Atlas page entry
    ExportTables(ExportTables),
    /// Send a county CAR or a tables directory to an IPFS node and verify it arrived
    Upload(Upload),
    /// List the source units of one county page (XPath for HTML, JSONPath for JSON), kept or stripped by a selector set
    Units(Units),
    /// Learn a county's selector set: the parts that appear identically on its sample pages
    LearnSelectors(LearnSelectors),
}

#[derive(Args)]
#[command(
    after_help = "The first mechanism that applies answers the seed's request:\n  --browser-flow-zip            a Browser Flow v2 package saves named captures\n  --multi-request-flow-file     several HTTP requests into one JSON file\n  (county Orange)               the Orange County, FL appraiser API\n  --browser-flow-file           a browser flow written as JSON\n  --use-browser                 a plain page load in the browser (GET only)\n  otherwise                     one HTTP request\n\nBrowser mechanisms need the obscura headless browser (https://github.com/h4ckf0r0day/obscura):\n`obscura` on PATH, --browser/OBSCURA_BIN, or --cdp-url/ELEPHANT_CDP_URL for a running browser.\n\nExamples:\n  elephant-cli prepare seed.zip --output-zip prepared.zip\n  elephant-cli prepare seed.zip --output-zip prepared.zip --browser-flow-zip flow.zip\n  elephant-cli prepare --input-csv parcels.csv --multi-request-flow-file flow.json --output-zip prepared.zip"
)]
struct Prepare {
    /// The seed ZIP: parcel.json or property_seed.json, and address.json or unnormalized_address.json
    input_zip: Option<PathBuf>,
    /// ZIP to write: the seed files plus what was fetched
    #[arg(long, value_name = "PATH")]
    output_zip: PathBuf,
    /// Instead of a seed ZIP: a CSV with a request_identifier column, one output file per row (with --multi-request-flow-file)
    #[arg(long, value_name = "PATH")]
    input_csv: Option<PathBuf>,
    /// A multi-request flow: several HTTP requests answered into one JSON file
    #[arg(long, value_name = "PATH")]
    multi_request_flow_file: Option<PathBuf>,
    /// A browser flow written as JSON
    #[arg(long, value_name = "PATH")]
    browser_flow_file: Option<PathBuf>,
    /// A Browser Flow v2 package (handler.js)
    #[arg(long, value_name = "PATH")]
    browser_flow_zip: Option<PathBuf>,
    /// Accepted for compatibility: `2` with --browser-flow-zip
    #[arg(long, value_name = "VERSION")]
    browser_flow_version: Option<String>,
    /// Load the page in the browser instead of fetching it (GET requests)
    #[arg(long)]
    use_browser: bool,
    /// With --use-browser: do not click the "Continue" notice some county sites show first
    #[arg(long)]
    no_continue: bool,
    /// With --use-browser: click this element once the page has loaded
    #[arg(long, value_name = "SELECTOR")]
    continue_button: Option<String>,
    /// With --use-browser: do not wait for a reCAPTCHA redirect or treat the word as an error page
    #[arg(long)]
    ignore_captcha: bool,
    /// Proxy for the browser: http://user:password@host:port
    #[arg(long, value_name = "URL")]
    proxy: Option<String>,
    /// The obscura binary to start
    #[arg(long, value_name = "PATH", env = "OBSCURA_BIN")]
    browser: Option<PathBuf>,
    /// Attach to a running browser's DevTools WebSocket instead of starting obscura
    #[arg(long, value_name = "WS_URL", env = "ELEPHANT_CDP_URL")]
    cdp_url: Option<String>,
}

#[derive(Args)]
#[command(
    after_help = "Modes:\n  --input-zip only                 seed.csv -> seed records\n  --scripts-zip <zip>              the five county scripts (ownerMapping.js ... data_extractor.js)\n  --transform-zip <zip>            a Transform v2 handler package (handler.js)\n\nScripts and handlers run on an embedded JavaScript engine with the Node modules county scripts\nuse (fs, path, vm, crypto's sha256, http.get and https.get) and cheerio. They can read and\nwrite only their working directory, and reach the network only with those two calls, not at\nall with --offline.\n\nExamples:\n  elephant-cli transform --input-zip prepared.zip --scripts-zip scripts.zip --output-zip transformed.zip\n  elephant-cli transform --input-zip prepared.zip --transform-zip handler.zip --output-zip transformed.zip"
)]
struct Transform {
    /// What `prepare` wrote for one parcel (or a ZIP holding seed.csv)
    #[arg(long, value_name = "PATH")]
    input_zip: PathBuf,
    /// ZIP to write, holding data/*.json
    #[arg(long, value_name = "PATH", default_value = "transformed-data.zip")]
    output_zip: PathBuf,
    /// ZIP of county scripts
    #[arg(long, value_name = "PATH")]
    scripts_zip: Option<PathBuf>,
    /// Transform v2 handler package
    #[arg(long, value_name = "PATH")]
    transform_zip: Option<PathBuf>,
    /// Accepted for compatibility: `2` with --transform-zip
    #[arg(long, value_name = "VERSION")]
    transform_version: Option<String>,
    /// Label of the data group a handler package builds
    #[arg(long, value_name = "LABEL")]
    data_group: Option<String>,
    /// Embed each source capture as a source_document entity (gzip+base64 when > 4 KiB)
    /// and auto-link source_http_request_has_source_document (--transform-zip or --scripts-zip)
    #[arg(long)]
    embed_captures: bool,
}

#[derive(Args)]
#[command(
    after_help = "Runs a Transform v2 handler in a strict QuickJS sandbox (no network, no filesystem, hard memory and time ceilings), validates against the lexicon, hashes in packed layout, self-validates the CAR, and writes property.car, hashed.zip and hash-results.csv into --output-dir only on complete success.\n\nWith --data-group Mortgage, an input with neither parcel.json nor address.json is a Seedless Mortgage group: no Seed is staged, input.address and input.parcel are null, and the group is keyed by its own root CID (group_cid in --json).\n\nExample:\n  elephant-cli package --input-zip prepared.zip --handler handler.js --data-group County --output-dir ./out --json"
)]
struct Package {
    /// Prepared input ZIP (parcel.json, address.json, captures.json, captures/*)
    #[arg(long, value_name = "PATH", conflicts_with = "input_dir", required_unless_present = "input_dir")]
    input_zip: Option<PathBuf>,
    /// Prepared input directory (parcel.json, address.json, captures.json, captures/*)
    #[arg(long, value_name = "PATH", conflicts_with = "input_zip", required_unless_present = "input_zip")]
    input_dir: Option<PathBuf>,
    /// Path to the Transform v2 handler.js file
    #[arg(long, value_name = "PATH")]
    handler: PathBuf,
    /// Label of the data group the handler builds (for example, County)
    #[arg(long, value_name = "LABEL")]
    data_group: String,
    /// Directory receiving property.car, hashed.zip, and hash-results.csv on success
    #[arg(long, value_name = "DIR")]
    output_dir: PathBuf,
    /// Hard JavaScript execution time ceiling in milliseconds (1..=600000)
    #[arg(long, value_name = "MS", default_value_t = package::DEFAULT_TIMEOUT_MS, value_parser = clap::value_parser!(u64).range(1..=600_000))]
    timeout_ms: u64,
    /// Most files the handler may write (1..=1000000); the 16 MiB output size cap still applies
    #[arg(long, value_name = "N", env = "ELEPHANT_MAX_OUTPUT_FILES", default_value_t = package::DEFAULT_MAX_OUTPUT_FILES as u64, value_parser = clap::value_parser!(u64).range(1..=package::MAX_OUTPUT_FILES_CEILING as u64))]
    max_output_files: u64,
    /// When the input has no address.json, build the Seed from its property.json and parcel.json
    /// (property_has_parcel, the lexicon's Seed without an address) instead of failing. Inputs with an
    /// address.json are unaffected
    #[arg(long)]
    property_seed: bool,
    /// Reuse the original Seed request and first capture, creating FILE after validation if absent.
    /// Use the same file for every group and refresh of this property. Requires a sourced Seed schema
    #[arg(long, value_name = "FILE")]
    seed_evidence: Option<PathBuf>,
    /// Embed each capture from captures.json as a source_document entity (gzip+base64 when > 4 KiB)
    /// and auto-link source_http_request_has_source_document. Automatic when the schema requires it
    #[arg(long)]
    embed_captures: bool,
    /// Record what the handler read with `map` (source-unit path to field) in the work ledger of the capture's
    /// source_document: one `work` per document, linked from every entity mapped (<class>_has_work) and to the
    /// document (work_has_source_document). Needs --embed-captures. Without it, `map` only returns the value
    #[arg(long)]
    record_work: bool,
}

#[derive(Args)]
#[command(
    after_help = "Environment: IPFS_API, IPFS_API_TOKEN, ELEPHANT_CAR_GATEWAY, or FILEBASE_ACCESS_KEY + FILEBASE_SECRET_KEY + FILEBASE_BUCKET.\n\nExamples:\n  elephant-cli upload county.car --output-json upload.json\n  elephant-cli upload ./tables --api https://rpc.filebase.io\n  elephant-cli --json upload county.car | jq -r .gatewayUrl"
)]
struct Upload {
    /// A county CAR (`.car`) or a tables directory written by `export-tables`
    input: PathBuf,
    /// Kubo RPC API of the node [default: http://127.0.0.1:5001]
    #[arg(long, value_name = "URL")]
    api: Option<String>,
    /// Bearer token for the API
    #[arg(long, value_name = "BEARER")]
    token: Option<String>,
    /// Gateway to read the upload back from [default: the node's, or Filebase's for its API]
    #[arg(long, value_name = "URL")]
    gateway: Option<String>,
    /// Seconds to wait for the gateway to serve what was uploaded
    #[arg(long, value_name = "SECONDS", default_value = "300")]
    timeout: String,
    /// Also write the summary (the same document --json prints) to this file
    #[arg(long, value_name = "PATH")]
    output_json: Option<PathBuf>,
    /// Split CAR uploads larger than this byte count (for example, 2g) into chunk CARs
    /// (pin-roots=false, retried on transient failures) before pinning the single root CAR
    #[arg(long, value_name = "BYTES")]
    chunk_bytes: Option<String>,
}

#[derive(Args)]
#[command(
    after_help = "Examples:\n  elephant-cli export-tables county.car --output ./tables --output-json tables.json \\\n    --atlas-page ./atlas/counties/IL/rock-island.json --county rock-island --state IL --fips 17161\n  elephant-cli --json export-tables county.car --output ./tables | jq -r .root"
)]
struct ExportTables {
    /// A county CAR written by `hash --output-car`
    input: PathBuf,
    /// Directory that receives <table>/part-NNNNN.parquet files and tables.car
    #[arg(long, value_name = "DIR")]
    output: PathBuf,
    /// Largest part file, as a byte count with an optional k, m or g
    #[arg(long, value_name = "BYTES", default_value = "1g")]
    part_size: String,
    /// Also write the summary (the same document --json prints) to this file
    #[arg(long, value_name = "PATH")]
    output_json: Option<PathBuf>,
    /// Create or update the Atlas county page with this archive's root, schema and tables root
    #[arg(long, value_name = "PATH")]
    atlas_page: Option<PathBuf>,
    /// County key for a new Atlas page
    #[arg(long, value_name = "KEY")]
    county: Option<String>,
    /// Two-letter state code for a new Atlas page
    #[arg(long, value_name = "ST")]
    state: Option<String>,
    /// Five-digit county FIPS code for a new Atlas page
    #[arg(long, value_name = "CODE")]
    fips: Option<String>,
    /// Decode gzip+base64 individual source_document rows to UTF-8 (identity) in Parquet for
    /// better cross-row ZSTD compression and direct SQL querying. PDF rows stay gzip+base64; their
    /// bytes are written to source_documents/<property_cid>/<name>.pdf, parts joined into one file
    #[arg(long)]
    decode_source_documents: bool,
}

#[derive(Args)]
#[command(
    after_help = "A data group is written packed, as one block {entities, label, relationships}: each relationship holds the CIDs of its\ntwo entities as strings, and entities holds them by CID. The Seed data group, a data group whose relationships or\nentities hold other links, and one over 1,048,576 bytes stay linked. --linked writes every data group as one block\nper file, with the CIDs elephant-cli gave before packing. validate and export-tables read both layouts.\n\nExamples:\n  elephant-cli hash ./county-outputs --output-zip ./hashed --output-csv hash.csv --output-car county.car\n  elephant-cli hash ./county-outputs --linked --output-zip ./hashed --output-csv hash.csv --output-car county.car\n  elephant-cli --json hash ./property-dir | jq -r .property_cid"
)]
struct Hash {
    /// A property directory or ZIP, or a directory of properties
    input: PathBuf,
    /// Hashed ZIP to write; for a directory of properties, a directory that receives one ZIP each
    #[arg(short = 'o', long, value_name = "PATH", default_value = "hashed-data.zip")]
    output_zip: PathBuf,
    /// CSV listing each data group's CID
    #[arg(short = 'c', long, value_name = "PATH", default_value = "hash-results.csv")]
    output_csv: PathBuf,
    /// County CAR to write: every JSON block, shard blocks and the county index as root
    #[arg(long, value_name = "PATH")]
    output_car: Option<PathBuf>,
    /// Write one block per file, as elephant-cli before packing did, instead of one packed block per data group
    #[arg(long)]
    linked: bool,
}

#[derive(Args)]
#[command(
    after_help = "Examples:\n  elephant-cli validate ./property-dir\n  elephant-cli validate ./county-outputs --output-csv errors.csv\n  elephant-cli validate county.car --output-csv errors.csv\n  elephant-cli --json validate county.car | jq .errors\n  elephant-cli validate county.car --output-csv - > findings.csv"
)]
struct Validate {
    /// A property directory or ZIP, a directory of properties, or a county CAR (`.car`)
    input: PathBuf,
    /// CSV file for the findings, one row each; `-` writes them to stdout
    #[arg(short, long, value_name = "PATH", default_value = "submit_errors.csv")]
    output_csv: PathBuf,
    /// Maximum distinct archive_ipfs_url values allowed across a county CAR (0 disables)
    #[arg(long, value_name = "N", default_value_t = county::DEFAULT_MAX_ARCHIVE_URIS)]
    max_archive_uris: u64,
}

#[derive(Args)]
#[command(
    after_help = "A source unit is one value a page holds: a non-blank text node or a content attribute (href, src, value,\nalt, title; not a hidden input's value) of HTML, a scalar of JSON other than null and \"\". Its path is absolute\nand indexed: /html[1]/body[1]/table[1]/tbody[1]/tr[2]/td[1]/text()[1], /html[1]/body[1]/a[1]/@href, $.owners[0].name.\nThe same page always gives the same paths. County scripts get the same code as require('units').\n\nExamples:\n  elephant-cli units page.html\n  elephant-cli units page.html --selectors county-selectors.json\n  elephant-cli --json units record.json --selectors county-selectors.json | jq '.paths[] | select(.kept) | .path'"
)]
struct Units {
    /// One captured page: HTML, or JSON (told apart by a leading `{` or `[`)
    page: PathBuf,
    /// A selector set written by learn-selectors; its parts are marked stripped
    #[arg(long, value_name = "PATH")]
    selectors: Option<PathBuf>,
}

#[derive(Args)]
#[command(
    after_help = "A part is a unit path with its value. It is learned when it appears identically on at least the threshold\nshare of the samples: 0.9 for HTML by default, and for JSON always 1 (every sample), because a value most\nrecords share, such as homestead: false, is still data. A page strips a part only when it has that path with\nthat value, so a different value at a learned path is kept.\n\nExamples:\n  elephant-cli learn-selectors ./samples --output-json county-selectors.json\n  elephant-cli learn-selectors a.html b.html c.html --threshold 0.95 --output-json county-selectors.json"
)]
struct LearnSelectors {
    /// Sample pages of one county, all HTML or all JSON: files, or directories whose .html, .htm and .json files are read
    #[arg(required = true)]
    samples: Vec<PathBuf>,
    /// Share of the samples a part must appear on, in (0, 1]; HTML only (default 0.9)
    #[arg(long, value_name = "SHARE")]
    threshold: Option<f64>,
    /// Selector set to write, for `units --selectors`
    #[arg(long, value_name = "PATH")]
    output_json: PathBuf,
}

/// What a command produced: the JSON document, the text report, and whether the input passed.
struct Done {
    json: Value,
    text: String,
    passed: bool,
}

/// Run `work` on every item, on `threads` threads; the results keep the order of the items.
pub fn spread<T: Sync, R: Send>(items: &[T], threads: usize, work: impl Fn(&T) -> R + Sync) -> Vec<R> {
    let work = &work;
    std::thread::scope(|scope| {
        let workers: Vec<_> = items
            .chunks(items.len().div_ceil(threads).max(1))
            .map(|chunk| scope.spawn(move || chunk.iter().map(work).collect::<Vec<_>>()))
            .collect();
        workers.into_iter().flat_map(|worker| worker.join().expect("worker thread")).collect()
    })
}

/// One thread per core.
fn threads() -> usize {
    std::thread::available_parallelism().map_or(1, usize::from)
}

/// The names of properties that failed, shortened for a terminal.
fn listed(names: &[String]) -> String {
    match names.len() {
        0..=20 => names.join(", "),
        more => format!("{}, and {} more", names[..20].join(", "), more - 20),
    }
}

fn validate(args: &Validate, cli: &Cli) -> Result<Done, Fail> {
    if cli.json && args.output_csv == Path::new("-") {
        return Err("--json and --output-csv - both write to stdout; name a file for the findings, or leave out --json".into());
    }
    if !args.input.exists() {
        return Err(format!("{} is not a readable file", args.input.display()).into());
    }
    if args.input.to_string_lossy().to_lowercase().ends_with(".car") {
        return county(args, cli);
    }
    let shared = validate::Shared::new(schemas::Schemas::new(cli.schema_cache.clone(), cli.offline));
    let children = property::children(&args.input);
    if children.is_empty() {
        let opened = property::Property::open(&args.input)?;
        let checked = validate::property(&opened, &shared)?;
        let mut report = report::Report::create(&args.output_csv)?;
        for row in &checked.rows {
            report.write(row)?;
        }
        report.finish()?;
        let count = checked.rows.len();
        let mut text = String::from("Validation report\n");
        text += &format!("  Data groups validated:  {}\n", checked.groups);
        text += &format!("  Errors:                 {count}\n");
        text += &match count {
            0 => "All data groups passed validation\n".to_string(),
            _ => format!("{count} errors found. Check {} for details.\n", args.output_csv.display()),
        };
        return Ok(Done {
            json: json!({
                "command": "validate",
                "input": args.input,
                "kind": "property",
                "valid": count == 0,
                "data_groups": checked.groups,
                "error_count": count,
                "output_csv": args.output_csv,
            }),
            text,
            passed: count == 0,
        });
    }
    let names = property::stems(&children, &args.input)?;
    let results = validate::batch(&children, &shared, threads());
    let mut report = report::Report::create(&args.output_csv)?;
    let mut failed = Vec::new();
    let mut groups = 0;
    for (name, result) in names.iter().zip(results) {
        let rows = match result {
            Ok(checked) => {
                groups += checked.groups;
                checked.rows
            }
            // A property that could not be checked gets a row of its own, so the CSV explains every failure.
            Err(reason) => {
                vec![report::Row { property: name.clone(), path: "root".to_string(), message: reason, ..report::Row::default() }]
            }
        };
        if !rows.is_empty() {
            failed.push(name.clone());
        }
        for row in &rows {
            report.write(row)?;
        }
    }
    report.finish()?;
    let mut text =
        format!("Properties processed: {}, succeeded: {}, failed: {}\n", names.len(), names.len() - failed.len(), failed.len());
    if !failed.is_empty() {
        eprintln!("{} of {} properties failed: {}", failed.len(), names.len(), listed(&failed));
        text += &format!("{} errors found. Check {} for details.\n", report.rows, args.output_csv.display());
    }
    Ok(Done {
        json: json!({
            "command": "validate",
            "input": args.input,
            "kind": "batch",
            "valid": failed.is_empty(),
            "properties": names.len(),
            "succeeded": names.len() - failed.len(),
            "failed": failed,
            "data_groups": groups,
            "error_count": report.rows,
            "output_csv": args.output_csv,
        }),
        text,
        passed: failed.is_empty(),
    })
}

fn county(args: &Validate, cli: &Cli) -> Result<Done, Fail> {
    if !args.input.is_file() {
        return Err(format!("{} is not a readable file", args.input.display()).into());
    }
    let mut schemas = schemas::Schemas::new(cli.schema_cache.clone(), cli.offline);
    let mut report = report::Report::create(&args.output_csv)?;
    let summary = county::validate(&args.input, &mut schemas, &mut report, threads(), args.max_archive_uris)?;
    report.finish()?;
    let failed: u64 = summary.errors.iter().sum();
    let errors: serde_json::Map<String, Value> =
        county::CHECKS.iter().zip(summary.errors).map(|(check, count)| (check.to_string(), json!(count))).collect();
    let mut text = String::from("CAR validation report\n");
    text += &format!("  Blocks:                 {}\n", summary.blocks);
    text += &format!("  Properties:             {}\n", summary.properties);
    text += &format!("  Data groups validated:  {}\n", summary.groups);
    for (check, count) in county::CHECKS.iter().zip(summary.errors) {
        text += &format!("  {:<24}{count}\n", format!("{check} errors:"));
    }
    if summary.lookups > 0 {
        text += &format!(
            "  {} blocks are not stored next to the shard that links to them; the whole file was indexed to look them up by CID, which is slower and takes more memory\n",
            summary.lookups
        );
    }
    text += &match failed {
        0 => "CAR passed every check\n".to_string(),
        _ => format!("{failed} errors found. Check {} for details.\n", args.output_csv.display()),
    };
    Ok(Done {
        json: json!({
            "command": "validate",
            "input": args.input,
            "kind": "county-car",
            "valid": failed == 0,
            "blocks": summary.blocks,
            "properties": summary.properties,
            "data_groups": summary.groups,
            "lookups": summary.lookups,
            "errors": errors,
            "error_count": failed,
            "output_csv": args.output_csv,
        }),
        text,
        passed: failed == 0,
    })
}

fn hash(args: &Hash, cli: &Cli) -> Result<Done, Fail> {
    if !args.input.exists() {
        return Err(format!("{} is not a readable file", args.input.display()).into());
    }
    let shared = validate::Shared::new(schemas::Schemas::new(cli.schema_cache.clone(), cli.offline));
    let outcome =
        hash::run(&args.input, &args.output_zip, &args.output_csv, args.output_car.as_deref(), &shared, threads(), !args.linked)?;
    for error in &outcome.errors {
        eprintln!("error: {error}");
    }
    let batch = outcome.batch;
    let mut text = String::new();
    if let Some(cid) = &outcome.cid {
        text += "Hash report\n";
        match outcome.seeded {
            true => text += &format!("  Property CID:        {cid}\n"),
            false => text += &format!("  Group CID:           {cid}\n"),
        }
        text += &format!("  Data groups hashed:  {}\n", outcome.groups);
        if !args.linked {
            text += &format!("  Data groups packed:  {}\n", outcome.packed);
        }
        text += &format!("  Output ZIP:          {}\n", args.output_zip.display());
        text += &format!("  Output CSV:          {}\n", args.output_csv.display());
    }
    if let (Some((blocks, root)), Some(path)) = (&outcome.car, &args.output_car) {
        text += &format!("CAR written: {} ({blocks} blocks, root {root})\n", path.display());
    }
    if batch {
        text += &format!(
            "Properties processed: {}, succeeded: {}, failed: {}\n",
            outcome.properties,
            outcome.properties - outcome.failed.len(),
            outcome.failed.len()
        );
    }
    if !outcome.failed.is_empty() {
        eprintln!("{} of {} properties failed: {}", outcome.failed.len(), outcome.properties, listed(&outcome.failed));
    }
    if outcome.left > 0 {
        let rest = match outcome.left - outcome.first.len() {
            0 => String::new(),
            more => format!(", and {more} more"),
        };
        let first = outcome.first.join(", ");
        eprintln!("warning: {} data groups could not be packed and stay linked: {first}{rest}", outcome.left);
    }
    Ok(Done {
        json: json!({
            "command": "hash",
            "input": args.input,
            "kind": if batch { "batch" } else { "property" },
            "ok": outcome.failed.is_empty(),
            "properties": outcome.properties,
            "succeeded": outcome.properties - outcome.failed.len(),
            "failed": outcome.failed,
            "errors": outcome.errors,
            "data_groups": outcome.groups,
            "packed": outcome.packed,
            "not_packed": outcome.left,
            "not_packed_first": outcome.first,
            "property_cid": outcome.cid.as_ref().filter(|_| outcome.seeded),
            "group_cid": outcome.cid.as_ref().filter(|_| !outcome.seeded),
            "output_zip": args.output_zip,
            "output_csv": args.output_csv,
            "car": outcome.car.as_ref().map(|(blocks, root)| json!({ "path": args.output_car, "blocks": blocks, "root": root })),
        }),
        text,
        passed: outcome.failed.is_empty(),
    })
}

/// `300`, `64m`, `1g`: a positive byte count.
fn size(text: &str) -> Option<u64> {
    let lower = text.to_lowercase();
    let (digits, unit) = match lower.strip_suffix(['k', 'm', 'g']) {
        Some(digits) => (digits, 1u64 << (10 * (1 + "kmg".find(&lower[digits.len()..])? as u32))),
        None => (lower.as_str(), 1),
    };
    let count: u64 = digits.parse().ok().filter(|_| digits.bytes().all(|byte| byte.is_ascii_digit()))?;
    count.checked_mul(unit).filter(|bytes| *bytes > 0)
}

fn export_tables(args: &ExportTables, cli: &Cli) -> Result<Done, Fail> {
    let Some(cap) = size(&args.part_size) else {
        return Err(format!("--part-size must be a positive byte count such as 1g, got {}", args.part_size).into());
    };
    if !args.input.is_file() {
        return Err(format!("{} is not a readable file", args.input.display()).into());
    }
    let mut schemas = schemas::Schemas::new(cli.schema_cache.clone(), cli.offline);
    let atlas = args.atlas_page.as_ref().map(|page| tables::Atlas {
        page: page.clone(),
        county: args.county.clone(),
        state: args.state.clone(),
        fips: args.fips.clone(),
    });
    let exported = tables::export(&args.input, &args.output, cap, atlas.as_ref(), args.decode_source_documents, &mut schemas)
        .map_err(|error| format!("Failed to export tables: {error}"))?;
    let whole = |path: &Path| std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
    let listed: serde_json::Map<String, Value> =
        exported.tables.iter().map(|(name, rows, parts)| (name.clone(), json!({ "rows": rows, "parts": parts }))).collect();
    let parts: usize = exported.tables.iter().map(|table| table.2).sum();
    let mut summary = json!({
        "output": whole(&args.output),
        "car": whole(&args.output).join("tables.car"),
        "root": exported.root,
        "countyRoot": exported.county_root,
        "partSizeBytes": cap,
        "codec": "zstd",
        "tables": listed,
        "parts": parts,
        "exportedAt": report::now(),
    });
    let mut text = format!(
        "Tables written: {} ({} tables, {parts} parts, root {})\n",
        args.output.display(),
        exported.tables.len(),
        exported.root
    );
    if exported.sources > 0 {
        summary["sourceFiles"] = json!(exported.sources);
        let noun = if exported.sources == 1 { "file" } else { "files" };
        let dir = args.output.join("source_documents");
        text += &format!("Source files written: {} ({} {noun})\n", dir.display(), exported.sources);
    }
    if let (Some(page), Some(group)) = (&args.atlas_page, &exported.group) {
        summary["atlas"] = json!({ "page": whole(page), "group": group });
        text += &format!("Atlas page written: {} group {group}\n", page.display());
    }
    if let Some(path) = &args.output_json {
        std::fs::write(path, serde_json::to_string_pretty(&summary)?)
            .map_err(|error| format!("cannot write {}: {error}", path.display()))?;
    }
    Ok(Done { json: document("export-tables", &args.input, &summary), text, passed: true })
}

/// The `--json` document of a command whose `--output-json` record keeps the names 1.x gave it:
/// the same values under snake_case names, as the other commands print theirs.
fn document(command: &str, input: &Path, record: &Value) -> Value {
    let mut out = serde_json::Map::new();
    out.insert("command".to_string(), json!(command));
    out.insert("input".to_string(), json!(input));
    for (name, value) in record.as_object().into_iter().flatten() {
        let snake = name.chars().fold(String::new(), |mut snake, letter| {
            if letter.is_ascii_uppercase() {
                snake.push('_');
            }
            snake.push(letter.to_ascii_lowercase());
            snake
        });
        out.insert(snake, value.clone());
    }
    Value::Object(out)
}

fn upload(args: &Upload) -> Result<Done, Fail> {
    let target = upload::Target::new(args.api.as_deref(), args.token.as_deref(), args.gateway.as_deref(), &args.timeout)?;
    let chunk_bytes = match &args.chunk_bytes {
        Some(text) => {
            Some(size(text).ok_or_else(|| format!("--chunk-bytes must be a positive byte count such as 2g, got {text}"))?)
        }
        None => None,
    };
    let archive = args.input.to_string_lossy().to_lowercase().ends_with(".car");
    let summary = match (archive, args.input.join("tables.car").is_file()) {
        (true, _) => {
            let sent = upload::car(&args.input, &target, chunk_bytes)?;
            let mut doc = json!({
                "api": target.api,
                "root": sent.root.to_string(),
                "blocks": sent.blocks,
                "gatewayUrl": sent.gateway_url,
                "uploadedAt": sent.uploaded_at,
            });
            if sent.chunks > 1 {
                doc["chunks"] = json!(sent.chunks);
            }
            doc
        }
        (false, true) => {
            if chunk_bytes.is_some() {
                return Err("--chunk-bytes applies to .car uploads only, not tables directories".into());
            }
            let sent = upload::tables(&args.input, &target)?;
            json!({
                "api": target.api,
                "root": sent.imported.root.to_string(),
                "countyRoot": sent.county_root,
                "parts": sent.parts,
                "gatewayUrl": sent.imported.gateway_url,
                "uploadedAt": sent.imported.uploaded_at,
            })
        }
        _ => {
            return Err(format!(
                "{} is neither a .car file nor a tables directory written by export-tables",
                args.input.display()
            )
            .into())
        }
    };
    if let Some(path) = &args.output_json {
        std::fs::write(path, serde_json::to_string_pretty(&summary)?)
            .map_err(|error| format!("cannot write {}: {error}", path.display()))?;
    }
    let mut text = String::from("Upload completed\n");
    for (key, value) in summary.as_object().into_iter().flatten() {
        text += &format!("  {key}: {}\n", value.as_str().map_or_else(|| value.to_string(), str::to_string));
    }
    Ok(Done { json: document("upload", &args.input, &summary), text, passed: true })
}

fn transform(args: &Transform, cli: &Cli) -> Result<Done, Fail> {
    match (args.transform_version.as_deref(), &args.transform_zip, &args.scripts_zip) {
        (Some("2"), None, _) => return Err("--transform-zip is required for transform v2".into()),
        (Some("2"), _, Some(_)) => return Err("--scripts-zip cannot be used with transform v2".into()),
        (Some(other), _, _) if other != "2" => {
            return Err(format!("--transform-version {other} is not supported; only 2 is").into())
        }
        _ => {}
    }
    if args.data_group.is_some() && args.transform_zip.is_none() {
        return Err(
            "--data-group applies to --transform-zip only: scripts and a seed build the County and Seed data groups".into()
        );
    }
    if args.embed_captures && args.transform_zip.is_none() && args.scripts_zip.is_none() {
        return Err("--embed-captures applies to --transform-zip or --scripts-zip only".into());
    }
    let mut schemas = schemas::Schemas::new(cli.schema_cache.clone(), cli.offline);
    let options = transform::Options {
        input: &args.input_zip,
        output: &args.output_zip,
        scripts: args.scripts_zip.as_deref(),
        package: args.transform_zip.as_deref(),
        group: args.data_group.as_deref(),
        embed_captures: args.embed_captures,
    };
    let done = transform::run(&options, &mut schemas).map_err(|error| format!("Transform failed: {error}"))?;
    let text = format!(
        "Transform finished ({} mode)\n  Files written:  {}\n  Output ZIP:     {}\n",
        done.mode,
        done.files.len(),
        args.output_zip.display()
    );
    Ok(Done {
        json: json!({ "command": "transform", "mode": done.mode, "input_zip": args.input_zip, "output_zip": args.output_zip, "files": done.files }),
        text,
        passed: true,
    })
}

fn prepare(args: &Prepare) -> Result<Done, Fail> {
    match (args.browser_flow_version.as_deref(), &args.browser_flow_zip) {
        (Some("2"), None) => return Err("--browser-flow-zip is required for browser flow v2".into()),
        (Some(other), _) if other != "2" => {
            return Err(format!("--browser-flow-version {other} is not supported; only 2 is").into())
        }
        _ => {}
    }
    if let Some(proxy) = args.proxy.as_deref().filter(|proxy| !proxy.contains('@') && !proxy.contains("://")) {
        return Err(format!("Invalid proxy format: {proxy}. Expected http://user:password@host:port").into());
    }
    let options = prepare::Options {
        input: args.input_zip.as_deref(),
        csv: args.input_csv.as_deref(),
        output: &args.output_zip,
        multi: args.multi_request_flow_file.as_deref(),
        flow: args.browser_flow_file.as_deref(),
        package: args.browser_flow_zip.as_deref(),
        browse: args.use_browser,
        proceed: !args.no_continue,
        button: args.continue_button.as_deref(),
        captcha: args.ignore_captcha,
        launch: browser::Launch { binary: args.browser.clone(), endpoint: args.cdp_url.clone(), proxy: args.proxy.clone() },
    };
    let done = prepare::run(&options).map_err(|error| format!("Prepare failed: {error}"))?;
    let text = format!(
        "Prepare finished ({})\n  Files written:  {}\n  Output ZIP:     {}\n",
        done.mechanism,
        done.files.len(),
        args.output_zip.display()
    );
    Ok(Done {
        json: json!({ "command": "prepare", "mechanism": done.mechanism, "output_zip": args.output_zip, "files": done.files }),
        text,
        passed: true,
    })
}

fn package_cmd(args: &Package, cli: &Cli) -> Result<Done, Fail> {
    let input = match (&args.input_zip, &args.input_dir) {
        (Some(zip), None) => package::Input::Zip(zip),
        (None, Some(dir)) => package::Input::Dir(dir),
        _ => return Err("exactly one of --input-zip or --input-dir is required".into()),
    };
    if args.record_work && !args.embed_captures {
        return Err("--record-work needs --embed-captures: each work record links to its capture's source_document".into());
    }
    let mut schemas = schemas::Schemas::new(cli.schema_cache.clone(), cli.offline);
    let options = package::Options {
        input,
        handler: &args.handler,
        data_group: &args.data_group,
        output_dir: &args.output_dir,
        timeout_ms: args.timeout_ms,
        max_output_files: args.max_output_files as usize,
        max_block_bytes: package::MAX_BLOCK_BYTES,
        json_output: cli.json,
        property_seed: args.property_seed,
        seed_evidence: args.seed_evidence.as_deref(),
        embed_captures: args.embed_captures,
        record_work: args.record_work,
    };
    package::run(&options, &mut schemas)
}

fn run(cli: &Cli) -> Result<Done, Fail> {
    match &cli.command {
        Command::Validate(args) => validate(args, cli),
        Command::Hash(args) => hash(args, cli),
        Command::ExportTables(args) => export_tables(args, cli),
        Command::Upload(args) => upload(args).map_err(|error| format!("Upload failed: {error}").into()),
        Command::Transform(args) => transform(args, cli),
        Command::Package(args) => package_cmd(args, cli),
        Command::Prepare(args) => prepare(args),
        Command::Units(args) => units_cmd(args),
        Command::LearnSelectors(args) => learn_selectors(args),
    }
}

fn units_cmd(args: &Units) -> Result<Done, Fail> {
    let page = units::page(&args.page, args.selectors.as_deref())?;
    let kept = page.units.iter().filter(|unit| unit["kept"] == json!(true)).count();
    let stripped = page.units.len() - kept;
    let mut text = format!("Units: {} ({}), kept: {kept}, stripped: {stripped}\n", page.units.len(), page.kind);
    for unit in &page.units {
        let mark = if unit["kept"] == json!(true) { "kept" } else { "stripped" };
        text += &format!("{mark}\t{}\n", unit["path"].as_str().unwrap_or_default());
    }
    Ok(Done {
        json: json!({
            "command": "units",
            "input": args.page,
            "kind": page.kind,
            "selectors": args.selectors,
            "units": page.units.len(),
            "kept": kept,
            "stripped": stripped,
            "paths": page.units,
        }),
        text,
        passed: true,
    })
}

fn learn_selectors(args: &LearnSelectors) -> Result<Done, Fail> {
    let learned = units::learn(&args.samples, args.threshold, &args.output_json)?;
    let text = format!(
        "Selectors learned ({})\n  Samples:       {}\n  Threshold:     {}\n  Parts:         {}\n  Selector set:  {}\n",
        learned.kind,
        learned.samples,
        learned.threshold,
        learned.parts,
        args.output_json.display()
    );
    Ok(Done {
        json: json!({
            "command": "learn-selectors",
            "input": args.samples,
            "kind": learned.kind,
            "samples": learned.samples,
            "threshold": learned.threshold,
            "parts": learned.parts,
            "output_json": args.output_json,
        }),
        text,
        passed: true,
    })
}

/// Whether stdout already carries the findings CSV, so the report must not go there too.
fn piped(cli: &Cli) -> bool {
    match &cli.command {
        Command::Validate(args) => args.output_csv == Path::new("-"),
        Command::Hash(_)
        | Command::ExportTables(_)
        | Command::Upload(_)
        | Command::Transform(_)
        | Command::Package(_)
        | Command::Prepare(_)
        | Command::Units(_)
        | Command::LearnSelectors(_) => false,
    }
}

/// `--offline` or `--schema-cache` given on the command line to a command they cannot apply to.
fn stray(cli: &Cli, matches: &ArgMatches) -> Option<String> {
    let name = match &cli.command {
        Command::Prepare(_) => "prepare",
        Command::Upload(_) => "upload",
        Command::Validate(_)
        | Command::Hash(_)
        | Command::ExportTables(_)
        | Command::Transform(_)
        | Command::Package(_)
        | Command::Units(_)
        | Command::LearnSelectors(_) => return None,
    };
    let typed = |matches: &ArgMatches, id: &str| matches.value_source(id) == Some(ValueSource::CommandLine);
    let given = |id: &str| typed(matches, id) || matches.subcommand().is_some_and(|(_, inner)| typed(inner, id));
    let option = ["offline", "schema_cache"].into_iter().find(|id| given(id))?;
    Some(format!(
        "--{} does not apply to {name}: it reads no lexicon schemas, and it needs the network",
        option.replace('_', "-")
    ))
}

/// Write to stdout. A reader that has gone away (`... | head`) is not a failure.
fn say(text: &str) {
    let _ = std::io::stdout().write_all(text.as_bytes());
}

fn main() -> ExitCode {
    let json_flag = std::env::args_os().any(|arg| arg == "--json");
    let matches = match Cli::command().try_get_matches() {
        Ok(matches) => matches,
        Err(error) => {
            if json_flag && error.exit_code() != 0 {
                let message = error.render().to_string();
                eprint!("{message}");
                let raw = message.lines().next().unwrap_or("invalid arguments").trim_start_matches("error: ");
                say(&format!("{}\n", json!({ "error": package::sanitize_error(raw) })));
                return ExitCode::from(2);
            }
            error.exit();
        }
    };
    let cli = Cli::from_arg_matches(&matches).unwrap_or_else(|error| error.exit());
    match stray(&cli, &matches).map_or_else(|| run(&cli), |reason| Err(reason.into())) {
        Ok(done) => {
            match (piped(&cli), cli.json) {
                (true, _) => eprint!("{}", done.text),
                (false, true) => say(&format!("{}\n", done.json)),
                (false, false) => say(&done.text),
            }
            ExitCode::from(u8::from(!done.passed))
        }
        Err(error) => {
            eprintln!("error: {error}");
            if cli.json {
                say(&format!("{}\n", json!({ "error": error.to_string() })));
            }
            ExitCode::from(2)
        }
    }
}
