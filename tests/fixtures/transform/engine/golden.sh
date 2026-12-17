#!/usr/bin/env bash
# Writes <case>.json for every <case>.js here by running it on Node, the
# engine county scripts were written for. The tests then hold the embedded
# engine to those answers. Run it as `tests/fixtures/transform/engine/golden.sh`.
set -euo pipefail
here="$(cd "$(dirname "$0")" && pwd)"
for script in "$here"/*.js; do
  # Run the handler as the main CommonJS module so require.main and process.argv match the CLI.
  work="$(mktemp -d)"
  cp "$script" "$work/handler.cjs"
  cat >> "$work/handler.cjs" <<'JS'
exports.handler({
  writeJson: (name, value) => require('fs').writeFileSync(name + '.json', JSON.stringify(value, null, 2)),
});
JS
  (cd "$work" && TZ=UTC node handler.cjs)
  cp "$work/probe.json" "${script%.js}.json"
  rm -rf "$work"
done
