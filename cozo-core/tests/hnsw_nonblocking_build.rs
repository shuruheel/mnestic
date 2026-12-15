/*
 * Copyright 2026, Shan Rizvi (mnestic fork).
 *
 * This Source Code Form is subject to the terms of the Mozilla Public License, v. 2.0.
 * If a copy of the MPL was not distributed with this file,
 * You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! Correctness guards for the mnestic fork's non-blocking HNSW build
//! (`Storage::ingest_sorted` SST publish + off-lock build). These run on the
//! **rocksdb** backend specifically, because the SST ingest path
//! (`SstFileWriter`/`IngestExternalFile`) only exists there — the sqlite/mem
//! guards in `hnsw_build.rs` exercise the per-key flush fallback.

#![cfg(feature = "storage-rocksdb")]

use cozo::{DbInstance, NamedRows, ScriptMutability};
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

fn run(db: &DbInstance, s: &str) -> NamedRows {
    db.run_script(s, BTreeMap::new(), ScriptMutability::Mutable)
        .unwrap_or_else(|e| panic!("script failed: {e:?}\n--- script ---\n{s}"))
}

fn put_line_points(db: &DbInstance, n: i64) {
    let rows: Vec<String> = (0..n).map(|i| format!("[{i},[{}.0,0.0]]", i)).collect();
    run(
        db,
        &format!(
            "?[id, emb] <- [{}] :put pts {{ id => emb }}",
            rows.join(",")
        ),
    );
}

fn nearest_ids(db: &DbInstance, q: f64, k: usize) -> Vec<i64> {
    nearest_ids_ef(db, q, k, 80)
}

fn nearest_ids_ef(db: &DbInstance, q: f64, k: usize, ef: usize) -> Vec<i64> {
    let res = run(
        db,
        &format!(
            "?[id, dist] := ~pts:idx{{ id | query: vec([{q}, 0.0]), k: {k}, ef: {ef}, bind_distance: dist }} :order dist"
        ),
    );
    res.rows.iter().map(|r| r[0].get_int().unwrap()).collect()
}

/// Membership, not recall: with `ef` at least the number of indexed vectors the
/// beam never prunes, so the search visits every vertex reachable from the
/// entry point. A row is "in the index" iff this finds it.
const EXHAUSTIVE_EF: usize = 20_000;

/// Every id the index can reach, sorted.
fn indexed_ids(db: &DbInstance) -> Vec<i64> {
    let mut ids = nearest_ids_ef(db, 0.0, EXHAUSTIVE_EF, EXHAUSTIVE_EF);
    ids.sort_unstable();
    ids
}

/// Every id in the base relation, sorted.
fn base_ids(db: &DbInstance) -> Vec<i64> {
    let res = run(db, "?[id] := *pts{id}");
    let mut ids: Vec<i64> = res.rows.iter().map(|r| r[0].get_int().unwrap()).collect();
    ids.sort_unstable();
    ids
}

/// The exact nearest indexed vector to `x` and its distance (exhaustive search).
fn exact_nearest(db: &DbInstance, x: f64) -> (i64, f64) {
    let res = run(
        db,
        &format!(
            "?[id, dist] := ~pts:idx{{ id | query: vec([{x}, 0.0]), k: 1, ef: {EXHAUSTIVE_EF}, bind_distance: dist }}"
        ),
    );
    let row = res
        .rows
        .first()
        .expect("exhaustive search returned nothing");
    (row[0].get_int().unwrap(), row[1].get_float().unwrap())
}

/// The index built via the SST-ingest publish path must be queryable and
/// correct — i.e. the bulk-loaded graph matches what the per-key path produced.
#[test]
fn sst_built_index_is_correct() {
    let dir = tempfile::tempdir().unwrap();
    let db = DbInstance::new("rocksdb", dir.path().join("db").to_str().unwrap(), "").unwrap();
    run(&db, ":create pts { id: Int => emb: <F32; 2> }");
    put_line_points(&db, 200);
    run(
        &db,
        "::hnsw create pts:idx { dim: 2, m: 16, dtype: F32, fields: [emb], distance: L2, ef_construction: 50 }",
    );

    let ids = nearest_ids(&db, 100.0, 5);
    assert_eq!(ids.len(), 5, "expected 5 neighbours, got {ids:?}");
    assert_eq!(ids[0], 100, "nearest to x=100 must be id 100; got {ids:?}");
    for id in &ids {
        assert!(
            (*id - 100).abs() <= 4,
            "neighbour {id} too far from 100; got {ids:?}"
        );
    }
}

/// SST-ingested keys must be genuinely persisted in the live store (not just
/// living in the build transaction's overlay): closing and reopening the DB and
/// querying the index must still return the bulk-loaded graph.
#[test]
fn sst_built_index_survives_reopen() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("db");
    let path_str = path.to_str().unwrap();
    {
        let db = DbInstance::new("rocksdb", path_str, "").unwrap();
        run(&db, ":create pts { id: Int => emb: <F32; 2> }");
        put_line_points(&db, 200);
        run(
            &db,
            "::hnsw create pts:idx { dim: 2, m: 16, dtype: F32, fields: [emb], distance: L2, ef_construction: 50 }",
        );
        // drop closes the DB
    }

    let db = DbInstance::new("rocksdb", path_str, "").unwrap();
    let ids = nearest_ids(&db, 50.0, 5);
    assert_eq!(ids.len(), 5, "index lost across reopen; got {ids:?}");
    assert_eq!(
        ids[0], 50,
        "nearest to x=50 must be id 50 after reopen; got {ids:?}"
    );
    for id in &ids {
        assert!(
            (*id - 50).abs() <= 4,
            "neighbour {id} too far from 50 after reopen; got {ids:?}"
        );
    }
}

/// The core reader-unblock guarantee: while a (deliberately large) index build
/// runs on a relation, concurrent reads of that same relation must keep
/// completing — not queue behind the build for its whole duration. With the old
/// in-lock build, the reader would acquire the relation read-lock only after the
/// build released its write-lock minutes later, so very few reads would get
/// through; off-lock, many do.
#[test]
fn reads_proceed_during_build() {
    let dir = tempfile::tempdir().unwrap();
    let db = DbInstance::new("rocksdb", dir.path().join("db").to_str().unwrap(), "").unwrap();
    run(&db, ":create pts { id: Int => emb: <F32; 2> }");
    put_line_points(&db, 6000);

    let done = AtomicBool::new(false);
    std::thread::scope(|s| {
        s.spawn(|| {
            run(
                &db,
                "::hnsw create pts:idx { dim: 2, m: 16, dtype: F32, fields: [emb], distance: L2, ef_construction: 50 }",
            );
            done.store(true, Ordering::SeqCst);
        });

        // Hammer the same relation with reads while the build runs.
        let mut reads_during_build = 0u64;
        while !done.load(Ordering::SeqCst) {
            // A plain scan+filter read of the same relation the build is on.
            let res = run(&db, "?[id] := *pts{id, emb: _}, id < 10");
            assert_eq!(res.rows.len(), 10, "concurrent read returned wrong rows");
            reads_during_build += 1;
        }
        assert!(
            reads_during_build >= 5,
            "only {reads_during_build} reads completed during the build — reads appear to be \
             blocked by the index build"
        );
    });
}

/// Rows inserted *during* the unlocked build window must still end up in the
/// finished index — whether they land before the build snapshot (bulk-built),
/// during the build (Phase-D reconcile), or after publication (steady-state
/// maintenance). Exercises the reconcile path end-to-end.
#[test]
fn concurrent_inserts_during_build_are_all_indexed() {
    let dir = tempfile::tempdir().unwrap();
    let db = DbInstance::new("rocksdb", dir.path().join("db").to_str().unwrap(), "").unwrap();
    run(&db, ":create pts { id: Int => emb: <F32; 2> }");
    put_line_points(&db, 5000);

    // ids 10000..10050 sit at x = id; far from the original 0..5000 cluster so a
    // query at their location must return *them* if they were indexed.
    let extra: Vec<i64> = (10000..10050).collect();

    std::thread::scope(|s| {
        s.spawn(|| {
            run(
                &db,
                "::hnsw create pts:idx { dim: 2, m: 16, dtype: F32, fields: [emb], distance: L2, ef_construction: 50 }",
            );
        });
        // Insert the extra points one at a time so some land mid-build.
        for &id in &extra {
            run(
                &db,
                &format!("?[id, emb] <- [[{id},[{id}.0,0.0]]] :put pts {{ id => emb }}"),
            );
        }
    });

    // Every concurrently-inserted point must be in the index, by one path or
    // another. This checks membership with an exhaustive search, not k=1 recall
    // at ef 80: the parallel bulk build of 5000 collinear points, inserted in
    // key order on a loaded machine, leaves short stretches of the chain that a
    // narrow beam misses although every vertex is present and reachable. Those
    // recall misses made this test flaky; they are not lost rows.
    for &id in &extra {
        assert_eq!(
            exact_nearest(&db, id as f64),
            (id, 0.0),
            "concurrently-inserted id {id} is missing from the index"
        );
    }
    // And an original point is still indexed.
    assert_eq!(exact_nearest(&db, 2500.0), (2500, 0.0));
    // Nothing extra, nothing missing: the index holds exactly the base rows.
    assert_eq!(indexed_ids(&db), base_ids(&db));
}

/// A replacement with the same name and schema is a different relation.
/// An old build must never publish an index on it, even with zero rows.
#[cfg(feature = "test-hooks")]
#[test]
fn recreated_base_rejects_build_in_either_window() {
    use std::sync::Arc;
    const CREATE: &str = ":create pts { id: Int => emb: <F32; 2> }";
    const INDEX: &str = "::hnsw create pts:idx { dim: 2, m: 16, dtype: F32, fields: [emb], distance: L2, ef_construction: 50 }";

    for stage in ["hnsw_before_snapshot", "hnsw_before_reconcile"] {
        let dir = tempfile::tempdir().unwrap();
        let db = Arc::new(
            DbInstance::new("rocksdb", dir.path().join("db").to_str().unwrap(), "").unwrap(),
        );
        run(&db, CREATE);
        put_line_points(&db, 32);
        let DbInstance::RocksDb(inner) = &*db else {
            unreachable!()
        };
        let fixture = Arc::downgrade(&db);
        inner.set_tt_index_build_fence_for_tests(Some(Arc::new(move |at| {
            if at == stage {
                let db = fixture.upgrade().unwrap();
                run(&db, "::remove pts");
                run(&db, CREATE);
                run(
                    &db,
                    "?[id, emb] <- [[71, [4.0, 0.0]]] :put pts { id => emb }",
                );
            }
        })));
        let failure = db
            .run_script(INDEX, BTreeMap::new(), ScriptMutability::Mutable)
            .unwrap_err();
        inner.set_tt_index_build_fence_for_tests(None);
        assert!(
            failure.to_string().contains("changed during HNSW build"),
            "{stage}: {failure:?}"
        );
        assert_eq!(base_ids(&db), vec![71]);
        assert!(run(&db, "::indices pts").rows.is_empty());
        assert_eq!(run(&db, "::relations").rows.len(), 1);
        run(&db, INDEX);
        assert_eq!(indexed_ids(&db), vec![71]);
    }
}

/// A different index kind can win the catalog name before publication. Leave
/// its metadata and data intact and make a deliberate later rebuild possible.
#[cfg(feature = "test-hooks")]
#[test]
fn competing_index_publication_wins_without_being_overwritten() {
    use std::sync::Arc;
    let dir = tempfile::tempdir().unwrap();
    let db =
        Arc::new(DbInstance::new("rocksdb", dir.path().join("db").to_str().unwrap(), "").unwrap());
    run(&db, ":create pts { id: Int => emb: <F32; 2> }");
    put_line_points(&db, 32);
    let DbInstance::RocksDb(inner) = &*db else {
        unreachable!()
    };
    let fixture = Arc::downgrade(&db);
    inner.set_tt_index_build_fence_for_tests(Some(Arc::new(move |at| {
        if at == "hnsw_before_reconcile" {
            let db = fixture.upgrade().unwrap();
            run(&db, "::index create pts:idx {id}");
        }
    })));
    let cmd = "::hnsw create pts:idx { dim: 2, m: 16, dtype: F32, fields: [emb], distance: L2, ef_construction: 50 }";
    let failure = db
        .run_script(cmd, BTreeMap::new(), ScriptMutability::Mutable)
        .unwrap_err();
    inner.set_tt_index_build_fence_for_tests(None);
    assert!(
        failure.to_string().contains("already exists"),
        "{failure:?}"
    );
    let listed = run(&db, "::indices pts");
    assert_eq!(listed.rows.len(), 1);
    assert_eq!(listed.rows[0][1].get_str(), Some("normal"));
    assert_eq!(run(&db, "?[id] := *pts:idx{id}").rows.len(), 32);
    run(&db, "::index drop pts:idx");
    run(&db, cmd);
    assert_eq!(indexed_ids(&db), base_ids(&db));
}

/// The phase boundaries of the non-blocking build, made deterministic with the
/// `test-hooks` fence. Rows inserted, updated, and deleted (a) after the index
/// id is reserved but before the bulk-build snapshot, and (b) after the
/// bulk graph is ingested but before the Phase-D reconcile, must all leave the
/// published index holding exactly the base relation's current vectors: no
/// missing row, no deleted row, no stale vector.
#[cfg(feature = "test-hooks")]
#[test]
fn writes_in_each_build_window_are_reconciled() {
    use std::sync::{mpsc, Arc, Mutex};
    use std::time::Duration;

    let dir = tempfile::tempdir().unwrap();
    let db = DbInstance::new("rocksdb", dir.path().join("db").to_str().unwrap(), "").unwrap();
    run(&db, ":create pts { id: Int => emb: <F32; 2> }");
    put_line_points(&db, 300);

    // The build thread parks at each fence until the main thread has written.
    let (arrive, arrived) = mpsc::sync_channel::<&'static str>(1);
    let (release, released) = mpsc::sync_channel::<()>(1);
    let released = Mutex::new(released);
    {
        let DbInstance::RocksDb(inner) = &db else {
            unreachable!()
        };
        inner.set_tt_index_build_fence_for_tests(Some(Arc::new(move |at| {
            let stage = match at {
                "hnsw_before_snapshot" => "hnsw_before_snapshot",
                "hnsw_before_reconcile" => "hnsw_before_reconcile",
                _ => return,
            };
            arrive.send(stage).unwrap();
            released
                .lock()
                .unwrap()
                .recv_timeout(Duration::from_secs(60))
                .expect("fence release");
        })));
    }

    std::thread::scope(|s| {
        let build = s.spawn(|| {
            db.run_script(
                "::hnsw create pts:idx { dim: 2, m: 16, dtype: F32, fields: [emb], distance: L2, ef_construction: 50 }",
                BTreeMap::new(),
                ScriptMutability::Mutable,
            )
        });
        let wait = |want: &str| {
            let got = arrived
                .recv_timeout(Duration::from_secs(60))
                .expect("build reached fence");
            assert_eq!(got, want);
            assert!(run(&db, "::indices pts").rows.is_empty());
            assert_eq!(run(&db, "::relations").rows.len(), 1);
        };

        // (a) Before the snapshot: the bulk build must see these.
        wait("hnsw_before_snapshot");
        run(
            &db,
            "?[id, emb] <- [[1000, [1000.0, 0.0]], [10, [2000.0, 0.0]]] :put pts { id => emb }",
        );
        run(&db, "?[id] <- [[20]] :rm pts { id }");
        release.send(()).unwrap();

        // (b) After ingest, before reconcile: Phase D must fold these in,
        // including a row the bulk graph holds with a now-stale vector, a row
        // the bulk graph holds that no longer exists, and a re-insert of a row
        // deleted in window (a).
        wait("hnsw_before_reconcile");
        run(
            &db,
            "?[id, emb] <- [[1001, [1001.0, 0.0]], [30, [3000.0, 0.0]], [20, [4000.0, 0.0]], [1000, [5000.0, 0.0]]] :put pts { id => emb }",
        );
        run(&db, "?[id] <- [[40], [10]] :rm pts { id }");
        release.send(()).unwrap();

        build.join().unwrap().expect("index build failed");
        assert_eq!(run(&db, "::indices pts").rows.len(), 1);
        assert_eq!(run(&db, "::relations").rows.len(), 2);
    });
    {
        let DbInstance::RocksDb(inner) = &db else {
            unreachable!()
        };
        inner.set_tt_index_build_fence_for_tests(None);
    }

    assert_eq!(indexed_ids(&db), base_ids(&db), "index and base diverge");
    for (id, x) in [(1001, 1001.0), (30, 3000.0), (20, 4000.0), (1000, 5000.0)] {
        assert_eq!(
            exact_nearest(&db, x),
            (id, 0.0),
            "id {id} not indexed at {x}"
        );
    }
    // Stale positions must not still resolve to the moved rows.
    for (id, x) in [(30, 30.0), (1000, 1000.0)] {
        assert_ne!(
            exact_nearest(&db, x),
            (id, 0.0),
            "id {id} still indexed at stale {x}"
        );
    }
    // Unmoved bulk-built rows are intact.
    for id in [0, 150, 299] {
        assert_eq!(exact_nearest(&db, id as f64), (id, 0.0));
    }
}

/// Drop + recreate (the "rebuild" path, since cozo has no in-place rebuild): the
/// new index gets a fresh relation id, sees rows added after the drop, and
/// queries correctly.
#[test]
fn drop_and_recreate_index() {
    let dir = tempfile::tempdir().unwrap();
    let db = DbInstance::new("rocksdb", dir.path().join("db").to_str().unwrap(), "").unwrap();
    run(&db, ":create pts { id: Int => emb: <F32; 2> }");
    put_line_points(&db, 200);
    run(
        &db,
        "::hnsw create pts:idx { dim: 2, m: 16, dtype: F32, fields: [emb], distance: L2, ef_construction: 50 }",
    );
    assert_eq!(nearest_ids(&db, 100.0, 1).first().copied(), Some(100));

    run(&db, "::hnsw drop pts:idx");
    // Add points only present for the rebuild.
    run(
        &db,
        "?[id, emb] <- [[300,[300.0,0.0]],[301,[301.0,0.0]]] :put pts { id => emb }",
    );
    run(
        &db,
        "::hnsw create pts:idx { dim: 2, m: 16, dtype: F32, fields: [emb], distance: L2, ef_construction: 50 }",
    );

    assert_eq!(nearest_ids(&db, 100.0, 1).first().copied(), Some(100));
    assert_eq!(
        nearest_ids(&db, 300.0, 1).first().copied(),
        Some(300),
        "rebuilt index missing a row added after the drop"
    );
}

/// Not a correctness test — a measurement harness for the changelog. Builds a
/// large index and reports how long a concurrent read of the same relation
/// takes versus the whole build. Run with:
/// `cargo test --features storage-rocksdb --test hnsw_nonblocking_build -- --ignored --nocapture measure`
#[test]
#[ignore]
fn measure_reader_unblock() {
    let n: i64 = std::env::var("MEASURE_N")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(40000);
    let dir = tempfile::tempdir().unwrap();
    let db = DbInstance::new("rocksdb", dir.path().join("db").to_str().unwrap(), "").unwrap();
    run(&db, ":create pts { id: Int => emb: <F32; 2> }");
    put_line_points(&db, n);

    let done = AtomicBool::new(false);
    let mut max_read_ms = 0f64;
    let mut reads = 0u64;
    let build_elapsed = std::thread::scope(|s| {
        let h = s.spawn(|| {
            let t = Instant::now();
            run(
                &db,
                "::hnsw create pts:idx { dim: 2, m: 16, dtype: F32, fields: [emb], distance: L2, ef_construction: 50 }",
            );
            done.store(true, Ordering::SeqCst);
            t.elapsed().as_secs_f64()
        });
        while !done.load(Ordering::SeqCst) {
            let t = Instant::now();
            let _ = run(&db, "?[id] := *pts{id, emb: _}, id < 10");
            max_read_ms = max_read_ms.max(t.elapsed().as_secs_f64() * 1000.0);
            reads += 1;
        }
        h.join().unwrap()
    });

    println!(
        "MEASURE n={n}: build={build_elapsed:.2}s, {reads} concurrent reads completed during it, \
         slowest concurrent read={max_read_ms:.1}ms"
    );
}

#[test]
fn catalog_identifies_filtered_indexes_without_disclosing_expressions() {
    let dir = tempfile::tempdir().unwrap();
    let db = DbInstance::new("rocksdb", dir.path().join("db").to_str().unwrap(), "").unwrap();
    run(&db, ":create pts { id: Int => emb: <F32; 2> }");
    for (name, extra) in [("all_points", ""), ("eligible", ", filter: id > 857351")] {
        run(&db, &format!("::hnsw create pts:{name} {{ dim: 2, m: 16, dtype: F32, fields: [emb], distance: L2, ef_construction: 50{extra} }}"));
    }
    let indices = run(&db, "::indices pts");
    assert_eq!(indices.rows.len(), 2);
    for row in indices.rows {
        let cozo::DataValue::Json(config) = &row[3] else {
            panic!("missing catalog config")
        };
        assert_eq!(
            config.0["has_filter"].as_bool(),
            Some(row[0].get_str() == Some("eligible"))
        );
        assert!(!config.0.to_string().contains("857351"));
    }
}
