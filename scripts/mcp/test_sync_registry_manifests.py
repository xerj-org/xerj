#!/usr/bin/env python3
"""Unit tests for scripts/mcp/sync_registry_manifests.py."""
from __future__ import annotations

import copy
import hashlib
import io
import json
import os
import shutil
import sys
import tempfile
import unittest
from pathlib import Path
from unittest import mock

SCRIPT_DIR = Path(__file__).resolve().parent
REPO_ROOT = SCRIPT_DIR.parents[1]
if str(SCRIPT_DIR) not in sys.path:
    sys.path.insert(0, str(SCRIPT_DIR))

import sync_registry_manifests as srm  # noqa: E402

SAMPLE_HASH = "a" * 64
SAMPLE_HASH_2 = "b" * 64


def make_fixture_repo(tmp: Path) -> Path:
    """Create an isolated repo copy with valid baseline manifests."""
    (tmp / "packaging" / "mcpb").mkdir(parents=True)
    (tmp / "packaging" / "docker-mcp").mkdir(parents=True)
    (tmp / ".claude-plugin").mkdir(parents=True)

    server = {
        "$schema": srm.MCP_SERVER_SCHEMA,
        "name": "io.github.xerj-org/xerj",
        "title": "XERJ",
        "description": "The search engine for AI agents: cited answers from your local code, docs, specs and logs.",
        "version": "1.0.0-rc.100",
        "websiteUrl": "https://xerj.org",
        "repository": {"url": "https://github.com/xerj-org/xerj", "source": "github"},
        "packages": [
            {
                "registryType": "mcpb",
                "identifier": "https://github.com/xerj-org/xerj/releases/download/mcpb-v1.0.0-rc.100/xerj-mcp-1.0.0-rc.100.mcpb",
                "fileSha256": SAMPLE_HASH,
                "transport": {"type": "stdio"},
                "environmentVariables": [
                    {
                        "name": "XERJ_URL",
                        "description": "XERJ listener URL",
                        "default": "http://localhost:9200",
                        "isRequired": False,
                    }
                ],
                "version": "1.0.0-rc.100",
            }
        ],
    }
    mcpb = {
        "manifest_version": "0.3",
        "name": "xerj",
        "display_name": "XERJ",
        "version": "@VERSION@",
        "description": "Local-first search and MCP server.",
        "server": {
            "type": "binary",
            "entry_point": "server/xerj-mcp.sh",
            "mcp_config": {"command": "/bin/sh", "args": ["${__dirname}/server/xerj-mcp.sh"]},
        },
        "compatibility": {"platforms": ["darwin", "linux", "win32"]},
    }
    marketplace = {
        "name": "xerj",
        "description": "XERJ plugins for Claude Code.",
        "owner": {"name": "xerj-org", "email": "git@xerj.org", "url": "https://xerj.org"},
        "plugins": [
            {
                "name": "xerj",
                "source": "./plugins/xerj",
                "description": "XERJ MCP server.",
            },
            {
                "name": "xerj-knowledge",
                "source": "./plugins/xerj-knowledge",
                "description": "Local document search.",
            },
        ],
    }
    glama = {
        "$schema": srm.GLAMA_SCHEMA,
        "maintainers": ["xerj-org"],
    }
    dockerfile = (
        "FROM alpine:3.20 AS fetch\n"
        "ARG XERJ_VERSION=1.0.0-rc.100\n"
        "ARG TARGETARCH\n"
    )

    (tmp / "server.json").write_text(json.dumps(server, indent=2) + "\n", encoding="utf-8")
    (tmp / "packaging" / "mcpb" / "manifest.json").write_text(json.dumps(mcpb, indent=2) + "\n", encoding="utf-8")
    (tmp / ".claude-plugin" / "marketplace.json").write_text(json.dumps(marketplace, indent=2) + "\n", encoding="utf-8")
    (tmp / "glama.json").write_text(json.dumps(glama, indent=2) + "\n", encoding="utf-8")
    (tmp / "packaging" / "docker-mcp" / "Dockerfile").write_text(dockerfile, encoding="utf-8")
    return tmp


class TestParseSha256Sums(unittest.TestCase):
    def test_parses_standard_and_binary_marker_and_crlf(self) -> None:
        text = (
            "# release checksums\r\n"
            f"{SAMPLE_HASH.upper()}  xerj-mcp-1.0.0-rc.107.mcpb\r\n"
            f"{SAMPLE_HASH_2} *xerj-1.0.0-rc.107-x86_64-unknown-linux-musl.tar.gz\n"
            "\n"
        )
        sums = srm.parse_sha256sums(text)
        self.assertEqual(sums["xerj-mcp-1.0.0-rc.107.mcpb"], SAMPLE_HASH)
        self.assertEqual(sums["xerj-1.0.0-rc.107-x86_64-unknown-linux-musl.tar.gz"], SAMPLE_HASH_2)

    def test_rejects_malformed_hash(self) -> None:
        with self.assertRaises(srm.ManifestError):
            srm.parse_sha256sums("deadbeef  xerj.tar.gz\n")

    def test_rejects_conflicting_duplicate(self) -> None:
        text = f"{SAMPLE_HASH}  xerj.tar.gz\n{SAMPLE_HASH_2}  xerj.tar.gz\n"
        with self.assertRaises(srm.ManifestError):
            srm.parse_sha256sums(text)


class TestSyncAndValidation(unittest.TestCase):
    def setUp(self) -> None:
        self.tmp = Path(tempfile.mkdtemp(prefix="xerj-sync-test-"))
        self.repo = make_fixture_repo(self.tmp)

    def tearDown(self) -> None:
        shutil.rmtree(self.tmp, ignore_errors=True)

    def test_sync_from_sha256sums_updates_all_manifests(self) -> None:
        sums_path = self.tmp / "SHA256SUMS"
        sums_path.write_text(
            f"{SAMPLE_HASH_2}  xerj-mcp-1.0.0-rc.107.mcpb\n",
            encoding="utf-8",
        )
        res = srm.sync_manifests(
            root=self.repo,
            tag="v1.0.0-rc.107",
            sha256sums_path=sums_path,
        )
        self.assertEqual(res["version"], "1.0.0-rc.107")
        self.assertEqual(res["mcpb_sha256"], SAMPLE_HASH_2)

        server = json.loads((self.repo / "server.json").read_text(encoding="utf-8"))
        self.assertEqual(server["version"], "1.0.0-rc.107")
        pkg = server["packages"][0]
        self.assertEqual(pkg["version"], "1.0.0-rc.107")
        self.assertEqual(pkg["fileSha256"], SAMPLE_HASH_2)
        self.assertEqual(
            pkg["identifier"],
            "https://github.com/xerj-org/xerj/releases/download/mcpb-v1.0.0-rc.107/xerj-mcp-1.0.0-rc.107.mcpb",
        )

        mcpb = json.loads((self.repo / "packaging" / "mcpb" / "manifest.json").read_text(encoding="utf-8"))
        self.assertEqual(mcpb["version"], "1.0.0-rc.107")

        market = json.loads((self.repo / ".claude-plugin" / "marketplace.json").read_text(encoding="utf-8"))
        self.assertEqual(market["metadata"]["version"], "1.0.0-rc.107")
        for plugin in market["plugins"]:
            self.assertEqual(plugin["version"], "1.0.0-rc.107")

        glama = json.loads((self.repo / "glama.json").read_text(encoding="utf-8"))
        self.assertEqual(glama, {"$schema": srm.GLAMA_SCHEMA, "maintainers": ["xerj-org"]})

        df = (self.repo / "packaging" / "docker-mcp" / "Dockerfile").read_text(encoding="utf-8")
        self.assertIn("ARG XERJ_VERSION=1.0.0-rc.107", df)

        # CLI --check passes after sync
        rc = srm.main(["--root", str(self.repo), "--check", "--tag", "v1.0.0-rc.107", "--sha256sums", str(sums_path)])
        self.assertEqual(rc, 0)

    def test_check_uses_manifest_version_for_checksums_without_tag(self) -> None:
        version = "1.2.3"
        srm.sync_manifests(root=self.repo, tag=version, mcpb_sha256=SAMPLE_HASH)
        sums = self.tmp / "SHA256SUMS"
        args = ["--root", str(self.repo), "--check", "--sha256sums", str(sums)]
        bundle = f"xerj-mcp-{version}.mcpb"
        server = self.repo / "server.json"
        original = server.read_bytes()

        with mock.patch("sys.stderr", new_callable=io.StringIO) as errors:
            self.assertEqual(srm.main(args), 1)
        self.assertIn("--sha256sums file not found", errors.getvalue())

        sums.write_text(f"{SAMPLE_HASH_2}  {bundle}\n", encoding="utf-8")
        with mock.patch("sys.stderr", new_callable=io.StringIO) as errors:
            self.assertEqual(srm.main(args), 1)
        self.assertIn("fileSha256 mismatch", errors.getvalue())
        self.assertEqual(server.read_bytes(), original)

        sums.write_text(f"{SAMPLE_HASH}  {bundle}\n", encoding="utf-8")
        self.assertEqual(srm.main(args), 0)

    def test_sync_from_mcpb_file_computes_hash_and_detects_mismatch(self) -> None:
        bundle = self.tmp / "xerj-mcp-1.0.0-rc.107.mcpb"
        payload = b"deterministic-mcpb-zip-bytes"
        bundle.write_bytes(payload)
        expected = hashlib.sha256(payload).hexdigest()

        res = srm.sync_manifests(root=self.repo, tag="v1.0.0-rc.107", mcpb_file=bundle)
        self.assertEqual(res["mcpb_sha256"], expected)

        # Conflicting SHA256SUMS must fail loudly
        bad_sums = self.tmp / "BAD_SHA256SUMS"
        bad_sums.write_text(f"{SAMPLE_HASH}  xerj-mcp-1.0.0-rc.107.mcpb\n", encoding="utf-8")
        with self.assertRaises(srm.ManifestError):
            srm.sync_manifests(
                root=self.repo,
                tag="v1.0.0-rc.107",
                sha256sums_path=bad_sums,
                mcpb_file=bundle,
            )

    def test_refuses_sync_without_mcpb_hash(self) -> None:
        sums_path = self.tmp / "SHA256SUMS"
        sums_path.write_text(
            f"{SAMPLE_HASH}  xerj-1.0.0-rc.107-x86_64-unknown-linux-musl.tar.gz\n",
            encoding="utf-8",
        )
        with self.assertRaises(srm.ManifestError):
            srm.sync_manifests(root=self.repo, tag="v1.0.0-rc.107", sha256sums_path=sums_path)

    def test_mcp_registry_schema_validation_rules(self) -> None:
        base = json.loads((self.repo / "server.json").read_text(encoding="utf-8"))
        self.assertEqual(srm.validate_server_json(base), [])

        bad_desc = copy.deepcopy(base)
        bad_desc["description"] = "x" * 101
        self.assertTrue(any("maxLength 100" in e for e in srm.validate_server_json(bad_desc)))

        bad_name = copy.deepcopy(base)
        bad_name["name"] = "wrong-namespace/xerj"
        self.assertTrue(any("io.github.xerj-org/xerj" in e for e in srm.validate_server_json(bad_name)))

        bad_ver = copy.deepcopy(base)
        bad_ver["version"] = "^1.0.0"
        self.assertTrue(any("version" in e for e in srm.validate_server_json(bad_ver)))

        bad_url = copy.deepcopy(base)
        bad_url["packages"][0]["identifier"] = "https://github.com/xerj-org/xerj/releases/download/v1.0.0/bundle.zip"
        self.assertTrue(any("mcp" in e for e in srm.validate_server_json(bad_url)))

        bad_sha = copy.deepcopy(base)
        bad_sha["packages"][0]["fileSha256"] = "not-a-sha"
        self.assertTrue(any("fileSha256" in e for e in srm.validate_server_json(bad_sha)))

    def test_glama_schema_validation_rules(self) -> None:
        self.assertEqual(
            srm.validate_glama_json({"$schema": srm.GLAMA_SCHEMA, "maintainers": ["xerj-org"]}),
            [],
        )
        self.assertTrue(
            srm.validate_glama_json({"$schema": srm.GLAMA_SCHEMA, "maintainers": ["xerj-org"], "version": "1.0.0"})
        )
        self.assertTrue(
            srm.validate_glama_json({"$schema": srm.GLAMA_SCHEMA, "maintainers": ["xerj-org", "xerj-org"]})
        )
        self.assertTrue(
            srm.validate_glama_json({"$schema": srm.GLAMA_SCHEMA, "maintainers": []})
        )

    @unittest.skipUnless(os.name == "posix", "requires POSIX permission bits")
    def test_sync_preserves_per_file_permissions(self) -> None:
        modes = {
            "server.json": 0o644,
            "packaging/mcpb/manifest.json": 0o640,
            ".claude-plugin/marketplace.json": 0o600,
            "glama.json": 0o664,
            "packaging/docker-mcp/Dockerfile": 0o644,
        }
        for name, mode in modes.items():
            (self.repo / name).chmod(mode)

        srm.sync_manifests(root=self.repo, tag="1.2.3", mcpb_sha256=SAMPLE_HASH_2)

        for name, mode in modes.items():
            with self.subTest(name=name):
                self.assertEqual((self.repo / name).stat().st_mode & 0o777, mode)

    def test_atomic_rollback_restores_originals_on_replace_failure(self) -> None:
        server = self.repo / "server.json"
        if os.name == "posix":
            server.chmod(0o640)
        orig_mode = server.stat().st_mode
        orig_server = server.read_bytes()
        orig_mcpb = (self.repo / "packaging" / "mcpb" / "manifest.json").read_bytes()

        real_replace = os.replace
        calls = {"count": 0}

        def flaky_replace(src: object, dst: object) -> None:
            calls["count"] += 1
            if calls["count"] == 2:
                raise OSError("simulated disk error on second file")
            real_replace(src, dst)

        with mock.patch("os.replace", side_effect=flaky_replace):
            with self.assertRaises(OSError):
                srm.sync_manifests(
                    root=self.repo,
                    tag="v1.0.0-rc.107",
                    mcpb_sha256=SAMPLE_HASH_2,
                )

        self.assertEqual(server.read_bytes(), orig_server)
        self.assertEqual(server.stat().st_mode, orig_mode)
        self.assertEqual((self.repo / "packaging" / "mcpb" / "manifest.json").read_bytes(), orig_mcpb)

    def test_repo_manifests_are_valid_and_synced(self) -> None:
        _, docs = srm.load_manifests(REPO_ROOT)
        errors = srm.validate_all(docs)
        self.assertEqual(errors, [], f"repo manifests invalid: {errors}")


if __name__ == "__main__":
    unittest.main(verbosity=2)
