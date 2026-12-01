"""Checkpoint resume, manifest reconciliation, and shard budget."""

from __future__ import annotations

import gzip
import json
import os
import subprocess
import sys
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[2]))

from arxiv_theorems.pipeline import UsageError, pack_wave, verify_wave  # noqa: E402
from arxiv_theorems.schema import make_statement  # noqa: E402

ROOT = Path(__file__).resolve().parents[4]


def _record(index: int, category: str = "math.AG", env: str = "theorem") -> dict:
    arxiv_id = f"1501.{index:05d}"
    return make_statement(
        statement_id=f"hf-permissive:{index}",
        arxiv_id=arxiv_id,
        paper_title=f"Paper {index}",
        year=2015,
        arxiv_categories=[category],
        msc_codes=["14J32"] if index % 2 == 0 else [],
        env_type=env,
        label=f"t:{index}",
        name="",
        statement_text=(
            f"Let $n_{index}$ be an integer greater than one. "
            + (f"unique-token-{index}-" * 40)
        ),
        source_method="hf-permissive:regex",
        source_url=f"https://arxiv.org/abs/{arxiv_id}",
    )


def _write_hf(directory: Path, records: list[dict]) -> None:
    directory.mkdir(parents=True, exist_ok=True)
    buckets: dict[str, list[dict]] = {}
    for record in records:
        buckets.setdefault(record["arxiv_categories"][0], []).append(record)
    for category, rows in buckets.items():
        with gzip.open(directory / f"{category}.jsonl.gz", "wt", encoding="utf-8") as handle:
            for row in rows:
                handle.write(json.dumps(row) + "\n")


def _universe() -> dict:
    return {
        "query": "cat:math.*",
        "endpoint": "https://export.arxiv.org/api/query",
        "fetched_at": "2026-12-01T00:00:00Z",
        "total_results": 711497,
        "feed_updated": "2026-12-01T00:00:00Z",
    }


class PipelineTests(unittest.TestCase):
    def test_pack_resume_does_not_duplicate_or_rewrite(self):
        tmp = Path(self.id().replace(".", "_"))
        # Use a real temporary directory via TemporaryDirectory semantics.
        import tempfile

        with tempfile.TemporaryDirectory() as raw:
            root = Path(raw)
            hf = root / "hf"
            records = [_record(i, "math.AG" if i % 2 == 0 else "math.NT", "lemma" if i % 3 == 0 else "theorem") for i in range(1, 31)]
            _write_hf(hf, records)
            out = root / "wave"
            first = pack_wave(
                hf_dir=hf,
                live_paths=[],
                oai_dirs=[],
                out_dir=out,
                max_bytes=900,
                universe=_universe(),
                sources=[],
                skipped={},
            )
            self.assertGreater(first["added"], 0)
            self.assertLess(first["statements"], 30)
            checksums = (out / "SHA256SUMS").read_bytes()
            manifest = json.loads((out / "manifest.json").read_text(encoding="utf-8"))
            second = pack_wave(
                hf_dir=hf,
                live_paths=[],
                oai_dirs=[],
                out_dir=out,
                max_bytes=900,
                universe=_universe(),
                sources=[],
                skipped={},
            )
            self.assertEqual(second["added"], 0)
            self.assertEqual((out / "SHA256SUMS").read_bytes(), checksums)
            self.assertEqual(manifest["committed"]["statements"], first["statements"])
            self.assertEqual(verify_wave(out), [])
            raised = pack_wave(
                hf_dir=hf,
                live_paths=[],
                oai_dirs=[],
                out_dir=out,
                max_bytes=20000,
                universe=_universe(),
                sources=[],
                skipped={},
            )
            self.assertGreater(raised["statements"], first["statements"])
            ids = []
            for path in (out / "shards").rglob("*.jsonl.gz"):
                with gzip.open(path, "rt", encoding="utf-8") as handle:
                    ids.extend(json.loads(line)["id"] for line in handle if line.strip())
            self.assertEqual(len(ids), len(set(ids)))
            self.assertEqual(verify_wave(out), [])
            committed = json.loads((out / "manifest.json").read_text(encoding="utf-8"))["committed"]
            self.assertEqual(sum(committed["by_env_type"].values()), committed["statements"])
            self.assertEqual(sum(committed["by_source_method"].values()), committed["statements"])
            self.assertEqual(sum(committed["by_year"].values()), committed["statements"])
            self.assertEqual(sum(committed["by_msc_2digit_primary"].values()), committed["statements"])
            self.assertIn("unknown", committed["by_msc_2digit_primary"])
            self.assertIn("14", committed["by_msc_2digit_primary"])

    def test_zero_budget_and_symlink_write_nothing(self):
        import tempfile

        with tempfile.TemporaryDirectory() as raw:
            root = Path(raw)
            hf = root / "hf"
            _write_hf(hf, [_record(1)])
            missing = root / "does-not-exist"
            with self.assertRaises(UsageError):
                pack_wave(
                    hf_dir=hf,
                    live_paths=[],
                    oai_dirs=[],
                    out_dir=missing,
                    max_bytes=0,
                    universe=_universe(),
                    sources=[],
                    skipped={},
                )
            self.assertFalse(missing.exists())
            out = root / "out"
            out.mkdir()
            outside = root / "outside"
            outside.write_text("safe", encoding="utf-8")
            link = out / "shards"
            link.symlink_to(outside, target_is_directory=True)
            with self.assertRaises(UsageError):
                pack_wave(
                    hf_dir=hf,
                    live_paths=[],
                    oai_dirs=[],
                    out_dir=out,
                    max_bytes=5000,
                    universe=_universe(),
                    sources=[],
                    skipped={},
                )
            self.assertEqual(outside.read_text(encoding="utf-8"), "safe")

    def test_verify_fails_when_manifest_count_is_wrong(self):
        import tempfile

        with tempfile.TemporaryDirectory() as raw:
            root = Path(raw)
            hf = root / "hf"
            _write_hf(hf, [_record(1), _record(2)])
            out = root / "wave"
            pack_wave(
                hf_dir=hf,
                live_paths=[],
                oai_dirs=[],
                out_dir=out,
                max_bytes=50000,
                universe=_universe(),
                sources=[],
                skipped={},
            )
            self.assertEqual(verify_wave(out), [])
            manifest_path = out / "manifest.json"
            manifest = json.loads(manifest_path.read_text(encoding="utf-8"))
            manifest["committed"]["statements"] = manifest["committed"]["statements"] + 1
            manifest_path.write_text(json.dumps(manifest), encoding="utf-8")
            problems = verify_wave(out)
            self.assertTrue(any("statements" in item or "checksum" in item for item in problems))

    def test_cli_verify_missing_dir_exits_2(self):
        import tempfile

        env = {**os.environ, "PYTHONPATH": str(Path(__file__).resolve().parents[2])}
        with tempfile.TemporaryDirectory() as raw:
            missing = Path(raw) / "missing"
            completed = subprocess.run(
                [sys.executable, "-m", "arxiv_theorems", "verify", "--data-dir", str(missing)],
                cwd=ROOT,
                env=env,
                capture_output=True,
                text=True,
            )
            self.assertEqual(completed.returncode, 2)
            self.assertFalse(missing.exists())
            discarded = subprocess.run(
                f"{sys.executable} -m arxiv_theorems verify --data-dir {missing}; "
                f"{sys.executable} -m arxiv_theorems verify --data-dir {missing}",
                cwd=ROOT,
                env=env,
                capture_output=True,
                text=True,
                shell=True,
            )
            self.assertNotEqual(discarded.returncode, 0)
            self.assertFalse(missing.exists())


if __name__ == "__main__":
    unittest.main()
