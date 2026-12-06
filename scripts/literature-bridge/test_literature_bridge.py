#!/usr/bin/env python3
"""Schema, exact-join, and sharded-search checks for the literature bridge.

The join checks recompute every formalized/missing bit from
fixtures/links.json, which ingest.py writes from the Mathlib checkout.
A link that is not in that fixture fails. Search checks need the musl
`xerj` binary and are required when LITERATURE_BRIDGE_REQUIRE_SEARCH=1.
"""

from __future__ import annotations

import json
import os
import shutil
import subprocess
import tempfile
import unittest
import urllib.error
import urllib.request
from pathlib import Path

import ingest

ROOT = Path(__file__).resolve().parents[2]
PACK = ROOT / "tools" / "packs" / "math-literature-bridge"
SHARDS = PACK / "shards"
FIXTURE = Path(__file__).resolve().parent / "fixtures" / "links.json"
PROVENANCE = PACK / "provenance.json"
MATHLIB = "02a839bc624a28155c9f37ede1e7945c955633f4"
QUERIES = (
    "Yoneda lemma",
    "Zariski",
    "Pythagorean theorem",
    "Sylow",
    "Nakayama lemma",
)


def load_records():
    records = []
    for path in sorted(SHARDS.glob("*.jsonl")):
        for line in path.read_text(encoding="utf-8").splitlines():
            if not line.strip():
                continue
            rec = json.loads(line)
            rec["_shard"] = path.name
            records.append(rec)
    return records


def shard_name(rec: dict) -> str:
    copy = dict(rec)
    copy["label_id"] = rec["literature_id"].split(":", 1)[1]
    return ingest.shard_for(copy) + ".jsonl"


class LiteratureBridgeTest(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.records = load_records()
        cls.fixture = json.loads(FIXTURE.read_text(encoding="utf-8"))
        cls.provenance = json.loads(PROVENANCE.read_text(encoding="utf-8"))
        cls.by_id = {r["literature_id"]: r for r in cls.records}

    def test_schema_and_ids(self):
        self.assertGreater(len(self.records), 1000)
        self.assertEqual(len(self.by_id), len(self.records))
        required = {
            "literature_id",
            "title",
            "catalog",
            "kind",
            "status",
            "lean_declaration",
            "lean_declarations",
            "lean_file",
            "lean_paths",
            "evidence_type",
            "msc",
            "chapter",
            "statement_excerpt",
            "page_url",
            "mathlib_commit",
            "body_text",
        }
        catalogs = set()
        for rec in self.records:
            missing = required - rec.keys()
            self.assertFalse(missing, rec["literature_id"])
            self.assertEqual(rec["mathlib_commit"], MATHLIB)
            self.assertIn(rec["status"], ("formalized", "missing"))
            self.assertIn(rec["catalog"], ("stacks", "wikidata", "100-theorems"))
            catalogs.add(rec["catalog"])
            self.assertEqual(rec["_shard"], shard_name(rec))
            if rec["status"] == "formalized":
                self.assertTrue(rec["lean_declarations"])
                self.assertTrue(rec["evidence_type"])
                self.assertEqual(rec["lean_declaration"], rec["lean_declarations"][0])
            else:
                self.assertEqual(rec["lean_declarations"], [])
                self.assertEqual(rec["evidence_type"], "")
                self.assertEqual(rec["lean_declaration"], "")
                self.assertEqual(rec["lean_file"], "")
        self.assertEqual(catalogs, {"stacks", "wikidata", "100-theorems"})
        shards = {r["_shard"] for r in self.records}
        self.assertGreater(len(shards), 8)
        self.assertFalse(any(name == "records.jsonl" for name in shards))
        biggest = max(sum(1 for r in self.records if r["_shard"] == name) for name in shards)
        self.assertLess(biggest, len(self.records) / 10)

    def test_stacks_join_is_exact(self):
        links = self.fixture["stacks"]
        stacks = [r for r in self.records if r["catalog"] == "stacks"]
        catalog = {}
        for rec in stacks:
            tag = rec["literature_id"].split(":", 1)[1]
            self.assertRegex(tag, r"[0-9A-Z]{4}")
            self.assertEqual(rec["page_url"], f"https://stacks.math.columbia.edu/tag/{tag}")
            self.assertIn(rec["kind"], ("theorem", "lemma", "proposition", "definition"))
            self.assertTrue(rec["title"])
            catalog[tag] = rec
            if rec["status"] == "formalized":
                self.assertEqual(rec["evidence_type"], "stacks_attribute")
                self.assertIn(tag, links)
                self.assertEqual(
                    rec["lean_declarations"],
                    [row["name"] for row in links[tag]],
                )
                self.assertEqual(
                    rec["lean_paths"],
                    [f"{row['file']}:{row['line']}" for row in links[tag] if row.get("file")],
                )
            else:
                self.assertNotIn(tag, links)
        for tag, rows in links.items():
            if tag in catalog:
                self.assertEqual(catalog[tag]["status"], "formalized", tag)
            else:
                self.assertIn(tag, self.provenance["stacks_attributes_not_in_catalog"])
        self.assertEqual(
            set(self.provenance["stacks_attributes_not_in_catalog"]),
            set(links) - set(catalog),
        )
        # Anchors read off the pinned Mathlib and Stacks sources.
        nakayama = catalog["00DV"]
        self.assertEqual(nakayama["status"], "formalized")
        self.assertIn("Nakayama", nakayama["title"])
        self.assertIn("Submodule.eq_smul_of_le_smul_of_le_jacobson", nakayama["lean_declarations"])
        self.assertIn("Let $R$ be a ring", nakayama["statement_excerpt"])
        yoneda = catalog["001P"]
        self.assertIn("Yoneda", yoneda["title"])
        self.assertTrue(any("yoneda_full" in name for name in yoneda["lean_declarations"]))
        self.assertEqual(catalog["0GLX"]["status"], "missing")

    def test_wikidata_and_hundred_joins(self):
        wd_links = self.fixture["wikidata"]
        plus = self.fixture["plus_decls"]
        hundred = self.fixture["hundred"]
        wd = [r for r in self.records if r["catalog"] == "wikidata"]
        catalog = {r["literature_id"].split(":", 1)[1]: r for r in wd}
        for qid, rec in catalog.items():
            self.assertRegex(qid, r"Q\d+")
            self.assertEqual(rec["page_url"], f"https://www.wikidata.org/wiki/{qid}")
            self.assertTrue(rec["title"])
            attr = [row["name"] for row in wd_links.get(qid, [])]
            curated = plus.get(qid, [])
            if rec["evidence_type"] == "wikidata_attribute":
                self.assertTrue(attr, qid)
                self.assertTrue(set(attr) <= set(rec["lean_declarations"]))
            elif rec["evidence_type"] == "curated_1000":
                self.assertFalse(attr, qid)
                self.assertTrue(curated)
                self.assertTrue(set(curated) <= set(rec["lean_declarations"]))
            elif rec["evidence_type"] == "":
                self.assertFalse(attr, qid)
                self.assertFalse(curated, qid)
            else:
                self.fail(f"{qid} evidence {rec['evidence_type']}")
        for qid in wd_links:
            if qid in catalog:
                self.assertEqual(catalog[qid]["evidence_type"], "wikidata_attribute", qid)
            else:
                self.assertIn(qid, self.provenance["wikidata_attributes_not_in_catalog"])
        pyth = catalog["Q11518"]
        self.assertEqual(pyth["title"], "Pythagorean theorem")
        self.assertEqual(pyth["status"], "formalized")
        self.assertEqual(pyth["evidence_type"], "curated_1000")
        self.assertEqual(
            pyth["lean_declarations"],
            ["EuclideanGeometry.dist_sq_eq_dist_sq_add_dist_sq_iff_angle_eq_pi_div_two"],
        )
        self.assertNotIn("Q11518", wd_links)
        rows = [r for r in self.records if r["catalog"] == "100-theorems"]
        self.assertEqual(len(rows), 100)
        for rec in rows:
            number = rec["literature_id"].split(":", 1)[1]
            self.assertEqual(rec["title"], hundred[number]["title"])
            self.assertEqual(rec["lean_declarations"], hundred[number]["decls"])
            if hundred[number]["decls"]:
                self.assertEqual(rec["evidence_type"], "curated_100")
            else:
                self.assertEqual(rec["status"], "missing")
        four = self.by_id["100:4"]
        self.assertEqual(four["title"], "Pythagorean Theorem")
        self.assertEqual(four["status"], "formalized")
        self.assertEqual(four["lean_declaration"], pyth["lean_declaration"])

    def test_provenance_matches_records(self):
        counts = self.provenance["counts"]
        self.assertEqual(counts["records"], len(self.records))
        for catalog, key in (
            ("stacks", "stacks"),
            ("wikidata", "wikidata"),
            ("100-theorems", "hundred"),
        ):
            rows = [r for r in self.records if r["catalog"] == catalog]
            formal = sum(r["status"] == "formalized" for r in rows)
            self.assertEqual(counts[key], len(rows))
            self.assertEqual(counts[f"{key}_formalized"], formal)
            self.assertEqual(counts[f"{key}_missing"], len(rows) - formal)
        self.assertEqual(self.provenance["mathlib_commit"], MATHLIB)
        self.assertEqual(counts["shard_files"], len(list(SHARDS.glob("*.jsonl"))))
        self.assertIn("403", self.provenance["not_ingested"])
        self.assertIn("502", self.provenance["not_ingested"])
        self.assertTrue((PACK / "STACKS-GFDL-1.2.txt").is_file())
        self.assertIn("GNU Free Documentation License", (PACK / "STACKS-GFDL-1.2.txt").read_text(encoding="utf-8")[:400])


class XerjSearchTest(unittest.TestCase):
    def test_sharded_code_search(self):
        xerj = shutil.which("xerj") or os.environ.get("XERJ_BIN")
        if not xerj:
            if os.environ.get("LITERATURE_BRIDGE_REQUIRE_SEARCH") == "1":
                self.fail("xerj is not on PATH")
            self.skipTest("xerj is not on PATH")
        home = Path(os.environ.get("XERJ_CODE_HOME", "/tmp/litbridge/code"))
        data = Path(os.environ.get("LITERATURE_BRIDGE_DATA", "/tmp/litbridge/node"))
        port = os.environ.get("LITERATURE_BRIDGE_PORT", "9217")
        url = f"http://127.0.0.1:{port}"
        env = os.environ.copy()
        env["XERJ_CODE_HOME"] = str(home)
        env["XERJ_DISABLE_FEEDBACK"] = "true"
        env["XERJ_URL"] = url
        self._ensure_node(xerj, data, port, url, env)
        build = subprocess.run(
            [
                xerj,
                "corpus",
                "build",
                "math-literature-bridge",
                "--recipe",
                str(PACK / "recipe.toml"),
                "--fresh",
            ],
            cwd=ROOT,
            env=env,
            text=True,
            capture_output=True,
        )
        self.assertEqual(build.returncode, 0, build.stderr[-2000:] + build.stdout[-2000:])
        pack = home / "builds" / "math-literature-bridge" / "pack" / "math-literature-bridge"
        self.assertTrue((pack / "manifest.json").is_file(), build.stdout[-500:])
        materialized = list(pack.glob("records-*.jsonl"))
        self.assertGreater(len(materialized), 1)
        add = subprocess.run(
            [xerj, "corpus", "add", "math-literature-bridge", "--from", str(pack)],
            cwd=ROOT,
            env=env,
            text=True,
            capture_output=True,
        )
        self.assertEqual(add.returncode, 0, add.stderr[-2000:] + add.stdout[-2000:])
        slug_files = list((home / "corpora" / "math-literature-bridge").glob("*/records.jsonl"))
        self.assertGreater(len(slug_files), 8, "corpus add collapsed the shards")
        index = subprocess.run(
            [xerj, "corpus", "index", "math-literature-bridge", "--url", url, "--fresh"],
            cwd=ROOT,
            env=env,
            text=True,
            capture_output=True,
        )
        self.assertIn(index.returncode, (0, 3), index.stderr[-2000:] + index.stdout[-2000:])
        for query in QUERIES:
            proc = subprocess.run(
                [xerj, "code", "math-literature-bridge", query, "-k", "40", "--json", "--url", url],
                cwd=ROOT,
                env=env,
                text=True,
                capture_output=True,
            )
            self.assertEqual(proc.returncode, 0, f"{query}\n{proc.stderr[-1500:]}\n{proc.stdout[-1500:]}")
            hits = json.loads(proc.stdout)["hits"]["hits"]
            statuses = {self._status(hit) for hit in hits}
            paths = {self._path(hit) for hit in hits}
            paths.discard("")
            self.assertGreater(len(hits), 2, f"{query} returned {len(hits)} hits")
            self.assertIn("formalized", statuses, f"{query} statuses {statuses}")
            self.assertIn("missing", statuses, f"{query} statuses {statuses}")
            self.assertGreater(len(paths), 1, f"{query} paths {paths}")

    def test_missing_recipe_path_fails(self):
        xerj = shutil.which("xerj") or os.environ.get("XERJ_BIN")
        if not xerj:
            if os.environ.get("LITERATURE_BRIDGE_REQUIRE_SEARCH") == "1":
                self.fail("xerj is not on PATH")
            self.skipTest("xerj is not on PATH")
        with tempfile.TemporaryDirectory() as tmp:
            tmp = Path(tmp)
            recipe = tmp / "recipe.toml"
            recipe.write_text(
                "\n".join(
                    [
                        "[recipe]",
                        "format = 1",
                        'name = "missing-literature-bridge"',
                        'description = "negative control"',
                        "[[sources]]",
                        'slug = "gone"',
                        'kind = "dir"',
                        'path = "no-such-records"',
                        'glob = "*.jsonl"',
                        'format = "flat"',
                        'licence = "CC0-1.0"',
                        "[identity]",
                        'edges = [{ field = "literature_id" }]',
                        "[emit]",
                        "shards = 1",
                        "",
                    ]
                ),
                encoding="utf-8",
            )
            env = os.environ.copy()
            env["XERJ_CODE_HOME"] = str(tmp / "home")
            env["XERJ_DISABLE_FEEDBACK"] = "true"
            proc = subprocess.run(
                [xerj, "corpus", "build", "missing-literature-bridge", "--recipe", str(recipe)],
                cwd=tmp,
                env=env,
                text=True,
                capture_output=True,
            )
            self.assertNotEqual(proc.returncode, 0, proc.stdout)
            self.assertIn("cannot be read", proc.stderr)
            self.assertFalse((tmp / "home" / "builds" / "missing-literature-bridge" / "pack").exists())

    @staticmethod
    def _ensure_node(xerj, data: Path, port: str, url: str, env: dict):
        try:
            with urllib.request.urlopen(url, timeout=2) as resp:
                if resp.status < 500:
                    return
        except (urllib.error.URLError, TimeoutError):
            pass
        data.mkdir(parents=True, exist_ok=True)
        proc = subprocess.run(
            [xerj, "--data-dir", str(data), "--insecure", "--port", port, "--detach"],
            env=env,
            text=True,
            capture_output=True,
        )
        if proc.returncode != 0:
            raise AssertionError(proc.stderr[-1500:] + proc.stdout[-1500:])
        for _ in range(40):
            try:
                with urllib.request.urlopen(url, timeout=2) as resp:
                    if resp.status < 500:
                        return
            except (urllib.error.URLError, TimeoutError):
                import time

                time.sleep(0.25)
        raise AssertionError(f"node did not answer on {url}")

    @staticmethod
    def _status(hit: dict) -> str:
        src = hit.get("_source") or {}
        status = src.get("status")
        if status in ("formalized", "missing"):
            return status
        body = src.get("body") or ""
        for line in str(body).splitlines():
            if line in ("formalized", "missing"):
                return line
        return ""

    @staticmethod
    def _path(hit: dict) -> str:
        src = hit.get("_source") or {}
        return str(src.get("ax_path") or src.get("path") or src.get("origin") or "")


if __name__ == "__main__":
    unittest.main()
