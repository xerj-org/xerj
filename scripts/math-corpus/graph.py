"""Module-import graph for the mathematics map.

Depth is the shortest chain of in-repo imports from a module that imports
no other module in the same tree. Lean's Init (the axioms) is not in the
mathlib4 checkout, so it is not a node. A concept is attached only when its
declaration name is found in that tree. There are no inferred concept-to-concept
edges.
"""

from __future__ import annotations

import json
import math
import re
from collections import defaultdict, deque
from pathlib import Path

IMPORT_RE = re.compile(
    r"^(?:(?:public|private|meta|protected)\s+)*import\s+"
    r"([A-Za-z_][A-Za-z0-9_]*(?:\.[A-Za-z_][A-Za-z0-9_]*)*)"
)
DECL_RE = re.compile(
    r"^(?:(?:private|protected|public|noncomputable|nonrec|unsafe|scoped|partial|local)\s+)*"
    r"(theorem|lemma|def|abbrev|instance|axiom|inductive|structure|class)\s+"
    r"([^\s(:{\]]+)"
)
NS_RE = re.compile(r"^namespace\s+([A-Za-z0-9_.]+)\s*$")
SECTION_RE = re.compile(r"^(?:(?:public|private|protected|noncomputable)\s+)*section\b")
END_RE = re.compile(r"^end(?:\s+\S+)?\s*$")

# How the page should describe the geometry. Kept here so the JSON and the
# HTML cannot drift.
GRAPH_NOTE = (
    "Depth is the number of in-repo imports on the shortest path down to a "
    "module that imports no other module in this checkout. Those roots depend "
    "on Lean’s Init, Std, or Batteries, which are not files in mathlib4 and "
    "are not drawn. This is distance from that boundary, not the height above "
    "every dependency: a module may also import something further away. "
    "An edge is an import, or the link from a declaration to the file where "
    "its name was found. A concept whose declaration was not found is an "
    "unplaced gap, with no depth and no edges. The plain view is that shortest "
    "path, from a root to the selected file."
)


def _module_name(root: Path, path: Path) -> str:
    rel = path.relative_to(root).with_suffix("")
    return ".".join(rel.parts)


def _area(name: str) -> str:
    parts = name.split(".")
    if parts[0] == "Mathlib" and len(parts) > 1:
        return parts[1]
    return parts[0]


def _scan_file(text: str) -> tuple[list[str], list[tuple[str, str, int]]]:
    """Return imports and (kind, qualified name, 1-based line) declarations."""
    imports: list[str] = []
    decls: list[tuple[str, str, int]] = []
    depth = 0
    stack: list[tuple[str, str]] = []
    line_no = 1
    i = 0
    n = len(text)
    while i < n:
        if text[i] == "\n":
            line_no += 1
            i += 1
            continue
        if depth == 0 and text.startswith("--", i):
            while i < n and text[i] != "\n":
                i += 1
            continue
        if text.startswith("/-", i):
            depth += 1
            i += 2
            continue
        if depth and text.startswith("-/", i):
            depth -= 1
            i += 2
            continue
        if depth:
            i += 1
            continue
        # start of line only
        if i == 0 or text[i - 1] == "\n":
            eol = text.find("\n", i)
            if eol < 0:
                eol = n
            line = text[i:eol].strip()
            imp = IMPORT_RE.match(line)
            if imp:
                imports.append(imp.group(1))
            elif NS_RE.match(line):
                stack.append(("ns", NS_RE.match(line).group(1)))
            elif SECTION_RE.match(line):
                stack.append(("section", ""))
            elif END_RE.match(line):
                if stack:
                    stack.pop()
            else:
                decl = DECL_RE.match(line)
                if decl:
                    kind, raw = decl.group(1), decl.group(2)
                    if raw.startswith("«"):
                        name = raw
                    elif "." in raw:
                        name = raw
                    else:
                        prefix = [item for tag, item in stack if tag == "ns"]
                        name = ".".join(prefix + [raw]) if prefix else raw
                    decls.append((kind, name, line_no))
            i = eol
            continue
        i += 1
    return imports, decls


def _read(path: Path) -> str:
    return path.read_text(encoding="utf-8", errors="replace")


def _snippet(text: str, line: int, limit: int = 32) -> str:
    rows = text.splitlines()
    start = max(0, line - 1)
    chunk = rows[start:start + limit]
    # Drop a following declaration so the snippet is this one.
    if len(chunk) > 1:
        for k in range(1, len(chunk)):
            if DECL_RE.match(chunk[k].strip()) or chunk[k].startswith("namespace "):
                chunk = chunk[:k]
                break
    code = "\n".join(chunk).strip()
    if len(code) > 1800:
        code = code[:1800].rstrip() + "\n…"
    return code


def build(entries: list[dict], mathlib_root: Path, formal_root: Path | None) -> tuple[dict, dict]:
    roots = [("mathlib", mathlib_root)]
    if formal_root and (formal_root / "FormalConjectures").is_dir():
        roots.append(("formal", formal_root))

    modules: dict[str, dict] = {}
    index: dict[str, tuple[str, int]] = {}

    for _origin, root in roots:
        for path in sorted(root.rglob("*.lean")):
            if any(part.startswith(".") for part in path.relative_to(root).parts):
                continue
            # Skip the formal-conjectures utility and test trees; they are not
            # the statement corpus. Mathlib's own tests are not a separate tree
            # at the top of this pin.
            rel = path.relative_to(root).as_posix()
            if rel.startswith("FormalConjecturesTest/") or rel.startswith("FormalConjecturesUtil/"):
                continue
            if rel.startswith("FormalConjecturesForMathlib/"):
                continue
            name = _module_name(root, path)
            text = _read(path)
            imports, decls = _scan_file(text)
            modules[name] = {
                "name": name,
                "path": rel if _origin == "formal" else path.relative_to(mathlib_root).as_posix(),
                "origin": _origin,
                "imports": imports,
                "area": _area(name),
            }
            for _kind, decl_name, line in decls:
                index.setdefault(decl_name, (name, line))

    names = set(modules)
    internal: dict[str, list[str]] = {}
    for name, mod in modules.items():
        seen = []
        for imp in mod["imports"]:
            if imp in names and imp != name and imp not in seen:
                seen.append(imp)
        internal[name] = seen

    # Shortest path from the roots (modules with no in-repo import). First
    # visit in breadth-first order is that distance. A cycle cannot make a
    # node deeper than the first time it is reached.
    depth: dict[str, int | None] = {name: None for name in modules}
    parent: dict[str, str | None] = {}
    rev: dict[str, list[str]] = defaultdict(list)
    q: deque[str] = deque()
    for name, imps in internal.items():
        for imp in imps:
            rev[imp].append(name)
        if not imps:
            depth[name] = 0
            parent[name] = None
            q.append(name)
    while q:
        name = q.popleft()
        base = depth[name]
        assert base is not None
        for child in rev[name]:
            if depth[child] is None:
                depth[child] = base + 1
                parent[child] = name
                q.append(child)
    unresolved = [name for name, d in depth.items() if d is None]

    order = sorted(modules, key=lambda n: (depth[n] is None, depth[n] or 0, n))
    index_of = {name: i for i, name in enumerate(order)}

    # Layout. One sector per Mathlib area, stable across depths, so a branch
    # is a vertical wedge rather than a fresh scatter at every layer.
    areas = sorted({modules[n]["area"] for n in order if depth[n] is not None})
    area_i = {area: i for i, area in enumerate(areas)}
    n_areas = max(1, len(areas))
    groups: dict[tuple[int, str], list[str]] = defaultdict(list)
    for name in order:
        d = depth[name]
        if d is None:
            continue
        groups[(d, modules[name]["area"])].append(name)

    pos: dict[str, tuple[float, float, float]] = {}
    max_r = 0.0
    max_d = 0
    for name in order:
        d = depth[name]
        if d is None:
            continue
        max_d = max(max_d, d)
        area = modules[name]["area"]
        members = groups[(d, area)]
        k = members.index(name)
        m = len(members)
        span = (2 * math.pi / n_areas) * 0.82
        base = (area_i[area] + 0.5) / n_areas * 2 * math.pi
        angle = base + (k - (m - 1) / 2) * (span / max(m, 1))
        radius = 6.0 + d * 0.55 + (k % 7) * 0.22
        max_r = max(max_r, radius)
        pos[name] = (radius * math.cos(angle), d * 1.2, radius * math.sin(angle))

    # Concepts.
    by_module: dict[str, list[dict]] = defaultdict(list)
    unplaced: list[dict] = []
    snippets: dict[str, dict] = {}
    by_id = {entry["id"]: entry for entry in entries}
    for entry in entries:
        decls = list(entry.get("lean_declarations") or []) + list(entry.get("statement_declarations") or [])
        found = None
        found_name = ""
        for decl in decls:
            hit = index.get(decl)
            if hit:
                found = hit
                found_name = decl
                break
        if found:
            mod_name, line = found
            by_module[mod_name].append({
                "id": entry["id"],
                "module": mod_name,
                "decl": found_name,
                "line": line,
            })
            src_root = formal_root if modules[mod_name]["origin"] == "formal" else mathlib_root
            src_path = src_root / modules[mod_name]["path"]
            snippets[entry["id"]] = {
                "path": modules[mod_name]["path"],
                "module": mod_name,
                "line": line,
                "decl": found_name,
                "code": _snippet(_read(src_path), line),
                "origin": modules[mod_name]["origin"],
            }
        else:
            unplaced.append({"id": entry["id"]})

    concepts = []
    for mod_name, rows in by_module.items():
        d = depth[mod_name]
        mx, my, mz = pos.get(mod_name, (max_r + 8, 0.0, 0.0))
        for k, row in enumerate(rows):
            ang = k * 2.399963
            rad = 0.22 + 0.05 * (k % 6)
            entry = by_id[row["id"]]
            concepts.append({
                "id": row["id"],
                "title": entry["title"],
                "status": entry["formalization_status"],
                "kind": entry["kind"],
                "msc": (entry.get("msc") or [""])[0][:2] if entry.get("msc") else "",
                "module": index_of[mod_name],
                "placed": d is not None,
                "depth": d if d is not None else -1,
                "x": round(mx + math.cos(ang) * rad, 3),
                "y": round((my if d is not None else -1.6) + 0.12, 3),
                "z": round(mz + math.sin(ang) * rad, 3),
            })

    gap_x = round(max_r + 8, 3)
    for k, row in enumerate(unplaced):
        entry = by_id[row["id"]]
        concepts.append({
            "id": row["id"],
            "title": entry["title"],
            "status": entry["formalization_status"],
            "kind": entry["kind"],
            "msc": (entry.get("msc") or [""])[0][:2] if entry.get("msc") else "",
            "module": None,
            "placed": False,
            "depth": -1,
            "x": round(gap_x + (k % 24) * 0.42, 3),
            "y": -1.6,
            "z": round((k // 24) * 0.42, 3),
        })

    mod_rows = []
    for name in order:
        d = depth[name]
        if d is None or name not in pos:
            x, y, z = round(max_r + 8, 3), -1.6, 0.0
            placed = False
            d_out = -1
        else:
            x, y, z = pos[name]
            x, y, z = round(x, 3), round(y, 3), round(z, 3)
            placed = True
            d_out = d
        mod_rows.append({
            "name": name,
            "path": modules[name]["path"],
            "origin": modules[name]["origin"],
            "area": modules[name]["area"],
            "depth": d_out,
            "placed": placed,
            "parent": index_of[parent[name]] if parent.get(name) in index_of else None,
            "imports": [index_of[imp] for imp in internal[name] if imp in index_of],
            "x": x, "y": y, "z": z,
        })

    graph = {
        "note": GRAPH_NOTE,
        "mathlib_commit": "02a839bc624a28155c9f37ede1e7945c955633f4",
        "formal_commit": "7efc6d1bc4e8a3ade51d63269ac108058fd6f3cc",
        "max_depth": max_d,
        "areas": areas,
        "unresolved_modules": len(unresolved),
        "modules": mod_rows,
        "concepts": concepts,
        "counts": {
            "modules": len(mod_rows),
            "placed_concepts": sum(1 for c in concepts if c["placed"]),
            "unplaced_concepts": sum(1 for c in concepts if not c["placed"]),
            "snippets": len(snippets),
            "import_edges": sum(len(m["imports"]) for m in mod_rows),
        },
    }
    return graph, snippets
