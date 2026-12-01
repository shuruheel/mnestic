// SPDX-License-Identifier: MPL-2.0
//! Persisted BM25 corpus totals (RocksDB, on by default). See `src/fts/persist.rs`.
//!
//! Most tests here check the seed/fold mechanics by hand, so they open with
//! the engine's own upkeep off (`open`); `open_default` is a plain open.
#![cfg(feature = "storage-rocksdb")]

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use cozo::{DbInstance, FtsStatsOpen, NamedRows, ScriptMutability, FTS_DOC_STATS_SCANS};

const SEARCH: &str =
    "?[id, score] := ~doc:idx{id | query: 'alpha', k: 50, bind_score: score} :order id";

fn open_default(path: &Path) -> DbInstance {
    DbInstance::new("rocksdb", path.to_str().unwrap(), "").unwrap()
}

/// Persisted totals on, automatic upkeep off.
fn open(path: &Path) -> DbInstance {
    let db = open_default(path);
    if let DbInstance::RocksDb(inner) = &db {
        inner.set_fts_stats_upkeep(false);
    }
    db
}

/// Persisted totals off, as with an older engine.
fn open_without(path: &Path) -> DbInstance {
    DbInstance::new(
        "rocksdb",
        path.to_str().unwrap(),
        r#"{"persisted_fts_stats": false}"#,
    )
    .unwrap()
}

fn write(db: &DbInstance, script: &str) -> NamedRows {
    db.run_script(script, BTreeMap::new(), ScriptMutability::Mutable)
        .unwrap_or_else(|e| panic!("{script}: {e:?}"))
}

fn read(db: &DbInstance, script: &str) -> NamedRows {
    db.run_script(script, BTreeMap::new(), ScriptMutability::Immutable)
        .unwrap_or_else(|e| panic!("{script}: {e:?}"))
}

fn scans() -> u64 {
    FTS_DOC_STATS_SCANS.with(|c| c.get())
}

fn setup(db: &DbInstance, docs: usize) {
    write(db, ":create doc {id: String => body: String}");
    write(
        db,
        "::fts create doc:idx {extractor: body, tokenizer: Simple, filters: [Lowercase]}",
    );
    let rows = (0..docs)
        .map(|i| format!("['d{i}', 'alpha {}']", vec!["pad"; i % 7].join(" ")))
        .collect::<Vec<_>>()
        .join(", ");
    write(
        db,
        &format!("?[id, body] <- [{rows}] :put doc {{id => body}}"),
    );
}

/// Every index's persisted totals equal a full scan in the same snapshot.
fn assert_exact(db: &DbInstance) {
    for check in db.verify_fts_stats().unwrap() {
        assert_eq!(
            check.persisted,
            Some(check.scanned),
            "index {} persisted totals differ from a scan",
            check.index
        );
    }
}

fn assert_unseeded(db: &DbInstance) {
    for check in db.verify_fts_stats().unwrap() {
        assert_eq!(
            check.persisted, None,
            "index {} should be unseeded",
            check.index
        );
    }
}

#[test]
fn seeded_totals_stay_exact_under_concurrent_writers_and_searches_never_scan() {
    let dir = tempfile::tempdir().unwrap();
    let db = open(&dir.path().join("db"));
    assert_eq!(
        db.enable_persisted_fts_stats().unwrap(),
        FtsStatsOpen::Reset
    );
    setup(&db, 200);
    assert_unseeded(&db);
    assert_eq!(db.seed_fts_stats().unwrap(), 1);
    assert_exact(&db);

    let stop = Arc::new(AtomicBool::new(false));
    let writers: Vec<_> = (0..3)
        .map(|w| {
            let (db, stop) = (db.clone(), stop.clone());
            std::thread::spawn(move || {
                let mut i = 0;
                while !stop.load(Ordering::Relaxed) {
                    // Insert, update in place, update to the same text, delete.
                    let id = format!("w{w}-{}", i % 40);
                    let script = match i % 4 {
                        0 => format!("?[id, body] <- [['{id}', 'alpha beta']] :put doc {{id => body}}"),
                        1 => format!("?[id, body] <- [['{id}', 'alpha gamma gamma']] :put doc {{id => body}}"),
                        2 => format!("?[id, body] <- [['{id}', 'alpha gamma gamma']] :put doc {{id => body}}"),
                        _ => format!("?[id] <- [['{id}']] :rm doc {{id}}"),
                    };
                    // Conflicting writers are expected; retry on error.
                    let _ = db.run_script(&script, BTreeMap::new(), ScriptMutability::Mutable);
                    i += 1;
                }
            })
        })
        .collect();

    let before = scans();
    for _ in 0..200 {
        let rows = read(&db, SEARCH).rows;
        assert!(!rows.is_empty());
    }
    assert_eq!(scans(), before, "a search scanned postings for its totals");
    stop.store(true, Ordering::Relaxed);
    for w in writers {
        w.join().unwrap();
    }
    assert_exact(&db);
}

#[test]
fn scores_with_persisted_totals_equal_scores_without() {
    let dir = tempfile::tempdir().unwrap();
    let with = open(&dir.path().join("with"));
    let without = open(&dir.path().join("without"));
    with.enable_persisted_fts_stats().unwrap();
    for db in [&with, &without] {
        setup(db, 60);
        write(db, "?[id] <- [['d3'], ['d4']] :rm doc {id}");
    }
    with.seed_fts_stats().unwrap();
    for db in [&with, &without] {
        write(
            db,
            "?[id, body] <- [['n1', 'alpha alpha new']] :put doc {id => body}",
        );
    }
    assert_exact(&with);
    assert_eq!(read(&with, SEARCH).rows, read(&without, SEARCH).rows);
}

#[test]
fn a_write_transaction_sees_its_own_pending_change() {
    let dir = tempfile::tempdir().unwrap();
    let db = open(&dir.path().join("db"));
    db.enable_persisted_fts_stats().unwrap();
    setup(&db, 20);
    db.seed_fts_stats().unwrap();
    let reference = tempfile::tempdir().unwrap();
    let plain = open(&reference.path().join("db"));
    setup(&plain, 20);
    for d in [&db, &plain] {
        let tx = d.multi_transaction(true);
        tx.run_script(
            "?[id, body] <- [['x', 'alpha alpha alpha']] :put doc {id => body}",
            BTreeMap::new(),
        )
        .unwrap();
        let inside = tx.run_script(SEARCH, BTreeMap::new()).unwrap().rows;
        tx.abort().unwrap();
        assert!(inside.iter().any(|r| r[0].get_str() == Some("x")));
    }
    let a = {
        let tx = db.multi_transaction(true);
        tx.run_script(
            "?[id, body] <- [['x', 'alpha alpha alpha']] :put doc {id => body}",
            BTreeMap::new(),
        )
        .unwrap();
        let rows = tx.run_script(SEARCH, BTreeMap::new()).unwrap().rows;
        tx.abort().unwrap();
        rows
    };
    let b = {
        let tx = plain.multi_transaction(true);
        tx.run_script(
            "?[id, body] <- [['x', 'alpha alpha alpha']] :put doc {id => body}",
            BTreeMap::new(),
        )
        .unwrap();
        let rows = tx.run_script(SEARCH, BTreeMap::new()).unwrap().rows;
        tx.abort().unwrap();
        rows
    };
    assert_eq!(a, b);
    // The aborted transactions left no delta behind.
    assert_exact(&db);
}

#[test]
fn a_clean_close_keeps_the_records_and_the_first_search_does_not_scan() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("db");
    {
        let db = open(&path);
        db.enable_persisted_fts_stats().unwrap();
        setup(&db, 50);
        db.seed_fts_stats().unwrap();
        write(
            &db,
            "?[id, body] <- [['late', 'alpha']] :put doc {id => body}",
        );
    }
    let db = open(&path);
    assert_eq!(
        db.enable_persisted_fts_stats().unwrap(),
        FtsStatsOpen::Trusted
    );
    let before = scans();
    read(&db, SEARCH);
    assert_eq!(
        scans(),
        before,
        "the first search after a clean reopen scanned"
    );
    assert_exact(&db);
}

#[test]
fn any_write_without_maintenance_resets_the_records() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("db");
    {
        let db = open(&path);
        db.enable_persisted_fts_stats().unwrap();
        setup(&db, 30);
        db.seed_fts_stats().unwrap();
    }
    {
        // Persistence off: an older engine, or this engine with the option off.
        let db = open_without(&path);
        write(&db, "?[id] <- [['d1'], ['d2']] :rm doc {id}");
    }
    let db = open(&path);
    assert_eq!(
        db.enable_persisted_fts_stats().unwrap(),
        FtsStatsOpen::Reset
    );
    assert_unseeded(&db);
    db.seed_fts_stats().unwrap();
    assert_exact(&db);
}

#[test]
fn disabling_mid_run_resets_at_the_next_open() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("db");
    {
        let db = open(&path);
        db.enable_persisted_fts_stats().unwrap();
        setup(&db, 30);
        db.seed_fts_stats().unwrap();
        if let DbInstance::RocksDb(inner) = &db {
            inner.disable_persisted_fts_stats();
        }
        write(&db, "?[id] <- [['d5']] :rm doc {id}");
    }
    let db = open(&path);
    assert_eq!(
        db.enable_persisted_fts_stats().unwrap(),
        FtsStatsOpen::Reset
    );
}

#[test]
fn reindex_leaves_the_index_unseeded_and_reseeding_is_exact() {
    let dir = tempfile::tempdir().unwrap();
    let db = open(&dir.path().join("db"));
    db.enable_persisted_fts_stats().unwrap();
    setup(&db, 40);
    db.seed_fts_stats().unwrap();
    write(&db, "?[id, body] <- [['r', 'alpha']] :put doc {id => body}");
    write(&db, "::reindex doc");
    assert_unseeded(&db);
    write(
        &db,
        "?[id, body] <- [['s', 'alpha alpha']] :put doc {id => body}",
    );
    assert_eq!(db.seed_fts_stats().unwrap(), 1);
    assert_exact(&db);
}

#[test]
fn without_enabling_nothing_is_written_and_seed_is_a_no_op() {
    let dir = tempfile::tempdir().unwrap();
    let db = open_without(&dir.path().join("db"));
    setup(&db, 10);
    assert_eq!(db.seed_fts_stats().unwrap(), 0);
    assert_unseeded(&db);
}

fn deltas(db: &DbInstance) -> usize {
    db.verify_fts_stats().unwrap()[0].deltas
}

#[test]
fn folding_shortens_the_record_read_and_keeps_totals_exact() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("db");
    let db = open(&path);
    db.enable_persisted_fts_stats().unwrap();
    setup(&db, 20);
    db.seed_fts_stats().unwrap();
    for i in 0..300 {
        write(
            &db,
            &format!(
                "?[id, body] <- [['f{}', 'alpha {}']] :put doc {{id => body}}",
                i,
                "x ".repeat(i % 5)
            ),
        );
    }
    // Each write inserts a new document, so each commits one delta.
    assert_eq!(deltas(&db), 300);
    assert_eq!(
        db.fold_fts_stats(1_000).unwrap(),
        0,
        "below the threshold nothing folds"
    );
    assert_eq!(db.fold_fts_stats(256).unwrap(), 1);
    assert_eq!(deltas(&db), 0);
    assert_exact(&db);
    write(&db, "?[id] <- [['f1']] :rm doc {id}");
    assert_eq!(deltas(&db), 1);
    assert_exact(&db);
    drop(db);
    let db = open(&path);
    assert_eq!(
        db.enable_persisted_fts_stats().unwrap(),
        FtsStatsOpen::Trusted
    );
    assert_exact(&db);
}

#[test]
fn folds_racing_writers_and_each_other_keep_totals_exact() {
    let dir = tempfile::tempdir().unwrap();
    let db = open(&dir.path().join("db"));
    db.enable_persisted_fts_stats().unwrap();
    setup(&db, 50);
    db.seed_fts_stats().unwrap();
    let stop = Arc::new(AtomicBool::new(false));
    let mut threads = Vec::new();
    for w in 0..2 {
        let (db, stop) = (db.clone(), stop.clone());
        threads.push(std::thread::spawn(move || {
            let mut i = 0;
            while !stop.load(Ordering::Relaxed) {
                let id = format!("w{w}-{}", i % 30);
                let script = if i % 3 == 2 {
                    format!("?[id] <- [['{id}']] :rm doc {{id}}")
                } else {
                    format!(
                        "?[id, body] <- [['{id}', 'alpha {}']] :put doc {{id => body}}",
                        "y ".repeat(i % 4)
                    )
                };
                let _ = db.run_script(&script, BTreeMap::new(), ScriptMutability::Mutable);
                i += 1;
            }
        }));
    }
    for _ in 0..2 {
        let (db, stop) = (db.clone(), stop.clone());
        threads.push(std::thread::spawn(move || {
            while !stop.load(Ordering::Relaxed) {
                db.fold_fts_stats(1).unwrap();
            }
        }));
    }
    let before = scans();
    for _ in 0..150 {
        read(&db, SEARCH);
    }
    assert_eq!(scans(), before, "a search scanned postings while folds ran");
    stop.store(true, Ordering::Relaxed);
    for t in threads {
        t.join().unwrap();
    }
    assert_exact(&db);
}

#[test]
fn folding_an_unseeded_index_does_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let db = open(&dir.path().join("db"));
    db.enable_persisted_fts_stats().unwrap();
    setup(&db, 10);
    for i in 0..5 {
        write(
            &db,
            &format!("?[id, body] <- [['u{i}', 'alpha']] :put doc {{id => body}}"),
        );
    }
    assert_eq!(db.fold_fts_stats(1).unwrap(), 0);
    assert_unseeded(&db);
    db.seed_fts_stats().unwrap();
    assert_eq!(
        deltas(&db),
        0,
        "the seed removed the deltas its scan included"
    );
    assert_exact(&db);
}

#[test]
fn a_plain_open_enables_and_a_second_enable_keeps_the_epoch() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("db");
    {
        let db = open_default(&path);
        setup(&db, 10);
        // Already on: the outcome of the open's own enable, not a new epoch.
        assert_eq!(db.enable_persisted_fts_stats().unwrap(), FtsStatsOpen::Reset);
        db.seed_fts_stats().unwrap();
        assert_eq!(db.enable_persisted_fts_stats().unwrap(), FtsStatsOpen::Reset);
        assert_exact(&db);
    }
    let db = open_default(&path);
    assert_eq!(db.enable_persisted_fts_stats().unwrap(), FtsStatsOpen::Trusted);
    assert_exact(&db);
}

#[test]
fn the_first_search_seeds_by_itself_and_later_searches_never_scan() {
    let dir = tempfile::tempdir().unwrap();
    let db = open_default(&dir.path().join("db"));
    setup(&db, 100);
    assert_unseeded(&db);
    read(&db, SEARCH);
    assert_exact(&db);

    let stop = Arc::new(AtomicBool::new(false));
    let writer = {
        let (db, stop) = (db.clone(), stop.clone());
        std::thread::spawn(move || {
            let mut i = 0;
            while !stop.load(Ordering::Relaxed) {
                let script = format!(
                    "?[id, body] <- [['n{}', 'alpha {}']] :put doc {{id => body}}",
                    i % 50,
                    "z ".repeat(i % 3)
                );
                let _ = db.run_script(&script, BTreeMap::new(), ScriptMutability::Mutable);
                i += 1;
            }
        })
    };
    let before = scans();
    for _ in 0..100 {
        read(&db, SEARCH);
    }
    assert_eq!(scans(), before, "a search scanned postings for its totals");
    stop.store(true, Ordering::Relaxed);
    writer.join().unwrap();
    assert_exact(&db);
}

#[test]
fn reindex_is_reseeded_by_the_next_script() {
    let dir = tempfile::tempdir().unwrap();
    let db = open_default(&dir.path().join("db"));
    setup(&db, 40);
    read(&db, SEARCH);
    assert_exact(&db);
    write(&db, "::reindex doc");
    read(&db, SEARCH);
    assert_exact(&db);
}

#[test]
fn writers_alone_keep_the_records_folded() {
    let dir = tempfile::tempdir().unwrap();
    let db = open_default(&dir.path().join("db"));
    setup(&db, 10);
    read(&db, SEARCH);
    assert_exact(&db);
    // No searches from here: writer upkeep alone must bound the deltas.
    for i in 0..700 {
        write(
            &db,
            &format!("?[id, body] <- [['g{i}', 'alpha']] :put doc {{id => body}}"),
        );
    }
    assert!(
        deltas(&db) < 256,
        "{} unfolded deltas after 700 writes",
        deltas(&db)
    );
    assert_exact(&db);
}

#[test]
fn turning_upkeep_off_leaves_an_unseeded_index_unseeded() {
    let dir = tempfile::tempdir().unwrap();
    let db = open(&dir.path().join("db"));
    setup(&db, 10);
    read(&db, SEARCH);
    assert_unseeded(&db);
}
