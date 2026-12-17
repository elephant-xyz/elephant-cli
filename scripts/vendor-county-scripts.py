#!/usr/bin/env python3
"""Copy the scripts pinned in assets/county-scripts/lock.json into assets/county-scripts/.

    python3 scripts/vendor-county-scripts.py

The binary embeds that folder (build.rs), so `--county <slug> --data-group <label>` needs no script
argument. Run this when a pin changes, then commit the folder: `cargo build` itself never needs Node or the
network.

- Each county lists, per command (`prepare`, `transform`) and data group, a pinned file: read with
  `git show <commit>:<path>` (never a working tree) and copied to <slug>/<command>/<group>/handler.js.
  An empty sha256 (a new pin) is filled in from the commit; a set one must match.
- A data group with several transform scripts (Property Improvement: one per permit source platform)
  lists them under `scripts`, each with the URL prefixes it reads (`match`); each is copied to
  <slug>/transform/<group>/<script>/handler.js.
- shared.transform.Mortgage: elephant-xyz/county-scripts at its pinned commit, built with
  `npm ci --ignore-scripts` and `npm run build`; dist/mortgage/handler.js is bundled.

Repositories are cloned with `gh` (county-scripts is private). Every bundled file is published in the
public binary, so each is scanned for secrets first; a hit stops the run and writes nothing.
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


def sha(data):
    return hashlib.sha256(data).hexdigest()


def git(repo, *args):
    return subprocess.run(["git", "-C", str(repo), *args], check=True, capture_output=True).stdout


def clone(repository, into):
    subprocess.run(["gh", "repo", "clone", repository, str(into), "--", "-q", "--filter=blob:none", "--no-checkout"], check=True)
    return into


def scan(name, data):
    found = [label for label, pattern in SECRETS if pattern.search(data)]
    if found:
        sys.exit(f"{name}: looks like it holds a secret ({', '.join(found)}); not bundled")


def pinned(repo, name, source):
    commit = source["commit"]
    git(repo, "fetch", "-q", "origin", commit)
    data = git(repo, "show", f"{commit}:{source['path']}")
    if not source["sha256"]:
        source["sha256"] = sha(data)  # a new pin: record what the commit holds
    if sha(data) != source["sha256"]:
        sys.exit(f"{name}: {source['path']} at {commit} has sha256 {sha(data)}, the lock says {source['sha256']}")
    return {"handler.js": data}


def mortgage(work, source):
    repo = work / "county-scripts"
    subprocess.run(["gh", "repo", "clone", source["repository"], str(repo), "--", "-q"], check=True)
    git(repo, "checkout", "-q", source["commit"])
    subprocess.run(["npm", "ci", "--ignore-scripts"], cwd=repo, check=True, capture_output=True)
    subprocess.run(["npm", "run", "build"], cwd=repo, check=True, capture_output=True)
    data = (repo / source["path"]).read_bytes()
    if source["sha256"] and sha(data) != source["sha256"]:
        sys.exit(f"Mortgage: {source['path']} built at {source['commit']} has sha256 {sha(data)}, the lock says {source['sha256']}")
    source["sha256"] = sha(data)
    return {"handler.js": data}


def main():
    if len(sys.argv) != 1:
        sys.exit(__doc__)
    lock = json.loads(LOCK.read_text())
    with tempfile.TemporaryDirectory() as temp:
        work = Path(temp)
        bundle = {}
        repos = {}
        for slug, county in sorted(lock["counties"].items()):
            for command in ("prepare", "transform"):
                for group, pin in county.get(command, {}).items():
                    # a group with several scripts (one per source platform) keeps each in its own folder
                    for folder, source in pin["scripts"].items() if "scripts" in pin else [(None, pin)]:
                        name = source["repository"]
                        repo = repos.get(name) or repos.setdefault(name, clone(name, work / f"repo-{len(repos)}"))
                        path = "/".join(filter(None, [slug, command, group, folder]))
                        bundle[path] = pinned(repo, path, source)
        for group, source in lock["shared"]["transform"].items():
            bundle[f"shared/transform/{group}"] = mortgage(work, source)
        for folder, files in bundle.items():
            for name, data in files.items():
                scan(f"{folder}/{name}", data)
        for entry in ASSETS.iterdir():
            if entry.is_dir():
                shutil.rmtree(entry)
        for folder, files in bundle.items():
            for name, data in files.items():
                target = ASSETS / folder / name
                target.parent.mkdir(parents=True, exist_ok=True)
                target.write_bytes(data)
    LOCK.write_text(json.dumps(lock, indent=2) + "\n")
    print(f"bundled {len(bundle)} scripts")


if __name__ == "__main__":
    main()
