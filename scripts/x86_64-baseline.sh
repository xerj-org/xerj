#!/usr/bin/env bash
# ─────────────────────────────────────────────────────────────────────────────
# x86_64-baseline.sh — fail an x86_64 release build that leaked AVX/AVX2/BMI2/
# FMA instructions onto its unconditional execution path (#2161, #4078).
#
# Why static instruction-presence alone is not enough:
#   Even a clean x86-64-v2 release binary legitimately contains ~2,800 BMI2 and
#   ~1,700–1,900 AVX2/FMA instructions inside runtime-CPUID-dispatched kernels
#   (`#[target_feature(enable = "avx2,fma")]` in `xerj-vector`, plus `ring`,
#   `memchr`, `crc32fast`, and `simd-json`). Those paths never execute on a
#   pre-Haswell CPU.
#
#   In v1.0.0-rc.107 (#4078), `rustc` compiled the 52 MiB fat-LTO Rust graph at
#   `x86-64-v2` (1 BMI2 instruction total), while statically linked C archives
#   (jemalloc, vendored OpenSSL, SQLite, tree-sitter) compiled at `x86-64-v3`
#   (11,741 BMI2 instructions) and crashed at startup with SIGILL on `shlx`
#   inside jemalloc's `sc_data_init` before `--version` could print.
#
# What this gate checks:
#   1. `--check-rustc-cfg <target>` (all four x86_64 release targets, any OS):
#      prints Cargo's effective `target_feature` set for `<target>` into the
#      build log and fails if the baseline lacks `x86-64-v2` (`sse4.2`,
#      `popcnt`, `cmpxchg16b`) or enables any `x86-64-v3+` baseline feature
#      (`avx`, `avx2`, `bmi1`, `bmi2`, `f16c`, `fma`, `lzcnt`, `movbe`,
#      `xsave`, `avx512f`). Catches an ambient `RUSTFLAGS` /
#      `CARGO_ENCODED_RUSTFLAGS` override on Linux, macOS, and Windows alike.
#   2. `<path/to/xerj>` (Linux x86_64 ELF binaries, gnu and musl):
#      logs `objdump -d` BMI2 and AVX2/FMA mnemonic counts for build-log
#      observability, then executes `--version` and `--help` under
#      `qemu-x86_64 -cpu Nehalem` (exact `x86-64-v2`: SSE4.2 + POPCNT, no AVX,
#      AVX2, BMI1, BMI2, or FMA). Runtime-dispatched kernels read Nehalem's
#      CPUID and take their SSE4.2/scalar paths; any unguarded v3 instruction
#      on the startup or CLI path raises SIGILL and fails the release job.
#
# Usage:
#   scripts/x86_64-baseline.sh --self-test
#   scripts/x86_64-baseline.sh --check-rustc-cfg x86_64-unknown-linux-musl
#   scripts/x86_64-baseline.sh [--cpu Nehalem] path/to/xerj
# ─────────────────────────────────────────────────────────────────────────────
set -euo pipefail

die() { echo "x86_64-baseline.sh: $*" >&2; exit 1; }

REQUIRED_V2_FEATURES="cmpxchg16b popcnt sse4.2"
FORBIDDEN_V3_FEATURES="avx avx2 avx512f bmi1 bmi2 f16c fma lzcnt movbe xsave"

# Validate `rustc --print cfg` lines on stdin. Returns 0 iff all x86-64-v2
# baseline features are enabled and no x86-64-v3+ baseline feature is enabled.
check_cfg_stream() {
  local label="${1:-<stdin>}"
  local features
  features=$(grep -E '^target_feature="' | sed 's/^target_feature="//; s/"$//' | sort -u || true)
  if [ -z "$features" ]; then
    echo "x86_64-baseline.sh: ${label}: no target_feature lines in rustc cfg output" >&2
    return 1
  fi

  local req
  for req in $REQUIRED_V2_FEATURES; do
    if ! printf '%s\n' "$features" | grep -qx "$req"; then
      echo "x86_64-baseline.sh: ${label}: missing required x86-64-v2 feature '${req}' (effective features: $(printf '%s' "$features" | tr '\n' ' '))" >&2
      return 1
    fi
  done

  local bad
  for bad in $FORBIDDEN_V3_FEATURES; do
    if printf '%s\n' "$features" | grep -qx "$bad"; then
      echo "x86_64-baseline.sh: ${label}: forbidden x86-64-v3+ baseline feature '${bad}' is enabled (effective features: $(printf '%s' "$features" | tr '\n' ' '))" >&2
      return 1
    fi
  done
  return 0
}

# Run `$1 --version` and `$1 --help` under `qemu-x86_64 -cpu $2`.
# Separate stdout from stderr: jemalloc legitimately warns on stderr under
# user-mode QEMU (`MADV_DONTNEED does not work`), while the version banner is
# written to stdout.
run_under_qemu() {
  local bin="$1" cpu="$2" expect_prefix="${3:-xerj v}"
  local tmpdir rc out err
  tmpdir=$(mktemp -d "${TMPDIR:-/tmp}/xerj-x86v2-XXXXXX")

  set +e
  qemu-x86_64 -cpu "$cpu" "$bin" --version >"$tmpdir/ver.out" 2>"$tmpdir/ver.err"
  rc=$?
  set -e
  out=$(tr -d '\r' <"$tmpdir/ver.out")
  err=$(cat "$tmpdir/ver.err")
  if [ "$rc" -ne 0 ]; then
    rm -rf "$tmpdir"
    echo "x86_64-baseline.sh: $bin --version failed under qemu-x86_64 -cpu ${cpu} (exit ${rc}; 132 = SIGILL):" >&2
    [ -n "$err" ] && printf '%s\n' "$err" >&2
    return 1
  fi
  case "$out" in
    "${expect_prefix}"*) ;;
    *)
      rm -rf "$tmpdir"
      echo "x86_64-baseline.sh: $bin --version printed '${out}', expected prefix '${expect_prefix}'" >&2
      return 1
      ;;
  esac

  set +e
  qemu-x86_64 -cpu "$cpu" "$bin" --help >"$tmpdir/help.out" 2>"$tmpdir/help.err"
  rc=$?
  set -e
  err=$(cat "$tmpdir/help.err")
  rm -rf "$tmpdir"
  if [ "$rc" -ne 0 ]; then
    echo "x86_64-baseline.sh: $bin --help failed under qemu-x86_64 -cpu ${cpu} (exit ${rc}; 132 = SIGILL):" >&2
    [ -n "$err" ] && printf '%s\n' "$err" >&2
    return 1
  fi
  printf '%s\n' "$out"
  return 0
}

log_mnemonic_counts() {
  local bin="$1"
  command -v objdump >/dev/null 2>&1 || return 0
  local counts
  counts=$(objdump -d "$bin" 2>/dev/null | awk '
    /\t(shlx|shrx|sarx|rorx|bzhi|pdep|pext|mulx|andn)([ \t]|$)/ { bmi2++ }
    /\t(vfmadd[0-9a-z]*|vpbroadcast[0-9a-z]*|vperm2i128|vpermq)([ \t]|$)/ { avx2++ }
    END { printf "bmi2=%d avx2_fma=%d", bmi2 + 0, avx2 + 0 }
  ' || true)
  if [ -n "$counts" ]; then
    echo "x86_64-baseline.sh: $bin static mnemonics (includes runtime-dispatched kernels): ${counts}"
  fi
}

self_test() {
  local v2_cfg v3_cfg v1_cfg
  v2_cfg=$(printf '%s\n' \
    'target_arch="x86_64"' \
    'target_feature="cmpxchg16b"' \
    'target_feature="fxsr"' \
    'target_feature="popcnt"' \
    'target_feature="sse"' \
    'target_feature="sse2"' \
    'target_feature="sse3"' \
    'target_feature="sse4.1"' \
    'target_feature="sse4.2"' \
    'target_feature="ssse3"')
  printf '%s\n' "$v2_cfg" | check_cfg_stream "self-test-v2" \
    || die "self-test: clean x86-64-v2 cfg should pass"

  v3_cfg=$(printf '%s\n%s\n%s\n' "$v2_cfg" 'target_feature="avx2"' 'target_feature="bmi2"')
  if printf '%s\n' "$v3_cfg" | check_cfg_stream "self-test-v3" 2>/dev/null; then
    die "self-test: x86-64-v3 cfg with avx2/bmi2 must fail"
  fi

  v1_cfg=$(printf '%s\n' 'target_feature="sse"' 'target_feature="sse2"')
  if printf '%s\n' "$v1_cfg" | check_cfg_stream "self-test-v1" 2>/dev/null; then
    die "self-test: x86-64-v1 cfg without sse4.2/popcnt must fail"
  fi

  # On an x86_64 Linux host with qemu-x86_64 and a C compiler, also exercise
  # the real ELF execution gate on a clean v2 binary and a deliberate BMI2
  # `shlx` binary (reproducing jemalloc's #4078 startup crash).
  local cc_bin=""
  if [ "$(uname -s 2>/dev/null || true)" = "Linux" ] && [ "$(uname -m 2>/dev/null || true)" = "x86_64" ]; then
    if command -v gcc >/dev/null 2>&1; then cc_bin=gcc
    elif command -v cc >/dev/null 2>&1; then cc_bin=cc
    fi
  fi
  if [ -n "$cc_bin" ] && command -v qemu-x86_64 >/dev/null 2>&1; then
    local td
    td=$(mktemp -d "${TMPDIR:-/tmp}/xerj-x86v2-selftest-XXXXXX")
    cat >"$td/probe.c" <<'EOF'
#include <stdint.h>
#include <stdio.h>
int main(int argc, char **argv) {
    volatile uint64_t x = (uint64_t)argc;
    volatile uint64_t s = 6;
#ifdef EMIT_BMI2_SHLX
    uint64_t out;
    __asm__ volatile("shlx %1, %2, %0" : "=r"(out) : "r"(s), "r"(x));
    if (out == 0xdeadbeefULL) return 2;
#else
    uint64_t out = x << s;
    if (out == 0xdeadbeefULL) return 2;
#endif
    (void)argv;
    puts("xerj v0.0.0-selftest");
    return 0;
}
EOF
    "$cc_bin" -O2 -march=x86-64-v2 "$td/probe.c" -o "$td/probe_v2"
    "$cc_bin" -O2 -march=x86-64-v3 -DEMIT_BMI2_SHLX "$td/probe.c" -o "$td/probe_v3"

    if ! run_under_qemu "$td/probe_v2" "Nehalem" "xerj v" >/dev/null; then
      rm -rf "$td"
      die "self-test: x86-64-v2 probe binary failed under qemu-x86_64 -cpu Nehalem"
    fi
    if run_under_qemu "$td/probe_v3" "Nehalem" "xerj v" >/dev/null 2>&1; then
      rm -rf "$td"
      die "self-test: BMI2 shlx probe binary unexpectedly succeeded under qemu-x86_64 -cpu Nehalem"
    fi
    rm -rf "$td"
  fi

  echo "x86_64-baseline.sh: self-test ok"
}

check_rustc_cfg() {
  local target="$1"
  command -v cargo >/dev/null 2>&1 || die "cargo is not on PATH"
  local manifest_args=()
  if [ ! -f "Cargo.toml" ] && [ -f "engine/Cargo.toml" ]; then
    manifest_args=(--manifest-path engine/Cargo.toml)
  fi
  local cfg_out features_line
  cfg_out=$(cargo rustc "${manifest_args[@]}" --release --locked --target "$target" -p xerj-vector --lib -- --print cfg)
  features_line=$(printf '%s\n' "$cfg_out" | grep -E '^target_feature="' | sed 's/^target_feature="//; s/"$//' | sort -u | tr '\n' ' ' | sed 's/ $//')
  echo "x86_64-baseline.sh: ${target} effective rustc target_feature: ${features_line}"
  printf '%s\n' "$cfg_out" | check_cfg_stream "$target" \
    || die "${target} violates the x86-64-v2 rustc baseline (check engine/.cargo/config.toml and ambient RUSTFLAGS / CARGO_ENCODED_RUSTFLAGS)"
}

CPU="Nehalem"
BIN=""
SELF_TEST=0
CFG_TARGET=""

while [ $# -gt 0 ]; do
  case "$1" in
    --cpu) CPU="${2:-}"; shift ;;
    --self-test) SELF_TEST=1 ;;
    --check-rustc-cfg) CFG_TARGET="${2:-}"; shift ;;
    -h|--help)
      awk 'NR>1 && /^#/ {sub(/^# ?/, ""); print; next} NR>1 {exit}' "$0"
      exit 0
      ;;
    -*)
      die "unknown flag: $1"
      ;;
    *)
      if [ -n "$BIN" ]; then
        die "unexpected argument: $1"
      fi
      BIN="$1"
      ;;
  esac
  shift
done

if [ "$SELF_TEST" -eq 1 ]; then
  self_test
  [ -z "$CFG_TARGET" ] && [ -z "$BIN" ] && exit 0
fi

if [ -n "$CFG_TARGET" ]; then
  check_rustc_cfg "$CFG_TARGET"
  [ -z "$BIN" ] && exit 0
fi

[ -n "$CPU" ] || die "--cpu MODEL must not be empty"
[ -n "$BIN" ] || die "binary path (or --self-test / --check-rustc-cfg <target>) is required"
[ -f "$BIN" ] || die "not a file: $BIN"
command -v qemu-x86_64 >/dev/null 2>&1 || die "qemu-x86_64 is not on PATH (install qemu-user)"

log_mnemonic_counts "$BIN"
banner=$(run_under_qemu "$BIN" "$CPU" "xerj v") \
  || die "$BIN executed instructions above the x86-64-v2 (${CPU}) baseline. Ensure RUSTFLAGS/CFLAGS do not override engine/.cargo/config.toml and engine/target contains no cached v3 C archives (#4078)"
echo "x86_64-baseline.sh: $BIN passed qemu-x86_64 -cpu ${CPU} (${banner})"
