#!/usr/bin/env bash
# Build the Mathlib declaration catalog from cached oleans.
#
# Pins, checked before anything is written:
#   mathlib  02a839bc624a28155c9f37ede1e7945c955633f4
#   lean     v4.37.0-rc1
#
# The Mathlib checkout is not part of this repository. Set MATHLIB_SRC to a
# checkout of that commit. When the variable is unset, the script uses
# /tmp/mathlib-index/mathlib4 and fetches the commit if that directory is
# empty. `lake exe cache get` downloads precompiled oleans. DumpDecls.lean
# then imports them. It does not elaborate Mathlib's sources.
#
# Output (gitignored): scripts/mathlib-index/out/
#   records/decls-NNN.jsonl   one JSON object per declaration
#   module_docs.jsonl         module docstrings
#   cross_refs.jsonl          @[wikidata], @[stacks], and the other
#                             Mathlib cross-reference attributes
#   extract-stats.json        counts and timings

set -euo pipefail

PIN=02a839bc624a28155c9f37ede1e7945c955633f4
LEAN_TAG=v4.37.0-rc1
ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
MATHLIB="${MATHLIB_SRC:-/tmp/mathlib-index/mathlib4}"
OUT="${MATHLIB_DECL_OUT:-$ROOT/scripts/mathlib-index/out}"
export PATH="${HOME}/.elan/bin:${PATH}"

if ! command -v lake >/dev/null 2>&1; then
  echo "extract: lake is not on PATH. Install elan with the ${LEAN_TAG} toolchain." >&2
  exit 1
fi

ver="$(lean --version 2>/dev/null || true)"
case "$ver" in
  *"${LEAN_TAG}"*) ;;
  *)
    echo "extract: lean --version is '${ver}', expected ${LEAN_TAG}." >&2
    exit 1
    ;;
esac

if [[ ! -d "$MATHLIB/.git" ]]; then
  mkdir -p "$(dirname "$MATHLIB")"
  git init "$MATHLIB"
  git -C "$MATHLIB" remote add origin https://github.com/leanprover-community/mathlib4.git
  git -C "$MATHLIB" fetch --depth 1 origin "$PIN"
  git -C "$MATHLIB" checkout --detach FETCH_HEAD
fi

head="$(git -C "$MATHLIB" rev-parse HEAD)"
if [[ "$head" != "$PIN" ]]; then
  echo "extract: ${MATHLIB} is ${head}, not ${PIN}." >&2
  exit 1
fi

toolchain="$(tr -d '[:space:]' < "$MATHLIB/lean-toolchain")"
if [[ "$toolchain" != "leanprover/lean4:${LEAN_TAG}" ]]; then
  echo "extract: lean-toolchain is '${toolchain}'." >&2
  exit 1
fi

if [[ ! -f "$MATHLIB/.lake/build/lib/lean/Mathlib.olean" ]]; then
  (cd "$MATHLIB" && lake exe cache get)
fi

rm -rf "$OUT"
mkdir -p "$OUT"
start="$(date +%s.%N)"
set +e
(cd "$MATHLIB" && MATHLIB_DECL_OUT="$OUT" lake env lean "$ROOT/scripts/mathlib-index/DumpDecls.lean")
ec=$?
set -e
end="$(date +%s.%N)"
python3 - "$start" "$end" "$ec" "$OUT/extract-stats.json" << 'PY'
import json, sys
from pathlib import Path
start, end, ec, path = sys.argv[1:]
wall = float(end) - float(start)
print(f"extract: exit={ec} wall_s={wall:.3f}")
stats = Path(path)
if stats.exists():
    doc = json.loads(stats.read_text())
    doc["wall_s"] = round(wall, 3)
    doc["exit"] = int(ec)
    stats.write_text(json.dumps(doc, indent=2) + "\n")
    print(
        f"extract: declarations={doc.get('declarations')} "
        f"walk_ms={doc.get('walk_ms')} bytes={doc.get('record_bytes')}"
    )
raise SystemExit(int(ec))
PY
