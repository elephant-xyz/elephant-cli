# Offline Dataset Assembly (`prepare assemble`)

`elephant-cli prepare assemble` executes a county manifest v1 **Dataset Assembler** (`states/<ST>/<County>/assemblers/<id>/handler.js`) strictly offline against declared source prepared ZIP archives and writes one deterministic, self-contained prepared ZIP per emitted record plus a machine-readable streaming `index.jsonl`.

Each emitted archive is immediately consumable by `elephant-cli transform --state <ST> --county <County> --transform <id> --input-zip <archive> --embed-captures --offline`.

## Table of Contents

- [Glossary](#glossary)
- [Command Interface](#command-interface)
- [Inputs JSON Contract (`--inputs`)](#inputs-json-contract---inputs)
- [County JS Assembler API](#county-js-assembler-api)
  - [Handler Signature & Lifecycle](#handler-signature--lifecycle)
  - [`dataset`, `inputs`, and `sources`](#dataset-inputs-and-sources)
  - [`tools` Reference](#tools-reference)
  - [`emit(record)` Reference](#emitrecord-reference)
- [Output Contract](#output-contract)
  - [Directory Layout & Stable Archive Paths](#directory-layout--stable-archive-paths)
  - [Streaming `index.jsonl`](#streaming-indexjsonl)
  - [Assembled Prepared ZIP & `captures.json` Provenance](#assembled-prepared-zip--capturesjson-provenance)
  - [Bounded `--json` and Text Reports & Exit Codes](#bounded---json-and-text-reports--exit-codes)
- [Runnable Examples](#runnable-examples)
  - [1. Multi-Source Join with Colliding Capture Names & Binary PDF](#1-multi-source-join-with-colliding-capture-names--binary-pdf)
  - [2. Ordered Multi-Source Bulk Merge (Pipe Rolls + Fixed-Width Sales)](#2-ordered-multi-source-bulk-merge-pipe-rolls--fixed-width-sales)
  - [3. Unsorted Multi-Source Bulk Join with Gzipped JSON + Binary DBF + Spill Store](#3-unsorted-multi-source-bulk-join-with-gzipped-json--binary-dbf--spill-store)
- [Sandbox, Edge Behavior, and Limitations](#sandbox-edge-behavior-and-limitations)

---

## Glossary

Consistent with [`CONTEXT.md`](../CONTEXT.md):

- **County Manifest**: `states/<ST>/<County>/manifest.yaml` (version 1) in `elephant-xyz/cli-configurations`.
- **Dataset**: A named entry under `datasets:` in a County Manifest. Single-source datasets without `assemble` are **passthrough** datasets and bypass `prepare assemble`.
- **Dataset Assembler**: The county JS handler at `states/<ST>/<County>/assemblers/<id>/handler.js` declared by `datasets.<dataset_id>.assemble`. Owns all county join, split, and evidence-extraction logic.
- **Assembly Inputs Manifest**: The strict JSON file passed to `--inputs`.
- **Assembly Index**: `<output>/index.jsonl`, written incrementally during assembly.
- **Spill Store**: Host-managed hash-partitioned temporary disk buckets (`tools.createSpillStore`) enabling bounded-memory joins of unsorted bulk inputs without exposing `fs`.

---

## Command Interface

```bash
elephant-cli prepare assemble \
  --state <STATE> \
  --county <COUNTY> \
  --dataset <DATASET_ID> \
  --inputs <INPUTS_JSON> \
  --output <OUTPUT_DIR> \
  [--params <PARAMS_JSON>] \
  [--timeout-ms <N>] \
  [--offline] \
  [--json]
```

- Uses the single pinned `cli-configurations` snapshot (`ELEPHANT_CLI_CONFIGURATIONS_REF` or local `ELEPHANT_CLI_CONFIGURATIONS`) via `Store::dataset_assembler`, with no fallback between commits or to legacy paths.
- Rejects single-source passthrough datasets (datasets without `assemble`) with exit code `2`.
- Rejects `--schema-cache` (assembly reads no lexicon schemas).
- Accepts `--offline` (and `ELEPHANT_OFFLINE=1`) so the `cli-configurations` lookup reads only the local cache without contacting GitHub; handler execution itself is **always** offline (no browser, no schema fetch, no handler network) regardless of `--offline`.

---

## Inputs JSON Contract (`--inputs`)

The `--inputs` file must be strict UTF-8 JSON with **no duplicate object keys** and **no unknown fields**:

```json
{
  "version": 1,
  "config_commit": "1111111111111111111111111111111111111111",
  "inputs": [
    {
      "source_id": "appraiser_roll",
      "key": "roll-2026",
      "archive": "prepared/roll-2026.zip",
      "ref": "s3://bucket/prepare/fl/duval/appraiser-roll/2026.zip",
      "sha256": "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
    },
    {
      "source_id": "appraiser_roll",
      "key": "roll-2025",
      "archive": "prepared/roll-2025.zip"
    },
    {
      "source_id": "appraiser_sales",
      "key": "sales-2026-11",
      "archive": "/abs/path/sales.zip"
    }
  ]
}
```

### Root Fields

| Field | Required | Rules |
| --- | --- | --- |
| `version` | Yes | Exact JSON integer `1` (strings/booleans rejected). |
| `config_commit` | No | Optional pin check: 40-char lowercase hex SHA matching the loaded remote `cli-configurations` commit, or `null` only when running against a local `ELEPHANT_CLI_CONFIGURATIONS` checkout. Any mismatch exits `1` (`invalid_input`). |
| `inputs` | Yes | Non-empty array of input archive descriptors. |

### Entry Fields (`inputs[]`)

| Field | Required | Rules |
| --- | --- | --- |
| `source_id` | Yes | Valid logical ID (`^[a-z][a-z0-9_-]{0,63}$`) that MUST be declared in `datasets.<dataset_id>.sources`. Foreign sources are rejected. Every declared source in the dataset MUST have at least one input entry. |
| `key` | Yes | Non-empty single-line **string** (no `\r`, `\n`, `\0`, never coerced from numbers/booleans). Must be unique per `source_id`. Treat `key` as opaque and source-scoped: different sources do not share `input.key`; join records on verified evidence inside captures. |
| `archive` | Yes | Non-empty path string to a regular, non-symlink prepared ZIP file. Backslashes, NUL bytes, and `..` parent traversal segments are rejected. Relative paths resolve against the directory containing `--inputs`. Duplicate canonical archive paths within the same `source_id` are rejected. |
| `ref` | No | Optional non-empty single-line string (e.g., S3 URI or storage key) preserved verbatim in provenance. Never coerced. |
| `sha256` | No | Optional 64-char lowercase hex SHA-256 digest verified against the archive file bytes before running the assembler. |

### Prepared Input Archive Validation

Each archive is opened lazily over its ZIP central directory (no full-archive unpack into RAM):

- Must be a valid ZIP with unique entry names, no symlinks, and no path-traversal entries.
- Must contain a valid `captures.json` with a non-empty `captures` array, unique capture names, and safe relative capture paths that exist in the archive.
- Optional `source_http_request.json`, `parcel.json`/`property_seed.json`, and `address.json`/`unnormalized_address.json` are read if present (must be JSON objects, max 4 MiB each).
- Any present capture `request`, `source_http_request.json`, `captures.json.sourceUrl`, or embedded `parcel.json`/`address.json` `source_http_request` is strictly validated (`method` in `GET|POST|PUT|PATCH`, valid `http(s)` URL with host, valid field types, no `body`/`json`/`headers` on `GET`, no conflicting `body`+`json`). Malformed requests fail closed with `exit 1` (`invalid_input`).
- When a capture omits `request`, it inherits only from the **same input's** fallback chain: `source_http_request.json` -> `captures.json.sourceUrl` -> embedded `parcel.json`/`address.json` `source_http_request`. A capture with no valid same-input request cannot be emitted.
- Optional capture `content_type` (if present) must be a non-empty single-line string and is preserved verbatim in provenance.

---

## County JS Assembler API

### Handler Signature & Lifecycle

`states/<ST>/<County>/assemblers/<id>/handler.js` may be an ES module (`export async function assemble(...)`) or CommonJS (`module.exports = { assemble }` or `export default { assemble }`):

```js
export async function assemble({ dataset, inputs, sources, params, emit, tools }) {
  // Read/stream inputs, join/split records, and call `await emit(...)` per record.
  // Return undefined (non-null return values are rejected to catch accidental return-array bugs).
}
```

Emitting `0` records is valid (produces an empty `index.jsonl` and `count: 0`, published into a clean `--output` or verified against an identical preexisting empty `index.jsonl`).

### `dataset`, `inputs`, and `sources`

- `dataset`: `{ state, county, id, assembler, sources }` (canonical state/county folder names and declared `source_id` list).
- `inputs`: Array of all validated input descriptors in `--inputs` order.
- `sources`: Map `{ [source_id]: InputArchive[] }` grouping `inputs` by declared `source_id`.
- `params`: JSON object from `--params` (or `{}`).

Each `InputArchive` exposes metadata and opaque handles (never host filesystem paths):

```js
{
  id: "in_0",
  source_id: "appraiser_roll",
  key: "roll-2026",
  ref: "s3://..." | null,
  sha256: "<64-hex>",
  request_identifier: "..." | null,
  source_url: "https://..." | null,
  source_http_request: { ... } | null,
  parcel: { ... } | null,
  address: { ... } | null,
  captures: [
    {
      id: "cap_0",
      input_id: "in_0",
      source_id: "appraiser_roll",
      input_key: "roll-2026",
      input_ref: "s3://..." | null,
      name: "roll-2026",
      path: "captures/roll-2026.zip",
      type: "bin",
      content_type: "application/zip",
      size: 123456,
      request: { method: "GET", url: "https://..." } | null
    }
  ]
}
```

`capture.content_type` reflects the raw input MIME type (explicit `content_type`, MIME `type`, or extension such as `application/zip`, `application/gzip`, `image/png`, `image/jpeg`, `application/octet-stream`), rather than the lexicon `text/plain` fallback.

### `tools` Reference

Every read/stream helper accepts either a capture (`cap` or `cap.id`) or a nested ZIP member target (`{ capture: cap, member: "path/inside.zip" }`).

| Method | Description |
| --- | --- |
| `tools.readText(target, { encoding = 'utf8', gunzip = false } = {})` | Read a capture or nested ZIP member as text (`'utf8'` or `'latin1'`), optionally gunzipping (supports multi-member gzip). Bounded to 64 MiB. |
| `tools.readBytes(target, { gunzip = false } = {})` | Read exact raw bytes as a `Buffer` (`Uint8Array`), optionally gunzipping. Bounded to 64 MiB. |
| `tools.listZipMembers(capture)` | Inspect a nested ZIP capture on disk (spilled once to private scratch, validated against ZIP slip / duplicates / symlinks) and return `[{ name, size, compressed_size, is_dir }]`. |
| `tools.openLines(target, { encoding = 'utf8', gunzip = false, maxLineBytes = 16777216 } = {})` | Open a bounded streaming line reader (`for await (const { line, offset, text } of reader)`, `for (const ... of reader)`, `reader.next()`, `reader.close()`). `line` is 1-based; `offset` is 0-based byte offset in the uncompressed stream; trailing `\r`/`\n` stripped. |
| `tools.openChunks(target, { chunkBytes = 65536, gunzip = false } = {})` | Open a bounded streaming binary chunk reader (`for await (const { offset, bytes } of reader)`, `for (const ... of reader)`, `reader.next()`, `reader.close()`). `chunkBytes` is clamped to `1..=4 MiB`. |
| `tools.createSpillStore({ buckets = 64 } = {})` | Create a host-managed hash-partitioned temporary disk store (`1..=1024` buckets, bounded open file descriptors). Methods: `store.bucketCount`, `store.put(key, value)`, `store.readBucket(bucketIndex)` (iterable of `{ key, value }`), `store.close()`. |

Safe pure built-ins remain available via `require`/`import` (`path`, `crypto` SHA-256, `cheerio`) alongside globals `Buffer` (UTF-8, base64, hex), `URL`, `process`, `setTimeout`/`clearTimeout`, and `console` (all logs are routed to stderr, never stdout). Relative and external file imports are blocked in the assembler sandbox.

### `emit(record)` Reference

```js
await emit({
  record_key: "0000060030R",              // Required non-empty single-line string (unique per run)
  parcel: { parcel_identifier: "..." },   // Optional JSON object -> parcel.json
  address: { full_address: "..." },       // Optional JSON object -> address.json
  source_http_request: { ... },           // Optional validated source_http_request -> source_http_request.json
  captures: [ ... ]                       // Required non-empty array of forwarded or extracted captures
});
```

Unknown fields on the record or capture entries are rejected. Every emitted capture (whether forwarded or extracted) MUST reference an originating capture that has a valid same-input `source_http_request`; `emit()` fails closed if any emitted capture lacks one, and `record.source_http_request` never substitutes for a missing capture request.

Each element of `captures` is one of two forms:

1. **Complete capture forward** (copies exact raw bytes directly from the input ZIP; capped at 255 MiB):
   ```js
   {
     from: captureOrId,       // Required originating source capture
     name: "custom-name"      // Optional; defaults to `<source_id>--<slugified_original_name>`
   }
   ```
   When two sources both save `"detail"`, defaulting yields distinct `"source_a--detail"` and `"source_b--detail"` at `"captures/source_a--detail.<ext>"` and `"captures/source_b--detail.<ext>"`. Duplicate capture names within one emitted record are rejected.

2. **Extracted per-record evidence** (no copying the entire bulk archive into each record):
   ```js
   {
     name: "roll-2026",       // Required unique capture name matching ^[a-z0-9][a-z0-9_-]{0,127}$ (ending alnum)
     type: "json",            // Optional; defaults by payload (json|html|csv|tsv|xml|txt|text|pdf|png|jpg|bin)
     // Exactly ONE payload field (must be non-empty):
     json: { ... },           // OR text: "..."  OR  bytes: Uint8Array / Buffer
     provenance: {
       from: captureOrId,     // Required originating source capture
       member: "roll.txt",    // Optional nested archive member name
       row: 2,                // Optional non-negative integer or non-empty string
       rows: [2, 3],          // Optional array of non-negative integers or non-empty strings
       line: 10,              // Optional non-negative integer
       lines: [10, 11],       // Optional array of non-negative integers
       byte_offset: 139,      // Optional non-negative integer
       byte_length: 21,       // Optional non-negative integer
       record_index: 2,       // Optional non-negative integer
       selector: "...",       // Optional non-empty string
       note: "..."            // Optional non-empty string
     }
   }
   ```

---

## Output Contract

### Directory Layout & Stable Archive Paths

```text
<output>/
  index.jsonl
  records/
    <2-hex>/
      <sha256(record_key)>.zip
```

- Output paths **never** interpolate raw `record_key` bytes; they are always `records/<digest[0..2]>/<digest>.zip` where `digest = sha256_hex(utf8(record_key))`.
- Emitted ZIP entries are sorted by path with fixed ZIP timestamps for byte-for-byte determinism.
- **Publication & retry contract (no destructive overwrites)**:
  - All files are staged in a sibling temporary directory (`.assemble-*`) in the parent of `--output`.
  - **Clean destination** (`--output` does not exist yet, or is an empty directory on POSIX): published in a single atomic `rename` without deleting any existing files.
  - **Existing non-empty destination**: pre-flight rejects symlinks, non-directories, paths overlapping `--inputs`/`--params`/input archives, and any directory that is not a strictly valid assembly layout (`index.jsonl` + exact matching `records/<2-hex>/<sha256>.zip`, zero extras, zero symlinks). At publish time, the CLI **never** recursively deletes or replaces an existing non-empty `--output`. Instead it verifies the full existing tree (re-checking for symlinks and extra files) is byte-for-byte identical to the staged output:
    - **Identical retry**: succeeds (`exit 0`), cleans up only the temporary staging directory, and leaves `--output` untouched.
    - **Changed output or concurrent modification**: fails closed (`exit 2`), cleans up only the temporary staging directory, and preserves `--output` intact. Callers (such as `mining-node`) that expect different outputs must pass a fresh clean `--output` directory (or remove the previous output explicitly).
  - Any input error (`exit 1`), handler failure, unattributed/malformed emit, or timeout (`exit 2`) leaves any existing `--output` directory untouched.

### Streaming `index.jsonl`

One compact JSON object per emitted record:

```json
{"record_key":"0000060030R","archive":"records/8c/8c1e...zip","archive_sha256":"...","captures":2,"sources":[{"source_id":"appraiser_roll","key":"roll-2026","ref":null,"sha256":"..."},{"source_id":"appraiser_sales","key":"sales-2026","ref":null,"sha256":"..."}]}
```

- `sources` is derived automatically by the CLI from the contributing captures of that record and sorted deterministically by `(source_id, key)`.

### Assembled Prepared ZIP & `captures.json` Provenance

Each per-record ZIP contains `captures.json`, `captures/<name>.<ext>` for each emitted capture, optional `parcel.json` / `address.json`, and `source_http_request.json` (written only when `record.source_http_request` is explicitly provided or when all emitted captures share one unique originating request; otherwise omitted so multi-source records never imply a single shared request, and `captures.json.sourceUrl` is `null`).

Every entry in `captures.json`'s `captures[]` carries:
- `name`, `path`, `type`
- `request` (always populated from the originating capture's validated same-input `source_http_request`, enabling `transform --embed-captures --offline` to auto-link each `source_document` strictly to its exact originating request and never to another source)
- `provenance`:
  - `kind`: `"capture"` or `"extract"`
  - `source_id`, `input_key`, `input_ref`, `input_sha256`
  - `original_name`, `original_path`, `original_content_type` (raw input MIME type such as `application/zip`, `image/png`, `application/octet-stream`, independent of the lexicon `source_document.content_type` enum), `original_request`
  - plus validated extract locator fields (`member`, `row`/`rows`, `line`/`lines`, `byte_offset`, `byte_length`, `record_index`, `selector`, `note`).

### Bounded `--json` and Text Reports & Exit Codes

Success (`exit 0`) with `--json`:

```json
{
  "command": "prepare",
  "operation": "assemble",
  "input": {
    "state": "FL",
    "county": "Duval",
    "dataset": "parcel_roll_sales",
    "inputs": "inputs.json"
  },
  "config_commit": "1111111111111111111111111111111111111111",
  "script": {
    "assembler": "merge_ordered",
    "step": "assemble",
    "state": "FL",
    "county": "Duval",
    "repository": "elephant-xyz/cli-configurations",
    "commit": "1111111111111111111111111111111111111111",
    "path": "states/FL/Duval/assemblers/merge_ordered/handler.js",
    "sha256": "..."
  },
  "output_dir": "./assembled",
  "index": "./assembled/index.jsonl",
  "count": 405725,
  "sources": {
    "appraiser_roll": 2,
    "appraiser_sales": 1
  }
}
```

- `exit 0`: assembly succeeded and `--output` was published atomically (or verified byte-identical on retry).
- `exit 1` (`error_kind: "invalid_input"`): `--inputs` or `--params` failed validation (malformed JSON, duplicate JSON keys, missing/foreign source, duplicate key/archive, pin mismatch, coercion, unsafe path, invalid prepared input ZIP, malformed request metadata).
- `exit 2` (`error_kind: "workflow_failed"` or `"timeout"`, or clap argument error): command could not run (bad CLI flags, passthrough dataset, missing/uncached configuration, unreadable file, unsafe/overlapping/differing `--output`, sandbox violation, handler throw, duplicate `record_key`, malformed/unattributed `emit()`, missing originating request on emitted capture, timeout).

---

## Runnable Examples

### 1. Multi-Source Join with Colliding Capture Names & Binary PDF

Because `input.key` is opaque and source-scoped (for example, `mining-node` assigns independent per-source keys that do not match across sources), join records on verified evidence read from the captures themselves:

```js
export async function assemble({ sources, emit, tools }) {
  const taxByParcel = new Map();
  for (const taxIn of sources.tax_bill) {
    const metaCap = taxIn.captures.find((c) => c.name === 'meta');
    const pdfCap = taxIn.captures.find((c) => c.name === 'detail');
    if (!metaCap || !pdfCap) continue;
    const parcelId = JSON.parse(tools.readText(metaCap)).parcel_id;
    taxByParcel.set(parcelId, pdfCap);
  }
  for (const assessorIn of sources.assessor) {
    const detailCap = assessorIn.captures.find((c) => c.name === 'detail');
    if (!detailCap) continue;
    const detail = JSON.parse(tools.readText(detailCap));
    const taxPdfCap = taxByParcel.get(detail.parcel_id);
    if (!taxPdfCap) continue;
    await emit({
      record_key: detail.parcel_id,
      parcel: { parcel_identifier: detail.parcel_id },
      captures: [
        { from: detailCap },  // -> captures/assessor--detail.json
        { from: taxPdfCap },  // -> captures/tax_bill--detail.pdf (raw binary preserved)
      ],
    });
  }
}
```

### 2. Ordered Multi-Source Bulk Merge (Pipe Rolls + Fixed-Width Sales)

```js
async function* groupPipe(reader) {
  let cur = null, lines = [], nums = [], startOff = 0;
  for await (const item of reader) {
    if (!item.text.trim()) continue;
    const key = item.text.split('|')[1];
    if (cur !== null && key !== cur) {
      if (key < cur) throw new Error(`unsorted key ${key} after ${cur}`);
      yield { key: cur, lines, nums, startOff };
      lines = []; nums = []; startOff = item.offset;
    }
    if (cur === null) startOff = item.offset;
    cur = key; lines.push(item.text); nums.push(item.line);
  }
  if (cur !== null) yield { key: cur, lines, nums, startOff };
}

export async function assemble({ sources, emit, tools }) {
  const cap = sources.appraiser_roll[0].captures[0];
  const member = tools.listZipMembers(cap).find((m) => !m.is_dir).name;
  const reader = tools.openLines({ capture: cap, member }, { encoding: 'latin1' });
  try {
    for await (const rec of groupPipe(reader)) {
      await emit({
        record_key: rec.key,
        captures: [{
          name: 'roll-2026',
          type: 'json',
          json: { parcel_identifier: rec.key, lines: rec.lines },
          provenance: { from: cap, member, lines: rec.nums, byte_offset: rec.startOff },
        }],
      });
    }
  } finally {
    reader.close();
  }
}
```

### 3. Unsorted Multi-Source Bulk Join with Gzipped JSON + Binary DBF + Spill Store

```js
export async function assemble({ sources, emit, tools }) {
  const store = tools.createSpillStore({ buckets: 64 });
  const folioToStrap = new Map();
  try {
    for (const inp of sources.hcpa_parcels) {
      for (const cap of inp.captures) {
        const page = JSON.parse(tools.readText(cap, { gunzip: true }));
        for (const [row, feat] of page.features.entries()) {
          const strap = String(feat.STRAP || '').trim();
          if (!strap) continue;
          folioToStrap.set(String(feat.FOLIO || '').trim(), strap);
          store.put(strap, { kind: 'parcel', capId: cap.id, row, data: feat });
        }
      }
    }
    const salesCap = sources.hcpa_sales[0].captures[0];
    const member = tools.listZipMembers(salesCap).find((m) => m.name.endsWith('.dbf')).name;
    const chunks = tools.openChunks({ capture: salesCap, member }, { chunkBytes: 262144 });
    try {
      for await (const { offset, bytes } of chunks) {
        // Parse binary DBF header + fixed-width records and call store.put(strap, ...)
        void offset; void bytes;
      }
    } finally {
      chunks.close();
    }
    for (let b = 0; b < store.bucketCount; b++) {
      const grouped = new Map();
      for (const { key, value } of store.readBucket(b)) {
        if (!grouped.has(key)) grouped.set(key, []);
        grouped.get(key).push(value);
      }
      for (const [strap, items] of grouped) {
        const parcel = items.find((x) => x.kind === 'parcel');
        if (!parcel) continue;
        await emit({
          record_key: strap,
          captures: [{
            name: 'parcel-row',
            type: 'json',
            json: parcel.data,
            provenance: { from: parcel.capId, row: parcel.row },
          }],
        });
      }
    }
  } finally {
    store.close();
  }
}
```

---

## Sandbox, Edge Behavior, and Limitations

- **Strict offline sandbox**: `fs`, `fs/promises`, `http`, `https`, `vm`, `ocr`, `units`, `fetch`, and host filesystem/network primitives are absent from the QuickJS runtime. Only safe pure built-ins (`path`, `crypto` SHA-256, `cheerio`) and `tools` are available.
- **No implicit joins**: Rust performs zero CSV matching or county-specific joins; all join keys and filtering belong in the county assembler.
- **No silent coercions**: `version`, `source_id`, `key`, `ref`, and `record_key` are strictly type-checked; leading zeros (`"0000060030R"`) and non-ASCII/special characters are preserved verbatim as strings.
- **Resource bounds**:
  - `readText` / `readBytes`: 64 MiB per call (use `openLines` / `openChunks` for larger captures or members).
  - Forwarded complete capture (`{ from }`): 255 MiB max (matching `transform --embed-captures`).
  - Nested ZIP streaming: supports `Stored` and `Deflated` ZIP compression methods; nested ZIPs are spilled once to a private scratch file under the system temp dir (deleted on exit).
  - Concurrent open streams (`openLines` + `openChunks`): 64 max; concurrent spill stores: 4 max (`1..=1024` buckets each, max 16 open bucket writers per store).
  - Existing non-empty `--output` directories are **never** recursively deleted or overwritten: clean/empty destinations publish via atomic `rename`; existing non-empty destinations succeed only when validated as clean and byte-for-byte identical to the staged output (zero extra files, zero symlinks, no input overlap), and otherwise fail closed with exit code `2` leaving existing contents untouched. Changed outputs require a clean destination directory.
  - Empty 0-byte captures are rejected at `emit()` time because `transform --embed-captures` requires non-empty captures.
- **Current scope**: Single-process local assembly writing to `--output <dir>`. Distributed sharding, remote object-store download/upload, and downstream transform dispatch are owned by `mining-node`.
