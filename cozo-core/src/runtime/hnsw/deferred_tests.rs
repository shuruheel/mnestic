/*
 * Copyright 2026, The Mnestic Authors.
 *
 * This Source Code Form is subject to the terms of the Mozilla Public License, v. 2.0.
 * If a copy of the MPL was not distributed with this file,
 * You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! Acceptance tests for Mnestic W4 (D6: Optional Deferred HNSW Maintenance).

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Barrier};

use rand::rngs::StdRng;
use rand::{Rng, SeedableRng};

use crate::data::value::DataValue;
use crate::runtime::hnsw::verify::HnswVerifyReport;
use crate::runtime::hnsw::{TestHnswLayoutGuard, HNSW_LAYOUT_V1, HNSW_LAYOUT_V2};
use crate::runtime::transact::SessionTx;
use crate::{DbInstance, ScriptMutability};

fn run(db: &DbInstance, script: &str) -> crate::NamedRows {
    db.run_script(script, Default::default(), ScriptMutability::Mutable)
        .unwrap_or_else(|e| panic!("script failed: {e:?}\n--- script ---\n{script}"))
}

fn run_err(db: &DbInstance, script: &str) -> String {
    db.run_script(script, Default::default(), ScriptMutability::Mutable)
        .expect_err(&format!("expected script to fail:\n{script}"))
        .to_string()
}

fn run_params(
    db: &DbInstance,
    script: &str,
    params: BTreeMap<String, DataValue>,
) -> crate::NamedRows {
    db.run_script(script, params, ScriptMutability::Mutable)
        .unwrap_or_else(|e| panic!("script failed: {e:?}\n--- script ---\n{script}"))
}

fn verify_index(db: &DbInstance, rel: &str, idx: &str) -> HnswVerifyReport {
    match db {
        DbInstance::Mem(inner) => {
            let tx = inner.transact().unwrap();
            let orig = tx.get_relation(rel, false).unwrap();
            let (idx_handle, manifest) = orig.hnsw_indices.get(idx).unwrap();
            let filters = SessionTx::make_hnsw_filters(&orig).unwrap();
            tx.verify_hnsw_index(&orig, idx_handle, manifest, filters.get(idx))
                .unwrap()
        }
        #[cfg(feature = "storage-rocksdb")]
        DbInstance::RocksDb(inner) => {
            let tx = inner.transact().unwrap();
            let orig = tx.get_relation(rel, false).unwrap();
            let (idx_handle, manifest) = orig.hnsw_indices.get(idx).unwrap();
            let filters = SessionTx::make_hnsw_filters(&orig).unwrap();
            tx.verify_hnsw_index(&orig, idx_handle, manifest, filters.get(idx))
                .unwrap()
        }
        _ => panic!("unsupported test engine"),
    }
}

fn index_approx_pending(db: &DbInstance, rel: &str, idx: &str) -> Option<u32> {
    match db {
        DbInstance::Mem(inner) => {
            let tx = inner.transact().unwrap();
            let orig = tx.get_relation(rel, false).unwrap();
            let (idx_handle, _) = orig.hnsw_indices.get(idx).unwrap();
            inner.hnsw_deferred.approx_count(idx_handle.id)
        }
        #[cfg(feature = "storage-rocksdb")]
        DbInstance::RocksDb(inner) => {
            let tx = inner.transact().unwrap();
            let orig = tx.get_relation(rel, false).unwrap();
            let (idx_handle, _) = orig.hnsw_indices.get(idx).unwrap();
            inner.hnsw_deferred.approx_count(idx_handle.id)
        }
        _ => panic!("unsupported test engine"),
    }
}

fn index_manifest(
    db: &DbInstance,
    rel: &str,
    idx: &str,
) -> crate::runtime::hnsw::HnswIndexManifest {
    match db {
        DbInstance::Mem(inner) => {
            let tx = inner.transact().unwrap();
            let orig = tx.get_relation(rel, false).unwrap();
            orig.hnsw_indices.get(idx).unwrap().1.clone()
        }
        #[cfg(feature = "storage-rocksdb")]
        DbInstance::RocksDb(inner) => {
            let tx = inner.transact().unwrap();
            let orig = tx.get_relation(rel, false).unwrap();
            orig.hnsw_indices.get(idx).unwrap().1.clone()
        }
        _ => panic!("unsupported test engine"),
    }
}

fn rand_vec(rng: &mut StdRng, dim: usize) -> Vec<f64> {
    (0..dim).map(|_| rng.gen_range(-1.0..1.0)).collect()
}

fn vec_dv(v: &[f64]) -> DataValue {
    DataValue::List(v.iter().map(|&x| DataValue::from(x)).collect())
}

fn knn_ids(db: &DbInstance, rel: &str, idx: &str, q: &[f64], k: usize, ef: usize) -> Vec<i64> {
    let mut p = BTreeMap::new();
    p.insert("q".to_string(), vec_dv(q));
    let rows = run_params(
        db,
        &format!(
            "q[v] <- [[vec($q)]] ?[id, dist] := q[v], ~{rel}:{idx}{{id | query: v, k: {k}, ef: {ef}, bind_distance: dist}} :order dist, id"
        ),
        p,
    );
    rows.rows.iter().map(|r| r[0].get_int().unwrap()).collect()
}

#[test]
fn deferred_config_parse_and_validation() {
    let db = DbInstance::new("mem", "", Default::default()).unwrap();
    run(&db, ":create t { id: Int => v: <F32; 4> }");

    // pending_cap without deferred_maintenance is rejected
    let err = run_err(
        &db,
        "::hnsw create t:bad1 { dim: 4, dtype: F32, fields: [v], distance: L2, m: 8, ef_construction: 20, pending_cap: 64 }",
    );
    assert!(err.contains("pending_cap"), "unexpected error: {err}");

    // non-boolean deferred_maintenance is rejected
    let err = run_err(
        &db,
        "::hnsw create t:bad2 { dim: 4, dtype: F32, fields: [v], distance: L2, m: 8, ef_construction: 20, deferred_maintenance: 1 }",
    );
    assert!(
        err.contains("deferred_maintenance"),
        "unexpected error: {err}"
    );

    // pending_cap = 0 or > 4096 is rejected
    assert!(run_err(
        &db,
        "::hnsw create t:bad3 { dim: 4, dtype: F32, fields: [v], distance: L2, m: 8, ef_construction: 20, deferred_maintenance: true, pending_cap: 0 }",
    )
    .contains("pending_cap"));
    assert!(run_err(
        &db,
        "::hnsw create t:bad4 { dim: 4, dtype: F32, fields: [v], distance: L2, m: 8, ef_construction: 20, deferred_maintenance: true, pending_cap: 4097 }",
    )
    .contains("pending_cap"));

    // Explicit layout v1 override rejects deferred_maintenance: true
    {
        let _guard = TestHnswLayoutGuard::set(HNSW_LAYOUT_V1);
        let err = run_err(
            &db,
            "::hnsw create t:bad_v1 { dim: 4, dtype: F32, fields: [v], distance: L2, m: 8, ef_construction: 20, deferred_maintenance: true }",
        );
        assert!(err.contains("layout v2"), "unexpected error: {err}");
    }

    // Valid default deferred index selects layout v2 and pending_cap = 512
    run(
        &db,
        "::hnsw create t:ok { dim: 4, dtype: F32, fields: [v], distance: L2, m: 8, ef_construction: 20, deferred_maintenance: true }",
    );
    let m = index_manifest(&db, "t", "ok");
    assert_eq!(m.layout_version, HNSW_LAYOUT_V2);
    assert!(m.deferred_maintenance);
    assert_eq!(m.pending_cap, 512);
}

#[test]
fn deferred_empty_graph_and_all_graph_deleted_bypass_early_returns() {
    let db = DbInstance::new("mem", "", Default::default()).unwrap();
    db.set_hnsw_deferred_upkeep(false);
    run(&db, ":create items { id: Int => v: <F32; 4> }");
    run(
        &db,
        "::hnsw create items:idx { dim: 4, dtype: F32, fields: [v], distance: L2, m: 8, ef_construction: 20, deferred_maintenance: true, pending_cap: 64 }",
    );

    // 1. Insert into completely empty graph (0 graph vertices, all in PENDING) -> bypasses early return #1
    run(
        &db,
        "?[id, v] <- [[1, vec([1.0, 0.0, 0.0, 0.0])], [2, vec([0.0, 1.0, 0.0, 0.0])], [3, vec([0.0, 0.0, 1.0, 0.0])]] :put items { id => v }",
    );
    let rep = verify_index(&db, "items", "idx");
    assert_eq!(rep.layer0_vertices, 0);
    assert_eq!(rep.pending_records, 3);

    assert_eq!(
        knn_ids(&db, "items", "idx", &[1.0, 0.0, 0.0, 0.0], 2, 16)[0],
        1
    );
    assert_eq!(
        knn_ids(&db, "items", "idx", &[0.0, 0.0, 1.0, 0.0], 2, 16)[0],
        3
    );

    // Drain into graph
    let drained = db.drain_hnsw_pending(None).unwrap();
    assert_eq!(drained, 3);
    let rep = verify_index(&db, "items", "idx");
    assert_eq!(rep.layer0_vertices, 3);
    assert_eq!(rep.pending_records, 0);

    // 2. Delete EVERY graph vertex (1, 2, 3) while inserting new pending rows (10, 11)
    //    Graph has 3 vertices (all suppressed!), PENDING has 3 Deletes + 2 Upserts.
    //    Search MUST NOT panic on suppressed entry point and MUST bypass early returns #2 and #3!
    run(&db, "?[id] <- [[1], [2], [3]] :rm items { id }");
    run(
        &db,
        "?[id, v] <- [[10, vec([1.0, 0.0, 0.0, 0.0])], [11, vec([0.0, 1.0, 0.0, 0.0])]] :put items { id => v }",
    );
    let rep = verify_index(&db, "items", "idx");
    assert_eq!(rep.layer0_vertices, 3);
    assert_eq!(rep.pending_records, 5);

    let ids = knn_ids(&db, "items", "idx", &[1.0, 0.0, 0.0, 0.0], 5, 16);
    assert_eq!(ids, vec![10, 11]);

    // Drain deletes-first + upserts -> only 10 and 11 remain
    let drained = db.drain_hnsw_pending(None).unwrap();
    assert_eq!(drained, 5);
    let rep = verify_index(&db, "items", "idx");
    assert_eq!(rep.layer0_vertices, 2);
    assert_eq!(rep.pending_records, 0);
    assert_eq!(
        knn_ids(&db, "items", "idx", &[1.0, 0.0, 0.0, 0.0], 5, 16),
        vec![10, 11]
    );
}

#[test]
fn deferred_suppressed_ep_adjacent_deletes_and_cap_fallback_extend_candidates() {
    let db = DbInstance::new("mem", "", Default::default()).unwrap();
    db.set_hnsw_deferred_upkeep(false);
    let mut rng = StdRng::seed_from_u64(42);
    run(&db, ":create g { id: Int => v: <F32; 8> }");
    // Enable extend_candidates: true and small m=4 so neighbour shrinks + 2-hop extensions exercise suppressed-aware code!
    run(
        &db,
        "::hnsw create g:idx { dim: 8, dtype: F32, fields: [v], distance: Cosine, m: 4, ef_construction: 16, extend_candidates: true, keep_pruned_connections: true, deferred_maintenance: true, pending_cap: 8 }",
    );

    // Seed 20 rows and drain them into the graph.
    let mut vecs: BTreeMap<i64, Vec<f64>> = BTreeMap::new();
    for id in 0..20i64 {
        let v = rand_vec(&mut rng, 8);
        vecs.insert(id, v.clone());
        let mut p = BTreeMap::new();
        p.insert("id".to_string(), DataValue::from(id));
        p.insert("v".to_string(), vec_dv(&v));
        run_params(&db, "?[id, v] <- [[$id, vec($v)]] :put g { id => v }", p);
    }
    db.drain_hnsw_pending(None).unwrap();
    let rep = verify_index(&db, "g", "idx");
    assert_eq!(rep.layer0_vertices, 20);
    assert_eq!(rep.pending_records, 0);

    // Find the current entry point and delete it + 3 adjacent rows (filling half of pending_cap = 8),
    // replace 2 rows, and insert 2 new rows -> fills pending_cap to 8.
    let ep_id = {
        let DbInstance::Mem(inner) = &db else {
            unreachable!()
        };
        let tx = inner.transact().unwrap();
        let orig = tx.get_relation("g", false).unwrap();
        let (idx_handle, _) = orig.hnsw_indices.get("idx").unwrap();
        let (_, _, _, ep_ck) = tx
            .hnsw_find_entry_point_v2(&orig, idx_handle)
            .unwrap()
            .unwrap();
        ep_ck.0[0].get_int().unwrap()
    };

    let mut deleted = BTreeSet::new();
    deleted.insert(ep_id);
    for candidate in 0..20i64 {
        if deleted.len() >= 4 {
            break;
        }
        deleted.insert(candidate);
    }
    for &id in &deleted {
        vecs.remove(&id);
        run(&db, &format!("?[id] <- [[{id}]] :rm g {{ id }}"));
    }

    // Replace 2 surviving graph rows in PENDING
    let replace_ids: Vec<i64> = vecs.keys().copied().take(2).collect();
    for id in replace_ids {
        let v = rand_vec(&mut rng, 8);
        vecs.insert(id, v.clone());
        let mut p = BTreeMap::new();
        p.insert("id".to_string(), DataValue::from(id));
        p.insert("v".to_string(), vec_dv(&v));
        run_params(&db, "?[id, v] <- [[$id, vec($v)]] :put g { id => v }", p);
    }

    // Now insert 15 more rows: the first 2 fill pending_cap=8, the next 13 force
    // synchronous cap-fallback inserts (with extend_candidates: true and neighbour shrinks!)
    // while the entry point and 3 neighbours are pending-deleted in PENDING!
    for id in 20..35i64 {
        let v = rand_vec(&mut rng, 8);
        vecs.insert(id, v.clone());
        let mut p = BTreeMap::new();
        p.insert("id".to_string(), DataValue::from(id));
        p.insert("v".to_string(), vec_dv(&v));
        run_params(&db, "?[id, v] <- [[$id, vec($v)]] :put g { id => v }", p);
    }

    // Verify BEFORE drain: pending count <= 8, verify passes cleanly, 100% self-recall, deleted rows absent
    let rep_before = verify_index(&db, "g", "idx");
    assert!(
        rep_before.pending_records <= 8,
        "pending_records {} > cap 8",
        rep_before.pending_records
    );
    for (&id, v) in &vecs {
        let top = knn_ids(&db, "g", "idx", v, 5, 32);
        assert!(
            top.contains(&id),
            "before drain: self-recall missed id={id}, got {top:?}"
        );
        for &d in &deleted {
            assert!(
                !top.contains(&d),
                "deleted id={d} leaked into search results"
            );
        }
    }

    // Drain everything and verify again
    let drained = db.drain_hnsw_pending(None).unwrap();
    assert_eq!(drained, rep_before.pending_records);
    let rep_after = verify_index(&db, "g", "idx");
    assert_eq!(rep_after.pending_records, 0);
    assert_eq!(rep_after.layer0_vertices, vecs.len());
    assert_eq!(rep_after.bottom_layer_orphans, 0);
    assert_eq!(rep_after.unreachable_from_ep, 0);
}

#[test]
fn deferred_multi_vector_partial_filter_and_in_tx_ryw() {
    let db = DbInstance::new("mem", "", Default::default()).unwrap();
    db.set_hnsw_deferred_upkeep(false);

    // 1. Multi-vector list fields: reorder, shorten, empty
    run(&db, ":create mv { id: Int => vs: [<F32; 4>] }");
    run(
        &db,
        "::hnsw create mv:idx { dim: 4, dtype: F32, fields: [vs], distance: L2, m: 8, ef_construction: 20, deferred_maintenance: true, pending_cap: 32 }",
    );
    run(
        &db,
        "?[id, vs] <- [[1, [vec([1.0,0.0,0.0,0.0]), vec([0.0,1.0,0.0,0.0]), vec([0.0,0.0,1.0,0.0])]]] :put mv { id => vs }",
    );
    db.drain_hnsw_pending(None).unwrap();
    assert_eq!(verify_index(&db, "mv", "idx").layer0_vertices, 3);

    // Shorten list to 1 vector [0, 0, 0, 1] -> old sub-indices 0,1,2 MUST be suppressed immediately!
    run(
        &db,
        "?[id, vs] <- [[1, [vec([0.0,0.0,0.0,1.0])]]] :put mv { id => vs }",
    );
    let mut p = BTreeMap::new();
    p.insert("q".to_string(), vec_dv(&[0.0, 0.0, 0.0, 1.0]));
    let res = run_params(
        &db,
        "q[v] <- [[vec($q)]] ?[id, dist] := q[v], ~mv:idx{id | query: v, k: 5, ef: 16, bind_distance: dist}",
        p,
    );
    assert_eq!(res.rows.len(), 1);
    assert!(res.rows[0][1].get_float().unwrap() < 1e-6);
    verify_index(&db, "mv", "idx");

    db.drain_hnsw_pending(None).unwrap();
    assert_eq!(verify_index(&db, "mv", "idx").layer0_vertices, 1);

    // Empty list -> becomes Delete in PENDING -> search returns empty
    run(&db, "?[id, vs] <- [[1, []]] :put mv { id => vs }");
    assert!(knn_ids(&db, "mv", "idx", &[0.0, 0.0, 0.0, 1.0], 5, 16).is_empty());
    db.drain_hnsw_pending(None).unwrap();
    assert_eq!(verify_index(&db, "mv", "idx").layer0_vertices, 0);

    // 2. Partial index (`index_filter`) + `:rm` of non-matching row consumes 0 pending slots
    run(
        &db,
        ":create pf { id: Int => active: Bool, tag: String, v: <F32; 4> }",
    );
    run(
        &db,
        "::hnsw create pf:idx { dim: 4, dtype: F32, fields: [v], distance: L2, m: 8, ef_construction: 20, filter: active == true, deferred_maintenance: true, pending_cap: 32 }",
    );
    // Insert inactive row -> should NOT consume a pending slot
    run(
        &db,
        "?[id, active, tag, v] <- [[1, false, 'a', vec([1.0,0.0,0.0,0.0])]] :put pf { id => active, tag, v }",
    );
    assert_eq!(verify_index(&db, "pf", "idx").pending_records, 0);
    // :rm of inactive row -> consumes ZERO pending slots (Minor #10)
    run(&db, "?[id] <- [[1]] :rm pf { id }");
    assert_eq!(verify_index(&db, "pf", "idx").pending_records, 0);

    // Row enters filter, then leaves filter before drain
    run(
        &db,
        "?[id, active, tag, v] <- [[2, true, 'x', vec([1.0,0.0,0.0,0.0])], [3, true, 'y', vec([0.0,1.0,0.0,0.0])]] :put pf { id => active, tag, v }",
    );
    assert_eq!(verify_index(&db, "pf", "idx").pending_records, 2);
    assert_eq!(
        knn_ids(&db, "pf", "idx", &[1.0, 0.0, 0.0, 0.0], 5, 16),
        vec![2, 3]
    );

    // Query-time filter combined with partial index
    let res = run(
        &db,
        "q[v] <- [[vec([1.0, 0.0, 0.0, 0.0])]] ?[id] := q[v], ~pf:idx{id, tag | query: v, k: 2, ef: 16, filter: tag == 'y'}",
    );
    assert_eq!(res.rows.len(), 1);
    assert_eq!(res.rows[0][0].get_int().unwrap(), 3);

    // Row 2 leaves filter before drain -> overwritten in PENDING as Delete
    run(
        &db,
        "?[id, active, tag, v] <- [[2, false, 'x', vec([1.0,0.0,0.0,0.0])]] :put pf { id => active, tag, v }",
    );
    assert_eq!(
        knn_ids(&db, "pf", "idx", &[1.0, 0.0, 0.0, 0.0], 5, 16),
        vec![3]
    );
    verify_index(&db, "pf", "idx");
    db.drain_hnsw_pending(None).unwrap();
    assert_eq!(verify_index(&db, "pf", "idx").layer0_vertices, 1);

    // 3. Multi-statement transaction in-tx read-your-writes & abort rollback of approx_pending
    let approx_before = index_approx_pending(&db, "pf", "idx").unwrap_or(0);
    {
        let tx = db.multi_transaction(true);
        tx.run_script(
            "?[id, active, tag, v] <- [[100, true, 'z', vec([0.0,0.0,1.0,0.0])]] :put pf { id => active, tag, v }",
            Default::default(),
        )
        .unwrap();
        let in_tx = tx
            .run_script(
                "q[v] <- [[vec([0.0,0.0,1.0,0.0])]] ?[id] := q[v], ~pf:idx{id | query: v, k: 1, ef: 16}",
                Default::default(),
            )
            .unwrap();
        assert_eq!(in_tx.rows[0][0].get_int().unwrap(), 100);
        // Abort transaction -> reserved slot MUST roll back!
        tx.abort().unwrap();
    }
    assert_eq!(
        index_approx_pending(&db, "pf", "idx").unwrap_or(0),
        approx_before,
        "aborted tx leaked approx_pending slot"
    );
    assert_eq!(
        knn_ids(&db, "pf", "idx", &[0.0, 0.0, 1.0, 0.0], 5, 16),
        vec![3]
    );
}

#[test]
fn deferred_txtime_as_of_and_reindex() {
    let db = DbInstance::new("mem", "", Default::default()).unwrap();
    db.set_hnsw_deferred_upkeep(false);

    run(&db, ":create docs { id: Int, tt: TxTime => v: <F32; 4> }");
    // Pre-populate 3 rows BEFORE creating deferred HNSW index (tests online/shadow build publishes with 0 pending)
    run(
        &db,
        "?[id, v] <- [[1, vec([1.0,0.0,0.0,0.0])], [2, vec([0.0,1.0,0.0,0.0])], [3, vec([0.0,0.0,1.0,0.0])]] :put docs { id => v }",
    );
    run(
        &db,
        "::hnsw create docs:idx { dim: 4, dtype: F32, fields: [v], distance: L2, m: 8, ef_construction: 20, deferred_maintenance: true, pending_cap: 32 }",
    );
    let rep = verify_index(&db, "docs", "idx");
    assert_eq!(rep.layer0_vertices, 3);
    assert_eq!(rep.pending_records, 0);

    // Helper to read current max tt for id=10 (including retracted versions)
    let max_tt = || -> i64 {
        let history = run(&db, "::history docs [[10]]");
        let tt_col = history.headers.iter().position(|h| h == "tt").unwrap();
        history
            .rows
            .iter()
            .map(|row| row[tt_col].get_int().unwrap())
            .max()
            .expect("docs[[10]] should have at least one version")
    };

    // Commit v1 for id=10 at t1 (deferred, not drained)
    run(
        &db,
        "?[id, v] <- [[10, vec([0.0,0.0,0.0,1.0])]] :put docs { id => v }",
    );
    let t1 = max_tt();
    assert_eq!(verify_index(&db, "docs", "idx").pending_records, 1);

    // Replace id=10 with v2 at t2 (still deferred)
    run(
        &db,
        "?[id, v] <- [[10, vec([0.5,0.5,0.5,0.5])]] :put docs { id => v }",
    );
    let t2 = max_tt();
    assert!(t2 > t1);
    assert_eq!(verify_index(&db, "docs", "idx").pending_records, 1);

    // Drain between t2 and t3!
    assert_eq!(db.drain_hnsw_pending(None).unwrap(), 1);
    assert_eq!(verify_index(&db, "docs", "idx").pending_records, 0);

    // Retract id=10 at t3 (deferred)
    run(&db, "?[id] <- [[10]] :rm docs { id }");
    let t3 = max_tt();
    assert!(t3 > t2);
    assert_eq!(verify_index(&db, "docs", "idx").pending_records, 1);

    // Verify :as_of(t1), :as_of(t2), :as_of(t3), and current-belief!
    let as_of_t1 = run(
        &db,
        &format!(
            "q[v] <- [[vec([0.0,0.0,0.0,1.0])]] ?[id, dist] := q[v], ~docs:idx{{id | query: v, k: 1, ef: 16, bind_distance: dist}} :as_of {t1}"
        ),
    );
    assert_eq!(as_of_t1.rows[0][0].get_int().unwrap(), 10);
    assert!(as_of_t1.rows[0][1].get_float().unwrap() < 1e-6);

    let as_of_t2 = run(
        &db,
        &format!(
            "q[v] <- [[vec([0.5,0.5,0.5,0.5])]] ?[id, dist] := q[v], ~docs:idx{{id | query: v, k: 1, ef: 16, bind_distance: dist}} :as_of {t2}"
        ),
    );
    assert_eq!(as_of_t2.rows[0][0].get_int().unwrap(), 10);
    assert!(as_of_t2.rows[0][1].get_float().unwrap() < 1e-6);

    let as_of_t3 = run(
        &db,
        &format!(
            "q[v] <- [[vec([0.5,0.5,0.5,0.5])]] ?[id] := q[v], ~docs:idx{{id | query: v, k: 10, ef: 16}} :as_of {t3}"
        ),
    );
    assert!(as_of_t3.rows.iter().all(|r| r[0].get_int().unwrap() != 10));

    let current = knn_ids(&db, "docs", "idx", &[0.5, 0.5, 0.5, 0.5], 10, 16);
    assert!(!current.contains(&10));

    // Drain retract and verify
    assert_eq!(db.drain_hnsw_pending(None).unwrap(), 1);
    let rep = verify_index(&db, "docs", "idx");
    assert_eq!(rep.pending_records, 0);
    assert_eq!(rep.layer0_vertices, 3);

    // Test ::reindex on a plain relation with active PENDING rows
    run(&db, ":create r { id: Int => v: <F32; 4> }");
    run(
        &db,
        "::hnsw create r:idx { dim: 4, dtype: F32, fields: [v], distance: L2, m: 8, ef_construction: 20, deferred_maintenance: true, pending_cap: 16 }",
    );
    run(
        &db,
        "?[id, v] <- [[1, vec([1.0,0.0,0.0,0.0])], [2, vec([0.0,1.0,0.0,0.0])], [3, vec([0.0,0.0,1.0,0.0])]] :put r { id => v }",
    );
    assert_eq!(verify_index(&db, "r", "idx").pending_records, 3);
    assert_eq!(index_approx_pending(&db, "r", "idx"), Some(3));

    run(&db, "::reindex r");
    let rep = verify_index(&db, "r", "idx");
    assert_eq!(rep.pending_records, 0);
    assert_eq!(rep.layer0_vertices, 3);
    assert_eq!(index_approx_pending(&db, "r", "idx"), Some(0));
    let m = index_manifest(&db, "r", "idx");
    assert!(m.deferred_maintenance);
    assert_eq!(m.pending_cap, 16);
}

#[test]
fn deferred_auto_upkeep_triggers_at_half_cap() {
    let db = DbInstance::new("mem", "", Default::default()).unwrap();
    // Automatic upkeep ON by default
    run(&db, ":create auto_t { id: Int => v: <F32; 4> }");
    run(
        &db,
        "::hnsw create auto_t:idx { dim: 4, dtype: F32, fields: [v], distance: L2, m: 8, ef_construction: 20, deferred_maintenance: true, pending_cap: 12 }",
    );
    // drain_trigger = 12 / 2 = 6. Insert 5 rows -> stays pending; 6th row triggers automatic drain!
    for id in 0..5i64 {
        run(
            &db,
            &format!(
                "?[id, v] <- [[{id}, vec([{}.0, 1.0, 0.0, 0.0])]] :put auto_t {{ id => v }}",
                id + 1
            ),
        );
    }
    assert_eq!(verify_index(&db, "auto_t", "idx").pending_records, 5);
    run(
        &db,
        "?[id, v] <- [[5, vec([6.0, 1.0, 0.0, 0.0])]] :put auto_t { id => v }",
    );
    let rep = verify_index(&db, "auto_t", "idx");
    assert_eq!(rep.pending_records, 0);
    assert_eq!(rep.layer0_vertices, 6);
}

#[cfg(feature = "storage-rocksdb")]
#[test]
fn deferred_rocksdb_reopen_and_concurrent_writers_plain_and_txtime() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().to_str().unwrap().to_string();

    // 1. Reopen RocksDB with non-empty PENDING -> lazy counter seed + search + drain
    {
        let db = DbInstance::new("rocksdb", &path, Default::default()).unwrap();
        db.set_hnsw_deferred_upkeep(false);
        run(&db, ":create persist_t { id: Int => v: <F32; 4> }");
        run(
            &db,
            "::hnsw create persist_t:idx { dim: 4, dtype: F32, fields: [v], distance: L2, m: 8, ef_construction: 20, deferred_maintenance: true, pending_cap: 16 }",
        );
        run(
            &db,
            "?[id, v] <- [[1, vec([1.0,0.0,0.0,0.0])], [2, vec([0.0,1.0,0.0,0.0])], [3, vec([0.0,0.0,1.0,0.0])]] :put persist_t { id => v }",
        );
        assert_eq!(verify_index(&db, "persist_t", "idx").pending_records, 3);
    }
    {
        let db = DbInstance::new("rocksdb", &path, Default::default()).unwrap();
        db.set_hnsw_deferred_upkeep(false);
        // Immediate search before any write finds all 3 pending rows
        assert_eq!(
            knn_ids(&db, "persist_t", "idx", &[0.0, 1.0, 0.0, 0.0], 1, 16),
            vec![2]
        );
        // Writing row 4 triggers lazy init (sees 3) + reserves 1 -> approx_pending == 4
        run(
            &db,
            "?[id, v] <- [[4, vec([0.0,0.0,0.0,1.0])]] :put persist_t { id => v }",
        );
        assert_eq!(index_approx_pending(&db, "persist_t", "idx"), Some(4));
        assert_eq!(db.drain_hnsw_pending(None).unwrap(), 4);
        assert_eq!(index_approx_pending(&db, "persist_t", "idx"), Some(0));
        let rep = verify_index(&db, "persist_t", "idx");
        assert_eq!(rep.pending_records, 0);
        assert_eq!(rep.layer0_vertices, 4);
    }

    // 2. Plain relation: 4 writer threads + concurrent drain
    let dir2 = tempfile::tempdir().unwrap();
    let db = Arc::new(
        DbInstance::new("rocksdb", dir2.path().to_str().unwrap(), Default::default()).unwrap(),
    );
    run(&db, ":create conc_p { id: Int => v: <F32; 8> }");
    run(
        &db,
        "::hnsw create conc_p:idx { dim: 8, dtype: F32, fields: [v], distance: Cosine, m: 8, ef_construction: 20, deferred_maintenance: true, pending_cap: 16 }",
    );
    let barrier = Arc::new(Barrier::new(5));
    let mut handles = Vec::new();
    for tid in 0..4usize {
        let db_c = db.clone();
        let b = barrier.clone();
        handles.push(std::thread::spawn(move || {
            let mut rng = StdRng::seed_from_u64(100 + tid as u64);
            b.wait();
            for step in 0..20i64 {
                let id = (tid as i64) * 100 + step;
                let v = rand_vec(&mut rng, 8);
                let mut p = BTreeMap::new();
                p.insert("id".to_string(), DataValue::from(id));
                p.insert("v".to_string(), vec_dv(&v));
                let _ = db_c.run_script(
                    "?[id, v] <- [[$id, vec($v)]] :put conc_p { id => v }",
                    p,
                    ScriptMutability::Mutable,
                );
                if step % 5 == 4 {
                    let _ = db_c.run_script(
                        &format!("?[id] <- [[{}]] :rm conc_p {{ id }}", id - 1),
                        Default::default(),
                        ScriptMutability::Mutable,
                    );
                }
            }
        }));
    }
    {
        let db_c = db.clone();
        let b = barrier.clone();
        handles.push(std::thread::spawn(move || {
            b.wait();
            for _ in 0..10 {
                let _ = db_c.drain_hnsw_pending(Some(16));
                std::thread::sleep(std::time::Duration::from_millis(2));
            }
        }));
    }
    for h in handles {
        h.join().unwrap();
    }
    db.drain_hnsw_pending(None).unwrap();
    let rep = verify_index(&db, "conc_p", "idx");
    assert_eq!(rep.pending_records, 0);
    assert_eq!(rep.bottom_layer_orphans, 0);

    // 3. TxTime relation: 3 concurrent committers + concurrent drain
    run(
        &db,
        ":create conc_tt { id: Int, tt: TxTime => v: <F32; 8> }",
    );
    run(
        &db,
        "::hnsw create conc_tt:idx { dim: 8, dtype: F32, fields: [v], distance: Cosine, m: 8, ef_construction: 20, deferred_maintenance: true, pending_cap: 16 }",
    );
    let barrier2 = Arc::new(Barrier::new(4));
    let mut handles2 = Vec::new();
    for tid in 0..3usize {
        let db_c = db.clone();
        let b = barrier2.clone();
        handles2.push(std::thread::spawn(move || {
            let mut rng = StdRng::seed_from_u64(200 + tid as u64);
            b.wait();
            for step in 0..20i64 {
                let id = (tid as i64) * 100 + step;
                let v = rand_vec(&mut rng, 8);
                let mut p = BTreeMap::new();
                p.insert("id".to_string(), DataValue::from(id));
                p.insert("v".to_string(), vec_dv(&v));
                db_c.run_script(
                    "?[id, v] <- [[$id, vec($v)]] :put conc_tt { id => v }",
                    p,
                    ScriptMutability::Mutable,
                )
                .unwrap();
            }
        }));
    }
    {
        let db_c = db.clone();
        let b = barrier2.clone();
        handles2.push(std::thread::spawn(move || {
            b.wait();
            for _ in 0..10 {
                let _ = db_c.drain_hnsw_pending(Some(16));
                std::thread::sleep(std::time::Duration::from_millis(2));
            }
        }));
    }
    for h in handles2 {
        h.join().unwrap();
    }
    db.drain_hnsw_pending(None).unwrap();
    let rep_tt = verify_index(&db, "conc_tt", "idx");
    assert_eq!(rep_tt.pending_records, 0);
    assert_eq!(rep_tt.layer0_vertices, 60);
    assert_eq!(rep_tt.bottom_layer_orphans, 0);
}
