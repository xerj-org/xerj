#!/usr/bin/env python3
"""Build the math-reference-canon inputs.

Reads open encyclopedias, writes ``canon-manifest.json``, MSC-sharded JSONL,
and ``recipe.toml`` for ``xerj corpus build``. Raw clones and HTTP cache stay
under ``--cache`` and are not part of the pack.
"""

from __future__ import annotations

import argparse
import sys
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))

from mathcanon.pipeline import build  # noqa: E402


def main(argv: list[str] | None = None) -> int:
    repo = Path(__file__).resolve().parents[2]
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--cache",
        type=Path,
        default=Path("/tmp/math-canon-cache"),
        help="clone and HTTP cache directory (not committed)",
    )
    parser.add_argument(
        "--pack",
        type=Path,
        default=repo / "tools" / "packs" / "math-reference-canon",
    )
    parser.add_argument("--jobs", type=int, default=4)
    args = parser.parse_args(argv)
    build(args.cache, args.pack, jobs=args.jobs)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
