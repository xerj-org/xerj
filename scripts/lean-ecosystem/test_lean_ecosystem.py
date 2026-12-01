#!/usr/bin/env python3
"""Schema, pin, shard, pack-build, and search checks for the lean-ecosystem pack.

Search and ``corpus build`` run when ``XERJ_BIN`` is set (or ``xerj`` is on
``PATH``) and, for search, when ``XERJ_URL`` answers. A missing binary skips
only those two parts; schema and pin checks always run.
"""

from __future__ import annotations

import json
import os
import shutil
import subprocess
import unittest
import urllib.request
from pathlib import Path

from lean_source import parse_lean

ROOT = Path(__file__).resolve().parent
REPO = ROOT.parents[1]
PACK = REPO / "tools/packs/lean-ecosystem"
PINS = json.loads((ROOT / "pins.json").read_text(encoding="utf-8"))
KINDS = {"theorem", "lemma", "def", "structure", "class", "inductive", "abbrev"}
REQUIRED = {
    "decl_id",
    "name",
    "kind",
    "module",
    "file_path",
    "line",
    "docstring",
    "signature",
    "has_sorry",
    "extraction_method",
    "project",
    "project_title",
    "commit",
    "lean_toolchain",
    "proof_status",
    "blueprint_leanok",
    "blueprint_uses",
    "title",
}


def _records():
    shards = sorted((PACK / "shards").rglob("*.jsonl"))
    for path in shards:
        for line in path.read_text(encoding="utf-8").splitlines():
            if line.strip():
                yield path, json.loads(line)


class ParserTests(unittest.TestCase):
    def test_sorry_namespace_and_doc(self):
        src = """
namespace Nat
/-- four divides or a prime does -/
theorem foo (n : Nat) : True := by
  sorry

private lemma hidden : True := by
  exact trivial
end Nat

theorem bar : True := trivial
"""
        decls = parse_lean(src)
        names = {d.name: d for d in decls}
        self.assertIn("Nat.foo", names)
        self.assertNotIn("Nat.hidden", names)
        self.assertTrue(names["Nat.foo"].has_sorry)
        self.assertEqual(names["Nat.foo"].docstring, "four divides or a prime does")
        self.assertIn("bar", names)
        self.assertFalse(names["bar"].has_sorry)

    def test_root_and_structure(self):
        src = """
namespace Foo
structure Bar where
  x : Nat
end Foo
"""
        decls = parse_lean(src)
        self.assertEqual([d.name for d in decls], ["Foo.Bar"])
        self.assertEqual(decls[0].kind, "structure")

    def test_comment_sorry_does_not_count(self):
        src = "theorem t : True := by\n  -- not a sorry\n  trivial\n"
        decls = parse_lean(src)
        self.assertEqual(len(decls), 1)
        self.assertFalse(decls[0].has_sorry)


class ShardTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.rows = list(_records())
        cls.catalog = json.loads((PACK / "catalog.json").read_text(encoding="utf-8"))

    def test_pins_match_records_and_catalog(self):
        by_id = {p["id"]: p for p in PINS["projects"]}
        seen = {row["project"] for _, row in self.rows}
        self.assertEqual(seen, set(by_id))
        for project in self.catalog["projects"]:
            pin = by_id[project["id"]]
            self.assertEqual(project["commit"], pin["commit"])
            self.assertEqual(project["lean_toolchain"], pin["lean_toolchain"])
            self.assertEqual(project["license"], "Apache-2.0")
            self.assertTrue(project["commit"])
        for _, row in self.rows:
            pin = by_id[row["project"]]
            self.assertEqual(row["commit"], pin["commit"])
            self.assertEqual(row["lean_toolchain"], pin["lean_toolchain"])

    def test_mathlib_pin_is_archive_commit(self):
        for pid in ("mathlib-archive", "mathlib-counterexamples"):
            rows = [r for _, r in self.rows if r["project"] == pid]
            self.assertTrue(rows)
            self.assertTrue(all(r["commit"].startswith("02a839bc") for r in rows))
            prefix = "Archive/" if pid.endswith("archive") else "Counterexamples/"
            self.assertTrue(all(r["file_path"].startswith(prefix) for r in rows))

    def test_schema_and_uniform_method(self):
        methods: dict[str, set[str]] = {}
        for path, row in self.rows:
            missing = REQUIRED - row.keys()
            self.assertFalse(missing, f"{path} missing {missing}")
            self.assertIn(row["kind"], KINDS)
            self.assertIn(row["extraction_method"], {"olean", "source"})
            self.assertIsInstance(row["has_sorry"], bool)
            self.assertIsInstance(row["line"], int)
            self.assertGreater(row["line"], 0)
            methods.setdefault(row["project"], set()).add(row["extraction_method"])
        for project, kinds in methods.items():
            self.assertEqual(len(kinds), 1, f"{project} mixed {kinds}")

    def test_sharded_by_module_not_one_records_file(self):
        files = list((PACK / "shards").rglob("*.jsonl"))
        self.assertGreater(len(files), 100)
        self.assertFalse(any(p.name == "records.jsonl" for p in files))
        # one module per file
        for path in files:
            mods = set()
            projects = set()
            for line in path.read_text(encoding="utf-8").splitlines():
                if not line.strip():
                    continue
                row = json.loads(line)
                mods.add(row["module"])
                projects.add(row["project"])
            self.assertEqual(len(projects), 1, path)
            self.assertEqual(len(mods), 1, path)
        # recipe has one source per shard, not a single glob of everything
        recipe = (PACK / "recipe.toml").read_text(encoding="utf-8")
        self.assertEqual(recipe.count('kind = "dir"'), len(files))
        self.assertNotIn('glob = "records.jsonl"', recipe)

    def test_catalog_counts_match_shards(self):
        self.assertEqual(self.catalog["records"], len(self.rows))
        self.assertEqual(self.catalog["shard_files"], len(list((PACK / "shards").rglob("*.jsonl"))))
        for project in self.catalog["projects"]:
            rows = [r for _, r in self.rows if r["project"] == project["id"]]
            self.assertEqual(project["declarations"], len(rows))
            sorry = sum(1 for r in rows if r["kind"] in {"theorem", "lemma"} and r["has_sorry"])
            proved = sum(1 for r in rows if r["kind"] in {"theorem", "lemma"} and not r["has_sorry"])
            self.assertEqual(project["sorry"], sorry)
            self.assertEqual(project["proved"], proved)

    def test_known_declarations(self):
        names = {(r["project"], r["name"]) for _, r in self.rows}
        # Present whichever method produced the project. These names are in
        # the source of every pin we checked by hand.
        flt = {n for p, n in names if p == "flt"}
        self.assertTrue(any(n.endswith("B4_proof") or n == "FLT.Bosses.B4_proof" for n in flt))
        self.assertTrue(any("of_p_ge_5" in n for n in flt))
        pfr = {n for p, n in names if p == "pfr"}
        self.assertIn("Marton.pfr_conjecture", pfr)
        sorry = {
            r["name"]
            for _, r in self.rows
            if r["project"] == "pfr" and r["has_sorry"]
        }
        self.assertIn("Marton.pfr_conjecture", sorry)


def _xerj() -> str | None:
    return os.environ.get("XERJ_BIN") or shutil.which("xerj")


class PackBuildTests(unittest.TestCase):
    def test_corpus_build_and_negative_control(self):
        xerj = _xerj()
        if not xerj:
            self.skipTest("XERJ_BIN not set")
        home = Path(os.environ.get("XERJ_CODE_HOME", "/tmp/xerj-lean-code"))
        env = os.environ.copy()
        env["XERJ_CODE_HOME"] = str(home)
        proc = subprocess.run(
            [xerj, "corpus", "build", "lean-ecosystem", "--recipe", str(PACK / "recipe.toml")],
            cwd=REPO,
            env=env,
            text=True,
            capture_output=True,
        )
        self.assertEqual(proc.returncode, 0, proc.stderr[-2000:])
        pack_dir = home / "builds" / "lean-ecosystem" / "pack" / "lean-ecosystem"
        self.assertTrue((pack_dir / "manifest.json").is_file())
        shards = list(pack_dir.glob("records-*.jsonl"))
        self.assertGreaterEqual(len(shards), 2)
        self.assertFalse((pack_dir / "records.jsonl").exists())
        # negative control: dir source whose path does not exist
        bad = home / "bad-recipe.toml"
        bad.write_text(
            "\n".join(
                [
                    "[recipe]",
                    "format = 1",
                    'name = "lean-eco-missing"',
                    'description = "negative control"',
                    "[[sources]]",
                    'slug = "missing"',
                    'kind = "dir"',
                    'path = "no-such-records"',
                    'glob = "*.jsonl"',
                    'format = "flat"',
                    'licence = "Apache-2.0"',
                    "[envelope]",
                    'id_from = ["decl_id"]',
                    'title_from = ["title"]',
                    'body_join = ["docstring"]',
                    'defs_from = ["name_syms"]',
                    "[identity]",
                    'edges = [{ field = "decl_id" }]',
                    "[merge]",
                    "precedence = []",
                    "[emit]",
                    "shards = 1",
                    "",
                ]
            ),
            encoding="utf-8",
        )
        neg = subprocess.run(
            [xerj, "corpus", "build", "lean-eco-missing", "--recipe", str(bad)],
            cwd=home,
            env=env,
            text=True,
            capture_output=True,
        )
        self.assertNotEqual(neg.returncode, 0)
        missing_pack = home / "builds" / "lean-eco-missing" / "pack"
        self.assertFalse(missing_pack.exists())
        add = subprocess.run(
            [xerj, "corpus", "add", "lean-eco-missing", "--from", str(missing_pack / "lean-eco-missing")],
            env=env,
            text=True,
            capture_output=True,
        )
        self.assertNotEqual(add.returncode, 0)
        self.assertFalse((home / "corpora" / "lean-eco-missing").exists())


class SearchTests(unittest.TestCase):
    def test_queries_return_more_than_two_hits(self):
        xerj = _xerj()
        url = os.environ.get("XERJ_URL", "")
        if not xerj or not url:
            self.skipTest("XERJ_BIN and XERJ_URL required")
        try:
            urllib.request.urlopen(url, timeout=3)
        except Exception as exc:
            self.skipTest(f"node not up: {exc}")
        env = os.environ.copy()
        queries = [
            "Fermat's Last Theorem",
            "Prime Number Theorem",
            "Carleson",
            "Freiman-Ruzsa",
            "sorry",
        ]
        for query in queries:
            proc = subprocess.run(
                [xerj, "code", "lean-ecosystem", query, "-k", "10", "--json"],
                env=env,
                text=True,
                capture_output=True,
            )
            self.assertEqual(proc.returncode, 0, proc.stderr[-1500:])
            # The JSON may be the whole stdout or a trailing object.
            blob = proc.stdout
            start = blob.find("{")
            self.assertGreaterEqual(start, 0, blob[:500])
            data = json.loads(blob[start:])
            hits = data.get("hits", {}).get("hits", [])
            self.assertGreater(len(hits), 2, f"{query} returned {len(hits)}")


if __name__ == "__main__":
    unittest.main()
