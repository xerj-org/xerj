#!/usr/bin/env python3
"""Unit tests for scripts/release/gen_scorecard.py (#1802)."""

from __future__ import annotations

import json
import sys
import tempfile
import unittest
from pathlib import Path

SCRIPT_DIR = Path(__file__).resolve().parent
REPO_ROOT = SCRIPT_DIR.parents[1]
sys.path.insert(0, str(SCRIPT_DIR))

import gen_scorecard  # noqa: E402


def collect_cells(obj: object) -> list[dict]:
    """Recursively collect every metric cell dict from a scorecard structure."""
    found: list[dict] = []
    if isinstance(obj, dict):
        if "status" in obj and "value" in obj and "source" in obj:
            found.append(obj)
        else:
            for v in obj.values():
                found.extend(collect_cells(v))
    elif isinstance(obj, list):
        for item in obj:
            found.extend(collect_cells(item))
    return found


class GenScorecardTests(unittest.TestCase):
    def test_empty_repo_marks_every_cell_unmeasured(self) -> None:
        """Honesty invariant: missing benchmark artifacts must NEVER fabricate numbers."""
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            card = gen_scorecard.build_scorecard(root, version="v1.0.0-test")
            cells = collect_cells(card)
            self.assertGreater(len(cells), 20)
            for c in cells:
                self.assertEqual(
                    c["status"],
                    "unmeasured",
                    f"expected unmeasured on empty tree, got {c}",
                )
                self.assertIsNone(c["value"])
            md = gen_scorecard.render_markdown(card)
            self.assertIn("unmeasured", md)
            self.assertIn("v1.0.0-test", md)

    def test_partial_synthetic_fixture_extracts_exact_values_and_preserves_losses(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            aq_path = root / gen_scorecard.SRC_AGENTQUERY_LOCAL
            aq_path.parent.mkdir(parents=True, exist_ok=True)
            aq_path.write_text(
                json.dumps(
                    {
                        "schema_version": "agentquery-bench-v1",
                        "grep_tool": "grep",
                        "token_savings_pct": 62.5,
                        "xerj": {
                            "tasks_total": 2,
                            "tasks_accurate": 1,
                            "accuracy_pct": 50.0,
                            "total_est_tokens": 150,
                            "total_calls": 2,
                            "wall_ms_p50": 3.5,
                            "wall_ms_p95": 5.0,
                        },
                        "grep": {
                            "tasks_total": 2,
                            "tasks_accurate": 2,
                            "accuracy_pct": 100.0,
                            "total_est_tokens": 400,
                            "total_calls": 3,
                            "wall_ms_p50": 8.0,
                            "wall_ms_p95": 11.0,
                        },
                        "token_head_to_head": {"xerj_wins": 1, "grep_wins": 1, "ties": 0},
                        "accuracy_head_to_head": {"xerj_wins": 0, "grep_wins": 1, "ties": 1},
                        "latency_head_to_head": {"xerj_wins": 2, "grep_wins": 0, "ties": 0},
                        "tasks": [
                            {
                                "task": {"id": "t-loss", "kind": "search"},
                                "xerj": {"hit_accurate": False, "est_tokens": 100},
                                "grep": {"hit_accurate": True, "est_tokens": 50},
                                "accuracy_winner": "grep",
                                "token_winner": "grep",
                                "latency_winner": "xerj",
                            }
                        ],
                    }
                ),
                encoding="utf-8",
            )

            card = gen_scorecard.build_scorecard(root, version="v1.0.0-rc.108")
            aq = card["agentquery_bench_local"]
            self.assertEqual(aq["status"], "measured")
            self.assertEqual(aq["xerj_accuracy_pct"]["value"], 50.0)
            self.assertEqual(aq["grep_accuracy_pct"]["value"], 100.0)
            self.assertEqual(aq["token_savings_pct"]["value"], 62.5)
            self.assertEqual(len(aq["xerj_losses"]), 1)
            self.assertEqual(aq["xerj_losses"][0]["id"], "t-loss")
            # Missing suites remain strictly unmeasured.
            self.assertEqual(card["decisions_calibration"]["status"], "unmeasured")
            self.assertEqual(card["engine_vs_elasticsearch"]["status"], "unmeasured")

            md = gen_scorecard.render_markdown(card)
            self.assertIn("t-loss", md)
            self.assertIn("unmeasured", md)

    def test_es_recall_comes_from_the_scorecard_including_missing_values(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            path = root / gen_scorecard.SRC_ES_SCORECARD
            path.parent.mkdir(parents=True)
            # The engine table is measured even when the recall row is absent.
            latency = "| kNN k=10 (p50 ms) | 1.76 | 2.08 | 1.18× | TIE |\n"
            for row, xerj, es in (
                ("| kNN recall@10 | 98% | 94% | 1.04× | WIN |", "98%", "94%"),
                ("| kNN recall@10 | 98% | | — | N/A |", "98%", None),
                ("", None, None),
            ):
                with self.subTest(row=row):
                    path.write_text(latency + row, encoding="utf-8")
                    card = gen_scorecard.build_scorecard(root, version="v1-test")
                    self.assertIn(
                        f"| kNN recall@10 | {xerj or 'unmeasured'} | {es or 'unmeasured'} |",
                        gen_scorecard.render_markdown(card),
                    )
                    metric = card["engine_vs_elasticsearch"]["knn_recall_at_10_es"]
                    self.assertEqual(metric["value"], es)
                    self.assertEqual(metric["source"], gen_scorecard.SRC_ES_SCORECARD)
                    self.assertEqual(metric["status"], "measured" if es else "unmeasured")
                    # A previously generated v1 card has no ES recall cell.
                    del card["engine_vs_elasticsearch"]["knn_recall_at_10_es"]
                    self.assertIn(
                        f"| kNN recall@10 | {xerj or 'unmeasured'} | unmeasured |",
                        gen_scorecard.render_markdown(card),
                    )

    def test_real_repo_every_measured_cell_traces_to_existing_file(self) -> None:
        card = gen_scorecard.build_scorecard(REPO_ROOT)
        cells = collect_cells(card)
        measured = [c for c in cells if c["status"] == "measured"]
        self.assertGreater(len(measured), 25, "expected real repo benchmarks to populate cells")
        for c in measured:
            self.assertTrue(c["source"], f"measured cell missing source: {c}")
            src_path = REPO_ROOT / c["source"]
            self.assertTrue(
                src_path.is_file(),
                f"measured cell cites nonexistent file {c['source']}: {c}",
            )

        # Engine scorecard losses (4 read-under-write p99 cells) must be preserved.
        es = card["engine_vs_elasticsearch"]
        self.assertEqual(es["status"], "measured")
        self.assertEqual(es["losses"]["value"], 4)
        self.assertEqual(len(es["loss_rows"]), 4)

        # Calibration gate must be measured and pass.
        cal = card["decisions_calibration"]
        self.assertEqual(cal["status"], "measured")
        self.assertTrue(cal["meets_gate"]["value"])

        # CLI main writes both outputs cleanly into a temp dir.
        with tempfile.TemporaryDirectory() as tmp:
            out_md = Path(tmp) / "RELEASE_SCORECARD.md"
            out_json = Path(tmp) / "RELEASE_SCORECARD.json"
            rc = gen_scorecard.main(
                [
                    "--repo-root",
                    str(REPO_ROOT),
                    "--version",
                    "v1.0.0-rc.108",
                    "--out-md",
                    str(out_md),
                    "--out-json",
                    str(out_json),
                ]
            )
            self.assertEqual(rc, 0)
            self.assertTrue(out_md.is_file())
            self.assertTrue(out_json.is_file())
            loaded = json.loads(out_json.read_text(encoding="utf-8"))
            self.assertEqual(loaded["version"], "v1.0.0-rc.108")


if __name__ == "__main__":
    unittest.main()
