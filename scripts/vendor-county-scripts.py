#!/usr/bin/env python3
"""Bundle the elephant-cli scripts of elephant-xyz/county-scripts at one commit into assets/county-scripts/.

    python3 scripts/vendor-county-scripts.py [<commit>]

The binary embeds that folder (build.rs), so `--county <slug> --data-group <label>` needs no script
argument. Run this with a new county-scripts commit, then commit the folder: `cargo build` itself never
needs Node or the network.

county-scripts keeps every script under counties/<county>/<source>/ and lists them in source.json files;
its `npm run build` writes dist/cli/index.json (every county, source, data group and script, with its
sha256) and each script as dist/cli/<sha256>.js. This clones the repository with `gh` (it is private),
checks out the commit (by default the one lock.json pins), builds it, checks every file against its
sha256 and writes:

- assets/county-scripts/lock.json: the repository, the commit and the index;
- assets/county-scripts/<sha256>.js: each script, once however many counties use it.

Every bundled file is published in the public binary, so each is scanned for secrets first; a hit stops
the run and writes nothing.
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
ABOUT = (
    "Written by scripts/vendor-county-scripts.py from dist/cli/index.json of the repository at the commit: "
    "never edit by hand. Each script is bundled as <sha256>.js."
)


def run(*args, cwd=None):
    return subprocess.run(args, cwd=cwd, check=True, capture_output=True).stdout


def main():
    lock = json.loads(LOCK.read_text())
    repository = lock.get("repository", "elephant-xyz/county-scripts")
    commit = sys.argv[1] if len(sys.argv) > 1 else lock["commit"]
    with tempfile.TemporaryDirectory() as work:
        repo = Path(work) / "county-scripts"
        run("gh", "repo", "clone", repository, str(repo), "--", "-q")
        run("git", "checkout", "-q", commit, cwd=repo)
        commit = run("git", "rev-parse", "HEAD", cwd=repo).decode().strip()
        run("npm", "ci", "--ignore-scripts", cwd=repo)
        run("npm", "run", "build", cwd=repo)
        built = repo / "dist" / "cli"
        index = json.loads((built / "index.json").read_text())
        files = {}
        for slug, county in index["counties"].items():
            for name, source in county["sources"].items():
                for group, commands in source["groups"].items():
                    for command, script in commands.items():
                        data = (built / f"{script['sha256']}.js").read_bytes()
                        if hashlib.sha256(data).hexdigest() != script["sha256"]:
                            sys.exit(f"{slug} {name} {group} {command}: {script['path']} does not match its sha256")
                        found = [label for label, pattern in SECRETS if pattern.search(data)]
                        if found:
                            sys.exit(f"{script['path']}: looks like it holds a secret ({', '.join(found)}); not bundled")
                        files[script["sha256"]] = data
    shutil.rmtree(ASSETS)
    ASSETS.mkdir(parents=True)
    for sha256, data in files.items():
        (ASSETS / f"{sha256}.js").write_bytes(data)
    written = {"_about": ABOUT, "repository": repository, "commit": commit, "counties": index["counties"]}
    LOCK.write_text(json.dumps(written, indent=2) + "\n")
    scripts = sum(len(c) for county in index["counties"].values() for s in county["sources"].values() for c in s["groups"].values())
    print(f"bundled {scripts} scripts of {len(index['counties'])} counties as {len(files)} files, {repository} {commit[:7]}")


if __name__ == "__main__":
    main()
