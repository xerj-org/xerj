"""Regression checks for the recorded AgentQuery run."""

import json
import tempfile
import unittest
from pathlib import Path

import verify


class HeadToHeadTest(unittest.TestCase):
    def test_missing_accuracy_is_not_a_loss(self):
        archive = Path(__file__).parent / "xerj-rc108-run" / "results.json"
        data = json.loads(archive.read_text(encoding="utf-8"))
        missed = next(t["xerj"] for t in data["tasks"] if not t["xerj"]["hit_accurate"])
        del missed["hit_accurate"]
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp) / "results.json"
            path.write_text(json.dumps(data), encoding="utf-8")
            self.assertIn("hit_accurate", "\n".join(verify.verify(path)))

    def test_wrong_winner_with_matching_totals_is_rejected(self):
        archive = Path(__file__).parent / "xerj-rc108-run" / "results.json"
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp) / "results.json"
            for metric, replacement in (("token", "grep"), ("accuracy", "xerj"), ("latency", "xerj")):
                with self.subTest(metric=metric):
                    data = json.loads(archive.read_text(encoding="utf-8"))
                    key = f"{metric}_winner"
                    task = data["tasks"][0]
                    old = task[key]
                    self.assertNotEqual(old, replacement)
                    task[key] = replacement
                    counts = data[f"{metric}_head_to_head"]
                    counts["ties" if old == "tie" else f"{old}_wins"] -= 1
                    counts[f"{replacement}_wins"] += 1
                    path.write_text(json.dumps(data), encoding="utf-8")
                    errors = "\n".join(verify.verify(path))
                    self.assertIn(f"task[0].{key}", errors)
                    self.assertIn(f"{metric}_head_to_head", errors)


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
