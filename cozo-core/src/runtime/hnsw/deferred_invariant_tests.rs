/*
 * Copyright 2026, The Mnestic Authors.
 *
 * This Source Code Form is subject to the terms of the Mozilla Public License, v. 2.0.
 * If a copy of the MPL was not distributed with this file,
 * You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! Tests for the deferred-maintenance invariant (spec v3, 2026-12-07): every
//! base key is in the graph, in PENDING, or in neither, never in both.
//!
//! Every scenario checks the structural verifier (which rejects a key that is
//! both in the graph and in PENDING), that the in-process pending counter
//! equals the PENDING records on disk, and self-recall of every live row.

use std::collections::BTreeMap;

use rand::rngs::StdRng;
use rand::{Rng, SeedableRng};

use crate::data::value::DataValue;
use crate::runtime::hnsw::verify::HnswVerifyReport;
use crate::runtime::transact::SessionTx;
use crate::{DbInstance, ScriptMutability};

pub(super) fn run(db: &DbInstance, script: &str) -> crate::NamedRows {
    db.run_script(script, Default::default(), ScriptMutability::Mutable)
        .unwrap_or_else(|e| panic!("script failed: {e:?}\n--- script ---\n{script}"))
}

pub(super) fn vec_dv(v: &[f64]) -> DataValue {
    DataValue::List(v.iter().map(|&x| DataValue::from(x)).collect())
}

pub(super) fn rand_vec(rng: &mut StdRng, dim: usize) -> Vec<f64> {
    (0..dim).map(|_| rng.gen_range(-1.0..1.0)).collect()
}

/// `vec([..])` literal for a script.
fn lit(v: &[f64]) -> String {
    let parts: Vec<String> = v.iter().map(|x| format!("{x:?}")).collect();
    format!("vec([{}])", parts.join(", "))
}

/// Engines for the scenario tests: mem and SQLite always, RocksDB when built.
pub(super) fn engines() -> Vec<(&'static str, DbInstance, Option<tempfile::TempDir>)> {
    let mut out = vec![(
        "mem",
        DbInstance::new("mem", "", Default::default()).unwrap(),
        None,
    )];
    #[cfg(feature = "storage-sqlite")]
    {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("db.sqlite");
        out.push((
            "sqlite",
            DbInstance::new("sqlite", path.to_str().unwrap(), Default::default()).unwrap(),
            Some(dir),
        ));
    }
    #[cfg(feature = "storage-rocksdb")]
    {
        let dir = tempfile::tempdir().unwrap();
        out.push((
            "rocksdb",
            DbInstance::new("rocksdb", dir.path().to_str().unwrap(), Default::default()).unwrap(),
            Some(dir),
        ));
    }
    out
}

/// Run `f` on a read transaction of `db` with the pending-counter state.
fn with_read_tx<R>(
    db: &DbInstance,
    f: impl FnOnce(&SessionTx<'_>, &crate::runtime::hnsw::deferred::HnswDeferredState) -> R,
) -> R {
    match db {
        DbInstance::Mem(inner) => f(&inner.transact().unwrap(), &inner.hnsw_deferred),
        #[cfg(feature = "storage-sqlite")]
        DbInstance::Sqlite(inner) => f(&inner.transact().unwrap(), &inner.hnsw_deferred),
        #[cfg(feature = "storage-rocksdb")]
        DbInstance::RocksDb(inner) => f(&inner.transact().unwrap(), &inner.hnsw_deferred),
        #[allow(unreachable_patterns)]
        _ => panic!("unsupported test engine"),
    }
}

/// Verify the index and return `(report, approx_pending)`.
pub(super) fn verify_raw(
    db: &DbInstance,
    rel: &str,
    idx: &str,
) -> (miette::Result<HnswVerifyReport>, Option<u32>) {
    with_read_tx(db, |tx, state| {
        let orig = tx.get_relation(rel, false).unwrap();
        let (idx_handle, manifest) = orig.hnsw_indices.get(idx).unwrap();
        let filters = SessionTx::make_hnsw_filters(&orig).unwrap();
        (
            tx.verify_hnsw_index(&orig, idx_handle, manifest, filters.get(idx)),
            state.approx_count(idx_handle.id),
        )
    })
}

/// Verify the index (which also rejects a key both in the graph and in
/// PENDING) and check that the pending counter equals the on-disk count.
pub(super) fn check(db: &DbInstance, rel: &str, idx: &str, what: &str) -> HnswVerifyReport {
    let (rep, approx) = verify_raw(db, rel, idx);
    let rep = rep.unwrap_or_else(|e| panic!("{what}: verify failed: {e:?}"));
    if let Some(approx) = approx {
        assert_eq!(
            approx as usize, rep.pending_records,
            "{what}: pending counter {approx} != PENDING records on disk {}",
            rep.pending_records
        );
    }
    rep
}

/// `check` plus a fully connected graph.
pub(super) fn check_connected(
    db: &DbInstance,
    rel: &str,
    idx: &str,
    what: &str,
) -> HnswVerifyReport {
    let rep = check(db, rel, idx, what);
    assert_eq!(rep.unreachable_from_ep, 0, "{what}: unreachable vertices");
    assert_eq!(rep.bottom_layer_orphans, 0, "{what}: bottom-layer orphans");
    rep
}

pub(super) fn knn_ids(
    db: &DbInstance,
    rel: &str,
    idx: &str,
    q: &[f64],
    k: usize,
    ef: usize,
) -> Vec<i64> {
    let mut p = BTreeMap::new();
    p.insert("q".to_string(), vec_dv(q));
    let rows = db
        .run_script(
            &format!(
                "q[v] <- [[vec($q)]] ?[id, dist] := q[v], ~{rel}:{idx}{{id | query: v, k: {k}, ef: {ef}, bind_distance: dist}} :order dist, id"
            ),
            p,
            ScriptMutability::Mutable,
        )
        .unwrap();
    rows.rows.iter().map(|r| r[0].get_int().unwrap()).collect()
}

/// Every live `(id, vector)` is found by a search for its own vector.
pub(super) fn assert_self_recall(
    db: &DbInstance,
    rel: &str,
    idx: &str,
    live: &BTreeMap<i64, Vec<Vec<f64>>>,
    what: &str,
) {
    let mut misses = vec![];
    for (&id, vs) in live {
        for v in vs {
            let ids = knn_ids(db, rel, idx, v, 5, 64);
            if !ids.contains(&id) {
                misses.push((id, ids));
            }
        }
    }
    assert!(misses.is_empty(), "{what}: self-recall misses {misses:?}");
}

/// Ids returned for a query must all be live.
fn assert_no_ghosts(
    db: &DbInstance,
    rel: &str,
    idx: &str,
    live: &BTreeMap<i64, Vec<Vec<f64>>>,
    q: &[f64],
    what: &str,
) {
    for id in knn_ids(db, rel, idx, q, 50, 64) {
        assert!(live.contains_key(&id), "{what}: deleted id {id} returned");
    }
}

fn put1(db: &DbInstance, rel: &str, id: i64, v: &[f64]) {
    run(
        db,
        &format!("?[id, v] <- [[{id}, {}]] :put {rel} {{ id => v }}", lit(v)),
    );
}

fn rm(db: &DbInstance, rel: &str, id: i64) {
    run(db, &format!("?[id] <- [[{id}]] :rm {rel} {{ id }}"));
}

fn create_single(db: &DbInstance, rel: &str, opts: &str) {
    run(db, &format!(":create {rel} {{ id: Int => v: <F32; 4> }}"));
    run(
        db,
        &format!("::hnsw create {rel}:idx {{ dim: 4, dtype: F32, fields: [v], distance: L2, m: 8, ef_construction: 20, {opts} }}"),
    );
}

/// Insert, replace and delete a row before it is drained: the PENDING record
/// is overwritten and then removed, the counter returns to zero.
#[test]
fn insert_replace_rm_before_drain() {
    for (name, db, _dir) in engines() {
        db.set_hnsw_deferred_upkeep(false);
        create_single(&db, "a", "deferred_maintenance: true, pending_cap: 8");
        put1(&db, "a", 1, &[1.0, 0.0, 0.0, 0.0]);
        let rep = check(&db, "a", "idx", name);
        assert_eq!((rep.layer0_vertices, rep.pending_records), (0, 1));
        put1(&db, "a", 1, &[0.0, 1.0, 0.0, 0.0]);
        let rep = check(&db, "a", "idx", name);
        assert_eq!((rep.layer0_vertices, rep.pending_records), (0, 1));
        assert_eq!(
            knn_ids(&db, "a", "idx", &[0.0, 1.0, 0.0, 0.0], 5, 16),
            vec![1]
        );
        rm(&db, "a", 1);
        let rep = check(&db, "a", "idx", name);
        assert_eq!((rep.layer0_vertices, rep.pending_records), (0, 0));
        assert!(knn_ids(&db, "a", "idx", &[0.0, 1.0, 0.0, 0.0], 5, 16).is_empty());
        assert_eq!(db.drain_hnsw_pending(None).unwrap(), 0);
        // The same in one statement sequence inside a multi-statement transaction.
        {
            let tx = db.multi_transaction(true);
            for s in [
                "?[id, v] <- [[2, vec([1.0, 0.0, 0.0, 0.0])]] :put a { id => v }",
                "?[id, v] <- [[2, vec([0.0, 0.0, 1.0, 0.0])]] :put a { id => v }",
                "?[id] <- [[2]] :rm a { id }",
            ] {
                tx.run_script(s, Default::default()).unwrap();
            }
            tx.commit().unwrap();
        }
        let rep = check(&db, "a", "idx", name);
        assert_eq!((rep.layer0_vertices, rep.pending_records), (0, 0));
    }
}

/// Replacing a graph row removes its vertex at once and defers the new vector.
#[test]
fn replace_graph_row_then_drain() {
    for (name, db, _dir) in engines() {
        db.set_hnsw_deferred_upkeep(false);
        create_single(&db, "g", "deferred_maintenance: true, pending_cap: 8");
        let mut rng = StdRng::seed_from_u64(11);
        let mut live: BTreeMap<i64, Vec<Vec<f64>>> = BTreeMap::new();
        for id in 0..30 {
            let v = rand_vec(&mut rng, 4);
            put1(&db, "g", id, &v);
            live.insert(id, vec![v]);
        }
        db.drain_hnsw_pending(None).unwrap();
        check_connected(&db, "g", "idx", name);
        let old = live[&5][0].clone();
        let new = rand_vec(&mut rng, 4);
        put1(&db, "g", 5, &new);
        live.insert(5, vec![new.clone()]);
        let rep = check_connected(&db, "g", "idx", name);
        assert_eq!((rep.layer0_vertices, rep.pending_records), (29, 1));
        // The old vector no longer finds row 5 at distance 0.
        let mut p = BTreeMap::new();
        p.insert("q".to_string(), vec_dv(&old));
        let rows = db
            .run_script(
                "q[v] <- [[vec($q)]] ?[id, dist] := q[v], ~g:idx{id | query: v, k: 30, ef: 64, bind_distance: dist}",
                p,
                ScriptMutability::Mutable,
            )
            .unwrap();
        let hits5: Vec<_> = rows
            .rows
            .iter()
            .filter(|r| r[0] == DataValue::from(5))
            .collect();
        assert_eq!(
            hits5.len(),
            1,
            "{name}: row 5 returned {} times",
            hits5.len()
        );
        assert!(hits5[0][1].get_float().unwrap() > 1e-9);
        assert_self_recall(&db, "g", "idx", &live, name);
        assert_eq!(db.drain_hnsw_pending(None).unwrap(), 1);
        let rep = check_connected(&db, "g", "idx", name);
        assert_eq!((rep.layer0_vertices, rep.pending_records), (30, 0));
        assert_self_recall(&db, "g", "idx", &live, name);
    }
}

/// List-of-vector fields: shrink, grow and reorder rows in the graph and rows
/// that are only pending.
#[test]
fn multi_vector_shrink_grow_reorder() {
    let a = [1.0, 0.0, 0.0, 0.0];
    let b = [0.0, 1.0, 0.0, 0.0];
    let c = [0.0, 0.0, 1.0, 0.0];
    let d = [0.0, 0.0, 0.0, 1.0];
    let list = |vs: &[&[f64; 4]]| -> String {
        let items: Vec<String> = vs.iter().map(|v| lit(&v[..])).collect();
        format!("[{}]", items.join(", "))
    };
    for (name, db, _dir) in engines() {
        db.set_hnsw_deferred_upkeep(false);
        run(&db, ":create mv { id: Int => vs: [<F32; 4>] }");
        run(
            &db,
            "::hnsw create mv:idx { dim: 4, dtype: F32, fields: [vs], distance: L2, m: 8, ef_construction: 20, deferred_maintenance: true, pending_cap: 16 }",
        );
        let put = |id: i64, vs: &[&[f64; 4]]| {
            run(
                &db,
                &format!("?[id, vs] <- [[{id}, {}]] :put mv {{ id => vs }}", list(vs)),
            );
        };
        // Row 1 in the graph with three sub-vectors, row 2 pending-only.
        put(1, &[&a, &b, &c]);
        db.drain_hnsw_pending(None).unwrap();
        put(2, &[&a, &b]);
        let rep = check(&db, "mv", "idx", name);
        assert_eq!((rep.layer0_vertices, rep.pending_records), (3, 1));
        let steps: Vec<(i64, Vec<&[f64; 4]>)> = vec![
            (1, vec![&d]),         // graph row shrinks: all 3 vertices leave, 1 pending
            (2, vec![&c, &d, &a]), // pending row grows
            (2, vec![&a, &d, &c]), // pending row reorders
            (1, vec![&d, &b]),     // pending row (was graph) grows
        ];
        let mut live: BTreeMap<i64, Vec<Vec<f64>>> = BTreeMap::new();
        live.insert(1, vec![a.to_vec(), b.to_vec(), c.to_vec()]);
        live.insert(2, vec![a.to_vec(), b.to_vec()]);
        for (id, vs) in steps {
            put(id, &vs);
            live.insert(id, vs.iter().map(|v| v.to_vec()).collect());
            let rep = check(&db, "mv", "idx", name);
            assert_eq!((rep.layer0_vertices, rep.pending_records), (0, 2), "{name}");
            assert_self_recall(&db, "mv", "idx", &live, name);
        }
        db.drain_hnsw_pending(None).unwrap();
        let rep = check_connected(&db, "mv", "idx", name);
        assert_eq!((rep.layer0_vertices, rep.pending_records), (5, 0));
        // Reorder and shrink graph rows, then an empty list.
        put(2, &[&c, &a]);
        live.insert(2, vec![c.to_vec(), a.to_vec()]);
        let rep = check(&db, "mv", "idx", name);
        assert_eq!((rep.layer0_vertices, rep.pending_records), (2, 1));
        assert_self_recall(&db, "mv", "idx", &live, name);
        put(1, &[]);
        live.remove(&1);
        let rep = check(&db, "mv", "idx", name);
        assert_eq!((rep.layer0_vertices, rep.pending_records), (0, 1));
        assert_self_recall(&db, "mv", "idx", &live, name);
        assert_no_ghosts(&db, "mv", "idx", &live, &d, name);
        put(2, &[]);
        live.remove(&2);
        let rep = check(&db, "mv", "idx", name);
        assert_eq!((rep.layer0_vertices, rep.pending_records), (0, 0));
        assert!(knn_ids(&db, "mv", "idx", &a, 5, 16).is_empty());
    }
}

/// `index_filter`: rows entering and leaving the filter, from the graph and
/// from PENDING.
#[test]
fn index_filter_enter_leave_graph_and_pending() {
    for (name, db, _dir) in engines() {
        db.set_hnsw_deferred_upkeep(false);
        run(&db, ":create pf { id: Int => act: Bool, v: <F32; 4> }");
        run(
            &db,
            "::hnsw create pf:idx { dim: 4, dtype: F32, fields: [v], distance: L2, m: 8, ef_construction: 20, filter: act == true, deferred_maintenance: true, pending_cap: 16 }",
        );
        let put = |id: i64, on: bool, v: &[f64]| {
            run(
                &db,
                &format!(
                    "?[id, act, v] <- [[{id}, {on}, {}]] :put pf {{ id => act, v }}",
                    lit(v)
                ),
            );
        };
        let mut rng = StdRng::seed_from_u64(3);
        let mut live: BTreeMap<i64, Vec<Vec<f64>>> = BTreeMap::new();
        for id in 0..10 {
            let v = rand_vec(&mut rng, 4);
            put(id, true, &v);
            live.insert(id, vec![v]);
        }
        db.drain_hnsw_pending(None).unwrap();
        check_connected(&db, "pf", "idx", name);
        // Graph row leaves the filter: removed at once, no PENDING record.
        let v3 = live.remove(&3).unwrap();
        put(3, false, &v3[0]);
        let rep = check_connected(&db, "pf", "idx", name);
        assert_eq!((rep.layer0_vertices, rep.pending_records), (9, 0));
        assert_no_ghosts(&db, "pf", "idx", &live, &v3[0], name);
        // It enters again: pending.
        put(3, true, &v3[0]);
        live.insert(3, v3.clone());
        let rep = check(&db, "pf", "idx", name);
        assert_eq!((rep.layer0_vertices, rep.pending_records), (9, 1));
        assert_self_recall(&db, "pf", "idx", &live, name);
        // Pending-only row leaves the filter: its record goes, counter -1.
        put(3, false, &v3[0]);
        live.remove(&3);
        let rep = check(&db, "pf", "idx", name);
        assert_eq!((rep.layer0_vertices, rep.pending_records), (9, 0));
        assert_no_ghosts(&db, "pf", "idx", &live, &v3[0], name);
        // A new row outside the filter takes no slot; deleting it takes none.
        put(50, false, &[0.5, 0.5, 0.5, 0.5]);
        rm(&db, "pf", 50);
        let rep = check(&db, "pf", "idx", name);
        assert_eq!(rep.pending_records, 0);
        // A graph row and a pending row both leave the filter by `:rm`.
        put(60, true, &[0.1, 0.2, 0.3, 0.4]);
        rm(&db, "pf", 60);
        rm(&db, "pf", 4);
        live.remove(&4);
        let rep = check_connected(&db, "pf", "idx", name);
        assert_eq!((rep.layer0_vertices, rep.pending_records), (8, 0));
        assert_self_recall(&db, "pf", "idx", &live, name);
    }
}

/// TxTime relation: multi-row replace and retract in one statement, below
/// the cap (deferred) and at the cap (synchronous fallback), with list fields
/// so that a removed vertex's neighbours are often other rows of the batch.
#[test]
fn txtime_multi_row_replace_and_retract() {
    for (name, db, _dir) in engines() {
        for cap in [64u32, 1] {
            db.set_hnsw_deferred_upkeep(false);
            let rel = format!("tt{cap}");
            run(
                &db,
                &format!(":create {rel} {{ id: Int, tt: TxTime => vs: [<F32; 4>] }}"),
            );
            run(
                &db,
                &format!("::hnsw create {rel}:idx {{ dim: 4, dtype: F32, fields: [vs], distance: L2, m: 4, ef_construction: 16, deferred_maintenance: true, pending_cap: {cap} }}"),
            );
            let what = format!("{name} cap {cap}");
            let mut rng = StdRng::seed_from_u64(cap as u64);
            let mut live: BTreeMap<i64, Vec<Vec<f64>>> = BTreeMap::new();
            let put_many = |rows: &[(i64, Vec<Vec<f64>>)]| {
                let body: Vec<String> = rows
                    .iter()
                    .map(|(id, vs)| {
                        let items: Vec<String> = vs.iter().map(|v| lit(v)).collect();
                        format!("[{id}, [{}]]", items.join(", "))
                    })
                    .collect();
                run(
                    &db,
                    &format!(
                        "?[id, vs] <- [{}] :put {rel} {{ id => vs }}",
                        body.join(", ")
                    ),
                );
            };
            let initial: Vec<(i64, Vec<Vec<f64>>)> = (0..40)
                .map(|id| (id, vec![rand_vec(&mut rng, 4), rand_vec(&mut rng, 4)]))
                .collect();
            put_many(&initial);
            live.extend(initial);
            db.drain_hnsw_pending(None).unwrap();
            check_connected(&db, &rel, "idx", &what);
            if cap == 1 {
                // Fill the cap with a new key so every later write is synchronous.
                let v = vec![rand_vec(&mut rng, 4)];
                put_many(&[(100, v.clone())]);
                live.insert(100, v);
            }
            // Shrink 20 rows to one sub-vector in one statement.
            let shrink: Vec<(i64, Vec<Vec<f64>>)> = (0..20)
                .map(|id| (id, vec![rand_vec(&mut rng, 4)]))
                .collect();
            put_many(&shrink);
            live.extend(shrink);
            check(&db, &rel, "idx", &format!("{what} after shrink"));
            assert_self_recall(&db, &rel, "idx", &live, &format!("{what} after shrink"));
            // Retract 15 rows in one statement (pending-only below the cap,
            // graph rows at it; 30..35 are always graph rows).
            let gone: Vec<i64> = (10..20).chain(30..35).collect();
            let ids: Vec<String> = gone.iter().map(|id| format!("[{id}]")).collect();
            run(
                &db,
                &format!("?[id] <- [{}] :rm {rel} {{ id }}", ids.join(", ")),
            );
            for id in gone {
                live.remove(&id);
            }
            check(&db, &rel, "idx", &format!("{what} after retract"));
            assert_self_recall(&db, &rel, "idx", &live, &format!("{what} after retract"));
            // Grow 10 rows to three sub-vectors in one statement.
            let grow: Vec<(i64, Vec<Vec<f64>>)> = (20..30)
                .map(|id| (id, (0..3).map(|_| rand_vec(&mut rng, 4)).collect()))
                .collect();
            put_many(&grow);
            live.extend(grow);
            check(&db, &rel, "idx", &format!("{what} after grow"));
            assert_self_recall(&db, &rel, "idx", &live, &format!("{what} after grow"));
            db.drain_hnsw_pending(None).unwrap();
            let rep = check_connected(&db, &rel, "idx", &format!("{what} after drain"));
            assert_eq!(rep.pending_records, 0);
            assert_eq!(
                rep.layer0_vertices,
                live.values().map(Vec::len).sum::<usize>(),
                "{what}"
            );
            assert_self_recall(&db, &rel, "idx", &live, &format!("{what} after drain"));
        }
    }
}

/// Aborted transactions leave the counter equal to the on-disk count: an
/// aborted insert releases its slot, an aborted delete of a pending row keeps
/// its record and its slot, a committed delete releases it.
#[test]
fn counter_matches_disk_after_aborts() {
    for (name, db, _dir) in engines() {
        db.set_hnsw_deferred_upkeep(false);
        create_single(&db, "c", "deferred_maintenance: true, pending_cap: 4");
        put1(&db, "c", 1, &[1.0, 0.0, 0.0, 0.0]);
        put1(&db, "c", 2, &[0.0, 1.0, 0.0, 0.0]);
        assert_eq!(check(&db, "c", "idx", name).pending_records, 2);
        let scripts: [&[&str]; 4] = [
            &["?[id, v] <- [[3, vec([0.0, 0.0, 1.0, 0.0])]] :put c { id => v }"],
            &["?[id] <- [[1]] :rm c { id }"],
            &[
                "?[id] <- [[2]] :rm c { id }",
                "?[id, v] <- [[2, vec([0.0, 0.0, 0.0, 1.0])]] :put c { id => v }",
            ],
            &[
                "?[id, v] <- [[4, vec([0.5, 0.0, 0.0, 0.0])]] :put c { id => v }",
                "?[id] <- [[4]] :rm c { id }",
            ],
        ];
        for s in scripts {
            let tx = db.multi_transaction(true);
            for line in s {
                tx.run_script(line, Default::default()).unwrap();
            }
            tx.abort().unwrap();
            let rep = check(&db, "c", "idx", &format!("{name} abort {s:?}"));
            assert_eq!(rep.pending_records, 2);
        }
        // A rolled-back statement (later rule fails) also releases its slot.
        let err = db.run_script(
            "?[id, v] <- [[5, vec([0.1, 0.1, 0.1, 0.1])], [6, vec([0.1, 0.2])]] :put c { id => v }",
            Default::default(),
            ScriptMutability::Mutable,
        );
        assert!(err.is_err());
        assert_eq!(check(&db, "c", "idx", name).pending_records, 2);
        rm(&db, "c", 1);
        assert_eq!(check(&db, "c", "idx", name).pending_records, 1);
        // Fill to the cap, then a cap-fallback insert and a delete of a pending row.
        put1(&db, "c", 7, &[0.2, 0.0, 0.0, 0.0]);
        put1(&db, "c", 8, &[0.3, 0.0, 0.0, 0.0]);
        put1(&db, "c", 9, &[0.4, 0.0, 0.0, 0.0]);
        let rep = check(&db, "c", "idx", name);
        assert_eq!((rep.layer0_vertices, rep.pending_records), (0, 4));
        put1(&db, "c", 10, &[0.0, 0.5, 0.0, 0.0]);
        let rep = check(&db, "c", "idx", name);
        assert_eq!((rep.layer0_vertices, rep.pending_records), (1, 4));
        rm(&db, "c", 7);
        assert_eq!(check(&db, "c", "idx", name).pending_records, 3);
        db.drain_hnsw_pending(None).unwrap();
        let rep = check_connected(&db, "c", "idx", name);
        assert_eq!((rep.layer0_vertices, rep.pending_records), (4, 0));
    }
}

/// Re-embed every row of a small index, then drain: the graph stays fully
/// connected with 100% self-recall.
#[test]
fn mass_reembed_small_index_then_drain() {
    for (name, db, _dir) in engines() {
        db.set_hnsw_deferred_upkeep(false);
        for m in [2usize, 16] {
            for n in [5i64, 40] {
                let rel = format!("re_{m}_{n}");
                run(&db, &format!(":create {rel} {{ id: Int => v: <F32; 4> }}"));
                run(
                    &db,
                    &format!("::hnsw create {rel}:idx {{ dim: 4, dtype: F32, fields: [v], distance: L2, m: {m}, ef_construction: 20, deferred_maintenance: true, pending_cap: 64 }}"),
                );
                let what = format!("{name} m {m} n {n}");
                let mut rng = StdRng::seed_from_u64(m as u64 * 1000 + n as u64);
                let mut live: BTreeMap<i64, Vec<Vec<f64>>> = BTreeMap::new();
                for round in 0..3 {
                    for id in 0..n {
                        let v = rand_vec(&mut rng, 4);
                        put1(&db, &rel, id, &v);
                        live.insert(id, vec![v]);
                    }
                    let rep = check(&db, &rel, "idx", &format!("{what} round {round}"));
                    assert_eq!(
                        rep.layer0_vertices, 0,
                        "{what}: re-embedded rows left the graph"
                    );
                    assert_self_recall(
                        &db,
                        &rel,
                        "idx",
                        &live,
                        &format!("{what} round {round} pending"),
                    );
                    db.drain_hnsw_pending(None).unwrap();
                    let rep =
                        check_connected(&db, &rel, "idx", &format!("{what} round {round} drained"));
                    assert_eq!(rep.layer0_vertices, n as usize);
                    assert_self_recall(
                        &db,
                        &rel,
                        "idx",
                        &live,
                        &format!("{what} round {round} drained"),
                    );
                }
            }
        }
    }
}

/// Writers on disjoint key ranges (insert, replace, delete) with an optional
/// drain loop beside them. Returns the live rows, the errors that were not
/// retried, the retried conflicts (`[busy, lock timeout, read race]`) and the
/// rows drained concurrently.
///
/// "Read race": RocksDB write transactions read the latest committed state,
/// not a snapshot, so a v2 removal or insert can read an edge another writer
/// has just changed and abort with a "corrupt HNSW v2 index", "Cannot find
/// compound key" or "Indexed vector not found" error. The transaction is rolled back and the index is
/// intact; synchronous v2 (0.21.0) does the same under concurrent writers.
#[cfg(feature = "storage-rocksdb")]
fn rocks_writers(
    db: &std::sync::Arc<DbInstance>,
    rel: &str,
    threads: i64,
    ops: usize,
    drain: bool,
    retry_busy: bool,
) -> (BTreeMap<i64, Vec<Vec<f64>>>, Vec<String>, [usize; 3], usize) {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex};
    let live: Arc<Mutex<BTreeMap<i64, Vec<Vec<f64>>>>> = Arc::default();
    let stop = Arc::new(AtomicBool::new(false));
    let writers: Vec<_> = (0..threads)
        .map(|t| {
            let db = db.clone();
            let live = live.clone();
            let rel = rel.to_string();
            std::thread::spawn(move || {
                let mut rng = StdRng::seed_from_u64(50 + t as u64);
                let mut errs = vec![];
                let mut retries = [0usize; 3];
                for i in 0..ops {
                    let id = t * 1000 + rng.gen_range(0..60i64);
                    let v = rand_vec(&mut rng, 8);
                    let delete = i % 5 == 4;
                    loop {
                        let res = if delete {
                            db.run_script(
                                &format!("?[id] <- [[{id}]] :rm {rel} {{ id }}"),
                                Default::default(),
                                ScriptMutability::Mutable,
                            )
                        } else {
                            let mut p = BTreeMap::new();
                            p.insert("id".to_string(), DataValue::from(id));
                            p.insert("v".to_string(), vec_dv(&v));
                            db.run_script(
                                &format!("?[id, v] <- [[$id, vec($v)]] :put {rel} {{ id => v }}"),
                                p,
                                ScriptMutability::Mutable,
                            )
                        };
                        match res {
                            Ok(_) => {
                                let mut live = live.lock().unwrap();
                                if delete {
                                    live.remove(&id);
                                } else {
                                    live.insert(id, vec![v]);
                                }
                                break;
                            }
                            Err(e) => {
                                // Every concurrent-writer failure is a
                                // `tx::conflict`; its cause tells which kind.
                                let conflict = e.chain().find_map(|c| {
                                    c.downcast_ref::<crate::TxConflict>()
                                });
                                if let (true, Some(conflict)) = (retry_busy, conflict) {
                                    let cause = conflict.cause();
                                    let kind = if cause.contains("Resource busy") {
                                        0
                                    } else if cause.contains("Timeout waiting to lock key") {
                                        1
                                    } else {
                                        // A half-seen concurrent commit.
                                        2
                                    };
                                    retries[kind] += 1;
                                    continue;
                                }
                                errs.push(format!("{e:?}"));
                                break;
                            }
                        }
                    }
                }
                (errs, retries)
            })
        })
        .collect();
    let drainer = {
        let db = db.clone();
        let stop = stop.clone();
        std::thread::spawn(move || {
            let mut errs = vec![];
            let mut n = 0;
            while drain && !stop.load(Ordering::Acquire) {
                match db.drain_hnsw_pending(Some(16)) {
                    Ok(k) => n += k,
                    Err(e) => errs.push(format!("{e:?}")),
                }
            }
            (n, errs)
        })
    };
    let mut errs = vec![];
    let mut retries = [0usize; 3];
    for h in writers {
        let (e, r) = h.join().unwrap();
        errs.extend(e);
        for i in 0..3 {
            retries[i] += r[i];
        }
    }
    stop.store(true, Ordering::Release);
    let (drained, derrs) = drainer.join().unwrap();
    assert!(
        derrs.is_empty(),
        "{} drain errors, first: {:?}",
        derrs.len(),
        derrs.first()
    );
    let live = live.lock().unwrap().clone();
    (live, errs, retries, drained)
}

/// RocksDB: a lone writer beside a drain loop gets no error (so none is
/// caused by the drain); four writers on disjoint keys beside a drain loop
/// (retrying the conflicts they cause each other, as they must with
/// synchronous maintenance too) leave a consistent index: counter equals
/// disk, graph and PENDING disjoint, no orphans, nothing unreachable, 100%
/// self-recall.
#[cfg(feature = "storage-rocksdb")]
#[test]
fn rocksdb_concurrent_writers_and_drain() {
    use std::sync::Arc;
    let dir = tempfile::tempdir().unwrap();
    let db = Arc::new(
        DbInstance::new("rocksdb", dir.path().to_str().unwrap(), Default::default()).unwrap(),
    );
    db.set_hnsw_deferred_upkeep(false);
    let create = |rel: &str, opts: &str| {
        run(&db, &format!(":create {rel} {{ id: Int => v: <F32; 8> }}"));
        run(
            &db,
            &format!("::hnsw create {rel}:idx {{ dim: 8, dtype: F32, fields: [v], distance: Cosine, m: 8, ef_construction: 20, {opts} }}"),
        );
    };
    let deferred = "deferred_maintenance: true, pending_cap: 32";

    create("one", deferred);
    let (live, errs, _, drained) = rocks_writers(&db, "one", 1, 1500, true, false);
    eprintln!("lone writer: drained {drained} concurrently");
    assert!(
        errs.is_empty(),
        "lone writer: {} errors, first: {:?}",
        errs.len(),
        errs.first()
    );
    check(&db, "one", "idx", "lone writer");
    assert_self_recall(&db, "one", "idx", &live, "lone writer");
    db.drain_hnsw_pending(None).unwrap();
    let rep = check_connected(&db, "one", "idx", "lone writer drained");
    assert_eq!(rep.layer0_vertices, live.len());
    assert_self_recall(&db, "one", "idx", &live, "lone writer drained");

    create("many", deferred);
    let (live, errs, retries, drained) = rocks_writers(&db, "many", 4, 400, true, true);
    create("many_sync", "deferred_maintenance: false");
    let (_, sync_errs, sync_retries, _) = rocks_writers(&db, "many_sync", 4, 400, false, true);
    eprintln!(
        "4 writers, retried [busy, lock timeout, read race]: deferred + drain {retries:?} (drained {drained} concurrently); synchronous {sync_retries:?}"
    );
    assert!(
        errs.is_empty(),
        "{} writer errors, first: {:?}",
        errs.len(),
        errs.first()
    );
    // The synchronous run is a comparison only: its errors are not asserted.
    eprintln!("synchronous errors not retried: {}", sync_errs.len());
    let (sync_rep, _) = verify_raw(&db, "many_sync", "idx");
    eprintln!("synchronous index after writers: {sync_rep:?}");
    check(&db, "many", "idx", "4 writers");
    assert_self_recall(&db, "many", "idx", &live, "4 writers");
    db.drain_hnsw_pending(None).unwrap();
    let rep = check_connected(&db, "many", "idx", "4 writers drained");
    assert_eq!(rep.pending_records, 0);
    assert_eq!(rep.layer0_vertices, live.len());
    assert_self_recall(&db, "many", "idx", &live, "4 writers drained");
}

fn search_ids(db: &DbInstance, rel: &str, q: &str) -> Result<Vec<i64>, String> {
    db.run_script(
        &format!("?[id, d] := ~{rel}:idx{{id | query: {q}, k: 5, ef: 16, bind_distance: d}} :order d, id"),
        Default::default(),
        ScriptMutability::Immutable,
    )
    .map(|r| r.rows.iter().map(|r| r[0].get_int().unwrap()).collect())
    .map_err(|e| format!("{e:?}"))
}

/// A time-dependent `index_filter`: rows indexed while `exp > now()` held are
/// deleted (plain) or replaced and retracted (transaction-time) after it
/// stopped holding. What is removed must follow what is stored, not the
/// filter's current value (reviewer probes `probe_time_dependent_filter_*`).
#[test]
fn time_dependent_filter_delete_and_replace() {
    for (name, db, _dir) in engines() {
        db.set_hnsw_deferred_upkeep(false);
        let mut cases = vec![];
        for tt in [false, true] {
            for drain in [false, true] {
                let rel = format!("tf{}{}", tt as u8, drain as u8);
                let key = if tt { "id: Int, tt: TxTime" } else { "id: Int" };
                run(
                    &db,
                    &format!(":create {rel} {{ {key} => v: <F32; 4>, exp: Float }}"),
                );
                run(
                    &db,
                    &format!("::hnsw create {rel}:idx {{ dim: 4, dtype: F32, fields: [v], distance: L2, m: 4, ef_construction: 16, filter: exp > now(), deferred_maintenance: true, pending_cap: 8 }}"),
                );
                run(
                    &db,
                    &format!("?[id, v, exp] <- [[1, vec([1.0,0.0,0.0,0.0]), now() + 0.5], [2, vec([0.0,1.0,0.0,0.0]), now() + 1000.0], [3, vec([0.0,0.0,1.0,0.0]), now() + 0.5]] :put {rel} {{ id => v, exp }}"),
                );
                if drain {
                    db.drain_hnsw_pending(None).unwrap();
                }
                cases.push((rel, tt, drain));
            }
        }
        std::thread::sleep(std::time::Duration::from_millis(700));
        for (rel, tt, drain) in cases {
            let what = format!("{name} tt={tt} drain={drain}");
            // Row 1 is deleted; row 3 is re-embedded with a renewed expiry.
            run(&db, &format!("?[id] <- [[1]] :rm {rel} {{ id }}"));
            run(
                &db,
                &format!("?[id, v, exp] <- [[3, vec([0.0,0.0,0.0,1.0]), now() + 1000.0]] :put {rel} {{ id => v, exp }}"),
            );
            // Every remaining row passes the filter now, so the verifier's
            // expected set is exact.
            let rep = check(&db, &rel, "idx", &what);
            assert_eq!(rep.layer0_vertices + rep.pending_records, 2, "{what}");
            assert_eq!(
                search_ids(&db, &rel, "vec([1.0,0.0,0.0,0.0])"),
                Ok(vec![2, 3]),
                "{what}"
            );
            assert_eq!(
                search_ids(&db, &rel, "vec([0.0,0.0,0.0,1.0])").map(|v| v[0]),
                Ok(3),
                "{what}"
            );
            db.drain_hnsw_pending(None).unwrap();
            let rep = check_connected(&db, &rel, "idx", &format!("{what} drained"));
            assert_eq!((rep.layer0_vertices, rep.pending_records), (2, 0), "{what}");
        }
    }
}

/// A list field with more than 65,535 sub-vectors defers like any other row
/// (the PENDING record counts vectors in a u32; reviewer probe
/// `probe_many_subvectors`).
#[test]
fn more_than_u16_max_sub_vectors() {
    for (name, db, _dir) in engines() {
        db.set_hnsw_deferred_upkeep(false);
        run(&db, ":create mv { id: Int => vs: [<F32; 1>] }");
        run(
            &db,
            "::hnsw create mv:idx { dim: 1, dtype: F32, fields: [vs], distance: L2, m: 4, ef_construction: 8, deferred_maintenance: true, pending_cap: 8 }",
        );
        let list: Vec<DataValue> = (0..65_537)
            .map(|i| DataValue::List(vec![DataValue::from((i % 7) as f64)]))
            .collect();
        let mut p = BTreeMap::new();
        p.insert("vs".to_string(), DataValue::List(list));
        db.run_script(
            "?[id, vs] <- [[1, $vs]] :put mv { id => vs }",
            p,
            ScriptMutability::Mutable,
        )
        .unwrap_or_else(|e| panic!("{name}: {e:?}"));
        let rep = check(&db, "mv", "idx", name);
        assert_eq!((rep.layer0_vertices, rep.pending_records), (0, 1), "{name}");
        assert_eq!(search_ids(&db, "mv", "vec([3.0])").map(|v| v[0]), Ok(1));
        run(&db, "?[id] <- [[1]] :rm mv { id }");
        assert_eq!(check(&db, "mv", "idx", name).pending_records, 0);
    }
}

// ------------------------------------------------ background drain worker

fn upkeep_link(db: &DbInstance) -> std::sync::Arc<crate::runtime::hnsw::deferred::HnswUpkeepLink> {
    match db {
        DbInstance::Mem(inner) => inner.hnsw_upkeep.clone(),
        #[cfg(feature = "storage-sqlite")]
        DbInstance::Sqlite(inner) => inner.hnsw_upkeep.clone(),
        #[cfg(feature = "storage-rocksdb")]
        DbInstance::RocksDb(inner) => inner.hnsw_upkeep.clone(),
        #[allow(unreachable_patterns)]
        _ => panic!("unsupported test engine"),
    }
}

/// Wait (up to 60 s) until the index has no PENDING record.
/// The worker lowers the pending counter just after each sub-batch commits,
/// so right after the last commit the on-disk count can already be 0 while
/// the counter is not. Wait (up to 10 s) for the two to agree before a
/// `check` compares them.
fn wait_counter_settled(db: &DbInstance, rel: &str) {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    loop {
        let (rep, approx) = verify_raw(db, rel, "idx");
        let on_disk = rep
            .unwrap_or_else(|e| panic!("waiting for the pending counter: verify failed: {e:?}"))
            .pending_records;
        if approx.is_none_or(|a| a as usize == on_disk) || std::time::Instant::now() > deadline {
            return;
        }
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
}

fn wait_drained(db: &DbInstance, rel: &str) -> HnswVerifyReport {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
    // While the worker drains, a snapshot's PENDING count and the counter
    // (read just after) can straddle a committed sub-batch, so poll only the
    // on-disk count and compare the counter once the drain has finished.
    loop {
        let (rep, _) = verify_raw(db, rel, "idx");
        let pending = rep
            .unwrap_or_else(|e| panic!("waiting for the background drain: verify failed: {e:?}"))
            .pending_records;
        if pending == 0 || std::time::Instant::now() > deadline {
            wait_counter_settled(db, rel);
            return check(db, rel, "idx", "after the background drain");
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
}

/// Automatic upkeep drains on the background worker and empties PENDING
/// without further writes; turned off, nothing drains and no worker starts.
#[test]
fn background_drain_empties_pending_and_upkeep_off_does_not_drain() {
    for (name, db, _dir) in engines() {
        create_single(&db, "off", "deferred_maintenance: true, pending_cap: 8");
        create_single(&db, "on", "deferred_maintenance: true, pending_cap: 8");
        db.set_hnsw_deferred_upkeep(false);
        let mut rng = StdRng::seed_from_u64(5);
        let mut live: BTreeMap<i64, Vec<Vec<f64>>> = BTreeMap::new();
        for id in 0..6 {
            let v = rand_vec(&mut rng, 4);
            put1(&db, "off", id, &v);
            live.insert(id, vec![v]);
        }
        std::thread::sleep(std::time::Duration::from_millis(200));
        assert_eq!(check(&db, "off", "idx", name).pending_records, 6);
        assert!(
            !upkeep_link(&db).worker_running(),
            "{name}: worker started with upkeep off"
        );

        db.set_hnsw_deferred_upkeep(true);
        // With a background worker any pending row marks the index; the
        // worker drains it to empty although no write follows.
        for id in 0..6 {
            put1(&db, "on", id, &live[&id][0]);
        }
        assert!(
            upkeep_link(&db).worker_running(),
            "{name}: no background worker"
        );
        let rep = wait_drained(&db, "on");
        assert_eq!((rep.pending_records, rep.layer0_vertices), (0, 6), "{name}");
        check_connected(&db, "on", "idx", name);
        assert_self_recall(&db, "on", "idx", &live, name);
        // The index whose rows were written with upkeep off was never marked.
        assert_eq!(check(&db, "off", "idx", name).pending_records, 6);
    }
}

/// No deferred index wants draining: no worker thread.
#[test]
fn no_worker_without_a_deferred_index() {
    for (name, db, _dir) in engines() {
        create_single(&db, "s", "m: 8");
        for id in 0..20 {
            put1(&db, "s", id, &[id as f64, 1.0, 0.0, 0.0]);
        }
        assert!(!upkeep_link(&db).worker_running(), "{name}");
    }
}

/// The script that crosses the drain trigger no longer pays for the drain:
/// every write returns in well under the time a 256-row drain takes.
#[test]
fn writer_latency_excludes_the_drain() {
    let db = DbInstance::new("mem", "", Default::default()).unwrap();
    let dim = 32;
    for rel in ["a", "b"] {
        run(
            &db,
            &format!(":create {rel} {{ id: Int => v: <F32; {dim}> }}"),
        );
        run(
            &db,
            &format!("::hnsw create {rel}:idx {{ dim: {dim}, dtype: F32, fields: [v], distance: L2, m: 16, ef_construction: 50, deferred_maintenance: true }}"),
        );
    }
    let mut rng = StdRng::seed_from_u64(9);
    let put = |rel: &str, id: i64, rng: &mut StdRng| {
        let mut p = BTreeMap::new();
        p.insert("id".to_string(), DataValue::from(id));
        p.insert("v".to_string(), vec_dv(&rand_vec(rng, dim)));
        let t = std::time::Instant::now();
        db.run_script(
            &format!("?[id, v] <- [[$id, vec($v)]] :put {rel} {{ id => v }}"),
            p,
            ScriptMutability::Mutable,
        )
        .unwrap();
        t.elapsed()
    };
    // Reference: a synchronous drain of 256 rows of the same shape.
    db.set_hnsw_deferred_upkeep(false);
    for id in 0..256 {
        put("b", id, &mut rng);
    }
    let t = std::time::Instant::now();
    assert_eq!(db.drain_hnsw_pending(None).unwrap(), 256);
    let drain_256 = t.elapsed();
    // Automatic upkeep on: the 256th write marks the index.
    db.set_hnsw_deferred_upkeep(true);
    let max_write = (0..300).map(|id| put("a", id, &mut rng)).max().unwrap();
    wait_drained(&db, "a");
    eprintln!("256-row drain {drain_256:?}, slowest write {max_write:?}");
    assert!(
        max_write * 2 < drain_256,
        "slowest write {max_write:?} vs a 256-row drain {drain_256:?}"
    );
}

/// Dropping the last handle while the worker is draining returns promptly
/// (the worker stops between sub-batches), and the reopened database is
/// consistent: counter equals disk, verify passes, and a drain finishes.
#[cfg(feature = "storage-rocksdb")]
#[test]
fn drop_with_busy_worker_is_prompt_and_reopen_is_consistent() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().to_str().unwrap().to_string();
    let n = 3000i64;
    let mut live: BTreeMap<i64, Vec<Vec<f64>>> = BTreeMap::new();
    {
        let db = DbInstance::new("rocksdb", &path, Default::default()).unwrap();
        db.set_hnsw_deferred_upkeep(false);
        run(&db, ":create big { id: Int => v: <F32; 16> }");
        run(
            &db,
            "::hnsw create big:idx { dim: 16, dtype: F32, fields: [v], distance: L2, m: 16, ef_construction: 50, deferred_maintenance: true, pending_cap: 4096 }",
        );
        let mut rng = StdRng::seed_from_u64(1);
        let rows: Vec<DataValue> = (0..n)
            .map(|id| {
                let v = rand_vec(&mut rng, 16);
                live.insert(id, vec![v.clone()]);
                DataValue::List(vec![DataValue::from(id), vec_dv(&v)])
            })
            .collect();
        let mut p = BTreeMap::new();
        p.insert("rows".to_string(), DataValue::List(rows));
        db.run_script(
            "input[id, x] <- $rows ?[id, v] := input[id, x], v = vec(x) :put big { id => v }",
            p,
            ScriptMutability::Mutable,
        )
        .unwrap();
        db.set_hnsw_deferred_upkeep(true);
        let v = rand_vec(&mut rng, 16);
        put1(&db, "big", n, &v);
        live.insert(n, vec![v]);
        // Let the worker get going, then drop the only handle.
        std::thread::sleep(std::time::Duration::from_millis(300));
        // The worker commits concurrently, so compare with the disk only
        // after reopening.
        let before = verify_raw(&db, "big", "idx").0.unwrap().pending_records;
        assert!(
            before > 0 && before < (n + 1) as usize,
            "worker not draining: {before}"
        );
        let t = std::time::Instant::now();
        drop(db);
        let took = t.elapsed();
        eprintln!("drop with a busy worker took {took:?}");
        assert!(
            took < std::time::Duration::from_secs(2),
            "drop took {took:?}"
        );
    }
    let db = DbInstance::new("rocksdb", &path, Default::default()).unwrap();
    db.set_hnsw_deferred_upkeep(false);
    let rep = check(&db, "big", "idx", "after reopen");
    assert!(rep.pending_records > 0);
    // Writing seeds the counter from disk: it must still equal the disk.
    put1(&db, "big", n + 1, &[0.5; 16]);
    live.insert(n + 1, vec![vec![0.5; 16]]);
    check(&db, "big", "idx", "after a write");
    db.drain_hnsw_pending(None).unwrap();
    let rep = check_connected(&db, "big", "idx", "after drain");
    assert_eq!(rep.layer0_vertices, live.len());
}

macro_rules! with_inner {
    ($db:expr, $inner:ident => $body:expr) => {
        match $db {
            DbInstance::Mem($inner) => $body,
            #[cfg(feature = "storage-sqlite")]
            DbInstance::Sqlite($inner) => $body,
            #[cfg(feature = "storage-rocksdb")]
            DbInstance::RocksDb($inner) => $body,
            #[allow(unreachable_patterns)]
            _ => panic!("unsupported test engine"),
        }
    };
}

fn deferred_state(
    db: &DbInstance,
) -> std::sync::Arc<crate::runtime::hnsw::deferred::HnswDeferredState> {
    with_inner!(db, inner => inner.hnsw_deferred.clone())
}

fn idx_id(db: &DbInstance, rel: &str) -> crate::runtime::relation::RelationId {
    with_read_tx(db, |tx, _| {
        tx.get_relation(rel, false).unwrap().hnsw_indices["idx"].0.id
    })
}

fn pending_on_disk(db: &DbInstance, rel: &str) -> usize {
    verify_raw(db, rel, "idx").0.unwrap().pending_records
}

/// Poll `cond` for up to 10 s.
fn wait_until(what: &str, mut cond: impl FnMut() -> bool) {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while !cond() {
        assert!(std::time::Instant::now() < deadline, "timed out: {what}");
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
}

/// Poll the on-disk PENDING count for up to 10 s until it is zero; return it.
fn pending_after_waiting(db: &DbInstance, rel: &str) -> usize {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    loop {
        let pending = pending_on_disk(db, rel);
        if pending == 0 || std::time::Instant::now() > deadline {
            if pending == 0 {
                wait_counter_settled(db, rel);
            }
            return pending;
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
}

/// The worker skips an index that another drain holds. When that drain
/// finishes, the worker must come back for what is still pending, without a
/// further write.
#[test]
fn worker_returns_to_an_index_it_skipped_while_another_drain_held_it() {
    for (name, db, _dir) in engines() {
        create_single(&db, "s", "deferred_maintenance: true, pending_cap: 64");
        let id = idx_id(&db, "s");
        let state = deferred_state(&db);
        // Stand-in for an explicit `drain_hnsw_pending` in progress that
        // leaves rows behind (a `max_rows` budget).
        let guard = state.try_acquire_drain(id).unwrap();
        let mut rng = StdRng::seed_from_u64(11);
        let mut live: BTreeMap<i64, Vec<Vec<f64>>> = BTreeMap::new();
        for k in 0..6 {
            let v = rand_vec(&mut rng, 4);
            put1(&db, "s", k, &v);
            live.insert(k, vec![v]);
        }
        // The worker takes the mark and finds the index busy.
        wait_until(name, || !state.has_wanted());
        std::thread::sleep(std::time::Duration::from_millis(200));
        assert_eq!(pending_on_disk(&db, "s"), 6, "{name}");
        drop(guard);
        assert_eq!(
            pending_after_waiting(&db, "s"),
            0,
            "{name}: rows left pending after the other drain finished"
        );
        check_connected(&db, "s", "idx", name);
        assert_self_recall(&db, "s", "idx", &live, name);
    }
}

/// Turning automatic upkeep off stops the worker between sub-batches; turning
/// it back on resumes the drain it interrupted, without a further write.
#[test]
fn upkeep_back_on_resumes_a_drain_the_off_switch_interrupted() {
    use smartstring::{LazyCompact, SmartString};
    for (name, db, _dir) in engines() {
        create_single(&db, "s", "deferred_maintenance: true, pending_cap: 256");
        db.set_hnsw_deferred_upkeep(false);
        let n = 100usize;
        let mut rng = StdRng::seed_from_u64(12);
        let mut live: BTreeMap<i64, Vec<Vec<f64>>> = BTreeMap::new();
        for k in 0..n as i64 {
            let v = rand_vec(&mut rng, 4);
            put1(&db, "s", k, &v);
            live.insert(k, vec![v]);
        }
        let id = idx_id(&db, "s");
        let state = deferred_state(&db);
        with_inner!(&db, inner => {
            // Hold the base relation so the worker blocks in its first
            // sub-batch, then turn upkeep off while it waits.
            let rel: SmartString<LazyCompact> = SmartString::from("s");
            let lock = inner.obtain_relation_locks(std::iter::once(&rel)).pop().unwrap();
            let rel_guard = lock
                .write_with_poison(&crate::runtime::db::Poison::default())
                .unwrap();
            db.set_hnsw_deferred_upkeep(true);
            // As a committing write marks the index.
            state.want(id);
            assert!(inner.hnsw_upkeep.ensure_worker(), "{name}: no worker");
            wait_until(name, || !state.has_wanted());
            std::thread::sleep(std::time::Duration::from_millis(300));
            db.set_hnsw_deferred_upkeep(false);
            drop(rel_guard);
        });
        // The worker finishes the sub-batch it had started, then stops.
        std::thread::sleep(std::time::Duration::from_millis(500));
        let stopped_at = pending_on_disk(&db, "s");
        assert!(
            stopped_at > 0 && stopped_at < n,
            "{name}: worker did not stop between sub-batches ({stopped_at} pending)"
        );
        std::thread::sleep(std::time::Duration::from_millis(300));
        assert_eq!(pending_on_disk(&db, "s"), stopped_at, "{name}: drained while off");
        db.set_hnsw_deferred_upkeep(true);
        assert_eq!(
            pending_after_waiting(&db, "s"),
            0,
            "{name}: the interrupted drain did not resume"
        );
        check_connected(&db, "s", "idx", name);
        assert_self_recall(&db, "s", "idx", &live, name);
    }
}

/// A panic in an automatic drain is handled as a failed drain: the worker
/// survives, the index backs off, the `Db` stays usable and an explicit
/// drain still empties PENDING. Where upkeep runs on the caller's thread,
/// the panic does not reach the caller of a write that has committed.
#[test]
fn a_panicking_drain_is_a_failed_drain() {
    use std::sync::atomic::Ordering;
    for (name, db, _dir) in engines() {
        create_single(&db, "s", "deferred_maintenance: true, pending_cap: 64");
        let state = deferred_state(&db);
        state.panic_next_drain.store(true, Ordering::Release);
        let mut rng = StdRng::seed_from_u64(13);
        let mut live: BTreeMap<i64, Vec<Vec<f64>>> = BTreeMap::new();
        for k in 0..6 {
            let v = rand_vec(&mut rng, 4);
            put1(&db, "s", k, &v);
            live.insert(k, vec![v]);
        }
        wait_until(name, || !state.panic_next_drain.load(Ordering::Acquire));
        // Marks set before the failure was recorded may still drain rows.
        wait_until(name, || !state.has_wanted());
        std::thread::sleep(std::time::Duration::from_millis(200));
        assert!(
            upkeep_link(&db).worker_running(),
            "{name}: the worker died with the panic"
        );
        let settled = check(&db, "s", "idx", name).pending_records;
        // Backed off: further writes do not start another drain.
        for k in 6..9 {
            let v = rand_vec(&mut rng, 4);
            put1(&db, "s", k, &v);
            live.insert(k, vec![v]);
        }
        std::thread::sleep(std::time::Duration::from_millis(300));
        assert_eq!(
            check(&db, "s", "idx", name).pending_records,
            settled + 3,
            "{name}"
        );
        assert_eq!(db.drain_hnsw_pending(None).unwrap(), settled + 3, "{name}");
        check_connected(&db, "s", "idx", name);
        assert_self_recall(&db, "s", "idx", &live, name);
    }

    // Upkeep on the caller's thread (a `Db` built with `Db::new`).
    let db = crate::Db::new(crate::storage::mem::MemStorage::default()).unwrap();
    db.initialize().unwrap();
    db.run_script(
        ":create s { id: Int => v: <F32; 4> }",
        Default::default(),
        ScriptMutability::Mutable,
    )
    .unwrap();
    db.run_script(
        "::hnsw create s:idx { dim: 4, dtype: F32, fields: [v], distance: L2, m: 8, ef_construction: 20, deferred_maintenance: true, pending_cap: 4 }",
        Default::default(),
        ScriptMutability::Mutable,
    )
    .unwrap();
    db.hnsw_deferred.panic_next_drain.store(true, Ordering::Release);
    for k in 0..2 {
        let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            db.run_script(
                &format!("?[id, v] <- [[{k}, vec([{k}.0, 1.0, 0.0, 0.0])]] :put s {{ id => v }}"),
                Default::default(),
                ScriptMutability::Mutable,
            )
        }));
        assert!(
            matches!(res, Ok(Ok(_))),
            "a committed write reported the drain's panic"
        );
    }
    assert!(!db.hnsw_deferred.panic_next_drain.load(Ordering::Acquire));
    assert_eq!(db.drain_hnsw_pending(None).unwrap(), 2);
}
