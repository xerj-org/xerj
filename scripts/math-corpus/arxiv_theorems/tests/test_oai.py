"""OAI-PMH page parsing. The optional case reads a page captured from oaipmh.arxiv.org."""

from __future__ import annotations

import sys
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[2]))

from arxiv_theorems.sources import parse_oai_list  # noqa: E402

SAMPLE = """<?xml version="1.0" encoding="UTF-8"?>
<OAI-PMH xmlns="http://www.openarchives.org/OAI/2.0/">
  <ListRecords>
    <record>
      <header><identifier>oai:arXiv.org:1605.00167</identifier></header>
      <metadata>
        <arXiv xmlns="http://arxiv.org/OAI/arXiv/">
          <id>1605.00167</id>
          <created>2023-12-29</created>
          <updated>2024-01-01</updated>
          <title>Approximating Nash Equilibrium Via Multilinear Minimax</title>
          <categories>cs.GT math.OC</categories>
          <msc-class>90C05 Linear programming 49N15 Duality theory 05Axx, 60K35</msc-class>
          <license>http://arxiv.org/licenses/nonexclusive-distrib/1.0/</license>
        </arXiv>
      </metadata>
    </record>
    <resumptionToken>skip%3D1</resumptionToken>
  </ListRecords>
</OAI-PMH>
"""


class OaiTests(unittest.TestCase):
    def test_exact_codes_only(self):
        records, token = parse_oai_list(SAMPLE.encode("utf-8"))
        self.assertEqual(token, "skip%3D1")
        self.assertEqual(len(records), 1)
        self.assertEqual(records[0]["arxiv_id"], "1605.00167")
        self.assertEqual(records[0]["categories"], ["cs.GT", "math.OC"])
        self.assertEqual(records[0]["msc_codes"], ["90C05", "49N15", "60K35"])
        self.assertNotIn("05Axx", records[0]["msc_codes"])
        self.assertIn("nonexclusive-distrib", records[0]["license"])

    def test_captured_page_when_present(self):
        path = Path("/tmp/arxiv-theorems/samples/oai-math.xml")
        if not path.exists():
            self.skipTest("captured OAI page is not on this machine")
        records, _token = parse_oai_list(path.read_bytes())
        self.assertGreaterEqual(len(records), 400)
        with_msc = sum(1 for record in records if record["msc_codes"])
        # Exact MSC codes only. Wildcard classes such as 05Axx are dropped,
        # so this is lower than the raw msc-class element count.
        self.assertGreater(with_msc, 200)
        self.assertTrue(any(record["arxiv_id"] == "1503.07177" for record in records))


if __name__ == "__main__":
    unittest.main()
