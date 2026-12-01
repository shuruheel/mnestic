"""Persisted BM25 totals from Python: on by default, seeding, unchanged ranking.

Without persisted totals, a full-text search that starts while a write to the
same index is in progress recomputes the corpus totals by scanning every posting.
`enable_persisted_fts_stats()` and `seed_fts_stats()` let Python callers avoid
that, as Rust callers already could.
"""
# SPDX-License-Identifier: MPL-2.0

import os
import tempfile
import unittest

from mnestic import CozoDbPy

SEARCH = "?[id,score] := ~doc:idx{id | query:'alpha OR beta',k:20,bind_score:score} :order id"
ROWS = [
    ["a", "alpha alpha beta pad"],
    ["b", "alpha pad pad pad pad pad"],
    ["c", "beta beta beta"],
    ["d", "pad pad"],
]
MORE = [["e", "alpha beta beta pad pad"], ["f", "alpha"]]


def build(db):
    def run(script, params=None):
        return db.run_script(script, params or {}, False)["rows"]

    run(":create doc {id:String => body:String}")
    run("::fts create doc:idx {extractor:body,tokenizer:Simple,filters:[Lowercase]}")
    run("?[id,body] <- $rows :put doc {id=>body}", {"rows": ROWS})
    return run


class FtsPersistedStats(unittest.TestCase):
    def test_rocksdb_default_seeds_and_keeps_ranking(self):
        if "rocksdb" not in os.environ.get("MNESTIC_TEST_BACKENDS", "mem,sqlite,rocksdb").split(","):
            self.skipTest("rocksdb not in MNESTIC_TEST_BACKENDS")
        with tempfile.TemporaryDirectory() as directory:
            plain = CozoDbPy("rocksdb", directory + "/plain", '{"persisted_fts_stats": false}')
            persisted = CozoDbPy("rocksdb", directory + "/persisted", "{}")
            try:
                # The open already enabled them; this reports its outcome.
                self.assertEqual(persisted.enable_persisted_fts_stats(), "reset")
                run_plain = build(plain)
                run_persisted = build(persisted)
                # Scores depend on corpus totals, so equal scores mean equal totals.
                self.assertEqual(run_persisted(SEARCH), run_plain(SEARCH))
                # That first search seeded the index, so a seed finds nothing to do.
                self.assertEqual(persisted.seed_fts_stats(), 0)
                # Totals stay exact across later writes and deletes.
                for run in (run_plain, run_persisted):
                    run("?[id,body] <- $rows :put doc {id=>body}", {"rows": MORE})
                    run("?[id] <- [['d']] :rm doc {id}")
                self.assertEqual(run_persisted(SEARCH), run_plain(SEARCH))
            finally:
                plain.close()
                persisted.close()

    def test_other_backends_report_unsupported(self):
        for backend in os.environ.get("MNESTIC_TEST_BACKENDS", "mem,sqlite,rocksdb").split(","):
            if backend == "rocksdb":
                continue
            with self.subTest(backend=backend), tempfile.TemporaryDirectory() as directory:
                db = CozoDbPy(backend, directory + "/db", "{}")
                try:
                    self.assertEqual(db.enable_persisted_fts_stats(), "unsupported")
                    build(db)
                    self.assertEqual(db.seed_fts_stats(), 0)
                finally:
                    db.close()


if __name__ == "__main__":
    unittest.main()
