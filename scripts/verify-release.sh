#!/usr/bin/env bash
# ─────────────────────────────────────────────────────────────────────────────
# verify-release.sh — post-release check on the PUBLISHED artifacts.
#
# Not a build check. This downloads what a user actually downloads and asserts
# the things a green CI run cannot: that every archive has a checksum and
# matches it, that every binary reports the version its tag promises, and that
# the binary for this host boots on a clean data dir and answers a real search.
#
# It exists because v1.0.0-rc.10 shipped binaries that print "xerj v1.0.0-rc.9".
# The tag was cut at a commit where engine/Cargo.toml still held the old
# version: asset FILENAMES come from the git tag, the banner comes from
# CARGO_PKG_VERSION, and nothing made the two agree. Every test passed. The
# only way to see it is to run the artifact. Still reproducible today:
#
#   scripts/verify-release.sh v1.0.0-rc.10   ->  FAIL (version drift)
#   scripts/verify-release.sh v1.0.0-rc.13   ->  PASS
#
# Checks, in order:
#   1. every target we ship is present — the set is DECLARED below, not read off
#      the release page, so a release that lost a matrix leg fails instead of
#      quietly verifying the targets that did make it. Since the first tag that
#      ships them (FIRST_DEB_TAG below), that includes a .deb for each of the
#      two linux-gnu targets.
#   2. every archive has a .sha256 companion, and matches it
#   3. every archive contains the binary + LICENSE + README — .tar.gz/.zip via
#      tar/unzip, .deb via dpkg-deb (ar+tar as the fallback a macOS host uses).
#      An archive that matched its published checksum and still will not
#      extract is a defect in the release, so it FAILS rather than being
#      skipped. A .deb with neither dpkg-deb nor ar on the host is a counted
#      SKIP, never a silent drop.
#   4. every binary — including the ones this host cannot execute — carries the
#      tag's version in its startup banner, and carries no other version
#   5. the host-native binary: --version, boot on a clean data dir, health
#      green, index a doc, search it back, run a terms aggregation. Runs on
#      Linux and macOS hosts (both architectures). It is NOT run on a Windows
#      host — those archives are checksum- and version-checked like every
#      other target, but this script never boots the .exe.
#
# Anything this run could not check is counted and reported, never silently
# dropped, and the run then exits non-zero — a partially-checked release is not
# a verified release. That covers a target this host cannot unpack (no unzip
# for the Windows .zip) and a check-5 smoke (printed as "step 6" at run time)
# that never executed because this host has no runnable artifact. The one
# narrowing that still exits 0 is --no-smoke, because the operator asked for it.
#
# Usage:
#   scripts/verify-release.sh                  # latest release
#   scripts/verify-release.sh v1.0.0-rc.13     # a specific tag
#   scripts/verify-release.sh --keep           # keep the download dir
#   scripts/verify-release.sh --no-smoke       # checksums + versions only
#   scripts/verify-release.sh --verify-cosign  # also verify Sigstore Cosign bundles (#1794)
#   scripts/verify-release.sh --verify-linux-baseline  # also verify Linux glibc<=2.35 & x86-64-v2 (#4078)
#
# Requires: gh (authenticated), curl, tar, sha256sum|shasum, unzip for the
# Windows archives, dpkg-deb (or ar) for the .deb assets, cosign when
# --verify-cosign is passed, and binutils (objdump) + qemu-x86_64 on an x86_64
# Linux host when --verify-linux-baseline is passed.
# ─────────────────────────────────────────────────────────────────────────────
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "$0")" && pwd)"
REPO="${XERJ_REPO:-xerj-org/xerj}"
TAG=""
KEEP=0
DO_SMOKE=1
VERIFY_COSIGN=0
VERIFY_LINUX_BASELINE=0
WORKDIR=""

while [ $# -gt 0 ]; do
  case "$1" in
    --keep)          KEEP=1 ;;
    --no-smoke)      DO_SMOKE=0 ;;
    --verify-cosign) VERIFY_COSIGN=1 ;;
    --verify-linux-baseline) VERIFY_LINUX_BASELINE=1 ;;
    --repo)          REPO="$2"; shift ;;
    -h|--help)       awk 'NR>1 && /^#/ {sub(/^# ?/, ""); print; next} NR>1 {exit}' "$0"; exit 0 ;;
    -*)              echo "unknown flag: $1" >&2; exit 2 ;;
    *)               TAG="$1" ;;
  esac
  shift
done

BOLD=''; DIM=''; RED=''; GRN=''; YEL=''; RST=''
if [ -t 1 ]; then
  BOLD=$(printf '\033[1m'); DIM=$(printf '\033[2m'); RED=$(printf '\033[31m')
  GRN=$(printf '\033[32m'); YEL=$(printf '\033[33m'); RST=$(printf '\033[0m')
fi

# Every target .github/workflows/release.yml publishes (its `matrix.include`).
# Declared, not discovered. A gate that verifies whatever the release page
# happens to hold reports a clean PASS for a release that is missing platforms:
# delete the two windows-msvc archives from a release and the rest of this
# script goes 6-for-6 green. Keep this list in step with release.yml — if the
# matrix gains or loses a target, this is the other half of that change.
EXPECTED_TARGETS="aarch64-apple-darwin
aarch64-pc-windows-msvc
aarch64-unknown-linux-gnu
aarch64-unknown-linux-musl
x86_64-apple-darwin
x86_64-pc-windows-msvc
x86_64-unknown-linux-gnu
x86_64-unknown-linux-musl"
TOTAL_TARGETS=$(printf '%s\n' "$EXPECTED_TARGETS" | wc -l | tr -d ' ')

# The two linux-gnu targets additionally ship a .deb (issue #810): the release
# workflow packs one per gnu target from the same staged binary as the tar.gz.
# musl deliberately ships no .deb, and neither do macOS or Windows.
DEB_TARGETS="aarch64-unknown-linux-gnu
x86_64-unknown-linux-gnu"

# The first tag whose release was built by a workflow that ships the .debs.
# Presence of the .debs is only DEMANDED from this tag on: a release cut
# before it legitimately has none, and failing the gate against history would
# make the verifier useless for the tags that predate the asset (the rc.10
# drift check above still runs against any tag). If a release older than this
# constant is re-dispatched with the current workflow it gains .debs, so ANY
# .deb on the release turns the gate on regardless of the tag (see step 2).
# Keep in step with the release.yml change that introduced the .deb assets.
FIRST_DEB_TAG="v1.0.0-rc.76"

# vtag_ge A B — is tag A at or after tag B? Tags here are vMAJOR.MINOR.PATCH
# with an optional -rc.NN suffix; a pre-release sorts before the release it
# precedes (1.0.0-rc.76 < 1.0.0). Pure bash on purpose: this runs on macOS
# hosts too, where sort has no -V and dpkg is absent.
vtag_ge() {
  local a="${1#v}" b="${2#v}"
  [ "$a" = "$b" ] && return 0
  local a_pre="" b_pre=""
  case "$a" in *-*) a_pre="${a#*-}"; a="${a%%-*}" ;; esac
  case "$b" in *-*) b_pre="${b#*-}"; b="${b%%-*}" ;; esac
  local i a_parts b_parts n x y
  IFS='.' read -ra a_parts <<<"$a"; IFS='.' read -ra b_parts <<<"$b"
  n=$(( ${#a_parts[@]} > ${#b_parts[@]} ? ${#a_parts[@]} : ${#b_parts[@]} ))
  for ((i = 0; i < n; i++)); do
    x=$((10#${a_parts[i]:-0})); y=$((10#${b_parts[i]:-0}))
    if [ "$x" -ne "$y" ]; then [ "$x" -gt "$y" ] && return 0 || return 1; fi
  done
  # same mainline: the release outranks its own pre-releases, and a later
  # pre-release outranks an earlier one (rc.2 > rc.1; the suffix is "rc.N" so
  # its trailing number is the discriminator).
  if [ -z "$a_pre" ] && [ -n "$b_pre" ]; then return 0; fi
  if [ -n "$a_pre" ] && [ -z "$b_pre" ]; then return 1; fi
  [ "$((10#${a_pre##*.}))" -ge "$((10#${b_pre##*.}))" ]
}

FAILURES=0
# Targets that were present but could not be checked (archive not unpackable on
# this host). Counted separately from failures: not a defect in the release, but
# not a verification either, and the verdict must never round it up to PASS.
SKIPPED_TARGETS=0
# Set when step 6 did not execute anything for a reason the operator did NOT
# ask for (no runnable artifact for this host). --no-smoke does not set it.
SKIPPED_SMOKE=0
# Archives that were present and checksum-clean but would not extract. Already
# counted in FAILURES at step 4; tracked so step 5 does not ALSO count them as
# skipped targets and hand the operator the wrong remedy.
UNPACKABLE=""
pass() { printf '  %sPASS%s  %s\n' "$GRN" "$RST" "$1"; }
fail() { printf '  %sFAIL%s  %s\n' "$RED" "$RST" "$1"; FAILURES=$((FAILURES + 1)); }
warn() { printf '  %sSKIP%s  %s\n' "$YEL" "$RST" "$1"; }
step() { printf '\n%s%s%s\n' "$BOLD" "$1" "$RST"; }

cleanup() {
  [ -n "${SERVER_PID:-}" ] && kill "$SERVER_PID" 2>/dev/null || true
  if [ "$KEEP" = 0 ] && [ -n "$WORKDIR" ] && [ -d "$WORKDIR" ]; then
    rm -rf "$WORKDIR"
  elif [ -n "$WORKDIR" ]; then
    printf '\n%skept: %s%s\n' "$DIM" "$WORKDIR" "$RST"
  fi
}
trap cleanup EXIT

sha256_of() {
  if command -v sha256sum >/dev/null 2>&1; then sha256sum "$1" | cut -d' ' -f1
  elif command -v shasum   >/dev/null 2>&1; then shasum -a 256 "$1" | cut -d' ' -f1
  else echo "no sha256sum or shasum on PATH" >&2; exit 2
  fi
}

# The version a binary claims, read from its startup banner. Works on binaries
# this host cannot execute, which is the whole point — the drift we are hunting
# can just as easily land in the macOS or Windows artifact, and executing them
# is not an option on a Linux runner.
banner_versions() {
  LC_ALL=C grep -a -o -E 'xerj v[0-9][0-9A-Za-z.+-]* starting' "$1" 2>/dev/null \
    | sed 's/^xerj v//; s/ starting$//' | sort -u
}

free_port() {
  python3 - <<'PY' 2>/dev/null || echo "$((20000 + RANDOM % 20000))"
import socket
s = socket.socket()
s.bind(("127.0.0.1", 0))
print(s.getsockname()[1])
s.close()
PY
}

command -v gh >/dev/null 2>&1 || { echo "gh is required" >&2; exit 2; }
if [ "$VERIFY_COSIGN" = 1 ]; then
  command -v cosign >/dev/null 2>&1 || { echo "cosign is required for --verify-cosign" >&2; exit 2; }
fi
if [ "$VERIFY_LINUX_BASELINE" = 1 ]; then
  [ "$(uname -s)" = "Linux" ] && [ "$(uname -m)" = "x86_64" ] \
    || { echo "--verify-linux-baseline requires an x86_64 Linux host" >&2; exit 2; }
  command -v objdump >/dev/null 2>&1 || { echo "objdump is required for --verify-linux-baseline" >&2; exit 2; }
  command -v qemu-x86_64 >/dev/null 2>&1 || { echo "qemu-x86_64 is required for --verify-linux-baseline" >&2; exit 2; }
fi

# ── resolve the tag ──────────────────────────────────────────────────────────
if [ -z "$TAG" ]; then
  TAG=$(gh release view --repo "$REPO" --json tagName --jq .tagName)
fi
EXPECTED="${TAG#v}"

printf '%srelease verification%s  %s  tag %s%s%s\n' "$BOLD" "$RST" "$REPO" "$BOLD" "$TAG" "$RST"

WORKDIR=$(mktemp -d "${TMPDIR:-/tmp}/xerj-verify-XXXXXX")
cd "$WORKDIR"

step "1. download every published asset"
gh release download "$TAG" --repo "$REPO" --dir "$WORKDIR" --clobber >/dev/null
ARCHIVES=$(find . -maxdepth 1 -type f \( -name '*.tar.gz' -o -name '*.zip' -o -name '*.deb' \) | sed 's|^\./||' | sort)
[ -n "$ARCHIVES" ] || { fail "no .tar.gz, .zip or .deb assets on $TAG"; exit 1; }
# The model bundle is weights, not a program: its checksum is verified, but it
# has no binary, LICENSE or version banner to look for.
PROGRAMS=$(printf '%s\n' "$ARCHIVES" | grep -v '^xerj-model-bundle-' || true)
printf '  %s%s archives%s\n' "$DIM" "$(printf '%s\n' "$ARCHIVES" | wc -l | tr -d ' ')" "$RST"

step "2. every target we ship is present"
# Asserted against EXPECTED_TARGETS, never inferred from what was downloaded:
# one failed leg of the release matrix must fail this gate, not shrink it.
for t in $EXPECTED_TARGETS; do
  if printf '%s\n' "$ARCHIVES" | grep -qE -- "-${t}\.(tar\.gz|zip)\$"; then
    pass "$t"
  else
    fail "$t — NO archive published for this target"
  fi
done
# The .deb assets get the same declared-not-discovered treatment, with a time
# gate: they exist from FIRST_DEB_TAG on (and on any release that has one at
# all — a re-dispatched older tag rebuilt by the new workflow). Before that,
# demanding them would fail against every historical tag.
DEB_GATE=0
if vtag_ge "$TAG" "$FIRST_DEB_TAG"; then DEB_GATE=1; fi
if find . -maxdepth 1 -type f -name '*.deb' | grep -q .; then DEB_GATE=1; fi
for t in $DEB_TARGETS; do
  if [ "$DEB_GATE" = 1 ]; then
    if printf '%s\n' "$ARCHIVES" | grep -qx "xerj-$EXPECTED-$t.deb"; then
      pass "$t  (.deb)"
    else
      fail "$t — NO .deb published (shipped for every release from $FIRST_DEB_TAG on)"
    fi
  fi
done

step "3. checksums"
for a in $ARCHIVES; do
  if [ ! -f "$a.sha256" ]; then
    fail "$a — no .sha256 companion published"
    continue
  fi
  want=$(cut -d' ' -f1 < "$a.sha256")
  got=$(sha256_of "$a")
  if [ "$want" = "$got" ]; then
    pass "$a  ${got:0:16}…"
  else
    fail "$a — published $want, downloaded $got"
  fi
done

if [ "$VERIFY_COSIGN" = 1 ]; then
  step "3b. Sigstore Cosign signatures (#1794)"
  COSIGN_ISSUER="https://token.actions.githubusercontent.com"
  # Escape regex metacharacters in REPO (e.g. dots in org/repo names).
  REPO_REGEX=$(printf '%s' "$REPO" | sed 's/[.[\*^$()+?{|]/\\&/g')
  COSIGN_ID_REGEX="^https://github\\.com/${REPO_REGEX}/\\.github/workflows/release\\.yml@refs/tags/"
  COSIGN_TARGETS="$ARCHIVES"
  if [ -f "SHA256SUMS" ]; then
    COSIGN_TARGETS="SHA256SUMS
$ARCHIVES"
  else
    fail "SHA256SUMS — missing from release assets"
  fi
  for f in $COSIGN_TARGETS; do
    bundle="${f}.sigstore.json"
    if [ ! -f "$bundle" ]; then
      fail "$f — no ${bundle} Sigstore bundle published"
      continue
    fi
    if cosign verify-blob \
      --bundle "$bundle" \
      --certificate-oidc-issuer "$COSIGN_ISSUER" \
      --certificate-identity-regexp "$COSIGN_ID_REGEX" \
      "$f" >/dev/null 2>&1; then
      pass "$f  cosign verified (${bundle})"
    else
      fail "$f — cosign signature verification failed for ${bundle}"
    fi
  done
fi

step "4. archive contents"
for a in $PROGRAMS; do
  d="unpack/${a%.tar.gz}"; d="${d%.zip}"; d="${d%.deb}"
  mkdir -p "$d"
  # An archive that matched its published checksum and still will not extract is
  # a defect in the RELEASE, not a gap in this host's tooling — so it is a FAIL,
  # not a SKIP. Guarding the extractor also keeps `set -e` from ending the run
  # right here with the extractor's own error and no verdict at all, which is
  # the one way this script could stop short of the promise in its header that
  # everything it could not check is counted and reported.
  case "$a" in
    *.tar.gz)
      if ! tar -xzf "$a" -C "$d"; then
        fail "$a — matched its published checksum but did not extract"
        UNPACKABLE="$UNPACKABLE $a"
        continue
      fi ;;
    *.deb)
      # dpkg-deb on a Debian-ish host; ar + tar as the fallback (macOS has no
      # dpkg-deb but ships ar and a tar that reads the data member directly).
      # Neither tool is a release defect, so a .deb that cannot be opened for
      # want of them is a counted SKIP, not a FAIL.
      if command -v dpkg-deb >/dev/null 2>&1; then
        if ! dpkg-deb -x "$a" "$d"; then
          fail "$a — matched its published checksum but did not extract"
          UNPACKABLE="$UNPACKABLE $a"
          continue
        fi
      elif command -v ar >/dev/null 2>&1; then
        member=$(ar t "$a" 2>/dev/null | grep '^data\.tar\.' | head -1 || true)
        zflag=j; case "$member" in *.xz) zflag=J ;; *.gz) zflag=z ;; *.zst) zflag=--zstd ;; esac
        if [ -z "$member" ] || ! ar p "$a" "$member" | tar -x"$zflag" -C "$d"; then
          fail "$a — matched its published checksum but did not extract"
          UNPACKABLE="$UNPACKABLE $a"
          continue
        fi
      else
        warn "$a — no dpkg-deb or ar on PATH, contents NOT checked"
        SKIPPED_TARGETS=$((SKIPPED_TARGETS + 1))
        continue
      fi ;;
    *.zip)
      if ! command -v unzip >/dev/null 2>&1; then
        warn "$a — unzip not on PATH, contents NOT checked"; continue
      elif ! unzip -q -o "$a" -d "$d"; then
        fail "$a — matched its published checksum but did not extract"
        UNPACKABLE="$UNPACKABLE $a"
        continue
      fi ;;
  esac
  # `|| true`: under `set -o pipefail`, find killed by SIGPIPE once head exits
  # returns 141 for the whole pipeline and `set -e` would abort the verifier
  # mid-run rather than report anything.
  bin=$(find "$d" -type f \( -name xerj -o -name xerj.exe \) | head -1 || true)
  missing=""
  [ -n "$bin" ] || missing="$missing binary"
  [ -n "$(find "$d" -type f -name LICENSE  | head -1 || true)" ] || missing="$missing LICENSE"
  [ -n "$(find "$d" -type f -name 'README*' | head -1 || true)" ] || missing="$missing README"
  if [ -n "$missing" ]; then fail "$a — missing:$missing"; else pass "$a  binary + LICENSE + README"; fi
done

step "5. version string matches the tag, on every target"
# The rc.10 check. A binary whose banner disagrees with its own filename is the
# defect; a binary carrying two different versions is a stale-artifact defect.
for a in $PROGRAMS; do
  d="unpack/${a%.tar.gz}"; d="${d%.zip}"; d="${d%.deb}"
  target=$(printf '%s' "$a" | sed "s/^xerj-$EXPECTED-//; s/\.tar\.gz$//; s/\.zip$//; s/\.deb$//")
  bin=$(find "$d" -type f \( -name xerj -o -name xerj.exe \) 2>/dev/null | head -1 || true)
  if [ -z "$bin" ]; then
    case " $UNPACKABLE " in
      *" $a "*)
        # Step 4 already counted this one as a FAIL: the archive is broken, and
        # the run is already failing closed for the right reason. Counting it a
        # second time as a skipped target would add the "install unzip" remedy
        # to the verdict, which is the wrong advice for a defective release.
        warn "$target — version NOT checked (archive did not extract, see step 4)" ;;
      *)
        # Step 4 could not unpack this archive (typically: no unzip for a
        # Windows .zip). Dropping it here would leave this section headed "on
        # every target" quietly checking fewer targets than it names.
        warn "$target — no binary unpacked, version NOT checked"
        SKIPPED_TARGETS=$((SKIPPED_TARGETS + 1)) ;;
    esac
    continue
  fi
  found=$(banner_versions "$bin" | tr '\n' ' ' | sed 's/ $//')
  if [ -z "$found" ]; then
    fail "$target — no version banner found in the binary"
  elif [ "$found" = "$EXPECTED" ]; then
    pass "$target  reports $EXPECTED"
  else
    fail "$target — tag says $EXPECTED, binary says: $found"
  fi
done

if [ "$VERIFY_LINUX_BASELINE" = 1 ]; then
  step "5b. Linux glibc<=2.35 and x86-64-v2 ISA baselines (#3689, #4078)"
  for gnu_target in x86_64-unknown-linux-gnu aarch64-unknown-linux-gnu; do
    gnu_bin="unpack/xerj-${EXPECTED}-${gnu_target}/xerj-${EXPECTED}-${gnu_target}/xerj"
    if [ ! -f "$gnu_bin" ]; then
      gnu_bin=$(find "unpack/xerj-${EXPECTED}-${gnu_target}" -type f -name xerj 2>/dev/null | head -1 || true)
    fi
    if [ -z "$gnu_bin" ] || [ ! -f "$gnu_bin" ]; then
      fail "${gnu_target} — unpacked binary not found for glibc baseline check"
    elif out=$(bash "$SCRIPT_DIR/glibc-baseline.sh" --max 2.35 "$gnu_bin" 2>&1); then
      pass "${gnu_target}  ${out#glibc-baseline.sh: }"
    else
      fail "${gnu_target} — ${out#glibc-baseline.sh: }"
    fi
  done
  for x64_target in x86_64-unknown-linux-gnu x86_64-unknown-linux-musl; do
    x64_bin="unpack/xerj-${EXPECTED}-${x64_target}/xerj-${EXPECTED}-${x64_target}/xerj"
    if [ ! -f "$x64_bin" ]; then
      x64_bin=$(find "unpack/xerj-${EXPECTED}-${x64_target}" -type f -name xerj 2>/dev/null | head -1 || true)
    fi
    if [ -z "$x64_bin" ] || [ ! -f "$x64_bin" ]; then
      fail "${x64_target} — unpacked binary not found for x86-64-v2 baseline check"
    else
      chmod +x "$x64_bin"
      if out=$(bash "$SCRIPT_DIR/x86_64-baseline.sh" "$x64_bin" 2>&1); then
        pass "${x64_target}  $(printf '%s\n' "$out" | tail -n 1 | sed 's/^x86_64-baseline\.sh: //')"
      else
        fail "${x64_target} — $(printf '%s\n' "$out" | tail -n 1 | sed 's/^x86_64-baseline\.sh: //')"
      fi
    fi
  done
fi

# ── 6. run the one we can actually run ───────────────────────────────────────
HOST_OS=$(uname -s); HOST_ARCH=$(uname -m); HOST_ARCH_RAW="$HOST_ARCH"
# `uname -m` and the Rust target triple disagree about the same CPU: an Apple
# Silicon Mac says `arm64` where the artifact is named `aarch64-apple-darwin`.
# Without this normalization the glob matched zero files on exactly the host a
# maintainer is most likely to verify a release from, step 6 was skipped, and
# the run still printed PASS — "everything green, nobody ran the artifact",
# which is the rc.10 shape this script exists to catch.
case "$HOST_ARCH" in
  arm64|armv8b|armv8l) HOST_ARCH=aarch64 ;;
  amd64)               HOST_ARCH=x86_64 ;;
esac
case "$HOST_OS" in
  Linux)  host_glob="*${HOST_ARCH}-unknown-linux-*" ;;
  Darwin) host_glob="*${HOST_ARCH}-apple-darwin*" ;;
  # Windows (MSYS/MinGW/Cygwin) and everything else: the .zip is checksum- and
  # version-checked like every other target, but this script does not boot the
  # .exe, so there is no host binary to run here.
  *)      host_glob="" ;;
esac

HOST_BIN=""
if [ -n "$host_glob" ]; then
  # shellcheck disable=SC2086
  HOST_BIN=$(find unpack -type f -name xerj -path "$host_glob" 2>/dev/null | head -1 || true)
fi

# Whether a live search was actually executed. The verdict line must not claim
# it when it did not happen: --no-smoke leaves this 0 and still passes, any
# other reason leaves it 0 and sets SKIPPED_SMOKE, which fails the run.
SMOKED=0

step "6. run the host-native artifact"
if [ "$DO_SMOKE" = 0 ]; then
  # The operator asked for this narrowing, so it does not fail the run — but
  # the verdict below still refuses to claim a live search it never ran.
  warn "--no-smoke — no binary was executed"
elif [ -z "$HOST_BIN" ]; then
  # Not "no artifact for this platform": on a Windows host the archive for it
  # was published, downloaded and version-checked by this very run. Say which
  # of the two actually happened, and count it — nobody asked for it.
  if [ -z "$host_glob" ]; then
    warn "this script does not boot a release binary on $HOST_OS/$HOST_ARCH_RAW (Linux and macOS hosts only) — the artifacts for it, if any, were still checksum- and version-checked above"
  else
    warn "no unpacked binary matched $host_glob — the archive for this host was not unpacked (see step 4), so nothing was executed"
  fi
  SKIPPED_SMOKE=1
else
  SMOKED=1
  chmod +x "$HOST_BIN"
  reported=$("$HOST_BIN" --version 2>&1 || true)
  if [ "$reported" = "xerj v$EXPECTED" ]; then
    pass "--version  ->  $reported"
  else
    fail "--version  ->  '$reported', expected 'xerj v$EXPECTED'"
  fi

  ES_PORT=$(free_port); REST_PORT=$(free_port); GRPC_PORT=$(free_port)
  mkdir -p smoke/data
  cat > smoke/xerj.toml <<EOF
[server]
rest_port = $REST_PORT
grpc_port = $GRPC_PORT
es_compat_port = $ES_PORT
bind_address = "127.0.0.1"
EOF
  "$HOST_BIN" --config "$WORKDIR/smoke/xerj.toml" --data-dir "$WORKDIR/smoke/data" \
      --insecure > "$WORKDIR/smoke/server.log" 2>&1 &
  SERVER_PID=$!

  B="http://127.0.0.1:$ES_PORT"
  health=""
  for _ in $(seq 1 60); do
    health=$(curl -s -m 2 "$B/_cluster/health" 2>/dev/null || true)
    [ -n "$health" ] && break
    kill -0 "$SERVER_PID" 2>/dev/null || break
    sleep 1
  done

  if [ -z "$health" ]; then
    fail "server never answered on :$ES_PORT — see $WORKDIR/smoke/server.log"
  else
    case "$health" in
      *'"status":"green"'*) pass "boots on a clean data dir, cluster green" ;;
      *) fail "cluster not green: $health" ;;
    esac

    curl -s -X POST "$B/xerj-verify/_doc/1?refresh=true" \
      -H 'Content-Type: application/json' \
      -d '{"title":"release verification","body":"published artifact booted and searched"}' \
      > smoke/index.json 2>&1 || true
    case "$(cat smoke/index.json)" in
      *'"result":"created"'*) pass "indexes a document" ;;
      *) fail "index failed: $(cat smoke/index.json)" ;;
    esac

    curl -s -X POST "$B/xerj-verify/_search" -H 'Content-Type: application/json' \
      -d '{"query":{"match":{"body":"published artifact"}}}' > smoke/search.json 2>&1 || true
    case "$(cat smoke/search.json)" in
      *'"total":{"value":1'*) pass "searches it back  ($(sed 's/.*"max_score":\([0-9.]*\).*/max_score \1/' smoke/search.json))" ;;
      *) fail "search returned no hit: $(head -c 300 smoke/search.json)" ;;
    esac

    curl -s -X POST "$B/xerj-verify/_search" -H 'Content-Type: application/json' \
      -d '{"size":0,"aggs":{"t":{"terms":{"field":"title.keyword"}}}}' > smoke/agg.json 2>&1 || true
    case "$(cat smoke/agg.json)" in
      *'"key":"release verification","doc_count":1'*) pass "terms aggregation buckets it" ;;
      *) fail "aggregation wrong: $(head -c 300 smoke/agg.json)" ;;
    esac
  fi

  kill "$SERVER_PID" 2>/dev/null || true
  wait "$SERVER_PID" 2>/dev/null || true
  SERVER_PID=""
fi

step "verdict"
# PASS is only ever printed for a release where every declared target was
# actually checked AND the host-native binary actually ran. --no-smoke narrows
# the verdict text because the operator asked for it; a skipped target, or a
# step 6 that silently never executed, is not something anyone asked for, so it
# fails closed rather than being rounded up into a PASS this run did not earn.
if [ "$FAILURES" -eq 0 ] && [ "$SKIPPED_TARGETS" -eq 0 ] && [ "$SKIPPED_SMOKE" -eq 0 ]; then
  cosign_note=""
  if [ "$VERIFY_COSIGN" = 1 ]; then
    cosign_note=" + Sigstore Cosign signatures"
  fi
  if [ "$VERIFY_LINUX_BASELINE" = 1 ]; then
    cosign_note="${cosign_note} + Linux glibc<=2.35/x86-64-v2 baselines"
  fi
  if [ "$SMOKED" = 1 ]; then
    scope="checksums${cosign_note} and versions verified on $TOTAL_TARGETS/$TOTAL_TARGETS targets, plus a live search"
  else
    scope="checksums${cosign_note} and versions verified on $TOTAL_TARGETS/$TOTAL_TARGETS targets — NO binary was executed (--no-smoke), so nothing here says it runs"
  fi
  printf '  %sPASS%s  %s: %s\n' "$GRN" "$RST" "$TAG" "$scope"
  exit 0
fi

if [ "$SKIPPED_SMOKE" -gt 0 ]; then
  printf '  %sFAIL%s  %s: nothing was executed — no binary ran on this host and nobody asked for that (see SKIP at step 6); re-run on a host this release ships a runnable binary for, or pass --no-smoke to accept a checksums-and-versions-only check\n' \
    "$RED" "$RST" "$TAG"
fi
if [ "$SKIPPED_TARGETS" -gt 0 ]; then
  printf '  %sFAIL%s  %s: %s of %s target(s) NOT verified (see SKIP above) — install the missing tool (unzip, for the Windows .zip archives) and re-run; do not announce a partially checked release\n' \
    "$RED" "$RST" "$TAG" "$SKIPPED_TARGETS" "$TOTAL_TARGETS"
fi
if [ "$FAILURES" -gt 0 ]; then
  printf '  %sFAIL%s  %s: %s check(s) failed — do not announce this release\n' "$RED" "$RST" "$TAG" "$FAILURES"
fi
exit 1
