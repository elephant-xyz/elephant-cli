# Agent Notes

## What this is

- Version 2 of elephant-cli, developed on `main` with its own releases (tags `v2.*`); 1.x (TypeScript) lives on the `v1` branch. Pull requests for this code go to `main`.
- One Rust crate that builds one binary, `elephant-cli`. There is no npm package: the binary is distributed through GitHub releases and `cargo install`.
- Ten commands: six in workflow order, `prepare`, `transform`, `validate`, `hash`, `export-tables`, `upload`, then `units` and `learn-selectors` for captured pages, `update` for the CLI itself, and `serve` for long-lived NDJSON multiplexed execution of `prepare fetch`, `transform`, and single-property `validate`. `README.md` documents them in that order; keep it that way.
- `CONTEXT.md` defines the domain terms. Use them in code, tests and docs.

## What belongs where

The CLI does one job correctly. The node decides when jobs run. The
configuration describes the county.

- **`elephant-cli`** owns everything inside one operation: fetching, transforming,
  validating, deduplicating, building files and uploading. That includes the
  output format, the disk space and child processes it needs, cleaning up its own
  unfinished files, and a clear error when it cannot finish.
- **`mining-node`** owns everything between operations: which county and group
  runs, when, how many in parallel, the pace per site, retries, limits such as
  the free space to keep, stored downloads and their cleanup, and Atlas proposals.
- **`cli-configurations`** owns what is specific to a county: sources, scripts,
  record identities and source priority.

The node passes settings to the CLI and acts on its result or error. It never
predicts, repeats or corrects what the CLI does. If the CLI gives a wrong or
incomplete result, fix the CLI. The CLI never schedules work and does not know
about other counties or earlier runs. It uses only what it is given.

To decide, ask: would someone who runs the CLI by hand, without a node, need
this? Then it belongs in the CLI.

## Commands

- Build: `cargo build` (`--release` for measurements).
- Test: `cargo test`. The CDP and BiDi tests use local WebSocket peers. The tests of required browsers use the fake `camoucat` package in `tests/fixtures/camoucat` (needs `python3`); set `ELEPHANT_CAMOUCAT_PYTHON` to run them with a real one.
- Lint: `cargo clippy --all-targets -- -D warnings`.
- Format: `cargo fmt`; never hand-format. CI runs `cargo fmt --check`.
- One test: `cargo test --test hash batch` (file `tests/hash.rs`, name filter `batch`).

## Layout

- `src/main.rs`: the clap definitions, the exit codes and what each command prints. Every command module returns a `Done { json, text, passed }`.
- `prepare` uses `acquire.rs` and `prepare.js` for list and fetch, `attached.rs` for CDP and BiDi, `camoucat.rs` and `camoucat.py` for the Camoucat session of a manifest source that requires it, `prepare.rs` for the legacy ZIP and CSV syntax, and `browser.rs` for the CDP and BiDi connection.
- Other command modules include `transform.rs`, `validate.rs` (with `county.rs` for CARs), `hash.rs` (with `incremental.rs` for identity-keyed incremental CARs and `base.rs` for their base CAR, plain or compressed), `tables.rs`, `upload.rs` (with `answer.rs` for what a server answers before the whole request is sent, `pace.rs` for the connection that keeps the router's queue short, and `s3.rs` for a CAR too large for one request to Filebase), `update.rs`, and `serve.rs` (NDJSON multiplexed worker pool). `units.rs` holds `units` and `learn-selectors`. `lib.rs` exposes `diag.rs` (thread-local stderr capture sink), `manifest.rs` (county manifest v1 parser/validator), and `scripts.rs` (cli-configurations loader, per-request `ConfigContext`, pinned-commit `StoreCache`, legacy 4-flag lookup, and manifest handler lookup).
- Shared code: `lexicon.rs` and `schemas.rs` (manifest, schema cache, validation), `property.rs` (a property directory or ZIP), `archive.rs` (write and verify an individual source archive), `ledger.rs` (encode and check work ledgers), `packed.rs` (pack and unpack a packed data group), `packages.rs` (the packages of a county CAR by year, for `export-tables` and `upload`), `split.rs` (split and join a data-group root over 2 MiB), `space.rs` (the free disk space of `hash` and `export-tables`, before and while they write), `car.rs`, `cids.rs`, `canonical.rs`, `unixfs.rs`, `report.rs`, `js/` (the QuickJS runtime and its Node shim `js/node.js`), `ocr.rs` (`ocr(bytes)` for scripts: Apple Vision and LiveText only on macOS on Apple silicon, through `mac-ocr.swift`, which `build.rs` compiles and the binary embeds).
- `assets/`: JavaScript embedded in the binary (`cheerio.js`; `units.js`, the source-unit paths of `docs/source-units.md`, also `require('units')` for scripts). `scripts/bundle-cheerio.sh` rebuilds the cheerio bundle. `county-scripts/`: the county scripts `--county` runs, which `build.rs` embeds.
- `.github/workflows`: `ci.yml` (pull requests), `build.yml` (Linux binaries of every commit on `main`, as pre-release `build-<commit>`), `release.yml` (a `v2.*` tag: a draft GitHub release with the Linux binaries), `binaries.yml` (the Build matrix whose artifacts Release reuses). `scripts/release-macos.sh <tag> <ssh destination>` builds and tests the macOS binary on the Mac mini, adds it to the draft and publishes the release, "Latest" unless it is a pre-release.

## Contracts that must not break

- **macOS release binaries are compiled on the Mac mini only**, never on a GitHub runner. Keep `aarch64-apple-darwin` out of `binaries.yml`.
- **Installing `main` on Linux needs no Rust.** `build.yml` publishes `elephant-cli-<target>.tar.gz` for every commit on `main` as the pre-release `build-<commit>`; keep the archive names and the single `elephant-cli` file inside them.
- **1.x stays untouched.** The `v1` branch and the npm package belong to 1.x. Atlas CI installs a pinned `v2.*` release (`.github/workflows/validate.yml` in the atlas repository).
- **Atlas CI** runs `elephant-cli validate <file.car> --output-csv <csv>` and treats exit `0` as a valid archive. It feeds CARs written by `hash --output-car` and CARs exported by a gateway, with linked and with packed data groups, and passes no option for either: previously valid CARs stay valid except for inline individual sources. Every individual source must link to a tar.gz archive, even under an older schema.
- **DataGroupIndex v2** holds one schema CID per CAR, a record count and shard links. Each shard lists packed record links in `groups`. A build from a `--base-car` names the current schema, and only if every record it keeps passes that one. Keep legacy `CountyIndex` v1 readers for both `property_cid` and `group_cid` entries. Optional Seed metadata belongs to ZIP and CSV outputs only.
- **Packages by year**: `cid` of a page and `county_root` of the tables name a raw `DataGroupPackages` list. Atlas and the Elephant MCP read its exact fields. A CAR that is not split keeps the bytes it had. A package root must stay the one `hash` gives for its records alone.
- **Compressed CARs** are a chain of 12 bytes (a frame that zstd skips, with a length) and that many bytes: one frame of at most 1 MiB, and behind it possibly one that zstd skips. mining-node reads this chain itself, so do not put anything else between or behind the frames.
- **The kit's oracle agent** runs the sequence under "Publish a County" in the README and reads these stdout lines: `CAR written: <file> (<n> blocks, root <cid>)`, `Tables written: <dir> (<n> tables, <n> parts, root <cid>)`, `Atlas page written: <path> group <key>`, `Properties processed: <n>, succeeded: <n>, failed: <n>`.
- **County scripts** are read from elephant-xyz/cli-configurations when the CLI runs, never built in: `scripts.rs` asks GitHub which commit `main` (or `ELEPHANT_CLI_CONFIGURATIONS_REF`) is and downloads that commit's `states/**/handler.js` and county `manifest.yaml` files once into `~/.elephant-cli/cli-configurations/<commit>/` (refreshing older handlers-only caches online). Without `ELEPHANT_CLI_CONFIGURATIONS_REF`, offline or unreachable-GitHub runs fall back to the commit `main` last named (else the newest download); with an explicit `ELEPHANT_CLI_CONFIGURATIONS_REF`, a 40-hex commit pin runs only that exact commit and a branch/tag ref falls back only to what that ref last named — never to another cached commit. No copy and no pin live in this repository. `ELEPHANT_CLI_CONFIGURATIONS` names a local checkout to run from instead (setting both `ELEPHANT_CLI_CONFIGURATIONS` and `ELEPHANT_CLI_CONFIGURATIONS_REF` exits `2`); `ELEPHANT_GITHUB_URL` replaces GitHub in tests (tests/remote_scripts.rs). tests/bundled.rs runs against tests/fixtures/cli-configurations, and tests/manifest.rs covers the v1 county manifest loader (`manifest.rs`, `scripts.rs`) against tests/fixtures/manifest-configurations. `--state --county --data-group --source` name a legacy script, one flag per folder; `--params` reaches the script as given; the JSON `script` names the commit that ran.
- **`publication_priority`** is a contract shared with cli-configurations (`docs/manifest-v1-contract.md` there). `hash` reads it only when `--state --county --data-group` select the group, and decides by the exact hosts, and exact paths where declared, of the requests in the packed records. Never infer a source from anything else: refuse such input, keep such a baseline record.
- **`hash` packs every non-Seed group** and fails groups that cannot be packed. The optional Seed keeps its original property CID. The packed outputs under `tests/fixtures/hash/*/packed` come from the 1.x CLI. Keep older linked and split archives readable. Published CIDs depend on canonical JSON, link sorting, codec choice and CAR layout.

## CLI rules

- stdout is the result: a text report, or exactly one JSON document with `--json`. Everything else goes to stderr.
- Every `--json` document names its `command` and `input` and uses snake_case keys. The `--output-json` files of `export-tables` and `upload` keep the camelCase record 1.x wrote, because publication notes hold them.
- A reader that closes stdout early (`| head`) does not change the exit code or print an error.
- Exit `0` success, `1` the input failed its checks, `2` the command could not run.
- No prompts, no colour, no emoji, no progress bars, no network call that the command does not need.
- Do not add new CLI commands. Fit changes into the existing commands.

## Tests

- Tests sit at the public seam: they run the built binary on real files (`tests/*.rs`, helpers in `tests/support`) and assert on exit code, stdout, stderr and the files written.
- Expected outputs under `tests/fixtures/*/expected` came from elephant-cli 1.58.1 on the same inputs. Do not regenerate them from this crate's own output.
- Write the failing test first. After it passes, break the code on purpose once to see the test fail for the right reason.
- `tests/transform_engine.rs` holds the embedded JavaScript engine to Node's answers: each case in `tests/fixtures/transform/engine` is a script, and `golden.sh` there writes what Node reports for it. The shim (`src/js/node.js`) holds only what the published county scripts use: when a script needs something the engine lacks, add it with a case there, and do not add what no script uses.
- `scripts/parity` compares this crate with elephant-cli 1.x on generated input and fuzzes `validate` and `hash`. Run the relevant script after changing the validator, hashing or the table export. For JavaScript engine changes, run `cargo test --test transform_engine`.
- Tests never use the network: `tests/fixtures/lexicon` is the schema cache, and `tests/support/http.rs` is a local HTTP server.

## Style

- Keep logic in one function unless a piece is reused or stands on its own.
- Prefer early returns to `else`. Prefer immutable bindings to `let mut`.
- No `unwrap` or `expect` on anything that depends on input; return the error with the path or CID it concerns.
- No `unsafe` without a comment saying why it is sound.
- Prefer single-word names where they stay clear.
- A new dependency needs a reason a few lines of code cannot meet, and a maintainer that will still be there next year.
- Commit messages are conventional commits with lowercase subjects: `feat`, `fix`, `docs`, `style`, `refactor`, `perf`, `test`, `build`, `ci`, `chore`, `revert`.

## Documentation

- Target end-user workflows first; order sections by execution.
- Long guides get a table of contents.
- For each command: purpose, required inputs, outputs, options and an example invocation.
- When an option or output changes, update the README and the `--help` text in `src/main.rs` together.
