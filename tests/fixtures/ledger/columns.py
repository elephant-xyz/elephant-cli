"""Ledger v1. All path IDs are zero-based ranks in the UTF-8 sorted, expanded
union of extracted and mapped paths. CID arrays are local to a label.
Run from this directory with python3 -B measure.py. Sample data is trusted.
"""

from collections import Counter, defaultdict
from itertools import groupby
import re

# Cut literal strings into conveniently sized chunks, never evaluate XPath/JSONPath.
# The first form captures an XPath step including a positional predicate.
TOKEN = re.compile(r"/[^/\[]*(?:\[[0-9]+\])?|\[[0-9]+\]|\.[^./\[]*|[^./\[]+|\[")
NUMBER = re.compile(r"(.*?)(0|[1-9][0-9]{0,14})(\]?)$", re.S)
SELECT = re.compile(r"\{\{|\{([0-9,:]+)\}")


def selector(numbers):
    parts = []
    for _, g in groupby(enumerate(sorted(numbers)), lambda pair: pair[1] - pair[0]):
        run = [v for _, v in g]
        if len(run) >= 3:
            parts.append(f"{run[0]}:{run[-1] + 1}")
        else:
            parts.extend(map(str, run))
    return "{" + ",".join(parts) + "}"


def tree(status):
    root = {}
    for path, st in status.items():
        node = root
        for k in TOKEN.findall(path):
            node = node.setdefault(k, {})
        node[""] = st

    def pack(node):
        if len(node) == 1 and "" in node:
            return node[""]
        out = {}

        def put(k, v):
            if k and isinstance(v, dict) and len(v) == 1 and "" not in v:
                ((tail, v),) = v.items()
                k += tail
            if k in out:
                raise ValueError("path collision")
            out[k] = v

        groups = defaultdict(list)
        for k, v in node.items():
            if k == "":
                put("", v)
                continue
            suffix = NUMBER.fullmatch(k)
            # Never reinterpret leading zeros or split very large integers.
            if suffix and not suffix[1][-1:].isdigit():
                groups[suffix[1], suffix[3], freeze(v)].append((int(suffix[2]), v))
            else:
                put(k.replace("{", "{{"), pack(v))
        for (stem, end, _), items in groups.items():
            ix = str(items[0][0]) if len(items) == 1 else selector(i for i, _ in items)
            put(stem.replace("{", "{{") + ix + end, pack(items[0][1]))
        return out

    def freeze(node):
        return tuple((k, freeze(v) if k else v) for k, v in sorted(node.items()))

    return pack(root)


def intern(root):
    """Visit sorted object keys in postorder. Count each parent shape once.
    A singleton array refers to an earlier entry in the shape table.
    """
    seen = {}
    used = Counter()

    def identify(node):
        if not isinstance(node, dict):
            return node
        edges = tuple((k, identify(v)) for k, v in sorted(node.items()))
        if edges not in seen:
            for _, child in edges:
                if isinstance(child, tuple):
                    used[child] += 1
            seen[edges] = len(seen)
        return edges

    key = identify(root)
    shapes = []
    refs = {}
    for edges in seen:
        obj = {k: refs[v] if isinstance(v, tuple) else v for k, v in edges}
        if used[edges] > 1:
            refs[edges] = [len(shapes)]
            shapes.append(obj)
        else:
            refs[edges] = obj
    return refs[key], shapes


def expand(key):
    # "{{" denotes a literal opening brace. Other braces start integer sets.
    choices = [""]
    start = 0
    for m in SELECT.finditer(key):
        stem = key[start : m.start()]
        if m[1] is None:
            values = ["{"]
        else:
            values = []
            for part in m[1].split(","):
                a, _, b = part.partition(":")
                if b:
                    values.extend(map(str, range(int(a), int(b))))
                else:
                    values.append(a)
        choices = [c + stem + i for c in choices for i in values]
        start = m.end()
    return [c + key[start:] for c in choices]


def unpack(node, shapes, prefix="", limit=None):
    if isinstance(node, list):
        (index,) = node
        assert type(index) is int and 0 <= index < (
            len(shapes) if limit is None else limit
        )
        yield from unpack(shapes[index], shapes, prefix, index)
        return
    if isinstance(node, dict):
        for key, v in node.items():
            for frag in expand(key):
                yield from unpack(v, shapes, prefix + frag, limit)
    else:
        assert node is None or (type(node) is int and node in (0, 1))
        yield prefix, node


def encode(maps, units, doc):
    ext, ret = units["extracted"], units["retained"]
    assert ret <= ext
    maps = list(maps)
    sources = {p for _, _, p, _ in maps}
    ids = {p: i for i, p in enumerate(sorted(ext | sources, key=str.encode))}
    status = {p: int(p in ret) if p in ext else None for p in ids}
    targets = defaultdict(lambda: defaultdict(lambda: defaultdict(set)))
    for label, cid, p, field in maps:
        targets[label][field][cid].add(ids[p])
    labels = {}

    def cell(s):
        if not s:
            return None
        return next(iter(s)) if len(s) == 1 else sorted(s)

    for label, fields in targets.items():
        cids = sorted({cid for col in fields.values() for cid in col})
        labels[label] = {
            "entities": cids,
            "fields": {
                f: [cell(col.get(e)) for e in cids] for f, col in fields.items()
            },
        }
    root, shapes = intern(tree(status))
    return {
        "version": 1,
        "source_document": doc,
        "counts": {
            "extracted": len(ext),
            "retained": len(ret),
            "mapped": len(sources),
            "mapped_retained": len(sources & ret),
        },
        "paths": root,
        "shapes": shapes,
        "labels": labels,
    }


def paths(led):
    rows = list(unpack(led["paths"], led["shapes"]))
    st = dict(rows)
    assert len(st) == len(rows)
    return sorted(st, key=str.encode), st


def decode(led):
    assert led["version"] == 1 and "stage" not in led
    names, st = paths(led)
    maps = set()
    for label, g in led["labels"].items():
        assert g["entities"] == sorted(set(g["entities"]))
        for field, col in g["fields"].items():
            assert len(col) == len(g["entities"])
            for cid, cell in zip(g["entities"], col):
                if cell is None:
                    continue
                indices = cell if isinstance(cell, list) else [cell]
                assert indices and sorted(set(indices)) == indices
                for i in indices:
                    assert type(i) is int and 0 <= i < len(names)
                    maps.add((label, cid, names[i], field))
    ext = {p for p, s in st.items() if s is not None}
    ret = {p for p, s in st.items() if s == 1}
    sources = {p for _, _, p, _ in maps}
    assert set(st) == ext | sources
    assert led["counts"] == dict(
        extracted=len(ext),
        retained=len(ret),
        mapped=len(sources),
        mapped_retained=len(sources & ret),
    )
    return maps, dict(extracted=ext, retained=ret), {led["source_document"]}


class Lookup:
    """One warm index per ledger CID, built outside the graph."""

    def __init__(self, led):
        maps, u, _ = decode(led)
        self.by_target = defaultdict(set)
        self.by_path = defaultdict(set)
        self.units = u
        for label, cid, p, f in maps:
            self.by_target[label, cid, f].add(p)
            self.by_path[p].add((label, cid, f))

    def sources_of(self, label, cid, field):
        return sorted(self.by_target.get((label, cid, field), ()))

    def fed_by(self, path):
        return sorted(self.by_path.get(path, ()))

    def status_of(self, path):
        if path in self.units["retained"]:
            return "retained"
        if path in self.units["extracted"]:
            return "stripped"
        return "not extracted"
