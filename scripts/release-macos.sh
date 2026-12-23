#!/usr/bin/env bash
# Finish a release: build and test its macOS binary on the Mac mini, never on a GitHub runner.
# release.yml leaves a draft with the Linux archives. This adds the macOS archive and publishes it.
# Usage: scripts/release-macos.sh <tag> <ssh destination of an Apple silicon Mac with cargo and swiftc>
# Run it where gh is signed in. The Mac needs no GitHub account.
set -euo pipefail

tag=${1:?missing tag}
mac=${2:?missing ssh destination}
target=aarch64-apple-darwin
export GH_REPO=elephant-xyz/elephant-cli
[[ "$(gh release view "$tag" --json isDraft --jq .isDraft)" == true ]] || { echo "$tag has no draft release" >&2; exit 1; }

dist=$(mktemp -d)
trap 'rm -rf "$dist"' EXIT
gh release download "$tag" --dir "$dist" --pattern '*linux*' --pattern SHA256SUMS
(cd "$dist" && sha256sum -c --ignore-missing SHA256SUMS)

ssh "$mac" bash -s "$tag" "$target" "https://github.com/$GH_REPO" > "$dist/elephant-cli-$target.tar.gz" <<'REMOTE'
set -euo pipefail
exec 3>&1 >&2 # only the archive goes to stdout
export PATH="$HOME/.cargo/bin:/opt/homebrew/bin:$PATH"
[[ "$(uname -sm)" == "Darwin arm64" ]]
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
git clone -q --depth 1 --branch "$1" "$3" "$work/src" < /dev/null
cd "$work/src"
cargo build --release --locked --target "$2" < /dev/null
cargo test --release --locked --target "$2" < /dev/null
[[ "$("target/$2/release/elephant-cli" --version)" == "elephant-cli ${1#v}" ]]
# without macOS metadata, which would be a second entry
COPYFILE_DISABLE=1 tar --no-xattrs -czf - -C "target/$2/release" elephant-cli >&3
REMOTE

cd "$dist"
[[ "$(tar -tzf "elephant-cli-$target.tar.gz")" == elephant-cli ]]
sha256sum elephant-cli-*.tar.gz > SHA256SUMS
[[ "$(wc -l < SHA256SUMS)" -eq 5 ]]
gh release upload "$tag" "elephant-cli-$target.tar.gz" SHA256SUMS --clobber
gh release edit "$tag" --draft=false
