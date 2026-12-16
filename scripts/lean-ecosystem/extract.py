#!/usr/bin/env python3
"""Extract Lean declarations and emit a sharded lean-ecosystem corpus pack.

One JSONL file per Lean module (project + module path). ``xerj corpus add``
then materializes one ``records.jsonl`` per source slug, so ``xerj code``'s
two-hits-per-file cap is per module rather than per project.

A project is entirely ``extraction_method: "olean"`` when ``<clone>/decls-olean.jsonl``
exists (produced by DumpDecls.lean after ``lake exe cache get`` and
``lake build <lib>:elabArts``), and entirely ``"source"`` otherwise.
"""

from __future__ import annotations

import argparse
import hashlib
import json
import subprocess
import time
from collections import Counter, defaultdict
from pathlib import Path

from blueprint import collect_blueprint, count_commands, index_nodes
from lean_source import module_name_from_path, parse_lean

ROOT = Path(__file__).resolve().parent
REPO = ROOT.parents[1]
SKIP_DIRS = {
    ".git",
    ".lake",
    "blueprint",
    "blueprint-verso",
    "website",
    "docs",
    "scripts",
    "home_page",
    "paper",
}

PROOF_KINDS = {"theorem", "lemma"}


def git_head(path: Path) -> str:
    out = subprocess.check_output(["git", "-C", str(path), "rev-parse", "HEAD"], text=True)
    return out.strip()


def read_toolchain(path: Path) -> str:
    return (path / "lean-toolchain").read_text(encoding="utf-8").strip()


def read_license(path: Path) -> str:
    text = (path / "LICENSE").read_text(encoding="utf-8", errors="replace")
    if "Apache License" in text and "Version 2.0" in text:
        return "Apache-2.0"
    raise SystemExit(f"{path}/LICENSE is not Apache-2.0")


def iter_lean_files(clone: Path, include: list[str]) -> list[Path]:
    files = []
    for p in clone.rglob("*.lean"):
        if p.name == "DumpDecls.lean":
            continue
        if any(part in SKIP_DIRS for part in p.relative_to(clone).parts):
            continue
        rel = p.relative_to(clone).as_posix()
        if include and not any(rel == d or rel.startswith(d + "/") for d in include):
            continue
        files.append(p)
    files.sort()
    return files


def count_all_lean(clone: Path) -> int:
    n = 0
    for p in clone.rglob("*.lean"):
        if any(part in {".git", ".lake"} for part in p.parts):
            continue
        n += 1
    return n


# Constants the kernel emits beside a declaration. Not separate user-facing decls.
_GENERATED_SUFFIXES = {
    "casesOn",
    "recOn",
    "noConfusion",
    "noConfusionType",
    "injEq",
    "sizeOf_spec",
    "brecOn",
    "binductionOn",
    "below",
    "ndrec",
    "ndrecOn",
    "congr_simp",
}


def _generated_name(name: str) -> bool:
    return name.rsplit(".", 1)[-1] in _GENERATED_SUFFIXES


def load_olean(path: Path, include: list[str]) -> list[dict]:
    rows = []
    for line in path.read_text(encoding="utf-8").splitlines():
        if not line.strip():
            continue
        obj = json.loads(line)
        if obj.get("extraction_method") != "olean":
            raise SystemExit(f"{path} contains a non-olean record")
        if _generated_name(obj.get("name") or "") or int(obj.get("line") or 0) == 0:
            continue
        rel = obj.get("file_path") or ""
        if include and not any(rel == d or rel.startswith(d + "/") for d in include):
            continue
        rows.append(obj)
    methods = {r["extraction_method"] for r in rows}
    if methods != {"olean"}:
        raise SystemExit(f"{path} mixed extraction methods: {methods}")
    return rows


def source_rows(clone: Path, include: list[str]) -> tuple[list[dict], int]:
    rows = []
    files = iter_lean_files(clone, include)
    for path in files:
        rel = path.relative_to(clone).as_posix()
        text = path.read_text(encoding="utf-8", errors="replace")
        module = module_name_from_path(rel)
        for decl in parse_lean(text, file_path=rel, module=module):
            rows.append(decl.as_dict())
    return rows, len(files)


def attach_blueprint(rows: list[dict], index: dict[str, dict]) -> int:
    linked = 0
    by_name: dict[str, list[dict]] = defaultdict(list)
    for row in rows:
        by_name[row["name"]].append(row)
    short_map: dict[str, list[dict]] = defaultdict(list)
    for row in rows:
        short_map[row["name"].rsplit(".", 1)[-1]].append(row)

    def apply(row: dict, slot: dict) -> None:
        uses = list(slot["uses"])
        text = " ".join(slot["text"])[:1200]
        row["blueprint_leanok"] = bool(slot["leanok"])
        row["blueprint_uses"] = uses
        row["blueprint_text"] = text
        row["blueprint_sources"] = slot["sources"][:8]

    claimed: set[int] = set()
    for name, slot in index.items():
        hits = by_name.get(name) or []
        if not hits and len(short_map.get(name, [])) == 1:
            hits = short_map[name]
        for row in hits:
            apply(row, slot)
            claimed.add(id(row))
    for row in rows:
        if "blueprint_leanok" not in row:
            row["blueprint_leanok"] = False
            row["blueprint_uses"] = []
            row["blueprint_text"] = ""
            row["blueprint_sources"] = []
        if id(row) in claimed and row["kind"] in PROOF_KINDS:
            linked += 1
    return linked


def proof_status(row: dict) -> str:
    if row["has_sorry"]:
        return "sorry"
    if row["kind"] in PROOF_KINDS:
        return "proved"
    return "defined"


def shard_records(project: dict, rows: list[dict]) -> dict[str, list[dict]]:
    grouped: dict[str, list[dict]] = defaultdict(list)
    for row in rows:
        rel = row["file_path"] or "_unknown.lean"
        decl_id = f"{project['id']}:{row['name']}:{rel}:{row['line']}"
        status = proof_status(row)
        title = f"{row['kind']} {row['name']}"
        grouped[rel].append(
            {
                "decl_id": decl_id,
                "name": row["name"],
                "kind": row["kind"],
                "module": row.get("module") or module_name_from_path(rel),
                "file_path": rel,
                "line": int(row["line"]),
                "docstring": row.get("docstring") or "",
                "signature": row.get("signature") or "",
                "has_sorry": bool(row["has_sorry"]),
                "extraction_method": row["extraction_method"],
                "project": project["id"],
                "project_title": project["title"],
                "commit": project["commit"],
                "lean_toolchain": project["lean_toolchain"],
                "proof_status": status,
                "blueprint_leanok": bool(row.get("blueprint_leanok")),
                "blueprint_uses": row.get("blueprint_uses") or [],
                "blueprint_text": row.get("blueprint_text") or "",
                "title": title,
                "decl_name": row["name"],
                "name_syms": [row["name"]],
            }
        )
    return grouped


def slug_for(project_id: str, rel: str) -> str:
    digest = hashlib.sha1(f"{project_id}/{rel}".encode()).hexdigest()[:12]
    slug = f"{project_id}-{digest}"
    if len(slug) > 64 or not slug[0].isalnum():
        slug = "m-" + digest
    return slug


def write_shards(pack: Path, project: dict, grouped: dict[str, list[dict]]) -> list[dict]:
    sources = []
    base = pack / "shards" / project["id"]
    if base.exists():
        for child in base.rglob("*"):
            if child.is_file():
                child.unlink()
    for rel, records in sorted(grouped.items()):
        rel_path = Path(rel)
        # one file per module; keep the .lean suffix out of the jsonl name
        out = base / Path(str(rel_path).replace(".lean", ".jsonl"))
        out.parent.mkdir(parents=True, exist_ok=True)
        with out.open("w", encoding="utf-8") as fh:
            for rec in records:
                fh.write(json.dumps(rec, ensure_ascii=False, sort_keys=True) + "\n")
        sources.append(
            {
                "slug": slug_for(project["id"], rel),
                "path": out.relative_to(pack).as_posix(),
                "glob": out.name,
                "dir": out.parent.relative_to(pack).as_posix(),
                "license": project["license"],
                "records": len(records),
            }
        )
    return sources


def write_recipe(pack: Path, description: str, sources: list[dict]) -> None:
    lines = [
        "# lean-ecosystem — declarations from major Lean 4 formalization projects",
        "# beyond core Mathlib, plus Mathlib's Archive/ and Counterexamples/.",
        "#",
        "# Each [[sources]] entry is ONE module JSONL. corpus add materializes",
        "# one records.jsonl per slug, so xerj code's per-file cap (2) does not",
        "# collapse a whole project into two hits.",
        "#",
        "# Licences: every upstream repository pinned in scripts/lean-ecosystem/pins.json",
        "# ships an Apache-2.0 LICENSE. The pack redistributes declaration records",
        "# (names, signatures, docstrings, blueprint tags), not the .olean caches.",
        "",
        "[recipe]",
        "format = 1",
        'name = "lean-ecosystem"',
        f'description = {json.dumps(description)}',
        "",
    ]
    for src in sources:
        lines += [
            "[[sources]]",
            f'slug = "{src["slug"]}"',
            'kind = "dir"',
            f'path = "{src["dir"]}"',
            f'glob = "{src["glob"]}"',
            'format = "flat"',
            f'licence = "{src["license"]}"',
            "",
        ]
    lines += [
        "[envelope]",
        'id_from = ["decl_id"]',
        'title_from = ["title", "decl_name"]',
        "body_join = [",
        '  "project_title",',
        '  "docstring",',
        '  "blueprint_text",',
        '  "signature",',
        '  "decl_name",',
        '  "kind",',
        '  "proof_status",',
        '  "file_path",',
        "]",
        'defs_from = ["name_syms"]',
        "",
        "[identity]",
        'edges = [{ field = "decl_id" }]',
        "",
        "[merge]",
        "precedence = []",
        "",
        "[[derived]]",
        'name = "sorry_mentions"',
        'op = "regex_extract"',
        'from = ["proof_status", "docstring", "signature"]',
        "pattern = '\\bsorry\\b'",
        "unique = true",
        "",
        "[emit]",
        "shards = 32",
        "",
    ]
    (pack / "recipe.toml").write_text("\n".join(lines), encoding="utf-8")


def summarize_project(project: dict, rows: list[dict], lean_files_indexed: int, lean_files_checkout: int, nodes: int) -> dict:
    kinds = Counter(r["kind"] for r in rows)
    methods = sorted({r["extraction_method"] for r in rows})
    proved = sum(1 for r in rows if r["kind"] in PROOF_KINDS and not r["has_sorry"])
    sorry = sum(1 for r in rows if r["kind"] in PROOF_KINDS and r["has_sorry"])
    sorry_any = sum(1 for r in rows if r["has_sorry"])
    linked = sum(1 for r in rows if r["kind"] in PROOF_KINDS and r.get("blueprint_text"))
    return {
        "id": project["id"],
        "title": project["title"],
        "github": project["github"],
        "url": project["url"],
        "commit": project["commit"],
        "lean_toolchain": project["lean_toolchain"],
        "license": project["license"],
        "include": project["include"],
        "lean_files_checkout": lean_files_checkout,
        "lean_files_indexed": lean_files_indexed,
        "extraction_method": methods[0] if len(methods) == 1 else methods,
        "declarations": len(rows),
        "by_kind": dict(kinds),
        "theorems_and_lemmas": proved + sorry,
        "proved": proved,
        "sorry": sorry,
        "sorry_any_kind": sorry_any,
        "blueprint_nodes": nodes,
        "blueprint_linked_theorems": linked,
    }


def main() -> None:
    ap = argparse.ArgumentParser()
    ap.add_argument("--src", type=Path, default=Path("/tmp/lean-src"))
    ap.add_argument("--pack", type=Path, default=REPO / "tools/packs/lean-ecosystem")
    ap.add_argument("--pins", type=Path, default=ROOT / "pins.json")
    args = ap.parse_args()
    t0 = time.perf_counter()
    pins = json.loads(args.pins.read_text(encoding="utf-8"))
    pack: Path = args.pack
    (pack / "shards").mkdir(parents=True, exist_ok=True)
    all_sources: list[dict] = []
    summaries = []
    for project in pins["projects"]:
        clone = args.src / project["clone"]
        if not clone.is_dir():
            raise SystemExit(f"missing clone {clone}")
        head = git_head(clone)
        if head != project["commit"]:
            raise SystemExit(f"{project['id']} HEAD {head} != pin {project['commit']}")
        toolchain = read_toolchain(clone)
        if toolchain != project["lean_toolchain"]:
            raise SystemExit(f"{project['id']} toolchain {toolchain} != pin {project['lean_toolchain']}")
        license_id = read_license(clone)
        if license_id != project["license"]:
            raise SystemExit(f"{project['id']} license {license_id} != pin {project['license']}")
        include = project.get("include") or []
        scope_files = iter_lean_files(clone, include)
        olean_path = clone / "decls-olean.jsonl"
        if olean_path.is_file():
            rows = load_olean(olean_path, include)
            method_note = "olean"
        else:
            rows, _ = source_rows(clone, include)
            method_note = "source"
        nodes = collect_blueprint(clone)
        # Mathlib subsets share one checkout. Only count blueprint nodes once,
        # and only attach names that resolve inside this subset.
        index = index_nodes(nodes)
        linked = attach_blueprint(rows, index)
        grouped = shard_records(project, rows)
        all_sources.extend(write_shards(pack, project, grouped))
        checkout_files = count_all_lean(clone) if not include else len(iter_lean_files(clone, include))
        summary = summarize_project(project, rows, len(grouped), len(scope_files), len(nodes))
        summary["blueprint_linked_theorems"] = linked
        summary["blueprint_commands"] = count_commands(clone) if not include else {
            "lean": 0,
            "leanok": 0,
            "uses": 0,
        }
        summary["extraction_method"] = method_note if len({r["extraction_method"] for r in rows}) == 1 else summary["extraction_method"]
        summaries.append(summary)
        print(
            f"{project['id']}: method={summary['extraction_method']} decls={summary['declarations']} "
            f"proved={summary['proved']} sorry={summary['sorry']} "
            f"blueprint_nodes={summary['blueprint_nodes']} linked={linked} shards={len(grouped)}"
        )
    desc = (
        "Declarations from FLT, Prime Number Theorem+, PFR, Carleson, "
        "and Mathlib Archive and Counterexamples"
    )
    write_recipe(pack, desc, all_sources)
    catalog = {
        "projects": summaries,
        "shard_files": len(all_sources),
        "records": sum(s["records"] for s in all_sources),
        "extract_seconds": round(time.perf_counter() - t0, 3),
    }
    (pack / "catalog.json").write_text(json.dumps(catalog, indent=2, sort_keys=True) + "\n", encoding="utf-8")
    print(f"shards={catalog['shard_files']} records={catalog['records']} seconds={catalog['extract_seconds']}")


if __name__ == "__main__":
    main()
