"""Compact catalog rows from the Reservoir manifest.

Source: https://reservoir.lean-lang.org/index/manifest.json
which bundles https://github.com/leanprover/reservoir-index.

The MSC tag is assigned only by the explicit keyword table below, and only
when every matching keyword agrees. A disagreement is recorded and the tag
is left empty. Package names are not mapped to MSC codes.
"""

from __future__ import annotations

import hashlib
import json
from pathlib import Path

# Exact keyword (lowercased) → MSC two-digit code.
# Bare "algebra" is intentionally absent: it covers several branches.
KEYWORD_MSC: dict[str, str] = {
    "additive-combinatorics": "05",
    "algebraic-geometry": "14",
    "combinatorics": "05",
    "convex-geometry": "52",
    "cryptography": "94",
    "extremal-combinatorics": "05",
    "graph-theory": "05",
    "measure-theory": "28",
    "number-theory": "11",
    "probability": "60",
    "type-theory": "03",
}

MATH_KEYWORDS = frozenset({"math", "mathematics", "mathlib", "formalization"})


def sha256_file(path: Path) -> str:
    digest = hashlib.sha256()
    with path.open("rb") as handle:
        for chunk in iter(lambda: handle.read(1 << 20), b""):
            digest.update(chunk)
    return digest.hexdigest()


def pick_version(versions: list[dict]) -> dict | None:
    """Version with the greatest ``date``. Equal dates keep the earlier entry."""
    best: dict | None = None
    best_key: tuple | None = None
    for index, version in enumerate(versions or []):
        key = (version.get("date") or "", -index)
        if best_key is None or key > best_key:
            best = version
            best_key = key
    return best


def dep_label(dep: dict) -> str:
    name = dep.get("name") or ""
    scope = dep.get("scope") or ""
    base = f"{scope}/{name}" if scope else name
    version = dep.get("version") or ""
    if version:
        return f"{base}@{version}"
    return base


def msc_from_keywords(keywords: list[str]) -> tuple[str | None, str | None, list[str]]:
    """Return ``(code, rule, conflicts)``.

    ``rule`` names the keyword that decided the code. ``conflicts`` is the
    sorted list of disagreeing codes when more than one code matched.
    """
    codes: dict[str, str] = {}
    for keyword in keywords:
        code = KEYWORD_MSC.get(keyword.lower())
        if code:
            codes.setdefault(code, keyword.lower())
    if not codes:
        return None, None, []
    if len(codes) > 1:
        return None, None, sorted(codes)
    code, keyword = next(iter(codes.items()))
    return code, f"keyword:{keyword}", []


def math_related(package: dict) -> bool:
    name = (package.get("name") or "").lower()
    if name == "mathlib":
        return True
    keywords = {str(item).lower() for item in (package.get("keywords") or [])}
    if keywords & MATH_KEYWORDS:
        return True
    description = (package.get("description") or "").lower()
    return "mathlib" in description


def catalog_row(package: dict, bundled_at: str) -> dict:
    version = pick_version(package.get("versions") or [])
    keywords = [str(item) for item in (package.get("keywords") or [])]
    code, rule, conflicts = msc_from_keywords(keywords)
    sources = package.get("sources") or []
    source = sources[0] if sources else {}
    deps: list[str] = []
    transitive = 0
    toolchain = None
    revision = None
    version_name = None
    version_license = None
    if version:
        toolchain = version.get("toolchain") or None
        revision = version.get("revision") or None
        version_name = version.get("version") or None
        version_license = version.get("license") or None
        for dep in version.get("dependencies") or []:
            if dep.get("transitive") is True:
                transitive += 1
                continue
            label = dep_label(dep)
            if label:
                deps.append(label)
    owner = package.get("owner") or ""
    name = package.get("name") or ""
    return {
        "id": f"reservoir:{owner}/{name}",
        "name": name,
        "owner": owner,
        "full_name": package.get("fullName") or "",
        "repo_url": source.get("repoUrl") or "",
        "git_url": source.get("gitUrl") or "",
        "default_branch": source.get("defaultBranch") or "",
        "homepage": package.get("homepage") or "",
        "description": package.get("description") or "",
        "package_license": package.get("license") or "",
        "version_license": version_license or "",
        # Stars and timestamps stay in `body`. A JSON number or ISO-8601
        # field is mapped as numeric/date, and `xerj code` then rejects a
        # text query against that field (HTTP 400).
        "stars_text": "" if package.get("stars") is None else f"stars={package.get('stars')}",
        "created_at_text": "created=" + (package.get("createdAt") or ""),
        "updated_at_text": "updated=" + (package.get("updatedAt") or ""),
        "keywords": keywords,
        "version": version_name or "",
        "toolchain": toolchain or "",
        "revision": revision or "",
        "dependencies": deps,
        "transitive_dependency_count_text": f"n={transitive}",
        "math_related": math_related(package),
        "msc_tag": code or "",
        "msc_tag_rule": rule or "",
        "msc_tag_conflict": conflicts,
        "index_bundled_at": f"bundled={bundled_at}",
    }


def load_manifest(path: Path) -> tuple[list[dict], dict]:
    raw = path.read_bytes()
    manifest = json.loads(raw)
    packages = manifest.get("packages") or []
    bundled_at = manifest.get("bundledAt") or ""
    rows = [catalog_row(package, bundled_at) for package in packages]
    rows.sort(key=lambda row: row["id"])
    ids = [row["id"] for row in rows]
    if len(ids) != len(set(ids)):
        raise SystemExit(f"{path}: duplicate package id")
    tagged = sum(1 for row in rows if row["msc_tag"])
    conflicts = sum(1 for row in rows if row["msc_tag_conflict"])
    math_n = sum(1 for row in rows if row["math_related"])
    provenance = {
        "source_url": "https://reservoir.lean-lang.org/index/manifest.json",
        "index_repo": "https://github.com/leanprover/reservoir-index",
        "licence": "Apache-2.0",
        "sha256": hashlib.sha256(raw).hexdigest(),
        "bytes": len(raw),
        "bundled_at": bundled_at,
        "packages": len(rows),
        "toolchains": len(manifest.get("toolchains") or []),
        "package_aliases": len(manifest.get("packageAliases") or {}),
        "msc_tagged": tagged,
        "msc_conflicts": conflicts,
        "math_related": math_n,
    }
    return rows, provenance
