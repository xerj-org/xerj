"""No network. Fixtures are original sentences and tiny HTML, not copied articles."""

from __future__ import annotations

import json
import sys
import tempfile
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))

from mathlit.dateset import assemble
from mathlit.harvest import (
    decide_eom,
    parse_arxiv_atom,
    parse_category_taxonomy,
    wikipedia_snippets_allowed,
)
from mathlit.labels import match_code, parse_fem_readme
from mathlit.pack import shard_records, write_recipe
from mathlit.proofwiki import classify_path, licence_ok, statement_from_html
from mathlit.records import arxiv_record, openalex_record
from mathlit.years import extract_years, parse_wikidata_time

BRANCHES = parse_fem_readme(
    """
- 05_Combinatorics
- 11_Number_theory
- 14_Algebraic_geometry
- 20_Group_theory_and_generalizations
- 53_Differential_geometry
"""
)

CC_FOOTER = (
    '<div class="zim-footer">Text is available under '
    '<a href="https://creativecommons.org/licenses/by-sa/3.0/">CC</a>.</div>'
)


def _page(body: str) -> str:
    return (
        "<html><body><div class=\"mw-parser-output\">"
        + body
        + "</div>"
        + CC_FOOTER
        + "</body></html>"
    )


class YearTests(unittest.TestCase):
    def test_proved_in(self):
        rows = extract_years("Fermat's Last Theorem was proved in 1995 by Andrew Wiles.")
        self.assertEqual([(row["year"], row["role"]) for row in rows], [(1995, "proof")])
        self.assertIn("proved in 1995", rows[0]["snippet"])

    def test_birth_year_is_not_a_theorem_date(self):
        self.assertEqual(extract_years("Andrew Wiles was born in 1953."), [])

    def test_citation_year_is_not_a_theorem_date(self):
        self.assertEqual(extract_years("See Smith (1995) for a survey."), [])

    def test_lifespan_parentheses_are_not_a_year(self):
        self.assertEqual(
            extract_years("It is named after Pythagoras (c. 570 – c. 495 BC)."),
            [],
        )

    def test_verb_by_name(self):
        rows = extract_years("It was conjectured by Bernhard Riemann in 1859.")
        self.assertEqual(rows[0]["year"], 1859)
        self.assertEqual(rows[0]["role"], "conjecture")

    def test_full_date(self):
        rows = extract_years("The proof was published on 23 June 1993.")
        self.assertEqual(rows[0]["date"], "1993-06-23")
        self.assertEqual(rows[0]["precision"], "day")
        self.assertEqual(rows[0]["role"], "publication")

    def test_bce(self):
        rows = extract_years("The result was stated in 570 BC.")
        self.assertEqual(rows[0]["year"], -570)
        self.assertEqual(rows[0]["era"], "BCE")

    def test_in_year_name_verb(self):
        rows = extract_years("In 1995, Andrew Wiles proved the theorem.")
        self.assertEqual(rows[0]["year"], 1995)
        self.assertEqual(rows[0]["role"], "proof")

    def test_decade_word_is_not_a_year(self):
        self.assertEqual(extract_years("It was studied in the 1990s."), [])

    def test_birth_year_before_a_real_discovery_is_not_kept(self):
        text = (
            "It is named after Lajos Pósa, a protégé of Paul Erdős born in 1947, "
            "who discovered this theorem in 1962."
        )
        rows = extract_years(text)
        self.assertEqual([(row["year"], row["role"]) for row in rows], [(1962, "discovery")])


class WikidataTimeTests(unittest.TestCase):
    def test_year_precision_does_not_invent_a_month(self):
        parsed = parse_wikidata_time(
            {
                "time": "+1638-00-00T00:00:00Z",
                "precision": 9,
                "calendarmodel": "http://www.wikidata.org/entity/Q1985727",
            }
        )
        self.assertEqual(parsed["year"], 1638)
        self.assertEqual(parsed["precision"], "year")
        self.assertIsNone(parsed["date"])
        self.assertNotIn("month", parsed)

    def test_century_is_not_reported_as_a_year(self):
        parsed = parse_wikidata_time({"time": "+1600-00-00T00:00:00Z", "precision": 7})
        self.assertEqual(parsed["precision"], "century")
        self.assertIsNone(parsed["year"])

    def test_day_precision_with_zero_day_does_not_invent_a_day(self):
        parsed = parse_wikidata_time({"time": "+1995-06-00T00:00:00Z", "precision": 11})
        self.assertEqual(parsed["year"], 1995)
        self.assertEqual(parsed["precision"], "month")
        self.assertIsNone(parsed["date"])

    def test_negative_year(self):
        parsed = parse_wikidata_time({"time": "-0570-00-00T00:00:00Z", "precision": 9})
        self.assertEqual(parsed["year"], -570)


class LabelTests(unittest.TestCase):
    def test_readme_rows(self):
        self.assertEqual(BRANCHES[1]["code"], "11")
        self.assertEqual(BRANCHES[1]["label"], "Number theory")

    def test_markdown_escaped_underscores(self):
        rows = parse_fem_readme("- 11\\_Number\\_theory\n- 20\\_Group\\_theory\\_and\\_generalizations\n")
        self.assertEqual(rows[0]["label"], "Number theory")
        self.assertEqual(match_code("Group Theory", rows), "20")

    def test_exact_and_contained(self):
        self.assertEqual(match_code("Number Theory", BRANCHES), "11")
        self.assertEqual(match_code("Group Theory", BRANCHES), "20")

    def test_broad_name_is_not_forced_into_one_code(self):
        self.assertIsNone(match_code("Algebra and Number Theory", BRANCHES))

    def test_short_token_does_not_match(self):
        self.assertIsNone(match_code("theory", BRANCHES))


class ProofWikiTests(unittest.TestCase):
    def test_statement_requires_the_footer_licence(self):
        html = _page("<h2>Theorem</h2><p>Let n be even. Then 2 divides n.</p><h2>Proof</h2><p>Secret proof.</p>")
        text, _truncated = statement_from_html(html)
        self.assertIn("2 divides n", text)
        self.assertNotIn("Secret proof", text)
        self.assertEqual(statement_from_html("<p>Let n be even.</p>"), ("", False))
        self.assertFalse(licence_ok("<p>no footer</p>"))

    def test_classify_skips_proof_subpages_and_namespaces(self):
        self.assertEqual(classify_path("Fermat's_Little_Theorem"), "theorem")
        self.assertIsNone(classify_path("Fermat's_Little_Theorem/Proof_1"))
        self.assertIsNone(classify_path("Talk:Fermat's_Little_Theorem"))
        self.assertEqual(classify_path("Euclid:Proposition/I/1"), "proposition")
        self.assertEqual(classify_path("ABC_Conjecture"), "conjecture")


class RecordTests(unittest.TestCase):
    def test_openalex_drops_the_abstract(self):
        record = openalex_record(
            {
                "id": "https://openalex.org/W1",
                "display_name": "A theorem on even integers",
                "publication_year": 1995,
                "doi": "https://doi.org/10.1000/XYZ",
                "ids": {"arxiv": "https://arxiv.org/abs/1202.6025v2"},
                "type": "article",
                "cited_by_count": 3,
                "abstract": "SECRET ABSTRACT TEXT",
                "abstract_inverted_index": {"secret": [0]},
                "primary_topic": {
                    "display_name": "Number theory",
                    "subfield": {"display_name": "Algebra and Number Theory"},
                    "field": {"display_name": "Mathematics"},
                },
                "concepts": [
                    {"display_name": "Number theory", "wikidata": "https://www.wikidata.org/wiki/Q1"}
                ],
            },
            BRANCHES,
            api_root="https://api.openalex.org/",
        )
        self.assertNotIn("SECRET", record["body"])
        self.assertEqual(record["publication_year"], 1995)
        self.assertEqual(record["doi"], "doi:10.1000/xyz")
        self.assertEqual(record["arxiv_id"], "arxiv:1202.6025")
        self.assertEqual(record["msc"], "11")
        self.assertEqual(record["record_licence"], "CC0-1.0")
        self.assertNotIn("abstract", record)

    def test_arxiv_uses_published_not_updated_and_drops_summary(self):
        record = arxiv_record(
            {
                "title": "A note on the theorem",
                "arxiv_id": "http://arxiv.org/abs/1202.6025v2",
                "published": "2012-02-27T00:00:00Z",
                "published_year": 2012,
                "updated": "2020-01-01T00:00:00Z",
                "primary_category": "math.NT",
                "primary_category_name": "Number Theory",
                "categories": ["math.NT"],
                "summary": "SECRET ABSTRACT",
                "doi": "",
            },
            BRANCHES,
            "https://info.arxiv.org/help/oa/metadataPolicy.html",
        )
        self.assertEqual(record["publication_year"], 2012)
        self.assertNotIn("2020", record["body"])
        self.assertNotIn("SECRET", record["body"])
        self.assertEqual(record["id"], "arxiv:1202.6025")
        self.assertEqual(record["msc"], "11")


class AtomTests(unittest.TestCase):
    def test_parse_atom_year_comes_from_published(self):
        xml = """<?xml version='1.0' encoding='UTF-8'?>
        <feed xmlns="http://www.w3.org/2005/Atom" xmlns:arxiv="http://arxiv.org/schemas/atom" xmlns:opensearch="http://a9.com/-/spec/opensearch/1.1/">
          <opensearch:totalResults>1</opensearch:totalResults>
          <entry>
            <id>http://arxiv.org/abs/1202.6025v2</id>
            <title>A theorem</title>
            <published>2012-02-27T00:00:00Z</published>
            <updated>2020-05-01T00:00:00Z</updated>
            <arxiv:primary_category term="math.NT"/>
            <category term="math.NT"/>
          </entry>
        </feed>"""
        total, entries = parse_arxiv_atom(xml)
        self.assertEqual(total, 1)
        self.assertEqual(entries[0]["published_year"], 2012)
        self.assertEqual(entries[0]["primary_category"], "math.NT")

    def test_taxonomy_names(self):
        html = "<h4>math.NT <span>(Number Theory)</span></h4><h4>math.CO <span>(Combinatorics)</span></h4>"
        rows = parse_category_taxonomy(html)
        self.assertEqual(rows[0]["name"], "Number Theory")
        self.assertEqual(rows[1]["code"], "math.CO")


class WikipediaRightsTests(unittest.TestCase):
    def test_share_alike_spelling(self):
        self.assertTrue(
            wikipedia_snippets_allowed(
                "Creative Commons Attribution-Share Alike 4.0",
                "https://creativecommons.org/licenses/by-sa/4.0/deed.en",
            )
        )
        self.assertFalse(wikipedia_snippets_allowed("All rights reserved", "https://example.com"))


class EomTests(unittest.TestCase):
    def test_mixed_copyright_dump_is_not_ingested(self):
        decision = decide_eom(
            {
                "api_status": 502,
                "main_status": 502,
                "kiwix_zim": [],
                "ia_subject": "wiki; unknowncopyright",
                "ia_identifier": "wiki-encyclopediaofmath.org-20240113",
                "springer_notice": "original articles remain copyrighted",
            }
        )
        self.assertEqual(decision["ingested_records"], 0)
        self.assertFalse(decision["article_text_stored"])
        self.assertTrue(any("502" in reason for reason in decision["reasons"]))
        self.assertTrue(any("unknowncopyright" in reason for reason in decision["reasons"]))


class DateSetTests(unittest.TestCase):
    def test_wikidata_year_and_wikipedia_sentence_stay_separate(self):
        assembled = assemble(
            [
                {
                    "qid": "Q1",
                    "title": "Example theorem",
                    "sitelink": "Example theorem",
                    "kind": "theorem",
                    "msc_codes": ["11A05"],
                    "dates": [
                        {
                            "year": 1638,
                            "precision": "year",
                            "role": "discovery",
                            "property": "P575",
                            "time_value": "+1638-00-00T00:00:00Z",
                        }
                    ],
                }
            ],
            {
                "Example theorem": {
                    "title": "Example theorem",
                    "qid": "Q1",
                    "extract": "The example theorem was proved in 1995.",
                }
            },
            [],
            wiki_snippets=True,
        )
        self.assertEqual(len(assembled["records"]), 1)
        roles = {(row["source"], row["year"], row["role"]) for row in assembled["records"][0]["dates"]}
        self.assertIn(("wikidata", 1638, "discovery"), roles)
        self.assertIn(("wikipedia", 1995, "proof"), roles)

    def test_discovery_of_a_different_object_is_not_kept(self):
        assembled = assemble(
            [],
            {
                "Andrica's conjecture": {
                    "title": "Andrica's conjecture",
                    "qid": "Q9",
                    "extract": "A prime gap of consecutive composite numbers was discovered in 1992 by Baugh.",
                }
            },
            [],
            wiki_snippets=True,
        )
        self.assertEqual(assembled["records"], [])

    def test_snippets_off_when_rights_were_not_confirmed(self):
        assembled = assemble(
            [],
            {"Example theorem": {"title": "Example theorem", "qid": "", "extract": "It was proved in 1995."}},
            [],
            wiki_snippets=False,
        )
        self.assertEqual(assembled["records"], [])


class PackTests(unittest.TestCase):
    def test_hash_split_keeps_each_file_at_the_cap(self):
        records = []
        for index in range(200):
            records.append(
                {
                    "id": f"id-{index}",
                    "title": f"T{index}",
                    "msc": "11",
                    "record_licence": "CC0-1.0",
                }
            )
        shards = shard_records(records, per_file=80)
        self.assertTrue(shards)
        self.assertTrue(all(len(rows) <= 80 for rows in shards.values()))
        self.assertEqual(sum(len(rows) for rows in shards.values()), 200)
        self.assertGreater(len(shards), 1)
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp)
            # write_recipe needs the shard records to carry record_licence.
            text = write_recipe(path, shards)
            recipe = json.loads(json.dumps(text))  # touch the string
            self.assertIn('name = "math-literature-expansion"', recipe)
            self.assertEqual(text.count("[[sources]]"), len(shards))
            self.assertIn('glob = "records.jsonl"', text)


if __name__ == "__main__":
    unittest.main()
