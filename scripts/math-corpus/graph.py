"""Declaration graph for the mathematics map.

Layer 0 is the three kernel axioms in Lean's Init. Height is the number of
resolved declaration names from a concept to the nearest of those axioms.
The selected branch walks the concept's own Mathlib declarations first, then
the shortest extracted link from there to an axiom. Module imports are not
the picture.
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
# The three kernel axioms that are mathematical, not compiler internals.
AXIOM_NAMES = ("Quot.sound", "propext", "Classical.choice")

GRAPH_NOTE = (
    "Layer 0 is the kernel axioms named in Lean 4.37 Init: Quot.sound, "
    "propext, and Classical.choice. They come from leanprover/lean4 tag "
    "v4.37.0-rc1, the lean-toolchain of this mathlib, together with Batteries "
    "at the lake-manifest revision. sorryAx and the lc* compiler axioms are "
    "in that Init and are not the base. Height is the number of resolved "
    "declaration names between a concept and the nearest of those three. A "
    "name is kept only when the type or the first lines of the proof match "
    "exactly one indexed declaration. A short bare word is linked only when "
    "it is an Init or Batteries declaration, so Nat can reach an axiom and a "
    "local name such as add or pair is not treated as a Mathlib theorem. "
    "Tactic "
    "elaboration and lake were not "
    "run. The selected branch is that concept’s own declarations, walked at "
    "most six steps by the most specific Mathlib theorem named in each one, "
    "then the shortest extracted link from there to a kernel axiom. Init and "
    "Batteries names on that link are the bridge into the axiom, not the "
    "theorem’s subject. A concept whose names never reach an axiom stays in "
    "its subject column, above the known heights, marked dependency unknown. "
    "This is not a module-import tree, and it is not every declaration in "
    "Mathlib: the chain is computed for the selected concept."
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



_IDENT = re.compile(r"\b([A-Za-z_][A-Za-z0-9_']*(?:\.[A-Za-z_][A-Za-z0-9_']*)*)\b")
_SKIP = set("""
theorem lemma def abbrev instance axiom opaque inductive structure class
by if then else have let show from with fun match where import namespace open
variable section end noncomputable protected private public partial local meta
unsafe scoped return do at in as for rw simp exact apply refine intro cases
constructor trivial omega ring linarith norm_num positivity aesop grind
native_decide decide assumption contradiction exfalso left right use obtain
rcases rintro simpa conv calc funext ext congr rwa dsimp change rename revert
clear specialize generalize all_goals any_goals focus case on fail done skip
stop any all to of it is be or and not set get map type data this that true
false sorry
""".split())


def _decl_files(lean_root: Path, batteries_root: Path, mathlib_root: Path,
                formal_root: Path | None):
    out = []
    specs = [
        (lean_root / "src" / "Init", lean_root / "src", "init"),
        (batteries_root / "Batteries", batteries_root, "batteries"),
        (mathlib_root / "Mathlib", mathlib_root, "mathlib"),
    ]
    if formal_root and (formal_root / "FormalConjectures").is_dir():
        specs.append((formal_root / "FormalConjectures", formal_root, "formal"))
    for folder, prefix, origin in specs:
        if not folder.is_dir():
            continue
        for path in sorted(folder.rglob("*.lean")):
            out.append((path, prefix, origin))
    return out


def _area_label(entry: dict, decl_path: str, msc_names: dict) -> str:
    codes = entry.get("msc") or []
    if codes:
        top = str(codes[0])[:2]
        name = msc_names.get(top) or msc_names.get(str(codes[0]))
        if name:
            return f"{top} {name}"
    if decl_path.startswith("Mathlib/") and "/" in decl_path:
        return decl_path.split("/")[1]
    return "Area unknown"


def build(entries: list[dict], mathlib_root: Path, formal_root: Path | None,
          lean_root: Path, batteries_root: Path, msc_names: dict) -> tuple[dict, dict]:
    files = _decl_files(lean_root, batteries_root, mathlib_root, formal_root)
    records = []
    exact: dict[str, int] = {}
    file_lines: dict[str, list[str]] = {}
    for path, prefix, origin in files:
        rel = path.relative_to(prefix).as_posix()
        text = _read(path)
        lines = text.splitlines()
        file_lines[rel] = lines
        _imports, decls = _scan_file(text)
        for kind, name, line in decls:
            if kind not in ("theorem", "lemma", "def", "abbrev", "axiom",
                            "opaque", "inductive", "structure", "class"):
                continue
            if name in exact:
                continue
            exact[name] = len(records)
            records.append({
                "name": name, "kind": kind, "path": rel, "line": line,
                "origin": origin,
            })
    suffix: dict[str, list[int]] = defaultdict(list)
    for i, rec in enumerate(records):
        suffix[rec["name"].split(".")[-1]].append(i)

    def resolve(tok: str):
        # Dotted names and long snake_case names must match one declaration.
        # A bare word may name an Init or Batteries declaration (Nat,
        # Inhabited, propext). A short bare word is not matched to a Mathlib
        # declaration: `add` and `pair` occur as local names.
        if tok in _SKIP or len(tok) < 3:
            return None
        if "." in tok:
            return exact.get(tok)
        if "_" in tok and len(tok) >= 8:
            hits = suffix.get(tok) or []
            if len(hits) == 1:
                return hits[0]
            return None
        hit = exact.get(tok)
        if hit is None or records[hit]["name"] != tok:
            return None
        if records[hit]["origin"] in ("init", "batteries") or len(tok) >= 8:
            return hit
        return None

    deps: list[list[int]] = [[] for _ in records]
    for i, rec in enumerate(records):
        lines = file_lines[rec["path"]]
        start = rec["line"] - 1
        chunk = lines[start:start + 24]
        for k in range(1, len(chunk)):
            if DECL_RE.match(chunk[k].strip()):
                chunk = chunk[:k]
                break
        seen = set()
        for tok in _IDENT.findall("\n".join(chunk)):
            if tok in seen:
                continue
            seen.add(tok)
            j = resolve(tok)
            if j is not None and j != i and j not in deps[i]:
                deps[i].append(j)

    axiom_ids = [i for i, rec in enumerate(records) if rec["name"] in AXIOM_NAMES and rec["kind"] == "axiom"]
    if len(axiom_ids) != 3:
        found = [records[i]["name"] for i in axiom_ids]
        raise RuntimeError(f"expected Quot.sound, propext, Classical.choice, found {found}")

    dist: list[int | None] = [None] * len(records)
    parent = [-1] * len(records)
    q: deque[int] = deque()
    for i in axiom_ids:
        dist[i] = 0
        q.append(i)
    rev: dict[int, list[int]] = defaultdict(list)
    for i, ds in enumerate(deps):
        for j in ds:
            rev[j].append(i)
    while q:
        i = q.popleft()
        base = dist[i]
        assert base is not None
        for k in rev[i]:
            if dist[k] is None:
                dist[k] = base + 1
                parent[k] = i
                q.append(k)

    def to_axiom(i: int) -> list[int]:
        """Shortest extracted chain, axiom first, ending at ``i``."""
        out = []
        guard = 0
        while i != -1 and guard < 40:
            out.append(i)
            if records[i]["name"] in AXIOM_NAMES:
                break
            i = parent[i]
            guard += 1
        if not out or records[out[-1]]["name"] not in AXIOM_NAMES:
            return []
        out.reverse()
        return out

    def development(i: int, limit: int = 6) -> list[int]:
        """Most specific Mathlib or formal-conjectures theorem named in each
        declaration, walking down from ``i`` and not including ``i``."""
        chain = []
        seen = {i}
        cur = i
        for _ in range(limit):
            cands = [
                j for j in deps[cur]
                if j not in seen and records[j]["origin"] in ("mathlib", "formal")
            ]
            if not cands:
                break

            def score(j: int) -> tuple:
                rec = records[j]
                cur_name = records[cur]["name"]
                cur_ns = cur_name.rsplit(".", 1)[0] if "." in cur_name else ""
                same = 1 if cur_ns and rec["name"].startswith(cur_ns + ".") else 0
                theorem = rec["kind"] in ("theorem", "lemma")
                return (same, theorem, rec["name"].count("."), len(rec["name"]))

            nxt = max(cands, key=score)
            chain.append(nxt)
            seen.add(nxt)
            cur = nxt
        return chain

    def spine_of(i: int) -> list[int]:
        """Axiom first, then the bridge, then the concept's own declarations."""
        dev = development(i)
        start = dev[-1] if dev else i
        bridge = to_axiom(start) or to_axiom(i)
        if not bridge:
            return []
        if bridge[-1] != start:
            dev = []
        seq = bridge + list(reversed(dev[:-1])) if dev else bridge
        out = []
        seen = set()
        for n in seq:
            if n == i or n in seen:
                continue
            seen.add(n)
            out.append(n)
        out.append(i)
        return out

    def brief(i: int, *, with_place: bool) -> dict:
        rec = records[i]
        axiom = rec["name"] in AXIOM_NAMES
        if axiom:
            tier = "axiom"
        elif rec["origin"] in ("init", "batteries"):
            tier = "init"
        else:
            tier = "subject"
        row = {
            "name": rec["name"],
            "kind": rec["kind"],
            "axiom": axiom,
            "tier": tier,
            "origin": rec["origin"],
            "depth": dist[i] if dist[i] is not None else -1,
        }
        if with_place:
            row["path"] = rec["path"]
            row["line"] = rec["line"]
        return row

    # Corpus concepts attach to a declaration when the name was found.
    by_name_to_entries: dict[str, list[str]] = defaultdict(list)
    attached: dict[str, int] = {}
    snippets: dict[str, dict] = {}
    for entry in entries:
        names = list(entry.get("lean_declarations") or []) + list(entry.get("statement_declarations") or [])
        found = None
        for name in names:
            if name in exact:
                found = exact[name]
                break
        if found is None:
            continue
        attached[entry["id"]] = found
        rec = records[found]
        by_name_to_entries[rec["name"]].append(entry["id"])
        lines = file_lines[rec["path"]]
        snippets[entry["id"]] = {
            "path": rec["path"],
            "line": rec["line"],
            "decl": rec["name"],
            "origin": rec["origin"],
            "code": _snippet("\n".join(file_lines[rec["path"]]) + "\n", rec["line"]),
        }

    # used-by among corpus concepts: an entry uses another when its decl depends on that decl
    rev_decl: dict[int, list[int]] = defaultdict(list)
    for src, ds in enumerate(deps):
        for j in ds:
            if len(rev_decl[j]) < 24:
                rev_decl[j].append(src)
    used_by: dict[str, list[str]] = defaultdict(list)
    for eid, di in attached.items():
        for j in deps[di]:
            for other in by_name_to_entries.get(records[j]["name"], []):
                if other != eid:
                    used_by[other].append(eid)

    def _area_key(name: str) -> tuple:
        if name == "Area unknown":
            return (2, 0, name)
        if len(name) >= 2 and name[:2].isdigit():
            return (0, int(name[:2]), name)
        return (1, 0, name)

    areas = sorted({
        _area_label(e, records[attached[e["id"]]]["path"] if e["id"] in attached else "", msc_names)
        for e in entries
    }, key=_area_key)
    area_i = {name: n for n, name in enumerate(areas)}
    col_w = 3.4

    concepts = []
    known_max: dict[str, int] = defaultdict(lambda: 0)
    pending_unknown = []
    for entry in entries:
        area = _area_label(entry, records[attached[entry["id"]]]["path"] if entry["id"] in attached else "", msc_names)
        di = attached.get(entry["id"])
        depth = dist[di] if di is not None else None
        spine = [brief(i, with_place=False) for i in spine_of(di)] if di is not None and depth is not None else []
        if spine and not spine[0]["axiom"]:
            spine = []
            depth = None
        depends = [brief(j, with_place=True) for j in (deps[di][:16] if di is not None else [])]
        users = []
        for other in used_by.get(entry["id"], [])[:12]:
            users.append({"id": other})
        if di is not None:
            for src in rev_decl.get(di, [])[:8]:
                users.append(brief(src, with_place=True))
        row = {
            "id": entry["id"],
            "title": entry["title"],
            "status": entry["formalization_status"],
            "kind": entry["kind"],
            "area": area,
            "msc": (str(entry["msc"][0])[:2] if entry.get("msc") else ""),
            "depth": depth if depth is not None else -1,
            "unknown": depth is None,
            "dependsOn": depends,
            "usedBy": users[:12],
            "spine": spine,
        }
        if depth is None:
            pending_unknown.append((area, row))
        else:
            known_max[area] = max(known_max[area], depth)
            concepts.append(row)

    max_depth = max(known_max.values(), default=0)
    for area, row in pending_unknown:
        row["depth"] = -1
        concepts.append(row)

    # positions
    buckets: dict[tuple[str, int], int] = defaultdict(int)
    for row in concepts:
        key = (row["area"], row["depth"])
        k = buckets[key]
        buckets[key] = k + 1
        col = area_i[row["area"]]
        angle = k * 2.399963
        rad = 0.15 + 0.08 * (k % 5)
        if row["unknown"]:
            # Stay in the subject column, in a short band above the depths
            # that reach an axiom. The band is labeled dependency unknown.
            y = (known_max[row["area"]] + 2) * 1.15 + (k % 6) * 0.42
            rad = 0.25 + 0.16 * ((k // 6) % 4)
            angle = (k // 6) * 2.399963
        else:
            y = row["depth"] * 1.15
        row["x"] = round(col * col_w + math.cos(angle) * rad, 3)
        row["y"] = round(y, 3)
        row["z"] = round(math.sin(angle) * rad, 3)
        row["column"] = col

    span = max(1, len(areas) - 1) * col_w
    axioms = []
    for n, i in enumerate(sorted(axiom_ids, key=lambda i: records[i]["name"])):
        rec = records[i]
        axioms.append({
            "name": rec["name"],
            "kind": "axiom",
            "path": rec["path"],
            "line": rec["line"],
            "x": round(span * (n + 1) / (len(axiom_ids) + 1), 3),
            "y": 0,
            "z": -1.2,
            "code": _snippet("\n".join(file_lines[rec["path"]]) + "\n", rec["line"], limit=12),
        })

    graph = {
        "note": GRAPH_NOTE,
        "mathlib_commit": "02a839bc624a28155c9f37ede1e7945c955633f4",
        "formal_commit": "7efc6d1bc4e8a3ade51d63269ac108058fd6f3cc",
        "lean_tag": "v4.37.0-rc1",
        "lean_commit": "0b77e12952ad39077d80d8bd6b66d601f225c321",
        "batteries_commit": "5bbf09efdc4bc21d831d1a9764c702af15aa564b",
        "max_depth": max_depth,
        "areas": [
            {
                "name": name,
                "x": round(i * col_w, 3),
                "count": sum(1 for row in concepts if row["area"] == name),
                "major": sum(1 for row in concepts if row["area"] == name) >= 80,
            }
            for i, name in enumerate(areas)
        ],
        "axioms": axioms,
        "concepts": concepts,
        "counts": {
            "declarations_indexed": len(records),
            "declarations_reaching_an_axiom": sum(d is not None for d in dist),
            "axioms": len(axioms),
            "concepts": len(concepts),
            "with_axiom_path": sum(1 for c in concepts if c["spine"]),
            "dependency_unknown": sum(1 for c in concepts if c["unknown"]),
            "areas": len(areas),
        },
    }
    return graph, snippets
