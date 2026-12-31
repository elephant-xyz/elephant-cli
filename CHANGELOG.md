# [2.28.0](https://github.com/elephant-xyz/elephant-cli/compare/v2.27.0...v2.28.0) (2026-12-31)

### Features

* `upload` sends every CAR over 1 GiB to Filebase in parts through its S3 API, four at a time, as `upload --package` already does. An upload that breaks goes on instead of starting over. `--s3-above 99g` brings back one request up to 99 GiB (#406).

# [2.27.0](https://github.com/elephant-xyz/elephant-cli/compare/v2.26.0...v2.27.0) (2026-12-30)

### Features

* `upload --package` sends a package over 1 GiB to Filebase in parts through its S3 API, as `upload` does with a CAR over 99 GiB. A rerun goes on where an interrupted upload stopped, instead of sending the whole year again. `--s3-above` changes the size (#402).

# [2.26.0](https://github.com/elephant-xyz/elephant-cli/compare/v2.25.0...v2.26.0) (2026-12-29)

### Features

* `export-tables --by-year <FIELD>` publishes a county CAR as one package per year: it writes a list of the packages, whose CID takes the place of the CAR's root on the Atlas page and in the tables. `--by-year-over` does this only for larger CARs. `upload --by-year <FIELD> --package <YEAR>` sends one year, read out of the county CAR, and `upload` of the tables also sends the list (#397).
* `hash --drop-sources <YEARS>` writes the same records without the source archives of those years, with the same root, packages and tables. `--missing-sources` lets `hash` and `validate` accept their absence. `upload --package --read-back` checks a package on the gateway, and `upload --fetch-sources` gets missing source archives back first (#400).

# [2.25.0](https://github.com/elephant-xyz/elephant-cli/compare/v2.24.0...v2.25.0) (2026-12-29)

### Features

* `upload` sends a CAR over 99 GiB to Filebase in parts through its S3 API, because the RPC API refuses a request over 100 GiB. A part that fails is sent again on its own, and a rerun goes on where an interrupted upload stopped. `--s3-above` changes the size and `--s3-api` the address (#396).

# [2.24.0](https://github.com/elephant-xyz/elephant-cli/compare/v2.23.0...v2.24.0) (2026-12-26)

### Features

* `upload` leaves the line usable for other requests at nearly full upload speed. `--unpaced` or `ELEPHANT_UPLOAD_UNPACED=1` switches it off (#393).

### Bug Fixes

* When the server closes the connection during an upload, the error says how many bytes were sent and what the server answered (#392).

# [2.23.0](https://github.com/elephant-xyz/elephant-cli/compare/v2.22.0...v2.23.0) (2026-12-26)

### Features

* `hash --input-list <PATH>` reads the inputs of a batch from a file with a name and a path per line, instead of from one directory. The output is the same as for a directory with these files (#390).

# [2.22.0](https://github.com/elephant-xyz/elephant-cli/compare/v2.21.2...v2.22.0) (2026-12-26)

### Features

* `hash --base-car` accepts a base CAR that names an earlier schema of its data group, if every record it keeps passes the current one. The new CAR names the current schema (#385).
* `prepare` reports the HTTP status a failed workflow was last answered with, as `http_status` (#384).

### Performance

* `hash --base-car --compress-car` keeps the blocks of a compressed base in place and appends only what is new, when both files are on one disk that can clone (APFS, Btrfs) and little of the base changes. 200 MB of new records on a CAR of 30 GB took 236 MB of disk instead of a second full CAR. The root is the same. In every other case the whole CAR is written as before (#386).

# [2.21.2](https://github.com/elephant-xyz/elephant-cli/compare/v2.21.1...v2.21.2) (2026-12-25)

### Bug Fixes

* A compressed CAR may contain zstd frames that hold nothing. Node's zlib adds one when a frame ends exactly at the end of its output buffer, so some CARs that mining-node packed were refused by `hash --base-car`, `validate`, `export-tables` and `upload` (#383).

# [2.21.1](https://github.com/elephant-xyz/elephant-cli/compare/v2.21.0...v2.21.1) (2026-12-25)

### Performance

* `transform` packs an output of up to 4 MiB in memory and writes it to the disk at once, instead of in several small writes per file. An output of 34 files took 2 writes instead of 106. The bytes are the same (#382).

# [2.21.0](https://github.com/elephant-xyz/elephant-cli/compare/v2.20.0...v2.21.0) (2026-12-25)

### Features

* `hash --compress-car` writes the CAR compressed with zstd in small frames from the start, so the disk never has to hold the plain CAR. `validate`, `export-tables`, `upload` and `--base-car` read such a file as it is, and `upload` sends the plain CAR: same bytes, same root. The free space estimate counts compressed sizes. Three published county CARs took 69 to 79 % less disk; CARs of PDF files hardly shrink (#381).

# [2.20.0](https://github.com/elephant-xyz/elephant-cli/compare/v2.19.2...v2.20.0) (2026-12-25)

### Features

* `hash --base-car` also takes a CAR compressed with zstd in small frames. It unpacks only the parts it needs, in memory, so the base takes no extra disk space. The result is the same as with the uncompressed CAR (#377).

### Performance

* `validate` of a county CAR reads the file in larger pieces and takes them out of memory after use. On macOS a large CAR no longer pushes the files of other programs out of memory. There, a CAR of 29 GB with large sources took about a third less time, and one of 2.5 GB with small sources about a third more. The findings are the same (#379).

# [2.19.2](https://github.com/elephant-xyz/elephant-cli/compare/v2.19.1...v2.19.2) (2026-12-25)

### Bug Fixes

* `hash` no longer refuses an incremental build because its base holds two captures of one record. The later capture in the CAR is kept, with a warning and the counts `superseded` and `superseded_first` in the report, but only when both captures answer the same requests and those requests name the full identity. Records that differ only in their linked requests count as copies (#374).

# [2.19.1](https://github.com/elephant-xyz/elephant-cli/compare/v2.19.0...v2.19.1) (2026-12-25)

### Bug Fixes

* `transform` finds a data group whose lexicon label has stray spaces, so a publication can name `HOA` for the label `"HOA "`. The root file is written with the label exactly as the group schema spells it, and `validate` accepts it (#373).

# [2.19.0](https://github.com/elephant-xyz/elephant-cli/compare/v2.18.0...v2.19.0) (2026-12-24)

### Features

* `hash` and `export-tables` check the free disk space before and while they write. `--keep-free <BYTES>` leaves that much free. A run without enough space exits `2` with `error_kind: "insufficient_disk_space"`, removes its own unfinished files and leaves earlier outputs as they were (#368).
* `hash` puts hashed ZIPs and the CSV in place only after the CAR is complete, and refuses one path for two outputs (#368).

# [2.18.0](https://github.com/elephant-xyz/elephant-cli/compare/v2.17.3...v2.18.0) (2026-12-24)

### Features

* `transform --validate` validates staged outputs directly in memory (via `Property::staged_zip`) without re-unzipping `output.zip` or writing `validate.csv`, returning structured validation results in JSON/`serve` responses and skipping `--output-zip` writes on invalid outputs (#370).

# [2.17.3](https://github.com/elephant-xyz/elephant-cli/compare/v2.17.2...v2.17.3) (2026-12-24)

### Performance

* `transform` now unpacks inputs, runs handlers/captures/ledgers in an in-memory workspace (`MemFs`), and streams ZIP output through a 256 KiB `BufWriter` with zero temp-directory scratch files on disk (#367).

# [2.17.2](https://github.com/elephant-xyz/elephant-cli/compare/v2.17.1...v2.17.2) (2026-12-24)

### Performance

* `transform` and `serve` lazy-load `cheerio.js` only when HTML is parsed and cache compiled QuickJS bytecode across invocations with strict per-invocation isolation (#365).

# [2.17.1](https://github.com/elephant-xyz/elephant-cli/compare/v2.17.0...v2.17.1) (2026-12-24)

### Performance

* `hash` with a baseline CAR no longer writes a temporary copy of the blocks. It needs free disk space only for the new CAR. The output is byte-identical.

# [2.17.0](https://github.com/elephant-xyz/elephant-cli/compare/v2.16.0...v2.17.0) (2026-12-23)

### Features

* `hash` can use a county manifest's `publication_priority` to choose one complete record per identity across inputs and a baseline CAR. Pass `--state`, `--county` and `--data-group` with the manifest's identity fields. Evidence can match a host and an optional exact request path. Unranked groups retain their current behavior.
* Bulk handlers can stream ZIP downloads selected through public catalog form fields with `tools.capture.download`. The CLI records the encoded POST body and checks the returned filename.

### Bug Fixes

* Stop macOS OCR helpers on timeout or parent exit and clean up temporary files after cancellation.

# [2.16.0](https://github.com/elephant-xyz/elephant-cli/compare/v2.15.2...v2.16.0) (2026-12-23)

### Breaking Changes

* `hash --output-car` no longer writes `hashed-data.zip` by default when `--output-zip` is omitted (`json.output_zip` is `null`). Pass `--output-zip <PATH>` explicitly when hashed ZIPs are needed alongside a CAR; `--no-output-zip` remains accepted and non-CAR `hash` keeps the `hashed-data.zip` default.
* `prepare` removes the legacy obscura browser modes (`--use-browser`, `--browser-flow-file`, `--browser-flow-zip`, `--multi-request-flow-file`).

### Build

* Speed up release builds.

# [2.15.2](https://github.com/elephant-xyz/elephant-cli/compare/v2.15.1...v2.15.2) (2026-12-23)

### Bug Fixes

* `validate` no longer reports `valid: false` when a schema or a linked block cannot be downloaded, or is not cached with `--offline`. It exits `2` with `error` and `error_kind: "dependency_unavailable"`, for a property, a directory, a county CAR and in `serve`. Findings about the input still exit `1`.
* `serve` asks the gateways again on the next request instead of remembering a failed schema download.

# [2.15.1](https://github.com/elephant-xyz/elephant-cli/compare/v2.15.0...v2.15.1) (2026-12-23)

### Performance

* `prepare assemble` builds each record archive in memory and writes it at once, eight files at a time. The output is the same, byte for byte. Beside a process that keeps syncing the disk, a split on macOS goes from about 40 to about 750 records per second.

# [2.15.0](https://github.com/elephant-xyz/elephant-cli/compare/v2.14.1...v2.15.0) (2026-12-23)

### Features

* A county manifest source can require a browser with `browser: {required: true, engine: camoucat}`. `prepare list`, `prepare fetch` and `serve` then start one Camoucat session per invocation from the interpreter in `ELEPHANT_CAMOUCAT_PYTHON` and supply `tools.page`. There is no fallback to another transport. `prepare --plan` and the `script` of a report include the field.
* `error_kind` is `browser_unavailable` when that browser cannot start.

### Build

* The macOS binary is compiled on a Mac mini and only for version releases. `build-<commit>` pre-releases hold the Linux binaries.

# [2.14.1](https://github.com/elephant-xyz/elephant-cli/compare/v2.14.0...v2.14.1) (2026-12-23)

### Bug Fixes

* Repack the `aarch64-apple-darwin` release archive with `COPYFILE_DISABLE=1` so macOS tarballs contain only `elephant-cli` without AppleDouble (`._elephant-cli`) entries rejected by `mining-node`'s strict tar unpacker.

# [2.14.0](https://github.com/elephant-xyz/elephant-cli/compare/v2.13.1...v2.14.0) (2026-12-23)

### Features

* Add `elephant-cli serve [--threads <N>]`, a persistent NDJSON worker over stdio for `prepare fetch` (non-browser), `transform`, and per-property ZIP `validate`. Keeps warm `ureq` HTTP/TLS connection pools keyed by proxy with per-request cookie isolation, pinned-commit county script caches, compiled Lexicon validators, 16 MiB QuickJS worker stacks, and per-request `stderr` capture.

# [2.13.1](https://github.com/elephant-xyz/elephant-cli/compare/v2.13.0...v2.13.1) (2026-12-22)

### Performance

* A command reads the configuration of the county it names, no longer the files of every county. On macOS that takes a `prepare fetch` from about 0.6 to 0.03 seconds of CPU.

# [2.13.0](https://github.com/elephant-xyz/elephant-cli/compare/v2.12.0...v2.13.0) (2026-12-22)

### Features

* `hash --identity-field` keeps one record when several with the same identity state the same facts, both in the base CAR and in the batch. Such records may differ only in their individual source documents and the work ledgers of those documents. It keeps the one with the most source archives, then the lowest CID. The JSON report counts the others in `records.duplicates`.
* Records with one identity and different facts still fail. The error now names both record CIDs and the kinds of entities and relationships that differ.

# [2.12.0](https://github.com/elephant-xyz/elephant-cli/compare/v2.11.0...v2.12.0) (2026-12-21)

### Features

* `prepare --plan` includes publication identities declared by the selected county manifest.
* `hash` can rebuild a complete county CAR from a verified base CAR and a batch of new or replacement records. A matching identity replaces the whole record. Records absent from the batch stay in the result.
* `validate --expected-root` checks the CAR against the expected CID. `hash --no-output-zip` skips intermediate ZIP output.

### Upgrade notes

* Install this CLI before activating a county manifest with `publication_identities`. Groups without identities continue to use full builds.

# [2.11.0](https://github.com/elephant-xyz/elephant-cli/compare/v2.10.0...v2.11.0) (2026-12-21)

### Features

* Plan and run Manifest v1 county sources, assemble bulk archives offline, and select independent transforms. The existing four flags still select legacy handlers in counties with both layouts.
* Manifest transforms can report skipped, rejected, blocked, and retryable records with bounded reason codes. An explicit outcome exits 1 without creating a ZIP. A handler failure exits 2.
* Route individual manifest acquisitions through a loopback SOCKS5 proxy and stream ZIP attachments from supported public ASP.NET forms.

### Upgrade notes

* Install the updated CLI before enabling shared sources in the mining node. Keep legacy county entries unchanged until their publications have been migrated.

# [2.10.0](https://github.com/elephant-xyz/elephant-cli/compare/v2.9.0...v2.10.0) (2026-12-18)

### BREAKING CHANGES

* **OCR needs Apple silicon** ([#329](https://github.com/elephant-xyz/elephant-cli/pull/329)). `ocr()` runs only on macOS on Apple silicon. Elsewhere, including Linux, AWS Lambda and Intel Macs, an uncaught OCR call makes `transform` exit 2 with `ocr requires macOS on Apple silicon`. Handlers can still import the module and read capture bytes on every platform. The CLI no longer reads `ELEPHANT_OCR_ENGINE`, and per-engine results no longer include a `tesseract` field.

### Features

* **County scripts at run time** ([#332](https://github.com/elephant-xyz/elephant-cli/pull/332)). `--state`, `--county`, `--data-group` and `--source` now read the script from [elephant-xyz/cli-configurations](https://github.com/elephant-xyz/cli-configurations) `main` when the command runs, not when the CLI is built. A script merged there reaches the next run with no rebuild or release. Each commit is downloaded once into `~/.elephant-cli/cli-configurations/<commit>/`. Offline (`--offline` or `ELEPHANT_OFFLINE=1`), or when GitHub does not answer, the CLI runs the commit it last saw. Set `ELEPHANT_CLI_CONFIGURATIONS_REF` to run another branch, tag or commit, and `GITHUB_TOKEN` to raise GitHub's limit of 60 unauthenticated requests an hour. The JSON `script` names the commit that ran.

### Upgrade notes

* The first `prepare` or `transform` run with a built-in script needs network access to GitHub. With nothing downloaded and no network, it exits 2.
* Merging into cli-configurations now goes live at once. Test a cli-configurations PR end to end before merging it.
* Building from source no longer needs Git or network access: `build.rs` no longer embeds scripts, and `cli-configurations.commit` is gone.
* Run OCR transforms, such as most Mortgage scripts, on Apple silicon Macs.

# [2.9.0](https://github.com/elephant-xyz/elephant-cli/compare/v2.8.0...v2.9.0) (2026-12-18)

### Features

* **CLI updates** ([#325](https://github.com/elephant-xyz/elephant-cli/pull/325)). Run `elephant-cli update --check` to compare your installed version with the latest stable v2 release. Run `elephant-cli update` to download, verify and install it.
* **Shared Lexicon cache** ([#328](https://github.com/elephant-xyz/elephant-cli/pull/328)). Processes using the same schema cache and manifest URL share one check every 15 minutes by default. Set `ELEPHANT_SCHEMA_REFRESH_MINUTES=0` to check on every online run.

### Bug fixes

* **Tables publication** ([#327](https://github.com/elephant-xyz/elephant-cli/pull/327)). Filebase could reject a tables CAR because its links pointed outside the archive. `export-tables` now writes `tables.json` as one raw IPFS block and puts its CID in the Atlas page. `upload` pins and verifies each distinct Parquet part by CID before publishing the manifest. Retries reuse confirmed pins and verify the bytes again.

### Upgrade notes

* Upload the county CAR separately, then pass the whole tables directory to `upload`. Keep `tables.json` and `tables.car` together. Re-exporting changes the tables root. Existing DAG-JSON exports retain their original root. Readers and pinning services must retrieve each part by CID because IPFS cannot follow links inside a raw block.

# [2.8.0](https://github.com/elephant-xyz/elephant-cli/compare/v2.7.0...v2.8.0) (2026-12-17)

### Features

* **Bundled county scripts** ([#310](https://github.com/elephant-xyz/elephant-cli/pull/310)). Run `prepare list`, `prepare fetch` and `transform` without a script ZIP. Select a built-in script with `--state`, `--county`, `--data-group` and `--source`. Use `--json` to see the script path, commit and SHA-256 digest.
* **Work ledgers** ([#323](https://github.com/elephant-xyz/elephant-cli/pull/323)). `transform --embed-captures` writes one ledger per source document. Each ledger counts extracted units, retained units, mapped units and the units that were both mapped and retained. Use `map()` to link HTML or JSON values to output entities and fields. Direct reads and OCR receive no mapping credit. Unsupported formats get empty ledgers.

### Upgrade notes

* Refresh the schema cache for version 1 of `work` and the corresponding `<class>_has_work` relationships. Remove manual work records for embedded documents. Each mapped entity and field must exist in the output. Rebuilding with ledgers changes group CIDs and counts toward the 2 MiB packed group limit.
* Building from source needs Git and network access to fetch the pinned county scripts. Set `ELEPHANT_CLI_CONFIGURATIONS` to a local checkout for an offline build.

# [2.7.0](https://github.com/elephant-xyz/elephant-cli/compare/v2.6.0...v2.7.0) (2026-12-17)

### BREAKING CHANGES

* **Transform handlers** ([#320](https://github.com/elephant-xyz/elephant-cli/pull/320)). `transform` no longer accepts `--scripts-zip`. Port the five scripts to a handler that exports a `handler` function. Put `handler.js` at the root of a ZIP and pass it with `--transform-zip`. Read named captures with `readCapture` and write entities and relationships with `writeJson` and `writeRelationship`. Omitting the package still selects Seed mode and requires `seed.csv`.
* **Individual source documents** ([#316](https://github.com/elephant-xyz/elephant-cli/pull/316)). Each document must link to a single-file `tar.gz` archive. Inline sources and multipart PDFs are rejected even under older schemas. Reassemble split PDFs and rerun `transform --embed-captures` on the original captures with an updated Lexicon manifest, then validate and hash again. Expect new document and group CIDs.
* **Packed data groups** ([#318](https://github.com/elephant-xyz/elephant-cli/pull/318)). Remove `--linked` from your commands. `hash` now packs every non-Seed group into a block of at most 2 MiB. A packing failure omits that group and returns exit code 1. Check the exit code before publishing partial results.
* **One schema per CAR** ([#319](https://github.com/elephant-xyz/elephant-cli/pull/319)). Split mixed inputs by schema before running `hash --output-car`. New CARs use `DataGroupIndex` v2 and omit the Seed. ZIP and CSV outputs retain optional Seed metadata. Upgrade readers before publishing new CARs. `validate` and `export-tables` still read `CountyIndex` v1 archives subject to the individual source requirement above.

# [2.6.0](https://github.com/elephant-xyz/elephant-cli/compare/v2.5.0...v2.6.0) (2026-12-17)

### Features

* **Prepare Workflows** ([#315](https://github.com/elephant-xyz/elephant-cli/pull/315)). `prepare list` and `prepare fetch` can fill and submit a live form, download files with the tab’s cookies and take PNG screenshots. `page.goto` returns the document response and accepts a timeout. With CDP, workflows can also inspect WebSocket text frames and wait for a matching message.

### Upgrade notes

* Browser captures require an HTTP or HTTPS source URL. Send large identifiers as strings in JSON POSTs. Both HTTP and browser requests reject numbers outside JavaScript’s safe integer range so the Capture Manifest records the correct identifier.

# [2.5.0](https://github.com/elephant-xyz/elephant-cli/compare/v2.4.0...v2.5.0) (2026-12-17)

### BREAKING CHANGES

* **Removed `package`** ([#312](https://github.com/elephant-xyz/elephant-cli/pull/312)). Run `transform`, `validate` and `hash` in sequence. Review handler permissions before migrating. The strict sandbox, work ledger, `--record-work`, `--seed-evidence` and `--property-seed` have no direct replacements.
* **Intel Macs** no longer receive a prebuilt `x86_64-apple-darwin` binary ([#309](https://github.com/elephant-xyz/elephant-cli/pull/309)). The macOS download targets Apple silicon.

### Features

* **Prepare workflows** ([#311](https://github.com/elephant-xyz/elephant-cli/pull/311)). `prepare list` writes one JSON record per line for an inclusive date range. `prepare fetch` takes one record or a request ZIP and saves named captures with their source requests. Both commands run once, use HTTP directly and can attach to a running browser over CDP or WebDriver BiDi. They replace the output only on success.
* **Standalone data groups** ([#312](https://github.com/elephant-xyz/elephant-cli/pull/312)). A Seed is optional for every data group, including County. Without a Seed, each root gets its own `group_cid` and exported rows have a null `property_cid`. Upgrade pinned validators before publishing standalone groups beyond Mortgage. Pipelines that require a property should check for a populated `property_cid`.

# [2.4.0](https://github.com/elephant-xyz/elephant-cli/compare/v2.3.0...v2.4.0) (2026-12-16)

### Features

* **package:** Seedless Mortgage groups in `package` ([#303](https://github.com/elephant-xyz/elephant-cli/pull/303)). `package --data-group Mortgage` accepts an input with neither `parcel.json` nor `address.json`: the handler gets `input.address` and `input.parcel` as `null`, and the group is hashed by its own root, reported as `group_cid` in `--json` and `Group CID` in text, with `propertyCid` empty in `hash-results.csv`. Every other case still needs the Seed files, and seeded outputs are unchanged.
* **ocr:** `ocr(bytes, { pages: n })` reads only the first `n` pages (1 to 1000), on both engines, and combines with `engines` ([#307](https://github.com/elephant-xyz/elephant-cli/pull/307)). With a limit, a document over 1000 pages is read for its first pages instead of being refused.

### Bug Fixes

* **ocr:** on macOS, Vision reads each page in two halves, so it keeps blocks of dense text it merged or left out on a whole page, such as paragraph (E) of the 3010 mortgage with the loan amount and maturity date ([#306](https://github.com/elephant-xyz/elephant-cli/pull/306)). An image under 1000 pixels tall is still read whole. Vision takes about a third longer per page.

# [2.3.0](https://github.com/elephant-xyz/elephant-cli/compare/v2.2.0...v2.3.0) (2026-12-16)

### BREAKING CHANGES

* **package:** one work ledger per source document ([#302](https://github.com/elephant-xyz/elephant-cli/pull/302)). With `--record-work`, `package` writes a single `work` per `source_document` (`version`, `source_document`, `counts`, `labels`, `paths`, `shapes`) instead of one `work` per mapped field. The handler's `{stage: "extracted" | "retained", source_units}` strip records are always folded into that ledger and never written, with or without `--record-work`. Needs the `work` schema of [elephant-xyz/lexicon#237](https://github.com/elephant-xyz/lexicon/pull/237), now live; work in the old shapes no longer validates. See "Work ledgers" in the README.

# [2.2.0](https://github.com/elephant-xyz/elephant-cli/compare/v2.1.0...v2.2.0) (2026-12-16)

### Features

* **transform:** `ocr(bytes)` and `readCaptureBytes(name)` in the handler runtime of `transform` and `package` ([#297](https://github.com/elephant-xyz/elephant-cli/pull/297)). `readCaptureBytes` gives a capture's exact bytes as a Buffer. `ocr` returns a PDF's or an image's text page by page, in page order: Apple Vision on macOS (the reader is built into the binary; `ocr(bytes, { engines: true })` gives Vision and LiveText per page), Tesseract with poppler on Linux or with `ELEPHANT_OCR_ENGINE=tesseract`. It stops at the handler's time limit, reads at most 1000 pages, keeps blank pages as empty strings, refuses bytes that are neither a PDF nor an image, and logs `ocr: <n> pages in <s>s (<engines>)`. See "Reading scanned documents (OCR)" in the README.
* **hash:** Seedless Mortgage groups ([#299](https://github.com/elephant-xyz/elephant-cli/pull/299)). A folder whose only data group is a Mortgage group needs no Seed: `hash` keys it by its own root CID, and the county CAR lists it as `{data_groups, group_cid}` next to properties' `{data_groups, property_cid}`. `validate` and `export-tables` read both (`property_cid` is null for a Seedless group's rows), and `transform --data-group Mortgage` runs on an input with no `address.json` or `parcel.json`. Any other data group still needs a Seed, and CIDs of seeded properties are unchanged. See "Seedless Mortgage groups" in the README.

# [2.1.0](https://github.com/elephant-xyz/elephant-cli/compare/v2.0.0...v2.1.0) (2026-12-16)

### Features

* **capture:** embed PDF captures byte for byte ([#296](https://github.com/elephant-xyz/elephant-cli/pull/296)). `package --embed-captures` and `transform --embed-captures` type `.pdf` captures `application/pdf` and embed their raw bytes as gzip+base64, never reading them as text. A PDF over 512 KiB is carried in parts (`<name>#part-<n>-of-<count>`), so no block passes 2 MiB and the PDF needs no pin of its own. `export-tables --decode-source-documents` writes each PDF back to `source_documents/<property_cid>/<name>.pdf`, parts joined in order. Needs the `source_document` schema of [elephant-xyz/lexicon#236](https://github.com/elephant-xyz/lexicon/pull/236), now live.

# [2.0.0](https://github.com/elephant-xyz/elephant-cli/compare/v1.58.1...v2.0.0) (2026-12-16)

Elephant CLI is now a single native binary written in Rust. See "Migrating from 1.x" in the README for the full table.

### BREAKING CHANGES

* Removed commands: `validate-and-upload`, `submit-to-contract`, `check-transaction-status`, `check-gas-price`, `create-keystore`, `hex-to-cid`, `cid-to-hex`, `fetch-data`, `generate-transform`. Use `@elephant-xyz/cli@1` from npm if you need one.
* There is no npm package and no `@elephant-xyz/cli/lib`. Install a binary from the GitHub releases, or build with `cargo install`; scripts that used the library run the binary with `--json`.
* Exit codes: `1` now means the input failed its checks and `2` that the command could not run.
* stdout carries only the result (a text report, or one JSON document with `--json`); logs go to stderr. No log file, no update check, no `.env` loading.
* `transform` runs county scripts and handlers on embedded QuickJS, confined to their working directory, with `http.get` and `https.get` as their only network access. The engine offers the part of Node the published county scripts use (listed in the README), not all of it. Legacy mode and the Property Improvement extractor mode are gone.
* `prepare` drives the obscura browser instead of a bundled Chromium, and no longer reformats captured HTML with Prettier. Flow files are filled only where they say `{{=it.<name>}}`; `--browser-flow-template`, `--browser-flow-parameters` and `--no-headless` are gone, `--input-csv` takes a multi-request flow only, and a Browser Flow v2 handler gets the `page` methods listed in the README.
* `upload` sends county CARs and tables directories to a Kubo RPC API only; uploading a hashed ZIP to Pinata is gone.
* `hash` exits `1` when a data group cannot be hashed; `--property-cid` and `--max-concurrent-tasks` are gone.
* `export-tables` writes Parquet with the Apache writer: tables, columns and rows are unchanged, part bytes and the tables root differ.
* `transform` and `package` no longer stamp `source_http_request` and `request_identifier` onto entities: a request is its own `source_http_request.json`, linked through `*_has_source_http_request` relationships, and `export-tables` has no `request_identifier` column.
* In linked data groups, `validate` requires a relationship and both of its endpoints to be IPLD links (`{"/": "<cid>"}`) that resolve; a bare CID string, an inline object or a chain of links fails. Packed groups keep inline relationships whose `from` and `to` are keys of their own `entities`.

### Features

* `validate` checks a county CAR in two sequential reads on all cores, for the layout `hash` writes and for gateway exports alike.
* `--json`, `--offline` and `--schema-cache` on every command; `validate --output-csv -` writes the findings to stdout.
* `hash` produces the same bytes and CIDs as 1.x.
* `hash` writes a data group as one packed block (root, relationships and entities) instead of one block per file; `--linked` writes the layout and the CIDs of earlier versions. `validate` and `export-tables` read both layouts without an option.
* `cheerio` is built into `transform` for scripts and handlers.
* `units` lists the source units of a captured page by canonical path (XPath for HTML, JSONPath for JSON) and marks the ones a selector set strips; `learn-selectors` learns a county's selector set from sample pages. County scripts get the same paths through `require('units')`.
* Handlers get `map(capture, selector, { entity, field })`, which reads one value of a capture; `package --record-work` (with `--embed-captures`) also writes a `work` record (`stage: mapped`) for every source unit it read, in the paths `units` lists, linked from the entity and to the capture's `source_document`. Off by default; handlers that read captures themselves are unchanged.
* `package --property-seed` builds the lexicon's Seed without an address (`property_has_parcel`: the input's `property.json` and `parcel.json`) for an input with no `address.json`, so parcels Atlas published without a situs keep their property CID. Off by default; inputs with an `address.json` are unchanged.
* `package` writes a data group too big for one packed block linked, as `hash` does, instead of failing with `not_packed`; the handler's output file cap is 50,000 by default and can be set with `--max-output-files <N>` (also `ELEPHANT_MAX_OUTPUT_FILES`), so properties with many buildings or long sales and deed histories package. A block over 2 MiB, which IPFS would not take, fails the run with `block_too_large`.
* A linked data-group root over 2 MiB, which IPFS would not take, keeps its longest relationship lists in part blocks of at most 1 MiB (`{"parts": [...]}`; see "Split data-group roots" in the README). `hash` and `package` write it; `validate` and `export-tables` read it as the linked root. Roots up to 2 MiB keep their bytes and CIDs. `package`'s output file cap defaults to 100,000, so parcels such as Fulton 14 007800070969 (60,036 files, 8,892 sales, 11,116 deeds) package without dropping records.
* `transform` and `package` take `--embed-captures`, which stores each capture as a `source_document` entity in the data group. `package` turns it on when the Seed or target schema requires a source, links the first capture and its request into the Seed, and keeps that pair across refreshes with `--seed-evidence FILE`.
* `export-tables --decode-source-documents` stores gzip `source_document` content as plain text; `validate --max-archive-uris <N>` caps distinct archive URIs in a county CAR; `upload --chunk-bytes <BYTES>` uploads a large CAR in chunks and pins only its root.
* Static Linux binaries (`x86_64-unknown-linux-musl`, `aarch64-unknown-linux-musl`) that run on AWS Lambda, Amazon Linux and Alpine; the README says how to ship one with a function.

### Bug Fixes

* `export-tables` keeps every table file under `--part-size`, also for multi-byte, poorly compressible text, and bounds its memory on large counties.

## [1.58.1](https://github.com/elephant-xyz/elephant-cli/compare/v1.58.0...v1.58.1) (2025-12-26)


### Bug Fixes

* trigger new release ([599095b](https://github.com/elephant-xyz/elephant-cli/commit/599095b5572c6a51f02cdb987079b70d79d16a6c))

# [1.58.0](https://github.com/elephant-xyz/elephant-cli/compare/v1.57.0...v1.58.0) (2025-12-26)


### Bug Fixes

* downgrade version to 1.57.0 ([#235](https://github.com/elephant-xyz/elephant-cli/issues/235)) ([c8fbe29](https://github.com/elephant-xyz/elephant-cli/commit/c8fbe29b60f91b23396a0adf256c0a24a4ad08a7))
* false error from address if property validation failed ([#233](https://github.com/elephant-xyz/elephant-cli/issues/233)) ([32d9952](https://github.com/elephant-xyz/elephant-cli/commit/32d9952ad40092af70d39178ab928561d6fcf642))
* if transaction not found in the mempool it should be marked as not found ([#234](https://github.com/elephant-xyz/elephant-cli/issues/234)) ([e46abac](https://github.com/elephant-xyz/elephant-cli/commit/e46abac1ffa1e3056dabb53a8a1a607d982465f8))
* **submit:** triggering another release ([#231](https://github.com/elephant-xyz/elephant-cli/issues/231)) ([a171feb](https://github.com/elephant-xyz/elephant-cli/commit/a171feb183061cf13b9f63350451fa4b6a9ea160))


### Features

* **submit:** add configurable buffer for gas limit estimate ([#230](https://github.com/elephant-xyz/elephant-cli/issues/230)) ([5497bbf](https://github.com/elephant-xyz/elephant-cli/commit/5497bbf939d40033936296e6faed564002342150))

# [1.57.0](https://github.com/elephant-xyz/elephant-cli/compare/v1.56.3...v1.57.0) (2025-12-03)


### Features

* **checkTransactionStatus:** making checkTransaction available as li… ([#225](https://github.com/elephant-xyz/elephant-cli/issues/225)) ([cb7508d](https://github.com/elephant-xyz/elephant-cli/commit/cb7508d724df391377035f45087791c4a1dbdef0))

## [1.56.3](https://github.com/elephant-xyz/elephant-cli/compare/v1.56.2...v1.56.3) (2025-12-03)


### Bug Fixes

* shouldn't create property exemption and jurisdiction relation ([#228](https://github.com/elephant-xyz/elephant-cli/issues/228)) ([af0d040](https://github.com/elephant-xyz/elephant-cli/commit/af0d0400c86df4bb6f3da2b49e49e1685cabd5a7))

## [1.56.2](https://github.com/elephant-xyz/elephant-cli/compare/v1.56.1...v1.56.2) (2025-12-02)


### Bug Fixes

* add tax jurisdiction / exemption relationship with factsheet ([#227](https://github.com/elephant-xyz/elephant-cli/issues/227)) ([6422878](https://github.com/elephant-xyz/elephant-cli/commit/6422878d4ca1b0bd6a70a8c76aa4e1390f79d80f))

## [1.56.1](https://github.com/elephant-xyz/elephant-cli/compare/v1.56.0...v1.56.1) (2025-12-02)


### Bug Fixes

* add tax ecemption and jurisdiction relationship ([#226](https://github.com/elephant-xyz/elephant-cli/issues/226)) ([01d30c8](https://github.com/elephant-xyz/elephant-cli/commit/01d30c8d7341dbc3fbd923b76f443f472916bb61))

# [1.56.0](https://github.com/elephant-xyz/elephant-cli/compare/v1.55.3...v1.56.0) (2025-11-28)


### Features

* **check-gas-price:** add new check gas price service ([#222](https://github.com/elephant-xyz/elephant-cli/issues/222)) ([d2188b8](https://github.com/elephant-xyz/elephant-cli/commit/d2188b847545eb53b889f4173c20b7f8521c6c5e))

## [1.55.3](https://github.com/elephant-xyz/elephant-cli/compare/v1.55.2...v1.55.3) (2025-11-28)


### Bug Fixes

* add property has utility and structure back ([#223](https://github.com/elephant-xyz/elephant-cli/issues/223)) ([a70f5af](https://github.com/elephant-xyz/elephant-cli/commit/a70f5af56d3e630c97f376eaba824201fb2bd1c8))

## [1.55.2](https://github.com/elephant-xyz/elephant-cli/compare/v1.55.1...v1.55.2) (2025-11-25)


### Bug Fixes

* validation de-duplication and currentValue ([#221](https://github.com/elephant-xyz/elephant-cli/issues/221)) ([f8d5111](https://github.com/elephant-xyz/elephant-cli/commit/f8d511190c79b2f2a7d528e46c57432730f74a38))

## [1.55.1](https://github.com/elephant-xyz/elephant-cli/compare/v1.55.0...v1.55.1) (2025-11-24)


### Bug Fixes

* **validate:** throw errors when there are unused which are not referenced in Merkle relashionship file ([#219](https://github.com/elephant-xyz/elephant-cli/issues/219)) ([967d058](https://github.com/elephant-xyz/elephant-cli/commit/967d0587bf487a8ff8b4abb46a6ab83a7f728bf5))

# [1.55.0](https://github.com/elephant-xyz/elephant-cli/compare/v1.54.7...v1.55.0) (2025-11-20)


### Features

* **submit:** implement gas price for independant oracles ([#218](https://github.com/elephant-xyz/elephant-cli/issues/218)) ([fcf45d1](https://github.com/elephant-xyz/elephant-cli/commit/fcf45d1d08c138d3763942970135b85d4b8f4583))

## [1.54.7](https://github.com/elephant-xyz/elephant-cli/compare/v1.54.6...v1.54.7) (2025-11-19)


### Bug Fixes

* dump zod-to-json-schema version ([#217](https://github.com/elephant-xyz/elephant-cli/issues/217)) ([149c922](https://github.com/elephant-xyz/elephant-cli/commit/149c92203e6ad416774471358e0420a56814e3a9))

## [1.54.6](https://github.com/elephant-xyz/elephant-cli/compare/v1.54.5...v1.54.6) (2025-11-18)


### Bug Fixes

* **validate:** aggregating error and make it more readable ([#216](https://github.com/elephant-xyz/elephant-cli/issues/216)) ([219b0f3](https://github.com/elephant-xyz/elephant-cli/commit/219b0f318955aea430dde65528844a09101fc323))

## [1.54.5](https://github.com/elephant-xyz/elephant-cli/compare/v1.54.4...v1.54.5) (2025-11-12)


### Bug Fixes

* parcel_geomtry relationship is an array ([#214](https://github.com/elephant-xyz/elephant-cli/issues/214)) ([a141f92](https://github.com/elephant-xyz/elephant-cli/commit/a141f92d1622f44febb22a0c8ef0a41c55bc453a))

## [1.54.4](https://github.com/elephant-xyz/elephant-cli/compare/v1.54.3...v1.54.4) (2025-11-05)


### Bug Fixes

* **transform:** to copy over csv file and take over new relashionship… ([#213](https://github.com/elephant-xyz/elephant-cli/issues/213)) ([3dba079](https://github.com/elephant-xyz/elephant-cli/commit/3dba0796ee868d205e344b71a53e855e383e60a3))

## [1.54.3](https://github.com/elephant-xyz/elephant-cli/compare/v1.54.2...v1.54.3) (2025-10-30)


### Bug Fixes

* **transform:** adding missing properties to command ([#211](https://github.com/elephant-xyz/elephant-cli/issues/211)) ([6988c37](https://github.com/elephant-xyz/elephant-cli/commit/6988c377ff277ef5f843f382fddf9223c7c8af35))

## [1.54.2](https://github.com/elephant-xyz/elephant-cli/compare/v1.54.1...v1.54.2) (2025-10-30)


### Bug Fixes

* create property has property improvment relationship ([#210](https://github.com/elephant-xyz/elephant-cli/issues/210)) ([b3c8b37](https://github.com/elephant-xyz/elephant-cli/commit/b3c8b377d9a21cb734a36d6f86220e645858c8a9))

## [1.54.1](https://github.com/elephant-xyz/elephant-cli/compare/v1.54.0...v1.54.1) (2025-10-29)


### Bug Fixes

* Create person company has mailing address ([#209](https://github.com/elephant-xyz/elephant-cli/issues/209)) ([323580f](https://github.com/elephant-xyz/elephant-cli/commit/323580f5cf28926c7a12fb0d72cc4402860ca546))

# [1.54.0](https://github.com/elephant-xyz/elephant-cli/compare/v1.53.1...v1.54.0) (2025-10-29)


### Features

* **transform:** property improvement ([#206](https://github.com/elephant-xyz/elephant-cli/issues/206)) ([d3cc57a](https://github.com/elephant-xyz/elephant-cli/commit/d3cc57adce8161dfa6aa56c3862650cc9618fa7e))

## [1.53.1](https://github.com/elephant-xyz/elephant-cli/compare/v1.53.0...v1.53.1) (2025-10-27)


### Bug Fixes

*  fix mailing address relationship ([#205](https://github.com/elephant-xyz/elephant-cli/issues/205)) ([8164c21](https://github.com/elephant-xyz/elephant-cli/commit/8164c211156387cd134f663c9911e058808262d3))

# [1.53.0](https://github.com/elephant-xyz/elephant-cli/compare/v1.52.3...v1.53.0) (2025-10-27)


### Features

* **prepare:** support of prepare with add parcel and address json an… ([#200](https://github.com/elephant-xyz/elephant-cli/issues/200)) ([803d57b](https://github.com/elephant-xyz/elephant-cli/commit/803d57b68bb8394c0295d513fbc0c4577be250c9))

## [1.52.3](https://github.com/elephant-xyz/elephant-cli/compare/v1.52.2...v1.52.3) (2025-10-24)


### Bug Fixes

* Update county datagorup relationships ([#202](https://github.com/elephant-xyz/elephant-cli/issues/202)) ([33fe96a](https://github.com/elephant-xyz/elephant-cli/commit/33fe96a869b9a611ff8c3066cf9cf5fafe2fcf34))

## [1.52.2](https://github.com/elephant-xyz/elephant-cli/compare/v1.52.1...v1.52.2) (2025-10-24)


### Bug Fixes

* update-fact-sheet-version ([#199](https://github.com/elephant-xyz/elephant-cli/issues/199)) ([b636682](https://github.com/elephant-xyz/elephant-cli/commit/b6366820d7051a85250c7cbe393edabcc0c752b7))

## [1.52.1](https://github.com/elephant-xyz/elephant-cli/compare/v1.52.0...v1.52.1) (2025-10-21)


### Bug Fixes

* **transform:** the address.json not being copied over if transformation script generates it ([#198](https://github.com/elephant-xyz/elephant-cli/issues/198)) ([c8275d0](https://github.com/elephant-xyz/elephant-cli/commit/c8275d04570604f5672adcfca71fa37d38ea1e07))

# [1.52.0](https://github.com/elephant-xyz/elephant-cli/compare/v1.51.1...v1.52.0) (2025-10-21)


### Features

* Implement multi-requests flow feature for prepare ([#197](https://github.com/elephant-xyz/elephant-cli/issues/197)) ([ba1a5a5](https://github.com/elephant-xyz/elephant-cli/commit/ba1a5a530dc4cfef92c080f91d497e2ab22ec6a7))

## [1.51.1](https://github.com/elephant-xyz/elephant-cli/compare/v1.51.0...v1.51.1) (2025-10-16)


### Bug Fixes

* fix schema incompatibality ([#194](https://github.com/elephant-xyz/elephant-cli/issues/194)) ([88cc1c6](https://github.com/elephant-xyz/elephant-cli/commit/88cc1c6e3b5386122e78d14e41b8eeab837edb1a))

# [1.51.0](https://github.com/elephant-xyz/elephant-cli/compare/v1.50.3...v1.51.0) (2025-10-16)


### Features

* change transform, prepare and generate-transform to work with new seed group schema ([#188](https://github.com/elephant-xyz/elephant-cli/issues/188)) ([4bb2264](https://github.com/elephant-xyz/elephant-cli/commit/4bb22645605f080b4338137d57c301ad840a5b96))

## [1.50.3](https://github.com/elephant-xyz/elephant-cli/compare/v1.50.2...v1.50.3) (2025-10-16)


### Bug Fixes

* remove force capitalizeWords , take exact county name from the seed ([#193](https://github.com/elephant-xyz/elephant-cli/issues/193)) ([be70af8](https://github.com/elephant-xyz/elephant-cli/commit/be70af8d6e7bd9a37e204a0d32b3b8e59879d0f6))

## [1.50.2](https://github.com/elephant-xyz/elephant-cli/compare/v1.50.1...v1.50.2) (2025-10-16)


### Bug Fixes

* add support for wait_for_selector_race node in custom browser flows ([#192](https://github.com/elephant-xyz/elephant-cli/issues/192)) ([feb591c](https://github.com/elephant-xyz/elephant-cli/commit/feb591c19f7a8bb710b6596be39eaef401c993ff))

## [1.50.1](https://github.com/elephant-xyz/elephant-cli/compare/v1.50.0...v1.50.1) (2025-10-15)


### Bug Fixes

* Add missing documentation for features of Custom Browser Flows ([#189](https://github.com/elephant-xyz/elephant-cli/issues/189)) ([764ac34](https://github.com/elephant-xyz/elephant-cli/commit/764ac34739eef99eae3ed1315356acb26521ed85))

# [1.50.0](https://github.com/elephant-xyz/elephant-cli/compare/v1.49.1...v1.50.0) (2025-10-15)


### Features

* **cli:** add CLI update check and block startup ([#187](https://github.com/elephant-xyz/elephant-cli/issues/187)) ([5058ec7](https://github.com/elephant-xyz/elephant-cli/commit/5058ec7ba206004d10338934fc4493d1042e1b02))

## [1.49.1](https://github.com/elephant-xyz/elephant-cli/compare/v1.49.0...v1.49.1) (2025-10-09)


### Bug Fixes

* implement "validation" for continue buttons in browser flow templates ([#185](https://github.com/elephant-xyz/elephant-cli/issues/185)) ([fb8f9ac](https://github.com/elephant-xyz/elephant-cli/commit/fb8f9acd493acec9bdd606c659add142cf03c73e))

# [1.49.0](https://github.com/elephant-xyz/elephant-cli/compare/v1.48.0...v1.49.0) (2025-10-08)


### Features

* enhance browser flow templates with optional continue buttons and timeout handling ([#184](https://github.com/elephant-xyz/elephant-cli/issues/184)) ([259f16d](https://github.com/elephant-xyz/elephant-cli/commit/259f16dbe916820aef539c8e1ad38b2b20d12dbe))

# [1.48.0](https://github.com/elephant-xyz/elephant-cli/compare/v1.47.0...v1.48.0) (2025-10-03)


### Features

* add optional clear field to type input for browser flow ([#183](https://github.com/elephant-xyz/elephant-cli/issues/183)) ([ca287bb](https://github.com/elephant-xyz/elephant-cli/commit/ca287bb675963dcfe119b002c93b078229138807))

# [1.47.0](https://github.com/elephant-xyz/elephant-cli/compare/v1.46.5...v1.47.0) (2025-10-03)


### Features

* add support for custom browser flows via JSON files ([#181](https://github.com/elephant-xyz/elephant-cli/issues/181)) ([3d53780](https://github.com/elephant-xyz/elephant-cli/commit/3d53780d3e604d4da18f887106629fc35eea75a5))

## [1.46.5](https://github.com/elephant-xyz/elephant-cli/compare/v1.46.4...v1.46.5) (2025-10-03)


### Bug Fixes

* **upload:** use helper for temp dir creation ([#180](https://github.com/elephant-xyz/elephant-cli/issues/180)) ([0d6e1dc](https://github.com/elephant-xyz/elephant-cli/commit/0d6e1dc2c1d097a7a87976288e711f23de81ce04))

## [1.46.4](https://github.com/elephant-xyz/elephant-cli/compare/v1.46.3...v1.46.4) (2025-10-03)


### Bug Fixes

* **upload:** simplify upload flow and remove CSV ([#177](https://github.com/elephant-xyz/elephant-cli/issues/177)) ([3ab2f24](https://github.com/elephant-xyz/elephant-cli/commit/3ab2f2472b4e356d4e1d79b04779c63df64b663c))

## [1.46.3](https://github.com/elephant-xyz/elephant-cli/compare/v1.46.2...v1.46.3) (2025-10-02)


### Bug Fixes

* Extend api calls and data fetching logic for Orange county prepare flow ([#176](https://github.com/elephant-xyz/elephant-cli/issues/176)) ([4e80388](https://github.com/elephant-xyz/elephant-cli/commit/4e80388a2f90d79198083b8fbdf873fa438f7f8c))

## [1.46.2](https://github.com/elephant-xyz/elephant-cli/compare/v1.46.1...v1.46.2) (2025-10-02)


### Bug Fixes

* fix Orange County data retrieval by fetching parcelId from quicksearch endpoint ([#175](https://github.com/elephant-xyz/elephant-cli/issues/175)) ([cc412be](https://github.com/elephant-xyz/elephant-cli/commit/cc412bee989d46081f7b4e1cd1fa1dac0567f2ad))

## [1.46.1](https://github.com/elephant-xyz/elephant-cli/compare/v1.46.0...v1.46.1) (2025-10-02)


### Bug Fixes

* **common:** handle prettierFormat errors gracefully ([#174](https://github.com/elephant-xyz/elephant-cli/issues/174)) ([f8b5413](https://github.com/elephant-xyz/elephant-cli/commit/f8b5413accee3eb8b0476a7f0e7ebc9e91602139))

# [1.46.0](https://github.com/elephant-xyz/elephant-cli/compare/v1.45.0...v1.46.0) (2025-10-02)


### Features

* implement hardcoded API flow for Orange County data retrieval ([#172](https://github.com/elephant-xyz/elephant-cli/issues/172)) ([940aced](https://github.com/elephant-xyz/elephant-cli/commit/940acedfb78d1ac8bdc2e5e5d783304582fe634a))

# [1.45.0](https://github.com/elephant-xyz/elephant-cli/compare/v1.44.0...v1.45.0) (2025-10-01)


### Features

* **cli:** add proxy support to browser mode ([#170](https://github.com/elephant-xyz/elephant-cli/issues/170)) ([b41928a](https://github.com/elephant-xyz/elephant-cli/commit/b41928ab266c5b5a9e091b4b703fc1a5c834544e))

# [1.44.0](https://github.com/elephant-xyz/elephant-cli/compare/v1.43.0...v1.44.0) (2025-09-30)


### Features

* **browser-flow:** add iframe & details support ([#165](https://github.com/elephant-xyz/elephant-cli/issues/165)) ([25de5e0](https://github.com/elephant-xyz/elephant-cli/commit/25de5e018b9c80bcfa1c96487b43cac8c01d4953))

# [1.43.0](https://github.com/elephant-xyz/elephant-cli/compare/v1.42.0...v1.43.0) (2025-09-30)


### Features

* enable ignore captcha  ([#168](https://github.com/elephant-xyz/elephant-cli/issues/168)) ([d1101ff](https://github.com/elephant-xyz/elephant-cli/commit/d1101ffe935d4fa5d9affc40bbf37ea91753a5c1))

# [1.42.0](https://github.com/elephant-xyz/elephant-cli/compare/v1.41.2...v1.42.0) (2025-09-30)


### Features

* add reCAPTCHA handling and improve error detection logic ([#166](https://github.com/elephant-xyz/elephant-cli/issues/166)) ([1724014](https://github.com/elephant-xyz/elephant-cli/commit/17240146fe5cecd5af681561e58648d921568f35))

## [1.41.2](https://github.com/elephant-xyz/elephant-cli/compare/v1.41.1...v1.41.2) (2025-09-29)


### Bug Fixes

* Remove trailing slashes from final URLs in common and browser flow ([#161](https://github.com/elephant-xyz/elephant-cli/issues/161)) ([60fdc1a](https://github.com/elephant-xyz/elephant-cli/commit/60fdc1ac7ef4040665b97180ae735292fa5863ae))

## [1.41.1](https://github.com/elephant-xyz/elephant-cli/compare/v1.41.0...v1.41.1) (2025-09-29)


### Bug Fixes

* **deps:** update @langchain/openai and add openai ([#160](https://github.com/elephant-xyz/elephant-cli/issues/160)) ([aab6078](https://github.com/elephant-xyz/elephant-cli/commit/aab6078d3a9de626d727185339b4b9a0c0d5133a))

# [1.41.0](https://github.com/elephant-xyz/elephant-cli/compare/v1.40.0...v1.41.0) (2025-09-29)


### Features

* **generate-transform:** support --error-csv for repair ([#159](https://github.com/elephant-xyz/elephant-cli/issues/159)) ([6922964](https://github.com/elephant-xyz/elephant-cli/commit/69229640484ec9383330bd7f5221d877049b0e67))

# [1.40.0](https://github.com/elephant-xyz/elephant-cli/compare/v1.39.4...v1.40.0) (2025-09-26)


### Features

* Add support for a second continue/accept button in `SEARCH_BY_PARCEL_ID` workflow ([#158](https://github.com/elephant-xyz/elephant-cli/issues/158)) ([2cc7e88](https://github.com/elephant-xyz/elephant-cli/commit/2cc7e889305a10a98356df37635251b99c49ec70))

## [1.39.4](https://github.com/elephant-xyz/elephant-cli/compare/v1.39.3...v1.39.4) (2025-09-26)


### Bug Fixes

* **common:** update browser launch logic ([#157](https://github.com/elephant-xyz/elephant-cli/issues/157)) ([24cebc8](https://github.com/elephant-xyz/elephant-cli/commit/24cebc8fcf87573235cf3319473a16198d8654f5))

## [1.39.3](https://github.com/elephant-xyz/elephant-cli/compare/v1.39.2...v1.39.3) (2025-09-26)


### Bug Fixes

* Remove redundant wait node functionality from browser flow ([9a76dfc](https://github.com/elephant-xyz/elephant-cli/commit/9a76dfc9cc1bde0100ee6a18dd2b4b748ca7a995))

## [1.39.2](https://github.com/elephant-xyz/elephant-cli/compare/v1.39.1...v1.39.2) (2025-09-26)


### Bug Fixes

* Add wait node functionality to browser flow ([#155](https://github.com/elephant-xyz/elephant-cli/issues/155)) ([3fd64b0](https://github.com/elephant-xyz/elephant-cli/commit/3fd64b05eece7d57a70c6433aefb17450a4438d8))

## [1.39.1](https://github.com/elephant-xyz/elephant-cli/compare/v1.39.0...v1.39.1) (2025-09-25)


### Bug Fixes

* **transform:** Removing fact sheet relashionship creation from seed transformation ([#147](https://github.com/elephant-xyz/elephant-cli/issues/147)) ([cf647a4](https://github.com/elephant-xyz/elephant-cli/commit/cf647a40f114b7b56fa38b70d5b6da9fb3bd5f60))

# [1.39.0](https://github.com/elephant-xyz/elephant-cli/compare/v1.38.1...v1.39.0) (2025-09-25)


### Features

* Add coordinates to seed ([#153](https://github.com/elephant-xyz/elephant-cli/issues/153)) ([1e3e56e](https://github.com/elephant-xyz/elephant-cli/commit/1e3e56e62df9c38195588e6f68df322bd499df1f))

## [1.38.1](https://github.com/elephant-xyz/elephant-cli/compare/v1.38.0...v1.38.1) (2025-09-24)


### Bug Fixes

* **prepare:** adding simple continue button ([#150](https://github.com/elephant-xyz/elephant-cli/issues/150)) ([a72525e](https://github.com/elephant-xyz/elephant-cli/commit/a72525e64853108b0972d363025239d5732654b6))

# [1.38.0](https://github.com/elephant-xyz/elephant-cli/compare/v1.37.0...v1.38.0) (2025-09-24)


### Features

* Dynamic browser flows for "prepare" ([#145](https://github.com/elephant-xyz/elephant-cli/issues/145)) ([1fc38ff](https://github.com/elephant-xyz/elephant-cli/commit/1fc38ffb6e7d5e492a8de219aedb4226ab6c8bce))

# [1.37.0](https://github.com/elephant-xyz/elephant-cli/compare/v1.36.0...v1.37.0) (2025-09-23)


### Features

* **generate-transform:** add script repair option ([#149](https://github.com/elephant-xyz/elephant-cli/issues/149)) ([e0dd1af](https://github.com/elephant-xyz/elephant-cli/commit/e0dd1af00ffd4074b8d900eb7c0ba0bf300ac537))

# [1.36.0](https://github.com/elephant-xyz/elephant-cli/compare/v1.35.3...v1.36.0) (2025-09-22)


### Features

* Add data dictionary support to transform ([#148](https://github.com/elephant-xyz/elephant-cli/issues/148)) ([4e59892](https://github.com/elephant-xyz/elephant-cli/commit/4e59892675b6b2ff13578749e611ef06b43471bb))

## [1.35.3](https://github.com/elephant-xyz/elephant-cli/compare/v1.35.2...v1.35.3) (2025-09-19)


### Bug Fixes

* Improve visibility for failures of transformation scripts execution in `transform` ([#146](https://github.com/elephant-xyz/elephant-cli/issues/146)) ([1232604](https://github.com/elephant-xyz/elephant-cli/commit/1232604154cfa8e89774d26e11bf2e2959e644ec))

## [1.35.2](https://github.com/elephant-xyz/elephant-cli/compare/v1.35.1...v1.35.2) (2025-09-18)


### Bug Fixes

* **prepare:** making prepare fail in case of error ([#144](https://github.com/elephant-xyz/elephant-cli/issues/144)) ([4016a1c](https://github.com/elephant-xyz/elephant-cli/commit/4016a1c734f0c6d37e22f0b818f764ae39a5470e))

## [1.35.1](https://github.com/elephant-xyz/elephant-cli/compare/v1.35.0...v1.35.1) (2025-09-16)


### Bug Fixes

* Update transaction submission to return pending status without waiting for confirmation ([#142](https://github.com/elephant-xyz/elephant-cli/issues/142)) ([6ac6a6d](https://github.com/elephant-xyz/elephant-cli/commit/6ac6a6d0e0b3cddfc18df4af3a1f9d92cadad6a9))

# [1.35.0](https://github.com/elephant-xyz/elephant-cli/compare/v1.34.3...v1.35.0) (2025-09-15)


### Features

* Encrypted JSON Wallet ([#137](https://github.com/elephant-xyz/elephant-cli/issues/137)) ([e3f9e11](https://github.com/elephant-xyz/elephant-cli/commit/e3f9e115bcd6768e34c0a0b46706fa16f4abe077))

## [1.34.3](https://github.com/elephant-xyz/elephant-cli/compare/v1.34.2...v1.34.3) (2025-09-12)


### Bug Fixes

* **prepare:** Optimized prepare ([#140](https://github.com/elephant-xyz/elephant-cli/issues/140)) ([ce1d49e](https://github.com/elephant-xyz/elephant-cli/commit/ce1d49e1d1298d065af44f0ced710d6779d964df))

## [1.34.2](https://github.com/elephant-xyz/elephant-cli/compare/v1.34.1...v1.34.2) (2025-09-12)


### Bug Fixes

* update @elephant-xyz/fact-sheet to version 1.2.3 ([#141](https://github.com/elephant-xyz/elephant-cli/issues/141)) ([c94df41](https://github.com/elephant-xyz/elephant-cli/commit/c94df410924df7394cc969bd79ccbf130a585b60))

## [1.34.1](https://github.com/elephant-xyz/elephant-cli/compare/v1.34.0...v1.34.1) (2025-09-11)


### Bug Fixes

* export preapare and PreapreOptions ([#139](https://github.com/elephant-xyz/elephant-cli/issues/139)) ([6df68cb](https://github.com/elephant-xyz/elephant-cli/commit/6df68cb9b64cdcffc87d015b655aaf2859a19cf1))

# [1.34.0](https://github.com/elephant-xyz/elephant-cli/compare/v1.33.0...v1.34.0) (2025-09-10)


### Features

* provide commands as lib ([#138](https://github.com/elephant-xyz/elephant-cli/issues/138)) ([1366ac5](https://github.com/elephant-xyz/elephant-cli/commit/1366ac5cedd0b28058592849699aef0d3f53d719))

# [1.33.0](https://github.com/elephant-xyz/elephant-cli/compare/v1.32.2...v1.33.0) (2025-09-10)


### Features

* Refactor fact-sheet usage with importing package directly. ([#136](https://github.com/elephant-xyz/elephant-cli/issues/136)) ([93a5e90](https://github.com/elephant-xyz/elephant-cli/commit/93a5e90e7726ea18a47fe24d07b2c34e35aca896))

## [1.32.2](https://github.com/elephant-xyz/elephant-cli/compare/v1.32.1...v1.32.2) (2025-09-10)


### Bug Fixes

* update bin to use dist/index.js ([#134](https://github.com/elephant-xyz/elephant-cli/issues/134)) ([2fa896f](https://github.com/elephant-xyz/elephant-cli/commit/2fa896f44a66a81d69557cfb7b3f370877d11804))

## [1.32.1](https://github.com/elephant-xyz/elephant-cli/compare/v1.32.0...v1.32.1) (2025-09-09)


### Bug Fixes

* **factsheet:** fixing the command for fact sheet ([#133](https://github.com/elephant-xyz/elephant-cli/issues/133)) ([75dbe6a](https://github.com/elephant-xyz/elephant-cli/commit/75dbe6a595e833a0921984c8ecc1215e98165911))

# [1.32.0](https://github.com/elephant-xyz/elephant-cli/compare/v1.31.14...v1.32.0) (2025-09-09)


### Features

* **fact-sheet:** use npm package ([#132](https://github.com/elephant-xyz/elephant-cli/issues/132)) ([705b7e6](https://github.com/elephant-xyz/elephant-cli/commit/705b7e66e59326fcf0cd9e90d484e4054bb954c1))

## [1.31.14](https://github.com/elephant-xyz/elephant-cli/compare/v1.31.13...v1.31.14) (2025-09-08)


### Bug Fixes

* **schema-cache:** set tmp dir for cloud envs ([#130](https://github.com/elephant-xyz/elephant-cli/issues/130)) ([e1d00ce](https://github.com/elephant-xyz/elephant-cli/commit/e1d00ce9b71988eebb483bedcdfe63f4df32bf5e))

## [1.31.13](https://github.com/elephant-xyz/elephant-cli/compare/v1.31.12...v1.31.13) (2025-09-08)


### Bug Fixes

* **schema:** add logging and improve CID verification ([#129](https://github.com/elephant-xyz/elephant-cli/issues/129)) ([8a0f01c](https://github.com/elephant-xyz/elephant-cli/commit/8a0f01c83907570d019373ff2b7168119d4236ee))

## [1.31.12](https://github.com/elephant-xyz/elephant-cli/compare/v1.31.11...v1.31.12) (2025-09-08)


### Bug Fixes

* **ipfs:** verify content hash when fetching schema ([#126](https://github.com/elephant-xyz/elephant-cli/issues/126)) ([960c7c0](https://github.com/elephant-xyz/elephant-cli/commit/960c7c0a2b51737819aee8416d98f70fd9addedd))

## [1.31.11](https://github.com/elephant-xyz/elephant-cli/compare/v1.31.10...v1.31.11) (2025-09-06)


### Bug Fixes

* **submit:** fixing nonce issue ([#123](https://github.com/elephant-xyz/elephant-cli/issues/123)) ([b6bcdb7](https://github.com/elephant-xyz/elephant-cli/commit/b6bcdb73cb6992591aeecc8ccb19bf1e8474ab92))

## [1.31.10](https://github.com/elephant-xyz/elephant-cli/compare/v1.31.9...v1.31.10) (2025-09-05)


### Bug Fixes

* **prepare:** Fix 500 error for browserless request ([#122](https://github.com/elephant-xyz/elephant-cli/issues/122)) ([4b64cc8](https://github.com/elephant-xyz/elephant-cli/commit/4b64cc8b04dffa1695cdbaff026cff5d515bb5cd))

## [1.31.9](https://github.com/elephant-xyz/elephant-cli/compare/v1.31.8...v1.31.9) (2025-09-05)


### Bug Fixes

* **tranform:** Capitalize county names in output ([#121](https://github.com/elephant-xyz/elephant-cli/issues/121)) ([b576bc4](https://github.com/elephant-xyz/elephant-cli/commit/b576bc4bcae4c2a038be98232f39c31db9d9594e))

## [1.31.8](https://github.com/elephant-xyz/elephant-cli/compare/v1.31.7...v1.31.8) (2025-09-05)


### Bug Fixes

* **tranform:** add headers support to seed transformation ([#120](https://github.com/elephant-xyz/elephant-cli/issues/120)) ([774a9ae](https://github.com/elephant-xyz/elephant-cli/commit/774a9ae37911633e001c346756adc595bfe9b722))

## [1.31.7](https://github.com/elephant-xyz/elephant-cli/compare/v1.31.6...v1.31.7) (2025-09-05)


### Bug Fixes

* **tranform:** support json and body during seed transformation ([#118](https://github.com/elephant-xyz/elephant-cli/issues/118)) ([0882926](https://github.com/elephant-xyz/elephant-cli/commit/08829265f5582b633d657b1dde387d662505ab2f))

## [1.31.6](https://github.com/elephant-xyz/elephant-cli/compare/v1.31.5...v1.31.6) (2025-09-03)


### Bug Fixes

* cli exit 1 when upload to ipfs fails ([#116](https://github.com/elephant-xyz/elephant-cli/issues/116)) ([36fd870](https://github.com/elephant-xyz/elephant-cli/commit/36fd8705010ba4b8c57394e39d184dc3055822a1))

## [1.31.5](https://github.com/elephant-xyz/elephant-cli/compare/v1.31.4...v1.31.5) (2025-09-03)


### Bug Fixes

* **transform:** allow for invlaid json multiValueQueryString ([#115](https://github.com/elephant-xyz/elephant-cli/issues/115)) ([c703bd3](https://github.com/elephant-xyz/elephant-cli/commit/c703bd3091db55a13b375a27b039379592d2d0ee))

## [1.31.4](https://github.com/elephant-xyz/elephant-cli/compare/v1.31.3...v1.31.4) (2025-09-03)


### Bug Fixes

* handle empty multiValueQueryString in seed transform ([#114](https://github.com/elephant-xyz/elephant-cli/issues/114)) ([d50fa9f](https://github.com/elephant-xyz/elephant-cli/commit/d50fa9fa654426fd710592be44cfd6dcae200bdf))

## [1.31.3](https://github.com/elephant-xyz/elephant-cli/compare/v1.31.2...v1.31.3) (2025-09-02)


### Bug Fixes

* increase maxRetries from 3 to 7 in ApiSubmissionService ([#113](https://github.com/elephant-xyz/elephant-cli/issues/113)) ([a0be2ae](https://github.com/elephant-xyz/elephant-cli/commit/a0be2ae8cfca8580169ce9d4f0c0f2a0a887dd57))

## [1.31.2](https://github.com/elephant-xyz/elephant-cli/compare/v1.31.1...v1.31.2) (2025-09-02)


### Bug Fixes

* update property_has_file type to array in Relationships interface ([#112](https://github.com/elephant-xyz/elephant-cli/issues/112)) ([7f725f1](https://github.com/elephant-xyz/elephant-cli/commit/7f725f1ad8b20e22100cd4de050a21e32f78b256))

## [1.31.1](https://github.com/elephant-xyz/elephant-cli/compare/v1.31.0...v1.31.1) (2025-09-01)


### Bug Fixes

* fix ipfs download timeout ([#110](https://github.com/elephant-xyz/elephant-cli/issues/110)) ([370cc82](https://github.com/elephant-xyz/elephant-cli/commit/370cc82e719c37e65e5b1d6c23658e4045a3a38f))

# [1.31.0](https://github.com/elephant-xyz/elephant-cli/compare/v1.30.0...v1.31.0) (2025-08-27)


### Features

* **prepare:** add prepare command ([#106](https://github.com/elephant-xyz/elephant-cli/issues/106)) ([4b4c206](https://github.com/elephant-xyz/elephant-cli/commit/4b4c2065d6b0ec876c9384a6c330ccee693f6f4e))

# [1.30.0](https://github.com/elephant-xyz/elephant-cli/compare/v1.29.4...v1.30.0) (2025-08-27)


### Features

* **generate-transform:** Adding deed to generate transformation ([#105](https://github.com/elephant-xyz/elephant-cli/issues/105)) ([c7d1009](https://github.com/elephant-xyz/elephant-cli/commit/c7d1009c3b4669c96971cb94c5f0ee5b1742454d))

## [1.29.4](https://github.com/elephant-xyz/elephant-cli/compare/v1.29.3...v1.29.4) (2025-08-26)


### Bug Fixes

* fix node-modules resolution ([#103](https://github.com/elephant-xyz/elephant-cli/issues/103)) ([38e3dd7](https://github.com/elephant-xyz/elephant-cli/commit/38e3dd797e4ccdf1247f22d867e94bb5e2ebf5bf))

## [1.29.3](https://github.com/elephant-xyz/elephant-cli/compare/v1.29.2...v1.29.3) (2025-08-26)


### Bug Fixes

* allow json files, corectlly resolve the node_modules path ([#102](https://github.com/elephant-xyz/elephant-cli/issues/102)) ([1c8dbe7](https://github.com/elephant-xyz/elephant-cli/commit/1c8dbe76d819b07ddaa938cb0bf2fd235608bd29))

## [1.29.2](https://github.com/elephant-xyz/elephant-cli/compare/v1.29.1...v1.29.2) (2025-08-26)


### Bug Fixes

* fix `generate-transform` failing, when there is no utilities ([#101](https://github.com/elephant-xyz/elephant-cli/issues/101)) ([5ac2261](https://github.com/elephant-xyz/elephant-cli/commit/5ac22618386df5feaa970960cea79b0e3d072819))

## [1.29.1](https://github.com/elephant-xyz/elephant-cli/compare/v1.29.0...v1.29.1) (2025-08-25)


### Bug Fixes

* fix owners data and other prompts ([#98](https://github.com/elephant-xyz/elephant-cli/issues/98)) ([44dd43f](https://github.com/elephant-xyz/elephant-cli/commit/44dd43f3985a3abf9c0d83f95d25d4690098b48e))

# [1.29.0](https://github.com/elephant-xyz/elephant-cli/compare/v1.28.4...v1.29.0) (2025-08-25)


### Features

* Export CidHexConverterService for library use in index.ts ([#97](https://github.com/elephant-xyz/elephant-cli/issues/97)) ([2e88138](https://github.com/elephant-xyz/elephant-cli/commit/2e88138c5e58882681571f901583914b0c29d258))
* generate-transform ([#96](https://github.com/elephant-xyz/elephant-cli/issues/96)) ([9a76221](https://github.com/elephant-xyz/elephant-cli/commit/9a762213a9beeb0049ac9fed7dbdb55c62293bc6))

## [1.28.4](https://github.com/elephant-xyz/elephant-cli/compare/v1.28.3...v1.28.4) (2025-08-21)


### Bug Fixes

* Fix HTML file path replacement with media directory CID ([#95](https://github.com/elephant-xyz/elephant-cli/issues/95)) ([864f7ef](https://github.com/elephant-xyz/elephant-cli/commit/864f7ef1108edcfb9f79ac5ffb5bbf12034579d3))

## [1.28.3](https://github.com/elephant-xyz/elephant-cli/compare/v1.28.2...v1.28.3) (2025-08-20)


### Bug Fixes

* `upload` command handles fact-sheet data ([#93](https://github.com/elephant-xyz/elephant-cli/issues/93)) ([b7642fa](https://github.com/elephant-xyz/elephant-cli/commit/b7642fa2d6e371e6be104d9edabcfeace78a6224))

## [1.28.2](https://github.com/elephant-xyz/elephant-cli/compare/v1.28.1...v1.28.2) (2025-08-19)


### Bug Fixes

* Ensure fact sheet relationships are always represented as arrays ([#92](https://github.com/elephant-xyz/elephant-cli/issues/92)) ([cf2417e](https://github.com/elephant-xyz/elephant-cli/commit/cf2417e4cba5796a1bf2548b0dc3e12ea87c2405))

## [1.28.1](https://github.com/elephant-xyz/elephant-cli/compare/v1.28.0...v1.28.1) (2025-08-19)


### Bug Fixes

* 'hash' command processes Fact Sheet data + remove validation from 'hash' command flow ([#91](https://github.com/elephant-xyz/elephant-cli/issues/91)) ([18c2a02](https://github.com/elephant-xyz/elephant-cli/commit/18c2a028a299391fc5a109ff26396a1fe6a85831))

# [1.28.0](https://github.com/elephant-xyz/elephant-cli/compare/v1.27.0...v1.28.0) (2025-08-19)


### Features

* Enhance `transform` command with automatic fact sheet relationship generation ([#90](https://github.com/elephant-xyz/elephant-cli/issues/90)) ([cb4131d](https://github.com/elephant-xyz/elephant-cli/commit/cb4131d5f0606bf3650b0118e820c91f2aefbff2))

# [1.27.0](https://github.com/elephant-xyz/elephant-cli/compare/v1.26.0...v1.27.0) (2025-08-18)


### Features

* Add `--inline-svg` option passed to fact-sheet generation command ([#89](https://github.com/elephant-xyz/elephant-cli/issues/89)) ([592171b](https://github.com/elephant-xyz/elephant-cli/commit/592171beabfe2dc707a7cf0321f5f35dcd0c7251))

# [1.26.0](https://github.com/elephant-xyz/elephant-cli/compare/v1.25.0...v1.26.0) (2025-08-15)


### Features

* `transform` command ([#86](https://github.com/elephant-xyz/elephant-cli/issues/86)) ([6a3add6](https://github.com/elephant-xyz/elephant-cli/commit/6a3add6be17e3992735c21aa378a9dded26bc77f))

# [1.25.0](https://github.com/elephant-xyz/elephant-cli/compare/v1.24.4...v1.25.0) (2025-08-12)


### Features

* add standalone `upload` command ([#85](https://github.com/elephant-xyz/elephant-cli/issues/85)) ([281990d](https://github.com/elephant-xyz/elephant-cli/commit/281990d871f3311e242c331d8ea7e9ef9eeae19b))

## [1.24.4](https://github.com/elephant-xyz/elephant-cli/compare/v1.24.3...v1.24.4) (2025-08-11)


### Bug Fixes

* Ensure consistent CID calculation from canonical JSON using RAW coded ([#84](https://github.com/elephant-xyz/elephant-cli/issues/84)) ([66d7291](https://github.com/elephant-xyz/elephant-cli/commit/66d72914d2985d99a7335afaaefb35e9359550df))

## [1.24.3](https://github.com/elephant-xyz/elephant-cli/compare/v1.24.2...v1.24.3) (2025-08-11)


### Bug Fixes

* Free naming datagroup files for hashing + user-provided propertyCid ([#83](https://github.com/elephant-xyz/elephant-cli/issues/83)) ([ebdc7ef](https://github.com/elephant-xyz/elephant-cli/commit/ebdc7ef8aaa395e1bc8574d99fdbf36c37c898bc))

## [1.24.2](https://github.com/elephant-xyz/elephant-cli/compare/v1.24.1...v1.24.2) (2025-08-11)


### Bug Fixes

* Update `hash` command default output CSV filename ([#82](https://github.com/elephant-xyz/elephant-cli/issues/82)) ([742de37](https://github.com/elephant-xyz/elephant-cli/commit/742de3749dc2ae07cc1f9435a5bd6c9da52daaeb))

## [1.24.1](https://github.com/elephant-xyz/elephant-cli/compare/v1.24.0...v1.24.1) (2025-08-09)


### Bug Fixes

* 'validate' & 'hash' commands singleton interface ([#81](https://github.com/elephant-xyz/elephant-cli/issues/81)) ([7076c1c](https://github.com/elephant-xyz/elephant-cli/commit/7076c1c6500a3d9182a3effee6d4cb99d0216a5b))

# [1.24.0](https://github.com/elephant-xyz/elephant-cli/compare/v1.23.3...v1.24.0) (2025-08-08)


### Features

* Add new `hash` command. ([#80](https://github.com/elephant-xyz/elephant-cli/issues/80)) ([959c42d](https://github.com/elephant-xyz/elephant-cli/commit/959c42d5a280abb24488534379443f190ea9fa92))

## [1.23.3](https://github.com/elephant-xyz/elephant-cli/compare/v1.23.2...v1.23.3) (2025-08-08)


### Bug Fixes

* **constants:** update fallback gas limit to 30M ([#79](https://github.com/elephant-xyz/elephant-cli/issues/79)) ([004ba66](https://github.com/elephant-xyz/elephant-cli/commit/004ba66c66e9749d3a352ad240c003ca651bc825))

## [1.23.2](https://github.com/elephant-xyz/elephant-cli/compare/v1.23.1...v1.23.2) (2025-08-07)


### Bug Fixes

* fix missing files in fetch-data command ([#78](https://github.com/elephant-xyz/elephant-cli/issues/78)) ([310e815](https://github.com/elephant-xyz/elephant-cli/commit/310e815d176f1e433355937f66b40d20ffa7a045))

## [1.23.1](https://github.com/elephant-xyz/elephant-cli/compare/v1.23.0...v1.23.1) (2025-08-07)


### Bug Fixes

* make `fetch-data` output zip, and fix "/" data structure ([#75](https://github.com/elephant-xyz/elephant-cli/issues/75)) ([80719fa](https://github.com/elephant-xyz/elephant-cli/commit/80719fa95130e74ead20b022801b11fa45818678))

# [1.23.0](https://github.com/elephant-xyz/elephant-cli/compare/v1.22.0...v1.23.0) (2025-08-06)


### Features

* Add `fetch-data` command ([#74](https://github.com/elephant-xyz/elephant-cli/issues/74)) ([5baed62](https://github.com/elephant-xyz/elephant-cli/commit/5baed6264507fbaa66cf05858afb1237f90c358e))

# [1.22.0](https://github.com/elephant-xyz/elephant-cli/compare/v1.21.0...v1.22.0) (2025-08-05)


### Features

* **cli:** add CID-hex conversion commands ([#73](https://github.com/elephant-xyz/elephant-cli/issues/73)) ([994c8ed](https://github.com/elephant-xyz/elephant-cli/commit/994c8ed096830aa2ca27e9c106005ec4865f09f0))

# [1.21.0](https://github.com/elephant-xyz/elephant-cli/compare/v1.20.1...v1.21.0) (2025-08-05)


### Features

* **cli:** add check-transaction-status command ([#72](https://github.com/elephant-xyz/elephant-cli/issues/72)) ([c1c82ae](https://github.com/elephant-xyz/elephant-cli/commit/c1c82aec63b357ee22d1f731641dc9596bc06bb7))

## [1.20.1](https://github.com/elephant-xyz/elephant-cli/compare/v1.20.0...v1.20.1) (2025-08-05)


### Bug Fixes

* **json-validator:** allow zero as valid currency value ([#71](https://github.com/elephant-xyz/elephant-cli/issues/71)) ([fd6d01d](https://github.com/elephant-xyz/elephant-cli/commit/fd6d01d30ce716c6f910c6b333a996b70584589c))

# [1.20.0](https://github.com/elephant-xyz/elephant-cli/compare/v1.19.0...v1.20.0) (2025-08-05)


### Features

* Allow Zip file input for multiple property objects ([#69](https://github.com/elephant-xyz/elephant-cli/issues/69)) ([e1175e9](https://github.com/elephant-xyz/elephant-cli/commit/e1175e96b7fdb3d944423e5e9cd4044b32cd728e))

# [1.19.0](https://github.com/elephant-xyz/elephant-cli/compare/v1.18.1...v1.19.0) (2025-08-05)


### Features

* Add CSV export for submitted transaction IDs ([#70](https://github.com/elephant-xyz/elephant-cli/issues/70)) ([59fa08c](https://github.com/elephant-xyz/elephant-cli/commit/59fa08caf91f5959181c46509a4ddb073b9bb682))

## [1.18.1](https://github.com/elephant-xyz/elephant-cli/compare/v1.18.0...v1.18.1) (2025-08-04)


### Bug Fixes

* increase transaction wait timeout ([#67](https://github.com/elephant-xyz/elephant-cli/issues/67)) ([7de0b0b](https://github.com/elephant-xyz/elephant-cli/commit/7de0b0b5f7c164c1d438a45f86781f9c56bd31b3))

# [1.18.0](https://github.com/elephant-xyz/elephant-cli/compare/v1.17.0...v1.18.0) (2025-08-04)


### Features

* Add `validate` command and tests for file validation against schemas. ([518f73a](https://github.com/elephant-xyz/elephant-cli/commit/518f73afe46de79ba7df378f1fa88f2cc689645f))

# [1.17.0](https://github.com/elephant-xyz/elephant-cli/compare/v1.16.5...v1.17.0) (2025-08-01)


### Features

* Implement rate limiting for Pinata uploads to prevent bursts and 429 errors ([#64](https://github.com/elephant-xyz/elephant-cli/issues/64)) ([778f829](https://github.com/elephant-xyz/elephant-cli/commit/778f8298cd68ee2d7af453eb9310cd35f19566e0))

## [1.16.5](https://github.com/elephant-xyz/elephant-cli/compare/v1.16.4...v1.16.5) (2025-07-31)


### Bug Fixes

* Fix Seed datagroup validation against the schema. ([#63](https://github.com/elephant-xyz/elephant-cli/issues/63)) ([37c3e7c](https://github.com/elephant-xyz/elephant-cli/commit/37c3e7c4b1b88cdfbc76d8f537eda60d18f63e3a))

## [1.16.4](https://github.com/elephant-xyz/elephant-cli/compare/v1.16.3...v1.16.4) (2025-07-30)


### Bug Fixes

* Fix JSON canonicalization for Seed data ([#62](https://github.com/elephant-xyz/elephant-cli/issues/62)) ([f462a91](https://github.com/elephant-xyz/elephant-cli/commit/f462a9116e25c4b158680a7ae3d41cd559603386))

## [1.16.3](https://github.com/elephant-xyz/elephant-cli/compare/v1.16.2...v1.16.3) (2025-07-29)


### Bug Fixes

* resolve county datagroup files getting folder names instead of s… ([#61](https://github.com/elephant-xyz/elephant-cli/issues/61)) ([38a7046](https://github.com/elephant-xyz/elephant-cli/commit/38a7046c9066b0ce667a1f836ad7d19f8b22ab87))

## [1.16.2](https://github.com/elephant-xyz/elephant-cli/compare/v1.16.1...v1.16.2) (2025-07-25)


### Bug Fixes

* resolve 504 error ([adb41e1](https://github.com/elephant-xyz/elephant-cli/commit/adb41e173e11c14f108f66fda85d53f93c2e2a01))

## [1.16.1](https://github.com/elephant-xyz/elephant-cli/compare/v1.16.0...v1.16.1) (2025-07-24)


### Bug Fixes

* **file-scanner:** handle symlinks and empty dirs ([#59](https://github.com/elephant-xyz/elephant-cli/issues/59)) ([75ae44d](https://github.com/elephant-xyz/elephant-cli/commit/75ae44d9a34ba13607bd1fe56b833bbce941328e))

# [1.16.0](https://github.com/elephant-xyz/elephant-cli/compare/v1.15.0...v1.16.0) (2025-07-23)


### Features

* include all site assets to the ipfs upload ([#58](https://github.com/elephant-xyz/elephant-cli/issues/58)) ([32efd91](https://github.com/elephant-xyz/elephant-cli/commit/32efd91cf64b5d20ceaaee04760d1ef286ba3176))

# [1.15.0](https://github.com/elephant-xyz/elephant-cli/compare/v1.14.0...v1.15.0) (2025-07-23)


### Features

* **validate-and-upload:** add fallback fact-sheet path ([#55](https://github.com/elephant-xyz/elephant-cli/issues/55)) ([56a7d4d](https://github.com/elephant-xyz/elephant-cli/commit/56a7d4d67abc110092ab55cfcf59e5ffd59430a8))

# [1.14.0](https://github.com/elephant-xyz/elephant-cli/compare/v1.13.1...v1.14.0) (2025-07-23)


### Features

* generate html during validate-and-upload ([#54](https://github.com/elephant-xyz/elephant-cli/issues/54)) ([e4fe805](https://github.com/elephant-xyz/elephant-cli/commit/e4fe805b7af75b3c77a79c8676c352a3eba11ae4))

## [1.13.1](https://github.com/elephant-xyz/elephant-cli/compare/v1.13.0...v1.13.1) (2025-07-23)


### Bug Fixes

* update seed CID ([139946d](https://github.com/elephant-xyz/elephant-cli/commit/139946daa28563480ca8adb4f1715bb4c56edb6f))

# [1.13.0](https://github.com/elephant-xyz/elephant-cli/compare/v1.12.0...v1.13.0) (2025-07-22)


### Features

* Images uploading ([#52](https://github.com/elephant-xyz/elephant-cli/issues/52)) ([059f51c](https://github.com/elephant-xyz/elephant-cli/commit/059f51c5bcb23599de99f7a977ab3f5284e9243c))

# [1.12.0](https://github.com/elephant-xyz/elephant-cli/compare/v1.11.1...v1.12.0) (2025-07-18)


### Features

* optional eligibility check ([#51](https://github.com/elephant-xyz/elephant-cli/issues/51)) ([2fa6dc9](https://github.com/elephant-xyz/elephant-cli/commit/2fa6dc91c64239994f7e00a10534fa053a75ed62))

## [1.11.1](https://github.com/elephant-xyz/elephant-cli/compare/v1.11.0...v1.11.1) (2025-07-18)


### Bug Fixes

* update seed CID ([#50](https://github.com/elephant-xyz/elephant-cli/issues/50)) ([788eec9](https://github.com/elephant-xyz/elephant-cli/commit/788eec9d571a87fdd6fea88d9a441e7e782ea558))

# [1.11.0](https://github.com/elephant-xyz/elephant-cli/compare/v1.10.3...v1.11.0) (2025-07-18)


### Features

* **api:** add centralized API submission mode ([#48](https://github.com/elephant-xyz/elephant-cli/issues/48)) ([68e0bbc](https://github.com/elephant-xyz/elephant-cli/commit/68e0bbc504bf8f9ba054aa6e7532cd57ee7238e9))

## [1.10.3](https://github.com/elephant-xyz/elephant-cli/compare/v1.10.2...v1.10.3) (2025-07-18)


### Bug Fixes

* **unsigned tx:** produce tx type: 2 and estimate gas before execution ([#47](https://github.com/elephant-xyz/elephant-cli/issues/47)) ([f406273](https://github.com/elephant-xyz/elephant-cli/commit/f40627313650ed7ebb1d361173ad234b44377da9))

## [1.10.2](https://github.com/elephant-xyz/elephant-cli/compare/v1.10.1...v1.10.2) (2025-07-17)


### Bug Fixes

* **constants:** update schema CID value ([#46](https://github.com/elephant-xyz/elephant-cli/issues/46)) ([ee9235a](https://github.com/elephant-xyz/elephant-cli/commit/ee9235aaa3ffea86f317af59eef879de23fd9070))

## [1.10.1](https://github.com/elephant-xyz/elephant-cli/compare/v1.10.0...v1.10.1) (2025-07-16)


### Bug Fixes

* **constants:** update schema CID value ([#45](https://github.com/elephant-xyz/elephant-cli/issues/45)) ([a444a2c](https://github.com/elephant-xyz/elephant-cli/commit/a444a2cdc193c0023ae024c2b6e2ce0a7804225b))

# [1.10.0](https://github.com/elephant-xyz/elephant-cli/compare/v1.9.0...v1.10.0) (2025-07-16)


### Features

* **validate:** enforce data group schema checks ([#44](https://github.com/elephant-xyz/elephant-cli/issues/44)) ([9400425](https://github.com/elephant-xyz/elephant-cli/commit/9400425c0be106cdde4d1c394b215aa41bd38345))

# [1.9.0](https://github.com/elephant-xyz/elephant-cli/compare/v1.8.4...v1.9.0) (2025-07-14)


### Features

* **submit:** add unsigned tx JSON dry-run export ([#42](https://github.com/elephant-xyz/elephant-cli/issues/42)) ([e7cddbd](https://github.com/elephant-xyz/elephant-cli/commit/e7cddbdf14943b8857bd80b1b6c491791674a521))

## [1.8.4](https://github.com/elephant-xyz/elephant-cli/compare/v1.8.3...v1.8.4) (2025-07-14)


### Bug Fixes

* **json-validator:** improve error messages for paths ([#41](https://github.com/elephant-xyz/elephant-cli/issues/41)) ([a612b7c](https://github.com/elephant-xyz/elephant-cli/commit/a612b7cf4ea6cc20b85efb7a6cbc35203f312a1a))

## [1.8.3](https://github.com/elephant-xyz/elephant-cli/compare/v1.8.2...v1.8.3) (2025-07-10)


### Bug Fixes

* **constants:** update schema CID value ([#39](https://github.com/elephant-xyz/elephant-cli/issues/39)) ([a148921](https://github.com/elephant-xyz/elephant-cli/commit/a1489217e6f8b8a0f7af6bf1f9e02185ba8243d7))

## [1.8.2](https://github.com/elephant-xyz/elephant-cli/compare/v1.8.1...v1.8.2) (2025-07-09)


### Bug Fixes

* **json-validator:** handle anyOf with null and CID ([#38](https://github.com/elephant-xyz/elephant-cli/issues/38)) ([6dd48d5](https://github.com/elephant-xyz/elephant-cli/commit/6dd48d544778cea88574c7c7f88a43a3c4dd481e))

## [1.8.1](https://github.com/elephant-xyz/elephant-cli/compare/v1.8.0...v1.8.1) (2025-07-05)


### Bug Fixes

* **validate:** improve error message for missing Pinata JWT ([#37](https://github.com/elephant-xyz/elephant-cli/issues/37)) ([35c24c5](https://github.com/elephant-xyz/elephant-cli/commit/35c24c52b4193b3d9bcb7147d660ed50ec1f7f77))

# [1.8.0](https://github.com/elephant-xyz/elephant-cli/compare/v1.7.0...v1.8.0) (2025-07-05)


### Features

* **seed-datagroup:** add support for seed datagroup directories ([#36](https://github.com/elephant-xyz/elephant-cli/issues/36)) ([26b8f40](https://github.com/elephant-xyz/elephant-cli/commit/26b8f40938350807dacbbbd1b8599f862b607ede))

# [1.7.0](https://github.com/elephant-xyz/elephant-cli/compare/v1.6.3...v1.7.0) (2025-07-05)


### Features

* **json-validator:** enhance error messages with detailed formats ([#35](https://github.com/elephant-xyz/elephant-cli/issues/35)) ([476a6f6](https://github.com/elephant-xyz/elephant-cli/commit/476a6f615e67db5495e5836a40c9521c4a2aa858))

## [1.6.3](https://github.com/elephant-xyz/elephant-cli/compare/v1.6.2...v1.6.3) (2025-07-05)


### Bug Fixes

* **validate-and-upload:** support dry run without Pinata JWT ([#33](https://github.com/elephant-xyz/elephant-cli/issues/33)) ([a24406a](https://github.com/elephant-xyz/elephant-cli/commit/a24406adceb135b42cd6a0e0831e712ab5b5de8e))

## [1.6.2](https://github.com/elephant-xyz/elephant-cli/compare/v1.6.1...v1.6.2) (2025-07-05)


### Bug Fixes

* **ipld-converter:** recursively process nested file links ([#32](https://github.com/elephant-xyz/elephant-cli/issues/32)) ([af0fb31](https://github.com/elephant-xyz/elephant-cli/commit/af0fb3147c9a4d99b48e665ed054bdc5f113fc42))

## [1.6.1](https://github.com/elephant-xyz/elephant-cli/compare/v1.6.0...v1.6.1) (2025-07-05)


### Bug Fixes

* fixed error messages and data resolution ([#31](https://github.com/elephant-xyz/elephant-cli/issues/31)) ([8118a6f](https://github.com/elephant-xyz/elephant-cli/commit/8118a6f27ba70303b5c920dc2212273c7b04312f))

# [1.6.0](https://github.com/elephant-xyz/elephant-cli/compare/v1.5.0...v1.6.0) (2025-07-02)


### Features

* **json-validator:** add currency and custom format validators ([#30](https://github.com/elephant-xyz/elephant-cli/issues/30)) ([47f6617](https://github.com/elephant-xyz/elephant-cli/commit/47f66173178bc7fbbb4d813da0c86a2e5146b63f))

# [1.5.0](https://github.com/elephant-xyz/elephant-cli/compare/v1.4.0...v1.5.0) (2025-07-02)


### Features

* add new formats, sort ipld links in the arrays ([#29](https://github.com/elephant-xyz/elephant-cli/issues/29)) ([733c3d0](https://github.com/elephant-xyz/elephant-cli/commit/733c3d031f557af6db7043158a236e8eb9565323))

# [1.4.0](https://github.com/elephant-xyz/elephant-cli/compare/v1.3.1...v1.4.0) (2025-07-01)


### Features

* add support for custom json schema (schemalink) ([#28](https://github.com/elephant-xyz/elephant-cli/issues/28)) ([6b81845](https://github.com/elephant-xyz/elephant-cli/commit/6b81845861440a49d5b27cc3eba7a4256ad87687))

## [1.3.1](https://github.com/elephant-xyz/elephant-cli/compare/v1.3.0...v1.3.1) (2025-06-22)


### Bug Fixes

* remove assignement check from the submit commands ([#23](https://github.com/elephant-xyz/elephant-cli/issues/23)) ([e7e8c6a](https://github.com/elephant-xyz/elephant-cli/commit/e7e8c6a80baa1beb27b914c7337d87882abafc81))

# [1.3.0](https://github.com/elephant-xyz/elephant-cli/compare/v1.2.4...v1.3.0) (2025-06-06)


### Features

* split submit-files into 2 comands: validate-and-upload and submit-to-contract ([#15](https://github.com/elephant-xyz/elephant-cli/issues/15)) ([31b2ae3](https://github.com/elephant-xyz/elephant-cli/commit/31b2ae37c765996953df5a7386cc325a1f32a21e))

## [1.2.4](https://github.com/elephant-xyz/elephant-cli/compare/v1.2.3...v1.2.4) (2025-06-05)


### Bug Fixes

* list assignments not from 0 block when submitting ([#19](https://github.com/elephant-xyz/elephant-cli/issues/19)) ([e303463](https://github.com/elephant-xyz/elephant-cli/commit/e303463d56db2ee6ad368e4fa253a9031d995b93))

## [1.2.3](https://github.com/elephant-xyz/elephant-cli/compare/v1.2.2...v1.2.3) (2025-06-05)


### Bug Fixes

* add ethers as runtime dep ([#17](https://github.com/elephant-xyz/elephant-cli/issues/17)) ([92ad052](https://github.com/elephant-xyz/elephant-cli/commit/92ad052cc6e375ee92964378f6bfa39bf2a743ec))

## [1.2.2](https://github.com/elephant-xyz/elephant-cli/compare/v1.2.1...v1.2.2) (2025-06-04)


### Bug Fixes

* **blockchain:** paginate OracleAssigned event queries ([#14](https://github.com/elephant-xyz/elephant-cli/issues/14)) ([0de3546](https://github.com/elephant-xyz/elephant-cli/commit/0de354699545c70e475bfc328bb827b963a0a23e))

## [1.2.1](https://github.com/elephant-xyz/elephant-cli/compare/v1.2.0...v1.2.1) (2025-05-30)


### Bug Fixes

* fixed progress bar and output logging ([#12](https://github.com/elephant-xyz/elephant-cli/issues/12)) ([0236f9a](https://github.com/elephant-xyz/elephant-cli/commit/0236f9afcbe6f7f58c01bce3b9b4c2e23d8969a7))

# [1.2.0](https://github.com/elephant-xyz/elephant-cli/compare/v1.1.0...v1.2.0) (2025-05-29)


### Features

* submit files command ([#8](https://github.com/elephant-xyz/elephant-cli/issues/8)) ([bb4cd44](https://github.com/elephant-xyz/elephant-cli/commit/bb4cd447ac09f13348f9c455724bf8705a0f8bfb))

# [1.1.0](https://github.com/elephant-xyz/elephant-cli/compare/v1.0.0...v1.1.0) (2025-05-27)


### Features

* trigger release ([80a86ea](https://github.com/elephant-xyz/elephant-cli/commit/80a86ea8086474277d5cc3d09184e2d4a5afc4f3))

# 1.0.0 (2025-05-27)


### Bug Fixes

* **blockchain:** rename ElephantAssigned to OracleAssigned event ([17b9267](https://github.com/elephant-xyz/elephant-cli/commit/17b9267d0e88faf365d6009bb5732f6334840968))


### Features

* **cli:** add CLI tool with assignment listing and downloads ([876eb32](https://github.com/elephant-xyz/elephant-cli/commit/876eb329bc9cabd4753c28c389baa97a779407d7))
* **cli:** add oracle network CLI with list-assignments command ([2052752](https://github.com/elephant-xyz/elephant-cli/commit/20527529766d68f2577b31895de1b8064e611581))
* **list-assignments:** fetch and download oracle assignments ([7c8dda2](https://github.com/elephant-xyz/elephant-cli/commit/7c8dda228bacd9ca845c41efb58809164f74a37d))

# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [1.0.0] - 2025-01-23

### Added

- Initial release of Elephant Network CLI
- Command to list and download elephant assignments from blockchain
- Support for custom RPC URLs and IPFS gateways
- Concurrent download support with progress indicators
- Comprehensive error handling and validation
- TypeScript implementation with full type safety
- ESLint and Prettier configuration
- Jest unit tests with coverage reporting
- GitHub Actions CI/CD pipeline
- Automated NPM releases with semantic versioning
- NPX support for running without installation

### Features

- Query Polygon blockchain for OracleAssigned events
- Decode IPFS CIDs from event data
- Download files from IPFS with retry logic
- Progress indicators and colored console output
- Support for custom download directories
- Block range filtering capabilities

### Technical

- Built with TypeScript 5.0+
- Uses ethers.js v6 for blockchain interaction
- Axios for HTTP requests with timeout handling
- Commander.js for CLI argument parsing
- Chalk for colored terminal output
- Ora for spinner animations
