#!/usr/bin/env python3
"""Offline checks for the cross-prover catalog.

The shard tests re-read the committed files. The parser tests use verbatim
excerpts cited in testdata/CITATIONS.txt. Nothing here contacts the network.

Run: python3 scripts/math-corpus/cross_prover/test_catalog.py
"""

from __future__ import annotations

import gzip
import hashlib
import json
import sys
import unittest
from collections import Counter
from pathlib import Path

HERE = Path(__file__).resolve().parent
REPO = HERE.parents[2]
DATA = REPO / "data" / "math-corpus" / "cross-prover"
sys.path.insert(0, str(HERE))

import parsers


def load_json(name: str) -> dict:
    return json.loads((DATA / name).read_text(encoding="utf-8"))


def iter_shard(path: Path):
    with gzip.open(path, "rt", encoding="utf-8") as handle:
        for line in handle:
            if line.strip():
                yield json.loads(line)


def shard_rows(manifest: dict, prefix: str):
    for shard in manifest["shards"]:
        if shard["path"].startswith(prefix):
            yield from iter_shard(DATA / shard["path"])


class ParserFixtureTests(unittest.TestCase):
    def test_isabelle_excerpt_matches_its_lines(self):
        text = (HERE / "testdata" / "Additive_Sharing.excerpt.thy").read_text(encoding="utf-8")
        records = parsers.parse_isabelle_thy(text)
        lines = text.splitlines()
        names = [record["name"] for record in records]
        self.assertIn("Role_exhaust'", names)
        self.assertIn("map_sharing", names)
        self.assertNotIn("make_sharing", names)  # abbreviation, not a definition keyword
        for record in records:
            line = lines[record["line"] - 1]
            self.assertIn(record["kind"], line.split()[0])
            if record["name"]:
                self.assertIn(record["name"], line)

    def test_coq_excerpt_skips_comments_and_notations(self):
        text = (HERE / "testdata" / "poly.excerpt.v").read_text(encoding="utf-8")
        records = parsers.parse_coq_v(text)
        lines = text.splitlines()
        self.assertEqual(records[0], {"kind": "Lemma", "name": "poly_inj", "line": 1})
        self.assertIn(("Definition", "coefp"), [(r["kind"], r["name"]) for r in records])
        for record in records:
            line = lines[record["line"] - 1].lstrip()
            self.assertTrue(line.startswith(record["kind"]) or " " + record["kind"] + " " in " " + line)
            self.assertIn(record["name"], line)
            self.assertFalse(line.startswith("(*"))
        self.assertFalse(any(record["name"] == "Notation" for record in records))

    def test_hollight_sqrt_bindings(self):
        text = (HERE / "testdata" / "sqrt.ml").read_text(encoding="utf-8")
        records = parsers.parse_hollight_ml(text)
        self.assertEqual(
            [record["name"] for record in records],
            ["IRRATIONAL_SQRT_NONSQUARE", "IRRATIONAL_SQRT_PRIME", "IRRATIONAL_SQRT_2"],
        )
        self.assertTrue(all(record["binder"] == "prove" for record in records))

    def test_metamath_excerpt_keeps_real_statement(self):
        text = (HERE / "testdata" / "sqrt2irr.excerpt.mm").read_text(encoding="utf-8")
        records = parsers.parse_set_mm(text)
        self.assertEqual(len(records), 1)
        self.assertEqual(records[0]["name"], "sqrt2irr")
        self.assertEqual(records[0]["statement"], "|- ( sqrt ` 2 ) e/ QQ")
        self.assertTrue(records[0]["comment"].startswith("The square root of 2 is irrational."))

    def test_mizar_series_and_tarski(self):
        series = parsers.parse_mizar_abs((HERE / "testdata" / "series_4.abs").read_text(encoding="utf-8"))
        self.assertEqual(series["title"], "Partial Sum and Partial Product of Some Series")
        self.assertEqual(series["authors"], "Jianbing Cao , Fahui Zhai and Xiquan Liang")
        self.assertEqual(series["theorems"], 30)
        self.assertEqual([item["label"] for item in series["items"]], [f"SERIES_4:{n}" for n in range(1, 31)])
        tarski = parsers.parse_mizar_abs((HERE / "testdata" / "tarski.abs").read_text(encoding="utf-8"))
        self.assertEqual(tarski["title"], "Tarski {G}rothendieck Set Theory")
        labels = [(item["kind"], item["label"]) for item in tarski["items"]]
        self.assertIn(("theorem", "TARSKI:1"), labels)
        self.assertIn(("definition", "TARSKI:def 1"), labels)
        self.assertIn(("scheme", "TARSKI:sch 1"), labels)

    def test_make_module_rule_on_real_excerpt(self):
        text = (HERE / "testdata" / "algebra.Make.excerpt").read_text(encoding="utf-8")
        self.assertIn("-R . mathcomp.algebra", text)
        self.assertIn("poly.v", text)
        self.assertEqual(parsers.logical_module("mathcomp.algebra", "poly.v"), "mathcomp.algebra.poly")
        self.assertEqual(
            parsers.logical_module("mathcomp.algebra", "algebraic_hierarchy/ssralg.v"),
            "mathcomp.algebra.algebraic_hierarchy.ssralg",
        )

    def test_gap_rule_on_a_synthetic_matrix(self):
        # These rows are not catalog data. They lock the inclusion rule.
        rows = [
            {"id": 1, "title": "has lean", "formalizations": [{"system": "Lean"}, {"system": "Isabelle"}]},
            {"id": 2, "title": "elsewhere only", "formalizations": [{"system": "Rocq"}, {"system": "Mizar"}]},
            {"id": 3, "title": "other system only", "formalizations": [{"system": "PVS"}]},
            {"id": 4, "title": "constructive elsewhere", "formalizations": [{"system": "Metamath", "constructive": True}]},
        ]
        gap = parsers.gap_from_theorems(rows)
        self.assertEqual([item["id"] for item in gap], [2, 4])


class CatalogTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.manifest = load_json("manifest.json")
        cls.matrix = load_json("wiedijk100_matrix.json")
        cls.gap = load_json("proved_elsewhere_missing_in_lean.json")
        cls.refs = load_json("explicit_cross_refs.json")
        cls.pins = json.loads((HERE / "pins.json").read_text(encoding="utf-8"))

    def test_pins_match_manifest_and_are_full_shas(self):
        self.assertEqual(self.manifest["pins"], self.pins)
        for key in ("isabelle_afp", "metamath", "mathcomp", "hol_light", "coq_100"):
            commit = self.pins[key]["commit"]
            self.assertRegex(commit, r"^[0-9a-f]{40}$")
        self.assertEqual(self.manifest["errors"], [])

    def test_snapshots_match_their_digests(self):
        for snapshot in self.manifest["snapshots"]:
            path = DATA / snapshot["path"]
            data = path.read_bytes()
            self.assertEqual(len(data), snapshot["bytes"])
            self.assertEqual(hashlib.sha256(data).hexdigest(), snapshot["sha256"])
            self.assertTrue(snapshot["source_url"].startswith("http"))

    def test_shards_match_counts_and_digests(self):
        total_records = 0
        for shard in self.manifest["shards"]:
            path = DATA / shard["path"]
            data = path.read_bytes()
            self.assertEqual(len(data), shard["bytes"], shard["path"])
            self.assertEqual(hashlib.sha256(data).hexdigest(), shard["sha256"], shard["path"])
            count = sum(1 for _ in iter_shard(path))
            self.assertEqual(count, shard["records"], shard["path"])
            total_records += count
        self.assertGreater(total_records, 0)
        catalog_bytes = sum(path.stat().st_size for path in DATA.rglob("*") if path.is_file())
        self.assertLess(catalog_bytes, 40 * 1024 * 1024, catalog_bytes)

    def test_wiedijk_matrix_is_the_snapshot_parse(self):
        html = parsers.read_declared_html(DATA / "snapshots" / "wiedijk-100.html")
        parsed = parsers.parse_wiedijk(html)
        self.assertEqual(parsed["theorems"], self.matrix["theorems"])
        self.assertEqual(parsed["summary"], self.matrix["summary"])
        self.assertEqual(parsed["parsed_counts"], self.matrix["parsed_counts"])
        self.assertEqual([item["id"] for item in self.matrix["theorems"]], list(range(1, 101)))
        summary = {item["system"]: item["count"] for item in self.matrix["summary"]}
        parsed_counts = self.matrix["parsed_counts"]
        for system, count in summary.items():
            if system in parsed_counts:
                self.assertEqual(parsed_counts[system], count, system)
        self.assertEqual(
            parsed_counts["ACL2"] + parsed_counts["nqthm"],
            summary["nqthm/ACL2"],
        )
        self.assertTrue(self.manifest["counts"]["wiedijk100"]["parsed_acl2_plus_nqthm_equals_summary"])

    def test_theorem_one_and_five_and_one_hundred_match_the_page(self):
        by_id = {item["id"]: item for item in self.matrix["theorems"]}
        theorem1 = by_id[1]
        self.assertEqual(theorem1["title"], "The Irrationality of the Square Root of 2")
        self.assertEqual(
            [(item["system"], item["constructive"]) for item in theorem1["formalizations"]],
            [
                ("Lean", False),
                ("HOL Light", False),
                ("Isabelle", False),
                ("Rocq", True),
                ("Metamath", False),
                ("Mizar", False),
                ("ACL2", False),
                ("ProofPower", False),
                ("PVS", False),
                ("Imandra", False),
                ("Megalodon", False),
                ("Naproche", False),
                ("NuPRL", True),
            ],
        )
        self.assertEqual(
            [item["system"] for item in by_id[5]["formalizations"]],
            ["Lean", "HOL Light", "Isabelle", "Metamath"],
        )
        self.assertEqual(
            [item["system"] for item in by_id[100]["formalizations"]],
            ["Lean", "HOL Light", "Isabelle", "ProofPower"],
        )
        self.assertEqual(by_id[33]["title"], "Fermat's Last Theorem")
        self.assertEqual([item["system"] for item in by_id[33]["formalizations"]], ["Lean"])

    def test_every_matrix_href_is_in_the_snapshot(self):
        html = (DATA / "snapshots" / "wiedijk-100.html").read_text(encoding="latin-1")
        for theorem in self.matrix["theorems"]:
            for formalization in theorem["formalizations"]:
                self.assertTrue(
                    formalization["detail"].startswith(formalization["system"]),
                    formalization,
                )
                href = formalization.get("href")
                if not href:
                    continue
                escaped = href.replace("&", "&amp;").replace('"', "&quot;")
                self.assertTrue(href in html or escaped in html, href)

    def test_gap_is_only_the_derived_set(self):
        derived = parsers.gap_from_theorems(self.matrix["theorems"])
        self.assertEqual(self.gap["theorems"], derived)
        self.assertEqual(self.gap["count"], len(derived))
        self.assertEqual(self.manifest["counts"]["wiedijk100"]["missing_in_lean"], len(derived))
        self.assertEqual(self.gap["lean_label"], "Lean")
        self.assertEqual(self.gap["elsewhere_labels"], list(parsers.ELSEWHERE_LABELS))
        elsewhere = set(parsers.ELSEWHERE_LABELS)
        for theorem in self.gap["theorems"]:
            systems = {item["system"] for item in theorem["formalizations"]}
            self.assertNotIn("Lean", systems)
            self.assertTrue(systems & elsewhere)

    def test_page_sentences_are_in_the_snapshots(self):
        lean_html = (DATA / "snapshots" / "lean-100.html").read_text(encoding="utf-8", errors="replace")
        sentence = self.gap["lean_page_sentence"]
        self.assertIsNotNone(sentence)
        self.assertIn(sentence, re_ws(lean_html))
        self.assertIn("formalized in Lean", sentence)
        href = self.gap["lean_page_example_mathlib4_href"]
        self.assertIsNotNone(href)
        self.assertIn(href, lean_html)
        self.assertTrue(href.startswith("https://github.com/leanprover-community/mathlib4/"))
        rocq = re_ws((DATA / "snapshots" / "rocq-100.html").read_text(encoding="utf-8", errors="replace"))
        self.assertEqual(self.gap["rocq_page_phrase"], "formalised in Rocq (formerly Coq)")
        self.assertIn(self.gap["rocq_page_phrase"], rocq)

    def test_mizar_counts_reconcile_and_names_come_from_mml_lar(self):
        names = (DATA / "snapshots" / "mml.lar").read_text(encoding="utf-8").split()
        articles = list(shard_rows(self.manifest, "shards/mizar/articles-"))
        items = list(shard_rows(self.manifest, "shards/mizar/items-"))
        self.assertEqual([article["name"] for article in articles], names)
        self.assertEqual(len(articles), self.manifest["counts"]["mizar"]["articles"])
        by_article = Counter()
        for item in items:
            self.assertEqual(item["prover"], "mizar")
            self.assertIn(item["article"], names)
            self.assertTrue(item["file"].endswith(".abs"))
            by_article[(item["article"], item["kind"])] += 1
            if item["label"]:
                self.assertNotIn("TODO", item["label"])
        for article in articles:
            self.assertEqual(article["theorems"], by_article[(article["name"], "theorem")])
            self.assertEqual(article["definitions"], by_article[(article["name"], "definition")])
            self.assertEqual(article["schemes"], by_article[(article["name"], "scheme")])
        self.assertEqual(
            self.manifest["licenses_read_from_sources"]["mizar"]["notice"],
            parsers.mizar_license_notice((HERE / "testdata" / "tarski.abs").read_text(encoding="utf-8")),
        )
        self.assertRegex(self.manifest["licenses_read_from_sources"]["mizar"]["version"], r"^[0-9.]+$")
        self.assertRegex(self.manifest["licenses_read_from_sources"]["mizar"]["mml_version"], r"^[0-9.]+$")

    def test_metamath_and_explicit_mm100_links(self):
        locations = {}
        count = 0
        for record in shard_rows(self.manifest, "shards/metamath/"):
            self.assertEqual(record["prover"], "metamath")
            self.assertEqual(record["file"], "set.mm")
            self.assertEqual(record["kind"], "$p")
            self.assertTrue(record["name"])
            locations.setdefault(record["name"], []).append(record["line"])
            count += 1
        self.assertEqual(count, self.manifest["counts"]["metamath_set_mm"]["proved_assertions"])
        mm_html = (DATA / "snapshots" / "metamath-mm_100.html").read_text(encoding="utf-8")
        parsed = parsers.parse_mm100(mm_html)
        self.assertEqual(
            [item["id"] for item in parsed["proved"]],
            self.refs["metamath_proved_ids"],
        )
        self.assertEqual(
            [item["id"] for item in parsed["not_formalized"]],
            self.refs["metamath_not_formalized_ids"],
        )
        self.assertEqual(parsed["page_stated_proved_count"], self.refs["metamath_page_stated_proved_count"])
        self.assertEqual(len(parsed["proved"]) + len(parsed["not_formalized"]), 100)
        proved = {item["id"]: item for item in parsed["proved"]}
        for join in self.refs["by_id"]:
            expected = []
            if join["id"] in proved:
                for link in proved[join["id"]]["links"]:
                    if link["database"] == "set.mm":
                        lines = locations.get(link["label"], [])
                        found = bool(lines)
                    else:
                        lines = []
                        found = None
                    expected.append(
                        {
                            "label": link["label"],
                            "href": link["href"],
                            "database": link["database"],
                            "found_in_indexed_set_mm": found,
                            "lines": lines,
                        }
                    )
            self.assertEqual(join["metamath_mm100"], expected)

    def test_hol_page_names_match_indexed_bindings_exactly(self):
        bindings = {}
        count = 0
        for record in shard_rows(self.manifest, "shards/hol-light/"):
            self.assertEqual(record["prover"], "hol-light")
            self.assertTrue(parsers.is_theorem_binder(record["binder"]))
            bindings.setdefault(record["name"], []).append(
                {"file": record["file"], "line": record["line"], "binder": record["binder"]}
            )
            count += 1
        self.assertEqual(count, self.manifest["counts"]["hol_light"]["bindings"])
        hol_html = parsers.read_declared_html(DATA / "snapshots" / "wiedijk-hol.html")
        parsed = {item["id"]: item for item in parsers.parse_hol_page(hol_html)}
        disagreements = {
            (item["printed_number"], item["anchor_name"])
            for item in self.refs["hol_anchor_disagreements"]
        }
        self.assertEqual(disagreements, {(50, "48"), (82, "81")})
        for join in self.refs["by_id"]:
            page = parsed.get(join["id"])
            stored = join["hol_light_page"]
            if page is None:
                self.assertIsNone(stored)
                continue
            self.assertIsNotNone(stored)
            self.assertEqual(stored["anchor_name"], page["anchor_name"])
            self.assertEqual(stored["title"], page["title"])
            self.assertEqual(
                [item["name"] for item in stored["names"]],
                [item["name"] for item in page["names"]],
            )
            for name in stored["names"]:
                self.assertEqual(name["indexed_binding_locations"], bindings.get(name["name"], []))

    def test_coq_100_statements_match_the_snapshot(self):
        text = (DATA / "snapshots" / "coq-100-statements.yml").read_text(encoding="utf-8")
        parsed = parsers.parse_statements_yml(text)
        stored = list(shard_rows(self.manifest, "shards/coq-100/"))
        self.assertEqual(len(stored), len(parsed))
        self.assertEqual(len(stored), self.manifest["counts"]["coq_100"]["statements"])
        self.assertEqual(stored[0]["link"], "https://github.com/coq-community/qarith-stern-brocot/blob/master/theories/sqrt2.v")
        self.assertIn("sqrt2_not_rational", stored[0]["statement"])
        by_id = {}
        for record in parsed:
            by_id.setdefault(record["theorem"], []).append(record.get("link"))
        for join in self.refs["by_id"]:
            self.assertEqual(
                [item.get("link") for item in join["coq_100_statements"]],
                by_id.get(join["id"], []),
            )

    def test_mathcomp_modules_and_isabelle_entries(self):
        mathcomp = list(shard_rows(self.manifest, "shards/coq-mathcomp/"))
        self.assertEqual(len(mathcomp), self.manifest["counts"]["coq_mathcomp"]["declarations"])
        self.assertEqual(self.manifest["counts"]["coq_mathcomp"]["unmapped_files"], [])
        for record in mathcomp:
            self.assertEqual(record["prover"], "coq")
            self.assertTrue(record["module"])
            self.assertTrue(record["module"].startswith("mathcomp."))
            self.assertTrue(record["file"].endswith(".v"))
            self.assertNotIn("test_suite/", record["file"])
        entries = {
            record["name"]
            for record in shard_rows(self.manifest, "shards/isabelle/entries-")
        }
        declarations = list(shard_rows(self.manifest, "shards/isabelle/declarations-"))
        self.assertEqual(len(entries), self.manifest["counts"]["isabelle_afp"]["entries"])
        self.assertEqual(len(declarations), self.manifest["counts"]["isabelle_afp"]["declarations"])
        allowed_missing = set(self.manifest["counts"]["isabelle_afp"]["directories_without_entry"])
        by_kind = Counter(record["kind"] for record in declarations)
        self.assertEqual(dict(by_kind), self.manifest["counts"]["isabelle_afp"]["by_kind"])
        for record in declarations:
            self.assertEqual(record["prover"], "isabelle")
            self.assertTrue(record["file"].startswith("thys/"))
            self.assertTrue(record["name"] is None or record["name"])
            if record["entry"] not in entries:
                self.assertIn(record["entry"], allowed_missing)


def re_ws(html_text: str) -> str:
    import re

    text = re.sub(r"<script[\s\S]*?</script>", " ", html_text, flags=re.I)
    text = re.sub(r"<[^>]+>", " ", text)
    return re.sub(r"\s+", " ", text)


if __name__ == "__main__":
    unittest.main()
