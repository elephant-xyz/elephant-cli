# Elephant CLI

This context describes the county data preparation and transformation language used by the Elephant CLI. It exists so workflow, package, and data-group terms stay consistent across commands, docs, and tests.

## Language

**Seed Record**:
The canonical request metadata for one parcel lookup, represented by `address.json` and `parcel.json`.
_Avoid_: Legacy seed file, property seed when referring to the v2 structure

**Standalone Data Group**:
A data group identified by its own root CID. Every record in a new CAR stands alone. Records in different publications can refer to the same entity by its canonical CID. A Seed may identify an input in legacy ZIP and CSV output.

**Prepare Workflow**:
A ZIP with a root `handler.js` that lists records by date or fetches named captures for one record. It uses HTTP and can optionally drive an attached browser.

**Capture Manifest**:
The `captures.json` file produced by a Prepare Workflow. It lists capture names, relative paths, types and, when available, each capture's source request.
_Avoid_: Input manifest, HTML list

**Capture**:
A named source file under `captures/` that a transform handler can read, such as HTML, JSON or a PDF.
_Avoid_: Page, response file

**Source Document**:
A `source_document` entity that records the capture name, MIME type and how to find the source bytes. For every individual capture, `content_encoding` is `tar.gz` and `content` links to a single-file tar.gz archive, first by local path and then by UnixFS CID.

**Transform v2 Handler Package**:
A ZIP package with a root `handler.js` entrypoint that transforms prepared captures into Elephant data-group records.
_Avoid_: Scripts ZIP, generated scripts bundle

**Entity Output**:
A schema-targeted JSON record written by a transform handler through `writeJson()`.
_Avoid_: Data file when the distinction from relationships matters

**Relationship Output**:
A JSON file written by a transform handler through `writeRelationship()` that links two entity outputs.
_Avoid_: Edge file, link file

**Relationship Key**:
The data-group relationship property name, such as `property_has_address`, used to place relationship outputs in a data-group root.
_Avoid_: Relationship schema name when referring to `*_has_*` keys

**Data-Group Root**:
The CID-named JSON file with `label` and `relationships` that indexes relationship outputs for one data group.
_Avoid_: Manifest, bundle root

**Packed Data Group**:
A **Data-Group Root** that also holds `entities`: its relationships and the entities they name are inside the one block, referenced by plain CID strings, as `hash` writes every non-Seed group. A **Source Document** keeps its link to the source archive. The optional Seed retains its linked root for property identity.
_Avoid_: Bundled group, inlined group, compact root

**County CAR**:
An archive for one county and one data-group schema. Its **Data Group Index** links to **Shards** of packed data groups.
_Avoid_: Bundle, archive file when the county archive is meant

**Package**:
The records of a **County CAR** from one year of a date field, such as the recording date of mortgages, published as an archive of their own. A **Package List** names its root and `upload --package` sends it. It is read out of the **County CAR** and never written to the disk.
A **County CAR** can go on without the source archives of a published **Package**; its records always stay.
_Avoid_: Part, chunk, yearly CAR

**Package List**:
The `DataGroupPackages` block that `export-tables --by-year` writes: the root and record count of each **Package**. Its CID stands for the **County CAR** in the **Tables Directory** and on the Atlas page.
_Avoid_: Manifest, index of packages

**Data Group Index**:
The `DataGroupIndex` version 2 root of a **County CAR**. It carries the schema CID, record count and links to the **Shards**. Legacy archives use `CountyIndex` version 1.
_Avoid_: Manifest, root file

**Publication Priority**:
The order in which a county manifest prefers the transforms of one data group. `hash` recognises a record's transform by the hosts, and exact paths where declared, of requests linked or embedded in its **Packed Data Group** and keeps the preferred record of each identity.
_Avoid_: Source policy, rank list

**Shard**:
A block of a **County CAR** listing links to up to 5000 packed data groups.
_Avoid_: Chunk, page

**Finding**:
One row of a validation CSV: a thing `validate` found wrong, with where and why.
_Avoid_: Warning, issue

**Tables Directory**:
What `export-tables` writes for a **County CAR**: Parquet parts per table and `tables.json`, the **CountyTables** document recording every part by CID. `tables.car` carries that document as one raw block. Older exports used a DAG-JSON block.
_Avoid_: Export folder, Parquet dump

**Schema Cache**:
The directory holding the lexicon manifest and one `<cid>.json` per schema; with it the CLI runs offline.
_Avoid_: Schema folder, lexicon directory

**Source Unit**:
One value a captured page holds: a non-blank text node or content attribute of HTML, a scalar of JSON. Named by its canonical path (`docs/source-units.md`), XPath for HTML and JSONPath for JSON.
_Avoid_: Field, cell, node when the value is meant

**Work Ledger**:
One `work` entity per embedded Source Document. It records extracted and retained Source Units and the paths a handler mapped to fields of each Entity Output. Each mapped entity links to the ledger, which links to its Source Document.

**Part**:
A **Source Unit** path with its value, learned as boilerplate because it appears identically on the sample pages of a county.
_Avoid_: Static part, template element

**Selector Set**:
The JSON file `learn-selectors` writes for one county: its **Parts**, the sample count and the threshold.
_Avoid_: Strip rules, static selectors

**County Manifest**:
A county's `states/<ST>/<County>/manifest.yaml` (version 1) in `elephant-xyz/cli-configurations` that declares its **Manifest Sources**, **Datasets**, **Manifest Transforms** and **Publications** so shared inputs are fetched once and transformed per data group.
_Avoid_: County config, workflow manifest when referring to `manifest.yaml`

**Manifest Source**:
A logical source ID declared in a **County Manifest** (`sources/<id>/prepare/handler.js`) with a hostname and mode (`direct`, `list`, or `bulk`). Selected on `prepare list` (`list` mode only) and `prepare fetch` (`direct`, `list`, or `bulk`) via `--state --county --source <id>` without `--data-group`.
_Avoid_: Source host when referring to the logical source ID

**Dataset**:
A named prepared-input grouping in a **County Manifest** backed by one or more **Manifest Sources** (with a **Dataset Assembler** when multiple sources or bulk splitting are required) and consumed by one or more **Manifest Transforms**.

**Dataset Assembler**:
An offline county JavaScript handler at `states/<ST>/<County>/assemblers/<id>/handler.js` declared by `datasets.<dataset_id>.assemble`. Run via `prepare assemble`, it reads declared source prepared archives in a network-free, filesystem-free sandbox and emits deterministic per-record prepared ZIPs plus an **Assembly Index**. Single-source passthrough datasets have no assembler and bypass `prepare assemble`.

**Assembly Inputs Manifest**:
The strict JSON file (`version: 1`) passed to `prepare assemble --inputs <path>` declaring prepared ZIP archives for every source of the target **Dataset**, with explicit `source_id`, string `key`, safe `archive` path, optional `ref`, optional `sha256`, and optional `config_commit` pin.

**Assembly Index**:
The newline-delimited JSON file (`<output>/index.jsonl`) written by `prepare assemble`, listing each assembled record's string `record_key`, safe relative `archive` path (`records/<aa>/<sha256>.zip`), `archive_sha256`, `captures` count, and contributing `sources` provenance.

**Spill Store**:
A host-managed, hash-partitioned temporary bucket store (`tools.createSpillStore`) provided to a **Dataset Assembler** for bounded-memory joins of unsorted bulk feeds without exposing host filesystem access.

**Manifest Transform**:
A logical transform ID declared in a **County Manifest** (`transforms/<id>/handler.js`) bound to one **Dataset** and exactly one **Publication**. Selected on `transform` via `--state --county --transform <id>` without `--data-group` or `--source`.

**Publication**:
A canonical data-group label (such as `County`, `Tax`, or `Property Improvement`) in a **County Manifest** fed by one or more **Manifest Transforms**.

## Relationships

- A **County Manifest** maps **Manifest Sources** -> **Datasets** -> **Manifest Transforms** -> **Publications**.
- Each **Dataset** with `assemble` uses one **Dataset Assembler** taking an **Assembly Inputs Manifest** and producing per-record prepared ZIPs indexed by an **Assembly Index**; single-source passthrough datasets reuse their source archive directly.
- Each **Manifest Transform** reads one **Dataset** and produces records for exactly one **Publication**; several **Manifest Transforms** may feed the same **Publication**.
- A request with or without a **Seed Record** can produce a **Capture Manifest**.
- A **Capture Manifest** lists one or more **Captures**.
- A **Transform v2 Handler Package** reads **Captures** and writes **Entity Outputs** and **Relationship Outputs**.
- A **Relationship Output** links exactly two **Entity Outputs**.
- A **Data-Group Root** indexes **Relationship Outputs** by **Relationship Key**.
- A **Packed Data Group** unpacks to the linked **Data-Group Root** of the same data, with the same CID.
- A **County CAR** has one **County Index**, which links one or more **Shards**; a **Shard** lists properties with their **Data-Group Roots** and standalone groups by their own roots.
- A **Tables Directory** is exported from exactly one **County CAR**. It names the root of that CAR, or its **Package List**.
- A **Capture** holds **Source Units**; a **Selector Set** marks some of them as boilerplate **Parts**.

## Example dialogue

> **Dev:** "Can the v2 transform package read both the details page and the tax page?"
> **Domain expert:** "Yes. A **Prepare Workflow** records both as **Captures** in the **Capture Manifest**, and the **Transform v2 Handler Package** calls `readCapture(name)` for each one it needs."

## Flagged ambiguities

- "relationship name" was split into **Relationship Key** for data-group properties and output filename stem for the physical JSON file.
