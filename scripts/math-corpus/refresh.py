#!/usr/bin/env python3
"""Rebuild the Mathematics Corpus Hub from pinned upstream commits.

    python3 scripts/math-corpus/refresh.py
    python3 scripts/math-corpus/refresh.py --check

``--check`` does not download. It reloads ``landing/math/data.json`` and
checks that the HTML, the census, and the pack jsonl are that file.
"""

from __future__ import annotations

import argparse
import io
import json
import pathlib
import re
import subprocess
import sys
import tarfile
import urllib.request

HERE = pathlib.Path(__file__).resolve().parent
ROOT = HERE.parents[1]
sys.path.insert(0, str(HERE))

import corpus  # noqa: E402
import graph as graphmod  # noqa: E402
import page  # noqa: E402
import real_graph  # noqa: E402
import parse_lean  # noqa: E402
import yaml_subset  # noqa: E402

# seo_lint rule 65 rejects a GitHub blob/tree URL whose ref is not a commit,
# a tag, or main/master. Upstream records cite fork branches. The pack keeps
# those URLs. The copy published under landing/ rewrites a mutable ref to the
# repository URL and names the ref beside it, so the page does not ship a link
# the site's own lint treats as about to 404.
_MUTABLE_GITHUB = re.compile(
    r"https?://(?:"
    r"github\.com/(?P<owner>[\w.-]+)/(?P<repo>[\w.-]+)/(?:blob|tree|raw|blame|edit|commits)/"
    r"|raw\.githubusercontent\.com/(?P<rowner>[\w.-]+)/(?P<rrepo>[\w.-]+)/"
    r")(?P<ref>[^/\s\"']+)(?P<rest>/[^\"'\s]*)?"
)
_PERMANENT_REF = re.compile(
    r"^(?:main|master|HEAD|corpus-hub|[0-9a-f]{7,40}|v?\d+(?:\.\d+)*(?:[-.][0-9A-Za-z.]+)*)$"
)


def _scrub_github(text: str) -> str:
    def repl(match: re.Match) -> str:
        ref = match.group("ref")
        if _PERMANENT_REF.fullmatch(ref):
            return match.group(0)
        owner = match.group("owner") or match.group("rowner")
        repo = match.group("repo") or match.group("rrepo")
        rest = (match.group("rest") or "").lstrip("/")
        note = f"https://github.com/{owner}/{repo} (git ref {ref}"
        if rest:
            note += f", path {rest}"
        return note + ")"

    return _MUTABLE_GITHUB.sub(repl, text)


def _scrub_tree(value):
    if isinstance(value, str):
        return _scrub_github(value)
    if isinstance(value, list):
        return [_scrub_tree(item) for item in value]
    if isinstance(value, dict):
        return {key: _scrub_tree(item) for key, item in value.items()}
    return value


DATA_PATH = ROOT / "landing" / "math" / "data.json"
GRAPH_PATH = ROOT / "landing" / "math" / "graph.json"
SNIP_PATH = ROOT / "landing" / "math" / "snippets.json"
HTML_PATH = ROOT / "landing" / "math" / "index.html"
JSONL_PATH = ROOT / "tools" / "packs" / "math-formalization" / "records" / "entries.jsonl"
CACHE = pathlib.Path("/tmp/xerj-math-corpus")

PINS = {
    "mathlib": {
        "repo": "leanprover-community/mathlib4",
        "commit": "02a839bc624a28155c9f37ede1e7945c955633f4",
        "licence": "Apache-2.0",
        "role": "Lean declaration names and formalization status for the 100 theorems, the 1000+ theorems, the undergraduate list, and the overview.",
        "paths": ["docs/100.yaml", "docs/1000.yaml", "docs/undergrad.yaml", "docs/overview.yaml"],
    },
    "plus": {
        "repo": "1000-plus/1000-plus.github.io",
        "commit": "8e04b97dd24adc6e931be78a884da7e935bc8780",
        "licence": "Unlicense",
        "role": "MSC codes and Wikipedia titles, joined on the Wikidata key. The Lean status in these files is not used.",
        "paths": ["_data/msc.yml", "_thm/*.md"],
    },
    "formal": {
        "repo": "google-deepmind/formal-conjectures",
        "commit": "7efc6d1bc4e8a3ade51d63269ac108058fd6f3cc",
        "licence": "Apache-2.0",
        "role": "Statements of conjectures and textbook problems, with category, AMS, and formal_proof attributes.",
        "paths": ["FormalConjectures/**/*.lean"],
    },
}


class FetchError(RuntimeError):
    pass


def _get(url: str) -> bytes:
    req = urllib.request.Request(url, headers={"User-Agent": "xerj-math-corpus"})
    try:
        with urllib.request.urlopen(req, timeout=120) as resp:
            return resp.read()
    except urllib.error.URLError as exc:
        raise FetchError(f"{url}: {exc}") from exc


def _raw(repo: str, commit: str, path: str) -> str:
    url = f"https://raw.githubusercontent.com/{repo}/{commit}/{path}"
    return _get(url).decode("utf-8")


def _require_licence(text: str, needle: str, label: str):
    if needle not in text:
        raise FetchError(f"{label} licence file does not contain {needle!r}")


def fetch_mathlib() -> dict[str, str]:
    pin = PINS["mathlib"]
    _require_licence(_raw(pin["repo"], pin["commit"], "LICENSE"), "Apache License", pin["repo"])
    return {path: _raw(pin["repo"], pin["commit"], path) for path in pin["paths"]}


def fetch_plus() -> tuple[str, dict[str, str]]:
    pin = PINS["plus"]
    blob = _get(f"https://github.com/{pin['repo']}/archive/{pin['commit']}.tar.gz")
    msc = None
    theorems: dict[str, str] = {}
    licence = ""
    with tarfile.open(fileobj=io.BytesIO(blob), mode="r:gz") as tar:
        for member in tar.getmembers():
            if not member.isfile():
                continue
            name = member.name.split("/", 1)[-1]
            if name == "LICENSE":
                licence = tar.extractfile(member).read().decode("utf-8")
            elif name == "_data/msc.yml":
                msc = tar.extractfile(member).read().decode("utf-8")
            elif name.startswith("_thm/") and name.endswith(".md"):
                theorems[pathlib.PurePosixPath(name).stem] = (
                    tar.extractfile(member).read().decode("utf-8")
                )
    _require_licence(licence, "unencumbered", pin["repo"])
    if not msc or len(theorems) < 1000:
        raise FetchError(f"1000-plus archive missing msc.yml or theorems ({len(theorems)})")
    return msc, theorems


def _git_pin(dest: pathlib.Path, url: str, rev: str) -> pathlib.Path:
    commit_file = dest / ".pin"
    if commit_file.is_file() and commit_file.read_text().strip() == rev:
        return dest
    if dest.exists():
        subprocess.run(["rm", "-rf", str(dest)], check=True)
    dest.parent.mkdir(parents=True, exist_ok=True)
    subprocess.run(["git", "init", str(dest)], check=True)
    subprocess.run(["git", "-C", str(dest), "remote", "add", "origin", url], check=True)
    subprocess.run(["git", "-C", str(dest), "fetch", "--depth", "1", "origin", rev], check=True)
    subprocess.run(["git", "-C", str(dest), "checkout", "--detach", "FETCH_HEAD"], check=True)
    head = subprocess.check_output(["git", "-C", str(dest), "rev-parse", "HEAD"], text=True).strip()
    commit_file.write_text(rev if not rev.startswith("v") else head, encoding="utf-8")
    # Tags are stored as the tag name we asked for; commits as the sha.
    if rev.startswith("v"):
        commit_file.write_text(rev + "\n", encoding="utf-8")
    else:
        if head != rev:
            raise FetchError(f"{url} HEAD {head} != {rev}")
        commit_file.write_text(rev + "\n", encoding="utf-8")
    return dest


def fetch_mathlib_tree() -> pathlib.Path:
    pin = PINS["mathlib"]
    dest = CACHE / "mathlib4"
    commit_file = dest / ".pin"
    if commit_file.is_file() and commit_file.read_text().strip() == pin["commit"]:
        return dest
    if dest.exists():
        subprocess.run(["rm", "-rf", str(dest)], check=True)
    dest.parent.mkdir(parents=True, exist_ok=True)
    subprocess.run(["git", "init", str(dest)], check=True)
    subprocess.run(["git", "-C", str(dest), "remote", "add", "origin",
                    f"https://github.com/{pin['repo']}.git"], check=True)
    subprocess.run(["git", "-C", str(dest), "fetch", "--depth", "1", "origin", pin["commit"]],
                   check=True)
    subprocess.run(["git", "-C", str(dest), "checkout", "--detach", "FETCH_HEAD"], check=True)
    head = subprocess.check_output(["git", "-C", str(dest), "rev-parse", "HEAD"], text=True).strip()
    if head != pin["commit"]:
        raise FetchError(f"mathlib4 HEAD {head} != {pin['commit']}")
    commit_file.write_text(pin["commit"] + "\n", encoding="utf-8")
    return dest


def fetch_formal() -> pathlib.Path:
    pin = PINS["formal"]
    dest = CACHE / "formal-conjectures"
    commit_file = dest / ".pin"
    if commit_file.is_file() and commit_file.read_text().strip() == pin["commit"]:
        return dest
    if dest.exists():
        subprocess.run(["rm", "-rf", str(dest)], check=True)
    dest.parent.mkdir(parents=True, exist_ok=True)
    subprocess.run(["git", "init", str(dest)], check=True)
    subprocess.run(["git", "-C", str(dest), "remote", "add", "origin",
                    f"https://github.com/{pin['repo']}.git"], check=True)
    subprocess.run(["git", "-C", str(dest), "fetch", "--depth", "1", "origin", pin["commit"]],
                   check=True)
    subprocess.run(["git", "-C", str(dest), "checkout", "--detach", "FETCH_HEAD"], check=True)
    head = subprocess.check_output(["git", "-C", str(dest), "rev-parse", "HEAD"], text=True).strip()
    if head != pin["commit"]:
        raise FetchError(f"formal-conjectures HEAD {head} != {pin['commit']}")
    _require_licence((dest / "LICENSE").read_text(encoding="utf-8"), "Apache License", pin["repo"])
    commit_file.write_text(pin["commit"] + "\n", encoding="utf-8")
    return dest


def load_conjectures(root: pathlib.Path) -> tuple[list[dict], int]:
    base = root / "FormalConjectures"
    parsed: list[dict] = []
    tagged = 0
    short = []
    for path in sorted(base.rglob("*.lean")):
        text = path.read_text(encoding="utf-8")
        rel = path.relative_to(root).as_posix()
        n_cat = parse_lean.count_categories(text)
        if n_cat == 0:
            continue
        tagged += n_cat
        found = parse_lean.parse_file(text, rel)
        if len(found) < n_cat:
            short.append((rel, n_cat, len(found)))
        parsed.extend(found)
    if tagged and len(parsed) < int(tagged * 0.9):
        sample = "\n".join(f"  {p}: attributes {a}, parsed {b}" for p, a, b in short[:12])
        raise RuntimeError(
            f"parsed {len(parsed)} of {tagged} category attributes (below 90%)\n{sample}"
        )
    if short:
        print(f"note: {len(short)} files had a category attribute without a following theorem")
    return parsed, tagged


_PROVER_KEYS = {
    "lean", "metamath", "isabelle", "hol_light", "rocq", "coq", "mizar", "agda",
    "lean4", "hollight",
}


def _plus_header(text: str) -> str:
    kept = []
    for line in text.splitlines():
        key = line.split(":", 1)[0].strip()
        if key in _PROVER_KEYS and not line[:1].isspace():
            break
        kept.append(line)
    return "\n".join(kept)


def assemble(mathlib_files: dict[str, str], msc_text: str, plus_files: dict[str, str],
             conjectures: list[dict]) -> dict:
    hundred = yaml_subset.parse(mathlib_files["docs/100.yaml"])
    thousand = yaml_subset.parse(mathlib_files["docs/1000.yaml"])
    undergrad = yaml_subset.parse(mathlib_files["docs/undergrad.yaml"])
    overview = yaml_subset.parse(mathlib_files["docs/overview.yaml"])
    if len(hundred) != 100:
        raise RuntimeError(f"docs/100.yaml has {len(hundred)} entries, expected 100")
    if len(thousand) < 1000:
        raise RuntimeError(f"docs/1000.yaml has {len(thousand)} entries, expected at least 1000")
    msc_names = yaml_subset.parse(msc_text)
    if not isinstance(msc_names, dict) or "11" not in msc_names:
        raise RuntimeError("msc.yml did not parse as the top-level MSC name table")
    plus = {}
    for stem, text in plus_files.items():
        # Proof-assistant blocks below the header use folded comments and
        # multi-line flow sequences. MSC and Wikipedia sit above that, and
        # they are the only fields this build reads from 1000-plus.
        plus[stem] = yaml_subset.parse(_plus_header(text))
    kept = [item for item in conjectures if item["category"] not in ("test", "API")]
    entries = corpus.build(
        {name: {k: pin[k] for k in ("repo", "commit", "licence")} for name, pin in PINS.items()},
        hundred, thousand, undergrad, overview, kept, corpus.index_plus(plus),
    )
    counts = corpus.recount(entries)
    areas, unclassified = corpus.msc_rows(entries, msc_names)
    document = {
        "provenance": {
            "sources": [
                {k: PINS[name][k] for k in ("repo", "commit", "licence", "role", "paths")}
                for name in ("mathlib", "plus", "formal")
            ],
            "status_rules": corpus.STATUS_RULES,
            "skipped_formal_categories": ["test", "API"],
            "conjecture_attributes_parsed": len(conjectures),
            "conjecture_attributes_kept": len(kept),
        },
        "msc_names": msc_names,
        "counts": counts,
        "msc": areas,
        "unclassified": unclassified,
        "sections": corpus.section_rows(entries),
        "entries": entries,
    }
    return document


def _dump(path: pathlib.Path, obj) -> None:
    path.write_text(json.dumps(obj, ensure_ascii=False, sort_keys=True, separators=(",", ":")) + "\n",
                    encoding="utf-8")


def write_outputs(document: dict, built: tuple | None = None):
    if built is not None:
        graph, snippets = built
        document["graph_summary"] = {
            "note": graph["note"],
            "counts": graph["counts"],
            "max_depth": graph["max_depth"],
            "mathlib_commit": graph["mathlib_commit"],
            "formal_commit": graph["formal_commit"],
            "lean_tag": graph["lean_tag"],
            "lean_commit": graph["lean_commit"],
            "batteries_commit": graph["batteries_commit"],
        }
        _dump(GRAPH_PATH, _scrub_tree(graph))
        _dump(SNIP_PATH, _scrub_tree(snippets))
    DATA_PATH.parent.mkdir(parents=True, exist_ok=True)
    JSONL_PATH.parent.mkdir(parents=True, exist_ok=True)
    published = _scrub_tree(document)
    payload = json.dumps(published, ensure_ascii=False, sort_keys=True, separators=(",", ":"))
    DATA_PATH.write_text(payload + "\n", encoding="utf-8")
    lines = []
    for entry in document["entries"]:
        lines.append(json.dumps(corpus.pack_record(entry), ensure_ascii=False,
                                sort_keys=True, separators=(",", ":")))
    JSONL_PATH.write_text("\n".join(lines) + "\n", encoding="utf-8")
    # fix_heads dates an untracked page from mtime, so the file has to exist
    # before the head pass. `updated` in pagedata is what the head actually emits.
    raw = page.render(published)
    HTML_PATH.write_text(raw, encoding="utf-8")
    HTML_PATH.write_text(page.finalize(raw, HTML_PATH), encoding="utf-8")


def check():
    document = json.loads(DATA_PATH.read_text(encoding="utf-8"))
    entries = document["entries"]
    counts = corpus.recount(entries)
    if counts != document["counts"]:
        raise SystemExit("census in data.json does not match the entries")
    areas, unclassified = corpus.msc_rows(entries, document["msc_names"])
    if areas != document["msc"] or unclassified != document["unclassified"]:
        raise SystemExit("MSC rows in data.json do not match the entries")
    if corpus.section_rows(entries) != document["sections"]:
        raise SystemExit("section rows in data.json do not match the entries")
    rendered = page.finalize(page.render(document), HTML_PATH)
    if rendered != HTML_PATH.read_text(encoding="utf-8"):
        raise SystemExit("landing/math/index.html is not the render of data.json")
    ids = []
    for line in JSONL_PATH.read_text(encoding="utf-8").splitlines():
        if line:
            ids.append(json.loads(line)["id"])
    if ids != [entry["id"] for entry in entries]:
        raise SystemExit("entries.jsonl ids do not match data.json")
    for needle in (page.MISSION, page.VISION, page.DIFFERENTIATOR):
        if needle not in rendered:
            raise SystemExit(f"page is missing {needle!r}")
    summary = document.get("graph_summary")
    if not summary:
        raise SystemExit("data.json has no graph_summary")
    graph = json.loads(GRAPH_PATH.read_text(encoding="utf-8"))
    if graph.get("counts") != summary["counts"] or graph.get("note") != summary["note"]:
        raise SystemExit("graph.json does not match graph_summary")
    axiom_names = {a["name"] for a in graph["axioms"]}
    if axiom_names != {"Quot.sound", "propext", "Classical.choice"}:
        raise SystemExit(f"axiom layer is {axiom_names}")
    ids = [c["id"] for c in graph["concepts"]]
    if len(ids) != len(set(ids)) or set(ids) != {e["id"] for e in entries}:
        raise SystemExit("graph concepts are not exactly the corpus entries")
    for concept in graph["concepts"]:
        spine = concept.get("spine") or []
        if concept["unknown"] or not concept.get("elaborated"):
            if spine:
                raise SystemExit(f"{concept['id']} is unelaborated but has a spine")
            continue
        if not concept.get("axioms"):
            if concept["depth"] != 0:
                raise SystemExit(f"{concept['id']} has no kernel axiom but depth {concept['depth']}")
            continue
        if spine and spine[0].get("axiom"):
            if spine[0]["name"] not in axiom_names:
                raise SystemExit(f"{concept['id']} spine starts at {spine[0]['name']}")
            if concept["depth"] != len(spine) - 1:
                raise SystemExit(f"{concept['id']} depth disagrees with its spine")
        elif concept["depth"] != max(0, len(spine) - 1):
            raise SystemExit(f"{concept['id']} depth disagrees with its partial spine")
    snippets = json.loads(SNIP_PATH.read_text(encoding="utf-8"))
    if not set(snippets) <= set(ids):
        raise SystemExit("a snippet exists for an unknown concept id")
    print(f"ok  {counts['entries']} entries  " +
          "  ".join(f"{name}={counts['by_status'][name]}" for name in corpus.STATUSES))
    return counts


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--check", action="store_true",
                        help="reload committed outputs and check them against each other")
    args = parser.parse_args(argv)
    if args.check:
        check()
        return 0
    print("fetch mathlib lists")
    mathlib_files = fetch_mathlib()
    print("fetch 1000-plus")
    msc_text, plus_files = fetch_plus()
    print(f"  {len(plus_files)} theorem files")
    print("fetch formal-conjectures")
    formal_root = fetch_formal()
    conjectures, tagged = load_conjectures(formal_root)
    print(f"  {len(conjectures)} category attributes parsed, {tagged} counted")
    document = assemble(mathlib_files, msc_text, plus_files, conjectures)
    print("declaration graph")
    mathlib_tree = fetch_mathlib_tree()
    toolchain = (mathlib_tree / "lean-toolchain").read_text(encoding="utf-8").strip()
    if not toolchain.startswith("leanprover/lean4:"):
        raise FetchError(f"unexpected lean-toolchain {toolchain}")
    tag = toolchain.split(":", 1)[1]
    manifest = json.loads((mathlib_tree / "lake-manifest.json").read_text(encoding="utf-8"))
    batteries_rev = next(p["rev"] for p in manifest["packages"] if p["name"] == "batteries")
    lean_root = _git_pin(CACHE / "lean4", "https://github.com/leanprover/lean4.git", tag)
    batteries_root = _git_pin(
        CACHE / "batteries", "https://github.com/leanprover-community/batteries.git", batteries_rev)
    built = graphmod.build(
        document["entries"], mathlib_tree, formal_root, lean_root, batteries_root,
        document["msc_names"])
    env_path = ROOT / "landing" / "math" / "environment.json"
    if env_path.exists():
        env = json.loads(env_path.read_text(encoding="utf-8"))
        graph, snippets = built
        graph = real_graph.apply(graph, document["entries"], env)
        for entry in document["entries"]:
            sn = snippets.get(entry["id"])
            if sn and sn.get("path"):
                entry["lean_module"] = sn["path"]
        built = (graph, snippets)
        print(f"  olean overlay {graph['counts']}")
    print(f"  {built[0]['counts']}")
    write_outputs(document, built)
    counts = document["counts"]
    print(f"wrote {counts['entries']} entries")
    for kind, total in counts["by_kind"].items():
        row = counts["by_kind_status"][kind]
        print(f"  {kind:12} {total:5}  " +
              "  ".join(f"{name}={row[name]}" for name in corpus.STATUSES))
    print("  status     " + "  ".join(f"{name}={counts['by_status'][name]}" for name in corpus.STATUSES))
    print(f"  unclassified msc {document['unclassified']}")
    return 0


if __name__ == "__main__":
    try:
        raise SystemExit(main())
    except (FetchError, subprocess.CalledProcessError, RuntimeError, yaml_subset.YamlError) as exc:
        print(f"error: {exc}", file=sys.stderr)
        raise SystemExit(1)
