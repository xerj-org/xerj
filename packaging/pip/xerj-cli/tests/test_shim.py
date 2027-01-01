"""Offline unit tests for the xerj-cli Python binary shim."""
from __future__ import annotations

import hashlib
import http.server
import io
import os
import shutil
import stat
import subprocess
import sys
import tarfile
import tempfile
import threading
import unittest
import zipfile
from pathlib import Path

SRC_DIR = Path(__file__).resolve().parents[1] / "src"
if str(SRC_DIR) not in sys.path:
    sys.path.insert(0, str(SRC_DIR))

import xerj_cli  # noqa: E402


def make_tar_gz(member: str, payload: bytes) -> bytes:
    buf = io.BytesIO()
    with tarfile.open(fileobj=buf, mode="w:gz") as tf:
        info = tarfile.TarInfo(name=member)
        info.size = len(payload)
        info.mode = 0o755
        tf.addfile(info, io.BytesIO(payload))
    return buf.getvalue()


def make_zip(member: str, payload: bytes) -> bytes:
    buf = io.BytesIO()
    with zipfile.ZipFile(buf, "w", compression=zipfile.ZIP_DEFLATED) as zf:
        zf.writestr(member, payload)
    return buf.getvalue()


class MockReleaseServer:
    def __init__(self, routes: dict[str, bytes | tuple[int, str]]) -> None:
        self.routes = routes
        self.hits: list[str] = []

        outer = self

        class Handler(http.server.BaseHTTPRequestHandler):
            def do_GET(self) -> None:  # noqa: N802
                outer.hits.append(self.path)
                val = outer.routes.get(self.path)
                if val is None:
                    self.send_response(404)
                    self.end_headers()
                    return
                if isinstance(val, tuple):
                    status, loc = val
                    self.send_response(status)
                    self.send_header("Location", loc)
                    self.end_headers()
                    return
                self.send_response(200)
                self.send_header("Content-Length", str(len(val)))
                self.end_headers()
                self.wfile.write(val)

            def log_message(self, fmt: str, *args: object) -> None:
                return

        self.httpd = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        self.thread = threading.Thread(target=self.httpd.serve_forever, daemon=True)

    @property
    def base_url(self) -> str:
        host, port = self.httpd.server_address
        return f"http://{host}:{port}"

    def __enter__(self) -> "MockReleaseServer":
        self.thread.start()
        return self

    def __exit__(self, *args: object) -> None:
        self.httpd.shutdown()
        self.httpd.server_close()


class TestXerjCliShim(unittest.TestCase):
    def setUp(self) -> None:
        self.tmp = Path(tempfile.mkdtemp(prefix="xerj-pip-shim-"))

    def tearDown(self) -> None:
        shutil.rmtree(self.tmp, ignore_errors=True)

    def test_resolve_target_matrix(self) -> None:
        self.assertEqual(
            xerj_cli.resolve_target("Darwin", "arm64"),
            xerj_cli.Target("aarch64-apple-darwin", "tar.gz", "xerj"),
        )
        self.assertEqual(
            xerj_cli.resolve_target("Darwin", "x86_64"),
            xerj_cli.Target("x86_64-apple-darwin", "tar.gz", "xerj"),
        )
        self.assertEqual(
            xerj_cli.resolve_target("Linux", "aarch64"),
            xerj_cli.Target("aarch64-unknown-linux-musl", "tar.gz", "xerj"),
        )
        self.assertEqual(
            xerj_cli.resolve_target("Linux", "x86_64", libc="gnu"),
            xerj_cli.Target("x86_64-unknown-linux-gnu", "tar.gz", "xerj"),
        )
        self.assertEqual(
            xerj_cli.resolve_target("Windows", "AMD64"),
            xerj_cli.Target("x86_64-pc-windows-msvc", "zip", "xerj.exe"),
        )
        with self.assertRaises(xerj_cli.ShimError):
            xerj_cli.resolve_target("FreeBSD", "x86_64")
        with self.assertRaises(xerj_cli.ShimError):
            xerj_cli.resolve_target("Linux", "mips64")

    def test_parse_sha256sums_and_normalize_version(self) -> None:
        h1 = "a" * 64
        h2 = "b" * 64
        parsed = xerj_cli.parse_sha256sums(f"# header\r\n{h1.upper()}  a.tar.gz\r\n{h2} *b.zip\n")
        self.assertEqual(parsed, {"a.tar.gz": h1, "b.zip": h2})
        self.assertEqual(xerj_cli.normalize_release_version("v1.0.0-rc.107"), "1.0.0-rc.107")
        self.assertEqual(xerj_cli.normalize_release_version("1.0.0rc107"), "1.0.0-rc.107")
        with self.assertRaises(xerj_cli.ShimError):
            xerj_cli.parse_sha256sums("short  a.tar.gz\n")

    def test_download_verify_cache_and_stdio_forwarding(self) -> None:
        version = "1.0.0-rc.107"
        target = xerj_cli.resolve_target()
        stage = f"xerj-{version}-{target.triple}"
        archive_name = f"{stage}.{target.ext}"
        member = f"{stage}/{target.binary_name}"
        mock_bin = (
            b"#!/bin/sh\n"
            b"if [ \"$1\" = \"mcp\" ]; then\n"
            b"  read line\n"
            b"  printf '{\"jsonrpc\":\"2.0\",\"reply\":\"%s\"}\\n' \"$line\"\n"
            b"  exit 0\n"
            b"fi\n"
            b"if [ \"$1\" = \"--exit-7\" ]; then exit 7; fi\n"
            b"printf 'mock-xerj %s\\n' \"$*\"\n"
        )
        archive_bytes = make_zip(member, mock_bin) if target.ext == "zip" else make_tar_gz(member, mock_bin)
        archive_sha = hashlib.sha256(archive_bytes).hexdigest()

        routes = {
            f"/v{version}/SHA256SUMS": f"{archive_sha}  {archive_name}\n".encode("utf-8"),
            f"/v{version}/{archive_name}": (302, f"/cdn/{archive_name}"),
            f"/cdn/{archive_name}": archive_bytes,
        }
        with MockReleaseServer(routes) as srv:
            bin_path = xerj_cli.ensure_binary(
                version=version,
                base_url=srv.base_url,
                cache_dir=self.tmp,
                env={},
            )
            self.assertTrue(bin_path.is_file())
            self.assertIn(f"/cdn/{archive_name}", srv.hits)

        # Server is now closed — second call MUST hit cache and forward argv/stdin/stdout cleanly.
        env = {
            "PATH": os.environ.get("PATH", ""),
            "PYTHONPATH": str(SRC_DIR),
            "XERJ_VERSION": version,
            "XERJ_CACHE_DIR": str(self.tmp),
            "XERJ_RELEASE_BASE_URL": "http://127.0.0.1:1",  # unreachable to prove cache hit
        }
        res_args = subprocess.run(
            [sys.executable, "-c", "import xerj_cli; xerj_cli.main(['--version', 'extra'])"],
            env=env,
            capture_output=True,
            text=True,
            check=False,
        )
        self.assertEqual(res_args.returncode, 0, res_args.stderr)
        self.assertEqual(res_args.stdout.strip(), "mock-xerj --version extra")

        res_mcp = subprocess.run(
            [sys.executable, "-c", "import xerj_cli; xerj_cli.main(['mcp'])"],
            input="hello-mcp\n",
            env=env,
            capture_output=True,
            text=True,
            check=False,
        )
        self.assertEqual(res_mcp.returncode, 0, res_mcp.stderr)
        self.assertEqual(res_mcp.stdout.strip(), '{"jsonrpc":"2.0","reply":"hello-mcp"}')

        res_rc = subprocess.run(
            [sys.executable, "-c", "import xerj_cli; xerj_cli.main(['--exit-7'])"],
            env=env,
            capture_output=True,
            text=True,
            check=False,
        )
        self.assertEqual(res_rc.returncode, 7)

    def test_zip_archive_download_and_extraction(self) -> None:
        version = "1.0.0-rc.107"
        stage = f"xerj-{version}-x86_64-pc-windows-msvc"
        archive_name = f"{stage}.zip"
        payload = b"MZ-fake-windows-binary-bytes" * 64
        zip_bytes = make_zip(f"{stage}/xerj.exe", payload)
        zip_sha = hashlib.sha256(zip_bytes).hexdigest()

        routes = {
            f"/v{version}/SHA256SUMS": f"{zip_sha}  {archive_name}\n".encode("utf-8"),
            f"/v{version}/{archive_name}": zip_bytes,
        }
        with MockReleaseServer(routes) as srv:
            bin_path = xerj_cli.ensure_binary(
                version=version,
                base_url=srv.base_url,
                cache_dir=self.tmp,
                system="Windows",
                machine="AMD64",
                env={},
            )
            self.assertEqual(bin_path.read_bytes(), payload)

    def test_tampered_archive_raises_checksum_error_and_leaves_no_binary(self) -> None:
        version = "1.0.0-rc.107"
        target = xerj_cli.resolve_target()
        stage = f"xerj-{version}-{target.triple}"
        archive_name = f"{stage}.{target.ext}"
        good_bytes = make_tar_gz(f"{stage}/{target.binary_name}", b"#!/bin/sh\necho good\n")
        evil_bytes = make_tar_gz(f"{stage}/{target.binary_name}", b"#!/bin/sh\necho evil\n")
        good_sha = hashlib.sha256(good_bytes).hexdigest()

        routes = {
            f"/v{version}/SHA256SUMS": f"{good_sha}  {archive_name}\n".encode("utf-8"),
            f"/v{version}/{archive_name}": evil_bytes,
        }
        with MockReleaseServer(routes) as srv:
            with self.assertRaises(xerj_cli.ChecksumError):
                xerj_cli.ensure_binary(
                    version=version,
                    base_url=srv.base_url,
                    cache_dir=self.tmp,
                    env={},
                )
        cached = self.tmp / version / target.triple / target.binary_name
        self.assertFalse(cached.exists())

    def test_missing_asset_in_sha256sums_fails(self) -> None:
        version = "1.0.0-rc.107"
        routes = {f"/v{version}/SHA256SUMS": f"{'a' * 64}  other-file.tar.gz\n".encode("utf-8")}
        with MockReleaseServer(routes) as srv:
            with self.assertRaises(xerj_cli.ShimError):
                xerj_cli.ensure_binary(
                    version=version,
                    base_url=srv.base_url,
                    cache_dir=self.tmp,
                    env={},
                )

    def test_xerj_bin_override(self) -> None:
        custom = self.tmp / "custom-xerj"
        custom.write_text("#!/bin/sh\necho custom-override\n", encoding="utf-8")
        custom.chmod(stat.S_IRWXU)
        resolved = xerj_cli.ensure_binary(env={"XERJ_BIN": str(custom)})
        self.assertEqual(resolved, custom)

    @unittest.skipUnless(os.name == "posix", "uses POSIX executable lookup")
    def test_relative_override_runs_local_binary_even_with_another_xerj_on_path(self) -> None:
        other = self.tmp / "bin"
        other.mkdir()
        for directory, label in ((self.tmp, "local"), (other, "other")):
            binary = directory / "xerj"
            binary.write_text(f'#!/bin/sh\necho {label} "$@"\n', encoding="utf-8")
            binary.chmod(stat.S_IRWXU)

        result = subprocess.run(
            [sys.executable, "-c", "import xerj_cli; xerj_cli.main()", "--version"],
            cwd=self.tmp,
            env={"PYTHONPATH": str(SRC_DIR), "XERJ_BIN": "./xerj", "PATH": str(other)},
            capture_output=True,
            text=True,
            check=True,
        )
        self.assertEqual(result.stdout.strip(), "local --version")


if __name__ == "__main__":
    unittest.main(verbosity=2)
