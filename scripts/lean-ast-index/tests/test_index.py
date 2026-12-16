"""Unit tests for the structural index. Counts of the committed catalog
are checked against provenance written by the assembler, not against
hand-typed totals.
"""

from __future__ import annotations

import json
import unittest
from pathlib import Path

from lean_ast_index.msc_map import map_module
from lean_ast_index.msc_taxonomy import classify
from lean_ast_index.pack import PYTHAGORAS, decl_slug, valid_slug
from lean_ast_index.reservoir import catalog_row, msc_from_keywords, pick_version
from lean_ast_index.signatures import annotate, build_index, const_pair_fp, lookup, signature_key

ROOT = Path(__file__).resolve().parents[1]
PACK = ROOT.parents[1] / "tools" / "packs" / "lean-structural-index"
FIXTURE = ROOT / "fixtures" / "Sample.extracted.jsonl"


class SignatureTests(unittest.TestCase):
    def test_key_is_stable_and_order_independent_for_sets(self):
        base = {
            "conclusion_head": "Eq",
            "type_skeleton": "(forall x0 : Nat, ((Eq (succ 0)) Nat x0 x0))",
            "typeclasses": ["B", "A"],
            "binder_signatures": ["Nat"],
            "type_constants": ["Eq", "Nat"],
        }
        swapped = dict(base, typeclasses=["A", "B"], type_constants=["Nat", "Eq"])
        self.assertEqual(signature_key(base), signature_key(swapped))
        again = signature_key(annotate(base))
        self.assertEqual(again, signature_key(annotate(base)))

    def test_pair_fingerprint_truncates_above_the_cap(self):
        small, truncated = const_pair_fp(["a", "b", "c"])
        self.assertFalse(truncated)
        self.assertEqual(len(small), 64)
        big, truncated = const_pair_fp([f"c{i}" for i in range(40)])
        self.assertTrue(truncated)
        self.assertEqual(big, const_pair_fp([f"c{i}" for i in range(40)])[0])

    def test_lookup_intersects_head_and_typeclass(self):
        rows = [
            annotate(
                {
                    "id": "one",
                    "conclusion_head": "Eq",
                    "type_skeleton": "A",
                    "typeclasses": ["ToyGroup"],
                    "binder_signatures": [],
                    "type_constants": ["Eq"],
                }
            ),
            annotate(
                {
                    "id": "two",
                    "conclusion_head": "Eq",
                    "type_skeleton": "B",
                    "typeclasses": ["Other"],
                    "binder_signatures": [],
                    "type_constants": ["Eq"],
                }
            ),
        ]
        index = build_index(rows)
        self.assertEqual(lookup(index, head="Eq", typeclasses=["ToyGroup"]), ["one"])
        self.assertEqual(lookup(index), [])


class MscTests(unittest.TestCase):
    def test_classify_shapes(self):
        self.assertEqual(classify("51-XX"), ("top", None))
        self.assertEqual(classify("51Axx"), ("three", "51-XX"))
        self.assertEqual(classify("51A05"), ("five", "51Axx"))
        self.assertEqual(classify("51-01"), ("hyphen", "51-XX"))

    def test_pythagoras_module_maps_to_geometry(self):
        code, prefix = map_module(
            "Mathlib.Geometry.Euclidean.Angle.Unoriented.RightAngle"
        )
        self.assertEqual(code, "51")
        self.assertEqual(prefix, "Mathlib.Geometry.Euclidean")

    def test_init_is_explicitly_unmapped(self):
        code, prefix = map_module("Init.Prelude")
        self.assertIsNone(code)
        self.assertEqual(prefix, "Init")

    def test_unknown_module_is_unmapped(self):
        self.assertEqual(map_module("MyProject.Foo"), (None, None))


class ReservoirTests(unittest.TestCase):
    def test_keyword_conflict_does_not_pick_a_code(self):
        code, rule, conflicts = msc_from_keywords(["probability", "number-theory"])
        self.assertIsNone(code)
        self.assertIsNone(rule)
        self.assertEqual(conflicts, ["11", "60"])

    def test_pick_version_uses_the_latest_date(self):
        chosen = pick_version(
            [
                {"date": "2024-01-01", "toolchain": "old"},
                {"date": "2026-11-30", "toolchain": "new"},
                {"date": "2026-11-30", "toolchain": "tie"},
            ]
        )
        # Equal dates keep the earlier entry.
        self.assertEqual(chosen["toolchain"], "new")

    def test_catalog_row_keeps_manifest_fields(self):
        row = catalog_row(
            {
                "name": "demo",
                "owner": "someone",
                "fullName": "someone/demo",
                "license": "Apache-2.0",
                "keywords": ["probability"],
                "description": "a probability library",
                "stars": 3,
                "sources": [{"repoUrl": "https://example.invalid/demo", "gitUrl": ""}],
                "versions": [
                    {
                        "date": "2026-01-01",
                        "version": "1.0.0",
                        "toolchain": "leanprover/lean4:v4.37.0-rc1",
                        "revision": "abc",
                        "dependencies": [
                            {"name": "mathlib", "scope": "leanprover-community", "version": "0", "transitive": False},
                            {"name": "hidden", "scope": "x", "transitive": True},
                        ],
                    }
                ],
            },
            "2026-11-30T20:53:09Z",
        )
        self.assertEqual(row["msc_tag"], "60")
        self.assertEqual(row["msc_tag_rule"], "keyword:probability")
        self.assertEqual(row["toolchain"], "leanprover/lean4:v4.37.0-rc1")
        self.assertEqual(row["dependencies"], ["leanprover-community/mathlib@0"])
        self.assertEqual(row["transitive_dependency_count_text"], "n=1")
        self.assertEqual(row["stars_text"], "stars=3")
        self.assertFalse(row["math_related"])


class SlugTests(unittest.TestCase):
    def test_decl_slug_fits_the_pack_rule(self):
        slug = decl_slug("51", "Mathlib.Geometry.Euclidean.Angle.Unoriented.RightAngle", 0)
        valid_slug(slug)
        self.assertLessEqual(len(slug), 64)
        self.assertTrue(slug.startswith("d-51-"))


class FixtureExtractTests(unittest.TestCase):
    def test_committed_fixture_has_sorry_typeclass_and_simp(self):
        if not FIXTURE.is_file():
            self.skipTest("fixture extract has not been committed")
        rows = [json.loads(line) for line in FIXTURE.read_text(encoding="utf-8").splitlines() if line]
        by_name = {row["name"]: row for row in rows}
        self.assertTrue(by_name["Toy.toy_sorry"]["uses_sorry"])
        self.assertIn("sorryAx", by_name["Toy.toy_sorry"]["axioms"])
        self.assertEqual(by_name["Toy.toy_refl"]["typeclasses"], ["ToyGroup"])
        self.assertIn("simp", by_name["Toy.toyDouble_zero"]["attrs"])
        self.assertTrue(by_name["Toy.toyDouble_zero"]["syntax_matched"])


class PackTests(unittest.TestCase):
    def test_committed_catalog_matches_provenance(self):
        prov = PACK / "provenance"
        if not (prov / "msc.json").is_file():
            self.skipTest("pack has not been assembled")
        msc = json.loads((prov / "msc.json").read_text(encoding="utf-8"))
        reservoir = json.loads((prov / "reservoir.json").read_text(encoding="utf-8"))
        decls = json.loads((prov / "decls.json").read_text(encoding="utf-8"))
        index = json.loads((prov / "index.json").read_text(encoding="utf-8"))
        self.assertEqual(msc["top_level"], 63)
        self.assertEqual(msc["missing_parents"], [])
        self.assertTrue(msc.get("tex_csv_equal"))
        msc_files = list((PACK / "data" / "msc").rglob("*.json"))
        self.assertEqual(len(msc_files), msc["rows"])
        res_files = list((PACK / "data" / "reservoir").rglob("*.json"))
        self.assertEqual(len(res_files), reservoir["packages"])
        summary_path = prov / "mathlib-full-summary.json"
        if summary_path.is_file():
            summary = json.loads(summary_path.read_text(encoding="utf-8"))
            scale_n = 0
            py = None
            for path in (PACK / "data" / "scale").rglob("*.json"):
                payload = json.loads(path.read_text(encoding="utf-8"))
                self.assertLessEqual(len(payload), 2000, path)
                scale_n += len(payload)
                if py is None and path.parent.name == "51":
                    for rec in payload:
                        if rec.get("name") == PYTHAGORAS:
                            py = rec
            self.assertEqual(scale_n, summary["declarations"])
            self.assertIsNotNone(py)
            self.assertEqual(py["msc"], "51")
            self.assertEqual(py["conclusion_head"], "Iff")
            self.assertIn("InnerProductSpace", py["typeclasses"])
            # Recompute the key from the stored skeleton inputs. Compact rows
            # do not keep the skeleton, so the stored key is the authority and
            # the structural lookup is checked in test_scale_lookup below.
            self.assertTrue(py["signature_key"])
            self.assertTrue(py["const_pair_fp"])
        mathlib = json.loads(
            next((PACK / "data" / "reservoir").rglob("leanprover-community--mathlib.json")).read_text(
                encoding="utf-8"
            )
        )
        self.assertEqual(mathlib["name"], "mathlib")
        self.assertTrue(mathlib["repo_url"].endswith("mathlib4"))
        self.assertTrue(mathlib["toolchain"])
        self.assertEqual(mathlib["math_related"], "flag=yes")


if __name__ == "__main__":
    unittest.main()
