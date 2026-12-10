#!/usr/bin/env python3
"""Schema, citation, and (when present) catalog and search checks.

The fixture half always runs. It does not need Lean or a Xerj node.
The catalog half runs when ``scripts/mathlib-index/out`` has an extract,
and the search half runs when ``out/search-results.json`` is present.
"""

from __future__ import annotations

import json
import sys
import unittest
from pathlib import Path

import align_literature as align

HERE = Path(__file__).resolve().parent
OUT = HERE / "out"
KINDS = {"theorem", "def", "structure", "inductive", "class", "abbrev", "axiom"}
REQUIRED = (
    "name",
    "kind",
    "module",
    "source",
    "signature",
    "docstring",
    "used_constants",
    "used_constants_truncated",
    "axioms",
    "axioms_collected",
    "mathlib_commit",
    "lean_version",
    "signature_truncated",
)


def rec(name, module, docstring, **extra):
    base = {
        "name": name,
        "module": module,
        "docstring": docstring,
    }
    base.update(extra)
    return base


FIXTURE_RECORDS = [
    rec(
        "EuclideanGeometry.dist_sq_eq_dist_sq_add_dist_sq_iff_angle_eq_pi_div_two",
        "Mathlib.Geometry.Euclidean.Angle.Unoriented.RightAngle",
        "The **Pythagorean theorem**, if-and-only-if form. "
        "See <https://en.wikipedia.org/wiki/Pythagorean_theorem>.",
    ),
    rec(
        "inner_mul_inner_self_le",
        "Mathlib.Analysis.InnerProductSpace.Basic",
        "The **Cauchy–Schwarz inequality**.",
    ),
    rec(
        "Sylow.exists_subgroup_card_pow_prime",
        "Mathlib.GroupTheory.Sylow",
        "A generalisation of **Sylow's first theorem**.",
    ),
    rec(
        "Nat.Prime",
        "Mathlib.Data.Nat.Prime.Defs",
        "A natural number is prime when it has exactly two divisors.",
    ),
    rec(
        "Unrelated.add_comm",
        "Mathlib.Algebra.Group.Basic",
        "Addition commutes.",
    ),
    rec(
        "Paper.main",
        "Mathlib.Some.Paper",
        "Proved in arXiv:2101.01234, see also Wikidata Q11518.",
    ),
]

FIXTURE_MODULES = {
    "Mathlib.GroupTheory.Sylow": (
        "# Sylow theorems\n\n"
        "See [Sylow theorems](https://en.wikipedia.org/wiki/Sylow_theorems).\n"
        "`Sylow.exists_subgroup_card_pow_prime` is Sylow's first theorem.\n"
    ),
    "Mathlib.Geometry.Euclidean.Angle.Unoriented.RightAngle": (
        "Geometry. Nothing names an unrelated declaration here.\n"
    ),
}

FIXTURE_CURATED = [
    {
        "decl": "EuclideanGeometry.dist_sq_eq_dist_sq_add_dist_sq_iff_angle_eq_pi_div_two",
        "alias": "Pythagorean theorem",
        "topic": "euclidean geometry",
    },
    {
        "decl": "inner_mul_inner_self_le",
        "alias": "Cauchy-Schwarz",
        "topic": "inner products",
    },
    {
        "decl": "Does.Not.Exist",
        "alias": "Imaginary theorem",
        "topic": "none",
    },
    {
        "decl": "Unrelated.add_comm",
        "alias": "fundamental theorem of calculus",
        "topic": "calculus",
    },
]

FIXTURE_TOPICS = align.compile_topics(
    [
        {"code": "11A41", "title": "Primes", "name": r"(?:^|\.)Prime(?:\.|$)"},
        {"code": "20D20", "title": "Sylow subgroups", "name": r"(?:^|\.)Sylow(?:\.|$)"},
        {
            "code": "51M04",
            "title": "Euclidean geometry",
            "name": r"EuclideanGeometry",
        },
    ]
)

FIXTURE_XREFS = {
    "inner_mul_inner_self_le": [
        {"decl": "inner_mul_inner_self_le", "database": "wikidata", "tag": "Q190546", "comment": ""}
    ],
    "Paper.main": [
        {"decl": "Paper.main", "database": "pibase", "tag": "T000001", "comment": ""}
    ],
}


class AlignFixtureTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.rows, cls.summary = align.align(
            FIXTURE_RECORDS,
            FIXTURE_MODULES,
            FIXTURE_CURATED,
            FIXTURE_TOPICS,
            FIXTURE_XREFS,
        )
        cls.by_decl = {}
        for row in cls.rows:
            cls.by_decl.setdefault(row["decl"], []).append(row)

    def test_pythagorean_citation_is_verbatim(self):
        hits = [
            r
            for r in self.by_decl[
                "EuclideanGeometry.dist_sq_eq_dist_sq_add_dist_sq_iff_angle_eq_pi_div_two"
            ]
            if r["evidence_type"] == "docstring_citation" and r["source"] == "wikipedia"
        ]
        self.assertTrue(hits)
        self.assertEqual(
            hits[0]["url"], "https://en.wikipedia.org/wiki/Pythagorean_theorem"
        )
        self.assertIn(hits[0]["url"], FIXTURE_RECORDS[0]["docstring"])
        self.assertEqual(hits[0]["confidence"], 0.95)

    def test_curated_alias_grounded_and_missing_ones_dropped(self):
        curated = [
            r
            for r in self.rows
            if r["evidence_type"] == "curated_tag" and r["source"] == "curated_alias"
        ]
        decls = {r["decl"] for r in curated}
        self.assertIn(
            "EuclideanGeometry.dist_sq_eq_dist_sq_add_dist_sq_iff_angle_eq_pi_div_two",
            decls,
        )
        self.assertIn("inner_mul_inner_self_le", decls)
        self.assertNotIn("Does.Not.Exist", decls)
        self.assertNotIn("Unrelated.add_comm", decls)
        reasons = {row["reason"] for row in self.summary["curated_unmatched"]}
        self.assertIn("decl_not_in_catalog", reasons)
        self.assertIn("alias_not_in_docstring", reasons)
        for row in curated:
            self.assertIsNone(row["url"])

    def test_module_citation_requires_the_declaration_be_named(self):
        sylow = [
            r
            for r in self.by_decl["Sylow.exists_subgroup_card_pow_prime"]
            if r["source"] == "wikipedia"
        ]
        self.assertTrue(sylow)
        self.assertEqual(sylow[0]["doc_scope"], "module")
        self.assertEqual(sylow[0]["confidence"], 0.80)
        self.assertIn(sylow[0]["url"], FIXTURE_MODULES["Mathlib.GroupTheory.Sylow"])
        # The geometry module docstring has no URL, and it does not name
        # Unrelated.add_comm. That declaration must not gain a citation.
        unrelated = [
            r
            for r in self.by_decl.get("Unrelated.add_comm", [])
            if r["evidence_type"] == "docstring_citation"
        ]
        self.assertEqual(unrelated, [])

    def test_bare_arxiv_and_wikidata_do_not_invent_urls(self):
        paper = self.by_decl["Paper.main"]
        arxiv = [r for r in paper if r["source"] == "arxiv"]
        wiki = [r for r in paper if r["source"] == "wikidata" and r["evidence_type"] == "docstring_citation"]
        self.assertTrue(arxiv)
        self.assertIsNone(arxiv[0]["url"])
        self.assertIn(arxiv[0]["evidence_quote"], FIXTURE_RECORDS[5]["docstring"])
        self.assertTrue(wiki)
        self.assertIsNone(wiki[0]["url"])

    def test_attribute_url_follows_mathlib_scheme(self):
        hits = [
            r
            for r in self.by_decl["inner_mul_inner_self_le"]
            if r["source"] == "mathlib_wikidata"
        ]
        self.assertEqual(len(hits), 1)
        self.assertEqual(hits[0]["evidence_type"], "curated_tag")
        self.assertEqual(hits[0]["url"], "https://www.wikidata.org/wiki/Q190546")
        self.assertEqual(hits[0]["confidence"], 0.97)
        pibase = [
            r for r in self.by_decl["Paper.main"] if r["source"] == "mathlib_pibase"
        ]
        self.assertEqual(len(pibase), 1)
        self.assertIsNone(pibase[0]["url"])

    def test_name_match_is_a_candidate_without_a_url(self):
        prime = [
            r
            for r in self.by_decl["Nat.Prime"]
            if r["evidence_type"] == "name_match_candidate"
        ]
        self.assertEqual([r["ref"] for r in prime], ["11A41"])
        self.assertEqual(prime[0]["confidence"], 0.35)
        self.assertIsNone(prime[0]["url"])
        self.assertLess(prime[0]["confidence"], 0.80)
        add = [
            r
            for r in self.by_decl.get("Unrelated.add_comm", [])
            if r["evidence_type"] == "name_match_candidate"
        ]
        self.assertEqual(add, [])

    def test_audit_accepts_the_fixture(self):
        by_name = {r["name"]: r for r in FIXTURE_RECORDS}
        for row in self.rows:
            problems = align.audit_row(
                row,
                by_name[row["decl"]],
                FIXTURE_MODULES.get(by_name[row["decl"]]["module"], ""),
                FIXTURE_XREFS.get(row["decl"], []),
            )
            self.assertEqual(problems, [], msg=f"{row} -> {problems}")

    def test_summary_counts_match_rows(self):
        self.assertEqual(self.summary["declarations"], len(FIXTURE_RECORDS))
        self.assertEqual(self.summary["alignment_records"], len(self.rows))
        for kind, cell in self.summary["by_evidence_type"].items():
            got = [r for r in self.rows if r["evidence_type"] == kind]
            self.assertEqual(cell["records"], len(got))
            self.assertEqual(cell["declarations"], len({r["decl"] for r in got}))


def catalog_records():
    path = OUT / "records"
    if not path.is_dir():
        return []
    return list(align.iter_jsonl(path))


class CatalogTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.records = catalog_records()

    def test_catalog_schema_and_signatures(self):
        if not self.records:
            self.skipTest("no extracted catalog in scripts/mathlib-index/out")
        names = set()
        by_kind = {}
        empty_sig = 0
        for rec in self.records:
            for key in REQUIRED:
                self.assertIn(key, rec, msg=rec.get("name"))
            self.assertIn(rec["kind"], KINDS)
            self.assertTrue(rec["name"])
            self.assertTrue(rec["module"].startswith("Mathlib"))
            self.assertTrue(rec["source"].endswith(".lean"))
            self.assertTrue(rec["signature"])
            if not str(rec["signature"]).strip():
                empty_sig += 1
            self.assertIsInstance(rec["used_constants"], list)
            self.assertIsInstance(rec["axioms"], list)
            self.assertNotIn(rec["name"], names, msg="duplicate " + rec["name"])
            names.add(rec["name"])
            by_kind[rec["kind"]] = by_kind.get(rec["kind"], 0) + 1
        self.assertEqual(empty_sig, 0)
        stats_path = OUT / "extract-stats.json"
        if stats_path.exists():
            stats = json.loads(stats_path.read_text(encoding="utf-8"))
            self.assertEqual(stats["declarations"], len(self.records))
            for kind, count in stats["by_kind"].items():
                self.assertEqual(by_kind.get(kind, 0), count, msg=kind)

    def test_alignments_have_no_fabricated_links(self):
        path = OUT / "alignments.jsonl"
        if not self.records or not path.exists():
            self.skipTest("catalog alignments have not been built")
        by_name = {r["name"]: r for r in self.records}
        module_docs = align.load_module_docs(OUT / "module_docs.jsonl")
        cross_refs = align.load_cross_refs(OUT / "cross_refs.jsonl")
        seen = 0
        for row in align.iter_jsonl(path):
            seen += 1
            self.assertIn(row["evidence_type"], align.EVIDENCE_TYPES)
            rec = by_name.get(row["decl"])
            self.assertIsNotNone(rec, msg=row["decl"])
            problems = align.audit_row(
                row,
                rec,
                module_docs.get(rec["module"], ""),
                cross_refs.get(row["decl"], []),
            )
            self.assertEqual(problems, [], msg=f"{row['decl']} {problems}")
        summary = json.loads((OUT / "alignment-summary.json").read_text(encoding="utf-8"))
        self.assertEqual(summary["alignment_records"], seen)
        self.assertEqual(summary["declarations"], len(self.records))

    def test_search_queries_returned_hits(self):
        path = OUT / "search-results.json"
        if not path.exists():
            self.skipTest("search results have not been recorded")
        payload = json.loads(path.read_text(encoding="utf-8"))
        queries = payload["queries"]
        required = [
            "Pythagorean theorem",
            "Cauchy-Schwarz inequality",
            "Fundamental theorem of calculus",
            "Sylow theorem",
            "Prime number theorem",
            "InnerProductSpace",
            "ContinuousOn",
            "IsPrime",
            "EuclideanGeometry.dist_sq_eq_dist_sq_add_dist_sq_iff_angle_eq_pi_div_two",
        ]
        by_q = {q["query"]: q for q in queries}
        for query in required:
            self.assertIn(query, by_q)
            self.assertGreater(len(by_q[query]["hits"]), 0, msg=query)
        exact = by_q[
            "EuclideanGeometry.dist_sq_eq_dist_sq_add_dist_sq_iff_angle_eq_pi_div_two"
        ]
        top = exact["hits"][0]
        blob = json.dumps(top)
        self.assertIn(
            "EuclideanGeometry.dist_sq_eq_dist_sq_add_dist_sq_iff_angle_eq_pi_div_two",
            blob,
        )


if __name__ == "__main__":
    unittest.main(verbosity=2)
