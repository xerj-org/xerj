#!/usr/bin/env bash
# rg gate — one command: XERJ's agent-facing search vs an agent's first rg call.
#
#   XERJ_BIN=/path/to/xerj XERJ_URL=http://127.0.0.1:19260 bash scripts/bench/rg-gate/run.sh [dev|heldout|all]
#
# Needs: a running node that autoindexed the three bench corpora under the prefixes
# ax (xerj-6dc137b19), corp (corp-brain-6dc137b19) and ref (ref-peers-2026-12-08);
# `rg` on PATH; python3. Builds nothing, starts nothing, writes only under $OUT.
# Exit 0 = PASS (no losing cell), 1 = FAIL (losing cells listed first), 2 = usage.
set -euo pipefail
HERE="$(cd "$(dirname "$0")" && pwd)"
BENCH="${XERJ_BENCH_DATA:-/home/make/ai/xerj-bench-data}"
WHICH="${1:-dev}"
: "${XERJ_BIN:?set XERJ_BIN to the xerj binary under test}"
URL="${XERJ_URL:-http://127.0.0.1:19260}"
OUT="${OUT:-$PWD/rg-gate-$(date +%Y%m%d-%H%M%S)}"
DEV="${DEV_SET:-$BENCH/rank-eval/queries.json}"
HELDOUT="${HELDOUT_SET:-$BENCH/heldout-eval/heldout.jsonl}"
SYNTH="${SYNTH_SET:-$HERE/dev-synth.jsonl}"
ARMS="${ARMS:-mcp,cli,prefetch,rg}"
case "$WHICH" in
  dev) SETS=(--dev "$DEV" --synth "$SYNTH") ;;
  heldout) SETS=(--heldout "$HELDOUT") ;;
  all) SETS=(--dev "$DEV" --synth "$SYNTH" --heldout "$HELDOUT") ;;
  *) echo "usage: run.sh [dev|heldout|all]" >&2; exit 2 ;;
esac
RG="${RG:-$(command -v rg || true)}"
[ -x "${RG:-}" ] || { echo "ripgrep not found: put rg on PATH or set RG=/path/to/rg" >&2; exit 2; }
export RG
curl -fsS -m 5 "$URL/" >/dev/null || { echo "no node answering at $URL" >&2; exit 2; }
exec python3 "$HERE/rg_gate.py" --bin "$XERJ_BIN" --url "$URL" --home "${XERJ_GATE_HOME:-$HOME}" \
  --corpus-root "${CORPUS_ROOT:-$BENCH/corpus}" --arms "$ARMS" --out "$OUT" "${SETS[@]}"
