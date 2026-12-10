"""Parsers, MSC classification, dedupe, and shard layout. No network."""

from __future__ import annotations

import json
import sys
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))

from mathcanon.dedupe import cluster_entries
from mathcanon.http import Response
from mathcanon.msc import load_catalog
from mathcanon.normalize import normalize_title
from mathcanon.pack import (
    assign_index_files,
    group_by_branch,
    manifest_errors,
    per_file_cap_ceiling,
    write_recipe,
    write_shards,
)
from mathcanon.records import Entry
from mathcanon.sources.kerodon import parse_tag_page
from mathcanon.sources.mediawiki_dump import ingest_eom, ingest_proofwiki, parse_export_xml
from mathcanon.sources.nlab import cross_links, kind_from_title, parse_all_pages
from mathcanon.sources.planetmath import parse_tex
from mathcanon.sources.wikipedia import kind_for, msc_codes_from_entity, parse_categorymembers, parse_list_wikitext

ROOT = Path(__file__).resolve().parents[3]
CATALOG = load_catalog(ROOT / "tools" / "packs" / "math-reference-canon" / "msc2020-branches.json")

FERMAT = r"""
\pmcanonicalname{FermatsLittleTheorem}
\pmtitle{Fermat's little theorem}
\pmtype{Theorem}
\pmsynonym{Fermat's theorem}{FermatsLittleTheorem}
\pmclassification{msc}{11-00}
\pmclassification{msc}{16E30}
\pmrelated{EulerFermatTheorem}
\pmauthor{CWoo}{3771}
\endmetadata
\begin{thm*}[Fermat's little theorem]
If $a, p \in \mathbb{Z}$ with $p$ a prime and $p \nmid a$, then $a^{p-1} \equiv 1 \pmod{p}$.
\end{thm*}
\textbf{Remarks}. This remark must not be stored.
"""

NLAB_LIST = """
<a href="/nlab/show/HomePage">Home</a>
<a href="/nlab/show/Yoneda+lemma">Yoneda lemma</a>
<a href="/nlab/show/Yoneda+lemma">Yoneda lemma</a>
<a href="/nlab/show/adjoint+functor">adjoint functor</a>
<a href="/nlab/show/Stokes%27+theorem">Stokes' theorem</a>
"""

KERODON = """
<h1 class="tex-section"><span data-tag="0004">1.1</span> Simplicial Sets</h1>
<article class="env-definition" id="000H">
  <p><a class="environment-identifier" href="/tag/000H">Definition <span data-tag="000H">1.1.0.6</span>.</a>
  Let $X$ be a topological space. This sentence is the statement and must not be stored.</p>
</article>
<article class="env-remark" id="000R">
  <p><a class="environment-identifier" href="/tag/000R">Remark <span>1.1.0.7</span>.</a> A remark.</p>
</article>
"""

WIKITEXT = """
*[[List of lemmas]]
*[[Ax–Grothendieck theorem]] (''[[model theory]]'')
*[[Compactness theorem]]
* '''[[Fermat's little theorem]]'''
"""

XML_DUMP = """<?xml version="1.0"?>
<mediawiki xmlns="http://www.mediawiki.org/xml/export-0.10/">
  <page><title>Pythagorean theorem</title><ns>0</ns><revision><text>SECRET PROSE</text></revision></page>
  <page><title>Talk:Pythagorean theorem</title><ns>1</ns></page>
  <page><title>Some lemma</title><ns>0</ns></page>
</mediawiki>
"""


class FakeClient:
    def __init__(self, responses: dict[str, Response]) -> None:
        self.responses = responses
        self.urls: list[str] = []

    def get(self, url: str, *, cache: bool = True, accept: str | None = None) -> Response:
        self.urls.append(url)
        if url not in self.responses:
            return Response(url, None, "not-in-fixture", b"", "", url)
        return self.responses[url]


def _resp(url: str, status: int, body: str = "", error: str | None = None) -> Response:
    return Response(url, status, error, body.encode(), "text/html", url)


class NormalizeTests(unittest.TestCase):
    def test_apostrophe_and_article(self) -> None:
        self.assertEqual(normalize_title("The Fermat's little theorem"), "fermat little theorem")
        self.assertEqual(normalize_title("Fermat's little theorem"), normalize_title("Fermat little theorem"))
        self.assertEqual(normalize_title("Stokes' theorem"), "stokes theorem")
        self.assertNotEqual(
            normalize_title("fundamental theorem of calculus"),
            normalize_title("fundamental theorem of algebra"),
        )


class MscTests(unittest.TestCase):
    def test_branch_of_codes(self) -> None:
        self.assertEqual(CATALOG.branch_of("11A41"), "11")
        self.assertEqual(CATALOG.branch_of("11-00"), "11")
        self.assertEqual(CATALOG.branch_of("18-XX"), "18")
        self.assertIsNone(CATALOG.branch_of("99-XX"))
        self.assertEqual(len(CATALOG.branches), 63)

    def test_keyword_does_not_override_when_caller_has_a_code(self) -> None:
        # The catalog only suggests. Callers apply keywords when no code exists.
        self.assertEqual(CATALOG.keyword_branch("Yoneda lemma"), ("18", "keyword:yoneda"))
        self.assertEqual(CATALOG.keyword_branch("Pythagorean theorem")[0], "51")
        self.assertIsNone(CATALOG.keyword_branch("completely opaque title xyz"))


class PlanetMathTests(unittest.TestCase):
    def test_parses_statement_msc_and_ignores_related_and_remarks(self) -> None:
        article, reason = parse_tex(FERMAT, "11-00-FermatsLittleTheorem.tex", "11_Number_theory", CATALOG)
        self.assertIsNone(reason)
        assert article is not None
        self.assertEqual(article["kind"], "theorem")
        self.assertEqual(article["msc_codes"][0], "11-00")
        self.assertIn("16E30", article["msc_codes"])
        self.assertEqual(article["msc_method"], "source")
        self.assertIn("Fermat's theorem", article["synonyms"])
        self.assertIn("prime", article["statement"])
        self.assertNotIn("Remarks", article["statement"])
        self.assertNotIn("EulerFermat", article["statement"])
        self.assertEqual(article["canonical"], "FermatsLittleTheorem")

    def test_repo_branch_used_only_without_a_code(self) -> None:
        text = "\\pmtype{Lemma}\n\\pmtitle{A lemma without a code}\n\\endmetadata\n"
        article, _reason = parse_tex(text, "a.tex", "18_Category_theory_homological_algebra", CATALOG)
        assert article is not None
        self.assertEqual(article["msc_method"], "source-repo")
        self.assertEqual(article["msc_codes"], ["18-XX"])

    def test_proof_is_raw_but_not_theorem_like(self) -> None:
        text = "\\pmtype{Proof}\n\\pmtitle{A proof}\n\\endmetadata\n"
        article, _reason = parse_tex(text, "a.tex", "11_Number_theory", CATALOG)
        assert article is not None
        self.assertFalse(article["theorem_like"])


class NlabTests(unittest.TestCase):
    def test_all_pages_and_kind(self) -> None:
        pages = parse_all_pages(NLAB_LIST)
        titles = [title for title, _url in pages]
        self.assertEqual(titles, ["Yoneda lemma", "adjoint functor", "Stokes' theorem"])
        self.assertEqual(kind_from_title("Yoneda lemma"), "lemma")
        self.assertEqual(kind_from_title("definition of the Yoneda lemma"), "lemma")
        self.assertIsNone(kind_from_title("adjoint functor"))

    def test_single_cross_link_only(self) -> None:
        one = '<a href="https://en.wikipedia.org/wiki/Yoneda_lemma">x</a>'
        wiki, qid = cross_links(one)
        self.assertEqual(wiki, "Yoneda lemma")
        self.assertEqual(qid, "")
        many = one + '<a href="https://en.wikipedia.org/wiki/Category_theory">y</a>'
        wiki, _qid = cross_links(many)
        self.assertEqual(wiki, "")
        wiki, qid = cross_links('<a href="https://www.wikidata.org/wiki/Q12345">q</a>')
        self.assertEqual(qid, "Q12345")


class KerodonTests(unittest.TestCase):
    def test_identifier_without_statement(self) -> None:
        heading, envs = parse_tag_page(KERODON)
        self.assertIn("Simplicial Sets", heading)
        by_tag = {env["tag"]: env for env in envs}
        self.assertEqual(by_tag["000H"]["kind"], "definition")
        self.assertIn("1.1.0.6", by_tag["000H"]["label"])
        self.assertNotIn("topological space", by_tag["000H"]["label"])
        self.assertTrue(by_tag["000H"]["wanted"])
        self.assertFalse(by_tag["000R"]["wanted"])


class WikipediaTests(unittest.TestCase):
    def test_list_items_skip_list_of_pages_and_parentheticals(self) -> None:
        titles = parse_list_wikitext(WIKITEXT)
        self.assertEqual(
            titles,
            ["Ax–Grothendieck theorem", "Compactness theorem", "Fermat's little theorem"],
        )

    def test_kind_and_category_filter(self) -> None:
        self.assertEqual(kind_for("Compactness theorem", {"list-of-theorems"}), "theorem")
        self.assertEqual(kind_for("Zorn's lemma", {"list-of-lemmas"}), "lemma")
        self.assertEqual(
            kind_for("Some inequality", {"Category:Inequalities (mathematics)"}),
            None,
        )
        self.assertEqual(
            kind_for("Some inequality", {"Category:Theorems in analysis"}),
            "theorem",
        )

    def test_categorymembers_and_msc_claim(self) -> None:
        pages, subcats, cont = parse_categorymembers(
            {
                "query": {
                    "categorymembers": [
                        {"title": "Category:Lemmas", "ns": 14},
                        {"title": "Pythagorean theorem", "ns": 0},
                    ]
                },
                "continue": {"cmcontinue": "next"},
            }
        )
        self.assertEqual(pages, ["Pythagorean theorem"])
        self.assertEqual(subcats, ["Category:Lemmas"])
        self.assertEqual(cont, "next")
        codes = msc_codes_from_entity(
            {
                "claims": {
                    "P3285": [
                        {"mainsnak": {"datavalue": {"value": "51M04", "type": "string"}}},
                        {"mainsnak": {"datavalue": {"value": "", "type": "string"}}},
                    ]
                }
            }
        )
        self.assertEqual(codes, ["51M04"])


class MediawikiTests(unittest.TestCase):
    def test_export_xml_drops_talk_and_revision_text(self) -> None:
        pages = parse_export_xml(XML_DUMP)
        self.assertEqual([page["title"] for page in pages], ["Pythagorean theorem", "Some lemma"])
        self.assertNotIn("SECRET PROSE", json.dumps(pages))

    def test_blocked_proofwiki_and_eom_record_status_and_emit_nothing(self) -> None:
        urls = {
            "https://proofwiki.org/api.php?action=query&meta=siteinfo&siprop=general&format=json": _resp(
                "https://proofwiki.org/api.php?action=query&meta=siteinfo&siprop=general&format=json",
                403,
                "<title>Just a moment...</title>",
            ),
            "https://proofwiki.org/wiki/Main_Page": _resp("https://proofwiki.org/wiki/Main_Page", 403, "Just a moment"),
            "https://proofwiki.org/xmldumps/": _resp("https://proofwiki.org/xmldumps/", 403, "Just a moment"),
            "https://proofwiki.org/wiki/Special:Export": _resp(
                "https://proofwiki.org/wiki/Special:Export", 403, "Just a moment"
            ),
            "https://encyclopediaofmath.org/api.php?action=query&meta=siteinfo&siprop=general&format=json": _resp(
                "https://encyclopediaofmath.org/api.php?action=query&meta=siteinfo&siprop=general&format=json",
                502,
                "<title>502 Server Error</title>",
            ),
            "https://encyclopediaofmath.org/wiki/Main_Page": _resp(
                "https://encyclopediaofmath.org/wiki/Main_Page", 502, "502 Server Error"
            ),
            "https://www.encyclopediaofmath.org/wiki/Main_Page": _resp(
                "https://www.encyclopediaofmath.org/wiki/Main_Page", 502, "502 Server Error"
            ),
            "http://encyclopediaofmath.org/wiki/Main_Page": _resp(
                "http://encyclopediaofmath.org/wiki/Main_Page", 502, "502 Server Error"
            ),
            "https://encyclopediaofmath.org/index.php?title=Special:Export&action=submit": _resp(
                "https://encyclopediaofmath.org/index.php?title=Special:Export&action=submit",
                502,
                "502 Server Error",
            ),
        }
        client = FakeClient(urls)
        entries, stats = ingest_proofwiki(client)
        self.assertEqual(entries, [])
        self.assertEqual(stats["theorem_like_count"], 0)
        self.assertEqual(stats["outcome"], "blocked")
        self.assertEqual(stats["access"]["attempts"][0]["http_status"], 403)
        self.assertEqual(stats["access"]["attempts"][0]["error"], "cloudflare-challenge")
        entries, stats = ingest_eom(client)
        self.assertEqual(entries, [])
        self.assertEqual(stats["access"]["attempts"][0]["http_status"], 502)


class DedupeTests(unittest.TestCase):
    def test_qid_title_and_alias_veto(self) -> None:
        little = Entry(
            source="wikipedia",
            source_id="Fermat's little theorem",
            title="Fermat's little theorem",
            kind="theorem",
            aliases=["Fermat's theorem"],
            wikidata_qid="Q1",
            urls=["https://en.wikipedia.org/wiki/Fermat%27s_little_theorem"],
        )
        other = Entry(
            source="wikipedia",
            source_id="Fermat's theorem",
            title="Fermat's theorem",
            kind="theorem",
            wikidata_qid="Q2",
        )
        planet = Entry(
            source="planetmath",
            source_id="FermatsLittleTheorem",
            title="Fermat's little theorem",
            kind="theorem",
            msc_codes=["11-00"],
            msc_method="source",
            strong_ids=["pm:FermatsLittleTheorem"],
            record_licence="CC-BY-SA-3.0",
            body="If p is prime.",
            body_policy="licensed-excerpt",
        )
        related = Entry(
            source="planetmath",
            source_id="EulerFermatTheorem",
            title="Euler's theorem",
            kind="theorem",
            strong_ids=["pm:EulerFermatTheorem"],
        )
        records, stats = cluster_entries([little, other, planet, related], CATALOG)
        self.assertEqual(stats["deduplicated_total"], 3)
        self.assertGreaterEqual(stats["alias_qid_vetoes"], 1)
        merged = next(record for record in records if record["wikidata_qid"] == "Q1")
        self.assertEqual(merged["origin_sources"], ["planetmath", "wikipedia"])
        self.assertEqual(merged["msc_branch"], "11")
        self.assertEqual(merged["msc_method"], "source")
        self.assertIn("If p is prime.", merged["body"])
        titles = {record["title"] for record in records}
        self.assertIn("Euler's theorem", titles)
        self.assertIn("Fermat's theorem", titles)

    def test_alias_merges_when_qids_do_not_conflict(self) -> None:
        left = Entry(
            source="nlab",
            source_id="Yoneda lemma",
            title="Yoneda lemma",
            kind="lemma",
            extra_titles=["Yoneda's lemma"],
        )
        right = Entry(
            source="wikipedia",
            source_id="Yoneda's lemma",
            title="Yoneda's lemma",
            kind="lemma",
            wikidata_qid="Q9",
        )
        records, stats = cluster_entries([left, right], CATALOG)
        self.assertEqual(stats["deduplicated_total"], 1)
        self.assertEqual(records[0]["id"], "wd:Q9")
        self.assertEqual(records[0]["msc_method"].split(":")[0], "keyword")

    def test_same_title_qid_conflict_is_flagged(self) -> None:
        a = Entry(source="nlab", source_id="a", title="Mystery theorem", kind="theorem", wikidata_qid="Q1")
        b = Entry(source="wikipedia", source_id="b", title="Mystery theorem", kind="theorem", wikidata_qid="Q2")
        records, _stats = cluster_entries([a, b], CATALOG)
        self.assertEqual(len(records), 1)
        self.assertTrue(records[0]["qid_conflict"])
        self.assertEqual(records[0]["wikidata_qid"], "")
        self.assertTrue(records[0]["id"].startswith("title:"))


class ReadmeTests(unittest.TestCase):
    def test_counts_block_matches_manifest(self) -> None:
        pack = ROOT / "tools" / "packs" / "math-reference-canon"
        manifest = json.loads((pack / "canon-manifest.json").read_text(encoding="utf-8"))
        readme = (pack / "README.md").read_text(encoding="utf-8")
        self.assertIn(f"Deduplicated canonical records: **{manifest['deduplicated_total']}**.", readme)
        self.assertIn(
            f"Canonical records with two or more sources: **{manifest['multi_source_records']}**.",
            readme,
        )
        for name, stats in manifest["sources"].items():
            self.assertIn(f"| {name} | {stats['raw_count']} | {stats['theorem_like_count']} |", readme)


class ShardTests(unittest.TestCase):
    def test_one_file_per_branch_and_recipe(self) -> None:
        records, _stats = cluster_entries(
            [
                Entry(
                    source="planetmath",
                    source_id="a",
                    title="Prime number theorem",
                    kind="theorem",
                    msc_codes=["11A41"],
                    msc_method="source",
                    record_licence="CC-BY-SA-3.0",
                ),
                Entry(
                    source="wikipedia",
                    source_id="b",
                    title="Yoneda lemma",
                    kind="lemma",
                    record_licence="CC-BY-SA-4.0",
                ),
                Entry(
                    source="kerodon",
                    source_id="000H",
                    title="Definition 1.1.0.6",
                    kind="definition",
                    msc_codes=["18-XX"],
                    msc_method="work-domain",
                    record_licence="kerodon-all-rights-reserved",
                    strong_ids=["kerodon:000H"],
                ),
            ],
            CATALOG,
        )
        self.assertEqual({record["msc_branch"] for record in records}, {"11", "18"})
        grouped = group_by_branch(records)
        self.assertEqual(set(grouped), {"msc-11", "msc-18"})
        import tempfile

        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            counts = write_shards(records, root / "generated" / "shards")
            self.assertEqual(counts["msc-11"], 1)
            write_recipe(root / "recipe.toml", counts, records)
            recipe = (root / "recipe.toml").read_text(encoding="utf-8")
            self.assertIn('path = "generated/shards/msc-11"', recipe)
            self.assertIn('path = "generated/shards/msc-18"', recipe)
            self.assertNotIn("\n/", recipe)  # no absolute paths
            import tomllib

            parsed = tomllib.loads(recipe)
            self.assertEqual(parsed["recipe"]["name"], "math-reference-canon")
            slugs = [source["slug"] for source in parsed["sources"]]
            self.assertEqual(slugs, ["msc-11", "msc-18"])
        # Two files beat a single-file cap of 2 when k is 4.
        self.assertEqual(per_file_cap_ceiling(1, 10), 2)
        self.assertEqual(per_file_cap_ceiling(len(grouped), 10), 4)

    def test_a_large_branch_is_spread_across_files(self) -> None:
        entries = [
            Entry(
                source="planetmath",
                source_id=f"t{i}",
                title=f"Sample theorem number {i} alpha",
                kind="theorem",
                msc_codes=["11-XX"],
                msc_method="source",
                record_licence="CC-BY-SA-3.0",
            )
            for i in range(250)
        ]
        records, stats = cluster_entries(entries, CATALOG)
        self.assertEqual(stats["deduplicated_total"], 250)
        assigned = assign_index_files(records)
        self.assertGreaterEqual(len(assigned), 2)
        self.assertTrue(all(slug.startswith("msc-11-p") for slug in assigned))
        self.assertEqual(sum(len(rows) for rows in assigned.values()), 250)
        self.assertGreater(per_file_cap_ceiling(len(assigned), 10), 2)

    def test_manifest_rejects_a_blocked_source_with_invented_rows(self) -> None:
        bad = {
            "deduplicated_total": 1,
            "by_msc_branch": {"11": 1},
            "sources": {
                "proofwiki": {
                    "outcome": "blocked",
                    "raw_count": 0,
                    "theorem_like_count": 1,
                    "access": {"attempts": [{"http_status": 403}]},
                }
            },
        }
        self.assertTrue(manifest_errors(bad))


if __name__ == "__main__":
    unittest.main()
