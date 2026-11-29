#!/usr/bin/env python3
"""Status rules, the YAML subset, and the Lean attribute scan. No network."""

from __future__ import annotations

import sys
import unittest
from pathlib import Path

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE))

import corpus  # noqa: E402
import parse_lean  # noqa: E402
import yaml_subset  # noqa: E402

PINS = {
    "mathlib": {"repo": "leanprover-community/mathlib4", "commit": "a" * 40, "licence": "Apache-2.0"},
    "plus": {"repo": "1000-plus/1000-plus.github.io", "commit": "b" * 40, "licence": "Unlicense"},
    "formal": {"repo": "google-deepmind/formal-conjectures", "commit": "c" * 40, "licence": "Apache-2.0"},
}

FRONTMATTER = """---
# Pythagorean theorem

wikidata: Q11518
msc_classification: '51'
wikipedia_links:
- '[[Pythagorean theorem]]'
lean:
- status: formalized
  authors:
  - Joseph Myers
  identifiers:
  - EuclideanGeometry.dist_sq_eq_dist_sq_add_dist_sq_iff_angle_eq_pi_div_two
---
"""

HUNDRED = """
4:
  title  : Pythagorean Theorem
  decl   : EuclideanGeometry.dist_sq_eq_dist_sq_add_dist_sq_iff_angle_eq_pi_div_two
  authors: Joseph Myers
5:
  title   : Prime Number Theorem
  links   :
    website : https://example.com/pnt
28:
  title  : Folded note theorem
  note   : >-
    Circle version. Kept as a note.
"""

THOUSAND = """
Q11518:
  title: Pythagorean theorem
Q9:
  title: Only on the long list
  statement: Some.statement
"""

OVERVIEW = """
Group theory:
  Cayley's theorem: 'Equiv.Perm.subgroupOfMulAction'
  not a declaration: 'https://example.com/note'
"""

UNDERGRAD = """
Linear algebra:
  Fundamentals:
    vector space: 'Module'
    examples: ''
"""

LEAN = '''
namespace Catalan

/-- **Catalan's conjecture** is solved elsewhere. -/
@[category research solved, AMS 11,
  formal_proof using lean4 at "https://example.com/catalan"]
theorem catalans_conjecture : True := by
  sorry

/-- An open statement. -/
@[category research open, AMS 11]
theorem pillais_conjecture : True := by
  sorry

@[category research solved,
  conditional formal_proof using lean4 at "https://example.com/cond" assuming grh]
theorem conditional_case : True := by
  sorry

@[category research solved, formal_proof using other_system at "https://example.com/isabelle"]
theorem other_system_case : True := by
  sorry

@[category test, AMS 11]
theorem a_test : True := by
  sorry

end Catalan
'''


class YamlTests(unittest.TestCase):
    def test_frontmatter_and_folded_note(self):
        data = yaml_subset.parse(FRONTMATTER)
        self.assertEqual(data["msc_classification"], "51")
        self.assertEqual(data["wikipedia_links"], ["[[Pythagorean theorem]]"])
        self.assertEqual(data["lean"][0]["authors"], ["Joseph Myers"])
        hundred = yaml_subset.parse(HUNDRED)
        self.assertTrue(hundred["28"]["note"].startswith("Circle version"))
        self.assertEqual(hundred["5"]["links"]["website"], "https://example.com/pnt")


class LeanTests(unittest.TestCase):
    def test_attributes(self):
        found = parse_lean.parse_file(LEAN, "FormalConjectures/Wikipedia/Catalan.lean")
        by_name = {item["name"]: item for item in found}
        self.assertEqual(by_name["catalans_conjecture"]["qualified"], "Catalan.catalans_conjecture")
        self.assertEqual(by_name["catalans_conjecture"]["category"], "research solved")
        self.assertEqual(by_name["catalans_conjecture"]["doc_title"], "Catalan's conjecture")
        self.assertFalse(by_name["catalans_conjecture"]["proofs"][0]["conditional"])
        self.assertEqual(by_name["pillais_conjecture"]["proofs"], [])
        self.assertTrue(by_name["conditional_case"]["proofs"][0]["conditional"])
        self.assertEqual(by_name["other_system_case"]["proofs"][0]["system"], "other_system")
        self.assertIn("a_test", by_name)
        self.assertEqual(parse_lean.count_categories(LEAN), 5)


class BuildTests(unittest.TestCase):
    def build(self, conjectures=None):
        return corpus.build(
            PINS,
            yaml_subset.parse(HUNDRED),
            yaml_subset.parse(THOUSAND),
            yaml_subset.parse(UNDERGRAD),
            yaml_subset.parse(OVERVIEW),
            conjectures or [],
            corpus.index_plus({"Q11518": yaml_subset.parse(FRONTMATTER)}),
        )

    def by_id(self, rows):
        return {row["id"]: row for row in rows}

    def test_statuses_and_merge(self):
        rows = self.by_id(self.build())
        pyth = rows["Q11518"]
        self.assertEqual(pyth["formalization_status"], "formalized")
        self.assertIn("freek-4", pyth["merged_from"])
        self.assertEqual(pyth["msc"], ["51"])
        self.assertEqual(pyth["wikipedia"][0]["page"], "Pythagorean theorem")
        self.assertEqual(pyth["lean_declarations"], [
            "EuclideanGeometry.dist_sq_eq_dist_sq_add_dist_sq_iff_angle_eq_pi_div_two",
        ])
        # The 100-list entry had the decl; the 1000 entry did not. Merged status
        # follows the decl. The two lists are not both given a decl here.
        only = rows["Q9"]
        self.assertEqual(only["formalization_status"], "statement-only")
        self.assertEqual(only["statement_declarations"], ["Some.statement"])
        self.assertEqual(only["msc"], [])
        prime = rows["freek-5"]
        self.assertEqual(prime["formalization_status"], "missing")
        self.assertTrue(any(link["url"] == "https://example.com/pnt" for link in prime["links"]))
        cayley = next(row for row in rows.values() if row["title"] == "Cayley's theorem")
        self.assertEqual(cayley["formalization_status"], "formalized")
        self.assertEqual(cayley["lean_declarations"], ["Equiv.Perm.subgroupOfMulAction"])
        pointer = next(row for row in rows.values() if row["title"] == "not a declaration")
        self.assertEqual(pointer["formalization_status"], "missing")
        self.assertEqual(pointer["lean_declarations"], [])
        space = rows[[k for k, row in rows.items() if row["title"] == "vector space"][0]]
        self.assertEqual(space["formalization_status"], "formalized")
        examples = rows[[k for k, row in rows.items() if row["title"] == "examples"][0]]
        self.assertEqual(examples["formalization_status"], "missing")

    def test_conjecture_statuses_do_not_invent_a_proof(self):
        items = [item for item in parse_lean.parse_file(LEAN, "FormalConjectures/Wikipedia/Catalan.lean")
                 if item["category"] != "test"]
        rows = self.build(items)
        by_decl = {}
        for row in rows:
            for name in row["lean_declarations"] + row["statement_declarations"]:
                by_decl[name] = row
        solved = by_decl["Catalan.catalans_conjecture"]
        self.assertEqual(solved["formalization_status"], "formalized")
        self.assertEqual(solved["kind"], "conjecture")
        open_row = by_decl["Catalan.pillais_conjecture"]
        self.assertEqual(open_row["formalization_status"], "statement-only")
        self.assertEqual(open_row["lean_declarations"], [])
        conditional = by_decl["Catalan.conditional_case"]
        self.assertEqual(conditional["formalization_status"], "partly")
        other = by_decl["Catalan.other_system_case"]
        self.assertEqual(other["formalization_status"], "statement-only")
        self.assertTrue(any("isabelle" in link["url"] for link in other["links"]))
        self.assertNotIn("a_test", " ".join(by_decl))

    def test_recount_rejects_nothing_in_the_fixture(self):
        counts = corpus.recount(self.build())
        self.assertEqual(sum(counts["by_status"].values()), counts["entries"])


if __name__ == "__main__":
    unittest.main()
