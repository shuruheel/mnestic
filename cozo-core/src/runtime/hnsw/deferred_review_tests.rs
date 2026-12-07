/*
 * Copyright 2026, The Mnestic Authors.
 *
 * This Source Code Form is subject to the terms of the Mozilla Public License, v. 2.0.
 * If a copy of the MPL was not distributed with this file,
 * You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! W4 review probes (branch `review/w4-failing-tests`, 5dbd6bd2): committed
//! rows that the suppressed-vertex design (spec v2 §3.4) left unreachable.
//! Each runs on every test engine (mem, SQLite, and RocksDB when built).

use std::collections::BTreeMap;

use rand::rngs::StdRng;
use rand::{Rng, SeedableRng};

use super::deferred_invariant_tests::{check, check_connected, engines, knn_ids, run, vec_dv};
use crate::data::value::DataValue;
use crate::ScriptMutability;

/// Cap fallback, delete variant: the only graph vertex is deleted while the
/// cap is full, then the next insert goes synchronous. Under spec v2 the
/// insert found no live neighbour, wrote the new vertex with no edges and
/// left the suppressed vertex as the entry point, so the committed row was in
/// neither PENDING nor the reachable graph.
#[test]
fn review_cap_fallback_insert_behind_suppressed_entry_point_is_found() {
    for (name, db, _dir) in engines() {
        db.set_hnsw_deferred_upkeep(false);
        let mut misses = 0;
        let trials = 20;
        for t in 0..trials {
            let rel = format!("cf{t}");
            run(&db, &format!(":create {rel} {{ id: Int => v: <F32; 4> }}"));
            run(
                &db,
                &format!("::hnsw create {rel}:idx {{ dim: 4, dtype: F32, fields: [v], distance: L2, m: 32, ef_construction: 20, deferred_maintenance: true, pending_cap: 1 }}"),
            );
            run(
                &db,
                &format!("?[id, v] <- [[1, vec([1.0, 0.0, 0.0, 0.0])]] :put {rel} {{ id => v }}"),
            );
            db.drain_hnsw_pending(None).unwrap();
            run(
                &db,
                &format!("?[id, v] <- [[3, vec([0.0, 0.0, 1.0, 0.0])]] :put {rel} {{ id => v }}"),
            );
            run(&db, &format!("?[id] <- [[1]] :rm {rel} {{ id }}"));
            // At the cap: synchronous insert.
            run(
                &db,
                &format!("?[id, v] <- [[2, vec([0.0, 1.0, 0.0, 0.0])]] :put {rel} {{ id => v }}"),
            );
            let ids = knn_ids(&db, &rel, "idx", &[0.0, 1.0, 0.0, 0.0], 5, 16);
            if ids != vec![2, 3] {
                misses += 1;
            }
            check(&db, &rel, "idx", name);
        }
        assert_eq!(
            misses, 0,
            "{name}: committed row 2 missing from search in {misses}/{trials} trials"
        );
    }
}

/// Cap fallback, replace variant: every graph row is re-embedded (filling
/// the cap), then a new row goes synchronous.
#[test]
fn review_cap_fallback_insert_when_all_graph_rows_replaced_is_found() {
    for (name, db, _dir) in engines() {
        db.set_hnsw_deferred_upkeep(false);
        let mut misses = 0;
        let trials = 20;
        for t in 0..trials {
            let rel = format!("rp{t}");
            run(&db, &format!(":create {rel} {{ id: Int => v: <F32; 4> }}"));
            run(
                &db,
                &format!("::hnsw create {rel}:idx {{ dim: 4, dtype: F32, fields: [v], distance: L2, m: 32, ef_construction: 20, deferred_maintenance: true, pending_cap: 2 }}"),
            );
            run(&db, &format!("?[id, v] <- [[1, vec([1.0, 0.0, 0.0, 0.0])], [2, vec([0.0, 1.0, 0.0, 0.0])]] :put {rel} {{ id => v }}"));
            db.drain_hnsw_pending(None).unwrap();
            run(&db, &format!("?[id, v] <- [[1, vec([1.0, 1.0, 0.0, 0.0])], [2, vec([0.0, 1.0, 1.0, 0.0])]] :put {rel} {{ id => v }}"));
            run(
                &db,
                &format!("?[id, v] <- [[3, vec([0.0, 0.0, 0.0, 1.0])]] :put {rel} {{ id => v }}"),
            );
            let ids = knn_ids(&db, &rel, "idx", &[0.0, 0.0, 0.0, 1.0], 3, 16);
            if !ids.contains(&3) {
                misses += 1;
            }
            check(&db, &rel, "idx", name);
        }
        assert_eq!(
            misses, 0,
            "{name}: committed row 3 missing from search in {misses}/{trials} trials"
        );
    }
}

/// Drain after re-embedding every row of a small layered graph (m 2, so the
/// entry point usually sits above layer 0). Under spec v2 a drained vertex
/// that found no live neighbour was written with no edges and stayed
/// unreachable.
#[test]
fn review_drain_after_reembedding_every_row_keeps_self_recall() {
    drain_reembed(true);
}

#[test]
fn review_control_sync_reembedding_every_row_keeps_self_recall() {
    drain_reembed(false);
}

fn drain_reembed(deferred: bool) {
    let opts = if deferred {
        "deferred_maintenance: true, pending_cap: 64"
    } else {
        "deferred_maintenance: false"
    };
    for (name, db, _dir) in engines() {
        db.set_hnsw_deferred_upkeep(false);
        let mut rng = StdRng::seed_from_u64(7);
        let mut failures = Vec::new();
        let trials = 30;
        for t in 0..trials {
            let rel = format!("re{t}");
            run(&db, &format!(":create {rel} {{ id: Int => v: <F32; 4> }}"));
            run(
                &db,
                &format!("::hnsw create {rel}:idx {{ dim: 4, dtype: F32, fields: [v], distance: L2, m: 2, ef_construction: 20, {opts} }}"),
            );
            let n = 5i64;
            for round in 0..2 {
                let mut vecs = BTreeMap::new();
                for id in 0..n {
                    let v: Vec<f64> = (0..4).map(|_| rng.gen_range(-1.0..1.0)).collect();
                    let mut p = BTreeMap::new();
                    p.insert("id".to_string(), DataValue::from(id));
                    p.insert("v".to_string(), vec_dv(&v));
                    db.run_script(
                        &format!("?[id, v] <- [[$id, vec($v)]] :put {rel} {{ id => v }}"),
                        p,
                        ScriptMutability::Mutable,
                    )
                    .unwrap();
                    vecs.insert(id, v);
                }
                db.drain_hnsw_pending(None).unwrap();
                if round == 1 {
                    let rep = check_connected(&db, &rel, "idx", &format!("{name} trial {t}"));
                    assert_eq!(rep.layer0_vertices, n as usize);
                    for (&id, v) in &vecs {
                        let ids = knn_ids(&db, &rel, "idx", v, n as usize, 64);
                        if !ids.contains(&id) {
                            failures.push((t, id, ids));
                        }
                    }
                }
            }
        }
        assert!(
            failures.is_empty(),
            "{name}: rows unreachable after drain: {failures:?}"
        );
    }
}
