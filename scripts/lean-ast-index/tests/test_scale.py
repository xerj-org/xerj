"""Selection and source-scan tests. Counts of the full extract are not
hard-coded here; they are checked against the run report when it exists.
"""

from __future__ import annotations

import unittest

from lean_ast_index.scale import scan_lean_source, select_reservoir

SAMPLE = """
namespace Demo

@[simp] theorem toy (n : Nat) : n = n := rfl

@[stacks 08YG]
class SpectralSpace (X : Type) where
  ok : True

end Demo
"""


class SelectTests(unittest.TestCase):
    def test_open_math_is_eligible_and_named_projects_are_cross_referenced(self):
        rows = [
            {"id": "a", "name": "widgets", "math_related": "flag=yes", "package_license": "MIT",
             "git_url": "https://example.invalid/widgets.git", "full_name": "acme/widgets"},
            {"id": "b", "name": "mathlib", "math_related": "flag=yes", "package_license": "Apache-2.0",
             "git_url": "https://example.invalid/mathlib.git", "full_name": "leanprover-community/mathlib"},
            {"id": "c", "name": "secret", "math_related": "flag=yes", "package_license": "GPL-3.0",
             "git_url": "https://example.invalid/secret.git", "full_name": "acme/secret"},
            {"id": "d", "name": "notes", "math_related": "flag=no", "package_license": "MIT",
             "git_url": "https://example.invalid/notes.git", "full_name": "acme/notes"},
            {"id": "e", "name": "PFR", "math_related": True, "package_license": "Apache-2.0",
             "git_url": "https://example.invalid/pfr.git", "full_name": "teorth/PFR"},
        ]
        eligible, skipped = select_reservoir(rows)
        self.assertEqual([row["name"] for row in eligible], ["widgets"])
        reasons = {row["name"]: row["reason"] for row in skipped}
        self.assertIn("mathlib4", reasons["mathlib"])
        self.assertIn("GPL-3.0", reasons["secret"])
        self.assertIn("skipped by name", reasons["PFR"])


class ScanTests(unittest.TestCase):
    def test_namespace_attribute_and_kind(self):
        rows = scan_lean_source(SAMPLE, "Demo.lean")
        by_name = {row["name"]: row for row in rows}
        self.assertEqual(by_name["Demo.toy"]["decl_kind"], "theorem")
        self.assertEqual(by_name["Demo.toy"]["attrs"], ["simp"])
        self.assertEqual(by_name["Demo.toy"]["extract_mode"], "source-ast")
        self.assertIsNone(by_name["Demo.toy"]["conclusion_head"])
        self.assertEqual(by_name["Demo.SpectralSpace"]["attrs"], ["stacks"])
        self.assertEqual(by_name["Demo.SpectralSpace"]["decl_kind"], "class")
        self.assertEqual(by_name["Demo.SpectralSpace"]["span_start_line"], 7)


if __name__ == "__main__":
    unittest.main()
