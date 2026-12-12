#!/usr/bin/env python3
"""Turn a Lean environment dump into landing/math/environment.json.

This is the elaborated slice, not the name match in graph.py. Lean must
already have the oleans. The commands that produced the committed file, on
mathlib 02a839bc624a28155c9f37ede1e7945c955633f4 with lean-toolchain
leanprover/lean4:v4.37.0-rc1 and Batteries 5bbf09efdc4bc21d831d1a9764c702af15aa564b:

    lake exe cache get Mathlib/Geometry/Euclidean/Angle/Unoriented/RightAngle.lean
    lake env lean AxiomSlice.lean

AxiomSlice.lean imports the modules under test and, for each declaration,
runs collectAxioms and ConstantInfo.getUsedConstantsAsSet. The stdout shape
is lines beginning with AXIOMS, AXIOM, KIND, USE, or MISSING. A second file
maps concept id to declaration name, one tab-separated pair per line.

    python3 scripts/math-corpus/environment_slice.py dump.out ids.tsv landing/math/environment.json

The committed JSON is that output. Re-run only after the oleans exist.
Do not fill gaps by name matching.
"""

from __future__ import annotations

import json
import sys
from collections import Counter
from pathlib import Path


def parse_dump(text: str) -> dict[str, dict]:
    recs: dict[str, dict] = {}
    cur: dict | None = None
    for line in text.splitlines():
        if line.startswith("AXIOMS "):
            name = line.split()[1]
            cur = {"name": name, "axioms": [], "direct": [], "kind": None}
            recs[name] = cur
        elif line.startswith("AXIOM ") and cur is not None:
            cur["axioms"].append(line.split()[1])
        elif line.startswith("KIND ") and cur is not None:
            cur["kind"] = line.split()[-1]
        elif line.startswith("USE ") and cur is not None:
            kind, name = line.split()[1], line.split()[2]
            cur["direct"].append({"kind": kind, "name": name})
    return recs


def main(argv: list[str]) -> int:
    if len(argv) != 4:
        print("usage: environment_slice.py dump.out ids.tsv out.json", file=sys.stderr)
        return 2
    recs = parse_dump(Path(argv[1]).read_text(encoding="utf-8"))
    concepts = {}
    for line in Path(argv[2]).read_text(encoding="utf-8").splitlines():
        if not line.strip():
            continue
        cid, name = line.split("\t")
        rec = recs.get(name)
        if rec is None:
            continue
        concepts[cid] = {
            "decl": name,
            "kind": rec["kind"],
            "axioms": rec["axioms"],
            "direct": rec["direct"],
        }
    sets = Counter(tuple(sorted(r["axioms"])) for r in recs.values())
    doc = {
        "note": (
            "Axiom closure and direct constants from Lean's environment, "
            "read off imported oleans. collectAxioms walks the type and the value. "
            "getUsedConstantsAsSet is the constants in that type and value. "
            "This is not a name match. An empty axiom list means the environment "
            "recorded no kernel axiom."
        ),
        "mathlib_commit": "02a839bc624a28155c9f37ede1e7945c955633f4",
        "lean_tag": "v4.37.0-rc1",
        "lean_commit": "0b77e12952ad39077d80d8bd6b66d601f225c321",
        "batteries_commit": "5bbf09efdc4bc21d831d1a9764c702af15aa564b",
        "counts": {
            "concepts": len(concepts),
            "declarations": len(recs),
            "with_all_three_axioms": sets[("Classical.choice", "Quot.sound", "propext")],
            "with_no_kernel_axiom": sets[()],
            "propext_only": sets[("propext",)],
            "propext_and_quot": sets[("Quot.sound", "propext")],
            "choice_and_propext": sets[("Classical.choice", "propext")],
            "choice_only": sets[("Classical.choice",)],
            "quot_only": sets[("Quot.sound",)],
        },
        "concepts": concepts,
    }
    Path(argv[3]).write_text(
        json.dumps(doc, ensure_ascii=False, sort_keys=True, separators=(",", ":")) + "\n",
        encoding="utf-8",
    )
    print(doc["counts"])
    return 0


if __name__ == "__main__":
    raise SystemExit(main(sys.argv))
