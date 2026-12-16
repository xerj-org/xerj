"""Write the Corpus Hub pack inputs for ``xerj corpus build``.

Index-time files are one ``records.jsonl`` per source slug (``corpus add``
recombines hash shards of a single source). Structural declarations are
therefore grouped into sources of at most two records, keyed by MSC branch
and module, so ``xerj code``'s two-hits-per-file cap does not hide a third
declaration from the same module. MSC sub-branches share the source of
their two-digit branch. Reservoir packages are split into 16 hash buckets.
"""

from __future__ import annotations

import hashlib
import json
import re
from pathlib import Path

from .msc_map import map_module
from .signatures import annotate, build_index

SLUG_RE = re.compile(r"^[A-Za-z0-9._-]{1,64}$")
CHUNK = 2
RESERVOIR_BUCKETS = 16

PYTHAGORAS = (
    "EuclideanGeometry.dist_sq_eq_dist_sq_add_dist_sq_iff_angle_eq_pi_div_two"
)


def valid_slug(slug: str) -> None:
    if SLUG_RE.fullmatch(slug) is None or slug.startswith("."):
        raise SystemExit(f"invalid source slug {slug!r}")


def _scrub(value):
    """JSON numbers and bools become text.

    Autoindex types a column of bools or integers as boolean/long, and
    ``xerj code`` then rejects a text query against that field. Strings,
    including MSC codes such as ``51``, are left unchanged.
    """
    if isinstance(value, bool):
        return "flag=" + ("yes" if value else "no")
    if isinstance(value, int):
        return f"num={value}"
    if isinstance(value, float):
        return f"num={value}"
    if isinstance(value, list):
        return [_scrub(item) for item in value]
    if isinstance(value, dict):
        return {key: _scrub(item) for key, item in value.items()}
    return value


def _write_json(path: Path, value: object) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(
        json.dumps(_scrub(value), ensure_ascii=False, indent=2) + "\n", encoding="utf-8"
    )


def _chunks(items: list, size: int = CHUNK):
    for start in range(0, len(items), size):
        yield start // size, items[start : start + size]


def decl_slug(msc: str | None, module: str, part: int) -> str:
    leaf = re.sub(r"[^a-z0-9]+", "", module.split(".")[-1].lower())[:24] or "mod"
    digest = hashlib.sha256(module.encode("utf-8")).hexdigest()[:8]
    branch = msc or "unmapped"
    slug = f"d-{branch}-{leaf}-{digest}-{part:02d}"
    valid_slug(slug)
    return slug


def reservoir_bucket(row: dict) -> str:
    digest = hashlib.sha256(row["id"].encode("utf-8")).hexdigest()
    bucket = int(digest[:2], 16) % RESERVOIR_BUCKETS
    return f"{bucket:02x}"


def _body_decl(rec: dict) -> str:
    tcs = " ".join(rec.get("typeclasses") or [])
    parts = [
        rec["name"],
        f"module {rec['module']}",
        f"msc {rec.get('msc') or 'unmapped'}",
        f"kind {rec.get('decl_kind')}",
        f"head {rec.get('conclusion_head') or ''}",
        f"typeclasses {tcs}",
        f"skeleton {rec.get('type_skeleton') or ''}",
        f"signature {rec.get('signature_key')}",
    ]
    if rec.get("doc"):
        parts.append(rec["doc"])
    if rec.get("source_excerpt"):
        parts.append(rec["source_excerpt"])
    return "\n".join(parts)


def _defs_decl(rec: dict) -> list[str]:
    out: list[str] = []
    for item in [rec["name"], rec.get("conclusion_head") or "", *(rec.get("typeclasses") or [])]:
        if item and item not in out:
            out.append(item)
    return out


def prepare_decls(raw_records: list[dict]) -> list[dict]:
    prepared = []
    for raw in raw_records:
        rec = annotate(raw)
        msc, prefix = map_module(rec["module"])
        rec["msc"] = msc or ""
        rec["msc_prefix"] = prefix or ""
        rec["id"] = f"lean:{rec['module']}:{rec['name']}"
        rec["body"] = _body_decl(rec)
        rec["defs"] = _defs_decl(rec)
        for key in (
            "span_start_line",
            "span_start_column",
            "span_end_line",
            "span_end_column",
        ):
            if isinstance(rec.get(key), int):
                rec[key] = f"n={rec[key]}"
        for key in ("uses_sorry", "syntax_matched", "const_pair_truncated"):
            if isinstance(rec.get(key), bool):
                rec[key] = "bool=" + ("true" if rec[key] else "false")
        prepared.append(rec)
    prepared.sort(key=lambda rec: rec["id"])
    ids = [rec["id"] for rec in prepared]
    if len(ids) != len(set(ids)):
        raise SystemExit("duplicate declaration id")
    return prepared


def write_decl_sources(pack_dir: Path, records: list[dict]) -> list[dict]:
    groups: dict[tuple[str, str], list[dict]] = {}
    for rec in records:
        groups.setdefault((rec["msc"] or "unmapped", rec["module"]), []).append(rec)
    sources = []
    for key in sorted(groups):
        msc, module = key
        items = groups[key]
        for part, chunk in _chunks(items):
            slug = decl_slug(None if msc == "unmapped" else msc, module, part)
            rel = Path("data") / "decls" / slug / "records.json"
            _write_json(pack_dir / rel, chunk)
            sources.append(
                {
                    "slug": slug,
                    "path": str(rel.parent).replace("\\", "/"),
                    "licence": "Apache-2.0",
                    "records": len(chunk),
                }
            )
    return sources


def write_msc_sources(pack_dir: Path, rows: list[dict]) -> list[dict]:
    by_top: dict[str, list[dict]] = {}
    for row in rows:
        record = {
            "id": f"msc:{row['code']}",
            "name": f"{row['code']} {row['text']}",
            "code": row["code"],
            "level": row["level"],
            "parent": row["parent"] or "",
            "top": row["top"],
            "text": row["text"],
            "description": row["description"],
            "body": f"{row['code']}\n{row['text']}\n{row['description']}",
            "defs": [row["code"]],
        }
        by_top.setdefault(row["top"], []).append(record)
    sources = []
    for top in sorted(by_top):
        slug = f"msc-{top}"
        valid_slug(slug)
        rel = Path("data") / "msc" / top
        for rec in by_top[top]:
            filename = rec["code"].replace("/", "") + ".json"
            _write_json(pack_dir / rel / filename, rec)
        sources.append(
            {
                "slug": slug,
                "path": str(rel).replace("\\", "/"),
                "licence": "CC-BY-NC-SA-4.0",
                "records": len(by_top[top]),
            }
        )
    return sources


def write_reservoir_sources(pack_dir: Path, rows: list[dict]) -> list[dict]:
    buckets: dict[str, list[dict]] = {}
    for row in rows:
        record = dict(row)
        deps = " ".join(record.get("dependencies") or [])
        keywords = " ".join(record.get("keywords") or [])
        record["body"] = "\n".join(
            [
                record["name"],
                record.get("full_name") or "",
                record.get("description") or "",
                f"license {record.get('package_license') or ''}",
                f"toolchain {record.get('toolchain') or ''}",
                f"repo {record.get('repo_url') or ''}",
                f"keywords {keywords}",
                f"msc {record.get('msc_tag') or ''}",
                f"dependencies {deps}",
                f"stars {record.get('stars_text') or ''}",
                f"updated {record.get('updated_at_text') or ''}",
            ]
        )
        record["defs"] = [item for item in (record["name"], record.get("full_name") or "") if item]
        buckets.setdefault(reservoir_bucket(record), []).append(record)
    sources = []
    for bucket in sorted(buckets):
        slug = f"res-{bucket}"
        valid_slug(slug)
        rel = Path("data") / "reservoir" / bucket
        for rec in buckets[bucket]:
            safe = re.sub(r"[^A-Za-z0-9._-]+", "-", f"{rec['owner']}--{rec['name']}")[:80]
            _write_json(pack_dir / rel / f"{safe}.json", rec)
        sources.append(
            {
                "slug": slug,
                "path": str(rel).replace("\\", "/"),
                "licence": "Apache-2.0",
                "records": len(buckets[bucket]),
            }
        )
    return sources


def _index_records(index: dict) -> list[dict]:
    records = []
    for head, ids in index["by_head"].items():
        records.append(
            {
                "id": f"ix:head:{head}",
                "name": f"conclusion head {head}",
                "kind": "inverted-head",
                "head": head,
                "decl_ids": ids,
                "count": f"n={len(ids)}",
                "body": "conclusion head " + head + "\n" + "\n".join(ids),
                "defs": [head],
                "_family": "ixh",
            }
        )
    for name, ids in index["by_typeclass"].items():
        records.append(
            {
                "id": f"ix:typeclass:{name}",
                "name": f"typeclass {name}",
                "kind": "inverted-typeclass",
                "typeclass": name,
                "decl_ids": ids,
                "count": f"n={len(ids)}",
                "body": "typeclass " + name + "\n" + "\n".join(ids),
                "defs": [name],
                "_family": "ixt",
            }
        )
    for fp, ids in index["by_const_pair"].items():
        records.append(
            {
                "id": f"ix:pair:{fp}",
                "name": f"constant-pair {fp[:12]}",
                "kind": "inverted-const-pair",
                "const_pair_fp": fp,
                "decl_ids": ids,
                "count": f"n={len(ids)}",
                "body": "constant-pair " + fp + "\n" + "\n".join(ids),
                "defs": [fp],
                "_family": "ixp",
            }
        )
    return records


def write_index_sources(pack_dir: Path, index: dict) -> list[dict]:
    grouped: dict[str, list[dict]] = {}
    for rec in _index_records(index):
        grouped.setdefault(rec.pop("_family"), []).append(rec)
    sources = []
    for family in sorted(grouped):
        for part, chunk in _chunks(grouped[family]):
            slug = f"{family}-{part:04d}"
            valid_slug(slug)
            rel = Path("data") / "index" / slug / "records.json"
            _write_json(pack_dir / rel, chunk)
            sources.append(
                {
                    "slug": slug,
                    "path": str(rel.parent).replace("\\", "/"),
                    "licence": "Apache-2.0",
                    "records": len(chunk),
                }
            )
    return sources


def write_recipe(pack_dir: Path, sources: list[dict]) -> None:
    lines = [
        "# lean-structural-index — Lean 4 elaborated signatures, the MSC 2020",
        "# taxonomy, and the public Lean Reservoir catalog.",
        "#",
        "# Source slugs are the index-time shard keys. `xerj corpus add`",
        "# writes one records.jsonl per slug, and `xerj code` keeps at most",
        "# two hits per source file. Declaration slugs hold at most two",
        "# records (one module, one MSC branch). MSC codes share the slug of",
        "# their two-digit branch. Reservoir packages are hashed into 16",
        "# buckets. `emit.shards` is the pack format's hash bucketing; add",
        "# recombines those files per source.",
        "",
        "[recipe]",
        "format = 1",
        'name = "lean-structural-index"',
        'description = "Lean 4 AST and elaborated type-signature index, MSC 2020 branches, and the Lean Reservoir package catalog"',
        "",
        "[envelope]",
        'id_from = ["id"]',
        'title_from = ["name", "id"]',
        'body_join = ["body"]',
        'defs_from = ["defs"]',
        "",
    ]
    for source in sources:
        lines.extend(
            [
                "[[sources]]",
                f"slug = \"{source['slug']}\"",
                'kind = "dir"',
                f"path = \"{source['path']}\"",
                'glob = "**/*.json"',
                'format = "flat"',
                f"licence = \"{source['licence']}\"",
                "",
            ]
        )
    lines.extend(
        [
            "[identity]",
            'edges = [{ field = "id" }]',
            "",
            "[merge]",
            "precedence = []",
            "",
            "[emit]",
            "shards = 64",
            "",
            "[suggest]",
            "sample = 64",
            "",
        ]
    )
    (pack_dir / "recipe.toml").write_text("\n".join(lines), encoding="utf-8")


def assemble(
    pack_dir: Path,
    msc_rows: list[dict],
    msc_provenance: dict,
    reservoir_rows: list[dict],
    reservoir_provenance: dict,
    decl_rows: list[dict],
    decl_provenance: dict,
) -> dict:
    if pack_dir.exists():
        data = pack_dir / "data"
        if data.exists():
            # Rebuild data in place. Leave README and pack-stats for the
            # measured corpus-build step to refresh.
            import shutil

            shutil.rmtree(data)
    decls = prepare_decls(decl_rows)
    index = build_index(decls)
    sources = []
    sources.extend(write_msc_sources(pack_dir, msc_rows))
    sources.extend(write_decl_sources(pack_dir, decls))
    sources.extend(write_reservoir_sources(pack_dir, reservoir_rows))
    sources.extend(write_index_sources(pack_dir, index))
    write_recipe(pack_dir, sources)
    prov = pack_dir / "provenance"
    prov.mkdir(parents=True, exist_ok=True)
    (prov / "msc.json").write_text(
        json.dumps(msc_provenance, indent=2) + "\n", encoding="utf-8"
    )
    (prov / "reservoir.json").write_text(
        json.dumps(reservoir_provenance, indent=2) + "\n", encoding="utf-8"
    )
    (prov / "decls.json").write_text(
        json.dumps(decl_provenance, indent=2) + "\n", encoding="utf-8"
    )
    (prov / "index.json").write_text(
        json.dumps(
            {
                "declarations": len(decls),
                "by_head": len(index["by_head"]),
                "by_typeclass": len(index["by_typeclass"]),
                "by_typeclass_set": len(index["by_typeclass_set"]),
                "by_const_pair": len(index["by_const_pair"]),
                "sources": len(sources),
                "pythagoras_present": any(rec["name"] == PYTHAGORAS for rec in decls),
            },
            indent=2,
        )
        + "\n",
        encoding="utf-8",
    )
    # The query tool reads this single file. It is derived from the same
    # records written into data/index/.
    (prov / "inverted-index.json").write_text(
        json.dumps(index, ensure_ascii=False) + "\n", encoding="utf-8"
    )
    return {
        "declarations": len(decls),
        "msc": len(msc_rows),
        "reservoir": len(reservoir_rows),
        "sources": len(sources),
        "pythagoras": next(rec for rec in decls if rec["name"] == PYTHAGORAS)
        if any(rec["name"] == PYTHAGORAS for rec in decls)
        else None,
        "index": index,
        "decls": decls,
    }
