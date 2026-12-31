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

mod acquire;
mod answer;
mod archive;
mod assemble;
mod attached;
mod batch;
mod browser;
mod camoucat;
mod canonical;
mod capture;
mod car;
mod cids;
mod compressed;
mod county;
mod fetched;
mod frames;
mod hash;
mod incremental;
mod js;
mod ledger;
mod lexicon;
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
mod ocr;
mod pace;
mod packages;
mod packed;
mod prepare;
mod property;
mod report;
mod s3;
mod schemas;
mod serve;
mod signal;
mod space;
mod split;
mod tables;
mod transform;
mod units;
mod unixfs;
mod update;
mod upload;
mod validate;

use clap::parser::ValueSource;
use clap::{ArgMatches, Args, CommandFactory, FromArgMatches, Parser, Subcommand};
use elephant_cli::diag;
use elephant_cli::manifest::Preference;
use serde_json::{json, Value};
use std::cell::RefCell;
use std::io::Write;
use std::num::NonZeroU64;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Mutex;

pub use elephant_cli::{scripts, Fail};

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
    /// Shared Lexicon manifest and schemas [default: ~/.elephant-cli/schema-cache]
    /// ELEPHANT_SCHEMA_REFRESH_MINUTES sets minutes between online checks (default 15, 0 checks every run).
    /// On transient errors, warn and reuse a copy verified within 24 hours, retrying after one minute.
    #[arg(long, global = true, verbatim_doc_comment, value_name = "DIR", env = "ELEPHANT_SCHEMA_CACHE_DIR")]
    schema_cache: Option<PathBuf>,
    /// Read only cached schemas and county configurations regardless of age, and keep transform handlers off the network
    #[arg(long, global = true, env = "ELEPHANT_OFFLINE", value_parser = clap::builder::BoolishValueParser::new())]
    offline: bool,
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Plan a county manifest, list records by date, fetch source content, or assemble multi-source/bulk datasets offline
    Prepare(Prepare),
    /// Build lexicon data-group files from prepared captures and a handler ZIP, or from seed.csv
    Transform(Transform),
    /// Check data groups or a county CAR against the lexicon
    Validate(Validate),
    /// Give data groups their CIDs and pack them into hashed ZIPs, a CSV and a county CAR
    Hash(Hash),
    /// Turn a county CAR into Parquet tables and, optionally, its Atlas page entry
    ExportTables(ExportTables),
    /// Send a county CAR or a tables directory to an IPFS node and verify it arrived
    Upload(Upload),
    /// List the source units of one county page (XPath for HTML, JSONPath for JSON), kept or stripped by a selector set
    Units(Units),
    /// Learn a county's selector set: the parts that appear identically on its sample pages
    LearnSelectors(LearnSelectors),
    /// Update this executable to the latest stable v2 release from GitHub
    Update(Update),
    /// Run a long-lived NDJSON multiplexed worker for prepare fetch, transform, and validate
    Serve(Serve),
}

#[derive(Args)]
#[command(
    args_conflicts_with_subcommands = true,
    after_help = "Use prepare --plan --state <STATE> --county <COUNTY> --data-group <LABEL> [--data-group <LABEL>...] to resolve\na county manifest v1 into the minimal dependency graph for the requested data groups (including selected\npublication_identities and publication_priority when declared) without running handlers.\n\nUse prepare assemble --state <STATE> --county <COUNTY> --dataset <ID> --inputs <JSON> --output <DIR> [--offline] [--json]\nto run a county manifest v1 dataset assembler strictly offline and write one deterministic prepared ZIP per record plus index.jsonl.\nOnly datasets with an explicit `assemble` handler use this command; single-source passthrough datasets bypass it.\n\nUse prepare list or prepare fetch with a workflow ZIP or manifest source. Both run once with HTTP access.\nFetch accepts one JSON record or a request ZIP. Parcel and address records are optional.\nPass --source-proxy socks5://127.0.0.1:<port> on manifest sources without browser attachment to route acquisition HTTP(S) traffic through a local SOCKS5 proxy.\nWhen a workflow fails right after the site answered with an HTTP error, the --json report holds that status in http_status.\nPass --cdp-url or --bidi-url for navigation, forms, downloads and PNG screenshots.\nWebSocket frame observation requires --cdp-url.\nRun prepare list --help, prepare fetch --help or prepare assemble --help for arguments and examples.\n\nLegacy ZIP and CSV usage\nA ZIP containing source_http_request.json is enough. Without a complete pair of parcel and address records,\nprepare saves the request in source_http_request.json and lists the response as 'capture' in captures.json.\nThe filename defaults to capture.html or capture.json.\nSupply identifiers as strings. A flow template that uses request_identifier requires one.\n\nThe first matching mechanism answers the request\n  --multi-request-flow-file     several HTTP requests into one JSON file\n  (county Orange)               the Orange County, FL appraiser API\n  otherwise                     one HTTP request\n\nExamples:\n  elephant-cli prepare --plan --state AZ --county Pinal --data-group County --data-group Tax --json\n  elephant-cli prepare assemble --state CA --county \"San Diego\" --dataset permits_merged --inputs inputs.json --output ./assembled --offline --json\n  elephant-cli prepare request.zip --output-zip prepared.zip\n  elephant-cli prepare --input-csv parcels.csv --multi-request-flow-file flow.json --output-zip prepared.zip"
)]
struct Prepare {
    #[command(subcommand)]
    operation: Option<Box<acquire::Operation>>,
    /// Resolve a county manifest v1 into the minimal dependency graph for the requested data groups
    #[arg(
        long,
        requires_all = ["state", "county", "data_group"],
        conflicts_with_all = [
            "input_zip",
            "output_zip",
            "input_csv",
            "multi_request_flow_file"
        ]
    )]
    plan: bool,
    /// State of the county manifest to plan (such as AZ), with --plan
    #[arg(long, value_name = "STATE", requires = "plan")]
    state: Option<String>,
    /// County of the county manifest to plan (such as Pinal or "san diego"), with --plan
    #[arg(long, value_name = "COUNTY", requires = "plan")]
    county: Option<String>,
    /// Publication data group to plan (repeatable, such as County or "Sales History"), with --plan
    #[arg(long, value_name = "LABEL", requires = "plan")]
    data_group: Vec<String>,
    /// ZIP with source_http_request.json or a request embedded in a parcel or address record
    input_zip: Option<PathBuf>,
    /// ZIP to write with the input files and fetched content
    #[arg(long, value_name = "PATH")]
    output_zip: Option<PathBuf>,
    /// A CSV with a request_identifier column, one output file per row (with --multi-request-flow-file)
    #[arg(long, value_name = "PATH")]
    input_csv: Option<PathBuf>,
    /// A multi-request flow: several HTTP requests answered into one JSON file
    #[arg(long, value_name = "PATH")]
    multi_request_flow_file: Option<PathBuf>,
}

#[derive(Args, Clone)]
#[command(
    after_help = "Modes:\n  --input-zip only                 seed.csv -> seed records\n  --transform-zip <zip>            a Transform v2 handler package (handler.js)\n  --state --county --transform     a county manifest v1 transform handler\n  --state --county --data-group --source   a legacy 4-flag county script\n\nA handler reads captures.json. Missing address.json and parcel.json each give null for the corresponding\ninput field. Any data group can be hashed on its own.\nIndividual sources must link to tar.gz archives, including those written directly by a handler.\n\nIn-memory validation (--validate):\n  Validates staged data groups against the lexicon in memory before writing --output-zip, without writing a CSV.\n  When validation passes (exit 0), --output-zip is written and --json includes validation {valid, data_groups, error_count, errors}.\n  When validation fails (exit 1), --output-zip is not written (existing output is preserved) and --json omits output_zip and files\n  while returning structured validation errors. Missing data-group roots or `.car` destinations fail with exit 2; unavailable schemas or linked blocks fail with exit 2 (error_kind: dependency_unavailable).\n  Explicit manifest outcomes (skip/reject/block/retry) bypass validation.\n\nManifest transform outcomes (--state --county --transform only):\n  Handlers receive skip(reason), reject(reason), block(reason), and retry(reason) alongside writeJson.\n  Each reason must match ^[A-Z][A-Z0-9_]{0,63}$ with no PII, secrets, or free-form diagnostics.\n  An explicit no-output decision exits 1 without writing --output-zip (existing output is preserved);\n  --json reports command, mode, input_zip, script, outcome (skipped|rejected|blocked|retryable), and reason.\n  Misuse, conflicting outcomes, mixed output writes, and genuine errors fail closed with exit 2.\n\nHandlers run on QuickJS with selected Node modules (fs, path, vm, crypto's sha256, http.get\nand https.get) and cheerio. File access is confined to the case-sensitive in-memory workspace (up to 65,536 entries and 1 GiB per input or handler ZIP, 1 GiB of logical file contents / 131,072 entries in memory, and 4,096-byte / 64-component paths).\nRelative paths start in the unpacked handler package.\nOnly http.get and https.get can reach the network. --offline disables both.\n\nExamples:\n  elephant-cli transform --input-zip seed.zip --output-zip seed-records.zip\n  elephant-cli transform --input-zip prepared.zip --transform-zip handler.zip --embed-captures --output-zip transformed.zip\n  elephant-cli transform --state AZ --county Pinal --transform property \\\n    --input-zip prepared.zip --embed-captures --offline --validate --output-zip county.zip\n  elephant-cli transform --state FL --county Osceola --data-group County --source search.property-appraiser.org \\\n    --input-zip prepared.zip --embed-captures --output-zip county.zip\n\nWith --state, --county and --transform <ID>, states/<STATE>/<County>/transforms/<ID>/handler.js runs under the\nsingle publication data group bound to that transform in manifest.yaml (omit --data-group and --source).\nWith --state, --county, --data-group and --source, the legacy handler at\nstates/<STATE>/<County>/<Data_group>/<source>/transform runs."
)]
struct Transform {
    /// Prepared ZIP with optional address.json and parcel.json, or a ZIP holding seed.csv
    #[arg(long, value_name = "PATH")]
    input_zip: PathBuf,
    /// ZIP to write, holding data/*.json and any data/*.tar.gz source archives
    #[arg(long, value_name = "PATH", default_value = "transformed-data.zip")]
    output_zip: PathBuf,
    /// Transform v2 handler package
    #[arg(long, value_name = "PATH", conflicts_with_all = ["state", "county", "transform", "source"])]
    transform_zip: Option<PathBuf>,
    /// Run the cli-configurations handler for this state (such as AZ or FL), with --county and either --transform (manifest) or --data-group and --source (legacy)
    #[arg(long, value_name = "STATE", requires = "county")]
    state: Option<String>,
    /// County of the cli-configurations handler (such as Pinal or Osceola), with --state
    #[arg(long, value_name = "COUNTY", requires = "state")]
    county: Option<String>,
    /// Manifest transform ID (such as property or permits_services1), with --state and --county; uses its single manifest publication label
    #[arg(long, value_name = "ID", requires = "state", conflicts_with_all = ["source", "data_group"])]
    transform: Option<String>,
    /// Legacy source host (such as search.property-appraiser.org), with --state, --county and --data-group
    #[arg(long, value_name = "HOST", requires_all = ["state", "data_group"])]
    source: Option<String>,
    /// Accepted for compatibility: `2` with --transform-zip
    #[arg(long, value_name = "VERSION", conflicts_with_all = ["state", "county", "transform", "source"])]
    transform_version: Option<String>,
    /// Label of the data group a handler package or legacy 4-flag script builds; refused with --transform
    #[arg(long, value_name = "LABEL")]
    data_group: Option<String>,
    /// Stage one tar.gz per capture (1 byte to 255 MiB) beside its individual source_document
    /// and link it to its source request. Write one work ledger per document, linking
    /// map() reads to output fields. Direct reads record no mappings. Requires --transform-zip or --state
    #[arg(long)]
    embed_captures: bool,
    /// Validate the transformed data groups against the lexicon in memory before writing --output-zip;
    /// on validation failure, exits 1 without writing --output-zip and includes structured findings under --json
    #[arg(long)]
    validate: bool,
    /// Maximum time a transform handler may run, in milliseconds (capped at 600000)
    #[arg(long, value_name = "MS")]
    timeout_ms: Option<NonZeroU64>,
}

#[derive(Args)]
#[command(
    after_help = "Before uploading a CAR, check that individual sources are in DAG-JSON blocks and link to tar.gz archives by CID.\nRun validate first to verify the archive bytes.\n\nUpload the county CAR separately. Pass the whole tables directory to pin and verify each distinct Parquet part by CID before publishing the manifest. Retries recheck existing pins and bytes. Legacy DAG-JSON tables keep their original root.\n\nA CAR over 99 GiB goes to Filebase in parts through its S3 API, with the same FILEBASE_* keys.\n\nWith --by-year and --package, the CAR of one package is read out of the county CAR while it is sent. It takes no disk space.\nAfter hash --drop-sources, --fetch-sources first gets the sources that the county CAR lacks from the gateway.\n--read-back sends nothing and proves that a published package can be read in full.\n\nEnvironment: IPFS_API, IPFS_API_TOKEN, ELEPHANT_CAR_GATEWAY, or FILEBASE_ACCESS_KEY + FILEBASE_SECRET_KEY + FILEBASE_BUCKET.\n\nExamples:\n  elephant-cli upload county.car --output-json upload.json\n  elephant-cli upload county.car --by-year recording_date --package 2026\n  elephant-cli upload county.car --by-year recording_date --package 2026 --read-back\n  elephant-cli upload ./tables --api https://rpc.filebase.io\n  elephant-cli --json upload county.car | jq -r .gateway_url"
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
    /// Seconds to wait for each pin or gateway response and between reads of a Parquet part
    #[arg(long, value_name = "SECONDS", default_value = "300")]
    timeout: String,
    /// Also write the camelCase summary to a separate file
    #[arg(long, value_name = "PATH")]
    output_json: Option<PathBuf>,
    /// Split CAR uploads larger than this byte count (for example, 2g) into chunk CARs
    /// (pin-roots=false, retried on transient failures). Check the block count when an unpinned
    /// chunk returns only statistics. Pin and verify the final root CAR.
    /// Filebase requires whole CARs, so omit this option there
    #[arg(long, value_name = "BYTES")]
    chunk_bytes: Option<String>,
    /// Send only one package of the CAR: those that export-tables --by-year names for this date field
    #[arg(long, value_name = "FIELD", requires = "package", conflicts_with = "chunk_bytes")]
    by_year: Option<String>,
    /// The package to send, such as 2026
    #[arg(long, value_name = "YEAR", requires = "by_year")]
    package: Option<String>,
    /// Send nothing. Read the package from the gateway instead, with every record and all its source archives, and check
    /// that the bytes are those of their CIDs
    #[arg(long, requires = "package", conflicts_with = "fetch_sources")]
    read_back: bool,
    /// Get source archives that hash --drop-sources left behind from the gateway into this file before sending the
    /// package. A rerun goes on with the file. It is deleted once the package is sent
    #[arg(long, value_name = "PATH", requires = "package")]
    fetch_sources: Option<PathBuf>,
    /// Bytes that must stay free on the disk of --fetch-sources
    #[arg(long, value_name = "BYTES", default_value_t = 0)]
    keep_free: u64,
    /// Send a CAR or package larger than this byte count in parts through the S3 API of Filebase, which joins them
    /// and imports the CAR. Its RPC API refuses a request over 100 GiB. A rerun goes on where an upload stopped
    /// [default: 99g, with --package 1g]
    #[arg(long, value_name = "BYTES")]
    s3_above: Option<String>,
    /// S3 API of Filebase [default: https://s3.filebase.com when --api is Filebase's, otherwise none]
    #[arg(long, value_name = "URL")]
    s3_api: Option<String>,
    /// Send as fast as TCP does. By default a transfer leaves room on the line for other connections
    #[arg(long, env = "ELEPHANT_UPLOAD_UNPACED", value_parser = clap::builder::BoolishValueParser::new())]
    unpaced: bool,
}

#[derive(Args)]
#[command(
    after_help = "The tables root is the raw CID of the exact tables.json bytes. The summary names the manifest and CAR paths.\nStandalone data groups have null property_cid and no row in the properties table.\nIndividual sources must link to tar.gz archives, even without --decode-source-documents.\n\nPackages (--by-year):\n  A county CAR can be too large for one upload. With --by-year recording_date, it is published as one\n  package per recording year. packages.json lists their roots, and tables.json and the Atlas page name this list instead\n  of the CAR. The tables stay one set with every record. A record belongs to the year of its earliest date in that field, and to the package undated if it has none. Send each\n  package with upload --by-year <FIELD> --package <YEAR>, then the list with the tables directory. A year whose records did not change keeps its root.\n\nTables are not estimated in advance: the free space is checked before and while writing. Less than --keep-free ends\nthe run with exit 2 and, with --json, error_kind insufficient_disk_space and available_bytes. Existing files stay.\n\nExamples:\n  elephant-cli export-tables county.car --output ./tables --output-json tables-export.json \\\n    --atlas-page ./atlas/counties/IL/rock-island.json --county rock-island --state IL --fips 17161\n  elephant-cli --json export-tables county.car --output ./tables | jq -r .root\n  elephant-cli --json export-tables county.car --output ./tables --by-year recording_date | jq .packages"
)]
struct ExportTables {
    /// A county CAR written by `hash --output-car`
    input: PathBuf,
    /// Directory for <table>/part-NNNNN.parquet, tables.json and its one-block tables.car
    #[arg(long, value_name = "DIR")]
    output: PathBuf,
    /// Largest part file, as a byte count with an optional k, m or g
    #[arg(long, value_name = "BYTES", default_value = "1g")]
    part_size: String,
    /// Also write the camelCase summary to a separate file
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
    /// Decode tar.gz text sources to UTF-8 (identity) in Parquet.
    /// Replace invalid UTF-8 in the table only. PDF rows keep their content. Write each PDF once
    /// to source_documents/<property or group CID>/<name>.pdf. Number colliding filenames, ignoring case.
    #[arg(long)]
    decode_source_documents: bool,
    /// Name a list of one package per year of this date field instead of the whole CAR, such as recording_date
    #[arg(long, value_name = "FIELD")]
    by_year: Option<String>,
    /// Only for a CAR of more than this many bytes, uncompressed, with an optional k, m or g
    #[arg(long, value_name = "BYTES", requires = "by_year")]
    by_year_over: Option<String>,
    /// Bytes that must stay free on the disk of --output
    #[arg(long, value_name = "BYTES", default_value_t = 0)]
    keep_free: u64,
}

#[derive(Args)]
#[command(
    after_help = "Each CAR holds independent packed groups of one schema. The DataGroupIndex v2 root names the schema once.\nA Seed is optional and stays out of the CAR. Its CID identifies the input in the ZIP and CSV.\nWithout a Seed, the propertyCid CSV column stays empty. For a single input, --json reports property_cid for a property\nor group_cid for one standalone group. group_cids lists all standalone roots in filename order and is empty\nfor a property or batch. Multiple standalone groups share a ZIP without a wrapping folder.\n\nA data group is written packed, as one block {entities, label, relationships}: each relationship holds the CIDs of its\ntwo entities as strings, and entities holds them by CID. An optional Seed keeps its original property CID.\nOther groups must pack into 2,097,152 bytes (2 MiB) or less. An individual source links to its tar.gz archive by\nUnixFS CID. The archive bytes travel in separate CAR blocks outside this limit. Groups that exceed the limit\nor contain other links fail and are omitted. validate and export-tables also read older group layouts.\n\nIncremental CAR building (--identity-field, optional --base-car and --base-cid):\n  Repeat --identity-field for composite identities (such as parcel_identifier). Each configured field must resolve to\n  exactly one distinct nonblank string or integer value across a packed record's entities (case sensitive).\n  Without --base-car, identity mode bootstraps a deterministic identity-sorted CAR.\n  With --base-car and --base-cid, the baseline is verified for exact root CID, referenced block integrity/completeness,\n  one data group and identities; untouched records are preserved, matching identities are\n  replaced or skipped when identical, unreachable blocks are dropped, and shards are compacted to 5000 records.\n  Records with one identity that are all in the baseline, or all in the input, must state the same facts: they may\n  differ only in their linked requests, their individual sources and the work ledgers of those. One is kept, the one with the\n  most sources and then the lowest CID. Different facts under one identity fail, with one exception: of several\n  captures in the baseline, the last is kept with a warning. Their requests are the same, name the identity and gave no\n  record of another identity.\n  The new CAR names the current schema of the data group. If the baseline names an earlier one, every record to keep\n  from it must pass the current one.\n  With --state, --county and --data-group, the publication_priority of the county manifest ranks the sources of the\n  group. For each identity, the preferred record wins in any order. The CLI checks the host, and the path\n  if the manifest declares one, of all requests linked or embedded in the packed record.\n  Unknown or mixed sources fail on input and stay protected in the baseline.\n  Any invalid input or baseline error fails safe (exit 2) without writing --output-car or modifying --base-car.\n\nDisk space:\n  Before reading records, the free space must hold the unpacked inputs, the whole --base-car, any hashed ZIPs and\n  --keep-free. With --compress-car, the inputs and the base count with the size of their files, and a base that can stay in\n  place in a clone of its file with a tenth of it. It is checked again while writing. Too little ends the run with exit 2 and, with --json, error_kind\n  insufficient_disk_space, available_bytes and, before writing, needed_bytes. Existing files stay as they were.\n\nExamples:\n  elephant-cli hash ./county-outputs --output-csv hash.csv --output-car county.car\n  elephant-cli hash ./county-outputs --output-zip ./hashed --output-csv hash.csv --output-car county.car\n  elephant-cli hash ./batch --output-csv hash.csv --output-car county.car --identity-field parcel_identifier\n  elephant-cli hash ./delta --output-csv hash.csv --output-car next.car \\\n    --identity-field parcel_identifier --base-car base.car --base-cid <BASE_ROOT_CID>\n  elephant-cli hash ./delta --output-csv hash.csv --output-car next.car --identity-field parcel_identifier \\\n    --base-car base.car --base-cid <BASE_ROOT_CID> --state FL --county Lee --data-group County\n  printf 'first.zip\\t/store/a1/output.zip\\nsecond.zip\\t/store/b2/output.zip\\n' > inputs.tsv\n  elephant-cli hash --input-list inputs.tsv --output-csv hash.csv --output-car county.car\n  elephant-cli --json hash ./property-dir | jq -r .property_cid"
)]
struct Hash {
    /// A directory or ZIP of data groups, or a batch directory
    #[arg(required_unless_present_any = ["input_list", "drop_sources"])]
    input: Option<PathBuf>,
    /// Instead of a batch directory, a file with one ZIP per line: the name it would have there, a tab and its path
    #[arg(long, value_name = "PATH", conflicts_with = "input")]
    input_list: Option<PathBuf>,
    /// Hashed ZIP to write, or a directory for one ZIP per batch input [default: hashed-data.zip without --output-car; omitted with --output-car]
    #[arg(short = 'o', long, value_name = "PATH")]
    output_zip: Option<PathBuf>,
    /// Skip writing hashed ZIP output(s) (default when --output-car is set)
    #[arg(long, conflicts_with = "output_zip")]
    no_output_zip: bool,
    /// CSV listing each data group's CID
    #[arg(short = 'c', long, value_name = "PATH", default_value = "hash-results.csv")]
    output_csv: PathBuf,
    /// County CAR for one data-group schema, with UnixFS source blocks and a DataGroupIndex v2 root
    #[arg(long, value_name = "PATH")]
    output_car: Option<PathBuf>,
    /// Write --output-car compressed with zstd in frames of 1 MiB, as validate, export-tables, upload and --base-car also read it
    #[arg(long, requires = "output_car")]
    compress_car: bool,
    /// Entity field forming the record identity (repeat for composite identity, e.g. parcel_identifier); requires --output-car
    #[arg(long, value_name = "FIELD", requires = "output_car")]
    identity_field: Vec<String>,
    /// Existing DataGroupIndex v2 CAR to merge into, plain or in zstd frames that name their size, at most 4 MiB each (requires --base-cid, --identity-field and --output-car)
    #[arg(long, value_name = "PATH", requires_all = ["base_cid", "identity_field", "output_car"])]
    base_car: Option<PathBuf>,
    /// Expected root CID of --base-car (requires --base-car, --identity-field and --output-car)
    #[arg(long, value_name = "CID", requires_all = ["base_car", "identity_field", "output_car"])]
    base_cid: Option<String>,
    /// Date field that gives each record its year for --missing-sources and --drop-sources, as in export-tables --by-year
    #[arg(long, value_name = "FIELD", requires = "base_car")]
    by_year: Option<String>,
    /// Years whose --base-car records may lack their source archives, because these are published (repeat or separate with commas)
    #[arg(long, value_name = "YEAR", value_delimiter = ',', requires = "by_year")]
    missing_sources: Vec<String>,
    /// Years whose --base-car records leave their source archives behind. The records and the root stay the same.
    /// Only for years whose package is published: the output has no copy of these files. Works without an input
    #[arg(long, value_name = "YEAR", value_delimiter = ',', requires = "by_year")]
    drop_sources: Vec<String>,
    /// State of the county manifest whose publication_priority applies (such as FL); requires --county, --data-group and --identity-field
    #[arg(long, value_name = "STATE", requires_all = ["county", "data_group", "identity_field"])]
    state: Option<String>,
    /// County of that manifest (such as Lee)
    #[arg(long, value_name = "COUNTY", requires_all = ["state", "data_group"])]
    county: Option<String>,
    /// Publication data group of that manifest the records belong to (such as County)
    #[arg(long, value_name = "LABEL", requires_all = ["state", "county"])]
    data_group: Option<String>,
    /// Bytes that must stay free on the disks of the CAR and the hashed ZIPs
    #[arg(long, value_name = "BYTES", default_value_t = 0)]
    keep_free: u64,
}

#[derive(Args)]
#[command(
    after_help = "A Seed is optional. Accepts DataGroupIndex v2 archives and legacy CountyIndex v1 archives.\nIndividual sources must link to tar.gz archives, even under an older schema.\nIn a CAR, individual sources must be in DAG-JSON blocks.\nCheck archive bytes and filenames in local inputs and CARs.\nPass --expected-root <CID> with a county CAR to verify its root CID matches an expected baseline;\nwith --expected-root, malformed or truncated CAR files report an integrity finding (exit 1) while local I/O errors still exit 2.\nAfter hash --drop-sources, name the years with --by-year and --missing-sources; a source that another year lacks is still a finding.\nA schema or linked block that cannot be read is no finding: exit 2, with error_kind dependency_unavailable under --json.\n\nExamples:\n  elephant-cli validate ./property-dir\n  elephant-cli validate ./county-outputs --output-csv errors.csv\n  elephant-cli validate county.car --output-csv errors.csv\n  elephant-cli validate county.car --expected-root <ROOT_CID> --output-csv errors.csv\n  elephant-cli --json validate county.car | jq .errors\n  elephant-cli validate county.car --output-csv - > findings.csv"
)]
struct Validate {
    /// A directory or ZIP of data groups, a batch directory, or a county CAR (`.car`)
    input: PathBuf,
    /// CSV file for the findings, one row each; `-` writes them to stdout
    #[arg(short, long, value_name = "PATH", default_value = "submit_errors.csv")]
    output_csv: PathBuf,
    /// Maximum distinct archive_ipfs_url values allowed across a county CAR (0 disables)
    #[arg(long, value_name = "N", default_value_t = county::DEFAULT_MAX_ARCHIVE_URIS)]
    max_archive_uris: u64,
    /// Expected root CID of a county CAR (verifies the CAR root matches this CID)
    #[arg(long, value_name = "CID")]
    expected_root: Option<String>,
    /// Date field that gives each record its year for --missing-sources, as in export-tables --by-year
    #[arg(long, value_name = "FIELD", requires = "missing_sources")]
    by_year: Option<String>,
    /// Years whose records may lack their source archives, after hash --drop-sources (repeat or separate with commas)
    #[arg(long, value_name = "YEAR", value_delimiter = ',', requires = "by_year")]
    missing_sources: Vec<String>,
}

#[derive(Args)]
#[command(
    after_help = "A source unit is one value a page holds: a non-blank text node or a content attribute (href, src, value,\nalt, title; not a hidden input's value) of HTML, a scalar of JSON other than null and \"\". Its path is absolute\nand indexed: /html[1]/body[1]/table[1]/tbody[1]/tr[2]/td[1]/text()[1], /html[1]/body[1]/a[1]/@href, $.owners[0].name.\nThe same page always gives the same paths. Transform handlers get the same code as require('units').\n\nExamples:\n  elephant-cli units page.html\n  elephant-cli units page.html --selectors county-selectors.json\n  elephant-cli --json units record.json --selectors county-selectors.json | jq '.paths[] | select(.kept) | .path'"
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

#[derive(Args)]
#[command(
    after_help = "With no options, verify the platform archive against SHA256SUMS and replace this executable only if a newer release exists.
The installation directory must be writable.

Examples:
  elephant-cli update --check
  elephant-cli update"
)]
struct Update {
    /// Report the installed and latest versions without downloading or installing the binary
    #[arg(long)]
    check: bool,
}

#[derive(Args)]
#[command(
    after_help = "Reads single-line NDJSON requests on stdin and writes single-line NDJSON responses on stdout.\nSupports `prepare fetch` (HTTP/manifest/legacy without browser attachment), `transform` (including `--validate`), and single-property `validate`.\nReuses warm HTTP connection pools, pinned configuration snapshots, and compiled lexicon schemas across requests.\nExits 0 cleanly after stdin reaches EOF and all in-flight worker threads finish.\n\nExample:\n  elephant-cli serve --threads 16"
)]
struct Serve {
    /// Worker thread pool size [default: clamp(available_parallelism, 8, 32)]
    #[arg(long, value_name = "N", value_parser = clap::value_parser!(u16).range(1..=256))]
    threads: Option<u16>,
}

/// What a command produced: the JSON document, the text report, and whether the input passed.
struct Done {
    json: Value,
    text: String,
    passed: bool,
}

/// Stage an atomic replacement alongside the destination, respecting its permissions and the umask.
fn temporary(output: &Path) -> std::io::Result<tempfile::NamedTempFile> {
    let parent = output.parent().filter(|path| !path.as_os_str().is_empty()).unwrap_or(Path::new("."));
    std::fs::create_dir_all(parent)?;
    let mut builder = tempfile::Builder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = match output.symlink_metadata() {
            Ok(meta) => meta.permissions().mode() & 0o666,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => 0o666,
            Err(e) => return Err(e),
        };
        builder.permissions(std::fs::Permissions::from_mode(mode));
    }
    builder.tempfile_in(parent)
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

fn validate(args: &Validate, cli: &Cli, shared: &Mutex<validate::Shared>) -> Result<Done, Fail> {
    if cli.json && args.output_csv == Path::new("-") {
        return Err("--json and --output-csv - both write to stdout; name a file for the findings, or leave out --json".into());
    }
    if !args.input.exists() {
        return Err(format!("{} is not a readable file", args.input.display()).into());
    }
    if args.input.to_string_lossy().to_lowercase().ends_with(".car") {
        return county(args, cli);
    }
    if args.expected_root.is_some() {
        return Err("--expected-root applies to county CAR (.car) inputs only".into());
    }
    if args.by_year.is_some() {
        return Err("--missing-sources applies to county CAR (.car) inputs only".into());
    }
    let children = property::children(&args.input);
    if children.is_empty() {
        let opened = property::Property::open(&args.input)?;
        let checked = validate::property(&opened, shared)?;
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
    let results = validate::batch(&children, shared, threads())?;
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
        diag::writeln(&format!("{} of {} properties failed: {}", failed.len(), names.len(), listed(&failed)));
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
    let expected_root = args.expected_root.as_deref().map(|raw| cids::parse_exact(raw, "--expected-root")).transpose()?;
    let mut schemas = schemas::Schemas::new(cli.schema_cache.clone(), cli.offline);
    let mut report = report::Report::create(&args.output_csv)?;
    let gone = gone(args.by_year.as_deref(), &args.missing_sources, "--missing-sources")?;
    let limits = county::Limits { max_archive_uris: args.max_archive_uris, expected_root, gone };
    let summary = county::validate(&args.input, &mut schemas, &mut report, threads(), &limits)?;
    report.finish()?;
    let failed: u64 = summary.errors.iter().sum();
    let errors: serde_json::Map<String, Value> =
        county::CHECKS.iter().zip(summary.errors).map(|(check, count)| (check.to_string(), json!(count))).collect();
    let mut text = String::from("CAR validation report\n");
    if let Some(root) = summary.root {
        text += &format!("  Root:                   {root}\n");
    }
    text += &format!("  Blocks:                 {}\n", summary.blocks);
    text += &format!("  Properties:             {}\n", summary.properties);
    text += &format!("  Data groups validated:  {}\n", summary.groups);
    for (check, count) in county::CHECKS.iter().zip(summary.errors) {
        text += &format!("  {:<24}{count}\n", format!("{check} errors:"));
    }
    if !summary.without_sources.is_empty() {
        text += &format!("  Without their sources:  {}\n", by_name(&summary.without_sources));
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
    let mut json = json!({
        "command": "validate",
        "input": args.input,
        "kind": "county-car",
        "valid": failed == 0,
        "root": summary.root.map(|cid| cid.to_string()),
        "blocks": summary.blocks,
        "properties": summary.properties,
        "data_groups": summary.groups,
        "lookups": summary.lookups,
        "errors": errors,
        "error_count": failed,
        "output_csv": args.output_csv,
    });
    if let Some(expected) = expected_root {
        json["expected_root"] = json!(expected.to_string());
    }
    if args.by_year.is_some() {
        json["without_sources"] = json!(summary.without_sources);
    }
    Ok(Done { json, text, passed: failed == 0 })
}

/// The packages of an option that names records by their year, if any.
fn gone(field: Option<&str>, names: &[String], flag: &str) -> Result<Option<packages::Gone>, String> {
    field.filter(|_| !names.is_empty()).map(|field| packages::Gone::new(field, names, flag)).transpose()
}

/// `2024 (3), 2025 (1)`
fn by_name(counts: &std::collections::BTreeMap<String, u64>) -> String {
    counts.iter().map(|(name, count)| format!("{name} ({count})")).collect::<Vec<_>>().join(", ")
}

fn hash(args: &Hash, cli: &Cli) -> Result<Done, Fail> {
    // Without one, --drop-sources only rewrites its base.
    let input = args.input_list.as_ref().or(args.input.as_ref());
    if let Some(input) = input.filter(|input| !input.exists()) {
        return Err(format!("{} is not a readable file", input.display()).into());
    }
    let sources = hash::Sources {
        missing: gone(args.by_year.as_deref(), &args.missing_sources, "--missing-sources")?,
        drop: gone(args.by_year.as_deref(), &args.drop_sources, "--drop-sources")?,
    };
    if args.by_year.is_some() && !sources.partial() {
        return Err("--by-year needs --missing-sources or --drop-sources".into());
    }
    let base_cid = args.base_cid.as_deref().map(|raw| cids::parse_exact(raw, "--base-cid")).transpose()?;
    let selected = match (&args.state, &args.county, &args.data_group) {
        (Some(state), Some(county), Some(group)) => {
            let loaded = scripts::available(state, county)?.manifest(state, county)?;
            let manifest = loaded.manifest.select(&loaded.path, std::slice::from_ref(group))?;
            Some(scripts::CountyManifest { manifest, ..loaded })
        }
        _ => None,
    };
    let priority = selected.as_ref().and_then(|loaded| loaded.manifest.publication_priority.first_key_value());
    if let (Some((label, _)), Some(loaded)) = (priority, &selected) {
        let declared = &loaded.manifest.publication_identities[label];
        if *declared != args.identity_field {
            return Err(format!(
                "--identity-field {} differs from the publication_identities of {label} in {}: {}",
                args.identity_field.join(", "),
                loaded.path,
                declared.join(", ")
            )
            .into());
        }
    }
    let identity = if args.identity_field.is_empty() {
        None
    } else {
        let mut seen = std::collections::HashSet::new();
        for field in &args.identity_field {
            if field.trim().is_empty() {
                return Err("--identity-field must not be empty".into());
            }
            if !seen.insert(field.as_str()) {
                return Err(format!("duplicate --identity-field '{field}'").into());
            }
        }
        let base = args.base_car.as_deref().zip(base_cid);
        let priority = priority.map(|(label, entries)| incremental::Priority { label: label.clone(), entries: entries.clone() });
        Some(hash::IdentityOptions { fields: &args.identity_field, base, priority, sources })
    };
    let output_zip = args
        .output_zip
        .as_deref()
        .or_else(|| (!args.no_output_zip && args.output_car.is_none()).then_some(Path::new("hashed-data.zip")));
    let inputs =
        input.map_or_else(|| Ok(hash::no_inputs()), |input| hash::inputs(input, args.input_list.is_some(), output_zip))?;
    let output_car = args.output_car.as_deref().map(|path| (path, args.compress_car));
    let space = hash::space(
        args.keep_free,
        &inputs,
        output_car,
        args.base_car.as_deref().map(|base| (base, !args.drop_sources.is_empty())),
        threads(),
    )?;
    let shared = validate::Shared::new(schemas::Schemas::new(cli.schema_cache.clone(), cli.offline));
    let outcome = hash::run(&inputs, &args.output_csv, output_car, identity.as_ref(), &space, &shared, threads())
        .map_err(|error| space.explain(error))?;
    for error in &outcome.errors {
        eprintln!("error: {error}");
    }
    let batch = outcome.batch;
    let mut text = String::new();
    if !batch {
        text += "Hash report\n";
        if let Some(cid) = &outcome.property_cid {
            text += &format!("  Property CID:        {cid}\n");
        }
        for cid in &outcome.group_cids {
            text += &format!("  Group CID:           {cid}\n");
        }
        text += &format!("  Data groups hashed:  {}\n", outcome.groups);
        text += &format!("  Data groups packed:  {}\n", outcome.packed);
        if let Some(zip) = &output_zip {
            text += &format!("  Output ZIP:          {}\n", zip.display());
        }
        text += &format!("  Output CSV:          {}\n", args.output_csv.display());
    }
    if let (Some((blocks, root)), Some(path)) = (&outcome.car, &args.output_car) {
        text += &format!("CAR written: {} ({blocks} blocks, root {root})\n", path.display());
    }
    if let Some(counts) = &outcome.records {
        text += &format!(
            "Records: {} total ({} added, {} updated, {} unchanged, {} preserved)\n",
            counts.total, counts.added, counts.updated, counts.unchanged, counts.preserved
        );
        if let Some(without) = counts.without_sources.as_ref().filter(|without| !without.is_empty()) {
            text += &format!("Records without their sources: {}\n", by_name(without));
        }
        if counts.duplicates > 0 {
            text += &format!("Duplicate copies left out: {}\n", counts.duplicates);
        }
        if let Some(superseded) = counts.superseded {
            eprintln!(
                "warning: {superseded} base records left out, because a later record in the base has the same identity and \
                 requests: {}",
                outcome.superseded.join("; ")
            );
        }
        if let (Some((_, entries)), Some(outranked), Some(protected)) = (priority, counts.outranked, counts.protected) {
            text += &format!(
                "Publication priority: {} (left out: {outranked} of a less preferred source, {protected} for a baseline record of \
                 unknown source)\n",
                ranked(entries)
            );
        }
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
    let mut json = json!({
        "command": "hash",
        "input": input,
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
        "property_cid": outcome.property_cid,
        "group_cids": outcome.group_cids,
        "group_cid": match outcome.group_cids.as_slice() { [cid] => Some(cid), _ => None },
        "output_zip": output_zip,
        "output_csv": args.output_csv,
        "car": outcome.car.as_ref().map(|(blocks, root)| json!({ "path": args.output_car, "blocks": blocks, "root": root })),
    });
    if let Some(counts) = &outcome.records {
        json["identity_fields"] = json!(args.identity_field);
        json["base_cid"] = json!(base_cid.map(|cid| cid.to_string()));
        json["records"] = json!(counts);
        if counts.superseded.is_some() {
            json["superseded_first"] = json!(outcome.superseded);
        }
    }
    if let Some(loaded) = &selected {
        json["state"] = json!(loaded.state);
        json["county"] = json!(loaded.county);
        json["data_group"] = json!(loaded.manifest.publications.keys().next());
        json["config_commit"] = json!(loaded.origin.commit());
        json["publication_priority"] = json!(priority.map(|(_, entries)| entries));
    }
    Ok(Done { json, text, passed: outcome.failed.is_empty() })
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
    let over = match &args.by_year_over {
        Some(text) => {
            size(text).ok_or_else(|| format!("--by-year-over must be a positive byte count such as 90g, got {text}"))?
        }
        None => 0,
    };
    let by_year = args.by_year.clone().map(|field| tables::ByYear { field, over });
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
    let space = space::Space::new(args.keep_free, [(args.output.clone(), 0)])?;
    let failed = |error: Fail| space.explain(format!("Failed to export tables: {error}").into());
    let exported = tables::export(
        &args.input,
        &args.output,
        cap,
        atlas.as_ref(),
        args.decode_source_documents,
        by_year.as_ref(),
        &space,
        &mut schemas,
    )
    .map_err(failed)?;
    let whole = |path: &Path| std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
    let listed: serde_json::Map<String, Value> =
        exported.tables.iter().map(|(name, rows, parts)| (name.clone(), json!({ "rows": rows, "parts": parts }))).collect();
    let parts: usize = exported.tables.iter().map(|table| table.2).sum();
    let mut summary = json!({
        "output": whole(&args.output),
        "manifest": whole(&args.output).join("tables.json"),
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
    if let Some(packages) = &exported.packages {
        let listed = packages.iter().map(|(name, (root, records))| (name.clone(), json!({ "root": root, "records": records })));
        summary["packages"] = Value::Object(listed.collect());
        summary["carRoot"] = json!(exported.car_root);
        for (name, (root, records)) in packages {
            text += &format!("Package {name}: {records} records, root {root}\n");
        }
        text += &format!("Package list: {}\n", exported.county_root);
    }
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
    let bytes = serde_json::to_string_pretty(&summary)?;
    let record = args.output_json.as_ref().map(|path| space.output(path, bytes.as_bytes())).transpose();
    record.map_err(Fail::from).and_then(|record| exported.publish(&args.output, record, &space)).map_err(failed)?;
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
    // A package takes hours in one request, and starts over when the connection breaks.
    let above = args.s3_above.as_deref().unwrap_or(if args.package.is_some() { "1g" } else { "99g" });
    let above = size(above).ok_or_else(|| format!("--s3-above must be a positive byte count such as 99g, got {above}"))?;
    let target = upload::Target::new(
        args.api.as_deref(),
        args.token.as_deref(),
        args.gateway.as_deref(),
        &args.timeout,
        args.unpaced,
        args.s3_api.as_deref(),
        above,
    )?;
    let chunk_bytes = match &args.chunk_bytes {
        Some(text) => {
            Some(size(text).ok_or_else(|| format!("--chunk-bytes must be a positive byte count such as 2g, got {text}"))?)
        }
        None => None,
    };
    let archive = args.input.to_string_lossy().to_lowercase().ends_with(".car");
    let package = args.by_year.as_deref().zip(args.package.as_deref());
    let summary = match (archive, args.input.join("tables.car").is_file()) {
        (true, _) if args.read_back => {
            let (field, name) = package.ok_or("--read-back requires --package")?;
            let car = car::Car::open(&args.input)?;
            let (root, read) = fetched::package(&target, &packages::Packages::new(&car, field)?, name)?;
            json!({
                "root": root.to_string(),
                "package": name,
                "readBack": true,
                "records": read.records,
                "blocks": read.blocks,
                "bytes": read.bytes,
                "gatewayUrl": format!("{}/ipfs/{root}", target.gateway),
            })
        }
        (true, _) => {
            let (sent, fetched) = match package {
                Some(package) => {
                    let fetch = args.fetch_sources.as_deref().map(|path| (path, args.keep_free));
                    upload::package(&args.input, &target, package, fetch)?
                }
                None => (upload::car(&args.input, &target, chunk_bytes)?, 0),
            };
            let mut doc = json!({
                "api": target.api,
                "root": sent.root.to_string(),
                "blocks": sent.blocks,
                "gatewayUrl": sent.gateway_url,
                "uploadedAt": sent.uploaded_at,
            });
            if let Some(name) = &args.package {
                doc["package"] = json!(name);
            }
            if fetched > 0 {
                doc["recordsWithFetchedSources"] = json!(fetched);
            }
            if sent.chunks > 1 {
                doc["chunks"] = json!(sent.chunks);
            }
            doc
        }
        (false, true) => {
            if chunk_bytes.is_some() || args.package.is_some() {
                return Err("--chunk-bytes and --package apply to .car uploads only, not tables directories".into());
            }
            let sent = upload::tables(&args.input, &target)?;
            json!({
                "api": target.api,
                "root": sent.imported.root.to_string(),
                "countyRoot": sent.county_root.to_string(),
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
    let mut text = String::from(if args.read_back { "Read back in full\n" } else { "Upload completed\n" });
    for (key, value) in summary.as_object().into_iter().flatten() {
        text += &format!("  {key}: {}\n", value.as_str().map_or_else(|| value.to_string(), str::to_string));
    }
    Ok(Done { json: document("upload", &args.input, &summary), text, passed: true })
}

pub(crate) enum ConfigScript {
    Legacy(scripts::Found),
    Manifest(scripts::Handler),
}

impl ConfigScript {
    pub(crate) fn describe(&self) -> Value {
        match self {
            Self::Legacy(found) => found.describe(),
            Self::Manifest(handler) => handler.describe(),
        }
    }

    pub(crate) fn line(&self) -> String {
        match self {
            Self::Legacy(found) => found.line(),
            Self::Manifest(handler) => handler.line(),
        }
    }

    pub(crate) fn bytes(&self) -> &[u8] {
        match self {
            Self::Legacy(found) => found.bytes(),
            Self::Manifest(handler) => &handler.bytes,
        }
    }
}

pub(crate) fn nonempty<'a>(value: &'a str, flag: &str) -> Result<&'a str, Fail> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return Err(format!("{flag} must not be empty").into());
    }
    Ok(trimmed)
}

fn transform(args: &Transform, cli: &Cli) -> Result<Done, Fail> {
    signal::install();
    let shared = validate::Shared::new(schemas::Schemas::new(cli.schema_cache.clone(), cli.offline));
    let ctx = scripts::ConfigContext::from_env();
    let cache = scripts::StoreCache::default();
    transform_with(args, &shared, (&ctx, &cache), None)
}

fn transform_with(
    args: &Transform,
    shared: &Mutex<validate::Shared>,
    configs: (&scripts::ConfigContext, &scripts::StoreCache),
    timeout_ms: Option<u64>,
) -> Result<Done, Fail> {
    if args.output_zip.extension().is_some_and(|kind| kind == property::BATCH) {
        return batch::transform(args, shared, configs, timeout_ms);
    }
    transform_one(args, shared, configs, timeout_ms, None)
}

/// Transform one prepared ZIP. With `kept` the output ZIP goes there and not to the disk.
fn transform_one(
    args: &Transform,
    shared: &Mutex<validate::Shared>,
    (ctx, cache): (&scripts::ConfigContext, &scripts::StoreCache),
    timeout_ms: Option<u64>,
    kept: Option<&RefCell<Vec<u8>>>,
) -> Result<Done, Fail> {
    let selected = match (&args.state, &args.county, &args.data_group, &args.source, &args.transform) {
        (Some(state), Some(county), None, None, Some(id)) => {
            let state = nonempty(state, "--state")?;
            let county = nonempty(county, "--county")?;
            if !elephant_cli::manifest::valid_id(id) {
                return Err(format!("invalid transform id \"{id}\"").into());
            }
            Some(ConfigScript::Manifest(cache.get_or_load(ctx, (state, county))?.transform(state, county, id)?))
        }
        (Some(state), Some(county), Some(group), Some(source), None) => {
            let name = scripts::Name { state, county, group, source };
            Some(ConfigScript::Legacy(cache.get_or_load(ctx, (state, county))?.find(&name, "transform")?))
        }
        (Some(_), Some(_), _, None, None) => {
            return Err("--state and --county require either --transform or --data-group and --source".into())
        }
        _ => None,
    };
    let label = match &selected {
        Some(ConfigScript::Legacy(found)) => Some(found.group()),
        Some(ConfigScript::Manifest(scripts::Handler { kind: scripts::HandlerKind::Transform { publication, .. }, .. })) => {
            Some(publication.clone())
        }
        _ => None,
    };
    let package = match (&selected, &args.transform_zip) {
        (Some(selected), _) => Some(transform::Package::Bytes(selected.bytes())),
        (None, Some(path)) => Some(transform::Package::Zip(path.as_path())),
        (None, None) => None,
    };
    match args.transform_version.as_deref() {
        Some("2") if args.transform_zip.is_none() => return Err("--transform-zip is required for transform v2".into()),
        Some("2") | None => {}
        Some(other) => return Err(format!("--transform-version {other} is not supported; only 2 is").into()),
    }
    if args.data_group.is_some() && package.is_none() {
        return Err("--data-group applies to --transform-zip or --state only".into());
    }
    if args.embed_captures && package.is_none() {
        return Err("--embed-captures applies to --transform-zip or --state only".into());
    }
    let timeout_ms = [timeout_ms, args.timeout_ms.map(NonZeroU64::get)].into_iter().flatten().min();
    let options = transform::Options {
        input: &args.input_zip,
        output: &args.output_zip,
        kept,
        package,
        // a manifest handler uses its single bound publication label; a legacy script uses its folder's data group
        group: label.as_deref().or(args.data_group.as_deref()),
        embed_captures: args.embed_captures,
        allow_outcomes: matches!(selected, Some(ConfigScript::Manifest(_))),
        validate: args.validate,
        timeout_ms,
    };
    let done = transform::run(&options, shared).map_err(|error| match error.downcast::<schemas::Trouble>() {
        Ok(trouble) => Fail::from(trouble.within("Transform failed")),
        Err(error) => format!("Transform failed: {error}").into(),
    })?;
    let input_zip = args.input_zip.to_string_lossy();
    match done {
        transform::Done::Produced { mode, files, validation } => {
            let mut text = format!(
                "Transform finished ({mode} mode)\n  Files written:  {}\n  Output ZIP:     {}\n",
                files.len(),
                args.output_zip.display(),
            );
            let mut json = json!({
                "command": "transform",
                "mode": mode,
                "input_zip": input_zip,
                "output_zip": args.output_zip.to_string_lossy(),
                "files": files,
            });
            if let Some(checked) = &validation {
                let noun = if checked.groups == 1 { "data group" } else { "data groups" };
                text += &format!("  Validation:     passed ({} {noun})\n", checked.groups);
                json["input"] = json!(input_zip);
                json["validation"] = checked.to_json();
            }
            if let Some(selected) = &selected {
                text += &selected.line();
                json["script"] = selected.describe();
            }
            Ok(Done { json, text, passed: true })
        }
        transform::Done::Invalid { mode, validation } => {
            let mut text = format!(
                "Transform failed validation ({mode} mode)\n  Data groups:    {}\n  Errors:         {}\n",
                validation.groups,
                validation.rows.len(),
            );
            let mut json = json!({
                "command": "transform",
                "mode": mode,
                "input": input_zip,
                "input_zip": input_zip,
                "validation": validation.to_json(),
            });
            if let Some(selected) = &selected {
                text += &selected.line();
                json["script"] = selected.describe();
            }
            for row in validation.rows.iter().take(20) {
                text += &format!("  {} ({}): {}\n", row.file, row.path, row.message);
            }
            if validation.rows.len() > 20 {
                text += &format!("  ... and {} more errors\n", validation.rows.len() - 20);
            }
            Ok(Done { json, text, passed: false })
        }
        transform::Done::Decided(transform::Decision { outcome, reason }) => {
            let Some(selected @ ConfigScript::Manifest(_)) = &selected else {
                return Err("Transform failed: outcomes are only valid for manifest transforms".into());
            };
            let text = format!(
                "Transform {outcome} (handler mode)\n  Outcome:        {outcome}\n  Reason:         {reason}\n{}",
                selected.line(),
            );
            let json = json!({
                "command": "transform",
                "mode": "handler",
                "input_zip": input_zip,
                "script": selected.describe(),
                "outcome": outcome,
                "reason": reason,
            });
            Ok(Done { json, text, passed: false })
        }
    }
}

/// `county > roll_county`: the transforms of a priority, preferred first.
fn ranked(entries: &[Preference]) -> String {
    entries.iter().map(|entry| entry.transform.as_str()).collect::<Vec<_>>().join(" > ")
}

fn plan(args: &Prepare) -> Result<Done, Fail> {
    let state = nonempty(args.state.as_deref().unwrap_or(""), "--state")?;
    let county = nonempty(args.county.as_deref().unwrap_or(""), "--county")?;
    let loaded = scripts::available(state, county)?.manifest(state, county)?;
    let selected = loaded.manifest.select(&loaded.path, &args.data_group)?;
    let data_groups: Vec<&str> = selected.publications.keys().map(String::as_str).collect();
    let mut json = json!({
        "command": "prepare",
        "operation": "plan",
        "input": {
            "state": loaded.state,
            "county": loaded.county,
            "data_groups": data_groups,
        },
        "config_commit": loaded.origin.commit(),
        "version": selected.version,
        "sources": selected.sources,
        "datasets": selected.datasets,
        "transforms": selected.transforms,
        "publications": selected.publications,
    });
    if !selected.publication_identities.is_empty() {
        json["publication_identities"] = json!(selected.publication_identities);
    }
    if !selected.publication_priority.is_empty() {
        json["publication_priority"] = json!(selected.publication_priority);
    }
    let mut text = format!(
        "Prepare plan ({}/{})\n  Config commit:  {}\n  Manifest:       {}\n  Data groups:    {}\n  Sources ({}):\n",
        loaded.state,
        loaded.county,
        loaded.origin.commit().unwrap_or("local"),
        loaded.path,
        data_groups.join(", "),
        selected.sources.len(),
    );
    for (id, source) in &selected.sources {
        text += &format!("    {id} ({}, {})\n", source.mode.as_str(), source.host);
    }
    text += &format!("  Datasets ({}):\n", selected.datasets.len());
    for (id, dataset) in &selected.datasets {
        let assemble = dataset.assemble.as_ref().map(|id| format!(" (assemble: {id})")).unwrap_or_default();
        text += &format!("    {id} <- {}{assemble}\n", dataset.sources.join(", "));
    }
    text += &format!("  Transforms ({}):\n", selected.transforms.len());
    for (id, transform) in &selected.transforms {
        text += &format!("    {id} <- {}\n", transform.dataset);
    }
    text += &format!("  Publications ({}):\n", selected.publications.len());
    for (group, transforms) in &selected.publications {
        text += &format!("    {group} -> {}\n", transforms.join(", "));
    }
    if !selected.publication_identities.is_empty() {
        text += &format!("  Publication identities ({}):\n", selected.publication_identities.len());
        for (group, fields) in &selected.publication_identities {
            text += &format!("    {group}: {}\n", fields.join(", "));
        }
    }
    if !selected.publication_priority.is_empty() {
        text += &format!("  Publication priority ({}):\n", selected.publication_priority.len());
        for (group, entries) in &selected.publication_priority {
            text += &format!("    {group}: {}\n", ranked(entries));
        }
    }
    Ok(Done { json, text, passed: true })
}

fn prepare(args: &Prepare) -> Result<Done, Fail> {
    if let Some(operation) = &args.operation {
        return acquire::run(operation);
    }
    if args.plan {
        return plan(args);
    }
    if args.state.is_some() || args.county.is_some() || !args.data_group.is_empty() {
        return Err("--state, --county and --data-group require --plan".into());
    }
    let output = args.output_zip.as_deref().ok_or("--output-zip is required")?;
    let options = prepare::Options {
        input: args.input_zip.as_deref(),
        csv: args.input_csv.as_deref(),
        output,
        multi: args.multi_request_flow_file.as_deref(),
    };
    let done = prepare::run(&options).map_err(|error| format!("Prepare failed: {error}"))?;
    let text = format!(
        "Prepare finished ({})\n  Files written:  {}\n  Output ZIP:     {}\n",
        done.mechanism,
        done.files.len(),
        output.display()
    );
    Ok(Done {
        json: json!({ "command": "prepare", "mechanism": done.mechanism, "output_zip": output, "files": done.files }),
        text,
        passed: true,
    })
}

fn run(cli: &Cli) -> Result<Done, Fail> {
    match &cli.command {
        Command::Validate(args) => {
            validate(args, cli, &validate::Shared::new(schemas::Schemas::new(cli.schema_cache.clone(), cli.offline)))
        }
        Command::Hash(args) => hash(args, cli),
        Command::ExportTables(args) => export_tables(args, cli),
        Command::Upload(args) => upload(args).map_err(|error| format!("Upload failed: {error}").into()),
        Command::Transform(args) => transform(args, cli),
        Command::Prepare(args) => prepare(args),
        Command::Units(args) => units_cmd(args),
        Command::LearnSelectors(args) => learn_selectors(args),
        Command::Update(args) => update::run(args.check).map_err(|error| format!("Update failed: {error}").into()),
        Command::Serve(_) => unreachable!("handled in main"),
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
        | Command::Prepare(_)
        | Command::Units(_)
        | Command::LearnSelectors(_)
        | Command::Update(_)
        | Command::Serve(_) => false,
    }
}

/// Whether `id` was explicitly supplied on the command line (at root, subcommand, or leaf level).
pub(crate) fn given(matches: &ArgMatches, id: &str) -> bool {
    let typed = |m: &ArgMatches| m.value_source(id) == Some(ValueSource::CommandLine);
    typed(matches)
        || matches.subcommand().is_some_and(|(_, inner)| typed(inner) || inner.subcommand().is_some_and(|(_, leaf)| typed(leaf)))
}

/// `--offline`, `--schema-cache`, or `--json` given on the command line to a command they cannot apply to.
fn stray(cli: &Cli, matches: &ArgMatches) -> Option<String> {
    if let Command::Serve(_) = &cli.command {
        let option = ["offline", "schema_cache", "json"].into_iter().find(|id| given(matches, id))?;
        return Some(format!(
            "--{} does not apply to serve: pass it in per-request args or env instead",
            option.replace('_', "-")
        ));
    }
    if let Command::Prepare(args) = &cli.command {
        if args.plan {
            return given(matches, "schema_cache")
                .then(|| "--schema-cache does not apply to prepare --plan: it reads no lexicon schemas".to_string());
        }
        if matches!(args.operation.as_deref(), Some(acquire::Operation::Assemble(_))) {
            return given(matches, "schema_cache")
                .then(|| "--schema-cache does not apply to prepare assemble: it reads no lexicon schemas".to_string());
        }
    }
    let name = match &cli.command {
        Command::Prepare(_) => "prepare",
        Command::Upload(_) => "upload",
        Command::Update(_) => "update",
        Command::Validate(_)
        | Command::Hash(_)
        | Command::ExportTables(_)
        | Command::Transform(_)
        | Command::Units(_)
        | Command::LearnSelectors(_)
        | Command::Serve(_) => return None,
    };
    let option = ["offline", "schema_cache"].into_iter().find(|id| given(matches, id))?;
    Some(format!(
        "--{} does not apply to {name}: it reads no lexicon schemas, and it needs the network",
        option.replace('_', "-")
    ))
}

/// The JSON report of a command that could not run.
pub(crate) fn failure(cli: &Cli, error: &Fail) -> Value {
    if let Command::Prepare(Prepare { operation: Some(operation), .. }) = &cli.command {
        return operation.failure(error);
    }
    failure_of(error)
}

fn failure_of(error: &Fail) -> Value {
    let mut report = json!({ "error": error.to_string() });
    if error.downcast_ref::<schemas::Trouble>().is_some_and(|trouble| trouble.unavailable) {
        report["error_kind"] = json!("dependency_unavailable");
    }
    if let Some(shortage) = error.downcast_ref::<space::Shortage>() {
        report["error_kind"] = json!("insufficient_disk_space");
        if let Some(needed) = shortage.needed {
            report["needed_bytes"] = json!(needed);
        }
        report["available_bytes"] = json!(shortage.available);
    }
    report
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
                say(&format!("{}\n", json!({ "error": raw })));
                return ExitCode::from(2);
            }
            error.exit();
        }
    };
    let cli = Cli::from_arg_matches(&matches).unwrap_or_else(|error| error.exit());
    if let Command::Serve(args) = &cli.command {
        return match stray(&cli, &matches).map_or_else(|| serve::run(args), |reason| Err(reason.into())) {
            Ok(()) => ExitCode::SUCCESS,
            Err(error) => {
                eprintln!("error: {error}");
                ExitCode::from(2)
            }
        };
    }
    scripts::offline(cli.offline);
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
                say(&format!("{}\n", failure(&cli, &error)));
            }
            ExitCode::from(signal::caught().map_or(2, |sig| 128u8.saturating_add(sig as u8)))
        }
    }
}
