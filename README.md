# Elephant CLI

`elephant-cli` prepares, transforms, validates, hashes, exports and uploads Elephant county data. Version 2 is a single native binary written in Rust.

> **Status.** Version 2 lives on `main` and has its own releases (tags `v2.*`). 1.x (TypeScript) lives on the [`v1`](https://github.com/elephant-xyz/elephant-cli/tree/v1) branch; `npm i @elephant-xyz/cli` is still 1.x.

## Table of Contents

- [Overview](#overview)
- [Installation](#installation)
  - [AWS Lambda](#aws-lambda)
- [Conventions](#conventions)
  - [Disk space](#disk-space)
  - [Schema cache](#schema-cache)
- [Workflow](#workflow)
- [Commands](#commands)
  - [prepare](#prepare)
    - [Plan a county manifest](#plan-a-county-manifest)
    - [List and fetch records](#list-and-fetch-records)
    - [Assemble datasets offline](#assemble-datasets-offline)
    - [Write a prepare workflow](#write-a-prepare-workflow)
    - [Attach a browser](#attach-a-browser)
    - [Sources that require a browser](#sources-that-require-a-browser)
    - [Legacy ZIP and CSV usage](#legacy-zip-and-csv-usage)
  - [transform](#transform)
    - [Manifest transform outcomes](#manifest-transform-outcomes)
    - [Embedding source captures](#embedding-source-captures)
  - [validate](#validate)
  - [hash](#hash)
    - [Publication priority](#publication-priority)
    - [Packed data groups](#packed-data-groups)
    - [Split data-group roots](#split-data-group-roots)
    - [Standalone data groups](#standalone-data-groups)
  - [export-tables](#export-tables)
  - [upload](#upload)
  - [units](#units)
  - [learn-selectors](#learn-selectors)
  - [update](#update)
  - [serve](#serve)
- [County scripts](#county-scripts)
- [Publish a County](#publish-a-county)
- [Environment Variables](#environment-variables)
- [Migrating from 1.x](#migrating-from-1x)
- [Development](#development)

## Overview

A county dataset moves through six steps. Each step is one command; the output of one is the input of the next.

| Step | Command | Input | Output |
| --- | --- | --- | --- |
| 1 | [`prepare`](#prepare) | A workflow and a date range, one JSON record or a request ZIP | A JSONL listing or a prepared ZIP with named captures |
| 2 | [`transform`](#transform) | A prepared ZIP and a handler package, or a ZIP with `seed.csv` | A ZIP of lexicon data-group files |
| 3 | [`validate`](#validate) | Property outputs, or a county CAR | A CSV of findings |
| 4 | [`hash`](#hash) | A directory of property outputs | Hashed ZIPs, a CSV of CIDs and a county CAR |
| 5 | [`export-tables`](#export-tables) | A county CAR | Parquet tables, `tables.json`, `tables.car` and an Atlas page entry |
| 6 | [`upload`](#upload) | A county CAR or a tables directory | The content on an IPFS node, verified |

## Installation

Choose one. Node is not needed.

**Download a binary.** Each release has one archive per platform, `elephant-cli-<target>.tar.gz`, and their sums in `SHA256SUMS`:

| Platform | `<target>` |
| --- | --- |
| Linux x86_64 | `x86_64-unknown-linux-gnu` |
| Linux arm64 | `aarch64-unknown-linux-gnu` |
| Linux x86_64, static | `x86_64-unknown-linux-musl` |
| Linux arm64, static | `aarch64-unknown-linux-musl` |
| macOS Apple silicon | `aarch64-apple-darwin` |

The `gnu` binaries need glibc 2.35 or newer (Ubuntu 22.04, Debian 12). The static ones need nothing from the system: use them on AWS Lambda, Amazon Linux, Alpine and older distributions.

Every commit on `main` is published for Linux as the pre-release `build-<commit>`, a few minutes after it lands. On a Mac, use a version 2 release. The newest commit:

```bash
target=x86_64-unknown-linux-gnu
commit=$(git ls-remote https://github.com/elephant-xyz/elephant-cli main | cut -f1)
curl -fsSL "https://github.com/elephant-xyz/elephant-cli/releases/download/build-$commit/elephant-cli-$target.tar.gz" | tar -xz
sudo mv elephant-cli /usr/local/bin/
elephant-cli --version
```

A version 2 release is a tag `v2.*` on the [releases page](https://github.com/elephant-xyz/elephant-cli/releases). `releases/latest` is the newest stable one; name a version or pre-release in the URL to pin it:

```bash
version=v2.12.0
curl -fsSL "https://github.com/elephant-xyz/elephant-cli/releases/download/$version/elephant-cli-$target.tar.gz" | tar -xz
```

**Build with cargo** (needs Rust 1.85 or newer, from <https://rustup.rs>):

```bash
cargo install --git https://github.com/elephant-xyz/elephant-cli --locked
```

To check for a newer stable v2 release, run [`elephant-cli update --check`](#update). Run `elephant-cli update` to install it.

`prepare list` and `prepare fetch` run with HTTP alone or [attach to a running browser](#attach-a-browser). A county source that [requires Camoucat](#sources-that-require-a-browser) starts it by itself.

### AWS Lambda

There is no library to import: a function in any language ships the static binary and runs it. There is no published layer either; put the binary in your own package.

1. Download the static archive for the function's architecture: `x86_64-unknown-linux-musl` for `x86_64`, `aarch64-unknown-linux-musl` for `arm64`.
2. Ship the binary with the function, in one of three ways:
   - In the deployment ZIP, next to the handler; it is then at `$LAMBDA_TASK_ROOT/elephant-cli`.
   - In a layer of your own, as `bin/elephant-cli`; Lambda puts `/opt/bin` on the `PATH`:

     ```bash
     version=v2.12.0                      # or build-<commit>
     target=aarch64-unknown-linux-musl   # for x86_64: x86_64-unknown-linux-musl
     mkdir bin
     curl -fsSL "https://github.com/elephant-xyz/elephant-cli/releases/download/$version/elephant-cli-$target.tar.gz" | tar -xz -C bin
     zip -r layer.zip bin
     aws lambda publish-layer-version --layer-name elephant-cli --zip-file fileb://layer.zip \
       --compatible-architectures arm64    # for x86_64: x86_64
     ```

   - In a container image: `COPY elephant-cli /usr/local/bin/`.
3. Set `ELEPHANT_SCHEMA_CACHE_DIR=/tmp/schema-cache`. Lambda can write to `/tmp` and reuse the [schema cache](#schema-cache) across invocations in the same execution environment. To use no network, ship a filled cache directory with the function, name it in the variable and set `ELEPHANT_OFFLINE=1`.
4. Keep inputs and outputs under `/tmp`, and size the function's ephemeral storage for them: a ZIP is unpacked there.
5. Run the command with `--json` and read the exit code and stdout, as described under [Conventions](#conventions):

   ```js
   import { execFile } from 'node:child_process';
   import { promisify } from 'node:util';
   const run = promisify(execFile);

   // in the deployment ZIP; from a layer or a container image it is on the PATH: 'elephant-cli'
   const cli = `${process.env.LAMBDA_TASK_ROOT}/elephant-cli`;

   export const handler = async () => {
     // maxBuffer: the document names every failed property, and Node stops the command at 1 MiB
     const { stdout } = await run(cli, ['--json', 'validate', '/tmp/transformed.zip', '--output-csv', '/tmp/errors.csv'], {
       maxBuffer: Infinity,
     }).catch((error) => {
       // exit 1, the input failed its checks: the JSON document is on the error's `stdout`.
       // Exit 2, the command could not run: the function fails
       if (error.code !== 1) throw error;
       return error;
     });
     return JSON.parse(stdout);
   };
   ```

## Conventions

Every command follows the same rules, so the CLI is easy to script and to drive from an agent.

- **stdout carries the result.** Without options it is a short text report. With `--json` it is exactly one JSON document.
- **stderr carries everything else**: warnings, per-item errors and the reason a command could not run.
- **Exit codes:** `0` success; `1` the input was checked and failed (validation findings, a property that could not be hashed); `2` the command could not run (bad arguments, unreadable input, network or browser failure).
- **Errors with `--json`:** when a command exits `2`, stdout holds `{"error": "<reason>"}`. `validate`, `transform` and, for the schema of a `--base-car`, `hash` add `"error_kind": "dependency_unavailable"` when the schema manifest, a schema or a linked block cannot be read from the cache or any gateway. That says nothing about the input: retry it. `hash` and `export-tables` add `"error_kind": "insufficient_disk_space"` when the [disk is too full](#disk-space).
- **Nothing prompts** and nothing needs a terminal. Only [`update`](#update) checks for new releases.
- **`--help` on every command** lists its options, modes and examples.

Global options, accepted before or after the command:

| Option | Description | Default |
| --- | --- | --- |
| `--json` | Print one JSON document describing the result on stdout instead of text. | Off |
| `--schema-cache <DIR>` | Directory holding the lexicon manifest and schemas, one `<cid>.json` per schema. Also `ELEPHANT_SCHEMA_CACHE_DIR`. | `~/.elephant-cli/schema-cache` |
| `--offline` | Fetch no schemas (one missing from the cache is an error) and keep `transform` handlers off the network. Also `ELEPHANT_OFFLINE=1`. | Off |

Examples of piping:

```bash
# Exit status alone
elephant-cli validate county.car --output-csv errors.csv && echo clean

# One field of the result
elephant-cli --json hash ./county-outputs --output-car county.car | jq -r .car.root

# The findings themselves on stdout (the report moves to stderr)
elephant-cli validate county.car --output-csv - | cut -d, -f4 | sort | uniq -c
```

### Disk space

`hash` and `export-tables` check the free space on the disks of `--output-car`, `--output-zip` and `--output`. They stop with exit code `2` when less than `--keep-free <BYTES>` would stay free. The default is `0`, so without the option they stop only when the disk is too small or full. The CSV and JSON files are small and not checked in advance, so a run that writes only a CSV does not use `--keep-free`.

- **Before reading records or writing**, `hash` compares the free space with an estimate from file sizes. The CAR needs at most the unpacked JSON files and source archives of the input plus the whole `--base-car`, uncompressed. With [`--compress-car`](#compressed-cars), sources and JSON count with their size in the input, compressed if that is a ZIP, and the base with the size of its file, or a tenth of it when it can [stay in place](#updates-in-place). `--output-zip` needs about the size of the inputs again. Outputs on one filesystem add up. An existing output does not count as free, because it stays until the new one is complete. The estimate can be too high, for example when the input replaces records of the baseline. It leaves out copies of a source that ends up in several shards.
- **`export-tables` has no estimate.** Tables take from under 1% to about a quarter of the CAR in published groups, and more with `--decode-source-documents`. It only checks that `--keep-free` is available before it starts.
- **While writing**, both commands check again about every 4 MiB, or with `--compress-car` every 1 MiB per core if that is more, and before they put the finished files in place, because other processes share the disk. A run can therefore take some megabytes of `--keep-free` before it stops.

With `--json`, stdout then holds the numbers in bytes. `needed_bytes` is the estimate plus `--keep-free`. It is left out when there is no estimate: for `export-tables`, and for a run that had already started to write the CAR. `available_bytes` is `0` when the system reports a full disk or a used-up quota.

```json
{"error":"insufficient disk space in /data: 104.9 GB needed (89.9 GB estimated, 15.0 GB to keep free), 60.2 GB available","error_kind":"insufficient_disk_space","needed_bytes":104900000000,"available_bytes":60200000000}
```

The run removes its own unfinished files. The inputs, `--base-car` and earlier outputs stay as they were. Hashed ZIPs, also those of a directory of properties, are put in place together after the CAR.

### Schema cache

`transform`, `validate`, `hash` and `export-tables` share the schemas in `--schema-cache`. When a command needs to look up a data-group label, it uses the Lexicon manifest in `manifest.json`. A label matches its manifest key with spaces or `_`, ignoring stray leading or trailing spaces in the lexicon label: publication `HOA` finds the lexicon's `"HOA "` (key `HOA_`), and `transform` writes the root `label` exactly as the group schema spells it. CAR validation and table export already have the schema CIDs in the CAR and skip this lookup.

Processes using the same directory and manifest URL share one check every **15 minutes** by default. To change the interval, set `ELEPHANT_SCHEMA_REFRESH_MINUTES` to a whole number of minutes. Use `0` to check on every run. For example, these commands share a five-minute interval.

```bash
export ELEPHANT_SCHEMA_REFRESH_MINUTES=5
elephant-cli transform --input-zip prepared.zip --transform-zip handler.zip --output-zip transformed.zip
elephant-cli validate transformed.zip --output-csv errors.csv
```

One process refreshes at a time. `manifest.meta.json` records the last attempt and last successful check in Unix seconds, the ETag when available, and hashes of the URL and manifest bytes. On expiry, the CLI sends the ETag in `If-None-Match`. HTTP `304` verifies the existing copy again. If the CLI cannot lock or write the cache, it warns and still uses a successful response for the current run.

If a check times out or returns a transient error such as HTTP `502`, the CLI warns on stderr and uses the verified copy for up to **24 hours from the last success**. It waits one minute before retrying. The 24-hour limit also applies to longer refresh intervals. A missing, damaged, unverified or over-age copy requires an immediate successful check. Invalid responses and permanent errors fail the lookup.

A local path in `ELEPHANT_SCHEMA_MANIFEST_URL` is read on every online run that needs the manifest. The CLI saves a valid copy for offline use. With `--offline`, the CLI reads only the cache, regardless of age, and needs no write access. Older caches without verification metadata still work offline.

`prepare` (except `prepare --plan` and `prepare assemble`), `upload` and `update` reject `--schema-cache` and `--offline` on the command line and ignore their environment variables. `prepare --plan` and `prepare assemble` accept `--offline` for cached county configurations and reject `--schema-cache`.

## Workflow

```text
input.zip ─prepare──▶ prepared.zip ──transform──▶ transformed.zip
                                                        │
              one ZIP or folder per input ◀──────────┘
                             │
                         validate ──▶ errors.csv
                             │
                           hash ──▶ county.car, hash.csv, hashed ZIPs
                             │
                         validate county.car ──▶ car-errors.csv
                             │
                      export-tables ──▶ tables/, tables.json, tables.car, Atlas page
                             │
                          upload ──▶ IPFS node, read back through a gateway
```

## Commands

### prepare

Plan a county manifest into the minimal dependency graph for selected data groups, or run one workflow for an inclusive date range or a single record. Each command exits after writing its result. The caller chooses which records to fetch and when to retry. Neither starts a worker, and they start a browser only for a source that [requires one](#sources-that-require-a-browser).

#### Plan a county manifest

Resolve a county's v1 `manifest.yaml` in `elephant-xyz/cli-configurations` (or a local checkout via `ELEPHANT_CLI_CONFIGURATIONS`) into only the transitive `sources`, `datasets`, `transforms` and `publications` needed for the requested data groups. Planning validates the manifest and checks that all referenced handlers exist, without executing handlers or fetching source pages.

```bash
elephant-cli prepare --plan --state AZ --county Pinal --data-group County --data-group Tax --json
elephant-cli --json prepare --plan --state ca --county "san diego" --data-group "Property Improvement"
```

- **Required inputs:** `--plan`, `--state <STATE>`, `--county <COUNTY>` and at least one `--data-group <LABEL>` (repeatable on `--plan` only).
- **Outputs:** A text summary, or with `--json` (before `prepare` or after `--plan`) one JSON document containing `command` (`"prepare"`), `operation` (`"plan"`), canonical `input` (`{ state, county, data_groups }`), `config_commit` (the full 40-hex commit SHA, or `null` for a local `ELEPHANT_CLI_CONFIGURATIONS` checkout), `version` (`1`), the pruned `sources`, `datasets`, `transforms` and `publications` maps in manifest shape, and optional `publication_identities` (mapping each selected canonical publication label that declares identity fields in `manifest.yaml` to its ordered nonempty array of distinct case-sensitive `[A-Za-z0-9_]{1,128}` field names; omitted when no selected data group declares one). `publication_priority` maps each selected label that declares a [publication priority](#publication-priority) to its ordered entries with `transform`, `hosts` and optional `path`, preferred first, and is omitted in the same way.
- **Matching and determinism:** `--state` and `--county` match folder names case-insensitively with spaces or `_`. Repeated or aliased `--data-group` selectors (case, spaces or `_`) are deduplicated into canonical sorted publication names; unknown, empty or malformed data groups exit `2`.
- **Offline and pinning:** Pin one revision with `ELEPHANT_CLI_CONFIGURATIONS_REF`; add `--offline` (or `ELEPHANT_OFFLINE=1`) to read only the cached revision with no network call.

| Option | Description |
| --- | --- |
| `--plan` | Resolve the county manifest into the pruned dependency graph for the requested data groups. Conflicts with execution options and `list`/`fetch`. |
| `--state <STATE>` | State folder of the county manifest (such as `AZ`). Required with `--plan`. |
| `--county <COUNTY>` | County folder of the county manifest (such as `Pinal` or `"san diego"`). Required with `--plan`. |
| `--data-group <LABEL>` | Publication data group to include (such as `County` or `"Sales History"`). Repeatable; at least one is required with `--plan`. |
| `--offline` | Read only the cached configuration revision (`ELEPHANT_OFFLINE=1` also enables this). |
| `--json` | Print one JSON plan document on stdout. Place before `prepare` or after `--plan`. |

#### List and fetch records

```bash
# Search one date range. Each line in rows.jsonl is an independent record.
elephant-cli prepare list --prepare-zip workflow.zip \
  --from 2026-01-01 --to 2026-01-31 --output-jsonl rows.jsonl --json

# Choose one record from a nonempty result.
sed -n '1p' rows.jsonl > record.json
elephant-cli prepare fetch --prepare-zip workflow.zip \
  --input record.json --output-zip prepared.zip --json

# Alternatively, start with a request ZIP containing only source_http_request.json.
elephant-cli prepare fetch --prepare-zip workflow.zip \
  --input request.zip --output-zip prepared.zip --json

# Use a transform handler to build a standalone County group from either result.
elephant-cli transform --input-zip prepared.zip --transform-zip handler.zip \
  --data-group County --embed-captures --output-zip county.zip
elephant-cli validate county.zip
elephant-cli hash county.zip --output-car county.car
elephant-cli validate county.car
```

- `list` takes two calendar dates in `YYYY-MM-DD` format. It writes one JSON object per line to `--output-jsonl`. If a row includes `request_identifier`, supply it as a string. An empty file is a valid result. With `--json`, check `count` (rows written), `portal_total`, `listed_count`, `truncated` and `gaps` before treating a range as complete. The workflow reports coverage and handles pagination.
- `fetch` takes a file containing one JSON object or a request ZIP. Parcel and address records are optional. The prepared ZIP can feed a [standalone data group](#standalone-data-groups) such as County or Mortgage. Include a Seed data group in the transformed input to hash it as a property.
- The CLI keeps the input ZIP's files, adds the new files under `captures/` and extends `captures.json`. It rejects a capture that would overwrite an existing name or path. Each capture records its own request. For a single capture with no prior manifest or request file, the CLI also writes `source_http_request.json`.
- The output file is replaced only on success. A failed workflow leaves an existing result intact. Browser actions and HTTP requests can still have side effects. With `--json`, stdout holds one report and workflow logs go to stderr. An HTTP 429 stops the workflow with `error_kind` set to `rate_limited` and, when available, `retry_after_seconds` or the original `retry_after` date. When a workflow fails right after the site answered with another HTTP error, such as 403, `http_status` holds that status. A deadline failure reports `timeout`.

Both commands accept these options.

| Option | Description |
| --- | --- |
| `--prepare-zip <PATH>` | A ZIP with a self-contained `handler.js` at its root. Required unless `--state` is given. |
| `--state <STATE>` | Run a cli-configurations [county workflow](#county-scripts): either a county manifest v1 source at `states/<STATE>/<County>/sources/<id>/prepare` (with `--county` and `--source <ID>`, no `--data-group`), or a legacy 4-flag script at `states/<STATE>/<County>/<Data_group>/<source>/prepare` (with `--county`, `--data-group` and `--source <HOST>`). Conflicts with `--prepare-zip`. |
| `--county <COUNTY>` | With `--state`: the county folder, such as `Pinal` or `Bexar`. |
| `--data-group <LABEL>` | With `--state`: the legacy data group folder, such as `Property_Improvement` (spaces work too). Omit when selecting a manifest source ID. |
| `--source <ID_OR_HOST>` | With `--state`: a manifest source ID (such as `assessor`, without `--data-group`; `list` requires mode `list`, `fetch` accepts `direct`, `list` or `bulk`) or a legacy source hostname (such as `aca-prod.accela.com`, with `--data-group`). |
| `--params <PATH>` | JSON object passed to the workflow. Defaults to `{}`. |
| `--cdp-url <WS_URL>` | Attach to the browser-level Chrome DevTools Protocol WebSocket. |
| `--bidi-url <WS_URL>` | Attach to an existing WebDriver BiDi session WebSocket. |
| `--target-id <ID>` | Reuse an existing CDP target or BiDi browsing context and leave it open. Requires one endpoint. |
| `--timeout-ms <N>` | Workflow deadline in milliseconds. Defaults to `300000`. |
| `--source-proxy <URL>` | Manifest sources only (without `--prepare-zip`, `--data-group`, `--cdp-url`, `--bidi-url`, or `--target-id`): route this invocation's acquisition HTTP(S) traffic (`tools.http.*` and `tools.capture.download`, or the [required browser](#sources-that-require-a-browser)) through a local SOCKS5 tunnel at exact `socks5://127.0.0.1:<port>` (decimal port `1..65535`, no leading zero, userinfo, path, or extra components) with proxy-side DNS. Does not mutate ambient proxy environment variables or proxy `cli-configurations` retrieval. Fails closed with no direct fallback or `NO_PROXY` bypass. |
| `--json` | Print a JSON report with `command`, `operation`, `input` and the result or error. Place this flag before `prepare` or after `list` or `fetch`. |

Each input ZIP can have up to 256 entries and at most 64 MiB of data both compressed and expanded. Use regular files with unique relative paths.

#### Assemble datasets offline

Compose prepared source archives for a county manifest v1 dataset that declares an explicit `assemble` handler (`states/<ST>/<County>/assemblers/<id>/handler.js`) into deterministic, single-record prepared ZIPs usable directly by `transform --embed-captures --offline`, plus a streaming `index.jsonl`. Single-source passthrough datasets (no `assemble` field) bypass this command and are rejected if passed to `prepare assemble`.

```bash
elephant-cli prepare assemble \
  --state FL --county Duval --dataset parcel_roll_sales \
  --inputs inputs.json --output ./assembled --offline --json
```

- **Required inputs:** `--state <STATE>`, `--county <COUNTY>`, `--dataset <ID>` (must declare `assemble` in `manifest.yaml`), `--inputs <PATH>` (strict `version: 1` JSON declaring one or more prepared ZIPs per dataset source), and `--output <DIR>`.
- **Outputs:** Stages `<output>/index.jsonl` (one JSON record per line with string `record_key`, safe relative `archive` path `records/<2-hex>/<sha256(record_key)>.zip`, `archive_sha256`, `captures`, and contributing `sources`) and one deterministic prepared ZIP per record (every emitted capture requires a valid same-input originating `source_http_request`). Stdout stays bounded: a short text summary, or with `--json` one JSON object containing `command`, `operation` (`"assemble"`), `input`, `config_commit`, `script`, `output_dir`, `index`, `count`, and `sources`.
- **Offline and sandboxed:** Handler execution is strictly offline with no browser, no schema or network fetch, no `fs`/`http`/`https`/`vm`/`ocr`/`units` ambient modules, and no external JS filesystem access. Pass `--offline` (or `ELEPHANT_OFFLINE=1`) so the `cli-configurations` lookup also reads only the local cache without contacting GitHub. Large captures and nested compressed ZIP/gzip members are accessed through bounded disk-backed streaming readers (`tools.listZipMembers`, `tools.openLines`, `tools.openChunks`) and host-managed disk spill buckets (`tools.createSpillStore`).
- **Safe publication & retries:** Output is staged into a sibling temporary directory and published via a single atomic `rename` when `--output` does not exist yet (or is an empty directory on POSIX). Existing non-empty `--output` directories are never recursively deleted or overwritten: they succeed (`exit 0`) only if the full tree (with no symlinks or extra files at any depth) is byte-for-byte identical to the staged output; differing outputs, concurrent modifications, or unrelated directories fail closed (`exit 2`) leaving existing files untouched (use a clean destination directory for changed outputs). Any invalid input (`exit 1`, `error_kind: "invalid_input"`), handler error, duplicate `record_key`, malformed/unattributed capture, or timeout (`exit 2`, `error_kind: "workflow_failed"` or `"timeout"`) leaves any existing `--output` directory untouched.

| Option | Description |
| --- | --- |
| `--state <STATE>` | State folder of the county manifest (such as `FL` or `CA`). |
| `--county <COUNTY>` | County folder of the county manifest (such as `Duval` or `"san diego"`). |
| `--dataset <ID>` | Manifest dataset ID with an explicit `assemble` handler. |
| `--inputs <PATH>` | Strict JSON inputs manifest (`version: 1`) listing prepared archives for every source of the dataset. |
| `--output <DIR>` | Clean destination directory for `index.jsonl` and `records/<aa>/<sha256>.zip` (or identical retry target). |
| `--params <PATH>` | Optional JSON object file passed to the assembler as `params`. Defaults to `{}`. |
| `--timeout-ms <N>` | Assembly deadline in milliseconds. Defaults to `300000`. |
| `--offline` | Read only the cached configuration revision (`ELEPHANT_OFFLINE=1` also enables this). |
| `--json` | Print one bounded JSON report on stdout. Place before `prepare` or after `assemble`. |

See [`docs/prepare-assemble.md`](docs/prepare-assemble.md) for the complete `--inputs` schema, county JS assembler API, streaming/spill examples, output provenance contract, edge behaviors, and limitations.

#### Write a prepare workflow

Export the function for each operation you need. This example assumes the search API returns a JSON array of objects with a `url` field. Replace the example endpoint and adapt the row mapping to your source.

```js
export async function list({ from, to, tools }) {
  const response = await tools.http.get(
    `https://county.example.com/records?from=${from}&to=${to}`
  );
  if (response.status !== 200) throw Error(`Search failed with HTTP ${response.status}`);
  return response.json();
}

export async function fetch({ input, tools }) {
  const response = await tools.http.get(input.url);
  await tools.capture.save('detail', response);
}
```

Save this as `handler.js` and run `zip workflow.zip handler.js`. The CLI runs the script in QuickJS. Bundle any local helpers into that file. Run only trusted workflows with access to your network or browser.

- `list({ from, to, params, tools })` returns an array or an object with `rows` and optional `portal_total`, `listed_count`, `truncated` and `gaps` (an array of strings). Counts default to `null`, `truncated` to `false` and `gaps` to `[]`. The CLI also accepts `portalTotal` and `listedCount`.
- `fetch({ input, params, tools })` receives a JSON record directly. For a ZIP it receives `parcel`, `address`, `property`, `request_identifier`, `source_http_request` and `url`. Missing fields are `null`. Supply identifiers as strings.
- A ZIP containing just `source_http_request.json` is enough. The CLI checks that file first, then the request in the parcel, then the address. Use `await tools.http.request(input.source_http_request)` to replay it. A workflow can also build the request from a parcel or address alone. Both ZIP interfaces use the same [record names and identifier priority](#legacy-zip-and-csv-usage). When either record is missing, the CLI moves an identifier from the request file into the manifest and keeps the request separate.
- `tools.http.get(url)` and `tools.http.request({ url, method, headers, multiValueQueryString, json, body })` support GET and POST. For POST supply either `json` or a string `body`. An `application/json` POST must contain an object or array. The CLI validates it before sending and records it as `json` in the Capture Manifest. For both HTTP and browser JSON POSTs, send large identifiers as strings. Numbers outside JavaScript's safe integer range (±9,007,199,254,740,991) are rejected to avoid recording a different identifier. Responses expose `status`, `headers`, `body` (bytes), `text()` and `json()`. Cookies persist within one invocation and are separate from browser cookies. Redirects are returned to the workflow. Use `tools.cheerio.load(response.text())` to parse HTML and `tools.logger.info(...)` to log.
- A fetch must save at least one capture. Use `await tools.capture.save(name, response)` for a successful HTTP response. Names must be unique and use lowercase letters, digits and single hyphens between words. The CLI preserves response bytes. Request URLs, query parameters, POST bodies and input ZIP files can contain sensitive data. Review them before publishing.
- **Bulk streaming downloads (`mode: bulk` only):** In a county manifest v1 source declared with `mode: bulk` during `prepare fetch`, `await tools.capture.download(name, { url })` streams a single HTTP(S) `GET` directly to disk in Rust and into the output ZIP with bounded memory (no JavaScript body transfer). For official public ASP.NET WebForms downloads that stream a ZIP on form postback (such as `https://downloads.hcpafl.org/Default.aspx`), `await tools.capture.download(name, { url, postback: { target, filename } })` validates exact keys, `$`-separated ASCII ASP.NET control identifier components in `target`, and a safe `.zip` basename in `filename`, then sends one `application/x-www-form-urlencoded` `POST` with body `__EVENTTARGET=<encoded target>&__EVENTARGUMENT=` (no `__VIEWSTATE`, hidden fields, or manual transport knobs). Both POST variants require an unambiguous matching `Content-Disposition` `attachment` filename, a binary/ZIP media type (`application/octet-stream`, `application/zip`, `application/x-zip-compressed`, or `application/x-zip`), and a complete valid non-empty ZIP archive (including central directory, entry bounds, and no leading/trailing garbage) before persisting. All variants reject manual `method`, `headers`, `body`, credentials, fragments, redirects, and extra options, reuse the acquisition HTTP agent (including `--source-proxy` and in-invocation cookies), enforce the workflow deadline including body streaming, latch HTTP `429` rate limits, require HTTP 200 without `Content-Range`, reject empty or truncated bodies without leaving partial files or clobbering existing outputs, and allow up to **2 GiB** (`2,147,483,648` bytes) total decoded bytes per `prepare fetch` invocation (fitting within standard ZIP32 and single-PUT object storage limits). Each call resolves to `undefined` after saving one named capture with exact bytes, its response media type in `content_type`, and its originating `request` (`GET` with optional `multiValueQueryString`, or `POST` with `headers: { "content-type": "application/x-www-form-urlencoded" }` and exact form `body`, without cookies or hidden fields); a handler may save multiple independent captures. Calls outside manifest `mode: bulk` `prepare fetch` are rejected by the host, and ordinary `tools.http` / `tools.page.fetch` calls keep their 64 MiB limit.
- **Public catalog forms.** When a portal selects a ZIP by form fields, use `form` instead of `postback`. This example sends one URL-encoded POST with the two public selectors and streams the matching ZIP without a browser. The CLI identifies itself in the User-Agent. Use 1–16 fields with names of up to 64 ASCII letters, digits, underscores or hyphens, starting with a letter. Values must be nonempty strings of at most 256 bytes without control characters. The exact encoded body becomes part of the saved request. Never supply secrets, session values or personal information.

  ```js
  export async function fetch({ tools }) {
    await tools.capture.download('property-info', {
      url: 'https://www.pcpao.gov/dal/databasefile/downloadDatabaseFile',
      form: {
        fields: { hdn_tbl_name: 'RP_PROPERTY_INFO', hdn_ftype: 'csv' },
        filename: 'RP_PROPERTY_INFO_csv.zip'
      }
    });
  }
  ```

- When you run [transform](#transform) with `--embed-captures`, the CLI links each document to its recorded request unless the handler already linked it. Use text or PDF captures for embedding. Other binary files can be read with `readCaptureBytes`.

#### Attach a browser

Pass one `ws://` endpoint to either operation to supply `tools.page`. Without an endpoint the CLI omits `page` from `tools`. The CLI opens a temporary tab and closes it on completion unless you supply `--target-id`. The caller owns the browser and its session.

```bash
elephant-cli prepare fetch --prepare-zip browser.zip --input request.zip \
  --output-zip prepared.zip --cdp-url "$CDP_WS_URL"
```

The CLI keeps the browser's JavaScript settings. Both operations can use the page methods below. Only `fetch` can save captures. This workflow submits a search form, waits for the result, then downloads a scan with the browser session's cookies.

```js
export async function fetch({ input, tools: { page, capture } }) {
  await page.goto(input.url);
  await page.waitForSelector('#search');
  await page.submitForm('#search', {
    fields: { parcel: input.request_identifier },
    submitter: '#search-button',
  });
  await page.waitForSelector('#details img');
  await capture.html('property-detail');
  const url = await page.evaluate(() => document.querySelector('#details img').src);
  await capture.save('page-0001', await page.fetch(url));
  await capture.save('viewer', await page.screenshot());
}
```

| Method on `tools.page` | Behavior |
| --- | --- |
| `goto(url, { timeoutMs, waitForWebSocket } = {})` | Navigate and wait for the document to load. Returns the final document response, or `null` when there is no document response, such as a fragment change. An optional positive timeout covers navigation and WebSocket readiness together. |
| `url()`, `content()` | Read the current URL synchronously or await the rendered HTML. |
| `evaluate(fn, ...args)` | Run a function in the page with JSON arguments and await its result. A string with arguments is called as a function. A string alone is evaluated as written and must be a single expression on BiDi. |
| `waitForSelector(selector)`, `click(selector)` | Wait for a matching element or click the first match. Use CSS selectors. |
| `fill(selector, value)` | Set an editable input, textarea or select and dispatch `input` and `change`. If the browser clears or changes the requested value, the call fails. Use `click` for checkboxes and radio buttons. |
| `submitForm(selector, { fields, submitter } = {})` | Fill named controls in the existing form, preserve other fields such as generated tokens and call native `requestSubmit`. An optional CSS selector chooses the submit button. The CLI rechecks requested values after change handlers run. Validation or a submit handler can stop submission. Wait separately for the result. |
| `fetch(url, { method, headers, body } = {})` | Fetch a relative or absolute URL in the tab. Browser cookie and cross-origin rules apply. Redirects fail. Defaults to GET. POST takes a string body and defaults to `application/x-www-form-urlencoded`. Use a JSON object or array encoded as a string for `application/json`. The decoded response limit is 64 MiB. |
| `screenshot()` | Return the visible viewport as PNG bytes. Pass the result directly to `capture.save` to record it with the page URL. |

For `fill` and `submitForm`, pass strings, finite numbers or booleans. Missing values such as an undefined parcel identifier fail before the page changes. Use an empty string to clear a text field. Each select takes one value, including multi-select controls.

Like `tools.http.request`, `goto` and `page.fetch` return `url`, `status`, lowercase `headers`, `body` (bytes), `text()` and `json()`. An HTTP 429 from any of these calls stops the workflow, even if the handler catches the error. A 204 or 205 has an empty body. Chrome can return navigation text re-encoded as UTF-8. Use `page.fetch` when the original character encoding matters. If the browser cannot provide the navigation body, for example on BiDi versions without network data collectors, reading or saving that body fails. You can still use `page.content()` or `capture.html` for the rendered page. Browser captures require an HTTP or HTTPS source URL. You can read a temporary `blob:` response in the handler, but cannot save it as a source request. PNG and JPEG captures use `.png` and `.jpg`. Review captures for sensitive data before sharing them.

**WebSocket messages (CDP only)**

Pass `waitForWebSocket: true` to `goto` to wait for socket creation, or `'frame'` to wait for a text message from the server. The default is `false`. Readiness waits have a 120-second default from the start of navigation and are skipped on HTTP errors and on 204 or 205 responses. All waits are bounded by the workflow deadline. BiDi rejects WebSocket observation, including readiness options, before navigating.

```js
await page.goto(url, { waitForWebSocket: 'frame', timeoutMs: 30000 });
const { lastSeq } = await page.websocketFrames();
await page.click('#next');
const reply = await page.waitForWebSocketFrame(
  frame => frame.direction === 'received' && frame.payload.includes('results'),
  { since: lastSeq, timeoutMs: 10000 },
);
```

- `websocketFrames({ since } = {})` returns `{ urls, frames, lastSeq }`. Each text frame has `seq`, `url`, `direction` (`sent` or `received`), `payload` and `timestamp` (observation time in Unix milliseconds). Binary frames are ignored.
- `waitForWebSocketFrame(predicate, { since, timeoutMs } = {})` checks buffered and incoming frames until the synchronous predicate matches. The default timeout is 60 seconds. Both methods read frames with sequence numbers greater than `since` (default 0).
- Observation starts at attachment. Each `goto` clears the message history and keeps sequence numbers increasing. A new document drops the previous sockets. A fragment change keeps them. The CLI tracks the last 128 socket creations and retains the newest 2,000 text frames within 8 MiB of URLs and payloads. Oversized frames are skipped.

#### Sources that require a browser

A county manifest v1 source can require Camoucat. `list` and `fetch` then start it themselves and supply `tools.page`:

```yaml
sources:
  monthly_reports:
    mode: list
    host: www.example.org
    browser: {required: true, engine: camoucat}
```

`browser` is optional. When present, both fields are required and these are their only values. `prepare --plan --json` and the `script` of a report include it as written. The manifest holds no paths or proxies: the machine names a Python interpreter that has the `camoucat` package and its browser build installed.

```bash
export ELEPHANT_CAMOUCAT_PYTHON=/opt/camoucat-venv/bin/python
elephant-cli prepare list --state AZ --county Pinal --source monthly_reports \
  --from 2026-10-01 --to 2026-10-31 --output-jsonl rows.jsonl --json
```

- Each invocation, and each `serve` request, gets one new headless session without a stored profile. It ends with the invocation, also after a failure, a timeout or a killed CLI.
- `tools.page` has the methods [above](#attach-a-browser), WebSocket messages included. A string passed alone to `evaluate` must be a single expression.
- All of the source's traffic goes through the browser: `tools.http` and `tools.capture.download` fail. Use `page.fetch` for downloads of up to 64 MiB.
- `--source-proxy` becomes the browser's proxy, with proxy-side DNS and WebRTC off. `--cdp-url` and `--bidi-url` are rejected.
- If Camoucat cannot start, the command exits `2` with `error_kind` set to `browser_unavailable` before the handler runs. There is no fallback to HTTP or another browser, and nothing is downloaded.
- `assemble` and `transform` never need the browser.

#### Legacy ZIP and CSV usage

The original `prepare` syntax adds fetched content to a request ZIP or processes rows from a CSV. It uses HTTP alone; to drive a browser, use [`list` or `fetch`](#attach-a-browser). For a file named `list` or `fetch`, use `./list` or `./fetch` to distinguish it from the subcommand.

**Required inputs**

- A ZIP containing `source_http_request.json`. A request such as `{"method":"GET","url":"https://example.com/records"}` is enough.
- The ZIP can also supply the request inside `parcel.json`, `property_seed.json`, `address.json` or `unnormalized_address.json`. A standalone request takes priority. Parcel and address records are optional.
- Or `--input-csv`: a CSV with a `request_identifier` column, together with `--multi-request-flow-file`.
- `--output-zip`.

For ZIP inputs, an identifier is optional unless a flow template uses it. `prepare` checks these fields in order and uses the first nonempty string it finds.

1. The parcel's `request_identifier`, `parcel_identifier` or `parcel_id`.
2. The `request_identifier` in `source_http_request.json` if either parcel or address is missing.
3. The address's `request_identifier`.

**Mechanisms.** The first one that applies answers the request:

| Order | Applies when | What it does | File written |
| --- | --- | --- | --- |
| 1 | `--multi-request-flow-file` | Sends every request of the flow and gathers the answers under their keys. | `<request_identifier>.json` |
| 2 | The address names `Orange` as `county_name` or `county_jurisdiction` and an identifier is available | Walks the Orange County, FL property appraiser API. | `<request_identifier>.json` |
| 3 | Otherwise | Sends the request as one HTTP request and keeps the content as received. | `<request_identifier>.html` or `.json` |

**Outputs**

- The output ZIP contains the input files and the fetched content. The output filename uses the request identifier, falling back to `capture` when none is supplied.
- When either the parcel or address record is absent, `prepare` saves the full request in `source_http_request.json` and lists the fetched file in `captures.json` under the name `capture`. Existing capture names must be distinct from `capture`. A Transform v2 handler reads it with `await readCapture('capture')`. An optional `request_identifier` in the standalone request moves to the manifest.

**Options**

| Option | Description | Default |
| --- | --- | --- |
| `[INPUT_ZIP]` | ZIP containing a request and optional Seed records. | None |
| `--output-zip <PATH>` | ZIP to write. Required. | None |
| `--input-csv <PATH>` | A CSV with a `request_identifier` column; one output file per row, answered by the multi-request flow. | None |
| `--multi-request-flow-file <PATH>` | A multi-request flow (JSON). | None |

**Multi-request flow.** A JSON file listing requests. `{{=it.request_identifier}}` in any string is replaced by the request identifier. Nothing else of the doT template language is filled; another `{{=...}}` expression is an error:

```json
{
  "requests": [
    {
      "key": "Sales",
      "request": {
        "method": "GET",
        "url": "https://county.example.com/api/sales",
        "multiValueQueryString": { "parid": ["{{=it.request_identifier}}"] }
      }
    }
  ]
}
```

**Examples**

```bash
# One HTTP request
elephant-cli prepare request.zip --output-zip prepared.zip

# Many parcels through a multi-request flow
elephant-cli prepare --input-csv parcels.csv --multi-request-flow-file flow.json --output-zip prepared.zip
```

### transform

**Purpose**

Turn prepared captures into lexicon data-group files, or build a Seed data group from a CSV.

**Required inputs**

- For a handler, pass the prepared ZIP as `--input-zip`. Select a [county script](#county-scripts) or pass a ZIP with `handler.js` at its root as `--transform-zip`. The prepared ZIP must contain `captures.json` and the files the handler reads. Missing `address.json` or `parcel.json` gives the handler `null` for `input.address` or `input.parcel` respectively. A particular handler or schema may still need these records.
- For Seed records, pass a ZIP containing `seed.csv` as `--input-zip` and omit `--transform-zip`.

**Modes**

| Mode | Options | What happens |
| --- | --- | --- |
| Seed | `--input-zip` only | The first row of `seed.csv` becomes `address.json`, `parcel.json`, `unnormalized_address.json`, `property_seed.json`, `source_http_request.json`, `address_has_parcel.json` and the Seed data-group root. |
| Handler | `--transform-zip` or the [county script flags](#county-scripts) | `handler.js` reads captures with `readCapture(name)` (text) or `readCaptureBytes(name)` (raw bytes) and writes through `writeJson(name, value)` and `writeRelationship({ type, name, from, to })`. The CLI builds the data-group root from the relationships written. `map(capture, selector, { entity, field })` reads one value of a capture (see [Reading values with map](#reading-values-with-map)). |

**Where the JavaScript runs.** Handlers run on embedded QuickJS. The CLI provides a subset of Node's APIs.

- Modules: `fs` (the sync functions for reading, writing, listing and removing, and `fs/promises` with `readFile`, `writeFile`, `readdir`, `unlink`), `path`, `vm` (`runInNewContext`), `crypto` (`createHash('sha256')`), `http` and `https` (`get`), `cheerio`, [`ocr`](#reading-scanned-documents-ocr) (Apple silicon Macs only), and `units` (source-unit paths: `within`, `withinJson`, `path`, `jsonPath`; see [docs/source-units.md](docs/source-units.md)). CommonJS `require` and ES module `import` both work.
- Globals: `process` (`argv`, `env`, `cwd`, `exit`, `stdout`, `stderr`), `console`, `Buffer` (UTF-8 and hex, and `Buffer.from(text, 'base64')`), `setTimeout`, `clearTimeout`, and `URL` to read a URL's parts and `searchParams` (assigning to a part has no effect).
- `toLocaleString` on numbers and `localeCompare` give the answers Node gives for `en-US`. There is no `Intl` object, and the `toLocale...` methods of dates throw: build a date's text from its parts.
- File access is confined to the case-sensitive in-memory workspace (up to 65,536 entries and 1 GiB per input or handler ZIP, 1 GiB of logical file contents / 131,072 entries in memory, and 4,096-byte / 64-component paths; `statSync` on in-memory directories reports `size: 0`). Relative paths start in the unpacked handler package. Use `readCapture` or `readCaptureBytes` to read named captures.
- Network: `http.get` and `https.get` only, and nothing with `--offline`.
- Handlers have 120 seconds by default. Set `config.timeoutMs` to an integer from 1000 to 600000 to change the limit.

Other npm packages are not available. `tests/fixtures/transform/engine` holds the handlers that check these behaviours against Node.

**Outputs**

- The output ZIP with a `data/` directory: entity files, relationship files, and one `<schema CID>.json` root per data group.
- In handler mode the CLI builds the requested data-group root when there are relationships to index. You can [hash it independently](#standalone-data-groups). To associate it with a property, include a Seed data group in the same ZIP or directory before hashing.

**Options**

| Option | Description | Default |
| --- | --- | --- |
| `--input-zip <PATH>` | The prepared ZIP or a ZIP containing `seed.csv`. Required. | None |
| `--output-zip <PATH>` | ZIP to write. | `transformed-data.zip` |
| `--transform-zip <PATH>` | Transform v2 handler package. | None |
| `--state <STATE>` | Run a cli-configurations [county handler](#county-scripts) in place of `--transform-zip`: either a county manifest v1 handler at `states/<STATE>/<County>/transforms/<id>/handler.js` (with `--county` and `--transform <ID>`, no `--data-group` or `--source`), or a legacy 4-flag handler at `states/<STATE>/<County>/<Data_group>/<source>/transform` (with `--county`, `--data-group` and `--source`). | None |
| `--county <COUNTY>` | With `--state`: the county folder. | None |
| `--transform <ID>` | With `--state` and `--county`: the manifest transform ID (such as `property` or `permits_services1`). Runs under its single manifest-bound publication label; conflicts with `--data-group`, `--source`, `--transform-zip` and `--transform-version`. | None |
| `--source <HOST>` | With `--state`, `--county` and `--data-group`: the legacy source host folder. | None |
| `--transform-version <VERSION>` | Accepted for compatibility: `2`, with `--transform-zip`. | None |
| `--data-group <LABEL>` | Label of the data group a handler package or legacy 4-flag script builds; refused with `--transform` or without `--transform-zip`/`--state`. | `County` |
| `--embed-captures` | Write a [source archive](#embedding-source-captures), an individual `source_document` and a [work ledger](#work-ledgers) for each capture. Link each document to its source request. Requires `--transform-zip` or `--state`. | Off |
| `--validate` | Validate the staged data groups against the lexicon in memory before writing `--output-zip`, without writing a CSV. On failure, exits `1` without writing `--output-zip` (leaving any existing file intact) and reports structured findings under `--json`. | Off |

**In-memory validation (`--validate`).** When `--validate` is set, the CLI runs the same lexicon, relationship, unused-file, and source-archive checks as [`validate`](#validate) directly on the in-memory transform output before packing `--output-zip`, without writing an intermediate ZIP, an extracted workspace, or a findings CSV:

- **Valid output (exit `0`):** writes `--output-zip` as usual and adds `"input"` and `"validation": { "valid": true, "data_groups": <n>, "error_count": 0, "errors": [] }` to `--json` (and a `Validation:` line in text output).
- **Validation findings (exit `1`):** does not write `--output-zip` (any existing file at `--output-zip` stays untouched). With `--json`, `output_zip` and `files` are omitted, `input` and `input_zip` name the input ZIP, and `validation` contains `valid: false`, `data_groups`, `error_count`, and `errors` — each entry holding `property_cid`, `data_group_cid`, `file_path` (the filename inside `data/`), `error_path`, `error_message`, and `current_value`.
- **Cannot validate (exit `2`):** missing data-group roots or `.car` destinations fail closed with exit `2` without writing `--output-zip`; unavailable schemas or linked blocks fail closed with exit `2` and `error_kind: "dependency_unavailable"`.
- **Manifest outcomes:** explicit `skip`, `reject`, `block`, and `retry` decisions bypass validation and keep their existing JSON shape without a `validation` field.
- **Offline:** combine with `--offline` and `--schema-cache` (or `ELEPHANT_OFFLINE=1` / `ELEPHANT_SCHEMA_CACHE_DIR`) to validate strictly from cached schemas.

**Examples**

```bash
# Seed records from a seed.csv
elephant-cli transform --input-zip seed.zip --output-zip seed-records.zip

# A handler package with source archives and work ledgers
elephant-cli transform --input-zip prepared.zip --transform-zip handler.zip --embed-captures --output-zip transformed.zip

# A county manifest v1 transform handler with in-memory offline validation
elephant-cli transform --state AZ --county Pinal --transform property \
  --input-zip prepared.zip --embed-captures --offline --validate --output-zip county.zip

# A legacy 4-flag cli-configurations handler
elephant-cli transform --state FL --county Osceola --data-group County --source search.property-appraiser.org \
  --input-zip prepared.zip --output-zip county.zip
```

The CLI sends handler logs to stderr. On failure, it reports the reason and up to 60 lines from the end of the handler’s stderr. A timeout reports the time limit instead.

#### Manifest transform outcomes

County manifest v1 transforms (`--state --county --transform <ID>`) receive four host-provided outcome functions alongside `writeJson` and `writeRelationship`: `skip(reason)`, `reject(reason)`, `block(reason)`, and `retry(reason)`. Legacy 4-flag handlers and `--transform-zip` packages do not receive these functions.

| Function | JSON `outcome` | Meaning |
| --- | --- | --- |
| `skip(reason)` | `"skipped"` | Expected absence of publishable records after checking evidence (for example, no qualifying sale). |
| `reject(reason)` | `"rejected"` | Deterministic invalid record or missing/contradictory required evidence. |
| `block(reason)` | `"blocked"` | Handler or configuration incompatibility requiring intervention. |
| `retry(reason)` | `"retryable"` | Known temporary failure that may succeed on a later attempt. |

Each `reason` must be a single string matching `^[A-Z][A-Z0-9_]{0,63}$` with no free-form diagnostics, PII, or secrets.

```js
export async function handler({ readCapture, map, writeJson, writeRelationship, skip, reject }) {
  const detail = JSON.parse(await readCapture('parcel-detail'));
  if (!Array.isArray(detail?.sales)) return reject('MALFORMED_SALES_DATA');
  const parcel = map('parcel-detail', ['parcel_id'], { entity: 'property', field: 'parcel_identifier' });
  if (!parcel) return reject('NO_PARCEL_ID');
  if (detail.sales.length === 0) return skip('NO_QUALIFYING_SALE');

  const transferDate = map('parcel-detail', ['sales', 0, 'date'], {
    entity: 'sales_history',
    field: 'ownership_transfer_date',
  });
  if (!transferDate) return reject('MISSING_TRANSFER_DATE');

  await writeJson('property', { parcel_identifier: parcel });
  await writeJson('sales_history', { ownership_transfer_date: transferDate });
  await writeRelationship({
    type: 'property_has_sales_history',
    name: 'property_has_sales_history',
    from: 'property',
    to: 'sales_history',
  });
}
```

When a manifest transform emits a valid explicit outcome:

- The command exits `1` so callers never mistake a stale output ZIP for new output.
- No output ZIP is written, and any existing file at `--output-zip` is left untouched (even with `--embed-captures`).
- With `--json` (leading or trailing), stdout is exactly one JSON object with `command`, `mode`, `input_zip`, `script` (full manifest provenance), `outcome`, and `reason` — with no `error`, `files`, or `output_zip`:

```json
{
  "command": "transform",
  "mode": "handler",
  "input_zip": "prepared.zip",
  "script": {
    "transform": "sales",
    "dataset": "parcels",
    "data_group": "Sales History",
    "step": "transform",
    "state": "FL",
    "county": "Example",
    "repository": "elephant-xyz/cli-configurations",
    "commit": "1111111111111111111111111111111111111111",
    "path": "states/FL/Example/transforms/sales/handler.js",
    "sha256": "..."
  },
  "outcome": "skipped",
  "reason": "NO_QUALIFYING_SALE"
}
```

- Normal producing transforms remain exit `0` with `output_zip` and `files` and no `outcome` field.
- Misuse (malformed reason, extra arguments, conflicting or repeated outcomes, mixing `writeJson`/`writeRelationship` or direct output-directory mutations with an outcome, returning an object with an `outcome` field instead of calling a host helper, or throwing after an outcome) fails closed with exit `2` and leaves `--output-zip` untouched. Outcomes are never inferred from thrown errors, log lines, filenames, or plain returned objects.

#### Reading scanned documents (OCR)

**OCR requires macOS on Apple silicon** (`aarch64-apple-darwin`). The binary includes the reader. On Linux (including AWS Lambda), Intel Macs and other targets, calling `ocr()` throws an error. Handlers can still use `readCaptureBytes()` on every platform.

A `transform` handler can read a scanned PDF or image in one call.

```js
export async function handler({ readCaptureBytes, ocr, writeJson }) {
  const pages = ocr(readCaptureBytes('document')); // ['text of page 1', 'text of page 2', ...]
  const parcel = pages.join('\n').match(/Parcel Identification Number:\s*([0-9-]+)/)[1];
  await writeJson('parcel', { parcel_identifier: parcel });
}
```

- `readCaptureBytes(name)` returns the capture's bytes exactly as they are on disk, as a `Buffer`. `readCapture(name)` returns text, which breaks a PDF.
- `ocr(bytes)` returns the text of each page, in page order; a blank page is an empty string. It reads PDFs and PNG, JPEG, TIFF, GIF, BMP and WebP images. Other bytes, an HTML page for one, fail with an error naming the formats, never with empty text.
- `ocr(bytes, { engines: true })` returns each page's text as `{ vision, livetext }` or `{ vision }` if LiveText is unavailable for any page. This is the page shape the mortgage package's `record()` reads.
- `ocr(bytes, { pages: n })` reads only the first `n` pages (1 to 1000), or every page of a shorter document: a long PDF then costs what its first pages cost. The mortgage package reads its first 4 pages this way. It combines with `engines`.
- Limits: a document may have at most 1000 pages, unless `pages` asks for fewer. The CLI stops the reader at the handler's time limit (`config.timeoutMs`).
- Each document logs its page count, the seconds it took and the engines to stderr: `ocr: 10 pages in 15.80s (vision, livetext)`.

The reader uses Apple Vision and, when available, LiveText. It follows the mining node's reader (elephant-xyz/mining-node#7) and the reading order of the mortgage package's `orderPage`.

- LiveText is a private Apple API, so a macOS update can break it. When it fails on any page of a document, that document's pages carry Vision's text alone.
- A page is rendered at 300 dpi, or smaller so that its long side is at most 3300 pixels, a few pages at a time.
- Vision reads each page in two halves, top and bottom, that overlap by a few lines; each line is read once, from the half that holds it whole. On a whole page Vision can merge or leave out a block of dense text that it reads exactly in a smaller crop: on the standard 3010 mortgage form it often loses paragraph (E), with the loan amount and the maturity date. Reading two halves costs about a third more Vision time than one whole page. An image under 1000 pixels tall is read whole.
- Building elephant-cli for Apple silicon Macs compiles the reader with `swiftc`, which comes with the Xcode command-line tools that Rust on macOS already needs.

**Example.** [`examples/ocr`](examples/ocr) holds a handler that reads a two-page scanned mortgage and takes its parcel number out with a regex. `input.zip` and `handler.zip` are its `input/` and `handler/` zipped. From the repository root:

```bash
elephant-cli transform --input-zip examples/ocr/input.zip --transform-zip examples/ocr/handler.zip --output-zip ocr.zip
```

It prints each page the handler logged, then `ocr: 2 pages in <seconds>s`, and writes `data/parcel.json` with `"parcel_identifier": "012345-0000"`. To read another document, put it at `examples/ocr/input/captures/document.pdf` and zip the input again:

```bash
(cd examples/ocr/input && zip -qrX ../input.zip address.json parcel.json captures.json captures/document.pdf)
```

#### Reading values with map

A handler reads a value with `map` and says which field it fills:

```js
export async function handler({ input, map, writeJson, writeRelationship }) {
  const legal = map('property-detail', '#legal', { entity: 'property', field: 'property_legal_description_text' });
  const zoning = map('account', ['propertyCharacteristics', 0, 'zoning'], { entity: 'property', field: 'zoning' });
  await writeJson('property', { parcel_identifier: input.parcel.parcel_identifier, property_legal_description_text: legal, zoning });
  // ...
}
```

- `capture`: a capture name from `captures.json`.
- `selector`: a CSS selector for an HTML capture (the value is the selection's text, trimmed), or an array of keys
  from the root of a JSON capture (the value is what is there, `undefined` when a key is missing).
- `entity` is the exact name passed to `writeJson`, and `field` is a top-level key of that output. You can
  call `map` before writing it. With embedding enabled, a mapped unit whose target is missing fails the transform.
- The class defaults to the entity name without trailing numeric suffixes (`tax_2025_1` becomes `tax`).
  Supply `{ entity: 'site', class: 'lot', field: 'lot_area_sqft' }` for a custom name. The data group must
  declare the corresponding relationship, here `lot_has_work`.

#### Work ledgers

`transform --embed-captures` automatically writes one version 1 `work` entity per embedded document.
Use a current schema cache with the ledger version of `work`. Each mapped entity links to its ledger by
`<class>_has_work`. Each ledger links to its document by `work_has_source_document` and stores the document
CID that `hash` will produce after resolving the archive link. Without embedding, `map` only returns the value.

To get field coverage, replace direct reads of individual values with `map` as above. A CSS selection
records its nonblank source text nodes. A JSON selection records all scalar units under the selected key,
so select the leaf you use. Missing keys, empty strings and nulls contribute no paths. The CLI records
the target you declare, even if you later transform or discard the returned value. It cannot infer which
fields came from `readCapture`, `readCaptureBytes`, OCR or other direct reads.

Each ledger counts distinct [source-unit paths](docs/source-units.md) within its document.

| Count | Meaning |
| --- | --- |
| `extracted` | HTML or JSON units, including those the handler never reads |
| `retained` | Extracted units kept after stripping boilerplate. By default all are kept. |
| `mapped` | Paths selected by `map` for at least one output field, counted once across repeated reads, fields and entities |
| `mapped_retained` | Mapped paths that were retained |

Divide `mapped_retained` by `retained` for coverage when `retained` is positive. Direct reads alone leave
both mapping counts at zero. PDFs and other formats without a unit extractor get an empty ledger.
With zero retained units, coverage is undefined.

If extraction or encoding fails (for example, malformed JSON or a path tree over 124 levels deep),
a document without mappings or strip records gets an empty ledger and a warning on stderr.
The transform fails if it would lose mappings or strip records.

The ledger's `labels` group sorted entity CIDs and field columns by class. A field cell holds a path ID,
several IDs, or null for an entity with no mapping to that field. IDs start at zero in UTF-8 byte order
over the paths expanded from `paths` and `shapes`. See [source units](docs/source-units.md#work-ledgers)
for the encoding and how to supply strip results.

The CLI owns `work_ledger_<n>` and its relationship outputs. Remove manual ledger writes for embedded
documents. Rebuilding a group with ledgers changes its CID and adds to the 2 MiB packed group limit.
Existing CARs and uploads stay unchanged.

#### Embedding source captures

Use `transform --embed-captures` with a packaged or [county handler](#county-scripts) to keep the original source bytes
with the data. The CLI reads the captures listed in `captures.json` and gives the handler
each document's entity stem through `input.capture_documents`. It adds
`source_http_request_has_source_document` relationships for documents the handler left unlinked.

Each capture gets one `source_document` and one adjacent `.tar.gz` file, even for a small
text file or a multi-page PDF. The document keeps the capture name and original MIME type.
For example, the transformed ZIP can contain this record and `source_document_mortgage.tar.gz`.

```json
{
  "name": "mortgage",
  "scope": "individual",
  "content_type": "application/pdf",
  "content_encoding": "tar.gz",
  "content": {"/": "./source_document_mortgage.tar.gz"}
}
```

Each archive contains just one regular file. A PDF extracts as `document.pdf`. JSON named
`receipt` or `receipt.json` extracts as `receipt.json`. Other captures extract as
`document.json`, `document.html`, `document.csv`, `document.tsv`, `document.xml` or
`document.txt`. The CLI fixes the filename, permissions, ownership and timestamps, so the
same bytes under the same member name give the same archive. A gateway may download it
under its CID. Save it with a `.tar.gz` suffix and extract it to get the named file.

Captures must be nonempty and at most 255 MiB each. The CLI limits the compressed file to
256 MiB. Every individual source must link to a `tar.gz` archive, including sources that
handlers write directly. The CLI rejects inline `identity`, `gzip` and `zstd`
content and the old multipart PDF format, even when an older schema permits them.
Shared county archives still use `scope: "archive"` with `archive_ipfs_url`.

To migrate, rerun `transform --embed-captures` on the original captures with the updated
Lexicon manifest, then `validate` and `hash`. Reassemble any split PDF before using it as
a capture. Expect new CIDs for the documents and the groups that reference them.

### validate

**Purpose:** check data groups or a county CAR against the lexicon. A Seed is optional.

**Required inputs**

- One ZIP or directory of data groups, or a batch directory whose children are ZIPs and directories (children starting with `.` or `__` are skipped, and two children with the same name stop the run); or a county CAR (any input ending in `.car`).

**What is checked for a ZIP or directory**

- Every data-group root (a JSON file holding exactly `label` and `relationships`) validates against the schema the lexicon manifest gives its label, following `{"/": "./file.json"}` links to relationship and entity files.
- For each embedded capture, the CLI checks the local archive and its single expected filename. It computes the UnixFS CID for schema validation in memory. A hashed ZIP supplies CID-named files for offline validation.
- Every JSON file is reached by a data group. A file that is not is reported as unused.
- A [packed](#packed-data-groups) data-group root (it also holds `entities`) is checked as the linked root it stands for, with the same findings and paths. Four more findings are about the packing itself: `entities` is not an object, an entity key is not the CID of its value, a `from` or `to` names no key of `entities`, and an entity no relationship names.

In linked data groups, every relationship reference and its `from` and `to` endpoints
must be IPLD links. Use `{"/":"./file.json"}` for local input and `{"/":"<cid>"}` for
blocks in a CAR. A bare CID string or an inline object fails validation. Packed groups
use inline relationships with string keys into their own `entities` map. When the
schema requires `source_http_request_has_source_document`, supply at least one link
from an HTTP request to its captured source document.

**What is checked for a county CAR**

Individual source documents in a CAR must be in DAG-JSON blocks so IPFS can follow their archive links. For each source archive, the CLI follows the UnixFS links, verifies the archive CID and checks the gzip stream and tar member as it does for a local file.

- **integrity:** every block's bytes hash to its CID.
- **root:** a single `DataGroupIndex` version 2 declares one schema CID, a positive record count and links to the shards. Legacy `CountyIndex` version 1 archives remain readable.
- **index:** every shard contains links to packed records. Their total must match `count`. The findings CSV identifies a record by its group CID in the historical `property_cid` column. Legacy shards still use `properties` with `property_cid` or `group_cid` and a `data_groups` map.
- **graph:** every link below the root is in the file.
- **lexicon:** every data-group root listed in a shard validates against the schema it is keyed by, with links resolved from the CAR. A [packed](#packed-data-groups) root is checked as for a property, its four packing findings included.
- **orphans:** every block is reachable from the root.

The CAR is read start to end twice and never indexed as a whole. Both the layout `hash --output-car` writes (a shard's blocks right before the shard block) and a gateway export (`?format=car`: a shard's blocks right after it) are checked this way. A CAR laid out some other way gets the same findings, but the whole file is indexed in memory and the report says how many blocks were looked up by CID.

**Outputs**

- `--output-csv`: one row per finding, with the columns `property_cid,data_group_cid,file_path,error_path,error_message,currentValue,timestamp`. For a CAR, `file_path` holds the block CID and `error_path` the check name, or the JSON path for a schema error.
- stdout: the report. For a directory of properties it is `Properties processed: <n>, succeeded: <n>, failed: <n>`. For a CAR it lists root, blocks, properties, data groups validated and errors per check. With `--json`, a CAR report also includes `root` (and `expected_root` when `--expected-root` is set).
- Exit code `1` when anything was found.
- Exit code `2` with `error_kind` set to `dependency_unavailable`, and no verdict, when a schema or a linked block the input needs cannot be read. One such failure ends a directory or CAR run. A later run asks the gateways again.

**Options**

| Option | Description | Default |
| --- | --- | --- |
| `<INPUT>` | The property, the directory of properties, or the county CAR. | None |
| `-o, --output-csv <PATH>` | CSV file for the findings; `-` writes them to stdout. | `submit_errors.csv` |
| `--max-archive-uris <N>` | Maximum distinct `archive_ipfs_url` values allowed across a county CAR (`0` disables). Guards against accidentally using `scope: "archive"` for 1-object-per-property captures. | `1000` |
| `--expected-root <CID>` | Expected root CID of a county CAR (`.car` inputs only). Fails with a `root` finding if the actual CAR root differs, and reports malformed or truncated CARs as `integrity` findings (exit `1`) while preserving exit `2` for local I/O or operational errors. | Not checked |
| `--by-year <FIELD>` with `--missing-sources <YEAR,...>` | Years of this date field whose records [may lack their source archives](#without-the-sources-of-published-years). County CARs only. | Every source is required |

**Examples**

```bash
elephant-cli validate ./property-dir
elephant-cli validate ./county-outputs --output-csv county-errors.csv
elephant-cli validate county.car --output-csv car-errors.csv
elephant-cli validate county.car --expected-root <ROOT_CID> --output-csv car-errors.csv
elephant-cli --json validate county.car | jq .errors
```

### hash

**Purpose:** give every JSON file a data group reaches its canonical bytes and CID, and pack the result.

**Required inputs**

- A ZIP or directory containing one or more data-group roots and their referenced files, a batch directory of such inputs, or a list of ZIPs (`--input-list`).
- A Seed is optional. With a Seed, its root CID identifies the property. Without one, each [standalone data group](#standalone-data-groups) is identified by its own root CID.

**What happens**

- Links `{"/": "./file.json"}` are replaced by `{"/": "<cid>"}`, deepest first. A link to an image becomes the raw CID of its bytes; an `ipfs_url` naming an image becomes `ipfs://<cid>`. Each individual source requires a `content` link to a `tar.gz` file. The link becomes the UnixFS CID of its archive. Links to other file types fail the data group.
- The CAR includes the source bytes. Archives up to 256 KiB use one raw block. Larger archives use 256 KiB raw chunks under a balanced dag-pb tree. The document links to the file root. Uploading the county CAR covers the sources too.
- JSON is canonicalised (RFC 8785, with arrays of links sorted) and given a CIDv1: dag-json, sha2-256.
- `hash` writes each non-Seed group as one [packed block](#packed-data-groups). An optional Seed keeps its original property CID in ZIP and CSV output only.
- For inputs without individual sources, packed bytes and CIDs match the 1.x releases that pack. Rehashing a previously linked group changes its root CID.

**Outputs**

- `--output-zip` writes one ZIP per input. Without `--output-car`, it defaults to `hashed-data.zip` unless `--no-output-zip` is set. With `--output-car`, hashed ZIPs are skipped unless `--output-zip` is explicitly passed. JSON blocks, complete `<archive CID>.tar.gz` files and images sit under the property CID or the single standalone group CID. For multiple standalone groups in one input, these files sit at the top level of the ZIP.
- `--output-csv`: `propertyCid,dataGroupCid,dataCid,filePath,uploadedAt`, one row per data group. For standalone groups, `propertyCid` is empty and `dataCid` holds the group CID.
- `--output-car`: one county CAR per data-group schema. Each shard follows up to 5000 packed records. The `DataGroupIndex` root comes last. Split mixed inputs by schema before hashing.
- stdout: `CAR written: <path> (<n> blocks, root <cid>)`, and for a directory `Properties processed: <n>, succeeded: <n>, failed: <n>`. When `--identity-field` is set, stdout also includes `Records: <n> total (<n> added, <n> updated, <n> unchanged, <n> preserved)`, and `Duplicate copies left out: <n>` when there are any. For a single input the report lists the `Property CID` or each `Group CID`. The JSON result has `property_cid` for a property or `group_cid` for one standalone group. The `group_cids` array lists all standalone roots in file name order for a single input. It is empty for a seeded property or batch. Unused singular fields are `null`. When `--identity-field` is set, `--json` also includes `identity_fields`, `base_cid` (or `null`), and `records` (`total`, `added`, `updated`, `unchanged`, `preserved`, `duplicates`). `total` is the number of data groups in the CAR and the sum of the four numbers after it. `duplicates` counts the copies left out of the baseline and the input. When a later capture, or a [record of the same document](#packed-data-groups) in the input, replaced copies in the baseline, `records` also has their number in `superseded` (they are part of `duplicates`), `superseded_first` lists the first 20 as `(<identity>): <CID> replaced by <CID>`, and stderr has a warning with the same list. The CSV still lists every input group.
- With `--state`, `--county` and `--data-group`, `--json` also includes `state`, `county`, `data_group`, `config_commit` (`null` for a local checkout) and `publication_priority` (the ranked entries, or `null` when the group declares none). When a [publication priority](#publication-priority) applies, `records` also has `outranked` and `protected`, and stdout includes a `Publication priority:` line. Neither count is part of `total`.
- The JSON result counts packed groups in `packed` and packing failures in `not_packed`, excluding Seeds. `not_packed_first` lists the first 20 failures as `<property>: <file>`. Failed groups are omitted from the ZIP, CSV and CAR. Check the exit code before publishing because the outputs can contain successful groups from the same input. In identity mode (`--identity-field`), any input, identity, schema or baseline error, or [different facts](#packed-data-groups) under one identity that neither a later capture nor the input settles, fails safe (exit `2`) without writing `--output-car`, overwriting `--output-csv` or touching `--base-car`. Inputs are read twice in identity mode (once to resolve identities and once to stream winning records into the CAR) and must not change during the run.
- Exit code `1` when a data group or a property could not be hashed; each one is named on stderr and under `errors` in the `--json` document.

**Options**

| Option | Description | Default |
| --- | --- | --- |
| `<INPUT>` | ZIP or directory of data groups, or a batch directory. | None |
| `--input-list <PATH>` | Instead of `<INPUT>`, a file that names the ZIPs of a batch where they are, so that nothing has to be copied or linked into a directory. Each line is the name the ZIP would have in the batch directory, such as `first.zip`, a tab and its path. The order of the lines does not matter: the outputs are those of that directory. | None |
| `-o, --output-zip <PATH>` | Hashed ZIP, or directory of hashed ZIPs. Conflicts with `--no-output-zip`. | `hashed-data.zip` without `--output-car`; omitted with `--output-car` |
| `--no-output-zip` | Skip writing hashed ZIP output(s). Accepted with or without `--output-car`. Conflicts with `--output-zip`. | On with `--output-car`; off otherwise |
| `-c, --output-csv <PATH>` | CSV of data-group CIDs. | `hash-results.csv` |
| `--output-car <PATH>` | County CAR to write. | Not written |
| `--compress-car` | Write `--output-car` [compressed](#compressed-cars). Requires `--output-car`. | Off |
| `--identity-field <FIELD>` | Entity field forming the record identity (repeatable for composite identity, e.g. `parcel_identifier`). Requires `--output-car`. Each field must resolve to one distinct nonblank string or integer across a packed record's `entities` (case sensitive). | None |
| `--base-car <PATH>` | Existing `DataGroupIndex` v2 county CAR to merge into (never modified). It can be [compressed](#compressed-cars). Requires `--base-cid`, `--identity-field` and `--output-car`. | None |
| `--base-cid <CID>` | Expected root CID of `--base-car`. Requires `--base-car`, `--identity-field` and `--output-car`. | None |
| `--by-year <FIELD>` | Date field that gives each record its year for the next two options, as in [`export-tables --by-year`](#packages-by-year). Requires `--base-car`. | None |
| `--missing-sources <YEAR,...>` | Years whose `--base-car` records [may lack their source archives](#without-the-sources-of-published-years). | None |
| `--drop-sources <YEAR,...>` | Years whose `--base-car` records leave their source archives behind. The root stays the same. Works without an input. | None |
| `--state <STATE>` | State of the county manifest whose [publication priority](#publication-priority) applies (such as `FL`). Requires `--county`, `--data-group` and `--identity-field`. | None |
| `--county <COUNTY>` | County of that manifest (such as `Lee`). | None |
| `--data-group <LABEL>` | Publication data group of that manifest the records belong to (such as `County`). | None |
| `--keep-free <BYTES>` | Bytes that must stay [free on the disks](#disk-space) of the CAR and the hashed ZIPs. A plain integer. | `0` |

**Examples**

```bash
elephant-cli hash ./county-outputs \
  --output-csv county-hash.csv --output-car county.car

# Also write one hashed ZIP per input alongside the CAR
elephant-cli hash ./county-outputs \
  --output-zip ./county-hashed --output-csv county-hash.csv --output-car county.car

# Bootstrap an identity-sorted county CAR (hashed ZIPs are skipped by default with --output-car)
elephant-cli hash ./county-outputs \
  --output-csv county-hash.csv --output-car county.car \
  --identity-field parcel_identifier

# Incrementally merge a batch into a verified baseline CAR
elephant-cli hash ./county-delta \
  --output-csv delta-hash.csv --output-car next.car \
  --identity-field parcel_identifier \
  --base-car county.car --base-cid <BASE_ROOT_CID>

# The same, keeping the record of the source the county manifest prefers
ELEPHANT_CLI_CONFIGURATIONS_REF=<COMMIT> elephant-cli hash ./county-delta \
  --output-csv delta-hash.csv --output-car next.car \
  --identity-field parcel_identifier \
  --base-car county.car --base-cid <BASE_ROOT_CID> \
  --state FL --county Lee --data-group County
```

#### Compressed CARs

A CAR can be compressed with zstd, so that the uncompressed one never has to be on the disk. `--compress-car` writes it that way. `--base-car`, `validate`, `export-tables` and `upload` recognize a compressed CAR by its first bytes and unpack the parts they need in memory. For `validate` and `upload`, its file name ends in `.car` as well. The blocks, the root CID, the findings and the bytes sent to the IPFS node are the same as with the same CAR uncompressed. In sizes and limits such as `--chunk-bytes`, the uncompressed bytes count, and each chunk is still written uncompressed to the temporary folder before it is sent.

`--compress-car` writes the CAR header and then each 1 MiB as a zstd frame with its size and a checksum, and before it a frame that zstd skips with the length of the next. `zstd -d county.car -o plain.car` unpacks the file.

Any other series of zstd frames can be read if each frame names its uncompressed size and holds 1 byte to 4 MiB. The `zstd` command puts the whole CAR in one frame, so its output for a CAR over 4 MiB is refused. Unpack such a file first.

##### Updates in place

With `--compress-car`, an update does not have to write the records of the baseline again. The new CAR starts as a clone of the file of `--base-car`, which shares its blocks on the disk, and `hash` appends the new records and the new index. So it takes about as much disk space as the new records. Before it starts, it asks for a tenth of the baseline on top of that, which is the most it writes again. When the old file is deleted, the new one keeps the blocks of the records that stay. `--base-car` itself does not change, whenever the run ends.

This needs a baseline that `--compress-car` wrote, and `--output-car` on the same filesystem, one that can clone files: APFS on macOS, for example Btrfs or XFS on Linux. In all other cases `hash` writes the new CAR in full. The root CID and the set of blocks are the same either way. The order of the blocks in the file differs, and how often a block is in it that several shards use: after an update in place, `validate` and `export-tables` look some of them up in an index of the whole file, which `validate` mentions.

What the new CAR leaves out of the baseline, such as the old index and replaced records, stays in the file as bytes that every zstd reader skips. Once these and the frames to write again would be more than a tenth of the file, `hash` writes it in full. That is the usual case when records in most parts of the CAR change. The free space is then checked again, for the whole baseline, before the CAR is written.

##### Without the sources of published years

A county CAR of mortgages is nearly all scanned documents. Once a year is [published as a package](#packages-by-year), the CAR on the disk no longer needs them to be updated. `--drop-sources 2024 --by-year recording_date` leaves the source archives of that year behind:

```bash
elephant-cli hash --base-car county.car --base-cid <ROOT_CID> --identity-field loan_identifier \
  --by-year recording_date --drop-sources 2023,2024 --compress-car --output-car slim.car
elephant-cli validate slim.car --expected-root <ROOT_CID> --by-year recording_date --missing-sources 2023,2024
```

- **What stays.** Every record, and so the root CID, the roots of the packages and the tables. The input is optional; the source archives of input records always stay, and so does one that a record of another year also has. `--base-car` does not change.
- **The output is no copy of these years.** `hash` cannot know whether they are published. Before you delete the old CAR, read each year back with `upload --by-year recording_date --package 2024 --read-back`.
- **Later commands.** `--missing-sources` names the years whose records may lack source archives, for `hash` with this CAR as `--base-car` and for `validate`. Without it, a missing source archive is an error, as it is in any other year. `upload` refuses such a CAR as a whole. A package that lacks source archives needs [`--fetch-sources`](#packages-by-year).
- **Counts.** `records.without_sources` of `hash` and `without_sources` of `validate` give the number of records that lack a source archive, by year.
- **Disk space.** After an [update in place](#updates-in-place), the new file has holes where the source archives were, and only `ls -s` or `du` show its size on the disk. The space is free once the old file is deleted. Until then both take little more than the old one. Copying the file with a tool that does not know holes fills them.

#### Publication priority

Two transforms can publish the same record from different sources, for example a county's bulk roll and its slower website. By default, the newest input wins. A [county manifest](#county-scripts) can rank them instead, preferred first:

```yaml
publications:
  County: [county, roll_county]
publication_identities:
  County: [parcel_identifier]
publication_priority:
  County:
    - {transform: county, hosts: [search.property-appraiser.org]}
    - {transform: roll_county, hosts: [files.property-appraiser.org]}
```

- **In the manifest.** Each key is an exact label from `publications` with an entry in `publication_identities`. The list ranks every transform of that publication once, and there are at least two. `hosts` are lowercase DNS names without wildcards. They can differ from the `host` of the source, for example when a page links to a file on another server. Producers on the same host must each specify a distinct exact `path` such as `/property-details` or `/dal/download`. The path applies to all hosts in the entry. Path matching is case-sensitive and ignores query parameters and fragments.
- **Running it.** Pass `--state`, `--county` and `--data-group` to `hash`. The manifest comes from the same [configuration revision](#county-scripts) as for `prepare` and `transform`. When the group has a priority, `--identity-field` has to list the fields of its `publication_identities` in the same order, and every record in the input and the baseline has to carry the group's label. A group without a priority hashes as before. Without the three options `hash` does not read the manifest, so the newest input wins even if the county declares a priority.
- **What tells the source.** `hash` takes the host and path in the `url` of every `source_http_request` that the relationships of the packed record link, to an entity or to a source document. All of them have to appear in one entry. Only the whole host counts: neither a subdomain nor a parent domain matches. If the entry has a `path`, the whole path has to match too. The names of files and transforms are not used. Older records can carry a `source_http_request` directly on an entity. Its URL participates in the same checks as linked requests.
- **Which record stays.** The whole record of the preferred source, in any order, within the input, within the baseline and between the two. Its bytes and CID do not change. Between records of one source, nothing changes: the input replaces the baseline, and [different facts](#packed-data-groups) within the input or within the baseline fail, even when a preferred record exists. Only a later capture of the same record in the baseline replaces the earlier one. `outranked` counts the records of less preferred sources left out. A baseline record that a preferred one replaces counts as `updated`.
- **Unknown sources.** An input record with no request, an unlisted host or path, or requests from two entries stops the run with exit `2`, and neither the CAR nor the CSV is written. Such a record in the baseline stays, and input with its identity is left out and counted in `protected`. Verify the original request URLs before adding any to a rule. The baseline and input must still belong to the same data group. A baseline with such a record and another one under the same identity fails, unless they are [copies or captures of one record](#packed-data-groups).

#### Packed data groups

A matching identity replaces the entire packed record with the new one, unless a [publication priority](#publication-priority) keeps the one in the baseline. The CLI does not merge entities or compare their history. The source and transform determine which entities to include.

The new CAR names the current schema of the data group for all its records. When the lexicon has published a new version since the baseline was built, `hash` checks the baseline records against it while it verifies them. If one that would stay fails, `hash` exits `2` without writing the CAR, and names the number of such records and the first of them with the finding. Transform these records again and add their outputs to the input, or build without `--base-car`. Baseline records that the input replaces need not pass.

Two records can also share an identity within the baseline or within the input, for example when a county regenerates a PDF on each download. `hash` keeps one of them when they state the same facts, which means they are equal apart from the requests they link to, their individual source documents, the [work ledgers](#work-ledgers) of those documents and the relationships to any of them. It keeps the record with the most source archives, then the one with the lowest CID, so the order of the input does not matter. Blocks that only a dropped copy uses stay out of the CAR. A record from the input replaces every copy in the baseline, even if only its source differs.

A baseline that was built without identities can hold two captures of one record, for example of a permit that was completed in between. Their facts differ, but they come from different responses to the same requests, and those name every value of the identity and gave no record of another identity. `hash` keeps the one that is later in the baseline and prints a warning. A record does not tell when it was captured. A build without identities adds its inputs in name order, so name them by capture time or build with `--identity-field`.

Two records in the baseline can also come from one document, such as the PDF of a mortgage, but from different other requests, for example when a county script changed how it looks the document up. Nothing tells which is right, so `hash` keeps neither: the input has to have a record of that identity, which replaces both, and a warning names the other copy. The two must share a request whose file name without the extension, or a query value, is the identity (`04013:77001` is `77001` there), and that request must not have given a record of another identity.

In all other cases different facts are an error. Copies from different requests can be different records that look the same, the request of a bulk file does not name one record, and the order of the input says nothing about its age. `hash` exits `2` and names the identity, both record CIDs and the kinds of entities and relationships that differ. When the requests also gave a record of another identity, it names that record instead. Check that the identity fields really identify one record.

Each packed block holds the relationships and their entities together. For example, a County group can contain both an address and a tax record.

```json
{
  "entities": {
    "<property CID>": { "parcel_identifier": "10-20-30-40" },
    "<address CID>": { "county_name": "Lee" },
    "<tax CID>": { "tax_year": 2025 }
  },
  "label": "County",
  "relationships": {
    "property_has_address": { "from": "<property CID>", "to": "<address CID>" },
    "property_has_tax": [{ "from": "<property CID>", "to": "<tax CID>" }]
  }
}
```

- `entities` holds every entity a relationship names, under the CID the entity has in the linked layout, with its JSON unchanged.
- A relationship is its linked block with `from` and `to` as plain CID strings, not `{"/": ...}` links: the entity is not a block of its own. A list of relationships keeps the order of the linked root, which is by the CID of the linked relationship block.
- The bytes are the same canonical JSON and the CID is computed as for every other block (dag-json, sha2-256). Unpacking the block gives back the linked root, with the CID it has in the linked layout.
- The CSV's `dataCid` identifies the packed block in the hashed ZIP and the county CAR. Only the ZIP keeps the optional Seed and its child blocks.
- [`validate`](#validate) and [`export-tables`](#export-tables) read packed records in `DataGroupIndex` v2 archives. They also read older `CountyIndex` v1 archives with linked, packed or split groups. [`upload`](#upload) checks individual source links before sending a CAR.

Only the `content` field of an individual source document can link outside the packed block. Its UnixFS CID counts toward the size limit. Its archive bytes travel in separate CAR blocks.

Packing fails if the group exceeds 2,097,152 canonical bytes ([2 MiB](https://specs.ipfs.tech/bitswap-protocol/#block-sizes)), contains an extra link, or cannot be represented as dag-json. Each relationship must link two local JSON entities through `from` and `to`. Each block must match the CID of its canonical JSON.

An already packed root must be final, with no remaining file pointers or `ipfs_url` values to resolve. The same size limit applies. A Seed cannot be supplied packed.

#### Split data-group roots

Older archives can contain linked roots over 2 MiB whose longest relationship lists were moved to separate blocks. `validate` and `export-tables` still read these roots automatically. For example, a split County root can reference parts of its sales history.

```json
{
  "label": "County",
  "relationships": {
    "property_has_address": { "/": "<relationship CID>" },
    "property_has_sales_history": { "parts": [{ "/": "<part CID>" }, { "/": "<part CID>" }] }
  }
}
```

- A part is a dag-json block holding a list of links to relationship blocks: `[{"/": "<relationship CID>"}, ...]`.
- The longest lists move to parts first, until the root is at most 1,048,576 bytes. A list keeps its canonical order: its first part holds its first links, and each part is at most 1,048,576 bytes.
- Joining the parts in order restores the original linked root. `validate` reports missing, malformed or repeated parts and checks the canonical split. `export-tables` joins the parts before exporting.

#### Standalone data groups

Any data group can exist on its own. For example, a County group can hold a source document and its request, or a Mortgage group can link a loan to the address it secures with `loan_has_address`. The lexicon schema for the group still applies.

Each CAR holds one or more independent records of one schema, including multiple records from the same input. For example, publish County and Mortgage separately. Identical canonical address entities have the same CID in both groups. Their respective `property_has_address` and `loan_has_address` rows point to that CID.

The root declares the schema once as a string. The shards and records are DAG-JSON links.

```json
{"count":2,"label":"DataGroupIndex","schema":"<schema CID>","shards":[{"/":"<shard CID>"}],"version":2}
```

```json
{"groups":[{"/":"<record CID 1>"},{"/":"<record CID 2>"}]}
```

An optional Seed is omitted from the CAR. A Seed alone cannot produce an archive. A mixed-schema run fails without replacing the destination CAR. The ZIP and CSV can still contain multiple schemas. The batch report counts input ZIPs and directories. [Exported tables](#export-tables) keep the existing columns with a null `property_cid`.

```bash
elephant-cli transform --input-zip prepared.zip --transform-zip handler.zip --output-zip group.zip
elephant-cli validate group.zip --output-csv errors.csv
elephant-cli hash group.zip --output-car county.car
elephant-cli validate county.car --output-csv car-errors.csv
```

##### From PDF to validated CAR on a Mac

One archived mortgage PDF with no parcel, in a folder:

```text
loan/
  captures.json           {"sourceUrl": "...", "captures": [{"name": "document", "path": "captures/document.pdf"}, {"name": "receipt", "path": "captures/receipt.json"}]}
  captures/receipt.json   {"fips", "loans": [{"instrumentNumber", "requestIdentifier", "recordDate", "state", "county", "sourceUrl", "document": "document"}]}
  captures/document.pdf   the archived document
```

Omit `parcel.json` and `address.json` for a standalone Mortgage group. Put a Mortgage handler
that reads the captures at the root of `handler.zip` as `handler.js`. For a long scan, the
handler can export `const config = { timeoutMs: 300000 }` to allow five minutes for OCR.

```bash
(cd loan && zip -qrX ../loan.zip captures.json captures)
elephant-cli transform --input-zip loan.zip --transform-zip handler.zip \
  --data-group Mortgage --embed-captures --output-zip mortgage.zip
elephant-cli validate mortgage.zip --output-csv errors.csv
elephant-cli hash mortgage.zip --output-car mortgage.car
elephant-cli validate mortgage.car --output-csv car-errors.csv
```

`hash` reports the group CID and writes `hash-results.csv` and `mortgage.car`.

### export-tables

**Purpose:** turn a validated county CAR into Parquet tables, and write its Atlas page entry.

**Required inputs**

- A validated county CAR from `hash --output-car` or a legacy archive with linked, packed or split data groups.
- `--output`.
- For a new Atlas page: `--atlas-page` with `--county`, `--state` and `--fips`.

**Outputs**

- `<output>/<table>/part-NNNNN.parquet`: one table per lexicon class, one per relationship type, and `properties` for legacy property entries. Which table a block belongs to comes from the schemas, never from a file name. Parts are zstd-compressed and split at `--part-size`.
- A [standalone data group](#standalone-data-groups) has no row in `properties`; its rows in the other tables have a null `property_cid` and keep `data_group_cid`. A PDF it embeds is written to `source_documents/<group cid>/<name>.pdf`.
- All tables are written to a temporary folder inside `<output>` and moved into place at the end. Earlier files with the same names stay until then, so a repeated export needs space for both. Links inside `<output>` must lead to the same disk.
- `<output>/tables.json` holds the compact `CountyTables` v1 manifest. It records the county root and each part's CID as `{"/":"<cid>"}`, plus row and byte counts. Parts keep their UnixFS CIDs from `ipfs add --cid-version 1 --raw-leaves` with 256 KiB chunks.
- `root` and `groups.<label>.tables` name the exact bytes of `tables.json` as one CIDv1 raw block (codec `0x55`, sha2-256). Read the full JSON at `/ipfs/<root>?format=raw`. The county CAR keeps its own CID in `countyRoot` and `groups.<label>.cid`.
- `<output>/tables.car` carries just that raw block for Kubo and Filebase RPC import and for existing CAR readers. Keep both files together.
- `--output-json` writes the summary (`output`, `manifest`, `car`, `root`, `countyRoot`, `partSizeBytes`, `codec`, `tables`, `parts`, `exportedAt`, `atlas`) to a separate path. The `manifest` and `car` fields point to the two files above.
- `--json`: the same values under snake_case names (`county_root`, `part_size_bytes`, `exported_at`), with `command` and `input`, like every other command's document.
- `--atlas-page`: the county page, created or updated with `groups.<label> = { cid, schema, tables }`. The `cid` is the root of the county CAR, or the list of its [packages](#packages-by-year). Other groups and unknown keys are kept.
- stdout: `Tables written: <output> (<n> tables, <n> parts, root <cid>)` and `Atlas page written: <path> group <key>`.

**Options**

| Option | Description | Default |
| --- | --- | --- |
| `<INPUT>` | The county CAR. | None |
| `--output <DIR>` | Directory for the tables. Required. | None |
| `--part-size <BYTES>` | Largest part file, a byte count with an optional `k`, `m` or `g`. | `1g` |
| `--output-json <PATH>` | Also write the summary to this file. | Not written |
| `--atlas-page <PATH>` | Create or update the Atlas county page. | Not written |
| `--county <KEY>` | County key for a new Atlas page. | From the page |
| `--state <ST>` | Two-letter state code for a new Atlas page. | From the page |
| `--fips <CODE>` | Five-digit county FIPS code for a new Atlas page. | From the page |
| `--decode-source-documents` | Decode individual `tar.gz` sources. Text becomes UTF-8 (`identity`) in Parquet. Invalid UTF-8 sequences become the Unicode replacement character in the table. The archive keeps the original bytes. PDF rows retain their stored content, and the CLI writes each PDF once per property or standalone group to `source_documents/<property or standalone group CID>/<name>.pdf`, numbering colliding filenames, including names that differ only in case. Without this flag, the row holds the archive CID as text. Both modes reject inline source documents. | Off |
| `--by-year <FIELD>` | Name a list of one [package per year](#packages-by-year) of this date field, such as `recording_date`, instead of the whole CAR. | Off |
| `--by-year-over <BYTES>` | Do that only for a CAR of more than this many bytes, uncompressed. A byte count with an optional `k`, `m` or `g`. | Always |
| `--keep-free <BYTES>` | Bytes that must stay [free on the disk](#disk-space) of `--output`. A plain integer. | `0` |

#### Packages by year

`upload` sends a county CAR as a whole, however little of it is new. Mortgages hold their scanned documents, so theirs can have more than 100 GiB. With `--by-year recording_date` the CAR is published as one package per recording year. It stays one file on the disk:

- `export-tables` writes one set of tables with every record. It also writes `packages.json`, a `DataGroupPackages` list with the root and the record count of each package, and `packages.car` with that list as one raw block. The CID of the list takes the place of the CAR's root: in `county_root` of `tables.json`, in `cid` of the Atlas page and in `countyRoot` of the summary. The summary adds `packages`, with the `root` and `records` of each, and `carRoot`, the root of the CAR on the disk.
- `upload --by-year recording_date --package 2026` sends one package. The CLI reads it out of the county CAR while it sends it, so it takes no disk space. One larger than 1 GiB goes to Filebase [in parts](#upload), so a rerun goes on where a broken upload stopped.
- `upload --by-year recording_date --package 2026 --read-back` sends nothing. It reads the package from the gateway, its index and every record with all its source archives, and checks each block against its CID. The result has `read_back`, `records`, `blocks` and `bytes`. The first record that cannot be read within `--timeout` fails the command.
- `upload --by-year recording_date --package 2024 --fetch-sources year.car` sends a package whose source archives are [no longer in the county CAR](#without-the-sources-of-published-years). It first gets them from the gateway into this file, which then holds up to the whole package. A rerun goes on with the file, and it is deleted once the package is sent.
- `upload` of the tables directory also sends the list. It is a raw block, so its pin does not need the packages in the same upload. Upload every package as well: neither the tables nor the list brings them along.

```json
{"count":3,"label":"DataGroupPackages","packages":{"2025":{"cid":{"/":"bagu..."},"count":2},"2026":{"cid":{"/":"bagu..."},"count":1}},"schema":"bafk...","version":1}
```

A package is the CAR that `hash` would write for the records of that year alone. A year without new or changed records keeps its root and needs no new upload. A record belongs to the year of its earliest date in the field, and to the package `undated` if it has none. A value that is no date fails the command. Only `DataGroupIndex` v2 archives can be split.

```bash
elephant-cli --json export-tables county.car --output ./tables --by-year recording_date \
  --atlas-page ./atlas/counties/FL/osceola.json --county osceola --state FL --fips 12097 | jq .packages
elephant-cli upload county.car --by-year recording_date --package 2025
elephant-cli upload county.car --by-year recording_date --package 2026
elephant-cli upload ./tables
```

**Example**

```bash
elephant-cli export-tables county.car --output ./county-tables \
  --output-json county-tables.json \
  --atlas-page ./atlas/counties/IL/rock-island.json --county rock-island --state IL --fips 17161
```

### upload

**Purpose:** send a county CAR or a tables directory to an IPFS node over the Kubo RPC API, and prove it arrived.

**Required inputs**

- A county CAR (`.car`) or the whole tables directory written by `export-tables`. Upload the county CAR separately. Passing `tables.car` alone skips the Parquet files.
- A node: a local kubo daemon by default, or `--api` with a pinning provider such as `https://rpc.filebase.io`.

**What is verified**

- Before sending a CAR or any of its chunks, the CLI checks that individual sources are in DAG-JSON blocks and link to `tar.gz` archives by CID. Run `validate` first to check the archive bytes.
- For a CAR: the node reports the root the archive declares, and the gateway serves the root block with bytes that hash to its CID.
- For a tables directory, the CLI checks the manifest bytes against the CAR root and every local part against its size and UnixFS CID before sending anything.
- IPFS cannot follow the links inside a raw block. The CLI adds each distinct part with pinning enabled, confirms its recursive pin with `pin/ls`, and streams `/ipfs/<part-cid>` from the gateway to recompute the UnixFS CID. Only after every part passes does it import, pin and verify the manifest by its own CID.

If the connection breaks while a file is being sent, the error names the bytes and seconds until then and what the server answered before it closed the connection, if it did. Through a proxy it names only the failed write.

If a step fails, rerun `upload` on the same directory. The CLI reuses confirmed pins and reads the bytes back again. A successful tables upload requires both pin confirmation and gateway verification for every distinct part and the manifest.

Older directories with a DAG-JSON `tables.car` keep their original root on nodes that can resolve the links. Filebase can reject that CAR with HTTP 400 because it lacks the linked blocks. To publish a new root, rerun `export-tables` with `--atlas-page` and upload the resulting directory.

**Outputs**

- stdout and `--output-json`: `api`, `root`, `blocks` (CAR, with `package` for one of its packages) or `countyRoot` and `parts` (tables), `gatewayUrl`, `uploadedAt`, under the names 1.x gave them.
- `--json`: the same values under snake_case names (`county_root`, `gateway_url`, `uploaded_at`), with `command` and `input`.

**Options**

| Option | Description | Default |
| --- | --- | --- |
| `<INPUT>` | The CAR or the tables directory. | None |
| `--api <URL>` | Kubo RPC API of the node. Also `IPFS_API`. | `http://127.0.0.1:5001` |
| `--token <BEARER>` | Bearer token for the API. Also `IPFS_API_TOKEN`, or the three `FILEBASE_*` variables. | None |
| `--gateway <URL>` | Gateway to read back from. Also `ELEPHANT_CAR_GATEWAY`. | The node's, or Filebase's for its API |
| `--timeout <SECONDS>` | How long to wait for each pin or gateway response. For a streaming Parquet part this also limits the wait between reads. | `300` |
| `--output-json <PATH>` | Also write the summary to this file. | Not written |
| `--chunk-bytes <BYTES>` | Split a CAR larger than this size (for example, `2g`) into unpinned chunks. Retry transient failures and verify the block count when Kubo returns only statistics. Pin the final CAR and verify its root CID. | Off |
| `--by-year <FIELD>` with `--package <YEAR>` | Send one [package](#packages-by-year) of the county CAR. Not with `--chunk-bytes`. | The whole CAR |
| `--read-back` | Send nothing, and read the package back from the gateway in full. | Off |
| `--fetch-sources <PATH>` | Get source archives that the county CAR lacks from the gateway into this file first. | Refuse the package |
| `--keep-free <BYTES>` | Bytes that must stay [free on the disk](#disk-space) of `--fetch-sources`. | `0` |
| `--s3-above <BYTES>` | Send a CAR or package larger than this size in parts through the S3 API of Filebase. | `99g`, with `--package` `1g` |
| `--s3-api <URL>` | S3 API of Filebase. Without one, every CAR goes through `--api`. | `https://s3.filebase.com` when `--api` is Filebase's |
| `--unpaced` | Send as fast as TCP does. Also `ELEPHANT_UPLOAD_UNPACED=1`. | Off |

An upload fills the line without filling the queue of the router in front of it, so other connections keep their response times. The CLI measures the round trip of the upload and aims at about 30 ms of queue; on a slow line (10 Mbit/s or less) it is longer. It needs no setting. When another transfer fills that queue, the upload gives way to it. Through a proxy an upload is not paced.

Filebase requires whole CARs because its RPC endpoint rejects unpinned imports (`pin-roots=false`). Omit `--chunk-bytes` with Filebase. A whole CAR can still contain many UnixFS blocks for a large source archive.

The RPC API of Filebase refuses a request over 100 GiB with HTTP 413. A larger CAR goes through its S3 API: the CLI sends parts of 64 MiB, four at a time, and Filebase joins them to one object, `import/<root>-<layout>.car` in the bucket (`<layout>` stands for the order of the blocks), imports it and pins its root. The root is the same. A root that is already pinned is not sent again. This needs the three `FILEBASE_*` variables or the token made of them.

A package goes this way above 1 GiB. In one request it would start over whenever the connection breaks.

Such an upload can take hours, so it survives an interruption:

- A part that fails, or whose connection is silent for `--timeout`, is sent again on its own, for up to 30 minutes. After that the upload fails and its parts stay in the bucket.
- A rerun goes on with the parts of an unfinished upload, also of one that was killed, and removes other unfinished uploads of the same CAR when it is done. When Filebase refuses a part or their sum, the CLI removes the parts at once.
- If the answer to the last request is lost, only the pin can tell whether the upload arrived, so the CLI waits for it.
- The CLI waits for the recursive pin for `--timeout` plus a second for every 10 MB, about 3.5 hours for 125 GB. If it does not come in time, a rerun finds the whole CAR in the bucket and only waits for the pin. It sends the CAR again when Filebase marks the pinning as failed. To send it again without that mark, remove the object from the bucket.

**Examples**

```bash
elephant-cli upload county.car --output-json county-upload.json

export FILEBASE_ACCESS_KEY=... FILEBASE_SECRET_KEY=... FILEBASE_BUCKET=...
elephant-cli upload county.car --api https://rpc.filebase.io
elephant-cli upload ./county-tables --api https://rpc.filebase.io --output-json tables-upload.json
```

### units

**Purpose:** list the source units of one captured county page: every value it holds, named by its canonical path (XPath for HTML, JSONPath for JSON; see [docs/source-units.md](docs/source-units.md)), and with a selector set, which are kept and which are boilerplate. Transform handlers can use `require('units')` to compute the same paths.

**Required inputs**

- One page: HTML, or JSON (a page whose first character is `{` or `[`).

**Outputs**

- stdout: `Units: <n> (<kind>), kept: <n>, stripped: <n>`, then one line per unit: `kept` or `stripped`, a tab, the path.
- `--json`: `command`, `input`, `kind`, `selectors`, `units`, `kept`, `stripped` and `paths`, a list of `{ path, value, kept }` in document order.

**Options**

| Option | Description | Default |
| --- | --- | --- |
| `<PAGE>` | The page. | None |
| `--selectors <PATH>` | A selector set written by `learn-selectors`; its parts are marked stripped. | Every unit kept |

**Example**

```bash
elephant-cli units 00109166.html --selectors mecklenburg-selectors.json
elephant-cli --json units 11150.json | jq -r '.paths[].path'
```

### learn-selectors

**Purpose:** learn the boilerplate of one county from sample pages: the parts (a unit path with its value) that appear identically on at least a share of them.

**Required inputs**

- Two or more sample pages of one county, all HTML or all JSON: files, or directories whose `.html`, `.htm` and `.json` files are read in name order. Take them from parcels spread over the county: neighbouring parcels share real values (city, year built, taxing units) that would be learned as boilerplate.

**Outputs**

- `--output-json`: the selector set, `{ kind, samples, threshold, parts: [{ path, value }] }`, for `units --selectors`.
- stdout: the kind, the number of samples and parts, and the threshold; `--json` gives them with `command` and `input`.

**Options**

| Option | Description | Default |
| --- | --- | --- |
| `<SAMPLES>...` | The sample pages or directories. | None |
| `--threshold <SHARE>` | Share of the samples a part must appear on, in (0, 1]. HTML only: JSON parts must be on every sample, because a value most records share (`homestead: false`) is still data. | `0.9` (HTML), `1` (JSON) |
| `--output-json <PATH>` | The selector set to write. | None |

A page strips a unit only when it has a learned part's path with that part's value: a different value at a learned path is kept.

**Example**

```bash
elephant-cli learn-selectors ./mecklenburg-samples --output-json mecklenburg-selectors.json
```

### update

Update the running copy of `elephant-cli` to the latest stable v2 release on GitHub. The command skips prereleases and `build-<commit>` builds. It leaves an equal or newer version in place.

```bash
elephant-cli update --check
elephant-cli update
elephant-cli --json update --check
```

No input files are required. Both modes need network access. **`--check`** reports the installed and latest versions without downloading the binary or writing files. A successful check exits `0` even when an update is available.

Installing requires a writable installation directory and a [published binary for the same target](#installation). The CLI verifies the archive against the release's `SHA256SUMS` and runs the new executable with `--version` before replacing the old one atomically. If either check fails, the original stays in place and the command exits `2`.

With `--json`, `input` is the executable path. The report includes `current_version` (before the command), `latest_version`, `update_available` (whether a newer version was found) and `updated` (whether it was installed).

### serve

**Purpose:** run a long-lived, NDJSON-multiplexed worker process for `prepare fetch`, `transform`, and single-property `validate`, keeping HTTP connection pools, pinned `cli-configurations` snapshots, and compiled lexicon schemas warm across requests.

**Required inputs**

- Single-line UTF-8 NDJSON requests on `stdin`, each with a positive integer `id`, CLI `args` (without the binary name), optional per-request `env` map, and optional `timeout_ms` handler execution deadline (applies to `prepare fetch` and `transform` handlers; does not bound `validate` or configuration/schema resolution).
- Per-request `env` honours `HOME`, `GITHUB_TOKEN`, `ELEPHANT_OFFLINE`, `ELEPHANT_SCHEMA_CACHE_DIR`, `ELEPHANT_SCHEMA_MANIFEST_URL`, `ELEPHANT_SCHEMA_REFRESH_MINUTES`, `ELEPHANT_IPFS_GATEWAYS`, `ELEPHANT_CLI_CONFIGURATIONS`, `ELEPHANT_CLI_CONFIGURATIONS_REF`, `ELEPHANT_GITHUB_URL`, and `ELEPHANT_CAMOUCAT_PYTHON`; other keys are ignored.

**Outputs**

- First line on `stdout` on startup (protocol handshake):
  `{"protocol":1,"version":"<version>","capabilities":["prepare.fetch","transform","validate"]}`
- One single-line NDJSON response per request on `stdout`:
  `{"id":<id>,"exit_code":<0|1|2>,"report":<json-report>,"stderr":"<captured-stderr>"}`
- Nothing except protocol JSON lines is ever written to `stdout`. Per-request diagnostics and handler logs are captured in each response's `stderr` field without interleaving across concurrent workers.
- Malformed input lines without a valid positive integer `id` (including non-UTF-8 or unparseable JSON) are logged to process `stderr` and skipped without emitting a `stdout` response; malformed requests with a valid `id` return `exit_code: 2` with `report.error_kind == "invalid_request"`.
- When `stdin` reaches EOF, `serve` drains all in-flight worker threads and exits `0`.

**Supported vs rejected commands**

- Supported: `prepare fetch` (without `--cdp-url` or `--bidi-url`), `transform` (including `--validate`, which validates in memory against the warm schema cache without writing a CSV), and single-property/ZIP `validate` (not `.car` files and not `--output-csv -`).
- Unsupported commands return `exit_code: 2` with `report.error_kind == "unsupported_in_serve"`.
- Pooled HTTP agents isolate cookies per request (preserving cookies across multiple HTTP calls within a single `prepare fetch`) and isolate direct vs `--source-proxy` pools. Only exact 40-hex pinned `ELEPHANT_CLI_CONFIGURATIONS_REF` commits are cached in memory; unpinned refs and local checkouts always load fresh.

**Options**

| Option | Description | Default |
| --- | --- | --- |
| `--threads <N>` | Number of worker threads (`1..=256`, each with a 16 MiB stack for QuickJS). | `clamp(available_parallelism, 8, 32)` |

**Example**

```bash
elephant-cli serve --threads 16
```

## County scripts

[`prepare`](#prepare) and [`transform`](#transform) read county handlers directly from [elephant-xyz/cli-configurations](https://github.com/elephant-xyz/cli-configurations) when the command runs, so a handler merged there is used by the next run with no new CLI build or release. Nothing is copied into this repository. No Seed is needed.

**County manifest v1 layout** (opt-in per county; selected with `--state`, `--county`, and `--source <ID>` on `prepare list`/`fetch` or `--transform <ID>` on `transform`, with no `--data-group`):

```text
states/<STATE>/<County>/
  manifest.yaml                    sources, datasets, transforms, publications, optional publication_identities
                                   and publication_priority
  sources/<id>/prepare/handler.js  prepare list (mode: list only) and prepare fetch (direct, list, bulk)
  transforms/<id>/handler.js       transform under its single bound publication label
```

**Legacy 4-flag layout** (selected with `--state`, `--county`, `--data-group` and `--source <HOST>`):

```text
states/<STATE>/<County>/<Data_group>/<source host>/
  prepare/handler.js      list and fetch
  transform/handler.js
```

Manifest and legacy selectors never fall back to each other.

Parcel-based scripts (County, Tax, most Sales History and Property Improvement) list the parcels you give in `--params`, keeping the sales or permits dated inside `--from`/`--to`. Recorder scripts (most Mortgage) list a day's recordings from the dates alone.

```bash
# County manifest v1: plan, prepare once, then run each transform on the shared prepared ZIP
elephant-cli prepare --plan --state AZ --county Pinal --data-group County --data-group Tax --json
elephant-cli prepare fetch --state AZ --county Pinal --source assessor \
  --input row.json --output-zip prepared.zip --json
elephant-cli transform --state AZ --county Pinal --transform property \
  --embed-captures --offline --input-zip prepared.zip --output-zip county.zip --json
elephant-cli transform --state AZ --county Pinal --transform taxes \
  --embed-captures --offline --input-zip prepared.zip --output-zip tax.zip --json

# Legacy 4-flag workflow
echo '{"parcel_ids":["252529429000010200"]}' > parcels.json
elephant-cli prepare list  --state FL --county Osceola --data-group "Sales History" --source search.property-appraiser.org \
  --from 2000-01-01 --to 2026-12-16 --params parcels.json --output-jsonl rows.jsonl
sed -n '1p' rows.jsonl > row.json
elephant-cli prepare fetch --state FL --county Osceola --data-group "Sales History" --source search.property-appraiser.org \
  --input row.json --output-zip prepared.zip
elephant-cli transform     --state FL --county Osceola --data-group "Sales History" --source search.property-appraiser.org \
  --embed-captures --input-zip prepared.zip --output-zip sales.zip
elephant-cli validate sales.zip
elephant-cli hash sales.zip --output-car sales.car
```

- **Which version runs.** Each run asks GitHub which commit cli-configurations `main` points to, and downloads that commit once into `~/.elephant-cli/cli-configurations/<commit>/` (caching both `handler.js` scripts and county `manifest.yaml` files; older handlers-only caches are refreshed online); later runs on the same commit read it from there. `ELEPHANT_CLI_CONFIGURATIONS_REF` pins another branch, tag or full 40-hex commit SHA, for example to repeat an old run exactly. An unknown name lists what that commit has.
- **Offline.** With `--offline` (or `ELEPHANT_OFFLINE=1`), or when GitHub does not answer: without `ELEPHANT_CLI_CONFIGURATIONS_REF`, the commit `main` pointed to when last asked runs (else the newest downloaded), and stderr says which. With an explicit `ELEPHANT_CLI_CONFIGURATIONS_REF`, a 40-hex commit pin runs only that exact commit, and a branch or tag ref runs only the commit that ref last named — neither ever falls back to another cached commit. With nothing matching downloaded yet, the command exits `2`.
- **GitHub limits.** GitHub answers 60 unauthenticated asks an hour from one address. Set `GITHUB_TOKEN` (any token; no scopes are needed for this public repository) to raise that; past the limit, the CLI runs the commit `main` pointed to when last asked.
- **Names.** Each folder flag matches in any case, with spaces for `_` (`--county "San Diego"`, `--data-group "Property Improvement"`). Logical manifest IDs (`--source`, `--transform`) are exact lowercase ASCII identifiers. Unknown legacy folders and unknown manifest IDs exit `2` and list what is declared there; a county without `manifest.yaml` exits `2` naming the missing manifest. The output's root is labelled as the lexicon spells the data group (`Property Improvement`).
- **Parameters.** `--params` goes to the script as given: parcel IDs, and operator approvals such as `{"disclaimerApproved": true}`, which you pass yourself after approving the site's terms. Browser-based recorders also need `--cdp-url`.
- **What ran.** With `--json`, `script` records exact handler provenance (`state`, `county`, `step`, `repository`, `commit`, `path`, `sha256`, plus `source`/`mode`/`host` for manifest sources, `transform`/`dataset`/`data_group` for manifest transforms, or `data_group`/`source` for legacy scripts); a failed `prepare` report names it too. On local `ELEPHANT_CLI_CONFIGURATIONS` checkouts, manifest handlers report `commit: null` (never a fake SHA) while legacy scripts report `commit: "local"`; remote runs report the full 40-hex SHA. The text report adds a `Script:` line.
- **Updating.** Merge the script in cli-configurations. The next run on every machine uses it, so test a cli-configurations pull request end to end before merging it.
- **Trying a script before it is merged.** Set `ELEPHANT_CLI_CONFIGURATIONS=/path/to/cli-configurations` (a local checkout, any branch) to run its scripts instead; nothing is downloaded. Setting both `ELEPHANT_CLI_CONFIGURATIONS` and `ELEPHANT_CLI_CONFIGURATIONS_REF` exits `2`.

## Publish a County

Publishing requires an Atlas deployment that reads raw `CountyTables` manifests and retains each Parquet CID independently.

Once every property of a data group has been transformed, run this sequence once per data group:

```bash
county=lee; state=FL; fips=12071; group=county

elephant-cli validate ./$group-outputs --output-csv $county-$group-errors.csv

elephant-cli hash ./$group-outputs \
  --output-zip ./$county-$group-hashed \
  --output-csv $county-$group-hash.csv \
  --output-car $county-$group.car

elephant-cli validate $county-$group.car --output-csv $county-$group-car-errors.csv

elephant-cli export-tables $county-$group.car --output ./$county-$group-tables \
  --output-json $county-$group-tables-export.json \
  --atlas-page ./atlas/counties/$state/$county.json --county $county --state $state --fips $fips

elephant-cli upload $county-$group.car --output-json $county-$group-upload.json
elephant-cli upload ./$county-$group-tables --output-json $county-$group-tables-upload.json
```

Each command stops the sequence with a non-zero exit code when its step fails, so the block can run under `set -e`.

`hash` writes [packed data groups](#packed-data-groups). `validate` also reads older linked and [split roots](#split-data-group-roots) without any extra options.

## Environment Variables

| Variable | Used by | Effect |
| --- | --- | --- |
| `ELEPHANT_SCHEMA_CACHE_DIR` | `transform`, `validate`, `hash`, `export-tables` | The schema cache directory (`--schema-cache`). |
| `ELEPHANT_OFFLINE` | `prepare --plan`, `transform`, `validate`, `hash`, `export-tables` | `1` is `--offline`. |
| `ELEPHANT_SCHEMA_MANIFEST_URL` | `transform`, `validate`, `hash`, `export-tables` | Lexicon manifest URL or local file path. Defaults to `https://lexicon.elephant.xyz/api/manifest`. Table export records it in Parquet metadata. |
| `ELEPHANT_SCHEMA_REFRESH_MINUTES` | `transform`, `validate`, `hash` | Minutes between online [manifest checks](#schema-cache). Defaults to `15`. Use `0` to check on each run. |
| `ELEPHANT_IPFS_GATEWAYS` | `validate`, `transform`, `export-tables` | Comma-separated gateway origins for schema fetches; replaces the defaults. |
| `IPFS_API`, `IPFS_API_TOKEN`, `ELEPHANT_CAR_GATEWAY` | `upload` | The node, its token and the readback gateway. |
| `ELEPHANT_UPLOAD_UNPACED` | `upload` | `1` is `--unpaced`. |
| `FILEBASE_ACCESS_KEY`, `FILEBASE_SECRET_KEY`, `FILEBASE_BUCKET` | `upload` | Together they make the Filebase token when none is given. |
| `ELEPHANT_CAMOUCAT_PYTHON` | `prepare list`, `prepare fetch` | Absolute path of the Python interpreter for sources that [require Camoucat](#sources-that-require-a-browser). |
| `ELEPHANT_ORANGE_API` | `prepare` | Base URL of the Orange County API, for testing. |

## Migrating from 1.x

The commands a county publication uses keep their names and options: `validate <input> --output-csv`, `hash <input> --output-zip --output-csv --output-car`, `export-tables` with its Atlas options, and `upload` with `--api`, `--token`, `--gateway`, `--timeout` and `--output-json` all work as before. New CARs use [one data-group schema per archive](#hash). Rebuilding a 1.x CAR in this format changes its root CID.

What changed:

| Area | 1.x | 2.x |
| --- | --- | --- |
| Runtime | Node 22+ | A native binary; Node is not needed |
| Install | `npm i @elephant-xyz/cli`, or from git with npm | A binary from the releases page, or `cargo install`; there is no npm package |
| Library | `@elephant-xyz/cli/lib` | Gone; run the binary with `--json` |
| Removed commands | `validate-and-upload`, `submit-to-contract`, `check-transaction-status`, `check-gas-price`, `create-keystore`, `hex-to-cid`, `cid-to-hex`, `fetch-data`, `generate-transform` | Not available; use `@elephant-xyz/cli@1` from npm if you need one |
| Exit codes | `1` for every failure | `1` the input failed its checks, `2` the command could not run |
| Output | Banners and emoji on stdout, a log file in the working directory | A plain report on stdout, or one JSON document with `--json`; no log file |
| Update check | Exits `1` when a newer version is published | None |
| `.env` | Loaded from the working directory | Not loaded |
| Gateways | The global `--ipfs-gateway <url>` | `ELEPHANT_IPFS_GATEWAYS`, a comma-separated list |
| `validate` on properties | Writes `submit_warnings.csv`; a property that cannot be checked exits `1` silently | No warnings file; the reason is on stderr, exit `2` |
| `validate` on a CAR | Indexes the whole file | Two sequential reads; gateway exports stay on the fast path |
| `hash` | A data group that cannot be hashed is only written to `submit_errors.csv`, exit `0` | Named on stderr and in `--json`, exit `1`; `--property-cid` and `--max-concurrent-tasks` are gone; every core is used |
| `export-tables` | hyparquet writer | Apache parquet writer: same tables, columns and rows; part bytes, part CIDs and the tables root differ |
| `upload` | Also uploads a hashed ZIP to Pinata | County CARs and tables directories only |
| `transform` | County scripts run as Node child processes | Replace the five-script bundle with a [handler package](#transform). Read named captures, write entities with `writeJson` and link them with `writeRelationship`. Handlers run on embedded QuickJS. |
| `transform` handlers | `--transform-version 2` required; no npm packages | `--transform-zip` alone is enough; `cheerio` can be imported |
| `prepare` flows | doT templates; the built-in `SEARCH_BY_PARCEL_ID` flow | Only `{{=it.request_identifier}}` is filled, in a `--multi-request-flow-file`. Browser flows, `--use-browser` and Browser Flow v2 packages are gone; write a [workflow](#list-and-fetch-records) for `list` and `fetch` instead |
| `prepare` browser | Bundled Chromium through Puppeteer | `list` and `fetch` can attach through CDP or WebDriver BiDi, or start Camoucat for a source that requires it. |
| `prepare --input-csv` | With a multi-request flow or a browser flow | With a multi-request flow only |
| `prepare` captures | Cleaned and formatted with Prettier | Kept as received |

## Development

```bash
cargo test                                   # unit and CLI tests
ELEPHANT_CHROME_BIN=/path/to/chrome cargo test  # also the local Chrome workflow tests
ELEPHANT_CAMOUCAT_PYTHON=/path/to/venv/bin/python cargo test  # with a real Camoucat instead of the fake one
cargo fmt && cargo clippy --all-targets -- -D warnings
```

- The tests run the built binary on real files. Expected outputs under `tests/fixtures` were produced by elephant-cli 1.58.1 on the same inputs.
- `assets/cheerio.js` is cheerio's browser build as one file; `scripts/bundle-cheerio.sh` rebuilds it. `assets/units.js` gives source-unit paths to `units`, `learn-selectors` and transform handlers.
- `scripts/parity` holds the checks against elephant-cli 1.x and the fuzzers; its README says what each one needs.
- `CONTEXT.md` defines the terms used in code and documentation.
