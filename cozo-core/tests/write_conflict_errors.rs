/*
 * Copyright 2026, Shan Rizvi (mnestic fork).
 *
 * This Source Code Form is subject to the terms of the Mozilla Public License, v. 2.0.
 * If a copy of the MPL was not distributed with this file,
 * You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! Concurrent writers on RocksDB: every failure a concurrent writer causes
//! must surface as the one retryable `tx::conflict` code, never as a message
//! that says the index is corrupt, and the index must still verify afterwards.
//!
//! Eight threads issue single-row `:put` and `:rm` scripts against one
//! relation. Workloads cover plain and TxTime relations with an HNSW index
//! (synchronous and `deferred_maintenance: true`), plus a relation with only
//! an FTS index and one with no index as controls. Each test prints its error
//! counts per class, so `--nocapture` doubles as the measurement.

#![cfg(feature = "storage-rocksdb")]

use cozo::{is_tx_conflict, DbInstance, NamedRows, ScriptMutability, TxConflict, TX_CONFLICT_CODE};
use miette::Report;
use std::collections::BTreeMap;
use std::sync::Arc;

const THREADS: usize = 8;
const OPS_PER_THREAD: usize = 200;
const KEYS: i64 = 256;
const DIM: usize = 8;

fn run(db: &DbInstance, script: &str) -> NamedRows {
    db.run_script(script, BTreeMap::new(), ScriptMutability::Mutable)
        .unwrap_or_else(|e| panic!("{script}: {e:?}"))
}

/// Deterministic per-thread generator (splitmix64), so runs are comparable.
struct Mix(u64);
impl Mix {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }
    fn vector(&mut self) -> String {
        let xs: Vec<String> = (0..DIM)
            .map(|_| format!("{:.4}", (self.next() % 10_000) as f64 / 10_000.0))
            .collect();
        format!("[{}]", xs.join(","))
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Index {
    None,
    Fts,
    HnswSync,
    HnswDeferred,
}

#[derive(Default, Debug)]
struct Counts {
    ok: usize,
    /// The documented retryable code.
    conflict: usize,
    /// Of `conflict`: caused by a half-seen concurrent commit (a dangling
    /// index record) rather than a RocksDB conflict status.
    conflict_half_seen: usize,
    /// Raw RocksDB `Busy` / `TryAgain` / `TimedOut` statuses.
    raw_busy: usize,
    /// Messages that claim the index is corrupt or missing data.
    transient_corrupt: usize,
    other: usize,
    samples: Vec<String>,
    corrupt_samples: Vec<String>,
}

fn classify(e: &Report, counts: &mut Counts) {
    let code = e.code().map(|c| c.to_string());
    let text = format!("{e:?}");
    if code.as_deref() == Some(TX_CONFLICT_CODE) {
        assert!(is_tx_conflict(e));
        counts.conflict += 1;
        let cause = e.downcast_ref::<TxConflict>().unwrap().cause();
        if !cause.contains("RocksDB error") {
            counts.conflict_half_seen += 1;
        }
        return;
    }
    if text.contains("kBusy") || text.contains("kTryAgain") || text.contains("kTimedOut") {
        counts.raw_busy += 1;
    } else if text.contains("corrupt")
        || text.contains("Cannot find compound key")
        || text.contains("Indexed vector not found")
        || text.contains("missing")
    {
        counts.transient_corrupt += 1;
        if counts.corrupt_samples.len() < 4 {
            counts
                .corrupt_samples
                .push(text.replace('\n', " | ").chars().take(500).collect());
        }
    } else {
        counts.other += 1;
    }
    if counts.samples.len() < 6 {
        counts.samples.push(text.chars().take(300).collect());
    }
}

/// How each operation is issued: a single script, or a one-statement
/// multi-statement transaction (whose transaction opens before the
/// statement's relation admission).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Via {
    Script,
    MultiTransaction,
}

fn workload(txtime: bool, index: Index, via: Via) -> Counts {
    let dir = tempfile::tempdir().unwrap();
    let db = DbInstance::new("rocksdb", dir.path().to_str().unwrap(), "").unwrap();
    db.set_hnsw_deferred_upkeep(true);
    let key = if txtime {
        "id: Int, tt: TxTime"
    } else {
        "id: Int"
    };
    run(
        &db,
        &format!(":create r {{ {key} => body: String, v: <F32; {DIM}> }}"),
    );
    match index {
        Index::None => {}
        Index::Fts => {
            run(
                &db,
                "::fts create r:text { extractor: body, tokenizer: Simple, filters: [Lowercase] }",
            );
        }
        Index::HnswSync | Index::HnswDeferred => {
            let deferred = if index == Index::HnswDeferred {
                ", deferred_maintenance: true"
            } else {
                ""
            };
            run(
                &db,
                &format!(
                    "::hnsw create r:vec {{ dim: {DIM}, dtype: F32, fields: [v], distance: L2, \
                     m: 8, ef_construction: 32{deferred} }}"
                ),
            );
        }
    }
    let mut seed = Mix(7);
    for id in 0..KEYS {
        let v = seed.vector();
        run(
            &db,
            &format!(
                "?[id, body, v] <- [[{id}, 'seed word{}', {v}]] :put r {{ id => body, v }}",
                id % 17
            ),
        );
    }
    let db = Arc::new(db);
    let handles: Vec<_> = (0..THREADS)
        .map(|t| {
            let db = db.clone();
            std::thread::spawn(move || {
                let mut rng = Mix(1000 + t as u64);
                let mut counts = Counts::default();
                for _ in 0..OPS_PER_THREAD {
                    let id = (rng.next() % KEYS as u64) as i64;
                    let script = if rng.next().is_multiple_of(2) {
                        format!("?[id] <- [[{id}]] :rm r {{ id }}")
                    } else {
                        let v = rng.vector();
                        format!(
                            "?[id, body, v] <- [[{id}, 'word{} more{}', {v}]] :put r {{ id => body, v }}",
                            rng.next() % 31,
                            rng.next() % 7
                        )
                    };
                    let result = match via {
                        Via::Script => db
                            .run_script(&script, BTreeMap::new(), ScriptMutability::Mutable)
                            .map(|_| ()),
                        Via::MultiTransaction => {
                            let tx = db.multi_transaction(true);
                            tx.run_script(&script, BTreeMap::new())
                                .and_then(|_| tx.commit())
                        }
                    };
                    match result {
                        Ok(_) => counts.ok += 1,
                        Err(e) => classify(&e, &mut counts),
                    }
                }
                counts
            })
        })
        .collect();
    let mut total = Counts::default();
    for h in handles {
        let c = h.join().unwrap();
        total.ok += c.ok;
        total.conflict += c.conflict;
        total.conflict_half_seen += c.conflict_half_seen;
        total.raw_busy += c.raw_busy;
        total.transient_corrupt += c.transient_corrupt;
        total.other += c.other;
        total.corrupt_samples.extend(c.corrupt_samples);
        for s in c.samples {
            if total.samples.len() < 6 {
                total.samples.push(s);
            }
        }
    }
    if matches!(index, Index::HnswSync | Index::HnswDeferred) {
        db.drain_hnsw_pending(None).unwrap();
        let report = db.verify_hnsw_index("r", "vec", None).unwrap();
        let sev = report.headers.iter().position(|h| h == "severity").unwrap();
        let errors: Vec<_> = report
            .rows
            .iter()
            .filter(|r| r[sev].get_str() == Some("error"))
            .collect();
        assert!(errors.is_empty(), "index damaged after the run: {errors:?}");
    }
    if index == Index::Fts {
        for check in db.verify_fts_stats().unwrap() {
            assert_eq!(
                check.persisted,
                Some(check.scanned),
                "FTS stats drifted: {check:?}"
            );
        }
    }
    eprintln!(
        "workload txtime={txtime} index={index:?} via={via:?}: ok {} conflict {} \
         (half-seen commit {}) raw_busy {} transient_corrupt {} other {}",
        total.ok,
        total.conflict,
        total.conflict_half_seen,
        total.raw_busy,
        total.transient_corrupt,
        total.other
    );
    for s in total.corrupt_samples.iter().take(8) {
        eprintln!("  corrupt-looking: {s}");
    }
    for s in &total.samples {
        eprintln!("  sample: {s}");
    }
    total
}

/// The contract: every failure is the one documented conflict code.
fn assert_only_conflicts(c: &Counts) {
    assert_eq!(
        (c.raw_busy, c.transient_corrupt, c.other),
        (0, 0, 0),
        "failures other than {TX_CONFLICT_CODE}: {:?}",
        c.samples
    );
    assert_eq!(c.ok + c.conflict, THREADS * OPS_PER_THREAD);
}

#[test]
fn plain_hnsw_sync() {
    assert_only_conflicts(&workload(false, Index::HnswSync, Via::Script));
}

#[test]
fn plain_hnsw_deferred() {
    assert_only_conflicts(&workload(false, Index::HnswDeferred, Via::Script));
}

#[test]
fn txtime_hnsw_sync() {
    assert_only_conflicts(&workload(true, Index::HnswSync, Via::Script));
}

#[test]
fn txtime_hnsw_deferred() {
    assert_only_conflicts(&workload(true, Index::HnswDeferred, Via::Script));
}

#[test]
fn plain_hnsw_sync_multi_transaction() {
    assert_only_conflicts(&workload(false, Index::HnswSync, Via::MultiTransaction));
}

#[test]
fn plain_fts_only() {
    assert_only_conflicts(&workload(false, Index::Fts, Via::Script));
}

#[test]
fn plain_no_index() {
    assert_only_conflicts(&workload(false, Index::None, Via::Script));
}

#[test]
fn txtime_no_index() {
    assert_only_conflicts(&workload(true, Index::None, Via::Script));
}

/// A storage conflict status surfaces as `tx::conflict` from a
/// multi-statement transaction's commit, keeping the RocksDB message.
#[test]
fn busy_commit_surfaces_as_tx_conflict() {
    let dir = tempfile::tempdir().unwrap();
    let db = DbInstance::new("rocksdb", dir.path().to_str().unwrap(), "").unwrap();
    run(&db, ":create kv { k: Int => v: Int }");
    let tx = db.multi_transaction(true);
    // The worker opens its snapshot asynchronously. Wait for its first read
    // before allowing the other writer to commit.
    let before = tx
        .run_script("?[v] := *kv{k: 1, v}", BTreeMap::new())
        .unwrap();
    assert!(before.rows.is_empty());
    // The key changes after the transaction's snapshot, so its write of the
    // same key fails validation.
    run(&db, "?[k, v] <- [[1, 2]] :put kv { k => v }");
    let err = tx
        .run_script("?[k, v] <- [[1, 1]] :put kv { k => v }", BTreeMap::new())
        .and_then(|_| tx.commit())
        .expect_err("the key changed after the snapshot");
    assert!(is_tx_conflict(&err), "{err:?}");
    assert_eq!(
        err.code().map(|c| c.to_string()).as_deref(),
        Some(TX_CONFLICT_CODE)
    );
    assert!(format!("{err:?}").contains("Resource busy"), "{err:?}");
}

/// An uncommitted multi-statement transaction holding the lock on row `k = 1`
/// of `kv`, so another writer of that row waits for the lock and times out.
fn hold_row_lock(db: &DbInstance) -> cozo::MultiTransaction {
    let tx = db.multi_transaction(true);
    tx.run_script("?[k, v] <- [[1, 100]] :put kv { k => v }", BTreeMap::new())
        .unwrap();
    tx
}

fn rocks_with_kv() -> (tempfile::TempDir, DbInstance) {
    let dir = tempfile::tempdir().unwrap();
    let db = DbInstance::new("rocksdb", dir.path().to_str().unwrap(), "").unwrap();
    run(&db, ":create kv { k: Int => v: Int }");
    (dir, db)
}

fn assert_conflict(err: &Report) {
    assert!(is_tx_conflict(err), "{err:?}");
    assert_eq!(
        err.code().map(|c| c.to_string()).as_deref(),
        Some(TX_CONFLICT_CODE)
    );
}

/// The bulk import paths report a lock-wait timeout as `tx::conflict`.
/// (`import_relations_with_history` takes writer admission exclusively, so
/// it waits for the open transaction instead and has no such test.)
#[test]
fn import_relations_lock_timeout_is_a_conflict() {
    let (_dir, db) = rocks_with_kv();
    let holder = hold_row_lock(&db);
    let rows = vec![vec![cozo::DataValue::from(1), cozo::DataValue::from(2)]];
    let err = db
        .import_relations(BTreeMap::from([(
            "kv".to_string(),
            NamedRows::new(vec!["k".into(), "v".into()], rows),
        )]))
        .expect_err("row 1 is locked");
    assert_conflict(&err);
    holder.abort().unwrap();
}

#[test]
fn backup_import_lock_timeout_is_a_conflict() {
    let src_dir = tempfile::tempdir().unwrap();
    let src = DbInstance::new("mem", "", "").unwrap();
    run(&src, ":create kv { k: Int => v: Int }");
    run(&src, "?[k, v] <- [[1, 2]] :put kv { k => v }");
    let backup = src_dir.path().join("backup.db");
    src.backup_db(&backup).unwrap();
    let (_dir, db) = rocks_with_kv();
    let holder = hold_row_lock(&db);
    let err = db
        .import_from_backup(&backup, &["kv".to_string()])
        .expect_err("row 1 is locked");
    assert_conflict(&err);
    holder.abort().unwrap();
}

/// Real damage on a quiescent database keeps its own message: a write that
/// meets an index entry whose base row is gone is not a conflict when no
/// other transaction committed while it ran.
#[test]
fn damage_on_a_quiescent_database_is_not_a_conflict() {
    let dir = tempfile::tempdir().unwrap();
    let db = DbInstance::new("rocksdb", dir.path().to_str().unwrap(), "").unwrap();
    run(&db, ":create r { id: Int => v: <F32; 2> }");
    run(
        &db,
        "::hnsw create r:vec { dim: 2, dtype: F32, fields: [v], distance: L2, m: 8, ef_construction: 32 }",
    );
    for id in 0..32 {
        run(
            &db,
            &format!(
                "?[id, v] <- [[{id}, [{}, {}]]] :put r {{ id => v }}",
                id % 8,
                id / 8
            ),
        );
    }
    // Bulk import skips HNSW maintenance, so deleting base rows this way
    // leaves the index pointing at rows that no longer exist.
    let rows = (0..32)
        .map(|id| vec![cozo::DataValue::from(id as i64)])
        .collect();
    db.import_relations(BTreeMap::from([(
        "-r".to_string(),
        NamedRows::new(vec!["id".into()], rows),
    )]))
    .unwrap();
    let err = db
        .run_script(
            "?[id, v] <- [[100, [3.1, 2.1]]] :put r { id => v }",
            BTreeMap::new(),
            ScriptMutability::Mutable,
        )
        .expect_err("the index is damaged");
    assert!(!is_tx_conflict(&err), "{err:?}");
    assert_ne!(
        err.code().map(|c| c.to_string()).as_deref(),
        Some(TX_CONFLICT_CODE)
    );
    assert!(
        format!("{err:?}").contains("Cannot find compound key"),
        "{err:?}"
    );
}

/// Write throughput and latency of single-row puts into a relation that
/// already holds 40k rows, with 1 and 8 writers (measurement, not a gate):
/// `cargo test --release --features storage-rocksdb --test write_conflict_errors
/// -- --ignored --nocapture write_throughput`.
#[test]
#[ignore]
fn write_throughput() {
    let rows: i64 = std::env::var("WRITE_BENCH_ROWS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(40_000);
    let puts: usize = std::env::var("WRITE_BENCH_PUTS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(4_000);
    for index in [Index::None, Index::HnswSync] {
        let dir = tempfile::tempdir().unwrap();
        let db = DbInstance::new("rocksdb", dir.path().to_str().unwrap(), "").unwrap();
        run(
            &db,
            &format!(":create r {{ id: Int => body: String, v: <F32; {DIM}> }}"),
        );
        if index == Index::HnswSync {
            run(
                &db,
                &format!(
                    "::hnsw create r:vec {{ dim: {DIM}, dtype: F32, fields: [v], distance: L2, \
                     m: 16, ef_construction: 64 }}"
                ),
            );
        }
        let mut seed = Mix(7);
        for chunk in (0..rows).collect::<Vec<_>>().chunks(500) {
            let body: Vec<String> = chunk
                .iter()
                .map(|id| format!("[{id}, 'seed', {}]", seed.vector()))
                .collect();
            run(
                &db,
                &format!(
                    "?[id, body, v] <- [{}] :put r {{ id => body, v }}",
                    body.join(",")
                ),
            );
        }
        let db = Arc::new(db);
        for writers in [1usize, 8] {
            let per = puts / writers;
            let base = rows + 1_000_000 * writers as i64;
            let start = std::time::Instant::now();
            let handles: Vec<_> = (0..writers)
                .map(|t| {
                    let db = db.clone();
                    std::thread::spawn(move || {
                        let mut rng = Mix(55 + t as u64);
                        let mut lat = Vec::with_capacity(per);
                        let mut failed = 0usize;
                        for i in 0..per {
                            let id = base + (t * per + i) as i64;
                            let script = format!(
                                "?[id, body, v] <- [[{id}, 'w', {}]] :put r {{ id => body, v }}",
                                rng.vector()
                            );
                            let t0 = std::time::Instant::now();
                            if db
                                .run_script(&script, BTreeMap::new(), ScriptMutability::Mutable)
                                .is_err()
                            {
                                failed += 1;
                            }
                            lat.push(t0.elapsed().as_secs_f64() * 1e6);
                        }
                        (lat, failed)
                    })
                })
                .collect();
            let mut lat = vec![];
            let mut failed = 0;
            for h in handles {
                let (l, f) = h.join().unwrap();
                lat.extend(l);
                failed += f;
            }
            let secs = start.elapsed().as_secs_f64();
            lat.sort_by(|a, b| a.partial_cmp(b).unwrap());
            let pct = |p: f64| lat[((lat.len() as f64 - 1.0) * p) as usize];
            eprintln!(
                "BENCH index={index:?} rows={rows} writers={writers}: {:.0} puts/s, \
                 p50 {:.0} us, p99 {:.0} us, failed {failed}/{}",
                lat.len() as f64 / secs,
                pct(0.5),
                pct(0.99),
                lat.len()
            );
        }
    }
}
