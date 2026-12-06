#!/usr/bin/env python3
"""Literature-to-Lean alignment over a Mathlib declaration catalog.

Three evidence types are emitted, and nothing else:

* ``docstring_citation`` — a Wikipedia, Wikidata, arXiv, Stacks, nLab, or
  "100 theorems" reference copied out of a declaration docstring, or out of a
  module docstring that also names that declaration. ``evidence_quote`` is a
  verbatim substring of that docstring. A URL is recorded only when that URL
  is itself a substring.
* ``curated_tag`` — either an alias from ``curated_tags.json`` whose phrase
  occurs in the declaration or module docstring and whose declaration is in
  the catalog, or a Mathlib cross-reference attribute (``@[wikidata]``,
  ``@[stacks]``, …) dumped from the environment. Attribute URLs are rebuilt
  with the scheme in ``Mathlib.CrossRef.Database.url`` (see
  ``Mathlib/Tactic/CrossRefAttribute.lean``). An attribute whose database is
  not in that scheme gets no URL.
* ``name_match_candidate`` — a declaration name matched a pattern in
  ``msc2020_topics.json``. These are candidates. They have no URL.

Counts in the summary are the number of records written and the number of
distinct declarations. Unmatched curated entries are listed and not emitted.
"""

from __future__ import annotations

import argparse
import json
import re
import sys
from collections import defaultdict
from pathlib import Path

EVIDENCE_TYPES = ("docstring_citation", "curated_tag", "name_match_candidate")

# Confidence is fixed per evidence type so a reader can tell them apart
# without trusting a free-form score. Module-scoped citations are lower than
# a citation sitting on the declaration itself.
CONFIDENCE = {
    "docstring_citation": 0.95,
    "docstring_citation_module": 0.80,
    "curated_tag": 0.90,
    "curated_tag_attribute": 0.97,
    "name_match_candidate": 0.35,
}

_URL = re.compile(r"https?://[^\s<>()\[\]\"']+")
_ARXIV_BARE = re.compile(r"\barXiv:\s*(\d{4}\.\d{4,5})(v\d+)?", re.IGNORECASE)
_WIKIDATA_BARE = re.compile(r"\bWikidata\s+(Q\d+)\b")
_LINK = re.compile(r"\[([^\]]+)\]\((https?://[^)\s]+)\)")
_BOLD = re.compile(r"\*\*([^*]{12,160})\*\*")
_THEOREM_WORD = re.compile(
    r"\b(theorem|lemma|inequality|identity|formula|criterion|law|conjecture)\b",
    re.IGNORECASE,
)

_SITE_RULES = (
    ("wikipedia", re.compile(r"https?://(?:[a-z0-9-]+\.)?wikipedia\.org/", re.I)),
    ("wikidata", re.compile(r"https?://(?:www\.)?wikidata\.org/", re.I)),
    ("arxiv", re.compile(r"https?://arxiv\.org/", re.I)),
    ("stacks", re.compile(r"https?://stacks\.math\.columbia\.edu/", re.I)),
    ("nlab", re.compile(r"https?://ncatlab\.org/nlab/", re.I)),
    (
        "hundred_theorems",
        re.compile(r"https?://(?:www\.)?cs\.ru\.nl/~freek/100/", re.I),
    ),
)


def fold_dashes(text: str) -> str:
    """Map typographic dashes to ASCII hyphen without changing indexes."""
    return text.replace("\u2013", "-").replace("\u2014", "-").replace("\u2212", "-")


def classify_url(url: str) -> str | None:
    for name, pat in _SITE_RULES:
        if pat.search(url):
            return name
    return None


def clean_url(raw: str) -> str:
    return raw.rstrip(".,;:]")


def cross_ref_url(database: str, tag: str) -> str | None:
    """The URL ``Mathlib.CrossRef.Database.url`` builds for this id.

    π-Base is omitted: the dump stores the database but not the topic
    subdomain, and guessing it would invent a host.
    """
    if not tag or any(c.isspace() for c in tag):
        return None
    if database == "wikidata":
        if not re.fullmatch(r"Q\d+", tag):
            return None
        return f"https://www.wikidata.org/wiki/{tag}"
    if database == "stacks":
        if not re.fullmatch(r"[0-9A-Z]{4}", tag):
            return None
        return f"https://stacks.math.columbia.edu/tag/{tag}"
    if database == "kerodon":
        if not re.fullmatch(r"[0-9A-Z]{4}", tag):
            return None
        return f"https://kerodon.net/tag/{tag}"
    if database == "dlmf":
        if not re.fullmatch(r"[0-9A-Za-z.]+", tag):
            return None
        return f"https://dlmf.nist.gov/{tag}"
    if database == "lmfdb":
        if not re.fullmatch(r"[0-9A-Za-z._/-]+", tag):
            return None
        return f"https://www.lmfdb.org/knowledge/show/{tag}"
    if database == "oeis":
        if not re.fullmatch(r"A\d+", tag):
            return None
        return f"https://oeis.org/{tag}"
    return None


def _citation(decl, module, source, ref, url, quote, scope, confidence):
    return {
        "decl": decl,
        "module": module,
        "evidence_type": "docstring_citation",
        "confidence": confidence,
        "source": source,
        "ref": ref,
        "url": url,
        "evidence_quote": quote,
        "doc_scope": scope,
    }


def citations_in_text(text: str, decl: str, module: str, scope: str) -> list[dict]:
    """Explicit literature references inside one docstring. No other text."""
    if not text:
        return []
    confidence = (
        CONFIDENCE["docstring_citation"]
        if scope == "declaration"
        else CONFIDENCE["docstring_citation_module"]
    )
    out = []
    seen = set()

    def add(source, ref, url, quote):
        key = (source, ref, url)
        if key in seen:
            return
        if quote not in text:
            return
        if url is not None and url not in text:
            return
        seen.add(key)
        out.append(_citation(decl, module, source, ref, url, quote, scope, confidence))

    for match in _LINK.finditer(text):
        title, url = match.group(1).strip(), clean_url(match.group(2))
        # The cleaned URL must still occur verbatim. If stripping punctuation
        # ate a real character, keep the raw match instead.
        if url not in text:
            url = match.group(2)
        source = classify_url(url)
        if source is None:
            continue
        add(source, title or url, url, url)

    for match in _URL.finditer(text):
        url = clean_url(match.group(0))
        if url not in text:
            url = match.group(0)
        source = classify_url(url)
        if source is None:
            continue
        add(source, url, url, url)

    for match in _ARXIV_BARE.finditer(text):
        ref = "arXiv:" + match.group(1) + (match.group(2) or "")
        add("arxiv", ref, None, match.group(0))

    for match in _WIKIDATA_BARE.finditer(text):
        add("wikidata", match.group(1), None, match.group(0))

    if re.search(r"\b100 theorems\b", text, re.I) or re.search(
        r"\bFreek(?:'s| Wiedijk)", text
    ):
        m = re.search(r"\b100 theorems\b", text, re.I) or re.search(
            r"\bFreek(?:'s| Wiedijk)[^.\n]{0,40}", text
        )
        if m:
            add("hundred_theorems", m.group(0), None, m.group(0))
    return out


def module_name_citations(module_doc: str, records: list[dict]) -> list[dict]:
    """Bold theorem-like phrases in a module docstring, attached only to a
    declaration in that module whose own docstring contains the same phrase."""
    if not module_doc:
        return []
    out = []
    for match in _BOLD.finditer(module_doc):
        phrase = match.group(1).strip()
        if not _THEOREM_WORD.search(phrase):
            continue
        if phrase not in module_doc:
            continue
        for rec in records:
            doc = rec["docstring"]
            if phrase not in doc:
                continue
            out.append(
                _citation(
                    rec["name"],
                    rec["module"],
                    "module_docstring_name",
                    phrase,
                    None,
                    phrase,
                    "module",
                    CONFIDENCE["docstring_citation_module"],
                )
            )
    return out


def curated_hits(rec: dict, module_doc: str, entry: dict) -> dict | None:
    alias = entry["alias"]
    blob_parts = [(rec["docstring"], "declaration"), (module_doc, "module")]
    folded_alias = fold_dashes(alias)
    for text, scope in blob_parts:
        if not text:
            continue
        folded = fold_dashes(text)
        m = re.search(re.escape(folded_alias), folded, re.IGNORECASE)
        if not m:
            continue
        quote = text[m.start() : m.end()]
        if fold_dashes(quote).lower() != folded_alias.lower():
            continue
        if quote not in text:
            continue
        return {
            "decl": rec["name"],
            "module": rec["module"],
            "evidence_type": "curated_tag",
            "confidence": CONFIDENCE["curated_tag"],
            "source": "curated_alias",
            "ref": alias,
            "url": None,
            "evidence_quote": quote,
            "doc_scope": scope,
            "topic": entry.get("topic", ""),
        }
    return None


def attribute_hit(rec: dict, ref: dict) -> dict | None:
    database = ref.get("database") or ""
    tag = ref.get("tag") or ""
    if not tag:
        return None
    url = cross_ref_url(database, tag)
    return {
        "decl": rec["name"],
        "module": rec["module"],
        "evidence_type": "curated_tag",
        "confidence": CONFIDENCE["curated_tag_attribute"],
        "source": f"mathlib_{database}",
        "ref": tag,
        "url": url,
        "evidence_quote": tag,
        "doc_scope": "attribute",
        "comment": ref.get("comment") or "",
    }


def compile_topics(topics: list[dict]) -> list[dict]:
    compiled = []
    for topic in topics:
        compiled.append(
            {
                "code": topic["code"],
                "title": topic["title"],
                "name": re.compile(topic["name"]),
            }
        )
    return compiled


def name_matches(rec: dict, topics: list[dict]) -> list[dict]:
    out = []
    for topic in topics:
        if topic["name"].search(rec["name"]):
            out.append(
                {
                    "decl": rec["name"],
                    "module": rec["module"],
                    "evidence_type": "name_match_candidate",
                    "confidence": CONFIDENCE["name_match_candidate"],
                    "source": "msc2020",
                    "ref": topic["code"],
                    "url": None,
                    "evidence_quote": rec["name"],
                    "doc_scope": "name",
                    "topic": topic["title"],
                }
            )
    return out


def iter_jsonl(path: Path):
    if path.is_dir():
        files = sorted(path.glob("*.jsonl"))
    else:
        files = [path]
    for fp in files:
        with fp.open(encoding="utf-8") as handle:
            for line_no, line in enumerate(handle, 1):
                line = line.strip()
                if not line:
                    continue
                try:
                    yield json.loads(line)
                except json.JSONDecodeError as exc:
                    raise SystemExit(f"{fp}:{line_no}: {exc}") from exc


def load_module_docs(path: Path | None) -> dict[str, str]:
    docs: dict[str, str] = {}
    if path is None or not path.exists():
        return docs
    for row in iter_jsonl(path):
        module = row.get("module")
        text = row.get("docstring") or ""
        if module and text:
            docs[module] = text
    return docs


def load_cross_refs(path: Path | None) -> dict[str, list[dict]]:
    refs: dict[str, list[dict]] = defaultdict(list)
    if path is None or not path.exists():
        return refs
    for row in iter_jsonl(path):
        decl = row.get("decl")
        if decl:
            refs[decl].append(row)
    return refs


def load_curated(path: Path) -> list[dict]:
    data = json.loads(path.read_text(encoding="utf-8"))
    if not isinstance(data, list):
        raise SystemExit(f"{path}: curated tags must be a JSON array")
    for entry in data:
        if "decl" not in entry or "alias" not in entry:
            raise SystemExit(f"{path}: each curated tag needs decl and alias")
    return data


def align(records, module_docs, curated, topics, cross_refs) -> tuple[list[dict], dict]:
    by_module: dict[str, list[dict]] = defaultdict(list)
    by_name: dict[str, dict] = {}
    for rec in records:
        by_module[rec["module"]].append(rec)
        by_name[rec["name"]] = rec

    alignments: list[dict] = []
    seen = set()

    def push(row: dict) -> None:
        key = (
            row["decl"],
            row["evidence_type"],
            row["source"],
            row["ref"],
            row.get("url"),
        )
        if key in seen:
            return
        seen.add(key)
        alignments.append(row)

    for rec in records:
        doc = rec["docstring"]
        module = rec["module"]
        for row in citations_in_text(doc, rec["name"], module, "declaration"):
            push(row)
        module_doc = module_docs.get(module, "")
        # A module-level URL is attached only when this declaration is named
        # in that docstring. The short name must be at least 6 characters so
        # `Add` or `Eq` does not attach a module citation to everything.
        if module_doc:
            short = rec["name"].rsplit(".", 1)[-1]
            named = rec["name"] in module_doc or (
                len(short) >= 6 and re.search(rf"\b{re.escape(short)}\b", module_doc)
            )
            if named:
                for row in citations_in_text(
                    module_doc, rec["name"], module, "module"
                ):
                    push(row)
        for row in name_matches(rec, topics):
            push(row)
        for ref in cross_refs.get(rec["name"], []):
            hit = attribute_hit(rec, ref)
            if hit is not None:
                push(hit)

    for module, group in by_module.items():
        for row in module_name_citations(module_docs.get(module, ""), group):
            push(row)

    curated_unmatched = []
    curated_emitted = 0
    for entry in curated:
        rec = by_name.get(entry["decl"])
        if rec is None:
            curated_unmatched.append(
                {"decl": entry["decl"], "alias": entry["alias"], "reason": "decl_not_in_catalog"}
            )
            continue
        hit = curated_hits(rec, module_docs.get(rec["module"], ""), entry)
        if hit is None:
            curated_unmatched.append(
                {
                    "decl": entry["decl"],
                    "alias": entry["alias"],
                    "reason": "alias_not_in_docstring",
                }
            )
            continue
        push(hit)
        curated_emitted += 1

    by_type_records: dict[str, int] = {k: 0 for k in EVIDENCE_TYPES}
    by_type_decls: dict[str, set] = {k: set() for k in EVIDENCE_TYPES}
    by_source: dict[str, int] = defaultdict(int)
    for row in alignments:
        by_type_records[row["evidence_type"]] += 1
        by_type_decls[row["evidence_type"]].add(row["decl"])
        by_source[row["source"]] += 1

    summary = {
        "declarations": len(records),
        "alignment_records": len(alignments),
        "by_evidence_type": {
            kind: {
                "records": by_type_records[kind],
                "declarations": len(by_type_decls[kind]),
            }
            for kind in EVIDENCE_TYPES
        },
        "by_source": dict(sorted(by_source.items())),
        "curated_entries": len(curated),
        "curated_emitted": curated_emitted,
        "curated_unmatched": curated_unmatched,
    }
    return alignments, summary


def audit_row(row: dict, rec: dict, module_doc: str, cross_refs_for_decl: list[dict]) -> list[str]:
    """Independent checks used by the tests. Returns a list of problems."""
    problems = []
    if row["evidence_type"] not in EVIDENCE_TYPES:
        problems.append("bad evidence_type")
        return problems
    quote = row.get("evidence_quote") or ""
    url = row.get("url")
    kind = row["evidence_type"]
    if kind == "docstring_citation":
        blob = rec["docstring"] if row["doc_scope"] == "declaration" else module_doc
        if quote not in (blob or ""):
            problems.append("citation quote is not in the docstring")
        if url is not None and url not in (blob or ""):
            problems.append("citation url is not in the docstring")
        if row["confidence"] not in (
            CONFIDENCE["docstring_citation"],
            CONFIDENCE["docstring_citation_module"],
        ):
            problems.append("citation confidence is not one of the fixed values")
    elif kind == "curated_tag":
        if row["source"] == "curated_alias":
            blob = (rec["docstring"] or "") + "\n" + (module_doc or "")
            if quote not in blob and fold_dashes(quote) not in fold_dashes(blob):
                problems.append("curated quote is not in a docstring")
            if url is not None:
                problems.append("curated alias invented a url")
            if row["confidence"] != CONFIDENCE["curated_tag"]:
                problems.append("curated alias confidence")
        elif row["source"].startswith("mathlib_"):
            database = row["source"][len("mathlib_") :]
            known = {r.get("tag") for r in cross_refs_for_decl if r.get("database") == database}
            if row["ref"] not in known:
                problems.append("attribute tag was not in the cross-ref dump")
            expect = cross_ref_url(database, row["ref"])
            if url != expect:
                problems.append("attribute url does not match Database.url")
            if row["confidence"] != CONFIDENCE["curated_tag_attribute"]:
                problems.append("attribute confidence")
        else:
            problems.append("unknown curated source")
    else:
        if url is not None:
            problems.append("name match invented a url")
        if row["evidence_quote"] != rec["name"]:
            problems.append("name match quote is not the declaration name")
        if row["confidence"] != CONFIDENCE["name_match_candidate"]:
            problems.append("name match confidence")
        if row["confidence"] >= CONFIDENCE["docstring_citation_module"]:
            problems.append("name match confidence overlaps a citation")
    return problems


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--records", type=Path, required=True)
    parser.add_argument("--modules", type=Path)
    parser.add_argument("--cross-refs", type=Path)
    parser.add_argument("--curated", type=Path, required=True)
    parser.add_argument("--msc", type=Path, required=True)
    parser.add_argument("--out", type=Path, required=True)
    parser.add_argument("--summary", type=Path, required=True)
    args = parser.parse_args(argv)

    compact = []
    for row in iter_jsonl(args.records):
        name = row.get("name")
        module = row.get("module")
        if not name or not module:
            continue
        compact.append(
            {
                "name": name,
                "module": module,
                "docstring": row.get("docstring") or "",
            }
        )
    module_docs = load_module_docs(args.modules)
    cross_refs = load_cross_refs(args.cross_refs)
    curated = load_curated(args.curated)
    topics = compile_topics(json.loads(args.msc.read_text(encoding="utf-8")))
    alignments, summary = align(compact, module_docs, curated, topics, cross_refs)
    args.out.parent.mkdir(parents=True, exist_ok=True)
    with args.out.open("w", encoding="utf-8") as handle:
        for row in alignments:
            handle.write(json.dumps(row, ensure_ascii=False, sort_keys=True) + "\n")
    args.summary.parent.mkdir(parents=True, exist_ok=True)
    args.summary.write_text(
        json.dumps(summary, ensure_ascii=False, indent=2, sort_keys=True) + "\n",
        encoding="utf-8",
    )
    counts = summary["by_evidence_type"]
    print(
        "alignments",
        summary["alignment_records"],
        "declarations",
        summary["declarations"],
    )
    for kind in EVIDENCE_TYPES:
        cell = counts[kind]
        print(f"  {kind}: records={cell['records']} declarations={cell['declarations']}")
    print(
        "curated",
        f"emitted={summary['curated_emitted']}",
        f"unmatched={len(summary['curated_unmatched'])}",
    )
    return 0


if __name__ == "__main__":
    sys.exit(main())
