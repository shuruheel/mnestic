// SPDX-License-Identifier: MPL-2.0
//! The top-k path for plain-term queries (one term, or terms joined by OR,
//! no spans, no filter) must return exactly what scoring every matching
//! document returns: the same rows with bit-identical scores. Each case runs
//! twice, once with `FTS_FORCE_EXHAUSTIVE`, on every compiled-in backend.

use std::collections::BTreeMap;

use cozo::{DataValue, DbInstance, NamedRows, ScriptMutability, FTS_FORCE_EXHAUSTIVE, FTS_TOPK_SEARCHES};

const VOCAB: usize = 30;

/// Deterministic pseudo-random stream (64-bit LCG).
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
    /// Zipf-like: word 0 is the most common, so the corpus has stopword-like
    /// terms with long posting lists and rare ones with short lists.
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
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("db.sqlite");
    out.push((
        "sqlite",
        DbInstance::new("sqlite", path.to_str().unwrap(), "").unwrap(),
        dir,
    ));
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

fn run(db: &DbInstance, script: &str, params: BTreeMap<String, DataValue>) -> NamedRows {
    db.run_script(script, params, ScriptMutability::Mutable)
        .unwrap_or_else(|e| panic!("{script}: {e:?}"))
}

/// A string-keyed corpus and a composite (Int, String)-keyed one, with
/// documents of 1-40 words, repeated words (tf > 1), and some deletes and
/// updates so postings have come and gone.
fn build(db: &DbInstance) {
    run(db, ":create doc {id: String => body: String}", BTreeMap::new());
    run(
        db,
        ":create pair {a: Int, b: String => body: String}",
        BTreeMap::new(),
    );
    for rel in ["doc", "pair"] {
        run(
            db,
            &format!(
                "::fts create {rel}:fts {{extractor: body, tokenizer: Simple, filters: [Lowercase]}}"
            ),
            BTreeMap::new(),
        );
    }
    let mut rng = Lcg(42);
    let body = |rng: &mut Lcg| {
        let len = 1 + rng.below(40);
        (0..len).map(|_| w(rng.word())).collect::<Vec<_>>().join(" ")
    };
    let docs: Vec<DataValue> = (0..600)
        .map(|i| {
            DataValue::List(vec![
                DataValue::from(format!("d{i:04}")),
                DataValue::from(body(&mut rng)),
            ])
        })
        .collect();
    let pairs: Vec<DataValue> = (0..400)
        .map(|i| {
            DataValue::List(vec![
                DataValue::from((i % 37) as i64 - 18),
                DataValue::from(format!("p{}", i / 37)),
                DataValue::from(body(&mut rng)),
            ])
        })
        .collect();
    run(
        db,
        "?[id, body] <- $rows :put doc {id => body}",
        BTreeMap::from([("rows".to_string(), DataValue::List(docs))]),
    );
    run(
        db,
        "?[a, b, body] <- $rows :put pair {a, b => body}",
        BTreeMap::from([("rows".to_string(), DataValue::List(pairs))]),
    );
    run(
        db,
        "?[id] <- [['d0003'], ['d0100'], ['d0250']] :rm doc {id}",
        BTreeMap::new(),
    );
    let updated: Vec<DataValue> = (0..40)
        .map(|i| {
            DataValue::List(vec![
                DataValue::from(format!("d{:04}", i * 13 + 1)),
                DataValue::from(body(&mut rng)),
            ])
        })
        .collect();
    run(
        db,
        "?[id, body] <- $rows :put doc {id => body}",
        BTreeMap::from([("rows".to_string(), DataValue::List(updated))]),
    );
}

fn search(db: &DbInstance, script: &str, params: &BTreeMap<String, DataValue>, exhaustive: bool) -> Vec<Vec<DataValue>> {
    FTS_FORCE_EXHAUSTIVE.with(|f| f.set(exhaustive));
    let rows = db
        .run_script(script, params.clone(), ScriptMutability::Immutable)
        .unwrap_or_else(|e| panic!("{script}: {e:?}"))
        .rows;
    FTS_FORCE_EXHAUSTIVE.with(|f| f.set(false));
    rows
}

fn queries(rng: &mut Lcg) -> Vec<String> {
    let mut out: Vec<String> = (0..VOCAB).step_by(3).map(w).collect();
    out.push("term0 OR term0".into());
    out.push("absent".into());
    out.push("absent OR term5".into());
    out.push("term1^2.5 OR term20 OR term7^0.5".into());
    for _ in 0..25 {
        let n = 2 + rng.below(7);
        let terms: Vec<String> = (0..n).map(|_| w(rng.word())).collect();
        out.push(terms.join(" OR "));
    }
    out
}

#[test]
fn top_k_path_returns_exactly_the_exhaustive_ranking() {
    for (engine, db, _dir) in engines() {
        build(&db);
        let mut rng = Lcg(7);
        let qs = queries(&mut rng);
        let mut fast_runs = 0;
        for q in &qs {
            for k in [1usize, 10, 2000] {
                for opts in ["", ", score_kind: 'tf_idf'", ", score_kind: 'tf'", ", k1: 0.4, b: 0.2"] {
                    for (rel, keys) in [("doc", "id"), ("pair", "a, b")] {
                        let script = format!(
                            "?[{keys}, score] := ~{rel}:fts{{{keys} | query: $q, k: {k}, bind_score: score{opts}}}"
                        );
                        let params = BTreeMap::from([("q".to_string(), DataValue::from(q.as_str()))]);
                        let before = FTS_TOPK_SEARCHES.with(|c| c.get());
                        let fast = search(&db, &script, &params, false);
                        fast_runs += FTS_TOPK_SEARCHES.with(|c| c.get()) - before;
                        let full = search(&db, &script, &params, true);
                        assert_eq!(fast, full, "{engine}: {script} with q = {q:?}");
                        assert!(fast.len() <= k);
                    }
                }
            }
        }
        assert_eq!(
            fast_runs,
            (qs.len() * 3 * 4 * 2) as u64,
            "{engine}: every query here should take the top-k path"
        );
    }
}

#[test]
fn candidates_restrict_the_top_k_path_like_the_exhaustive_one() {
    for (engine, db, _dir) in engines() {
        build(&db);
        let allow: Vec<DataValue> = (0..600)
            .filter(|i| i % 3 != 0)
            .map(|i| DataValue::from(format!("d{i:04}")))
            .collect();
        for q in ["term0", "term0 OR term4 OR term11", "term2 OR term29"] {
            for k in [1usize, 10, 400] {
                let script = format!(
                    "?[id, score] := ~doc:fts{{id | query: $q, k: {k}, bind_score: score, candidates: $allow}}"
                );
                let params = BTreeMap::from([
                    ("q".to_string(), DataValue::from(q)),
                    ("allow".to_string(), DataValue::List(allow.clone())),
                ]);
                let fast = search(&db, &script, &params, false);
                let full = search(&db, &script, &params, true);
                assert_eq!(fast, full, "{engine}: {q} k {k}");
                assert!(fast
                    .iter()
                    .all(|r| r[0].get_str().unwrap()[1..].parse::<usize>().unwrap() % 3 != 0));
            }
        }
    }
}

#[test]
fn other_query_shapes_keep_the_exhaustive_path() {
    for (engine, db, _dir) in engines() {
        build(&db);
        for q in ["term0 term1", "term1 OR term2 term3", "term1*", "\"term0 term1\"", "term0 NOT term1"] {
            let script = "?[id] := ~doc:fts{id | query: $q, k: 5}";
            let params = BTreeMap::from([("q".to_string(), DataValue::from(q))]);
            let before = FTS_TOPK_SEARCHES.with(|c| c.get());
            search(&db, script, &params, false);
            assert_eq!(FTS_TOPK_SEARCHES.with(|c| c.get()), before, "{engine}: {q}");
        }
        // A plain term remains eligible when filtered.
        let before = FTS_TOPK_SEARCHES.with(|c| c.get());
        search(
            &db,
            "?[id] := ~doc:fts{id | query: 'term0', k: 5, filter: id > 'd0300'}",
            &BTreeMap::new(),
            false,
        );
        assert_eq!(
            FTS_TOPK_SEARCHES.with(|c| c.get()),
            before + 1,
            "{engine}: filter"
        );
    }
}
