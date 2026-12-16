"""Shard integrity, MSC exact-match rule, matcher determinism, status separation.

The nLab fixtures below are markup examples for the parser. Counts and the
Yoneda / Heyting checks read the committed shards, which were built from
ncatlab/nlab-content.
"""

from __future__ import annotations

import gzip
import hashlib
import json
import tempfile
import unittest
from pathlib import Path

import sys

ROOT = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(ROOT))

from ingest_nlab import main as ingest_main  # noqa: E402
from lean_lib import (  # noqa: E402
    Index,
    candidate_record,
    extract_decls,
    retrieval_metrics,
    verified_record,
)
from nlab_lib import choose_msc_code, load_msc_index, parse_page  # noqa: E402

REPO = ROOT.parents[1]
NLAB = REPO / "data" / "math-corpus" / "nlab-full"
CANDIDATES = REPO / "data" / "math-corpus" / "candidate-matches"
VERIFIED = REPO / "data" / "math-corpus" / "verified-formalizations"

REQUIRED = {
    "categories",
    "extracted_named_results",
    "has_theorem_or_prop",
    "id",
    "links",
    "msc_guess",
    "page_id",
    "source_commit",
    "summary_excerpt",
    "tags",
    "title",
    "url",
}


def _read_gz(path: Path) -> list[dict]:
    with gzip.open(path, "rt", encoding="utf-8") as handle:
        return [json.loads(line) for line in handle if line.strip()]


def _all_records(directory: Path) -> list[dict]:
    manifest = json.loads((directory / "manifest.json").read_text(encoding="utf-8"))
    rows: list[dict] = []
    for shard in manifest["shards"]:
        rows.extend(_read_gz(directory / shard["file"]))
    return rows, manifest


class MscRuleTest(unittest.TestCase):
    def test_branch_wins_and_specific_conflict_is_null(self) -> None:
        self.assertEqual(choose_msc_code({"14-XX", "14A10"}), "14-XX")
        self.assertIsNone(choose_msc_code({"11R32", "11S20"}))
        self.assertEqual(choose_msc_code({"03Cxx", "03C99"}), "03Cxx")
        self.assertIsNone(choose_msc_code(set()))

    def test_only_exact_category_text_maps(self) -> None:
        raw = (
            "code\ttext\tdescription\n"
            '"14-XX"\t"Algebraic geometry"\t"Algebraic geometry"\n'
            '"11R32"\t"Galois theory"\t"Galois theory"\n'
            '"11S20"\t"Galois theory"\t"Galois theory"\n'
        ).encode("latin-1")
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp) / "msc.csv"
            path.write_bytes(raw)
            index, digest = load_msc_index(path)
        self.assertEqual(digest, hashlib.sha256(raw).hexdigest())
        page = (
            "category: algebraic geometry, people\n"
            "[[algebraic geometry]] is not a guess from prose.\n"
        )
        record = parse_page(
            "noetherian scheme",
            page,
            "1",
            msc_index=index,
            source_repo="https://github.com/ncatlab/nlab-content",
            source_commit="abc",
        )
        self.assertEqual(record["msc_guess"], "14-XX")
        self.assertEqual(record["msc_from_tags"], ["algebraic geometry"])
        conflict = parse_page(
            "Galois theory",
            "category: Galois theory\n",
            "2",
            msc_index=index,
            source_repo="https://github.com/ncatlab/nlab-content",
            source_commit="abc",
        )
        self.assertIsNone(conflict["msc_guess"])
        untouched = parse_page(
            "people",
            "category: people\nA person.\n",
            "3",
            msc_index=index,
            source_repo="https://github.com/ncatlab/nlab-content",
            source_commit="abc",
        )
        self.assertIsNone(untouched["msc_guess"])


class ParserTest(unittest.TestCase):
    def test_links_results_and_excerpt_come_from_the_markup(self) -> None:
        text = """
[[!redirects Example lemma alias]]
category: algebraic geometry

## Idea

The **example lemma** links to [[Yoneda lemma|Yoneda]] and [[adjoint functor]].

+-- {: .num_theorem #ExampleThm}
###### Theorem
=--

\\begin{proposition}[Named prop]\\label{PropOne}
A statement.
\\end{proposition}
"""
        record = parse_page(
            "Example lemma",
            text,
            "9",
            source_repo="https://github.com/ncatlab/nlab-content",
            source_commit="abc",
        )
        self.assertEqual(record["id"], "Example+lemma")
        self.assertEqual(record["url"], "https://ncatlab.org/nlab/show/Example+lemma")
        self.assertEqual(record["aliases"], ["Example lemma alias"])
        self.assertIn("Yoneda lemma", record["links"])
        self.assertIn("adjoint functor", record["links"])
        self.assertNotIn("Example lemma", record["links"])
        self.assertNotIn("[[", record["summary_excerpt"])
        self.assertIn("example lemma", record["summary_excerpt"].lower())
        kinds = {item["kind"] for item in record["extracted_named_results"]}
        self.assertIn("theorem", kinds)
        self.assertIn("proposition", kinds)
        anchors = {item["anchor"] for item in record["extracted_named_results"]}
        self.assertIn("ExampleThm", anchors)
        self.assertIn("PropOne", anchors)
        self.assertTrue(record["has_theorem_or_prop"])


class IngestRefusalTest(unittest.TestCase):
    def test_missing_source_writes_nothing(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            out = Path(tmp) / "out"
            code = ingest_main(["--source", str(Path(tmp) / "missing"), "--out", str(out)])
            self.assertEqual(code, 2)
            self.assertFalse(out.exists())
            self.assertFalse(Path(str(out) + ".partial").exists())

    def test_source_without_git_head_writes_nothing(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            source = Path(tmp) / "src"
            (source / "pages").mkdir(parents=True)
            out = Path(tmp) / "out"
            with self.assertRaises(SystemExit):
                ingest_main(["--source", str(source), "--out", str(out)])
            self.assertFalse(out.exists())
            self.assertFalse(list(Path(tmp).glob("*.partial")))


class NlabShardTest(unittest.TestCase):
    def test_manifest_reconciles_and_known_pages_are_real(self) -> None:
        rows, manifest = _all_records(NLAB)
        self.assertEqual(manifest["source_repo"], "https://github.com/ncatlab/nlab-content")
        self.assertEqual(manifest["source_commit"], "f7cdb64eafdabc8fa38ea6d2224492e1c0aa4ea7")
        self.assertIn("Revision ID: 237089", manifest["source_commit_message"])
        self.assertEqual(manifest["page_count"], len(rows))
        self.assertEqual(
            manifest["extracted_named_result_count"],
            sum(len(row["extracted_named_results"]) for row in rows),
        )
        self.assertEqual(manifest["cross_link_count"], sum(len(row["links"]) for row in rows))
        self.assertEqual(sum(shard["pages"] for shard in manifest["shards"]), len(rows))
        ids = [row["id"] for row in rows]
        self.assertEqual(ids, sorted(ids))
        self.assertEqual(len(ids), len(set(ids)))
        tag_map = {
            item["tag"]: item["code"]
            for item in json.loads((NLAB / "msc-tag-map.json").read_text(encoding="utf-8"))["matches"]
        }
        for shard in manifest["shards"]:
            payload = (NLAB / shard["file"]).read_bytes()
            self.assertEqual(hashlib.sha256(payload).hexdigest(), shard["sha256"])
            self.assertEqual(shard["bytes"], len(payload))
        for row in rows:
            self.assertTrue(REQUIRED <= row.keys())
            self.assertTrue(row["url"].startswith("https://ncatlab.org/nlab/show/"))
            self.assertEqual(row["source_commit"], manifest["source_commit"])
            self.assertNotIn("[[", row["summary_excerpt"])
            if row["msc_guess"] is None:
                continue
            mapped = [tag_map[tag] for tag in row["categories"] if tag in tag_map]
            self.assertEqual(len(set(mapped)), 1)
            self.assertEqual(row["msc_guess"], mapped[0])
        yoneda = next(row for row in rows if row["page_id"] == "466")
        self.assertEqual(yoneda["title"], "Yoneda lemma")
        self.assertEqual(yoneda["url"], "https://ncatlab.org/nlab/show/Yoneda+lemma")
        self.assertIn("representable presheaf", yoneda["summary_excerpt"])
        self.assertTrue(any(item["anchor"] == "YonedaLemma" for item in yoneda["extracted_named_results"]))
        heyting = next(row for row in rows if row["title"] == "Heyting field")
        self.assertEqual(heyting["page_id"], "25000")
        self.assertTrue(heyting["has_theorem_or_prop"])
        self.assertTrue(any(item["anchor"] == "TheDefinition" for item in heyting["extracted_named_results"]))
        self.assertGreater(manifest["page_count"], 20000)
        self.assertGreater(manifest["extracted_named_result_count"], 0)
        self.assertGreater(manifest["cross_link_count"], 0)


class MatcherTest(unittest.TestCase):
    SNIPPET = """
/-- **Pythagorean theorem** -/
theorem pythagorean : True := trivial

/-- something else -/
theorem unrelated_fact : True := trivial

@[wikidata Q1]
theorem tagged : True := trivial

namespace Rat
/-- **Denumerability of the Rational Numbers** -/
instance instDenumerable : True := trivial
end Rat

alias thales_theorem := pythagorean

@[simp] lemma inline_lemma : True := trivial
"""

    def test_rank_is_deterministic_and_citation_is_optional(self) -> None:
        decls, _module = extract_decls(self.SNIPPET, "Fixture.lean")
        found = {decl.full_name for decl in decls}
        self.assertIn("Rat.instDenumerable", found)
        self.assertIn("thales_theorem", found)
        self.assertIn("inline_lemma", found)
        index = Index(decls)
        first = index.rank("Pythagorean theorem", use_citation=False, limit=5)
        second = index.rank("Pythagorean theorem", use_citation=False, limit=5)
        self.assertEqual(first, second)
        self.assertEqual(first[0]["lean_name"], "pythagorean")
        self.assertEqual(first[0]["signals"]["citation"], 0.0)
        cited = index.rank("unrelated title zz", use_citation=True, qids={"Q1"}, limit=5)
        quiet = index.rank("unrelated title zz", use_citation=False, qids={"Q1"}, limit=5)
        cited_names = {item["lean_name"]: item for item in cited}
        self.assertEqual(cited_names["tagged"]["signals"]["citation"], 1.0)
        self.assertGreater(cited_names["tagged"]["score"], 0)
        self.assertTrue(all(item["signals"]["citation"] == 0.0 for item in quiet))

    def test_metric_definitions(self) -> None:
        metrics = retrieval_metrics(
            [
                (["pythagorean", "other"], ["pythagorean"]),
                (["nope"], ["pythagorean"]),
            ]
        )
        self.assertEqual(metrics["pairs"], 2)
        self.assertEqual(metrics["precision_at_1"], 0.5)
        self.assertEqual(metrics["precision_at_5"], 0.1)
        self.assertEqual(metrics["recall_at_5"], 0.5)
        self.assertEqual(
            metrics["precision_at_1"],
            metrics["relevant_in_top1"] / metrics["pairs"],
        )
        self.assertEqual(
            metrics["precision_at_5"],
            metrics["relevant_in_top5"] / (5 * metrics["pairs"]),
        )

    def test_status_cannot_be_mixed(self) -> None:
        row = candidate_record("nlab:Example+lemma", "nlab", "Example lemma", "https://ncatlab.org/nlab/show/Example+lemma", [])
        self.assertEqual(row["status"], "candidate")
        self.assertIn("candidate_matches", row)
        self.assertNotIn("lean_declarations", row)
        verified = verified_record(
            {
                "catalog": "wikidata",
                "lean_declaration": "pythagorean",
                "lean_declarations": ["pythagorean"],
                "literature_id": "wikidata:Q1",
                "page_url": "https://www.wikidata.org/wiki/Q1",
                "status": "formalized",
                "title": "Pythagorean theorem",
            }
        )
        self.assertEqual(verified["status"], "formalized")
        self.assertNotIn("candidate_matches", verified)
        with self.assertRaises(ValueError):
            verified_record({"status": "candidate", "lean_declarations": ["pythagorean"]})
        with self.assertRaises(ValueError):
            verified_record(
                {
                    "status": "formalized",
                    "lean_declarations": ["pythagorean"],
                    "candidate_matches": [],
                }
            )


class PublishedSeparationTest(unittest.TestCase):
    def test_committed_outputs_stay_separated_and_metrics_add_up(self) -> None:
        candidates, cand_manifest = _all_records(CANDIDATES)
        verified, ver_manifest = _all_records(VERIFIED)
        benchmark = json.loads((CANDIDATES / "benchmark.json").read_text(encoding="utf-8"))
        self.assertEqual(cand_manifest["status"], "candidate")
        self.assertEqual(ver_manifest["status"], "formalized")
        self.assertEqual(cand_manifest["records"], len(candidates))
        self.assertEqual(ver_manifest["records"], len(verified))
        cand_ids = set()
        link_count = 0
        for row in candidates:
            self.assertEqual(row["status"], "candidate")
            self.assertNotIn("lean_declarations", row)
            self.assertNotIn(row["informal_id"], cand_ids)
            cand_ids.add(row["informal_id"])
            self.assertGreaterEqual(len(row["candidate_matches"]), 1)
            for match in row["candidate_matches"]:
                self.assertGreaterEqual(match["score"], benchmark["threshold"])
                self.assertIn("signals", match)
                self.assertNotIn("status", match)
                link_count += 1
        self.assertEqual(link_count, benchmark["candidate_links"])
        self.assertEqual(len(candidates), benchmark["candidate_records"])
        ver_ids = set()
        for row in verified:
            self.assertEqual(row["status"], "formalized")
            self.assertNotIn("candidate_matches", row)
            self.assertTrue(row["lean_declarations"])
            ver_ids.add(row["informal_id"])
        self.assertTrue(cand_ids.isdisjoint(ver_ids))
        primary = benchmark["metrics"]["held_out_primary"]
        self.assertEqual(benchmark["precision_at_1"], primary["precision_at_1"])
        self.assertEqual(benchmark["precision_at_5"], primary["precision_at_5"])
        self.assertEqual(benchmark["recall_at_5"], primary["recall_at_5"])
        self.assertEqual(
            primary["precision_at_1"],
            primary["relevant_in_top1"] / primary["pairs"],
        )
        self.assertEqual(
            primary["precision_at_5"],
            primary["relevant_in_top5"] / (5 * primary["pairs"]),
        )
        self.assertGreater(primary["pairs"], 0)
        self.assertEqual(benchmark["citation_features"], "off")
        self.assertEqual(benchmark["mathlib_commit"], "02a839bc624a28155c9f37ede1e7945c955633f4")


if __name__ == "__main__":
    unittest.main()
