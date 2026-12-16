"""Write cases.json: inputs of the work ledger and what columns.py (the reference encoder, copied here
unchanged) makes of them. The tests in src/ledger.rs hold the Rust encoder to these.

    python3 -B generate.py
"""

import json
from pathlib import Path
from random import Random

from columns import encode

HERE = Path(__file__).resolve().parent


def case(name, maps, extracted, retained, doc):
    maps = sorted(set(map(tuple, maps)))
    row = dict(name=name, maps=maps, extracted=sorted(extracted), retained=sorted(retained), doc=doc)
    try:
        row["ledger"] = encode(set(maps), dict(extracted=set(extracted), retained=set(retained)), doc)
    except Exception as error:  # the reference refuses it: so must the port
        row["error"] = type(error).__name__
    return row


def synthetic():
    """test_columns.py's cases, then edge cases it does not reach, then random paths."""
    rng = Random(42)
    special = ["", "/a[1]", "/a[1]/text()[3]", "$.f[01]", "$.f[02]", "$.f[1]", "$.f[2]", "$.weird{2:4}",
               "$.literal[1:4]", '$["a.b[7]"]', "$.x{{1,3}}", "$.x{1,3}", "$.x{", "$.x{1", "$.x{2", "$.x{3",
               "$.🦊", "$.", "$.f[99999999999999999999]", "$.二", "$.a", "$.a.b", "$.x{foo}", "$.x\n1", "$.x\n2"]
    for rep in range(10):
        sample = set(special + [f"$.year_{y}.values[{i}].{x}" for y in range(2021, 2026)
                                for i in (0, 1, 3, 4, 5) for x in ["first", "last"]])
        names = sorted(sample)
        ext = sample.copy() if not rep else set(rng.sample(names, 70))
        ret = ext.copy() if not rep else set(rng.sample(sorted(ext), 30))
        maps = {("label", "cid1", p, "one") for p in sample} | {("label", "cid2", "$.a", "two"), ("other", "cid1", "$.x{1,3}", "one")}
        yield case(f"test_columns {rep}", maps, ext, ret, "doc")
    yield case("empty", [], [], [], "doc")
    edge = ["$.x²1", "$.x²2", "$.x²3", "$.x٣1", "$.x٣2", "$.x٣3", "$.二5", "$.二6", "$.二7", "$.a01", "$.a02", "$.a03",
            "$.n999999999999998", "$.n999999999999999", "$.n1000000000000000", "$.n1000000000000001",
            "$.r[1].a", "$.r[2].a", "$.r[3].b", "$.r[4].a", "/t[1]/x[1]/y", "/t[1]/x[2]/z", "/u/x[1]/y", "/u/x[2]/z",
            "$.s", "$.s.t", "$.s.t.u"] + [f"$.v[{i}]" for i in list(range(10)) + [12, 14, 15]]
    yield case("edge", [("property", "c1", p, "f") for p in edge[:9]] + [("lot", "c2", "$.only.mapped", "g")],
               edge, edge[::2], "doc")
    yield case("retained but not extracted", [], ["$.a"], ["$.a", "$.b"], "doc")
    yield case("the empty path alone", [], [""], [""], "doc")
    alphabet = ["/", ".", "[", "]", "{", "}", ",", ":", "0", "1", "2", "9", "a", "b", "²", "٣", "二", "🦊", "", "\n", "$"]
    rng = Random(7)
    for at in range(100):
        paths = sorted({"".join(rng.choice(alphabet) for _ in range(rng.randint(0, 9))) for _ in range(rng.randint(1, 40))})
        ext = {p for p in paths if rng.random() < 0.8}
        ret = {p for p in sorted(ext) if rng.random() < 0.5}
        maps = [(rng.choice("ab"), rng.choice(["c1", "c2", "c3"]), p, rng.choice("fg")) for p in paths if p not in ext or rng.random() < 0.3]
        yield case(f"random {at}", maps, ext, ret, "doc")


def main():
    # Two real parcels (one Cobb, one Bexar), kept from earlier runs: their inputs, re-encoded.
    reals = [c for c in json.loads((HERE / "cases.json").read_text()) if c["name"].startswith("sample")]
    reals = [case(c["name"], c["maps"], c["extracted"], c["retained"], c["doc"]) for c in reals]
    rows = list(synthetic()) + reals
    out = HERE / "cases.json"
    out.write_text("[\n" + ",\n".join(json.dumps(r, ensure_ascii=False, sort_keys=True) for r in rows) + "\n]\n")
    print(f"{out}: {len(rows)} cases")


if __name__ == "__main__":
    main()
