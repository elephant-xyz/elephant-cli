#!/usr/bin/env python3
"""Bundle elephant-xyz/cli-configurations at one commit into assets/county-scripts/.

    python3 scripts/vendor-county-scripts.py [<commit>]

The binary embeds that folder (build.rs), so `--state --county --data-group --source` needs no script
argument. Run this with a new cli-configurations commit, then commit the folder: `cargo build` itself never
needs the network.

cli-configurations keeps every script at states/<STATE>/<County>/<Data_group>/<source host>/<step>/handler.js
(step: prepare or transform), with an optional prepare/params.json. This clones the repository, checks out
the commit (by default the one lock.json pins), and copies every non-empty handler.js and params.json to
assets/county-scripts/ under the same path, with lock.json naming the repository, the commit and each file's
sha256. An empty handler.js is a placeholder and is skipped.

Every bundled file is published in the public binary, so each is scanned for secrets first; a hit stops the
run and writes nothing.
"""

import hashlib
import json
import re
import shutil
import subprocess
import sys
import tempfile
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
ASSETS = ROOT / "assets" / "county-scripts"
LOCK = ASSETS / "lock.json"
SECRETS = [
    ("AWS access key", re.compile(rb"\b(AKIA|ASIA)[0-9A-Z]{16}\b")),
    ("private key", re.compile(rb"-----BEGIN [A-Z ]*PRIVATE KEY-----")),
    ("GitHub token", re.compile(rb"\b(ghp|gho|ghs|ghu|github_pat)_[A-Za-z0-9_]{20,}")),
    ("Slack token", re.compile(rb"\bxox[abprs]-[A-Za-z0-9-]{10,}")),
    ("bearer token", re.compile(rb"[Bb]earer\s+[A-Za-z0-9._~+/-]{24,}")),
    ("key or password literal", re.compile(rb"(?i)\b(api[_-]?key|secret|password|passwd|token)\b\s*[:=]\s*['\"][^'\"\s]{12,}['\"]")),
]
ABOUT = "Written by scripts/vendor-county-scripts.py from the repository at the commit: never edit by hand."


def run(*args, cwd=None):
    return subprocess.run(args, cwd=cwd, check=True, capture_output=True).stdout


def main():
    lock = json.loads(LOCK.read_text())
    repository = lock.get("repository", "elephant-xyz/cli-configurations")
    if "cli-configurations" not in repository:
        repository = "elephant-xyz/cli-configurations"
    commit = sys.argv[1] if len(sys.argv) > 1 else lock["commit"]
    with tempfile.TemporaryDirectory() as work:
        repo = Path(work) / "cli-configurations"
        run("git", "clone", "-q", f"https://github.com/{repository}.git", str(repo))
        run("git", "checkout", "-q", commit, cwd=repo)
        commit = run("git", "rev-parse", "HEAD", cwd=repo).decode().strip()
        files, skipped = {}, []
        for path in sorted((repo / "states").rglob("*")):
            if not path.is_file() or path.name not in ("handler.js", "params.json"):
                continue
            name = path.relative_to(repo).as_posix()
            parts = name.split("/")
            if len(parts) != 7 or parts[5] not in ("prepare", "transform"):
                sys.exit(f"{name}: not at states/<STATE>/<County>/<Data_group>/<source host>/<step>/")
            data = path.read_bytes()
            if not data.strip():
                skipped.append(name)
                continue
            found = [label for label, pattern in SECRETS if pattern.search(data)]
            if found:
                sys.exit(f"{name}: looks like it holds a secret ({', '.join(found)}); not bundled")
            files[name] = data
    shutil.rmtree(ASSETS)
    for name, data in files.items():
        (ASSETS / name).parent.mkdir(parents=True, exist_ok=True)
        (ASSETS / name).write_bytes(data)
    pins = {name: hashlib.sha256(data).hexdigest() for name, data in files.items()}
    LOCK.write_text(json.dumps({"_about": ABOUT, "repository": repository, "commit": commit, "files": pins}, indent=2) + "\n")
    scripts = sum(name.endswith("/handler.js") for name in files)
    print(f"bundled {scripts} scripts from {repository} {commit[:7]}; skipped {len(skipped)} empty: {', '.join(skipped) or 'none'}")


if __name__ == "__main__":
    main()
