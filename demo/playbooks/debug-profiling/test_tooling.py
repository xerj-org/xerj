import gzip
import hashlib
import json
import pathlib
import stat
import subprocess
import sys
import tempfile
import unittest
from os import environ


HERE = pathlib.Path(__file__).resolve().parent


class CaptureToolingTests(unittest.TestCase):
    def test_manifest_hashes_the_launched_executable(self):
        with tempfile.TemporaryDirectory() as parent:
            work = pathlib.Path(parent)
            bindir = work / "bin"
            bindir.mkdir()
            for directory, marker in ((bindir, "path"), (work, "local")):
                server = directory / "server"
                server.write_text(
                    f'#!/bin/sh\nprintf {marker} > "$XERJ_DEBUG_PROFILE_DIR/cpu.pb"\n'
                )
                server.chmod(0o755)

            for command, expected, marker in (
                ("server", bindir / "server", "path"),
                ("./server", work / "server", "local"),
            ):
                with self.subTest(command=command):
                    output = work / marker
                    subprocess.run(
                        [
                            sys.executable, str(HERE / "capture.py"),
                            "--output", str(output), "--cpu-seconds", "1",
                            "--workload", "path-smoke", "--corpus", "none",
                            "--concurrency", "1", "--cache-state", "cold",
                            "--build-features", "debug-profiling",
                            "--build-profile", "debug", "--", command,
                        ],
                        cwd=work, env=dict(environ, PATH=str(bindir)), check=True,
                    )
                    self.assertEqual((output / "cpu.pb").read_text(), marker)
                    manifest = json.loads((output / "manifest.json").read_text())
                    self.assertEqual(manifest["command"], [command])
                    self.assertEqual(manifest["binary"], str(expected.resolve()))
                    self.assertEqual(
                        manifest["binary_sha256"], hashlib.sha256(expected.read_bytes()).hexdigest()
                    )

    def test_inspect_checks_the_entire_heap_stream(self):
        complete = gzip.compress(b"x" * (1024 * 1024 + 1))
        for label, contents, errors in (
            ("complete", complete, []),
            ("missing trailer", complete[:-8], ["heap.pb.gz is not valid gzip"]),
            ("empty", gzip.compress(b""), ["empty heap protobuf"]),
        ):
            with self.subTest(label=label), tempfile.TemporaryDirectory() as parent:
                bundle = pathlib.Path(parent)
                (bundle / "heap.pb.gz").write_bytes(contents)
                manifest = {
                    "status": "complete",
                    "artifacts": {"heap.pb.gz": {"sha256": hashlib.sha256(contents).hexdigest()}},
                }
                (bundle / "manifest.json").write_text(json.dumps(manifest))
                result = subprocess.run(
                    [sys.executable, str(HERE / "inspect.py"), str(bundle)],
                    capture_output=True, text=True,
                )
                summary = json.loads(result.stdout)
                self.assertEqual(summary["errors"], errors)
                self.assertEqual(summary["valid"], not errors)
                self.assertEqual(result.returncode, 1 if errors else 0)

    def test_missing_requested_profile_is_machine_readable_failure(self):
        with tempfile.TemporaryDirectory() as parent:
            output = pathlib.Path(parent) / "capture"
            result = subprocess.run(
                [
                    sys.executable,
                    str(HERE / "capture.py"),
                    "--output",
                    str(output),
                    "--cpu-seconds",
                    "1",
                    "--workload",
                    "negative-smoke",
                    "--corpus",
                    "none",
                    "--concurrency",
                    "1",
                    "--cache-state",
                    "cold",
                    "--build-features",
                    "debug-profiling",
                    "--build-profile",
                    "debug",
                    "--",
                    "/usr/bin/sleep",
                    "0.01",
                ],
                check=False,
            )
            self.assertEqual(result.returncode, 2)
            manifest_path = output / "manifest.json"
            manifest = json.loads(manifest_path.read_text())
            self.assertEqual(manifest["status"], "profile_failed")
            self.assertEqual(manifest["missing_requested_artifacts"], ["cpu.pb"])
            self.assertIn("server.log", manifest["artifacts"])
            self.assertIn("git_head", manifest["source"])
            self.assertEqual(
                stat.S_IMODE(manifest_path.stat().st_mode),
                0o600,
            )

            inspect = subprocess.run(
                [sys.executable, str(HERE / "inspect.py"), str(output)],
                check=False,
                capture_output=True,
                text=True,
            )
            self.assertEqual(inspect.returncode, 1)
            self.assertFalse(json.loads(inspect.stdout)["valid"])

    def test_capture_durations_override_inherited_profilers(self):
        # The child writes a marker for each profiler enabled via its environment.
        child = """
import os
from pathlib import Path

output = Path(os.environ["XERJ_DEBUG_PROFILE_DIR"])
for profiler, filename in (("CPU", "cpu.pb"), ("HEAP", "heap.pb.gz")):
    duration = os.environ.get(f"XERJ_DEBUG_{profiler}_SECONDS")
    if duration:
        (output / filename).write_text(duration)
"""
        for kind, requested, unrequested in (
            ("cpu", "cpu.pb", "heap.pb.gz"),
            ("heap", "heap.pb.gz", "cpu.pb"),
        ):
            with self.subTest(kind=kind), tempfile.TemporaryDirectory() as parent:
                output = pathlib.Path(parent) / "capture"
                subprocess.run(
                    [
                        sys.executable,
                        str(HERE / "capture.py"),
                        "--output",
                        str(output),
                        f"--{kind}-seconds",
                        "1",
                        "--workload",
                        "capture-mode-smoke",
                        "--corpus",
                        "none",
                        "--concurrency",
                        "1",
                        "--cache-state",
                        "cold",
                        "--build-features",
                        "debug-profiling",
                        "--build-profile",
                        "debug",
                        "--",
                        sys.executable,
                        "-c",
                        child,
                    ],
                    env=dict(
                        environ,
                        XERJ_DEBUG_CPU_SECONDS="9",
                        XERJ_DEBUG_HEAP_SECONDS="9",
                    ),
                    check=True,
                )
                self.assertEqual((output / requested).read_text(), "1")
                self.assertFalse((output / unrequested).exists())

    def test_stop_after_requires_publication_grace(self):
        result = subprocess.run(
            [
                sys.executable,
                str(HERE / "capture.py"),
                "--output",
                "/unused",
                "--cpu-seconds",
                "10",
                "--delay-seconds",
                "5",
                "--stop-after",
                "15",
                "--workload",
                "unused",
                "--corpus",
                "unused",
                "--concurrency",
                "1",
                "--cache-state",
                "cold",
                "--build-features",
                "debug-profiling",
                "--build-profile",
                "profiling",
                "--",
                "/usr/bin/true",
            ],
            check=False,
            capture_output=True,
            text=True,
        )
        self.assertEqual(result.returncode, 2)
        self.assertIn("after capture", result.stderr)


if __name__ == "__main__":
    unittest.main()
