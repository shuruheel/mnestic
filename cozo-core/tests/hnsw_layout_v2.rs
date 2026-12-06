/*
 * Copyright 2026, The Mnestic Authors.
 *
 * This Source Code Form is subject to the terms of the Mozilla Public License, v. 2.0.
 * If a copy of the MPL was not distributed with this file,
 * You can obtain one at https://mozilla.org/MPL/2.0/.
 */

use cozo::{DataValue, DbInstance, NamedRows, ScriptMutability, Vector};
use std::collections::BTreeMap;
#[cfg(feature = "storage-rocksdb")]
use std::sync::{Arc, Barrier};

fn run(db: &DbInstance, script: &str) -> NamedRows {
    db.run_script(script, Default::default(), ScriptMutability::Mutable)
        .unwrap_or_else(|e| panic!("script failed: {e:?}\n--- script ---\n{script}"))
}

fn run_params(db: &DbInstance, script: &str, params: BTreeMap<String, DataValue>) -> NamedRows {
    db.run_script(script, params, ScriptMutability::Mutable)
        .unwrap_or_else(|e| panic!("script failed: {e:?}\n--- script ---\n{script}"))
}

fn unit_vec(seed: u64, dim: usize) -> DataValue {
    let mut s = seed.wrapping_add(0x9E37_79B9_7F4A_7C15);
    let mut v = Vec::with_capacity(dim);
    let mut norm_sq = 0.0f64;
    for _ in 0..dim {
        s ^= s << 13;
        s ^= s >> 7;
        s ^= s << 17;
        let x = ((s as f64) / (u64::MAX as f64)) * 2.0 - 1.0;
        norm_sq += x * x;
        v.push(x as f32);
    }
    let norm = norm_sq.sqrt().max(1e-12);
    for x in &mut v {
        *x = (*x as f64 / norm) as f32;
    }
    DataValue::Vec(Vector::F32(ndarray::Array1::from(v)))
}

#[test]
fn v2_as_of_and_filtered_exact_fallback_match_v1() {
    let db = DbInstance::new("mem", "", "").unwrap();
    run(
        &db,
        ":create events { id: Int, at: TxTime => tag: String, emb: <F32; 8> }",
    );
    run(
        &db,
        "::hnsw create events:idx { fields: [emb], dim: 8, m: 8, dtype: F32, \
         distance: Cosine, ef_construction: 32 }",
    );
    // Upgrade to v2 via ::reindex.
    run(&db, "::reindex events");

    let mut p1 = BTreeMap::new();
    p1.insert(
        "rows".into(),
        DataValue::List(
            (0..20i64)
                .map(|id| {
                    DataValue::List(vec![
                        DataValue::from(id),
                        DataValue::from(if id < 3 { "rare" } else { "common" }),
                        unit_vec(id as u64 + 1, 8),
                    ])
                })
                .collect(),
        ),
    );
    run_params(
        &db,
        "?[id, tag, emb] <- $rows :put events { id => tag, emb }",
        p1,
    );

    let t1 = run(&db, "?[ts] := ts = to_int(now() * 1000000)").rows[0][0].clone();
    std::thread::sleep(std::time::Duration::from_millis(5));

    // Overwrite id=0's vector after t1.
    let mut p2 = BTreeMap::new();
    p2.insert("v".into(), unit_vec(9999, 8));
    run_params(
        &db,
        "?[id, tag, emb] <- [[0, 'rare', $v]] :put events { id => tag, emb }",
        p2,
    );

    // Filtered query matching only "rare" (3 rows) triggers filtered exact fallback cleanly on v2.
    let mut pq = BTreeMap::new();
    pq.insert("q".into(), unit_vec(2, 8));
    let rare = run_params(
        &db,
        "?[id] := ~events:idx{id, tag | query: $q, k: 3, ef: 16, filter: tag == 'rare'}",
        pq.clone(),
    );
    assert_eq!(rare.rows.len(), 3);

    // :as_of t1 must still see id=0's original vector (unit_vec(1, 8)).
    let mut p_asof = BTreeMap::new();
    p_asof.insert("q".into(), unit_vec(1, 8));
    p_asof.insert("ts".into(), t1);
    let hist = run_params(
        &db,
        "?[id, d] := ~events:idx{id | query: $q, k: 1, ef: 16, bind_distance: d} :as_of $ts",
        p_asof,
    );
    assert_eq!(hist.rows[0][0].get_int(), Some(0));
    assert!(hist.rows[0][1].get_float().unwrap() < 1e-5);
}

#[cfg(feature = "storage-rocksdb")]
#[test]
fn v2_rocksdb_reopen_persistence_and_reindex_upgrade() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("v2_persist.rocks");
    let path_str = path.to_str().unwrap();

    // 1. Create v1 index, populate, then upgrade via ::reindex -> v2.
    {
        let db = DbInstance::new("rocksdb", path_str, "").unwrap();
        run(&db, ":create docs { id: Int => emb: <F32; 16> }");
        run(
            &db,
            "::hnsw create docs:idx { fields: [emb], dim: 16, m: 8, dtype: F32, \
             distance: Cosine, ef_construction: 32, layout: 1 }",
        );
        let mut params = BTreeMap::new();
        params.insert(
            "rows".into(),
            DataValue::List(
                (0..50i64)
                    .map(|id| {
                        DataValue::List(vec![DataValue::from(id), unit_vec(id as u64 + 10, 16)])
                    })
                    .collect(),
            ),
        );
        run_params(&db, "?[id, emb] <- $rows :put docs { id => emb }", params);

        let before = run(&db, "::indices docs");
        let meta_before = match &before.rows[0][3] {
            DataValue::Json(j) => j.0.clone(),
            other => panic!("expected json, got {other:?}"),
        };
        assert_eq!(meta_before["layout_version"].as_u64(), Some(1));

        run(&db, "::reindex docs");

        let after = run(&db, "::indices docs");
        let meta_after = match &after.rows[0][3] {
            DataValue::Json(j) => j.0.clone(),
            other => panic!("expected json, got {other:?}"),
        };
        assert_eq!(meta_after["layout_version"].as_u64(), Some(2));

        // Incremental writes after upgrade.
        let mut p2 = BTreeMap::new();
        p2.insert(
            "rows".into(),
            DataValue::List(
                (50..70i64)
                    .map(|id| {
                        DataValue::List(vec![DataValue::from(id), unit_vec(id as u64 + 10, 16)])
                    })
                    .collect(),
            ),
        );
        run_params(&db, "?[id, emb] <- $rows :put docs { id => emb }", p2);
        run(&db, "?[id] <- [[0], [1], [2], [3], [4]] :rm docs { id }");
    }

    // 2. Reopen RocksDB and verify layout_version == 2 and self-recall on surviving rows.
    {
        let db = DbInstance::new("rocksdb", path_str, "").unwrap();
        let indices = run(&db, "::indices docs");
        let meta = match &indices.rows[0][3] {
            DataValue::Json(j) => j.0.clone(),
            other => panic!("expected json, got {other:?}"),
        };
        assert_eq!(meta["layout_version"].as_u64(), Some(2));

        for id in [5i64, 25, 49, 55, 69] {
            let mut pq = BTreeMap::new();
            pq.insert("q".into(), unit_vec(id as u64 + 10, 16));
            let res = run_params(&db, "?[id] := ~docs:idx{id | query: $q, k: 1, ef: 32}", pq);
            assert_eq!(res.rows[0][0].get_int(), Some(id));
        }
    }
}

#[cfg(feature = "storage-rocksdb")]
#[test]
fn v2_rocksdb_plain_concurrent_writers_no_deadlock_or_corruption() {
    let dir = tempfile::tempdir().unwrap();
    let db = Arc::new(
        DbInstance::new(
            "rocksdb",
            dir.path().join("plain_conc.rocks").to_str().unwrap(),
            "",
        )
        .unwrap(),
    );
    run(&db, ":create pts { id: Int => emb: <F32; 8> }");
    run(
        &db,
        "::hnsw create pts:idx { fields: [emb], dim: 8, m: 4, dtype: F32, \
         distance: Cosine, ef_construction: 24 }",
    );
    run(&db, "::reindex pts");

    // Seed 20 initial rows so neighbours are full (m_max0 = 8) and shrinks trigger.
    let mut p0 = BTreeMap::new();
    p0.insert(
        "rows".into(),
        DataValue::List(
            (0..20i64)
                .map(|id| DataValue::List(vec![DataValue::from(id), unit_vec(id as u64 + 1, 8)]))
                .collect(),
        ),
    );
    run_params(&db, "?[id, emb] <- $rows :put pts { id => emb }", p0);

    // 4 threads concurrently inserting + deleting overlapping neighbourhoods;
    // canonical key-order locking must prevent AB-BA deadlocks, and conflicts
    // must retry cleanly without corrupting the graph.
    let barrier = Arc::new(Barrier::new(4));
    let mut handles = Vec::new();
    for tid in 0..4i64 {
        let db = Arc::clone(&db);
        let barrier = Arc::clone(&barrier);
        handles.push(std::thread::spawn(move || {
            barrier.wait();
            for step in 0..15i64 {
                let id = 100 + tid * 100 + step;
                let mut params = BTreeMap::new();
                params.insert("id".into(), DataValue::from(id));
                params.insert("v".into(), unit_vec((id as u64) * 7 + 3, 8));
                // Retry on expected pessimistic write-write conflict.
                let mut ok = false;
                for _ in 0..20 {
                    match db.run_script(
                        "?[id, emb] <- [[$id, $v]] :put pts { id => emb }",
                        params.clone(),
                        ScriptMutability::Mutable,
                    ) {
                        Ok(_) => {
                            ok = true;
                            break;
                        }
                        Err(_) => std::thread::yield_now(),
                    }
                }
                assert!(
                    ok,
                    "writer {tid} step {step} failed to commit after retries"
                );

                // Occasionally delete an earlier row from this thread to race with concurrent inserts.
                if step >= 5 && step % 3 == 0 {
                    let del_id = 100 + tid * 100 + (step - 5);
                    let mut dp = BTreeMap::new();
                    dp.insert("id".into(), DataValue::from(del_id));
                    for _ in 0..20 {
                        if db
                            .run_script(
                                "?[id] <- [[$id]] :rm pts { id }",
                                dp.clone(),
                                ScriptMutability::Mutable,
                            )
                            .is_ok()
                        {
                            break;
                        }
                        std::thread::yield_now();
                    }
                }
            }
        }));
    }
    for h in handles {
        h.join().unwrap();
    }

    // Verify all surviving rows are queryable with 100% self-recall.
    let all = run(&db, "?[id, emb] := *pts{id, emb}");
    assert!(all.rows.len() >= 60);
    for row in &all.rows {
        let id = row[0].get_int().unwrap();
        let mut pq = BTreeMap::new();
        pq.insert("q".into(), row[1].clone());
        let res = run_params(&db, "?[id] := ~pts:idx{id | query: $q, k: 1, ef: 32}", pq);
        assert_eq!(res.rows[0][0].get_int(), Some(id));
    }
}

#[cfg(feature = "storage-rocksdb")]
#[test]
fn v2_rocksdb_txtime_concurrent_writers_and_online_reindex_upgrade() {
    let dir = tempfile::tempdir().unwrap();
    let db = Arc::new(
        DbInstance::new(
            "rocksdb",
            dir.path().join("tt_conc.rocks").to_str().unwrap(),
            "",
        )
        .unwrap(),
    );
    run(&db, ":create tt { id: Int, at: TxTime => emb: <F32; 16> }");
    run(
        &db,
        "::hnsw create tt:idx { fields: [emb], dim: 16, m: 6, dtype: F32, \
         distance: Cosine, ef_construction: 32 }",
    );
    // Start with 40 rows on v1.
    let mut p0 = BTreeMap::new();
    p0.insert(
        "rows".into(),
        DataValue::List(
            (0..40i64)
                .map(|id| DataValue::List(vec![DataValue::from(id), unit_vec(id as u64 + 1, 16)]))
                .collect(),
        ),
    );
    run_params(&db, "?[id, emb] <- $rows :put tt { id => emb }", p0);

    // Run online ::reindex (v1 -> v2) concurrently with 3 txtime writers.
    let barrier = Arc::new(Barrier::new(4));
    let mut handles = Vec::new();
    {
        let db = Arc::clone(&db);
        let barrier = Arc::clone(&barrier);
        handles.push(std::thread::spawn(move || {
            barrier.wait();
            run(&db, "::reindex tt");
        }));
    }
    for tid in 0..3i64 {
        let db = Arc::clone(&db);
        let barrier = Arc::clone(&barrier);
        handles.push(std::thread::spawn(move || {
            barrier.wait();
            for step in 0..15i64 {
                let id = 100 + tid * 50 + step;
                let mut params = BTreeMap::new();
                params.insert("id".into(), DataValue::from(id));
                params.insert("v".into(), unit_vec((id as u64) * 13 + 5, 16));
                run_params(
                    &db,
                    "?[id, emb] <- [[$id, $v]] :put tt { id => emb }",
                    params,
                );
            }
        }));
    }
    for h in handles {
        h.join().unwrap();
    }

    // Confirm upgraded to layout_version == 2 and all 85 rows have 100% self-recall.
    let indices = run(&db, "::indices tt");
    let meta = match &indices.rows[0][3] {
        DataValue::Json(j) => j.0.clone(),
        other => panic!("expected json, got {other:?}"),
    };
    assert_eq!(meta["layout_version"].as_u64(), Some(2));

    let all = run(&db, "?[id, emb] := *tt{id, emb}");
    assert_eq!(all.rows.len(), 85);
    for row in &all.rows {
        let id = row[0].get_int().unwrap();
        let mut pq = BTreeMap::new();
        pq.insert("q".into(), row[1].clone());
        let res = run_params(&db, "?[id] := ~tt:idx{id | query: $q, k: 1, ef: 48}", pq);
        assert_eq!(res.rows[0][0].get_int(), Some(id));
    }
}
