# Elephant CLI

This context describes the county data preparation and transformation language used by the Elephant CLI. It exists so workflow, package, and data-group terms stay consistent across commands, docs, and tests.

## Language

**Seed Record**:
The canonical request metadata for one parcel lookup, represented by `address.json` and `parcel.json`.
_Avoid_: Legacy seed file, property seed when referring to the v2 structure

**Seedless Mortgage Group**:
A Mortgage data group with no Seed: its loans link to the address they secure (`loan_has_address`), not to a parcel. It is keyed by its own root CID, its group CID, where a property is keyed by its property CID. Only a Mortgage group may be Seedless.
_Avoid_: Orphan loan, parcel-less property

**Capture Manifest**:
The `captures.json` file produced by Browser Flow v2 that names captured source pages and their relative HTML paths.
_Avoid_: Input manifest, HTML list

**Capture**:
A named source HTML artifact under `captures/` that a transform handler can read.
_Avoid_: Page, response file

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
A **Data-Group Root** that also holds `entities`: its relationships and the entities they name are inside the one block, referenced by plain CID strings, as `hash` writes it unless `--linked`. The layout with a block per file is the linked one.
_Avoid_: Bundled group, inlined group, compact root

**County CAR**:
The single archive `hash --output-car` writes for one data group of one county: every property's blocks, the **Shards** and the **County Index** as its root.
_Avoid_: Bundle, archive file when the county archive is meant

**County Index**:
The root block of a **County CAR**: the property count and links to the **Shards**.
_Avoid_: Manifest, root file

**Shard**:
A block of a **County CAR** listing up to 5000 properties with their data-group CIDs.
_Avoid_: Chunk, page

**Finding**:
One row of a validation CSV: a thing `validate` found wrong, with where and why.
_Avoid_: Warning, issue

**Tables Directory**:
What `export-tables` writes for a **County CAR**: Parquet parts per table and `tables.car`, the document recording every part by CID.
_Avoid_: Export folder, Parquet dump

**Schema Cache**:
The directory holding the lexicon manifest and one `<cid>.json` per schema; with it the CLI runs offline.
_Avoid_: Schema folder, lexicon directory

**Source Unit**:
One value a captured page holds: a non-blank text node or content attribute of HTML, a scalar of JSON. Named by its canonical path (`docs/source-units.md`), XPath for HTML and JSONPath for JSON; the `paths` of a **Work Ledger**.
_Avoid_: Field, cell, node when the value is meant

**Work Ledger**:
The one `work` entity `package` writes per `source_document`: which of its **Source Units** were extracted, which the strip kept, and which fed which field of which entity (README "Work ledgers").
_Avoid_: Work record, mapped work, lineage record

**Part**:
A **Source Unit** path with its value, learned as boilerplate because it appears identically on the sample pages of a county.
_Avoid_: Static part, template element

**Selector Set**:
The JSON file `learn-selectors` writes for one county: its **Parts**, the sample count and the threshold.
_Avoid_: Strip rules, static selectors

## Relationships

- A **Seed Record** can produce one **Capture Manifest** through Browser Flow v2.
- A **Capture Manifest** lists one or more **Captures**.
- A **Transform v2 Handler Package** reads **Captures** and writes **Entity Outputs** and **Relationship Outputs**.
- A **Relationship Output** links exactly two **Entity Outputs**.
- A **Data-Group Root** indexes **Relationship Outputs** by **Relationship Key**.
- A **Packed Data Group** unpacks to the linked **Data-Group Root** of the same data, with the same CID.
- A **County CAR** has one **County Index**, which links one or more **Shards**; a **Shard** lists properties and their **Data-Group Roots**.
- A **Tables Directory** is exported from exactly one **County CAR**.
- A **Capture** holds **Source Units**; a **Selector Set** marks some of them as boilerplate **Parts**.

## Example dialogue

> **Dev:** "Can the v2 transform package read both the details page and the tax page?"
> **Domain expert:** "Yes. Browser Flow v2 records both as **Captures** in the **Capture Manifest**, and the **Transform v2 Handler Package** calls `readCapture(name)` for each one it needs."

## Flagged ambiguities

- "scripts ZIP" now means the v1 five-script transform bundle only; the v2 package is a **Transform v2 Handler Package**.
- "relationship name" was split into **Relationship Key** for data-group properties and output filename stem for the physical JSON file.
