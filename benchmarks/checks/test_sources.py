# SPDX-License-Identifier: Apache-2.0
# SPDX-FileCopyrightText: 2026 RustEDA contributors
"""Negative controls for the source register. No simulation or file resolution."""
from pathlib import Path
import unittest

from check_sources import LOOP, MISSING, directives, metadata, trace


class Sources(unittest.TestCase):
    deck = Path("accuracy/example.sp")
    lib = deck.with_name("models.lib")

    def test_metadata_must_be_unique_and_match_file(self):
        data = b"* bench.id: example\n* bench.group: accuracy\n"
        self.assertIsNone(metadata(self.deck, data))
        for bad in (data * 2, data.replace(b"accuracy", b"capability"), b"", data.upper()):
            with self.assertRaises(ValueError):
                metadata(self.deck, bad)

    def test_only_single_sibling_references(self):
        self.assertEqual(directives(self.deck, b'.inc "models.lib"')[0], (self.lib, None))
        for bad in (b".include ../x.lib", b'.inc "/x.lib"', b".lib . TT",
                    b".inc C:\\x.lib", b".include $external", b".inc x.lib\n.inc y.lib"):
            with self.subTest(bad=bad), self.assertRaises(ValueError):
                directives(self.deck, bad)

    def test_section_must_exist_and_close(self):
        graph = {self.deck: directives(self.deck, b".lib models.lib FF"),
                 self.lib: directives(self.lib, b".lib TT\n.endl TT")}
        with self.assertRaises(ValueError):
            trace(self.deck, None, graph)
        for bad in (b".lib TT", b".lib TT\n.endl FF", b".lib TT\n.endl TT\n.lib TT\n.endl TT"):
            with self.assertRaises(ValueError):
                directives(self.lib, bad)

    def test_missing_requires_specific_deck_path_and_expectation(self):
        for case, name in MISSING.items():
            deck = Path(case + ".sp")
            graph = {deck: ((Path(name), None), set())}
            self.assertEqual(trace(deck, b"loud_error", graph)[0], [name])
            with self.assertRaises(ValueError):
                trace(deck, None, graph)
            graph[deck] = ((self.lib, None), set())
            with self.assertRaises(ValueError):
                trace(deck, b"loud_error", graph)

    def test_reject_substitute_or_unexpected_cycle(self):
        deck, a, b = Path("rob_hs_include_loop.sp"), Path(LOOP[0]), Path(LOOP[1])
        graph = {p: ((q, None), set()) for p, q in [(deck, a), (a, b), (b, a), (self.deck, a)]}
        self.assertEqual(trace(deck, b"loud_error", graph)[0], list(LOOP))
        with self.assertRaises(ValueError):
            trace(self.deck, b"loud_error", graph)
        graph[a] = ((a, None), set())
        with self.assertRaises(ValueError):
            trace(deck, b"loud_error", graph)


if __name__ == "__main__":
    unittest.main()
