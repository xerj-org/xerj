"""Overlay the name-matched map with Lean environment records.

Each record is one declaration Lean found in an olean. ``collectAxioms``
supplies the kernel axioms. The spine is a walk of ``getUsedConstants``:
at each step the longest named theorem in the term, then a shortest
continuation through definitions until ``propext``, ``Classical.choice``,
or ``Quot.sound``. A declaration whose closure contains none of those
three has height 0. A declaration with no olean record stays unplaced.
"""

from __future__ import annotations

import math
from collections import defaultdict


def load_records(dump_paths: list[str], id_paths: list[str], sources: list[str]) -> dict:
    """Parse REC lines and id maps into an environment document."""
    import json
    from pathlib import Path

    by_decl: dict[str, dict] = {}
    for path, source in zip(dump_paths, sources):
        for line in Path(path).read_text(encoding="utf-8", errors="replace").splitlines():
            if not line.startswith("REC "):
                continue
            rec = json.loads(line[4:])
            rec["source"] = source
            by_decl[rec["n"]] = rec
    concepts = {}
    for path in id_paths:
        for line in Path(path).read_text(encoding="utf-8").splitlines():
            if not line.strip():
                continue
            cid, decl = line.split("\t", 1)
            rec = by_decl.get(decl)
            if rec is None:
                continue
            concepts[cid] = {
                "decl": decl,
                "kind": rec["k"],
                "sorry": rec["sorry"],
                "axioms": rec["ax"],
                "type": rec["ty"],
                "spine": rec["sp"],
                "depends": rec["dep"],
                "source": rec["source"],
            }
    return {"concepts": concepts}


def _depth(spine: list[dict], axioms: list[str]) -> int:
    if not spine:
        return 0
    if not axioms and not spine[0].get("axiom"):
        return 0
    return max(0, len(spine) - 1)


def apply(graph: dict, entries: list[dict], environment: dict) -> dict:
    """Replace depths and spines using ``environment['concepts']``."""
    by_id = environment.get("concepts") or {}
    # Reverse edges among concepts that name each other's declarations.
    decl_to_ids: dict[str, list[str]] = defaultdict(list)
    for cid, rec in by_id.items():
        decl_to_ids[rec["decl"]].append(cid)
    used_by: dict[str, list[str]] = defaultdict(list)
    for cid, rec in by_id.items():
        for dep in rec.get("depends") or []:
            for other in decl_to_ids.get(dep["n"], []):
                if other != cid:
                    used_by[other].append(cid)

    concepts = []
    known_max: dict[str, int] = defaultdict(int)
    for row in graph["concepts"]:
        rec = by_id.get(row["id"])
        if rec is None:
            row["elaborated"] = False
            row["unknown"] = True
            row["depth"] = -1
            row["spine"] = []
            row["dependsOn"] = []
            row["usedBy"] = []
            row["sorry"] = False
            row["typeSignature"] = ""
            concepts.append(row)
            continue
        spine = []
        for step in rec.get("spine") or []:
            spine.append({
                "name": step["n"],
                "kind": step["k"],
                "axiom": step["k"] == "axiom" or step["n"] in (
                    "propext", "Classical.choice", "Quot.sound"),
            })
        axioms = list(rec.get("axioms") or [])
        depth = _depth(spine, axioms)
        depends = [
            {"name": d["n"], "kind": d["k"], "axiom": d["k"] == "axiom"}
            for d in (rec.get("depends") or [])
        ]
        users = [{"id": other} for other in used_by.get(row["id"], [])[:12]]
        row["elaborated"] = True
        row["unknown"] = False
        row["depth"] = depth
        row["spine"] = spine
        row["dependsOn"] = depends
        row["usedBy"] = users
        row["sorry"] = bool(rec.get("sorry"))
        row["typeSignature"] = rec.get("type") or ""
        row["axioms"] = axioms
        known_max[row["area"]] = max(known_max[row["area"]], depth)
        concepts.append(row)

    # Positions. Elaborated nodes sit at their depth. The rest stay in the
    # same subject column, above that column's known depths.
    area_x = {a["name"]: a["x"] for a in graph["areas"]}
    buckets: dict[tuple[str, int], int] = defaultdict(int)
    for row in concepts:
        key = (row["area"], row["depth"] if not row["unknown"] else -1)
        k = buckets[key]
        buckets[key] = k + 1
        angle = k * 2.399963
        if row["unknown"]:
            y = (known_max[row["area"]] + 2) * 1.15 + (k % 6) * 0.42
            rad = 0.25 + 0.16 * ((k // 6) % 4)
            angle = (k // 6) * 2.399963
        else:
            y = row["depth"] * 1.15
            rad = 0.15 + 0.08 * (k % 5)
        base = area_x.get(row["area"], 0)
        row["x"] = round(base + math.cos(angle) * rad, 3)
        row["y"] = round(y, 3)
        row["z"] = round(math.sin(angle) * rad, 3)

    graph["concepts"] = concepts
    graph["max_depth"] = max(known_max.values(), default=0)
    graph["note"] = environment.get("note") or graph["note"]
    elaborated = [c for c in concepts if c["elaborated"]]
    graph["counts"] = {
        "declarations_indexed": graph["counts"].get("declarations_indexed", 0),
        "declarations_reaching_an_axiom": sum(1 for c in elaborated if c.get("axioms")),
        "axioms": len(graph["axioms"]),
        "concepts": len(concepts),
        "with_axiom_path": sum(1 for c in elaborated if c["spine"] and c["spine"][0].get("axiom")),
        "elaborated": len(elaborated),
        "dependency_unknown": sum(1 for c in concepts if c["unknown"]),
        "areas": len(graph["areas"]),
        "sorry": sum(1 for c in elaborated if c.get("sorry")),
    }
    # Copy the facts onto the corpus entries so the pack and data.json carry them.
    for entry in entries:
        rec = by_id.get(entry["id"])
        if rec is None:
            entry["environment"] = "none"
            entry["kernel_axioms"] = []
            entry["dependency_depth"] = None
            entry["type_signature"] = ""
            entry["direct_dependencies"] = []
            entry["reverse_dependencies"] = []
            entry["olean_sorry"] = False
            continue
        entry["environment"] = rec.get("source") or "olean"
        entry["kernel_axioms"] = list(rec.get("axioms") or [])
        entry["dependency_depth"] = _depth(
            [{"axiom": s["k"] == "axiom", "n": s["n"]} for s in rec.get("spine") or []],
            entry["kernel_axioms"],
        )
        entry["type_signature"] = rec.get("type") or ""
        entry["direct_dependencies"] = [d["n"] for d in rec.get("depends") or []]
        entry["reverse_dependencies"] = used_by.get(entry["id"], [])[:12]
        entry["olean_sorry"] = bool(rec.get("sorry"))
        entry["lean_module"] = rec.get("module") or entry.get("lean_module") or ""
    return graph
