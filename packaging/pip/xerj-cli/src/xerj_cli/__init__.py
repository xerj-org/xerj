"""Binary shim for XERJ (uvx / pipx / pip).

Resolves the host OS/CPU target, downloads the matching XERJ release archive
and SHA256SUMS from GitHub Releases (or a configured mirror), verifies the
SHA-256 digest before extraction, caches the verified binary, and forwards
argv/stdin/stdout/stderr directly to `xerj` (including `xerj mcp` over stdio).

Standard library only.
"""
from __future__ import annotations

import hashlib
import os
import platform
import re
import signal
import stat
import subprocess
import sys
import tarfile
import tempfile
import urllib.error
import urllib.request
import zipfile
from dataclasses import dataclass
from pathlib import Path
from typing import Mapping, Sequence

__version__ = "1.0.0rc107"
RELEASE_VERSION = "1.0.0-rc.107"
DEFAULT_REPO = "xerj-org/xerj"
DEFAULT_BASE_URL = f"https://github.com/{DEFAULT_REPO}/releases/download"

SHA256_RE = re.compile(r"^[0-9a-f]{64}$")


class ShimError(RuntimeError):
    """Base error for xerj-cli binary shim failures."""


class ChecksumError(ShimError):
    """Raised when a downloaded archive fails SHA-256 verification."""


@dataclass(frozen=True)
class Target:
    triple: str
    ext: str
    binary_name: str


def normalize_release_version(version: str) -> str:
    v = version.strip()
    if v.startswith("v"):
        v = v[1:]
    # Normalize PEP 440 prerelease (e.g. 1.0.0rc107 -> 1.0.0-rc.107) if passed.
    m = re.match(r"^(\d+\.\d+\.\d+)rc(\d+)$", v)
    if m:
        return f"{m.group(1)}-rc.{m.group(2)}"
    return v


def resolve_target(
    system: str | None = None,
    machine: str | None = None,
    libc: str | None = None,
) -> Target:
    sys_name = (system or platform.system()).strip().lower()
    mach = (machine or platform.machine()).strip().lower()

    if mach in ("arm64", "aarch64"):
        arch = "aarch64"
    elif mach in ("x86_64", "amd64", "x64"):
        arch = "x86_64"
    else:
        raise ShimError(f"unsupported CPU architecture: {machine or platform.machine()!r}")

    if sys_name == "darwin":
        return Target(triple=f"{arch}-apple-darwin", ext="tar.gz", binary_name="xerj")
    if sys_name == "linux":
        chosen_libc = (libc or os.environ.get("XERJ_LIBC") or "musl").strip().lower()
        if chosen_libc not in ("musl", "gnu"):
            raise ShimError(f"unsupported XERJ_LIBC={chosen_libc!r} (expected 'musl' or 'gnu')")
        return Target(triple=f"{arch}-unknown-linux-{chosen_libc}", ext="tar.gz", binary_name="xerj")
    if sys_name in ("windows", "win32"):
        return Target(triple=f"{arch}-pc-windows-msvc", ext="zip", binary_name="xerj.exe")

    raise ShimError(f"unsupported operating system: {system or platform.system()!r}")


def parse_sha256sums(text: str) -> dict[str, str]:
    sums: dict[str, str] = {}
    for line_no, raw in enumerate(text.splitlines(), 1):
        line = raw.strip()
        if not line or line.startswith("#"):
            continue
        parts = line.split(None, 1)
        if len(parts) != 2:
            raise ShimError(f"SHA256SUMS:{line_no}: malformed line {raw!r}")
        digest = parts[0].strip().lower()
        filename = parts[1].strip()
        if filename.startswith("*"):
            filename = filename[1:]
        if not SHA256_RE.match(digest):
            raise ShimError(f"SHA256SUMS:{line_no}: malformed SHA-256 {parts[0]!r}")
        if filename in sums and sums[filename] != digest:
            raise ShimError(f"SHA256SUMS:{line_no}: conflicting digest for {filename!r}")
        sums[filename] = digest
    return sums


def sha256_file(path: Path) -> str:
    h = hashlib.sha256()
    with path.open("rb") as fh:
        for chunk in iter(lambda: fh.read(1024 * 1024), b""):
            h.update(chunk)
    return h.hexdigest()


def verify_sha256(path: Path, expected_hex: str, label: str | None = None) -> str:
    expected = expected_hex.strip().lower()
    if not SHA256_RE.match(expected):
        raise ChecksumError(f"invalid expected SHA-256 digest: {expected_hex!r}")
    actual = sha256_file(path)
    if actual != expected:
        raise ChecksumError(
            f"SHA-256 mismatch for {label or path.name}: expected {expected}, got {actual}"
        )
    return actual


def default_cache_dir(env: Mapping[str, str] | None = None) -> Path:
    env_map = env if env is not None else os.environ
    if env_map.get("XERJ_CACHE_DIR"):
        return Path(env_map["XERJ_CACHE_DIR"])
    if sys.platform == "win32":
        local_app = env_map.get("LOCALAPPDATA")
        base = Path(local_app) if local_app else Path.home() / "AppData" / "Local"
        return base / "xerj-cli" / "cache"
    xdg = env_map.get("XDG_CACHE_HOME")
    base = Path(xdg) if xdg else Path.home() / ".cache"
    return base / "xerj-cli"


def _fetch_bytes(url: str, timeout: float = 60.0) -> bytes:
    req = urllib.request.Request(
        url,
        headers={"User-Agent": f"xerj-cli/{__version__}", "Accept": "*/*"},
    )
    try:
        with urllib.request.urlopen(req, timeout=timeout) as resp:
            return resp.read()
    except urllib.error.HTTPError as exc:
        raise ShimError(f"HTTP {exc.code} fetching {url}") from exc
    except urllib.error.URLError as exc:
        raise ShimError(f"failed fetching {url}: {exc.reason}") from exc


def _download_to_file(url: str, dest: Path, timeout: float = 120.0) -> None:
    req = urllib.request.Request(
        url,
        headers={"User-Agent": f"xerj-cli/{__version__}", "Accept": "*/*"},
    )
    try:
        with urllib.request.urlopen(req, timeout=timeout) as resp, dest.open("wb") as out:
            while True:
                chunk = resp.read(1024 * 1024)
                if not chunk:
                    break
                out.write(chunk)
    except urllib.error.HTTPError as exc:
        raise ShimError(f"HTTP {exc.code} downloading {url}") from exc
    except urllib.error.URLError as exc:
        raise ShimError(f"failed downloading {url}: {exc.reason}") from exc


def extract_binary(archive_path: Path, member_name: str, dest_path: Path, is_windows: bool = False) -> str:
    """Extract a single verified binary member atomically to dest_path; return its SHA-256."""
    data: bytes
    if archive_path.name.endswith(".zip"):
        with zipfile.ZipFile(archive_path, "r") as zf:
            try:
                data = zf.read(member_name)
            except KeyError as exc:
                raise ShimError(f"{archive_path.name}: missing member {member_name!r}") from exc
    elif archive_path.name.endswith(".tar.gz"):
        with tarfile.open(archive_path, "r:gz") as tf:
            try:
                info = tf.getmember(member_name)
            except KeyError as exc:
                raise ShimError(f"{archive_path.name}: missing member {member_name!r}") from exc
            if not info.isfile():
                raise ShimError(f"{archive_path.name}: member {member_name!r} is not a regular file")
            extracted = tf.extractfile(info)
            if extracted is None:
                raise ShimError(f"{archive_path.name}: unable to read member {member_name!r}")
            data = extracted.read()
    else:
        raise ShimError(f"unsupported archive extension: {archive_path.name}")

    dest_path.parent.mkdir(parents=True, exist_ok=True)
    fd, tmp_name = tempfile.mkstemp(prefix=f".{dest_path.name}.", suffix=".tmp", dir=str(dest_path.parent))
    tmp_path = Path(tmp_name)
    try:
        with os.fdopen(fd, "wb") as fh:
            fh.write(data)
            fh.flush()
            os.fsync(fh.fileno())
        if not is_windows:
            os.chmod(tmp_path, stat.S_IRWXU | stat.S_IRGRP | stat.S_IXGRP | stat.S_IROTH | stat.S_IXOTH)
        digest = hashlib.sha256(data).hexdigest()
        marker_tmp = dest_path.parent / f".{dest_path.name}.{os.getpid()}.sha256.tmp"
        marker_tmp.write_text(f"{digest}\n", encoding="utf-8")
        os.replace(tmp_path, dest_path)
        os.replace(marker_tmp, Path(f"{dest_path}.sha256"))
        return digest
    except BaseException:
        tmp_path.unlink(missing_ok=True)
        raise


def ensure_binary(
    *,
    version: str | None = None,
    base_url: str | None = None,
    cache_dir: Path | None = None,
    system: str | None = None,
    machine: str | None = None,
    libc: str | None = None,
    env: Mapping[str, str] | None = None,
) -> Path:
    env_map = env if env is not None else os.environ
    override = env_map.get("XERJ_BIN")
    if override:
        # Path drops a leading "./", which would make Popen search PATH.
        p = Path(override).absolute()
        if not p.is_file():
            raise ShimError(f"XERJ_BIN points to missing file: {override}")
        return p

    rel_ver = normalize_release_version(version or env_map.get("XERJ_VERSION") or RELEASE_VERSION)
    target = resolve_target(system=system, machine=machine, libc=libc or env_map.get("XERJ_LIBC"))
    stage = f"xerj-{rel_ver}-{target.triple}"
    archive_name = f"{stage}.{target.ext}"
    member_name = f"{stage}/{target.binary_name}"

    root = cache_dir if cache_dir is not None else default_cache_dir(env_map)
    binary_path = root / rel_ver / target.triple / target.binary_name
    marker_path = Path(f"{binary_path}.sha256")

    if binary_path.is_file() and marker_path.is_file():
        recorded = marker_path.read_text(encoding="utf-8").strip().lower()
        if SHA256_RE.match(recorded) and sha256_file(binary_path) == recorded:
            return binary_path

    resolved_base = (base_url or env_map.get("XERJ_RELEASE_BASE_URL") or DEFAULT_BASE_URL).rstrip("/")
    tag = f"v{rel_ver}"
    sums_url = f"{resolved_base}/{tag}/SHA256SUMS"
    archive_url = f"{resolved_base}/{tag}/{archive_name}"

    sums_text = _fetch_bytes(sums_url).decode("utf-8")
    sums = parse_sha256sums(sums_text)
    expected_archive_sha = sums.get(archive_name)
    if not expected_archive_sha:
        raise ShimError(f"SHA256SUMS at {sums_url} does not contain {archive_name}")

    with tempfile.TemporaryDirectory(prefix="xerj-cli-") as tmp_str:
        archive_path = Path(tmp_str) / archive_name
        _download_to_file(archive_url, archive_path)
        verify_sha256(archive_path, expected_archive_sha, label=archive_name)
        is_win = (system or platform.system()).strip().lower() in ("windows", "win32")
        extract_binary(archive_path, member_name, binary_path, is_windows=is_win)

    return binary_path


def run_cli(argv: Sequence[str] | None = None, env: Mapping[str, str] | None = None) -> int:
    args = list(sys.argv[1:] if argv is None else argv)
    env_map = dict(os.environ if env is None else env)
    try:
        binary_path = ensure_binary(env=env_map)
    except ShimError as exc:
        print(f"xerj: failed to prepare binary: {exc}", file=sys.stderr)
        return 1

    proc = subprocess.Popen([str(binary_path), *args], env=env_map)

    def _forward(signum: int, _frame: object) -> None:
        if proc.poll() is None:
            try:
                proc.send_signal(signum)
            except OSError:
                pass

    prev_int = signal.getsignal(signal.SIGINT)
    prev_term = signal.getsignal(signal.SIGTERM) if hasattr(signal, "SIGTERM") else None
    try:
        signal.signal(signal.SIGINT, _forward)
        if prev_term is not None:
            signal.signal(signal.SIGTERM, _forward)
        return proc.wait()
    finally:
        signal.signal(signal.SIGINT, prev_int)
        if prev_term is not None:
            signal.signal(signal.SIGTERM, prev_term)


def main(argv: Sequence[str] | None = None) -> None:
    raise SystemExit(run_cli(argv))


__all__ = [
    "ChecksumError",
    "DEFAULT_BASE_URL",
    "RELEASE_VERSION",
    "ShimError",
    "Target",
    "__version__",
    "ensure_binary",
    "extract_binary",
    "main",
    "normalize_release_version",
    "parse_sha256sums",
    "resolve_target",
    "run_cli",
    "sha256_file",
    "verify_sha256",
]
