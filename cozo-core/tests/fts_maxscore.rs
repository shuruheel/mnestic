// SPDX-License-Identifier: MPL-2.0
//! MaxScore pruning on the top-k path (read-path plan B3 prototype) must
//! return exactly what the plain top-k merge and the exhaustive ranking
//! return, including right after writes that change a term's statistics and
//! inside the writing transaction itself.

use std::collections::BTreeMap;

use cozo::{
    DataValue, DbInstance, ScriptMutability, FTS_DISABLE_MAXSCORE, FTS_FORCE_EXHAUSTIVE,
    FTS_MAXSCORE_PROBES, FTS_MAXSCORE_SEARCHES, FTS_MAXSCORE_SHORT_LIST,
};

const VOCAB: usize = 60;

struct Lcg(u64);
impl Lcg {
    fn next(&mut self) -> u64 {
        self.0 = self
            .0
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        self.0 >> 33
    }
    fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }
    /// Zipf-like over the vocabulary: low indices are stop-word-like.
    fn word(&mut self) -> usize {
        let r = self.below(VOCAB * (VOCAB + 1) / 2);
        let (mut acc, mut w) = (0, 0);
        while w < VOCAB {
            acc += VOCAB - w;
            if r < acc {
                return w;
            }
            w += 1;
        }
        VOCAB - 1
    }
}

fn w(i: usize) -> String {
    format!("term{i}")
}

fn engines() -> Vec<(&'static str, DbInstance, tempfile::TempDir)> {
    let mut out = Vec::new();
    let dir = tempfile::tempdir().unwrap();
    out.push(("mem", DbInstance::new("mem", "", "").unwrap(), dir));
    #[cfg(feature = "storage-rocksdb")]
    {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("db");
        out.push((
            "rocksdb",
            DbInstance::new("rocksdb", path.to_str().unwrap(), "").unwrap(),
            dir,
        ));
    }
    out
}

fn run(db: &DbInstance, script: &str, params: BTreeMap<String, DataValue>) -> Vec<Vec<DataValue>> {
    db.run_script(script, params, ScriptMutability::Mutable)
        .unwrap_or_else(|e| panic!("{script}: {e:?}"))
        .rows
}

fn body(rng: &mut Lcg) -> String {
    let len = 3 + rng.below(30);
    (0..len)
        .map(|_| w(rng.word()))
        .collect::<Vec<_>>()
        .join(" ")
}

fn put_docs(db: &DbInstance, rng: &mut Lcg, ids: std::ops::Range<usize>) {
    let rows: Vec<DataValue> = ids
        .map(|i| {
            DataValue::List(vec![
                DataValue::from(format!("d{i:05}")),
                DataValue::from(body(rng)),
            ])
        })
        .collect();
    run(
        db,
        "?[id, body] <- $rows :put doc {id => body}",
        BTreeMap::from([("rows".to_string(), DataValue::List(rows))]),
    );
}

/// `mode`: 0 MaxScore (default), 1 top-k merge without MaxScore, 2 exhaustive.
fn search(db: &DbInstance, script: &str, q: &str, mode: u8) -> Vec<Vec<DataValue>> {
    FTS_DISABLE_MAXSCORE.with(|f| f.set(mode == 1));
    FTS_FORCE_EXHAUSTIVE.with(|f| f.set(mode == 2));
    let rows = run(
        db,
        script,
        BTreeMap::from([("q".to_string(), DataValue::from(q))]),
    );
    FTS_DISABLE_MAXSCORE.with(|f| f.set(false));
    FTS_FORCE_EXHAUSTIVE.with(|f| f.set(false));
    rows
}

/// Sentence-shaped queries: several stop-word-like terms and a few rare ones.
fn queries(rng: &mut Lcg) -> Vec<String> {
    let mut out = vec!["term0 OR term1 OR term2 OR term3 OR term50 OR term55".to_string()];
    for _ in 0..30 {
        let mut ts: Vec<String> = (0..4).map(|_| w(rng.below(6))).collect();
        ts.extend((0..2 + rng.below(2)).map(|_| w(30 + rng.below(VOCAB - 30))));
        out.push(ts.join(" OR "));
    }
    out
}

fn check_all(engine: &str, db: &DbInstance, qs: &[String], label: &str) -> u64 {
    let mut maxscore_runs = 0;
    // A small corpus: lower the short-list cut so common terms are probed
    // and merged, as at scale. Also run the default once per query.
    for (qi, q) in qs.iter().enumerate() {
        FTS_MAXSCORE_SHORT_LIST.with(|c| c.set(if qi % 4 == 3 { 2048 } else { 300 }));
        for k in [1usize, 5, 20, 100] {
            for opts in ["", ", k1: 0.4, b: 0.2", ", b: 0.0", ", k1: 2.0, b: 1.0"] {
                let script = format!(
                    "?[id, score] := ~doc:fts{{id | query: $q, k: {k}, bind_score: score{opts}}}"
                );
                let before = FTS_MAXSCORE_SEARCHES.with(|c| c.get());
                let fast = search(db, &script, q, 0);
                maxscore_runs += FTS_MAXSCORE_SEARCHES.with(|c| c.get()) - before;
                let merge = search(db, &script, q, 1);
                let full = search(db, &script, q, 2);
                assert_eq!(
                    fast, merge,
                    "{engine} {label}: {script} q = {q:?} (vs merge)"
                );
                assert_eq!(
                    fast, full,
                    "{engine} {label}: {script} q = {q:?} (vs exhaustive)"
                );
            }
        }
    }
    FTS_MAXSCORE_SHORT_LIST.with(|c| c.set(2048));
    maxscore_runs
}

#[test]
fn maxscore_matches_merge_and_exhaustive_through_writes() {
    for (engine, db, _dir) in engines() {
        run(
            &db,
            ":create doc {id: String => body: String}",
            BTreeMap::new(),
        );
        run(
            &db,
            "::fts create doc:fts {extractor: body, tokenizer: Simple, filters: [Lowercase]}",
            BTreeMap::new(),
        );
        let mut rng = Lcg(11);
        put_docs(&db, &mut rng, 0..3000);
        let qs = queries(&mut Lcg(5));

        let probes_before = FTS_MAXSCORE_PROBES.with(|c| c.get());
        let runs = check_all(engine, &db, &qs, "initial");
        assert_eq!(
            runs,
            (qs.len() * 4 * 4) as u64,
            "{engine}: every query should use MaxScore"
        );
        assert!(
            FTS_MAXSCORE_PROBES.with(|c| c.get()) > probes_before,
            "{engine}: MaxScore never pruned a list"
        );

        // Writes after the term statistics are cached: a rare term becomes
        // common, documents are removed and rewritten.
        let rows: Vec<DataValue> = (0..400)
            .map(|i| {
                DataValue::List(vec![
                    DataValue::from(format!("n{i:04}")),
                    DataValue::from(format!("term55 term55 term55 {}", w(i % 6))),
                ])
            })
            .collect();
        run(
            &db,
            "?[id, body] <- $rows :put doc {id => body}",
            BTreeMap::from([("rows".to_string(), DataValue::List(rows))]),
        );
        run(
            &db,
            "?[id] <- [['d00003'], ['d00100'], ['d02500']] :rm doc {id}",
            BTreeMap::new(),
        );
        put_docs(&db, &mut rng, 1000..1300);
        check_all(engine, &db, &qs, "after writes");

        // Read-your-writes inside the writing transaction: a new term with a
        // high frequency must rank first in the same script that wrote it.
        let chained = "{?[id, body] <- [['zz', 'fresh fresh fresh fresh term0']] :put doc {id => body}} \
                       {?[id, score] := ~doc:fts{id | query: 'fresh OR term0 OR term1 OR term2', k: 3, bind_score: score}}";
        let in_tx = run(&db, chained, BTreeMap::new());
        let best = in_tx
            .iter()
            .max_by(|a, b| {
                a[1].get_float()
                    .unwrap()
                    .total_cmp(&b[1].get_float().unwrap())
            })
            .unwrap();
        assert_eq!(best[0], DataValue::from("zz"), "{engine}: {in_tx:?}");
        let script = "?[id, score] := ~doc:fts{id | query: $q, k: 3, bind_score: score}";
        let after = search(&db, script, "fresh OR term0 OR term1 OR term2", 2);
        assert_eq!(in_tx, after, "{engine}: in-transaction ranking");
    }
}
