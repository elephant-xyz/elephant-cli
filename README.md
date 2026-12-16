# Elephant CLI

`elephant-cli` prepares, transforms, validates, hashes, exports and uploads Elephant county data. Version 2 is a single native binary written in Rust.

> **Status.** Version 2 lives on `main` and has its own releases (tags `v2.*`). 1.x (TypeScript) lives on the [`v1`](https://github.com/elephant-xyz/elephant-cli/tree/v1) branch; `npm i @elephant-xyz/cli` is still 1.x.

## Table of Contents

- [Overview](#overview)
- [Installation](#installation)
  - [AWS Lambda](#aws-lambda)
- [Conventions](#conventions)
- [Workflow](#workflow)
- [Commands](#commands)
  - [prepare](#prepare)
  - [transform](#transform)
  - [package](#package)
  - [validate](#validate)
  - [hash](#hash)
    - [Packed data groups](#packed-data-groups)
    - [Split data-group roots](#split-data-group-roots)
    - [Seedless Mortgage groups](#seedless-mortgage-groups)
  - [export-tables](#export-tables)
  - [upload](#upload)
  - [units](#units)
  - [learn-selectors](#learn-selectors)
- [Publish a County](#publish-a-county)
- [Environment Variables](#environment-variables)
- [Migrating from 1.x](#migrating-from-1x)
- [Development](#development)

## Overview

A county dataset moves through six steps (plus `package` for single-property strict-sandbox runs). Each step is one command; the output of one is the input of the next.

| Step | Command | Input | Output |
| --- | --- | --- | --- |
| 1 | [`prepare`](#prepare) | A seed ZIP naming the request for one parcel | The seed ZIP plus the fetched source content |
| 2 | [`transform`](#transform) | The prepared ZIP and county scripts or a handler package | A ZIP of lexicon data-group files |
| 2b | [`package`](#package) | Prepared ZIP or directory and a single `handler.js` | Verified `property.car`, deterministic `hashed.zip`, and `hash-results.csv` |
| 3 | [`validate`](#validate) | Property outputs, or a county CAR | A CSV of findings |
| 4 | [`hash`](#hash) | A directory of property outputs | Hashed ZIPs, a CSV of CIDs and a county CAR |
| 5 | [`export-tables`](#export-tables) | A county CAR | Parquet tables, `tables.car` and an Atlas page entry |
| 6 | [`upload`](#upload) | A county CAR or a tables directory | The content on an IPFS node, verified |

## Installation

Choose one. Node is not needed.

**Download a binary.** Each build has one archive per platform, `elephant-cli-<target>.tar.gz`, and their sums in `SHA256SUMS`:

| Platform | `<target>` |
| --- | --- |
| Linux x86_64 | `x86_64-unknown-linux-gnu` |
| Linux arm64 | `aarch64-unknown-linux-gnu` |
| Linux x86_64, static | `x86_64-unknown-linux-musl` |
| Linux arm64, static | `aarch64-unknown-linux-musl` |
| macOS Apple silicon | `aarch64-apple-darwin` |
| macOS Intel | `x86_64-apple-darwin` |

The `gnu` binaries need glibc 2.35 or newer (Ubuntu 22.04, Debian 12). The static ones need nothing from the system: use them on AWS Lambda, Amazon Linux, Alpine and older distributions.

Every commit on `main` is published as the pre-release `build-<commit>`, a few minutes after it lands. The newest one:

```bash
target=aarch64-apple-darwin
commit=$(git ls-remote https://github.com/elephant-xyz/elephant-cli main | cut -f1)
curl -fsSL "https://github.com/elephant-xyz/elephant-cli/releases/download/build-$commit/elephant-cli-$target.tar.gz" | tar -xz
sudo mv elephant-cli /usr/local/bin/
elephant-cli --version
```

A version 2 release is a tag `v2.*` on the [releases page](https://github.com/elephant-xyz/elephant-cli/releases). `releases/latest` is the newest stable one; name a version or pre-release in the URL to pin it:

```bash
version=v2.4.0
curl -fsSL "https://github.com/elephant-xyz/elephant-cli/releases/download/$version/elephant-cli-$target.tar.gz" | tar -xz
```

**Build with cargo** (needs Rust 1.85 or newer, from <https://rustup.rs>):

```bash
cargo install --git https://github.com/elephant-xyz/elephant-cli --locked
```

The browser mechanisms of `prepare` also need the obscura headless browser. Download it from <https://github.com/h4ckf0r0day/obscura/releases> and put `obscura` on your `PATH`. Nothing else needs it.

### AWS Lambda

There is no library to import: a function in any language ships the static binary and runs it. There is no published layer either; put the binary in your own package.

1. Download the static archive for the function's architecture: `x86_64-unknown-linux-musl` for `x86_64`, `aarch64-unknown-linux-musl` for `arm64`.
2. Ship the binary with the function, in one of three ways:
   - In the deployment ZIP, next to the handler; it is then at `$LAMBDA_TASK_ROOT/elephant-cli`.
   - In a layer of your own, as `bin/elephant-cli`; Lambda puts `/opt/bin` on the `PATH`:

     ```bash
     version=v2.4.0                      # or build-<commit>
     target=aarch64-unknown-linux-musl   # for x86_64: x86_64-unknown-linux-musl
     mkdir bin
     curl -fsSL "https://github.com/elephant-xyz/elephant-cli/releases/download/$version/elephant-cli-$target.tar.gz" | tar -xz -C bin
     zip -r layer.zip bin
     aws lambda publish-layer-version --layer-name elephant-cli --zip-file fileb://layer.zip \
       --compatible-architectures arm64    # for x86_64: x86_64
     ```

   - In a container image: `COPY elephant-cli /usr/local/bin/`.
3. Set `ELEPHANT_SCHEMA_CACHE_DIR=/tmp/schema-cache`. Only `/tmp` is writable on Lambda, and the default cache directory is under the home directory: without the variable every invocation fetches the lexicon again, which takes seconds. To use no network, ship a filled cache directory with the function, name it in the variable and set `ELEPHANT_OFFLINE=1`.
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

For the browser mechanisms of `prepare`, ship obscura's `no-render` build (`obscura-<arch>-linux-no-render.tar.gz`): it runs on Lambda's glibc 2.34, and the full build needs 2.35. Put its two files, `obscura` and `obscura-worker` (about 115 MB), in a layer or in the image, and name the first in `OBSCURA_BIN`.

## Conventions

Every command follows the same rules, so the CLI is easy to script and to drive from an agent.

- **stdout carries the result.** Without options it is a short text report. With `--json` it is exactly one JSON document.
- **stderr carries everything else**: warnings, per-item errors and the reason a command could not run.
- **Exit codes:** `0` success; `1` the input was checked and failed (validation findings, a property that could not be hashed); `2` the command could not run (bad arguments, unreadable input, network or browser failure).
- **Errors with `--json`:** when a command exits `2`, stdout holds `{"error": "<reason>"}`.
- **Nothing prompts** and nothing needs a terminal. There is no update check.
- **`--help` on every command** lists its options, modes and examples.

Global options, accepted before or after the command:

| Option | Description | Default |
| --- | --- | --- |
| `--json` | Print one JSON document describing the result on stdout instead of text. | Off |
| `--schema-cache <DIR>` | Directory holding the lexicon manifest and schemas, one `<cid>.json` per schema. Also `ELEPHANT_SCHEMA_CACHE_DIR`. | `~/.elephant-cli/schema-cache` |
| `--offline` | Fetch no schemas (one missing from the cache is an error) and keep `transform` scripts off the network. Also `ELEPHANT_OFFLINE=1`. | Off |

Examples of piping:

```bash
# Exit status alone
elephant-cli validate county.car --output-csv errors.csv && echo clean

# One field of the result
elephant-cli --json hash ./county-outputs --output-car county.car | jq -r .car.root

# The findings themselves on stdout (the report moves to stderr)
elephant-cli validate county.car --output-csv - | cut -d, -f4 | sort | uniq -c
```

The lexicon manifest and every schema fetched are kept in the schema cache, so a later run with `--offline` needs no network. Without `--offline` the manifest is fetched on every run, and a fetch that fails stops the command (exit `2`): a copy from an earlier run is never used unasked.

`--schema-cache` and `--offline` belong to the commands that read lexicon schemas: `transform`, `validate`, `hash` and `export-tables`. Given on the command line to `prepare` or `upload` they are refused; set through the environment they are ignored there.

## Workflow

```text
seed.zip ──prepare──▶ prepared.zip ──transform──▶ transformed.zip
                                                        │
              one ZIP or folder per property ◀──────────┘
                             │
                         validate ──▶ errors.csv
                             │
                           hash ──▶ county.car, hash.csv, hashed ZIPs
                             │
                         validate county.car ──▶ car-errors.csv
                             │
                      export-tables ──▶ tables/, tables.car, Atlas page
                             │
                          upload ──▶ IPFS node, read back through a gateway
```

## Commands

### prepare

**Purpose:** fetch the source content for one parcel and add it to its seed ZIP.

**Required inputs**

- A seed ZIP holding `parcel.json` or `property_seed.json` (with `source_http_request` and `request_identifier`) and `address.json` or `unnormalized_address.json`. [`transform`](#transform) in seed mode writes these files.
- Or `--input-csv`: a CSV with a `request_identifier` column, together with `--multi-request-flow-file`.
- `--output-zip`.

**Mechanisms.** The first one that applies answers the seed's request:

| Order | Applies when | What it does | File written |
| --- | --- | --- | --- |
| 1 | `--browser-flow-zip` | Runs a Browser Flow v2 package: its `handler.js` drives the page and saves named captures. | `captures/<name>.html`, `captures.json` |
| 2 | `--multi-request-flow-file` | Sends every request of the flow and gathers the answers under their keys. | `<request_identifier>.json` |
| 3 | The seed's `county_name` or `county_jurisdiction` is `Orange` | Walks the Orange County, FL property appraiser API. | `<request_identifier>.json` |
| 4 | `--browser-flow-file` | Runs a browser flow, a small state machine written as JSON, and captures the page it ends on. | `<request_identifier>.html` |
| 5 | `--use-browser` and the request is a GET | Loads the page in the browser. | `<request_identifier>.html` |
| 6 | Otherwise | Sends the request as one HTTP request. | `<request_identifier>.html` or `.json` |

Mechanisms 1, 4 and 5 use the obscura browser. `prepare` starts `obscura serve` itself and stops it when done.

**Outputs**

- The output ZIP: every file of the seed ZIP plus the file or files in the table above.
- After a browser flow (mechanism 4) the seed files point at the page the flow ended on: `source_http_request` becomes that page's URL and the original request moves to `entry_http_request`.
- Captured HTML from mechanisms 1 and 4 is cleaned: scripts, styles and inline styles are removed. Mechanisms 5 and 6 keep the content as received.

**Options**

| Option | Description | Default |
| --- | --- | --- |
| `[INPUT_ZIP]` | The seed ZIP. | None |
| `--output-zip <PATH>` | ZIP to write. Required. | None |
| `--input-csv <PATH>` | A CSV with a `request_identifier` column; one output file per row, answered by the multi-request flow. | None |
| `--multi-request-flow-file <PATH>` | A multi-request flow (JSON). | None |
| `--browser-flow-file <PATH>` | A browser flow (JSON). | None |
| `--browser-flow-zip <PATH>` | A Browser Flow v2 package. | None |
| `--browser-flow-version <VERSION>` | Accepted for compatibility: `2`, with `--browser-flow-zip`. | None |
| `--use-browser` | Load the page in the browser. | Off |
| `--no-continue` | With `--use-browser`: do not click the "Continue" notice some county sites show first. | Clicks it |
| `--continue-button <SELECTOR>` | With `--use-browser`: click this element once the page has loaded. | None |
| `--ignore-captcha` | With `--use-browser`: do not wait for a reCAPTCHA redirect or treat the word as an error page. | Off |
| `--proxy <URL>` | Proxy for the browser, `http://user:password@host:port`. | None |
| `--browser <PATH>` | The obscura binary to start. Also `OBSCURA_BIN`. | `obscura` on `PATH` |
| `--cdp-url <WS_URL>` | Attach to a running browser's DevTools WebSocket instead of starting obscura. Also `ELEPHANT_CDP_URL`. | None |

**Multi-request flow.** A JSON file listing requests. `{{=it.request_identifier}}` in any string is replaced by the parcel's identifier (in a browser flow, `{{=it.<name>}}` names any stored value). Nothing else of the doT template language is filled; another `{{=...}}` expression is an error:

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

**Browser flow.** A JSON state machine. Step types: `open_page`, `wait_for_selector`, `wait_for_selector_race`, `click`, `type`, `keyboard_press`. Strings directly under `input` may use `{{=it.request_identifier}}`, `{{=it.url}}` and the `result` of earlier wait steps:

```json
{
  "starts_at": "open",
  "states": {
    "open": { "type": "open_page", "input": { "url": "{{=it.url}}" }, "next": "fill" },
    "fill": { "type": "type", "input": { "selector": "#parcel", "value": "{{=it.request_identifier}}" }, "next": "submit" },
    "submit": { "type": "keyboard_press", "input": { "key": "Enter" }, "next": "result" },
    "result": { "type": "wait_for_selector", "input": { "selector": "#details", "timeout": 30000 }, "end": true }
  }
}
```

**Browser Flow v2 package.** A ZIP with `handler.js` at its root. The handler receives `page`, `input`, `saveHtml({ name, html? })`, `saveSourceUrl(url)` and `logger`. `page` offers the part of Puppeteer's `Page` that flows use: `goto`, `url`, `content`, `evaluate`, `waitForSelector`, `waitForFunction`, `waitForNavigation`, `click`, `type`, `select`, `$`, `$$`, `$eval`, `$$eval`, `keyboard.press` and `keyboard.type`.

```js
export async function handler({ page, input, saveHtml, saveSourceUrl }) {
  await page.goto(input.url, { waitUntil: 'domcontentloaded' });
  await page.type('#parcel', input.request_identifier);
  await Promise.all([page.waitForNavigation(), page.keyboard.press('Enter')]);
  await page.waitForSelector('#details');
  await saveSourceUrl(page.url());
  await saveHtml({ name: 'property-detail' });
}
```

**Examples**

```bash
# One HTTP request
elephant-cli prepare seed.zip --output-zip prepared.zip

# A Browser Flow v2 package
elephant-cli prepare seed.zip --output-zip prepared.zip --browser-flow-zip flow.zip

# Many parcels through a multi-request flow
elephant-cli prepare --input-csv parcels.csv --multi-request-flow-file flow.json --output-zip prepared.zip
```

obscura refuses loopback and private addresses unless `OBSCURA_ALLOW_PRIVATE_NETWORK=1` is set; set it to prepare against a local test server.

### transform

**Purpose:** turn what `prepare` captured for one parcel into lexicon data-group files.

**Required inputs**

- `--input-zip`: the prepared ZIP, or for seed mode a ZIP holding `seed.csv`.
- For scripts mode, `--scripts-zip`; for handler mode, `--transform-zip`.
- The prepared ZIP holds `address.json` and `parcel.json`, except for a handler with `--data-group Mortgage`: a loan with no known parcel comes with neither, and the handler gets `input.address` and `input.parcel` as `null`. It writes the address the loan secures itself, making a [Seedless Mortgage group](#seedless-mortgage-groups).

**Modes.** The options given choose the mode:

| Mode | Options | What happens |
| --- | --- | --- |
| Seed | `--input-zip` only | The first row of `seed.csv` becomes `address.json`, `parcel.json`, `unnormalized_address.json`, `property_seed.json` and the Seed data-group root. |
| Scripts | `--scripts-zip` | `ownerMapping.js`, `structureMapping.js`, `layoutMapping.js`, `utilityMapping.js` and then `data_extractor.js` run with `input.html` (or `input.json`) and the seed files in their working directory, and write `data/*.json`. The CLI then stamps `source_http_request` and `request_identifier` on each entity, links entities to `property.json`, and writes the County and Seed data-group roots. |
| Handler | `--transform-zip` | The package's `handler.js` reads captures with `readCapture(name)` (text) or `readCaptureBytes(name)` (bytes, for a PDF or an image, which `ocr(bytes)` reads; see [Reading scanned documents](#reading-scanned-documents-ocr)) and writes through `writeJson(name, value)` and `writeRelationship({ type, name, from, to })`. The CLI builds the data-group root from the relationships written. `map(capture, selector, { entity, field })` reads one value of a capture; `transform` does not record work, see [`package --record-work`](#recording-what-a-handler-mapped). |

**Where the JavaScript runs.** County scripts and handlers run on an embedded JavaScript engine (QuickJS), not on Node. What they get:

It offers the part of Node the published county scripts use, and no more. A script that reaches for anything else fails with the name of what is missing.

- Modules: `fs` (the sync functions for reading, writing, listing and removing, and `fs/promises` with `readFile`, `writeFile`, `readdir`, `unlink`), `path`, `vm` (`runInNewContext`), `crypto` (`createHash('sha256')`), `http` and `https` (`get`), `cheerio`, `ocr` (see [Reading scanned documents](#reading-scanned-documents-ocr)), and `units` (source-unit paths: `within`, `withinJson`, `path`, `jsonPath`; see [docs/source-units.md](docs/source-units.md)). CommonJS `require` and ES module `import` both work.
- Globals: `process` (`argv`, `env`, `cwd`, `exit`, `stdout`, `stderr`), `console`, `Buffer` (UTF-8 and hex, and `Buffer.from(text, 'base64')`), `setTimeout`, `clearTimeout`, and `URL` to read a URL's parts and `searchParams` (assigning to a part has no effect).
- `toLocaleString` on numbers and `localeCompare` give the answers Node gives for `en-US`. There is no `Intl` object, and the `toLocale...` methods of dates throw: build a date's text from its parts.
- Files: only the working directory, which holds the scripts, the seed files and `input.html` or `input.json`.
- Network: `http.get` and `https.get` only, and nothing with `--offline`.
- Time: 120 seconds per script; `config.timeoutMs` for a handler.

Other npm packages are not available. `tests/fixtures/transform/engine` holds the scripts that check these behaviours against Node.

**Outputs**

- The output ZIP with a `data/` directory: entity files, relationship files, and one `<schema CID>.json` root per data group.
- In scripts mode the Seed root and `address_has_parcel.json` are written when `data/address.json` and `data/parcel.json` exist.

**Options**

| Option | Description | Default |
| --- | --- | --- |
| `--input-zip <PATH>` | The prepared ZIP. Required. | None |
| `--output-zip <PATH>` | ZIP to write. | `transformed-data.zip` |
| `--scripts-zip <PATH>` | ZIP of the five county scripts. | None |
| `--transform-zip <PATH>` | Transform v2 handler package. | None |
| `--transform-version <VERSION>` | Accepted for compatibility: `2`, with `--transform-zip`. | None |
| `--data-group <LABEL>` | Label of the data group a handler package builds; refused without `--transform-zip`. | `County` |
| `--embed-captures` | Stage each source capture (`captures.json` entries in `--transform-zip` mode, or raw HTML/JSON/CSV/TSV/XML/text files in `--scripts-zip` mode) as an individual `source_document` entity (`identity` when `<= 4 KiB`, deterministic `gzip` + base64 otherwise; a PDF is always `gzip` + base64 of its raw bytes, in parts past 512 KiB, see [Embedding PDF captures](#embedding-pdf-captures)), expose stems via `input.capture_documents` in handler mode, and auto-link `source_http_request_has_source_document` (plus `property_has_source_http_request` in scripts mode). Refused in seed mode. | Off |

**Examples**

```bash
# Seed records from a seed.csv
elephant-cli transform --input-zip seed.zip --output-zip seed-records.zip

# County scripts
elephant-cli transform --input-zip prepared.zip --scripts-zip scripts.zip --output-zip transformed.zip

# A handler package
elephant-cli transform --input-zip prepared.zip --transform-zip handler.zip --output-zip transformed.zip
```

When a script fails, the reason on stderr names the script, its exit code, and the last lines it printed. What a handler logs goes to stderr.

#### Reading scanned documents (OCR)

A handler turns a scanned PDF or an image into text in one call:

```js
export async function handler({ readCaptureBytes, ocr, writeJson }) {
  const pages = ocr(readCaptureBytes('document')); // ['text of page 1', 'text of page 2', ...]
  const parcel = pages.join('\n').match(/Parcel Identification Number:\s*([0-9-]+)/)[1];
  await writeJson('parcel', { parcel_identifier: parcel });
}
```

- `readCaptureBytes(name)` returns the capture's bytes exactly as they are on disk, as a `Buffer`. `readCapture(name)` returns text, which breaks a PDF.
- `ocr(bytes)` returns the text of each page, in page order; a blank page is an empty string. It reads PDFs and PNG, JPEG, TIFF, GIF, BMP and WebP images. Other bytes, an HTML page for one, fail with an error naming the formats, never with empty text.
- `ocr(bytes, { engines: true })` returns each page's text per engine instead: `{ vision, livetext }` on macOS, `{ tesseract }` elsewhere. This is the page shape the mortgage package's `record()` reads.
- `ocr(bytes, { pages: n })` reads only the first `n` pages (1 to 1000), or every page of a shorter document: a long PDF then costs what its first pages cost. Tesseract still reads every frame of a multi-page image. The mortgage package reads its first 4 pages this way. It combines with `engines`.
- Limits: a document may have at most 1000 pages, unless `pages` asks for fewer. `ocr` stops at the handler's time limit (`config.timeoutMs`, or `--timeout-ms` for `package`), killing the programs it started.
- Both are handler arguments in `transform` and in [`package`](#package). County scripts get `ocr` with `require('ocr')` and read the bytes with `fs.readFileSync`.
- Each document logs its page count, the seconds it took and the engines to stderr: `ocr: 10 pages in 15.80s (vision, livetext)`.

**The engines.** One per platform:

| Platform | Engine | Needs |
| --- | --- | --- |
| macOS (the mining node) | Apple Vision, and LiveText when it works. The reader is the mining node's (elephant-xyz/mining-node#7), and a page's text is in the reading order of the mortgage package's `orderPage`. | Nothing: the reader is built into the binary. |
| Linux (CI, AWS Lambda) | [Tesseract](https://github.com/tesseract-ocr/tesseract), with poppler's `pdfinfo` and `pdftoppm` for PDFs. | `sudo apt-get install tesseract-ocr poppler-utils` |

- LiveText is a private Apple API, so a macOS update can break it. When it fails on any page of a document, that document's pages carry Vision's text alone.
- A page is rendered at 300 dpi, or smaller so that its long side is at most 3300 pixels, a few pages at a time.
- Vision reads each page in two halves, top and bottom, that overlap by a few lines; each line is read once, from the half that holds it whole. On a whole page Vision can merge or leave out a block of dense text that it reads exactly in a smaller crop: on the standard 3010 mortgage form it often loses paragraph (E), with the loan amount and the maturity date. Reading two halves costs about a third more Vision time than one whole page. An image under 1000 pixels tall is read whole.
- `ELEPHANT_OCR_ENGINE=tesseract` reads with Tesseract on macOS too (after `brew install tesseract poppler`), to compare the two. `apple` asks for the Apple engine, which only macOS has.
- Building elephant-cli on macOS compiles the reader with `swiftc`, which comes with the Xcode command-line tools that Rust on macOS already needs.

**Example.** [`examples/ocr`](examples/ocr) holds a handler that reads a two-page scanned mortgage and takes its parcel number out with a regex. `input.zip` and `handler.zip` are its `input/` and `handler/` zipped. From the repository root:

```bash
elephant-cli transform --input-zip examples/ocr/input.zip --transform-zip examples/ocr/handler.zip --output-zip ocr.zip
```

It prints each page the handler logged, then `ocr: 2 pages in <seconds>s`, and writes `data/parcel.json` with `"parcel_identifier": "012345-0000"`. To read another document, put it at `examples/ocr/input/captures/document.pdf` and zip the input again:

```bash
(cd examples/ocr/input && zip -qrX ../input.zip address.json parcel.json captures.json captures/document.pdf)
```

### package

**Purpose:** run a Transform v2 `handler.js` in a strict QuickJS sandbox, validate against the lexicon, hash in packed layout (a data group too big for one block stays linked), self-verify the generated CAR, and write the three outputs into `--output-dir` in one process.

**Required inputs**

- `--input-zip <PATH>` or `--input-dir <PATH>`: prepared property input (`parcel.json`, `address.json`, `captures.json`, and `captures/*`). With `--data-group Mortgage`, an input with neither `parcel.json` nor `address.json` is a [Seedless Mortgage group](#seedless-mortgage-groups).
- `--handler <PATH>`: path to a single `handler.js` file (ESM or CommonJS).
- `--data-group <LABEL>`: lexicon data-group label the handler builds (for example, `County`).
- `--output-dir <DIR>`: destination directory for outputs.

**Strict sandbox & guarantees**

- No network (`http`/`https`/`fetch` unavailable even when schemas are online), no filesystem (`fs`/`fs/promises` unavailable), no `globalThis.__host`, and allowlist-only module imports (`cheerio`, `crypto`, `path`, `units`). Handlers get `readCaptureBytes` and `ocr` as arguments, as in [`transform`](#reading-scanned-documents-ocr).
- Hard timeout (`--timeout-ms`, clamped to `min(--timeout-ms, config.timeoutMs)` with a watchdog thread).
- Bounded `console.*` buffers (64 KiB) never written to CLI stdout.
- Bounded handler output: at most `--max-output-files` files (default 100,000) and 16 MiB in total.
- Immutable Seed handling: `address`, `parcel`, and `address_has_parcel` are pre-loaded from input and reserved; `request_identifier` and default `source_http_request` are stamped in Rust.
- Seed without an address (`--property-seed`, off by default): an input with no `address.json` gets the lexicon's Seed `property_has_parcel` from its `property.json` and `parcel.json` (the Seed Atlas published for parcels with no situs). `property` and `property_has_parcel` are then reserved too, and the handler reads the property as `input.property` (`input.address` is `null`). Inputs with an `address.json` are unaffected.
- Seedless Mortgage group (`--data-group Mortgage`, an input with neither `address.json` nor `parcel.json`, no `--property-seed` or `--seed-evidence`): no Seed is staged, the handler gets `input.address` and `input.parcel` as `null` and writes the address the loan secures itself (`address`, `parcel` and `address_has_parcel` are not reserved), and the group is hashed by its own root CID. The `--json` document gives it as `group_cid` in place of `property_cid`, the text report as `Group CID`, and `hash-results.csv` leaves `propertyCid` empty, as [`hash`](#hash) does. Any other data group, or a Mortgage input with only one of the two files, still needs both.
- When the Seed schema requires sources, put the original capture first in `captures.json` and supply the request as `source_http_request.json` or a GET `sourceUrl` in `captures.json`. Both Seed forms link this first request and document. The target group links the current captures.
- Use the same `--seed-evidence ./parcel-12345.json` for every group and refresh of a property. Preserve this file with the input. It contains the original request and page, bound to the CID of the address (or property) and parcel Seed. Reusing it for another identity fails. Without it, changing the first capture changes the property CID. Moving from a source-free Seed to a sourced one changes the CID once.
- Packed where it fits: the data group is written as one [packed](#packed-data-groups) block, or, when that block would pass 1,048,576 bytes, linked (one block per file), as `hash` does; `counts.linked` says which. `layout` stays `"packed"`. Fails with `empty_group` if 0 relationships are emitted.
- No block over 2 MiB (2,097,152 bytes), the most Kubo's `dag/import` and bitswap take. A linked root that would pass it (it lists every relationship, about 30,000 of them) is [split](#split-data-group-roots), as `hash` does. Any other block over 2 MiB, such as one huge entity, fails the run with `block_too_large`, naming each block.

**Outputs** (written to `--output-dir` only when all stages succeed)

- `property.car`: verified single-property CARv1 archive.
- `hashed.zip`: deterministic ZIP (`1980-01-01T00:00:00Z` mtime, sorted entries).
- `hash-results.csv`: data-group CID summary CSV.

**Options**

| Option | Description | Default |
| --- | --- | --- |
| `--input-zip <PATH>` | Prepared input ZIP (mutually exclusive with `--input-dir`). | None |
| `--input-dir <PATH>` | Prepared input directory (mutually exclusive with `--input-zip`). | None |
| `--handler <PATH>` | Path to `handler.js`. Required. | None |
| `--data-group <LABEL>` | Data-group label to build. Required. | None |
| `--output-dir <DIR>` | Output directory for the three artifacts. Required. | None |
| `--timeout-ms <MS>` | Hard JavaScript execution ceiling (`1..=600000`). | `15000` |
| `--max-output-files <N>` | Most files (entities and relationships) the handler may write, `1..=1000000`. Also `ELEPHANT_MAX_OUTPUT_FILES`. The 16 MiB output size cap still applies. A parcel of 60,036 files gives a `hashed.zip` of 27.4 MB. | `100000` |
| `--property-seed` | When the input has no `address.json`, build the Seed from its `property.json` and `parcel.json` (`property_has_parcel`) instead of failing. Inputs with an `address.json` keep the address Seed. | Off |
| `--embed-captures` | Stage each capture from `captures.json` as an individual `source_document` entity (`identity` when `<= 4 KiB`, deterministic `gzip` + base64 otherwise; a PDF is always `gzip` + base64 of its raw bytes, in parts past 512 KiB, see [Embedding PDF captures](#embedding-pdf-captures)) inside the packed data group, expose stems via `input.capture_documents`, and auto-link `source_http_request_has_source_document` for each capture without a direct request link. A work link alone still needs a request link. | Automatic when required by the Seed or target schema |
| `--seed-evidence FILE` | Reuse the first validated Seed request and document for this property. If the file is absent, create it after CAR validation. Requires a Seed schema with mandatory sources. | Off |
| `--record-work` | Record what the handler read with `map` in the work ledger of its capture's `source_document`, linked from every entity mapped. Needs `--embed-captures`. Without it `map` only returns the value. See [Recording what a handler mapped](#recording-what-a-handler-mapped). | Off |
| `--json` | Emit single `schema_version: 1` JSON document on stdout (`ok: true` exit 0, typed `error_kind` exit 1, `{"error": ...}` exit 2). | Off |

**Example**

```bash
ELEPHANT_OFFLINE=1 ELEPHANT_SCHEMA_CACHE_DIR=/opt/lexicon \
  elephant-cli package \
    --input-zip prepared.zip \
    --handler handler.js \
    --data-group County \
    --output-dir ./out \
    --json
```

#### Recording what a handler mapped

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
- `{ entity, field, class }`: the output name of the entity the value goes to, its lexicon field, and its class when the
  name is not the class with `_<n>` suffixes (`geometry_polygon_1` is a `geometry`: pass `class: 'geometry'`).

`map` returns the value. With `--record-work` it also notes the [source units](docs/source-units.md) the selection
covers, with the same function `units` lists them with (`units.within` for HTML, `units.withinJson` for JSON), so a
mapped path is written exactly as the strip writes it. After the handler returns, the CLI writes what was mapped into
the [work ledger](#work-ledgers) of the capture's `source_document`, and `<class>_has_work` from each entity mapped
to it.

- A selection that covers several units (a table row, a JSON object) maps each of them.
- `null`, `""`, a missing key or an empty selection holds no unit and records nothing.
- Every other entity and relationship is what the run writes without the option: the requests still link every
  capture (`source_http_request_has_source_document`).
- `map` on an entity the handler never wrote fails the parcel (`Unknown relationship source`).
- A handler that reads captures itself keeps working; what it reads that way is not recorded.

#### Work ledgers

A work ledger is the `work` of one `source_document`: which of its source units were extracted, which the strip
kept, and which fed which field of which entity. About 15 KB for a parcel (p50 9.2 KB in Cobb, 14.9 KB in Bexar).
`package` writes one for each `source_document` with work, from two inputs:

- with `--record-work`, what the handler read with `map` from the document;
- the strip records Transform's handler wrapper writes after a county handler: `strip_work_extracted_<n>` and
  `strip_work_retained_<n>`, each `{ stage, source_units }` and linked to the document by `work_has_source_document`.
  They are the handler's intermediates: `package` always folds them into the ledger, with or without
  `--record-work` (without it, `labels` is empty), and never writes them. One of another shape fails the parcel.

The ledger links to the document by `work_has_source_document`, and every entity in its `labels` links to it by
`<class>_has_work`.

```json
{
  "version": 1,
  "source_document": "<cid>",
  "counts": { "extracted": 475, "retained": 232, "mapped": 173, "mapped_retained": 148 },
  "labels": { "deed": { "entities": ["<cid>", "<cid>"], "fields": { "book": [88, 114], "deed_type": [null, 67] } } },
  "paths": { "/html[1]/body[1]/main[1]/section[{2:5}]/div[1]": { "": 1, "/text()[1]": 0 } },
  "shapes": []
}
```

- A path ID is the position of a path among all extracted and mapped paths of the document, sorted by UTF-8 bytes.
  `labels` has, per class, the entity CIDs sorted and one cell per entity and field: `null`, a path ID, or a sorted
  list of path IDs.
- `paths` is a prefix tree of those paths: keys concatenate to a path, `""` ends a path inside the tree, and a
  terminal is `1` (extracted and retained), `0` (extracted and stripped) or `null` (mapped, never extracted).
  In a key, `{{` is a literal `{` and `{2:5}` stands for 2, 3 and 4 (`{1,7}` for 1 and 7); `[n]` stands for
  `shapes[n]`, a subtree the tree holds in more than one place.
- `counts.mapped` counts distinct mapped paths, `mapped_retained` those of them the strip kept. A mapped path the
  strip removed is kept as such.
- The encoding is byte for byte that of the reference encoder in `tests/fixtures/ledger/columns.py`; `version`
  changes with any rule that changes the bytes. The CLI reads each ledger back before writing it.
- A ledger whose `paths` nest deeper than 124 levels (a page with text at every level of more than 124 nested
  elements) fails the parcel: a packed data group that deep does not parse as JSON. So does a source unit of more than
  1024 steps.
- The names `work_ledger_<n>`, `work_ledger_<n>_has_source_document` and `<class>_has_work_ledger_<n>_<m>` are the
  CLI's.

#### Embedding PDF captures

A capture whose `type` is `pdf` or whose path ends in `.pdf` becomes a `source_document` with
`content_type: "application/pdf"`, as lexicon PR 236 defines it. Its raw bytes are gzipped
(deterministic, as for text) and base64-encoded; they are never read as text, so the bytes
come back exactly.

A PDF over 512 KiB is carried in parts, so no block passes the 2 MiB IPFS limit and the PDF
needs no pin of its own: each part is a `source_document` named `<name>#part-<n>-of-<count>`
holding the gzip of the next 512 KiB of the file, and every part is linked from the capture's
`source_http_request`. `input.capture_documents` names the first part.

```json
{
  "name": "mortgage#part-1-of-21",
  "scope": "individual",
  "content_type": "application/pdf",
  "content_encoding": "gzip",
  "content": "H4sIAAAAAAAA/+y9..."
}
```

`export-tables --decode-source-documents` writes each PDF back to
`source_documents/<property_cid>/<name>.pdf` in its output directory, its parts joined in order.

### validate

**Purpose:** check property outputs, or a county CAR, against the lexicon.

**Required inputs**

- One property ZIP or directory; or a directory whose children are property ZIPs and directories, one property each (children starting with `.` or `__` are skipped, and two children with the same name stop the run); or a county CAR (any input ending in `.car`).

**What is checked for a property**

- Every data-group root (a JSON file holding exactly `label` and `relationships`) validates against the schema the lexicon manifest gives its label, following `{"/": "./file.json"}` links to relationship and entity files.
- Every JSON file is reached by a data group. A file that is not is reported as unused.
- A [packed](#packed-data-groups) data-group root (it also holds `entities`) is checked as the linked root it stands for, with the same findings and paths. Four more findings are about the packing itself: `entities` is not an object, an entity key is not the CID of its value, a `from` or `to` names no key of `entities`, and an entity no relationship names.

In linked data groups, every relationship reference and its `from` and `to` endpoints
must be IPLD links. Use `{"/":"./file.json"}` for local input and `{"/":"<cid>"}` for
blocks in a CAR. A bare CID string or an inline object fails validation. Packed groups
use inline relationships with string keys into their own `entities` map. When the
schema requires `source_http_request_has_source_document`, supply at least one link
from an HTTP request to its captured source document.

**What is checked for a county CAR**

- **integrity:** every block's bytes hash to its CID.
- **root:** exactly one root, a `CountyIndex` version 1 with a numeric `properties` count and a `shards` array of links.
- **index:** every shard decodes, the entries add up to `properties`, and every `property_cid`, `group_cid` and `data_groups` link is in the file. An entry holds `property_cid` or `group_cid`, never both; a `group_cid` entry lists exactly that one data group, and it must be a Mortgage group. For such an entry, a finding's `property_cid` column holds the group CID.
- **graph:** every link below the root is in the file.
- **lexicon:** every data-group root listed in a shard validates against the schema it is keyed by, with links resolved from the CAR. A [packed](#packed-data-groups) root is checked as for a property, its four packing findings included.
- **orphans:** every block is reachable from the root.

The CAR is read start to end twice and never indexed as a whole. Both the layout `hash --output-car` writes (a shard's blocks right before the shard block) and a gateway export (`?format=car`: a shard's blocks right after it) are checked this way. A CAR laid out some other way gets the same findings, but the whole file is indexed in memory and the report says how many blocks were looked up by CID.

**Outputs**

- `--output-csv`: one row per finding, with the columns `property_cid,data_group_cid,file_path,error_path,error_message,currentValue,timestamp`. For a CAR, `file_path` holds the block CID and `error_path` the check name, or the JSON path for a schema error.
- stdout: the report. For a directory of properties it is `Properties processed: <n>, succeeded: <n>, failed: <n>`. For a CAR it lists blocks, properties, data groups validated and errors per check.
- Exit code `1` when anything was found.

**Options**

| Option | Description | Default |
| --- | --- | --- |
| `<INPUT>` | The property, the directory of properties, or the county CAR. | None |
| `-o, --output-csv <PATH>` | CSV file for the findings; `-` writes them to stdout. | `submit_errors.csv` |
| `--max-archive-uris <N>` | Maximum distinct `archive_ipfs_url` values allowed across a county CAR (`0` disables). Guards against accidentally using `scope: "archive"` for 1-object-per-property captures. | `1000` |

**Examples**

```bash
elephant-cli validate ./property-dir
elephant-cli validate ./county-outputs --output-csv county-errors.csv
elephant-cli validate county.car --output-csv car-errors.csv
elephant-cli --json validate county.car | jq .errors
```

### hash

**Purpose:** give every JSON file a data group reaches its canonical bytes and CID, and pack the result.

**Required inputs**

- One property ZIP or directory, or a directory of properties (the same rules as [`validate`](#validate)). Each property needs a Seed data group: its CID is the property CID.
- The one exception is a Seedless Mortgage group: a folder whose only data group is a Mortgage group, such as a loan linked by `loan_has_address` to an address no parcel is known for. It needs no Seed and is keyed by its own root CID, its group CID. See [Seedless Mortgage groups](#seedless-mortgage-groups). Any other data group without a Seed fails the property, as before.

**What happens**

- Links `{"/": "./file.json"}` are replaced by `{"/": "<cid>"}`, deepest first. A link to an image becomes the raw CID of its bytes; an `ipfs_url` naming an image becomes `ipfs://<cid>`. A link to anything else fails the data group.
- JSON is canonicalised (RFC 8785, with arrays of links sorted) and given a CIDv1: dag-json, sha2-256.
- A data group is written packed, as one block instead of one per file: see [Packed data groups](#packed-data-groups). `--linked` writes one block per file.
- A linked root over 2 MiB keeps its longest relationship lists in part blocks: see [Split data-group roots](#split-data-group-roots). Every root up to 2 MiB is written as before.
- Bytes and CIDs are identical to those of elephant-cli 1.x: with `--linked` to every 1.x release, packed to the 1.x releases that pack.

**Outputs**

- `--output-zip`: for one property, a ZIP with `<property CID>/<cid>.json` for every block and the property's images. For a directory of properties, a directory that receives one such ZIP per property.
- `--output-csv`: `propertyCid,dataGroupCid,dataCid,filePath,uploadedAt`, one row per data group. A Seedless Mortgage group's row leaves `propertyCid` empty; its group CID is `dataCid`.
- `--output-car`: the county CAR. Each property's blocks, a shard block after every 5000 properties, and the `CountyIndex` last, as the root.
- stdout: `CAR written: <path> (<n> blocks, root <cid>)`, and for a directory `Properties processed: <n>, succeeded: <n>, failed: <n>`. For one property the report names its `Property CID`, or the `Group CID` of a Seedless Mortgage group; the `--json` document gives it as `property_cid` or `group_cid`, the other `null`.
- Unless `--linked`: the `--json` document counts the data groups written packed under `packed` and those that had to stay linked under `not_packed`, Seed data groups left out, and names the first 20 of them under `not_packed_first` (`<property>: <file>`); stderr warns about them.
- Exit code `1` when a data group or a property could not be hashed; each one is named on stderr and under `errors` in the `--json` document.

**Options**

| Option | Description | Default |
| --- | --- | --- |
| `<INPUT>` | The property or the directory of properties. | None |
| `-o, --output-zip <PATH>` | Hashed ZIP, or directory of hashed ZIPs. | `hashed-data.zip` |
| `-c, --output-csv <PATH>` | CSV of data-group CIDs. | `hash-results.csv` |
| `--output-car <PATH>` | County CAR to write. | Not written |
| `--linked` | Write one block per file instead of one packed block per data group. | Off |

**Examples**

```bash
elephant-cli hash ./county-outputs \
  --output-zip ./county-hashed --output-csv county-hash.csv --output-car county.car

# One block per file, with the CIDs of elephant-cli before packing
elephant-cli hash ./county-outputs --linked \
  --output-zip ./county-hashed --output-csv county-hash.csv --output-car county.car
```

#### Packed data groups

With `--linked` a data group is written linked: a block for its root, one for every relationship file and one for every entity file. A county CAR of a large county then holds tens of millions of blocks. By default a data group is packed into one block:

```json
{
  "entities": {
    "<property CID>": { "parcel_identifier": "10-20-30-40" },
    "<address CID>": { "county_name": "Lee" }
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
- The CSV's `dataCid`, the hashed ZIP (`<property CID>/<packed CID>.json`) and the county CAR carry that one block in place of the data group's root, relationship and entity blocks. A block a linked data group still links to stays.
- [`validate`](#validate) and [`export-tables`](#export-tables) read both layouts, also mixed in one CAR, with the same findings and the same tables. [`upload`](#upload) does not look inside a CAR.

A data group stays linked, exactly as with `--linked`, when any of these holds:

- Its label is `Seed`: the CID of the Seed root is the property CID.
- A value under `relationships` is not `null`, a link or a list of links.
- A relationship is not an object whose `from` and `to` link JSON files of the property, or it holds another link.
- An entity holds a link.
- The packed block would be larger than 1,048,576 bytes.

A data group also stays linked when its packed block would not be dag-json (a key such as `constructor` in an entity), or when one of its blocks does not have the CID of its canonical JSON, which a `__proto__` key can cause. A root that is already packed in the input is written as it is, with or without the option; it has to be final (no file pointer or `ipfs_url` left to resolve), and it cannot be the Seed.

With `--linked` the output is byte for byte what elephant-cli wrote before packing. A packed data group has another CID than the linked one: hash a county data group that is already published with `--linked` to keep its CIDs.

#### Split data-group roots

A linked root lists every relationship of its data group, about 70 bytes each. Past about 30,000 relationships (a parcel with a long sales and deed history) it passes 2 MiB (2,097,152 bytes), the largest block Kubo's `dag/import` and bitswap peers take. Such a root, and only such a root, is split, with or without `--linked`:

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
- Joining the parts in order gives back the linked root byte for byte. [`validate`](#validate) checks a split root as that linked root, against the same schema, and [`export-tables`](#export-tables) exports the same tables. A part that is missing, is not a list of links or is listed twice is a finding, and so is a split other than the one `hash` writes (a root of at most 2 MiB that has parts, or lists moved in another order), so a data group has one CID.
- A root up to 2 MiB is never split, so its bytes and CID are those of earlier releases. A Seed root is never split. A root that is split already is written as it is, so `hash` gives the same CIDs for the hashed ZIP that `package` wrote.
- Readers that walk a root themselves have to join the parts; elephant-cli releases before this one report a split root as invalid.

#### Seedless Mortgage groups

Most archived mortgages print the address of the property they secure but no parcel number. Their Mortgage group links each loan to that address with `loan_has_address`, and has no Seed. Only a Mortgage group may go without a Seed. Since the Mortgage group schema of lexicon PR 236, it requires no parcel or property.

- [`transform`](#transform) runs a Mortgage handler on an input with no `address.json` or `parcel.json`.
- [`package`](#package) does the same, and writes the group's CAR, hashed ZIP and CSV keyed by its group CID (`group_cid` in `--json`).
- [`validate`](#validate) checks it like any other data group.
- [`hash`](#hash) keys it by its own root CID, its group CID, when it is the only data group in its folder. It refuses a folder that holds a Mortgage group with no Seed next to other data groups. CIDs of seeded properties are unchanged.
- In the county CAR, its shard entry is `{"data_groups": {"<Mortgage schema CID>": <group root>}, "group_cid": <group root>}`; a property's stays `{"data_groups": {...}, "property_cid": <Seed root>}`. One CAR can hold both.
- [`export-tables`](#export-tables) exports its entities and relationships with a null `property_cid`.

```bash
elephant-cli hash ./mortgages --output-zip ./hashed --output-csv hash.csv --output-car county.car
elephant-cli validate county.car --output-csv errors.csv
```

##### From PDF to validated CAR on a Mac

One archived mortgage PDF with no parcel, in a folder:

```text
loan/
  captures.json           {"sourceUrl": "...", "captures": [{"name": "document", "path": "captures/document.pdf"}, {"name": "receipt", "path": "captures/receipt.json"}]}
  captures/receipt.json   {"fips", "loans": [{"instrumentNumber", "requestIdentifier", "recordDate", "state", "county", "sourceUrl", "document": "document"}]}
  captures/document.pdf   the archived document
```

No `parcel.json` and no `address.json`: that is what makes it a Seedless Mortgage group. The handler is county-scripts' `dist/mortgage/handler.js` (`npm run build` there; see its README, "Mortgage package"). It OCRs the PDF with Apple Vision and LiveText, which can take minutes, so give it `--timeout-ms 300000`:

```bash
elephant-cli package --input-dir loan --handler dist/mortgage/handler.js --data-group Mortgage --embed-captures --timeout-ms 300000 --output-dir out
```

`out/` holds `property.car`, `hashed.zip` and `hash-results.csv`, and the report names the `Group CID`. `package` validates every record against the lexicon and verifies the CAR it wrote before it writes anything, so a CAR in `out/` is already validated; `elephant-cli validate out/property.car` checks it again on its own.

### export-tables

**Purpose:** turn a validated county CAR into Parquet tables, and write its Atlas page entry.

**Required inputs**

- A county CAR written by `hash --output-car`, with linked or [packed](#packed-data-groups) data groups: the tables are the same, but for the data-group CIDs in `properties`.
- `--output`.
- For a new Atlas page: `--atlas-page` with `--county`, `--state` and `--fips`.

**Outputs**

- `<output>/<table>/part-NNNNN.parquet`: one table per lexicon class, one per relationship type, and `properties` from the index. Which table a block belongs to comes from the schemas, never from a file name. Parts are zstd-compressed and split at `--part-size`.
- A [Seedless Mortgage group](#seedless-mortgage-groups) has no row in `properties`; its rows in the other tables have a null `property_cid` and keep `data_group_cid`. A PDF it embeds is written to `source_documents/<group cid>/<name>.pdf`.
- `<output>/tables.car`: one dag-json block, the `CountyTables` document, recording every part by CID, rows and bytes. Part CIDs are UnixFS CIDs as `ipfs add --cid-version 1 --raw-leaves` computes them.
- `--output-json`: the summary (`output`, `car`, `root`, `countyRoot`, `partSizeBytes`, `codec`, `tables`, `parts`, `exportedAt`, `atlas`), under the names 1.x gave them.
- `--json`: the same values under snake_case names (`county_root`, `part_size_bytes`, `exported_at`), with `command` and `input`, like every other command's document.
- `--atlas-page`: the county page, created or updated with `groups.<label> = { cid, schema, tables }`. Other groups and unknown keys are kept.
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
| `--decode-source-documents` | Decode `gzip`+base64 individual `source_document` rows back to plain UTF-8 (`identity`) in Parquet so ZSTD compresses boilerplate across rows and SQL engines can query HTML directly. A PDF row keeps its `gzip`+base64; its bytes are written to `source_documents/<property_cid>/<name>.pdf` in the output directory, parts joined into one file. | Off |

**Example**

```bash
elephant-cli export-tables county.car --output ./county-tables \
  --output-json county-tables.json \
  --atlas-page ./atlas/counties/IL/rock-island.json --county rock-island --state IL --fips 17161
```

### upload

**Purpose:** send a county CAR or a tables directory to an IPFS node over the Kubo RPC API, and prove it arrived.

**Required inputs**

- A county CAR (`.car`), or a tables directory written by `export-tables` (one holding `tables.car`).
- A node: a local kubo daemon by default, or `--api` with a pinning provider such as `https://rpc.filebase.io`.

**What is verified**

- For a CAR: the node reports the root the archive declares, and the gateway serves the root block with bytes that hash to its CID.
- For a tables directory: every part has the size `tables.car` records before anything is sent; the node's CID for every part equals the recorded one; then `tables.car` is imported as above and the first part is read back.

**Outputs**

- stdout and `--output-json`: `api`, `root`, `blocks` (CAR) or `countyRoot` and `parts` (tables), `gatewayUrl`, `uploadedAt`, under the names 1.x gave them.
- `--json`: the same values under snake_case names (`county_root`, `gateway_url`, `uploaded_at`), with `command` and `input`.

**Options**

| Option | Description | Default |
| --- | --- | --- |
| `<INPUT>` | The CAR or the tables directory. | None |
| `--api <URL>` | Kubo RPC API of the node. Also `IPFS_API`. | `http://127.0.0.1:5001` |
| `--token <BEARER>` | Bearer token for the API. Also `IPFS_API_TOKEN`, or the three `FILEBASE_*` variables. | None |
| `--gateway <URL>` | Gateway to read back from. Also `ELEPHANT_CAR_GATEWAY`. | The node's, or Filebase's for its API |
| `--timeout <SECONDS>` | How long to wait for the gateway to serve what was uploaded. | `300` |
| `--output-json <PATH>` | Also write the summary to this file. | Not written |
| `--chunk-bytes <BYTES>` | Split CAR uploads larger than this byte count (for example, `2g`) into chunk CARs (`pin-roots=false`, retried on transient failures) before pinning the single root CAR (`pin-roots=true`). Applies to `.car` uploads only. | Off |

**Examples**

```bash
elephant-cli upload county.car --output-json county-upload.json

export FILEBASE_ACCESS_KEY=... FILEBASE_SECRET_KEY=... FILEBASE_BUCKET=...
elephant-cli upload ./county-tables --api https://rpc.filebase.io --output-json tables-upload.json
```

### units

**Purpose:** list the source units of one captured county page: every value it holds, named by its canonical path (XPath for HTML, JSONPath for JSON; see [docs/source-units.md](docs/source-units.md)), and with a selector set, which are kept and which are boilerplate. County scripts get the same code as `require('units')`, so the paths a script maps compare with these.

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

## Publish a County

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

`hash` publishes each data group as one block per property; see [Packed data groups](#packed-data-groups). A root over 2 MiB is [split](#split-data-group-roots). Everything that reads the archive has to know both layouts. Atlas CI validates with a pinned release of elephant-cli 2: point it at a release that has this change before publishing a packed county. `validate` needs no option for either layout.

## Environment Variables

| Variable | Used by | Effect |
| --- | --- | --- |
| `ELEPHANT_SCHEMA_CACHE_DIR` | `transform`, `validate`, `hash`, `export-tables` | The schema cache directory (`--schema-cache`). |
| `ELEPHANT_OFFLINE` | `transform`, `validate`, `hash`, `export-tables` | `1` is `--offline`. |
| `ELEPHANT_SCHEMA_MANIFEST_URL` | `validate`, `hash`, `transform` | The lexicon manifest; a URL or a local file path. Default `https://lexicon.elephant.xyz/api/manifest`. |
| `ELEPHANT_OCR_ENGINE` | `transform`, `package` | The engine `ocr()` reads with: `apple` (macOS only, the default there) or `tesseract` (the default elsewhere). See [Reading scanned documents](#reading-scanned-documents-ocr). |
| `ELEPHANT_MAX_OUTPUT_FILES` | `package` | Most files a handler may write (`--max-output-files`). |
| `ELEPHANT_IPFS_GATEWAYS` | `validate`, `transform`, `export-tables` | Comma-separated gateway origins for schema fetches; replaces the defaults. |
| `IPFS_API`, `IPFS_API_TOKEN`, `ELEPHANT_CAR_GATEWAY` | `upload` | The node, its token and the readback gateway. |
| `FILEBASE_ACCESS_KEY`, `FILEBASE_SECRET_KEY`, `FILEBASE_BUCKET` | `upload` | Together they make the Filebase token when none is given. |
| `OBSCURA_BIN`, `ELEPHANT_CDP_URL` | `prepare` | The obscura binary to start, or a running browser to attach to. |
| `OBSCURA_ALLOW_PRIVATE_NETWORK` | `prepare` | `1` lets obscura reach loopback and private addresses. |
| `ELEPHANT_ORANGE_API` | `prepare` | Base URL of the Orange County API, for testing. |

## Migrating from 1.x

The commands a county publication uses keep their names and options: `validate <input> --output-csv`, `hash <input> --output-zip --output-csv --output-car`, `export-tables` with its Atlas options, and `upload` with `--api`, `--token`, `--gateway`, `--timeout` and `--output-json` all work as before. `hash` produces the same bytes and CIDs.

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
| `transform` | Scripts run as Node child processes with the CLI's `node_modules` | Scripts run on embedded QuickJS with the Node modules listed under [transform](#transform), confined to their working directory; legacy mode and the Property Improvement extractor mode are gone |
| `transform` scripts | The four mapping scripts run at once; links in a data-group root array follow directory order, which varies | They run one after another (`ownerMapping`, `structureMapping`, `layoutMapping`, `utilityMapping`, then `data_extractor`); links follow file-name order. CIDs after `hash` are the same |
| `transform` handlers | `--transform-version 2` required; no npm packages | `--transform-zip` alone is enough; `cheerio` can be imported |
| `prepare` flows | doT templates; the built-in `SEARCH_BY_PARCEL_ID` flow | Only `{{=it.<name>}}` is filled; write the flow as a `--browser-flow-file` (`--browser-flow-template` and `--browser-flow-parameters` are gone) |
| `prepare` browser | Bundled Chromium through Puppeteer | The obscura browser, installed separately; `--no-headless` is gone |
| `prepare --input-csv` | With a multi-request flow or a browser flow | With a multi-request flow only |
| `prepare` captures | Cleaned and formatted with Prettier | Cleaned, not reformatted |
| Browser Flow v2 `page` | The whole Puppeteer `Page` | The methods listed under [prepare](#prepare) |

## Development

```bash
cargo test                                   # unit and CLI tests
OBSCURA_BIN=/path/to/obscura cargo test      # also the browser tests of prepare
cargo fmt && cargo clippy --all-targets -- -D warnings
```

- The tests run the built binary on real files. Expected outputs under `tests/fixtures` were produced by elephant-cli 1.58.1 on the same inputs.
- `assets/cheerio.js` is cheerio's browser build as one file; `scripts/bundle-cheerio.sh` rebuilds it. `assets/units.js` gives source-unit paths to `units`, `learn-selectors` and scripts.
- `scripts/parity` holds the checks against elephant-cli 1.x and the fuzzers; its README says what each one needs.
- `CONTEXT.md` defines the terms used in code and documentation.
