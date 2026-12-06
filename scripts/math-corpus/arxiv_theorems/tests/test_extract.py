"""Parsers for LaTeX environments and ar5iv HTML."""

from __future__ import annotations

import sys
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[2]))

from arxiv_theorems.extract import extract_ar5iv_html, extract_latex_environments  # noqa: E402

FIXTURE = r"""
\documentclass{article}
\newtheorem{thm}{Theorem}
\newtheorem{lem}[thm]{Lemma}
\subjclass[2020]{14J32, 14D20}
\begin{document}
% \begin{theorem} this comment is not a theorem
\begin{thm}[Main Theorem]\label{t:main}
Let $X$ be a scheme. 100\% of the fibres are smooth.
\end{thm}
\begin{lem}
Suppose $n \ge 1$.
\end{lem}
\begin{definition}[Ring]
A ring is a set with addition.
\end{definition}
\begin{conjecture}
The rank is finite.
\end{conjecture}
\begin{remark}
Not extracted.
\end{remark}
\end{document}
"""

HTML = """
<div id="S1.Thmtheorem1" class="ltx_theorem ltx_theorem_theorem">
<h6 class="ltx_title ltx_title_theorem"><span class="ltx_tag ltx_tag_theorem">Theorem 1.1</span>.</h6>
<div class="ltx_para"><p class="ltx_p">Let <math class="ltx_Math"><semantics>
<mi>n</mi><annotation encoding="application/x-tex">n</annotation></semantics></math> be a positive integer.</p></div>
</div>
<div id="S1.Def1" class="ltx_theorem ltx_theorem_definition">
<h6 class="ltx_title"><span class="ltx_tag">Definition 2</span> (Ring).</h6>
<div class="ltx_para"><p>A ring is a set.</p></div>
</div>
<div class="ltx_theorem ltx_theorem_remark"><div class="ltx_para"><p>Skip this remark entirely.</p></div></div>
"""


class ExtractTests(unittest.TestCase):
    def test_latex_environments_aliases_comments_and_msc(self):
        found = extract_latex_environments(FIXTURE)
        kinds = [item["env_type"] for item in found]
        self.assertEqual(kinds, ["theorem", "lemma", "definition", "conjecture"])
        self.assertEqual(found[0]["name"], "Main Theorem")
        self.assertEqual(found[0]["label"], "t:main")
        self.assertNotIn("comment is not", found[0]["statement_text"])
        self.assertIn("100\\%", found[0]["statement_text"])
        self.assertEqual(found[0]["msc_codes"], ["14J32", "14D20"])
        self.assertTrue(all("Not extracted" not in item["statement_text"] for item in found))

    def test_ar5iv_html_uses_tex_annotation(self):
        found = extract_ar5iv_html(HTML)
        self.assertEqual([item["env_type"] for item in found], ["theorem", "definition"])
        self.assertIn("$n$", found[0]["statement_text"])
        self.assertIn("positive integer", found[0]["statement_text"])
        self.assertNotIn("Theorem 1.1", found[0]["statement_text"])
        self.assertEqual(found[1]["name"], "Ring")
        self.assertEqual(found[0]["html_id"], "S1.Thmtheorem1")

    def test_real_ar5iv_sample_when_present(self):
        path = Path("/tmp/arxiv-theorems/samples/ar5iv-2109.06451.html")
        if not path.exists():
            self.skipTest("local ar5iv sample was not downloaded")
        found = extract_ar5iv_html(path.read_text(encoding="utf-8", errors="replace"))
        theorems = [item for item in found if item["env_type"] == "theorem"]
        self.assertGreaterEqual(len(theorems), 1)
        self.assertTrue(any("scheme" in item["statement_text"].lower() for item in theorems))


if __name__ == "__main__":
    unittest.main()
