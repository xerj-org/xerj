"""Regression checks for reference coverage in the recorded AgentQuery run."""

import json
import tempfile
import unittest
from pathlib import Path

import verify


class ReferenceCoverageTest(unittest.TestCase):
    def test_archived_partial_hits_and_incorrect_coverage(self):
        archive = Path(__file__).parent / "xerj-rc108-run" / "results.json"
        self.assertEqual(verify.verify(archive), [])
        data = json.loads(archive.read_text(encoding="utf-8"))
        data["reference_coverage"] = {
            "tasks": 4,
            "xerj": {"fully_covered": 2, "full_coverage_pct": 50, "mean_file_recall_pct": 77.86},
            "grep": {"fully_covered": 4, "full_coverage_pct": 100, "mean_file_recall_pct": 100},
        }
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp) / "results.json"
            path.write_text(json.dumps(data), encoding="utf-8")
            self.assertEqual(verify.verify(path), [])
            # Both arms hit 4/4, but two XERJ hits are partial (5/7 and 2/5).
            data["reference_coverage"]["xerj"] = data["reference_coverage"]["grep"]
            path.write_text(json.dumps(data), encoding="utf-8")
            errors = "\n".join(verify.verify(path))
            for field in ("fully_covered", "full_coverage_pct", "mean_file_recall_pct"):
                self.assertIn(f"reference_coverage.xerj.{field}", errors)
