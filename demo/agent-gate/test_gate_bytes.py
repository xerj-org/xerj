import io
import tempfile
import unittest
from unittest.mock import patch

import gate
import gate_retrieval


class GateBytesTests(unittest.TestCase):
    def test_baseline_counts_stdout_bytes_and_returns_text(self):
        for module in (gate, gate_retrieval):
            with self.subTest(module=module.__name__), tempfile.TemporaryDirectory() as corpus:
                ledger = module.Ledger()
                with patch.multiple(module, CORPUS=corpus, LEDGER=ledger, _CTX={"task": "q"}):
                    self.assertEqual(module.sh("printf '界\\n'"), "界\n")
                self.assertEqual(ledger.bytes_for("baseline", "q"), 4)

    def test_xerj_counts_response_bytes_and_returns_json(self):
        raw = '{"answer":"界"}'.encode("utf-8")
        for module in (gate, gate_retrieval):
            with self.subTest(module=module.__name__):
                ledger = module.Ledger()
                with patch.multiple(module, LEDGER=ledger, _CTX={"task": "q"}):
                    with patch("urllib.request.urlopen", return_value=io.BytesIO(raw)):
                        self.assertEqual(module.es("/_search", {}), {"answer": "界"})
                self.assertEqual(ledger.bytes_for("xerj", "q"), len(raw))


if __name__ == "__main__":
    unittest.main()
