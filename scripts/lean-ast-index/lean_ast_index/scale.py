"""Full-scale selection, source-header scan, and compact signature index.

The elaborated Mathlib JSONL stays outside git. This module turns it into
the compact records the Corpus Hub pack commits, and decides which Reservoir
repositories are eligible to extract.
"""

from __future__ import annotations

import json
import re
from pathlib import Path

from .msc_map import map_module
from .signatures import annotate

# SPDX identifiers we will extract. GPL-family licences are excluded.
OPEN_LICENSES = frozenset(
    {
        "Apache-2.0",
        "MIT",
        "BSD-2-Clause",
        "BSD-3-Clause",
        "0BSD",
        "ISC",
        "Unlicense",
        "Zlib",
        "BSL-1.0",
        "CC0-1.0",
    }
)

# Package `name` values (lowercase). mathlib4 on Reservoir is the package
# named `mathlib`. The others are the projects the operator asked to skip
# or cross-reference rather than re-extract.
SKIP_NAMES = frozenset(
    {
        "mathlib",
        "flt",
        "primenumbertheoremand",
        "pfr",
        "carleson",
    }
)

_DECL = re.compile(
    r"^(?:@\[[^\]]*\]\s*)*"
    r"(?:(?:private|protected|noncomputable|unsafe|partial|public)\s+)*"
    r"(?P<kind>theorem|lemma|def|abbrev|class|structure|inductive|instance|axiom|opaque)\s+"
    r"(?P<name>[A-Za-z_][\w'.]*)"
)
_NS = re.compile(r"^namespace\s+([A-Za-z_][\w'.]*)")
_END = re.compile(r"^end(?:\s+([A-Za-z_][\w'.]*))?\s*$")
_ATTR = re.compile(r"@\[([^\]]*)\]")
_SECTION = re.compile(r"^(?:noncomputable\s+|mutual\s+)?section\b")


def is_open_license(licence: str) -> bool:
    return licence in OPEN_LICENSES


def skip_reason(row: dict) -> str | None:
    name = (row.get("name") or "").lower()
    if name in SKIP_NAMES:
        if name == "mathlib":
            return "cross-reference: mathlib4 is the mathlib olean extract"
        return f"cross-reference: skipped by name ({row.get('name')})"
    return None


def select_reservoir(rows: list[dict]) -> tuple[list[dict], list[dict]]:
    """Split math-related rows into (eligible, skipped).

    ``skipped`` records carry ``reason``. Non-math rows are ignored.
    """
    eligible = []
    skipped = []
    for row in rows:
        if row.get("math_related") not in (True, "flag=yes"):
            continue
        reason = skip_reason(row)
        if reason:
            skipped.append({**row, "reason": reason})
            continue
        licence = row.get("package_license") or ""
        if not is_open_license(licence):
            skipped.append({**row, "reason": f"licence not in the open set ({licence or 'empty'})"})
            continue
        if not (row.get("git_url") or row.get("repo_url")):
            skipped.append({**row, "reason": "no git url"})
            continue
        eligible.append(row)
    eligible.sort(key=lambda rec: rec["id"])
    skipped.sort(key=lambda rec: rec["id"])
    return eligible, skipped


def _attr_names(text: str) -> list[str]:
    names = []
    for block in _ATTR.findall(text):
        for part in block.split(","):
            token = part.strip().split()
            if token and re.fullmatch(r"[A-Za-z_][\w]*", token[0]):
                names.append(token[0])
    return names


def scan_lean_source(text: str, relpath: str) -> list[dict]:
    """Declaration headers from Lean source, without elaboration.

    Namespace stacking follows `namespace` / `end` / `section` lines.
    Attributes are the `@[...]` blocks on the declaration line and the
    immediately preceding non-empty lines. This is not a kernel signature.
    """
    lines = text.splitlines()
    stack: list[tuple[str, str]] = []
    pending_attr: list[str] = []
    out = []
    i = 0
    while i < len(lines):
        raw = lines[i]
        stripped = raw.strip()
        if not stripped or stripped.startswith("--"):
            i += 1
            continue
        if _SECTION.match(stripped):
            stack.append(("section", ""))
            pending_attr = []
            i += 1
            continue
        ns = _NS.match(stripped)
        if ns:
            stack.append(("namespace", ns.group(1)))
            pending_attr = []
            i += 1
            continue
        end = _END.match(stripped)
        if end:
            if stack:
                stack.pop()
            pending_attr = []
            i += 1
            continue
        attrs = _attr_names(stripped)
        # An attribute-only line applies to the next declaration.
        if stripped.startswith("@[") and _DECL.search(stripped) is None:
            pending_attr.extend(attrs)
            i += 1
            continue
        decl = _DECL.search(stripped)
        if decl:
            prefix = ".".join(name for kind, name in stack if kind == "namespace")
            ident = decl.group("name")
            full = f"{prefix}.{ident}" if prefix else ident
            out.append(
                {
                    "name": full,
                    "decl_kind": "def" if decl.group("kind") == "def" else decl.group("kind"),
                    "attrs": pending_attr + attrs,
                    "syntax_matched": True,
                    "span_start_line": i + 1,
                    "source_path": relpath,
                    "extract_mode": "source-ast",
                    "conclusion_head": None,
                    "type_skeleton": "",
                    "typeclasses": [],
                    "binder_signatures": [],
                    "type_constants": [],
                    "value_constants": [],
                    "axioms": [],
                    "uses_sorry": None,
                }
            )
            pending_attr = []
            i += 1
            continue
        pending_attr = []
        i += 1
    # uses_sorry: only if the declaration line's following proof contains sorry
    # before the next declaration. Recomputed simply: leave None (unknown)
    # rather than guessing from the whole file. The field above set None.
    return out


def scan_lean_file(path: Path, root: Path) -> list[dict]:
    text = path.read_text(encoding="utf-8", errors="replace")
    rel = str(path.relative_to(root))
    module = rel[: -len(".lean")].replace("/", ".") if rel.endswith(".lean") else rel
    rows = scan_lean_source(text, rel)
    for row in rows:
        row["module"] = module
    return rows


def compact_decl(raw: dict, package: str) -> dict:
    """Signature fields only. Full skeletons stay in the artifact JSONL."""
    rec = annotate(
        {
            "conclusion_head": raw.get("conclusion_head") or "",
            "type_skeleton": raw.get("type_skeleton") or "",
            "typeclasses": list(raw.get("typeclasses") or []),
            "binder_signatures": list(raw.get("binder_signatures") or []),
            "type_constants": list(raw.get("type_constants") or []),
        }
    )
    module = raw.get("module") or ""
    msc, prefix = map_module(module)
    name = raw.get("name") or ""
    attrs = list(raw.get("attrs") or [])
    head = raw.get("conclusion_head") or ""
    tcs = " ".join(rec["typeclasses"])
    body = "\n".join(
        [
            name,
            f"module {module}",
            f"package {package}",
            f"msc {msc or 'unmapped'}",
            f"kind {raw.get('decl_kind') or ''}",
            f"head {head}",
            f"typeclasses {tcs}",
            f"attrs {' '.join(attrs)}",
            f"signature {rec['signature_key']}",
            f"mode {raw.get('extract_mode') or 'olean'}",
        ]
    )
    sorry = raw.get("uses_sorry")
    return {
        "id": f"lean:{package}:{module}:{name}",
        "name": name,
        "module": module,
        "package": package,
        "msc": msc or "",
        "msc_prefix": prefix or "",
        "decl_kind": raw.get("decl_kind") or "",
        "conclusion_head": head,
        "typeclasses": rec["typeclasses"],
        "attrs": attrs,
        "uses_sorry": "flag=yes" if sorry is True else "flag=no" if sorry is False else "",
        "extract_mode": raw.get("extract_mode") or "olean",
        "signature_key": rec["signature_key"],
        "const_set_fp": rec["const_set_fp"],
        "const_pair_fp": rec["const_pair_fp"],
        "const_pair_truncated": "flag=yes" if rec["const_pair_truncated"] else "flag=no",
        "body": body,
        "defs": [item for item in (name, head, *rec["typeclasses"]) if item],
    }


def iter_jsonl_tree(root: Path):
    for path in sorted(root.rglob("*.jsonl")):
        with path.open(encoding="utf-8") as handle:
            for line in handle:
                line = line.strip()
                if line:
                    yield json.loads(line)


def write_compact_shards(records: list[dict], dest: Path, package_field: str = "package") -> dict:
    """One JSON array per MSC branch and package, files kept under 20k records."""
    if dest.exists():
        import shutil

        shutil.rmtree(dest)
    groups: dict[tuple[str, str], list[dict]] = {}
    for rec in records:
        groups.setdefault((rec.get("msc") or "unmapped", rec.get(package_field) or "pkg"), []).append(rec)
    files = 0
    for (msc, package), items in sorted(groups.items()):
        safe_pkg = re.sub(r"[^A-Za-z0-9._-]+", "-", package)[:40] or "pkg"
        for part in range(0, len(items), 2000):
            chunk = items[part : part + 2000]
            path = dest / msc / f"{safe_pkg}-{part // 2000:03d}.json"
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_text(json.dumps(chunk, ensure_ascii=False) + "\n", encoding="utf-8")
            files += 1
    return {"files": files, "records": len(records)}
