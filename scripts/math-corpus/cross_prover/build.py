#!/usr/bin/env python3
"""Build the cross-prover formalization catalog from local source checkouts.

The checkouts are not committed. This script writes compact shards and the
Wiedijk join under data/math-corpus/cross-prover/. It refuses to emit a
matrix whose links are not substrings of the fetched HTML.

Example:
  python3 scripts/math-corpus/cross_prover/build.py \\
    --afp-root /tmp/cross-prover/src/afp/mirror-afp-devel-e2e37a66b8c2 \\
    --afp-tarball /tmp/cross-prover/afp.tar.gz \\
    --set-mm /tmp/cross-prover/src/set.mm \\
    --mm100 /tmp/cross-prover/samples/mm_100.html \\
    --mathcomp /tmp/cross-prover/math-comp \\
    --hollight /tmp/cross-prover/hol-light \\
    --coq100 /tmp/cross-prover/coq-100-theorems \\
    --wiedijk /tmp/cross-prover/samples/wiedijk100.html \\
    --wiedijk-hol /tmp/cross-prover/snapshots/wiedijk-hol.html \\
    --mizar-abstr /tmp/cross-prover/mizar-abstr \\
    --mml-lar /tmp/cross-prover/samples/mml.lar \\
    --mizar-home /tmp/cross-prover/snapshots/mizar-home.html \\
    --lean100 /tmp/cross-prover/snapshots/lean100.html \\
    --rocq100 /tmp/cross-prover/snapshots/rocq100.html
"""

from __future__ import annotations

import argparse
import gzip
import hashlib
import json
import re
import shutil
import subprocess
import sys
import tomllib
from collections import Counter
from datetime import datetime, timezone
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))

import parsers

HERE = Path(__file__).resolve().parent
REPO = HERE.parents[2]
PINS_PATH = HERE / "pins.json"

PARSER_NOTES = [
    "Isabelle: a declaration is indexed when theorem, lemma, corollary, proposition, or definition is the first token on a physical line and the scanner is outside comments, double-quoted strings, cartouches, and {* *} blocks. The name is the identifier on that same line. A declaration whose name is only on a following line is indexed with a null name; the name is not copied from the next line.",
    "Coq/Rocq math-comp: line-initial Theorem, Lemma, Corollary, Proposition, and Definition are indexed, including a leading Local, Global, Private, or Program and leading #[attributes]. Fact lines are counted and not indexed. Files under test_suite/ are not indexed. The module name is the -R prefix of the deepest Make file that lists the path.",
    "HOL Light: a binding is indexed when a column-0 `let [rec] NAME = BINDER` has a binder whose name contains 'prove' (any case) or is exactly theorem, thm, or TAC_PROOF. The binder token may be the first token of the next line.",
    "Metamath: every $p assertion in the file set.mm is indexed. The comment is the $( $) block immediately before the label, with whitespace collapsed and capped at 500 characters. iset.mm is not parsed.",
    "Mizar: one record per article named by mml.lar. Theorem items are lines beginning with theorem. Definition items are lines of the form `:: NAME:def N`. Scheme items are lines beginning with scheme. Article titles are the first `::` line.",
    "Cross-prover links come from the Wiedijk matrix. Explicit numeric joins attach mm_100.html links, hol.html printed numbers, and statements.yml `theorem:` fields. Identifier lookup is exact string equality against indexed bindings. Similar names are not matched.",
]


class ShardWriter:
    def __init__(self, root: Path, directory: Path, prefix: str, per_shard: int) -> None:
        self.root = root
        self.directory = directory
        self.prefix = prefix
        self.per_shard = per_shard
        self.count = 0
        self._handle = None
        self._path: Path | None = None
        self._in_shard = 0
        self._index = 0
        self.shards: list[dict] = []
        directory.mkdir(parents=True, exist_ok=True)

    def add(self, record: dict) -> None:
        if self._handle is None or self._in_shard >= self.per_shard:
            self._rotate()
        assert self._handle is not None
        self._handle.write(json.dumps(record, ensure_ascii=False, separators=(",", ":")) + "\n")
        self._in_shard += 1
        self.count += 1

    def _rotate(self) -> None:
        self._close_current()
        self._path = self.directory / f"{self.prefix}-{self._index:03d}.jsonl.gz"
        self._handle = gzip.open(self._path, "wt", encoding="utf-8", compresslevel=9)
        self._in_shard = 0

    def _close_current(self) -> None:
        if self._handle is None or self._path is None:
            return
        self._handle.close()
        data = self._path.read_bytes()
        self.shards.append(
            {
                "path": self._path.relative_to(self.root).as_posix(),
                "records": self._in_shard,
                "bytes": len(data),
                "sha256": hashlib.sha256(data).hexdigest(),
            }
        )
        self._handle = None
        self._index += 1

    def close(self) -> list[dict]:
        self._close_current()
        return self.shards


def write_json(path: Path, payload: dict) -> None:
    path.write_text(json.dumps(payload, ensure_ascii=False, indent=2) + "\n", encoding="utf-8")


def first_lines(path: Path, limit: int = 12) -> str:
    text = path.read_text(encoding="utf-8", errors="replace")
    return "\n".join(text.splitlines()[:limit])


def git_head(path: Path) -> str | None:
    try:
        return subprocess.check_output(
            ["git", "-C", str(path), "rev-parse", "HEAD"],
            text=True,
            stderr=subprocess.DEVNULL,
        ).strip()
    except (subprocess.CalledProcessError, FileNotFoundError):
        return None


def git_blob(path: Path) -> str | None:
    try:
        return subprocess.check_output(
            ["git", "hash-object", str(path)],
            text=True,
            stderr=subprocess.DEVNULL,
        ).strip()
    except (subprocess.CalledProcessError, FileNotFoundError):
        return None


def require(condition: bool, message: str, errors: list[dict]) -> None:
    if not condition:
        errors.append({"error": message})


def href_in_html(href: str | None, html_text: str) -> bool:
    if not href:
        return True
    if href in html_text:
        return True
    escaped = href.replace("&", "&amp;").replace('"', "&quot;")
    return escaped in html_text


def copy_snapshot(src: Path, dest: Path, url: str) -> dict:
    dest.parent.mkdir(parents=True, exist_ok=True)
    shutil.copyfile(src, dest)
    data = dest.read_bytes()
    return {
        "path": None,  # filled by caller relative to out
        "source_url": url,
        "bytes": len(data),
        "sha256": hashlib.sha256(data).hexdigest(),
        "file": dest,
    }


def index_isabelle(root: Path, out: Path, errors: list[dict]) -> dict:
    entries_dir = root / "metadata" / "entries"
    thys = root / "thys"
    if not entries_dir.is_dir() or not thys.is_dir():
        errors.append({"error": f"AFP root missing metadata/entries or thys: {root}"})
        return {"entries": 0, "declarations": 0, "shards": []}
    entry_writer = ShardWriter(out, out / "shards" / "isabelle", "entries", 5000)
    by_license: Counter[str] = Counter()
    for path in sorted(entries_dir.glob("*.toml")):
        try:
            with path.open("rb") as handle:
                data = tomllib.load(handle)
        except Exception as exc:  # noqa: BLE001 — recorded, not invented
            errors.append({"error": f"toml {path.name}: {type(exc).__name__}: {exc}"})
            continue
        license_name = data.get("license")
        if isinstance(license_name, str):
            by_license[license_name] += 1
        date = data.get("date")
        entry_writer.add(
            {
                "prover": "isabelle",
                "kind": "entry",
                "name": path.stem,
                "title": data.get("title"),
                "date": date.isoformat() if hasattr(date, "isoformat") else ("" if date is None else str(date)),
                "license": license_name,
                "topics": data.get("topics") or [],
                "abstract": data.get("abstract") or "",
                "authors": sorted((data.get("authors") or {}).keys()),
                "file": f"metadata/entries/{path.name}",
            }
        )
    decl_writer = ShardWriter(out, out / "shards" / "isabelle", "declarations", 20000)
    by_kind: Counter[str] = Counter()
    non_utf8 = []
    thy_files = sorted(thys.rglob("*.thy"))
    for index, path in enumerate(thy_files, start=1):
        rel = path.relative_to(root).as_posix()
        parts = rel.split("/")
        entry = parts[1] if len(parts) > 1 else None
        raw = path.read_bytes()
        try:
            text = raw.decode("utf-8")
        except UnicodeDecodeError:
            text = raw.decode("latin-1")
            non_utf8.append(rel)
        for record in parsers.parse_isabelle_thy(text):
            record["prover"] = "isabelle"
            record["file"] = rel
            record["entry"] = entry
            decl_writer.add(record)
            by_kind[record["kind"]] += 1
        if index % 2000 == 0:
            print(f"isabelle thy {index}/{len(thy_files)} declarations={decl_writer.count}", flush=True)
    entry_names = {path.stem for path in entries_dir.glob("*.toml")}
    directories = {path.name for path in thys.iterdir() if path.is_dir()}
    return {
        "entries": entry_writer.count,
        "declarations": decl_writer.count,
        "by_kind": dict(sorted(by_kind.items())),
        "by_license": dict(sorted(by_license.items())),
        "thy_files": len(thy_files),
        "non_utf8_files": non_utf8,
        "entries_without_directory": sorted(entry_names - directories),
        "directories_without_entry": sorted(directories - entry_names),
        "shards": entry_writer.close() + decl_writer.close(),
    }


def index_metamath(path: Path, out: Path) -> tuple[dict, dict[str, list[int]]]:
    text = path.read_text(encoding="utf-8")
    writer = ShardWriter(out, out / "shards" / "metamath", "set-mm", 20000)
    locations: dict[str, list[int]] = {}
    for record in parsers.parse_set_mm(text):
        record["prover"] = "metamath"
        record["file"] = "set.mm"
        locations.setdefault(record["name"], []).append(record["line"])
        writer.add(record)
    return {"proved_assertions": writer.count, "shards": writer.close()}, locations


def index_mathcomp(root: Path, out: Path) -> dict:
    modules = parsers.parse_make_modules(root)
    writer = ShardWriter(out, out / "shards" / "coq-mathcomp", "declarations", 20000)
    by_kind: Counter[str] = Counter()
    fact_lines = 0
    unmapped = []
    files = 0
    for path in sorted(root.rglob("*.v")):
        if "test_suite" in path.parts or ".git" in path.parts:
            continue
        files += 1
        rel = path.relative_to(root).as_posix()
        info = modules.get(rel)
        if info is None:
            unmapped.append(rel)
        text = path.read_text(encoding="utf-8", errors="replace")
        for line in text.splitlines():
            stripped = line.lstrip()
            if stripped.startswith("Fact ") or stripped.startswith("Fact\t"):
                fact_lines += 1
        for record in parsers.parse_coq_v(text):
            record["prover"] = "coq"
            record["file"] = rel
            record["module"] = None if info is None else info["module"]
            record["module_make"] = None if info is None else info["make"]
            writer.add(record)
            by_kind[record["kind"]] += 1
    return {
        "files": files,
        "declarations": writer.count,
        "by_kind": dict(sorted(by_kind.items())),
        "fact_lines_not_indexed": fact_lines,
        "unmapped_files": unmapped,
        "make_modules": len(modules),
        "shards": writer.close(),
    }


def index_hollight(root: Path, out: Path, wanted: set[str]) -> tuple[dict, dict[str, list[dict]]]:
    writer = ShardWriter(out, out / "shards" / "hol-light", "bindings", 20000)
    by_binder: Counter[str] = Counter()
    locations: dict[str, list[dict]] = {}
    files = 0
    for path in sorted(root.rglob("*.ml")):
        if ".git" in path.parts:
            continue
        files += 1
        rel = path.relative_to(root).as_posix()
        text = path.read_text(encoding="utf-8", errors="replace")
        for record in parsers.parse_hollight_ml(text):
            record["prover"] = "hol-light"
            record["file"] = rel
            writer.add(record)
            by_binder[record["binder"]] += 1
            if record["name"] in wanted:
                locations.setdefault(record["name"], []).append(
                    {"file": rel, "line": record["line"], "binder": record["binder"]}
                )
    return (
        {
            "files": files,
            "bindings": writer.count,
            "by_binder": dict(sorted(by_binder.items())),
            "shards": writer.close(),
        },
        locations,
    )


def index_mizar(abstr: Path, article_names: list[str], out: Path, errors: list[dict]) -> dict:
    articles = ShardWriter(out, out / "shards" / "mizar", "articles", 5000)
    items = ShardWriter(out, out / "shards" / "mizar", "items", 20000)
    license_notice = None
    by_kind: Counter[str] = Counter()
    missing = []
    for name in article_names:
        path = abstr / f"{name}.abs"
        if not path.is_file():
            missing.append(name)
            errors.append({"error": f"missing abstract {path}"})
            continue
        text = path.read_text(encoding="utf-8", errors="replace")
        if license_notice is None:
            license_notice = parsers.mizar_license_notice(text)
        parsed = parsers.parse_mizar_abs(text)
        articles.add(
            {
                "prover": "mizar",
                "kind": "article",
                "name": name,
                "title": parsed["title"],
                "authors": parsed["authors"],
                "received": parsed["received"],
                "theorems": parsed["theorems"],
                "definitions": parsed["definitions"],
                "schemes": parsed["schemes"],
                "file": f"{name}.abs",
            }
        )
        for item in parsed["items"]:
            gloss = item.get("gloss")
            if gloss:
                item["gloss"] = gloss[:300]
                item["gloss_truncated"] = len(gloss) > 300
            item["prover"] = "mizar"
            item["article"] = name
            item["file"] = f"{name}.abs"
            items.add(item)
            by_kind[item["kind"]] += 1
    return {
        "articles": articles.count,
        "items": items.count,
        "by_kind": dict(sorted(by_kind.items())),
        "missing_abstracts": missing,
        "license_notice": license_notice,
        "shards": articles.close() + items.close(),
    }


def plain_text(html_text: str) -> str:
    text = re.sub(r"<script[\s\S]*?</script>", " ", html_text, flags=re.I)
    text = re.sub(r"<[^>]+>", " ", text)
    return re.sub(r"\s+", " ", text)


def build_join(
    wiedijk_html: str,
    hol_html: str,
    mm100_html: str,
    statements: list[dict],
    mm_locations: dict[str, list[int]],
    hol_locations: dict[str, list[dict]],
    errors: list[dict],
) -> dict:
    wiedijk = parsers.parse_wiedijk(wiedijk_html)
    theorems = wiedijk["theorems"]
    ids = [item["id"] for item in theorems]
    require(ids == list(range(1, 101)), f"Wiedijk ids are {ids[:5]}... not 1..100", errors)
    for theorem in theorems:
        for formalization in theorem["formalizations"]:
            detail = formalization["detail"]
            system = formalization["system"]
            require(
                detail.startswith(system),
                f"system {system!r} is not a prefix of {detail!r}",
                errors,
            )
            require(
                href_in_html(formalization.get("href"), wiedijk_html),
                f"href not in Wiedijk HTML: {formalization.get('href')}",
                errors,
            )
    hol_page = parsers.parse_hol_page(hol_html)
    mm100 = parsers.parse_mm100(mm100_html)
    by_id = {item["id"]: item for item in theorems}
    hol_ids = [item["id"] for item in hol_page]
    require(len(hol_ids) == len(set(hol_ids)), f"duplicate HOL page numbers: {hol_ids}", errors)
    hol_by_id = {item["id"]: item for item in hol_page}
    mm_by_id = {item["id"]: item for item in mm100["proved"]}
    coq_by_id: dict[int, list[dict]] = {}
    for record in statements:
        coq_by_id.setdefault(int(record["theorem"]), []).append(record)
    joins = []
    for theorem_id in range(1, 101):
        hol = hol_by_id.get(theorem_id)
        hol_out = None
        if hol is not None:
            names_out = []
            for name in hol["names"]:
                locations = hol_locations.get(name["name"], [])
                names_out.append(
                    {
                        "name": name["name"],
                        "href": name["href"],
                        "indexed_binding_locations": locations,
                    }
                )
            matrix_title = by_id[theorem_id]["title"] if theorem_id in by_id else None
            hol_out = {
                "title": hol["title"],
                "anchor_name": hol["anchor_name"],
                "anchor_matches_printed_number": hol["anchor_matches_printed_number"],
                "title_equals_wiedijk": matrix_title == hol["title"],
                "paired_names_and_statements": hol["paired"],
                "names": names_out,
                "statements": hol["statements"],
            }
        mm_out = []
        if theorem_id in mm_by_id:
            for link in mm_by_id[theorem_id]["links"]:
                if link["database"] == "set.mm":
                    lines = mm_locations.get(link["label"], [])
                    found: bool | None = bool(lines)
                else:
                    lines = []
                    found = None
                mm_out.append(
                    {
                        "label": link["label"],
                        "href": link["href"],
                        "database": link["database"],
                        "found_in_indexed_set_mm": found,
                        "lines": lines,
                    }
                )
        coq_out = []
        for record in coq_by_id.get(theorem_id, []):
            statement = record.get("statement", "")
            coq_out.append(
                {
                    "authors": record.get("authors"),
                    "link": record.get("link"),
                    "comment": record.get("comment"),
                    "constructive": record.get("constructive"),
                    "reproducibility": record.get("reproducibility"),
                    "statement": statement[:800],
                    "statement_truncated": len(statement) > 800,
                }
            )
        joins.append(
            {
                "id": theorem_id,
                "metamath_mm100": mm_out,
                "hol_light_page": hol_out,
                "coq_100_statements": coq_out,
            }
        )
    gap = parsers.gap_from_theorems(theorems)
    return {
        "wiedijk": wiedijk,
        "mm100": {
            "page_stated_proved_count": mm100["page_stated_proved_count"],
            "proved": len(mm100["proved"]),
            "not_formalized": len(mm100["not_formalized"]),
            "not_formalized_ids": [item["id"] for item in mm100["not_formalized"]],
            "supplementary": len(mm100["supplementary"]),
            "proved_ids": [item["id"] for item in mm100["proved"]],
        },
        "hol_page_ids": sorted(hol_by_id),
        "hol_anchor_disagreements": [
            {
                "printed_number": item["id"],
                "anchor_name": item["anchor_name"],
                "title": item["title"],
            }
            for item in hol_page
            if not item["anchor_matches_printed_number"]
        ],
        "joins": joins,
        "gap": gap,
    }


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--out", type=Path, default=REPO / "data" / "math-corpus" / "cross-prover")
    parser.add_argument("--pins", type=Path, default=PINS_PATH)
    parser.add_argument("--afp-root", type=Path, required=True)
    parser.add_argument("--afp-tarball", type=Path, required=True)
    parser.add_argument("--set-mm", type=Path, required=True)
    parser.add_argument("--mm100", type=Path, required=True)
    parser.add_argument("--mathcomp", type=Path, required=True)
    parser.add_argument("--hollight", type=Path, required=True)
    parser.add_argument("--coq100", type=Path, required=True)
    parser.add_argument("--wiedijk", type=Path, required=True)
    parser.add_argument("--wiedijk-hol", type=Path, required=True)
    parser.add_argument("--mizar-abstr", type=Path, required=True)
    parser.add_argument("--mml-lar", type=Path, required=True)
    parser.add_argument("--mizar-home", type=Path, required=True)
    parser.add_argument("--lean100", type=Path, required=True)
    parser.add_argument("--rocq100", type=Path, required=True)
    args = parser.parse_args()
    pins = json.loads(args.pins.read_text(encoding="utf-8"))
    errors: list[dict] = []

    setmm_bytes = args.set_mm.read_bytes()
    setmm_sha = hashlib.sha256(setmm_bytes).hexdigest()
    setmm_blob = git_blob(args.set_mm)
    meta = pins["metamath"]
    require(len(setmm_bytes) == meta["set_mm_bytes"], "set.mm size does not match pins", errors)
    require(setmm_sha == meta["set_mm_sha256"], "set.mm sha256 does not match pins", errors)
    require(setmm_blob == meta["set_mm_git_blob"], f"set.mm git blob {setmm_blob} != pins", errors)

    tarball_sha = parsers.sha256_file(args.afp_tarball)
    require(
        tarball_sha == pins["isabelle_afp"]["codeload_tarball_sha256"],
        "AFP tarball sha256 does not match pins",
        errors,
    )
    require(
        pins["isabelle_afp"]["commit"].startswith("e2e37a66b8c2"),
        "unexpected AFP commit pin",
        errors,
    )
    require(
        args.afp_root.name.startswith("mirror-afp-devel-e2e37a66b8c2"),
        f"AFP root name {args.afp_root.name} does not match the pinned commit",
        errors,
    )
    for key, directory in (
        ("mathcomp", args.mathcomp),
        ("hol_light", args.hollight),
        ("coq_100", args.coq100),
    ):
        head = git_head(directory)
        require(head == pins[key]["commit"], f"{key} HEAD {head} != {pins[key]['commit']}", errors)

    if errors:
        for item in errors:
            print("error:", item["error"], file=sys.stderr)
        return 1

    out: Path = args.out
    if out.exists():
        shutil.rmtree(out)
    out.mkdir(parents=True)
    snapshots = out / "snapshots"
    snapshot_meta = []
    mapping = [
        (args.wiedijk, "wiedijk-100.html", pins["wiedijk"]["url"]),
        (args.wiedijk_hol, "wiedijk-hol.html", pins["wiedijk"]["hol_url"]),
        (args.mm100, "metamath-mm_100.html", "https://github.com/metamath/set.mm/blob/" + meta["commit"] + "/mm_100.html"),
        (args.mml_lar, "mml.lar", pins["mizar"]["article_list"]),
        (args.coq100 / "statements.yml", "coq-100-statements.yml", pins["coq_100"]["fetched_from"] + "/blob/" + pins["coq_100"]["commit"] + "/statements.yml"),
        (args.lean100, "lean-100.html", pins["lean_100"]["url"]),
        (args.rocq100, "rocq-100.html", pins["rocq_100_page"]["url"]),
        (args.mizar_home, "mizar-home.html", pins["mizar"]["home"]),
    ]
    for src, name, url in mapping:
        info = copy_snapshot(src, snapshots / name, url)
        info["path"] = f"snapshots/{name}"
        del info["file"]
        snapshot_meta.append(info)

    print("indexing isabelle", flush=True)
    isabelle = index_isabelle(args.afp_root, out, errors)
    print("indexing metamath", flush=True)
    metamath, mm_locations = index_metamath(args.set_mm, out)
    print("indexing math-comp", flush=True)
    mathcomp = index_mathcomp(args.mathcomp, out)
    wiedijk_html = parsers.read_declared_html(snapshots / "wiedijk-100.html")
    hol_html = parsers.read_declared_html(snapshots / "wiedijk-hol.html")
    mm100_html = (snapshots / "metamath-mm_100.html").read_text(encoding="utf-8")
    hol_names = set()
    for record in parsers.parse_hol_page(hol_html):
        for name in record["names"]:
            hol_names.add(name["name"])
    print("indexing hol-light", flush=True)
    hollight, hol_locations = index_hollight(args.hollight, out, hol_names)
    print("indexing mizar", flush=True)
    article_names = args.mml_lar.read_text(encoding="utf-8").split()
    mizar = index_mizar(args.mizar_abstr, article_names, out, errors)
    statements = parsers.parse_statements_yml((args.coq100 / "statements.yml").read_text(encoding="utf-8"))
    statement_writer = ShardWriter(out, out / "shards" / "coq-100", "statements", 5000)
    for record in statements:
        statement = record.get("statement", "")
        statement_writer.add(
            {
                "prover": "coq",
                "kind": "coq-100-statement",
                "theorem": record.get("theorem"),
                "authors": record.get("authors"),
                "link": record.get("link"),
                "comment": record.get("comment"),
                "constructive": record.get("constructive"),
                "reproducibility": record.get("reproducibility"),
                "axioms": record.get("axioms"),
                "statement": statement,
                "file": "statements.yml",
            }
        )

    print("joining", flush=True)
    joined = build_join(
        wiedijk_html,
        hol_html,
        mm100_html,
        statements,
        mm_locations,
        hol_locations,
        errors,
    )
    if errors:
        for item in errors:
            print("error:", item["error"], file=sys.stderr)
        return 1

    wiedijk_payload = {
        "source_url": pins["wiedijk"]["url"],
        "snapshot": "snapshots/wiedijk-100.html",
        "snapshot_sha256": next(item["sha256"] for item in snapshot_meta if item["path"].endswith("wiedijk-100.html")),
        "summary": joined["wiedijk"]["summary"],
        "parsed_counts": joined["wiedijk"]["parsed_counts"],
        "theorems": joined["wiedijk"]["theorems"],
    }
    write_json(out / "wiedijk100_matrix.json", wiedijk_payload)
    gap = joined["gap"]
    lean_html = (snapshots / "lean-100.html").read_text(encoding="utf-8", errors="replace")
    lean_plain = plain_text(lean_html)
    lean_sentence = re.search(
        r"Currently \d+ of them are formalized in Lean, and \d+ additional theorem\(s\) have just their statement formalized in Lean\.",
        lean_plain,
    )
    mathlib4_href = re.search(
        r"https://github\.com/leanprover-community/mathlib4/[^\"'\s<]+",
        lean_html,
    )
    rocq_plain = plain_text((snapshots / "rocq-100.html").read_text(encoding="utf-8", errors="replace"))
    rocq_phrase = "formalised in Rocq (formerly Coq)"
    mizar_plain = plain_text((snapshots / "mizar-home.html").read_text(encoding="utf-8", errors="replace"))
    mizar_version = re.search(r"Current Mizar Version:\s*([0-9.]+)", mizar_plain)
    mml_version = re.search(r"MML Version:\s*([0-9.]+)\s*\(([^)]+)\)", mizar_plain)
    write_json(
        out / "proved_elsewhere_missing_in_lean.json",
        {
            "source_url": pins["wiedijk"]["url"],
            "lean_label": parsers.LEAN_LABEL,
            "elsewhere_labels": list(parsers.ELSEWHERE_LABELS),
            "rule": (
                "Included when a Wiedijk list item has a formalization whose system label is "
                "Isabelle, Rocq, Metamath, HOL Light, or Mizar, and has no formalization whose "
                "system label is Lean. Labels are the text before the first comma on that line "
                "(or before the colon when there is no comma). Constructive lines, printed in "
                "italics on the page, still count. The page does not print a separate Lean 4 label."
            ),
            "rocq_page_phrase": rocq_phrase if rocq_phrase in rocq_plain else None,
            "lean_page_sentence": None if lean_sentence is None else lean_sentence.group(0),
            "lean_page_example_mathlib4_href": None if mathlib4_href is None else mathlib4_href.group(0),
            "count": len(gap),
            "theorems": gap,
        },
    )
    write_json(
        out / "explicit_cross_refs.json",
        {
            "rule": "Joined only on the shared Wiedijk number. Metamath labels and HOL names are then looked up by exact string equality in the indexed catalogs.",
            "metamath_page_stated_proved_count": joined["mm100"]["page_stated_proved_count"],
            "metamath_proved_ids": joined["mm100"]["proved_ids"],
            "metamath_not_formalized_ids": joined["mm100"]["not_formalized_ids"],
            "hol_page_ids": joined["hol_page_ids"],
            "hol_anchor_disagreements": joined["hol_anchor_disagreements"],
            "by_id": joined["joins"],
        },
    )

    acl2 = joined["wiedijk"]["parsed_counts"].get("ACL2", 0)
    nqthm = joined["wiedijk"]["parsed_counts"].get("nqthm", 0)
    summary_acl2 = next(
        (item["count"] for item in joined["wiedijk"]["summary"] if item["system"] == "nqthm/ACL2"),
        None,
    )
    shards = []
    for section in (isabelle, metamath, mathcomp, hollight, mizar):
        shards.extend(section["shards"])
    shards.extend(statement_writer.close())
    manifest = {
        "schema": "xerj.math-corpus.cross-prover.v1",
        "generated_at": datetime.now(timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ"),
        "generator": "scripts/math-corpus/cross_prover/build.py",
        "pins": pins,
        "parser_notes": PARSER_NOTES,
        "counts": {
            "isabelle_afp": {key: value for key, value in isabelle.items() if key != "shards"},
            "metamath_set_mm": {key: value for key, value in metamath.items() if key != "shards"},
            "coq_mathcomp": {key: value for key, value in mathcomp.items() if key != "shards"},
            "coq_100": {
                "statements": len(statements),
                "distinct_theorem_ids": len({record["theorem"] for record in statements}),
            },
            "hol_light": {key: value for key, value in hollight.items() if key != "shards"},
            "mizar": {key: value for key, value in mizar.items() if key != "shards"},
            "wiedijk100": {
                "theorems": len(joined["wiedijk"]["theorems"]),
                "summary": joined["wiedijk"]["summary"],
                "parsed_counts": joined["wiedijk"]["parsed_counts"],
                "parsed_acl2_plus_nqthm": acl2 + nqthm,
                "summary_nqthm_acl2": summary_acl2,
                "parsed_acl2_plus_nqthm_equals_summary": acl2 + nqthm == summary_acl2,
                "missing_in_lean": len(gap),
            },
        },
        "licenses_read_from_sources": {
            "isabelle_afp": {
                "path": "thys/LICENSE",
                "heading": first_lines(args.afp_root / "thys" / "LICENSE", 11),
                "per_entry_field": "metadata/entries/*.toml license, values named in metadata/licenses.toml",
            },
            "metamath": {
                "path": "LICENSE",
                "heading": "",
            },
            "mathcomp": {
                "path": "LICENCE",
                "heading": first_lines(args.mathcomp / "LICENCE", 1).strip(),
            },
            "hol_light": {
                "path": "LICENSE",
                "heading": first_lines(args.hollight / "LICENSE", 6),
            },
            "coq_100": {
                "path": "LICENSE",
                "heading": first_lines(args.coq100 / "LICENSE", 1).strip(),
            },
            "mizar": {
                "notice": mizar["license_notice"],
                "version": None if mizar_version is None else mizar_version.group(1),
                "mml_version": None if mml_version is None else mml_version.group(1),
                "mml_version_date": None if mml_version is None else mml_version.group(2).strip(),
            },
        },
        "snapshots": snapshot_meta,
        "shards": shards,
        "errors": errors,
    }
    license_path = args.set_mm.parent / "LICENSE"
    if not license_path.is_file():
        print("error: Metamath LICENSE is not next to set.mm", file=sys.stderr)
        return 1
    manifest["licenses_read_from_sources"]["metamath"]["heading"] = first_lines(license_path, 8)
    write_json(out / "manifest.json", manifest)
    source = out / "SOURCE.txt"
    source.write_text(
        "\n".join(
            [
                "Cross-prover formalization catalog for the Xerj math corpus.",
                "Generated by scripts/math-corpus/cross_prover/build.py.",
                "Shards are gzipped JSONL. Counts, commits, and licenses are in manifest.json.",
                "wiedijk100_matrix.json is a parse of snapshots/wiedijk-100.html.",
                "proved_elsewhere_missing_in_lean.json is derived from that matrix.",
                "explicit_cross_refs.json joins mm_100.html, hol.html, and statements.yml on the Wiedijk number.",
                "HTML snapshots are unmodified fetches kept so the parse can be repeated offline.",
                "They stay under their authors' terms and are not relicensed.",
                "",
            ]
        ),
        encoding="utf-8",
    )
    total = sum(item["bytes"] for item in shards) + sum(item["bytes"] for item in snapshot_meta)
    for name in ("manifest.json", "wiedijk100_matrix.json", "proved_elsewhere_missing_in_lean.json", "explicit_cross_refs.json", "SOURCE.txt"):
        total += (out / name).stat().st_size
    print(json.dumps({
        "isabelle_entries": isabelle["entries"],
        "isabelle_declarations": isabelle["declarations"],
        "isabelle_by_kind": isabelle["by_kind"],
        "metamath": metamath["proved_assertions"],
        "mathcomp": mathcomp["declarations"],
        "mathcomp_by_kind": mathcomp["by_kind"],
        "hol": hollight["bindings"],
        "mizar_articles": mizar["articles"],
        "mizar_by_kind": mizar["by_kind"],
        "coq100": len(statements),
        "gap": len(gap),
        "bytes": total,
    }, indent=2))
    return 0


if __name__ == "__main__":
    sys.exit(main())
