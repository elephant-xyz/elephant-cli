# Contributing to Elephant CLI

## Table of Contents

- [Set Up](#set-up)
- [Make a Change](#make-a-change)
- [Tests](#tests)
- [Style](#style)
- [Submit](#submit)
- [Release](#release)

## Set Up

You need Rust 1.85 or newer (<https://rustup.rs>).

```bash
git clone https://github.com/elephant-xyz/elephant-cli.git
cd elephant-cli
cargo build
./target/debug/elephant-cli --help
```

The legacy browser tests of `prepare` need the obscura headless browser. Download a `no-render` build from <https://github.com/h4ckf0r0day/obscura/releases> and point `OBSCURA_BIN` at the `obscura` binary. Without it those tests are skipped. The attached browser tests use local protocol peers. Set `ELEPHANT_CHROME_BIN` to the Chrome executable to also test forms, downloads and WebSocket messages in fresh headless profiles against local fixtures.

## Make a Change

1. Read `AGENTS.md`: it lists the layout, the rules every command follows, and the contracts with Atlas and the kit agents that must not break.
2. Write a test that fails for the behaviour you want (see [Tests](#tests)).
3. Make it pass with the smallest change.
4. Update `README.md` and the `--help` text in `src/main.rs` when an option or an output changes.

Try to fit new behaviour into one of the six commands before proposing a seventh.

## Tests

```bash
cargo test                                              # everything except the browser tests
OBSCURA_BIN=/path/to/obscura cargo test                 # with the browser tests
cargo test --test hash                                  # one file
```

- Tests run the built binary on real files and assert on its exit code, stdout, stderr and the files it writes. They do not call internal functions.
- Expected values come from somewhere other than this crate: the outputs under `tests/fixtures/*/expected` were written by elephant-cli 1.58.1, and CIDs in tests are literals.
- Tests do not use the network. `tests/fixtures/lexicon` is a schema cache, and `tests/support/http.rs` serves local HTTP.

### Checking against 1.x

`scripts/parity` holds checks that are too slow or need too much for the test suite: fuzzers for `validate` and `hash`, and comparisons with elephant-cli 1.x for hashing, validation findings and exported tables. Run the ones that concern your change; `scripts/parity/README.md` lists them.

## Style

```bash
cargo fmt
cargo clippy --all-targets -- -D warnings
```

Both must be clean; CI checks them. The rest of the style rules are in `AGENTS.md`.

## Submit

- Version 2 lives on `main`: branch from `main`, and open a pull request against `main`. 1.x lives on the `v1` branch.
- Commit messages are [conventional commits](https://www.conventionalcommits.org) with a lowercase subject: `feat(validate): accept gateway exports`.
- Say in the pull request what you ran and what it printed.

## Release

A release of version 2 is a tag `v2.*` on `main`. 1.x lives on the `v1` branch and is not affected.

1. Set the version in `Cargo.toml`, run `cargo build` to update `Cargo.lock`, add the entry to `CHANGELOG.md`, and merge into `main`.
2. On `main`: `git tag v<version> && git push origin v<version>`. `Release` leaves a draft with the Linux archives.
3. Where `gh` is signed in: `scripts/release-macos.sh v<version> <ssh destination of the Mac mini>`. It builds and tests the macOS (Apple silicon) binary on the mini, adds it to the draft and publishes the release. macOS binaries are never compiled on a GitHub runner.

Every commit on `main` is also built by the `Build` workflow and published as the pre-release `build-<commit>`, so `main` can be installed on Linux without a Rust toolchain. The newest 50 are kept.

`Release` waits for the successful `Build` run on `main` at the tagged commit. It downloads the tested Linux (x86_64 and arm64, GNU and musl) archives from that run into the draft, with their SHA-256 sums. A version with a hyphen is marked as a pre-release. A stable version becomes "Latest".

If a platform fails, rerun the failed `Build` jobs before rerunning `Release`. For expired artifacts, rerun the entire `Build` for that commit first. A manual `Release` run checks the selected commit’s artifacts without publishing.
