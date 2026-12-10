"""Schema rules: real arXiv id shapes, year encoding, MSC codes, licenses."""

from __future__ import annotations

import sys
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[2]))

from arxiv_theorems.schema import (  # noqa: E402
    canonical_arxiv_id,
    env_from_heading,
    license_allowed,
    make_statement,
    parse_msc_codes,
    validate_statement,
    year_from_arxiv_id,
)


def _record(**overrides):
    base = dict(
        statement_id="hf-permissive:1",
        arxiv_id="1501.00001",
        paper_title="A real title",
        year=2015,
        arxiv_categories=["math.AG", "math.DG"],
        msc_codes=["14J32"],
        env_type="theorem",
        label="thm:main",
        name="Main Theorem",
        statement_text="Let $X$ be a scheme.",
        source_method="hf-permissive:tex",
        source_url="https://arxiv.org/abs/1501.00001v2",
    )
    base.update(overrides)
    return make_statement(**base)


class SchemaTests(unittest.TestCase):
    def test_new_and_old_ids(self):
        self.assertEqual(canonical_arxiv_id("1501.00001v2"), "1501.00001")
        self.assertEqual(canonical_arxiv_id("arXiv:math/0501001v1"), "math/0501001")
        self.assertEqual(canonical_arxiv_id("https://arxiv.org/abs/0704.0001"), "0704.0001")
        self.assertIsNone(canonical_arxiv_id("not-an-id"))
        self.assertIsNone(canonical_arxiv_id("00AO"))

    def test_year_follows_the_identifier(self):
        self.assertEqual(year_from_arxiv_id("0704.0001"), 2007)
        self.assertIsNone(year_from_arxiv_id("0703.0001"))
        self.assertEqual(year_from_arxiv_id("1503.07177"), 2015)
        self.assertEqual(year_from_arxiv_id("math/9912015"), 1999)
        self.assertEqual(year_from_arxiv_id("math/0501001"), 2005)
        self.assertIsNone(year_from_arxiv_id("math/0704001"))
        self.assertIsNone(year_from_arxiv_id("9912.00001"))

    def test_heading_and_msc(self):
        self.assertEqual(env_from_heading("Proposition 2.1 (Ruelle inequality)"), ("proposition", "Ruelle inequality"))
        self.assertEqual(env_from_heading("Theorem A"), ("theorem", ""))
        self.assertEqual(env_from_heading("Corollary"), ("corollary", ""))
        self.assertEqual(env_from_heading("Remark 1"), (None, ""))
        codes = parse_msc_codes(
            "90C05 Linear programming 49N15 Duality theory 05Axx, 60K35"
        )
        self.assertEqual(codes, ["90C05", "49N15", "60K35"])

    def test_license_allow_list(self):
        self.assertTrue(license_allowed("http://creativecommons.org/licenses/by/4.0/"))
        self.assertTrue(license_allowed("https://creativecommons.org/publicdomain/zero/1.0"))
        self.assertFalse(license_allowed("http://arxiv.org/licenses/nonexclusive-distrib/1.0/"))
        self.assertFalse(license_allowed("http://creativecommons.org/licenses/by-sa/4.0/"))
        self.assertFalse(license_allowed(None))

    def test_rejects_empty_mismatched_and_non_math(self):
        record = _record()
        self.assertIsNone(validate_statement(record))
        record["statement_text"] = "   "
        self.assertIsNotNone(validate_statement(record))
        bad_year = _record()
        bad_year["year"] = 1999
        self.assertEqual(validate_statement(bad_year), "year does not match arxiv_id")
        bad_cat = _record()
        bad_cat["arxiv_categories"] = ["cs.LG"]
        self.assertEqual(validate_statement(bad_cat), "no math.* category")
        with self.assertRaises(ValueError):
            _record(statement_text="short")

    def test_old_id_round_trip(self):
        record = _record(
            arxiv_id="math/0501001",
            year=2005,
            source_url="https://arxiv.org/abs/math/0501001",
        )
        self.assertIsNone(validate_statement(record))


if __name__ == "__main__":
    unittest.main()
