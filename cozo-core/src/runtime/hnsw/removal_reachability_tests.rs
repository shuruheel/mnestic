/*
 * Copyright 2026, The Mnestic Authors.
 *
 * This Source Code Form is subject to the terms of the Mozilla Public License, v. 2.0.
 * If a copy of the MPL was not distributed with this file,
 * You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! Mutation reachability: removing or inserting a vertex in a layout v2
//! graph must never cut another vertex off on layer 0.
//!
//! Through 0.21.0, a removal whose exact bypass plan could not meet the
//! degree cap fell back to one replacement edge per in-neighbour, which could
//! leave whole regions unreachable from the entry point: exhaustive search
//! then missed committed rows. Found by a randomized differential fuzz of
//! deferred maintenance (seed 37, m 3, ef_construction 8: a hub vertex
//! bridging two clusters lost, leaving 6 to 10 rows unreachable).
//!
//! Inserts too: when every neighbour of a new vertex declined its link back,
//! the orphan guard swapped out an edge whose target merely kept another
//! in-edge, which could cut a loop of rows off layer 0.
//!
//! The workloads below are seeded end to end, graph levels included
//! (`TestHnswLevelSeedGuard`), so each replays the same graph on every run
//! and engine. After every operation they check, on layer 0, that the entry
//! point reaches every vertex, that every vertex reaches the entry point
//! (layer 0 strongly connected: search may start layer 0 from any vertex the
//! upper layers lead to) and, through the structural verifier, that nothing
//! is unreachable or orphaned.

use std::collections::{BTreeMap, BTreeSet};

use rand::rngs::StdRng;
use rand::{Rng, SeedableRng};

use super::deferred_invariant_tests::{engines, run, verify_raw};
use super::TestHnswLevelSeedGuard;
use crate::data::value::DataValue;
use crate::{DbInstance, ScriptMutability};

type Layers = BTreeMap<i64, BTreeMap<Vec<u8>, Vec<Vec<u8>>>>;

fn lit(v: &[f32]) -> String {
    let parts: Vec<String> = v.iter().map(|x| format!("{x:?}")).collect();
    format!("vec([{}])", parts.join(", "))
}

/// Every layout v2 `OUT` record, by layer.
fn graph_layers(db: &DbInstance, rel: &str, idx: &str) -> Layers {
    fn go(tx: &crate::runtime::transact::SessionTx<'_>, rel: &str, idx: &str) -> Layers {
        let orig = tx.get_relation(rel, false).unwrap();
        let (idx_handle, _) = orig.hnsw_indices.get(idx).unwrap();
        let (lo, hi) = super::layout_v2::encode_out_range_bounds(idx_handle.id);
        let mut out: Layers = BTreeMap::new();
        tx.idx_range_visit(idx_handle, &lo, &hi, &mut |k, v| {
            let (layer, raw) = super::layout_v2::split_out_key(k)?;
            let rec = super::layout_v2::V2VertexRecord::decode(v)?;
            out.entry(layer).or_default().insert(
                raw.to_vec(),
                rec.entries.iter().map(|e| e.key_bytes.clone()).collect(),
            );
            Ok(true)
        })
        .unwrap();
        out
    }
    match db {
        DbInstance::Mem(inner) => go(&inner.transact().unwrap(), rel, idx),
        #[cfg(feature = "storage-sqlite")]
        DbInstance::Sqlite(inner) => go(&inner.transact().unwrap(), rel, idx),
        #[cfg(feature = "storage-rocksdb")]
        DbInstance::RocksDb(inner) => go(&inner.transact().unwrap(), rel, idx),
        #[allow(unreachable_patterns)]
        _ => panic!("unsupported test engine"),
    }
}

fn reach_count(adj: &BTreeMap<Vec<u8>, Vec<Vec<u8>>>, from: &[u8]) -> usize {
    let mut seen = BTreeSet::new();
    let mut stack = vec![from.to_vec()];
    seen.insert(from.to_vec());
    while let Some(u) = stack.pop() {
        for v in adj.get(&u).into_iter().flatten() {
            if seen.insert(v.clone()) {
                stack.push(v.clone());
            }
        }
    }
    seen.len()
}

/// Layer-0 health: `(vertices the entry point does not reach, vertices that
/// do not reach the entry point)`. Both zero means layer 0 is strongly
/// connected, so an exhaustive search finds every row from wherever the
/// upper layers lead it.
fn layer0_health(layers: &Layers) -> (usize, usize) {
    let Some((_, top)) = layers.iter().next() else {
        return (0, 0);
    };
    let ep = top.keys().next().unwrap();
    let Some(l0) = layers.get(&0) else {
        return (0, 0);
    };
    let mut rev: BTreeMap<Vec<u8>, Vec<Vec<u8>>> =
        l0.keys().map(|k| (k.clone(), Vec::new())).collect();
    for (u, outs) in l0 {
        for v in outs {
            rev.entry(v.clone()).or_default().push(u.clone());
        }
    }
    (
        l0.len() - reach_count(l0, ep),
        l0.len() - reach_count(&rev, ep),
    )
}

/// `hnsw.repair_fallback` warnings since the last call, as `(removal,
/// removal on layer 0, insertion)` counts; clears the ring.
fn fallbacks(db: &DbInstance) -> (usize, usize, usize) {
    let rows = run(db, "::warnings");
    let mut removal = 0;
    let mut removal_l0 = 0;
    let mut insertion = 0;
    for r in &rows.rows {
        if r[1].get_str() == Some("hnsw.repair_fallback") {
            let msg = r[2].get_str().unwrap_or_default();
            if msg.contains("removal") {
                removal += 1;
                if msg.contains("(layer 0)") {
                    removal_l0 += 1;
                }
            } else {
                insertion += 1;
            }
        }
    }
    run(db, "::warnings clear");
    (removal, removal_l0, insertion)
}

#[derive(Clone, Copy)]
enum Data {
    /// Coarse grid values in `[-1.5, 1.5]`.
    Grid,
    /// Two tight clusters far apart on the first axis, so a few vertices
    /// bridge them.
    Clusters,
}

#[derive(Clone, Copy)]
struct Workload {
    tt: bool,
    m: usize,
    ef_construction: usize,
    dim: usize,
    data: Data,
    seed: u64,
    /// Rows bulk-built by `::hnsw create` before the churn.
    initial: usize,
    steps: usize,
    /// Relative odds of an insert, a delete and a replace per step; an
    /// insert is forced while fewer than 6 rows are live.
    mix: (u32, u32, u32),
}

impl Workload {
    fn vector(&self, rng: &mut StdRng) -> Vec<f32> {
        match self.data {
            Data::Grid => (0..self.dim)
                .map(|_| rng.gen_range(-3i32..=3) as f32 / 2.0)
                .collect(),
            Data::Clusters => {
                let c = if rng.gen_bool(0.5) { 10.0 } else { -10.0 };
                (0..self.dim)
                    .map(|i| {
                        let centre = if i == 0 { c } else { 0.0 };
                        centre + rng.gen_range(-2i32..=2) as f32 / 2.0
                    })
                    .collect()
            }
        }
    }
}

#[derive(Default, Debug)]
struct Outcome {
    removals: usize,
    /// Removals (deletes, and replaces whose insertion did not fall back)
    /// after which a healthy layer 0 no longer was.
    removal_breaks: Vec<String>,
    /// Operations whose insertion fell back and broke layer 0 (a separate,
    /// insertion-side weakness); the graph is rebuilt and the run continues.
    insertion_breaks: Vec<String>,
    removal_fallbacks: usize,
    removal_fallbacks_layer0: usize,
}

/// Run `w` on `db` and report what each operation did to layer 0.
fn run_workload(db: &DbInstance, engine: &str, w: Workload) -> Outcome {
    let _levels = TestHnswLevelSeedGuard::set(w.seed ^ 0x5eed);
    let rel = format!("w{}_{}_{}_{}", w.tt as u8, w.m, w.ef_construction, w.seed);
    let dim = w.dim;
    if w.tt {
        run(
            db,
            &format!(":create {rel} {{ id: Int, tt: TxTime => v: <F32; {dim}> }}"),
        );
    } else {
        run(
            db,
            &format!(":create {rel} {{ id: Int => v: <F32; {dim}> }}"),
        );
    }
    let create = format!(
        "::hnsw create {rel}:i {{ dim: {dim}, dtype: F32, fields: [v], distance: L2, m: {}, \
         ef_construction: {}, layout: 2 }}",
        w.m, w.ef_construction
    );
    let mut rng = StdRng::seed_from_u64(w.seed);
    let mut live: BTreeMap<i64, Vec<f32>> = BTreeMap::new();
    let mut next = 0i64;
    if w.initial > 0 {
        let rows: Vec<String> = (0..w.initial)
            .map(|_| {
                let v = w.vector(&mut rng);
                let s = format!("[{next}, {}]", lit(&v));
                live.insert(next, v);
                next += 1;
                s
            })
            .collect();
        run(
            db,
            &format!("?[id, v] <- [{}] :put {rel} {{ id => v }}", rows.join(", ")),
        );
    }
    run(db, &create);
    fallbacks(db);
    let mut out = Outcome::default();
    let (p_ins, p_del, p_rep) = w.mix;
    for step in 0..w.steps {
        let roll = rng.gen_range(0..(p_ins + p_del + p_rep));
        let what;
        if live.len() < 6 || roll < p_ins {
            let v = w.vector(&mut rng);
            run(
                db,
                &format!(
                    "?[id, v] <- [[{next}, {}]] :put {rel} {{ id => v }}",
                    lit(&v)
                ),
            );
            what = format!("insert {next}");
            live.insert(next, v);
            next += 1;
        } else {
            let keys: Vec<i64> = live.keys().copied().collect();
            let id = keys[rng.gen_range(0..keys.len())];
            if roll < p_ins + p_del {
                run(db, &format!("?[id] <- [[{id}]] :rm {rel} {{ id }}"));
                what = format!("delete {id}");
                live.remove(&id);
            } else {
                let v = w.vector(&mut rng);
                run(
                    db,
                    &format!("?[id, v] <- [[{id}, {}]] :put {rel} {{ id => v }}", lit(&v)),
                );
                what = format!("replace {id}");
                live.insert(id, v);
            }
            out.removals += 1;
        }
        let (fb_removal, fb_removal_l0, fb_insertion) = fallbacks(db);
        out.removal_fallbacks += fb_removal;
        out.removal_fallbacks_layer0 += fb_removal_l0;
        let health = layer0_health(&graph_layers(db, &rel, "i"));
        let rep = verify_raw(db, &rel, "i").0.unwrap();
        assert_eq!(
            rep.layer0_vertices,
            live.len(),
            "{engine} {rel} step {step}"
        );
        let broken =
            health != (0, 0) || rep.unreachable_from_ep > 0 || rep.bottom_layer_orphans > 0;
        if !broken {
            continue;
        }
        let desc = format!(
            "{engine} {rel} step {step} ({what}): entry point misses {}, {} cannot reach it, \
             verifier unreachable {} orphans {}",
            health.0, health.1, rep.unreachable_from_ep, rep.bottom_layer_orphans
        );
        if what.starts_with("insert") || fb_insertion > 0 {
            out.insertion_breaks.push(desc);
        } else {
            out.removal_breaks.push(desc);
        }
        // Continue from a rebuilt (strongly connected) graph so every break
        // is attributed to the operation that caused it.
        run(db, &format!("::reindex {rel}"));
        assert_eq!(layer0_health(&graph_layers(db, &rel, "i")), (0, 0));
    }
    // The user-visible guarantee: an exhaustive search returns every row.
    let k = live.len() + 8;
    let want: BTreeSet<i64> = live.keys().copied().collect();
    for (id, v) in live.iter().take(8) {
        let params = BTreeMap::from([(
            "q".to_string(),
            DataValue::List(v.iter().map(|x| DataValue::from(*x as f64)).collect()),
        )]);
        let rows = db
            .run_script(
                &format!("?[id] := ~{rel}:i{{id | query: vec($q), k: {k}, ef: {k}}}"),
                params,
                ScriptMutability::Immutable,
            )
            .unwrap();
        let got: BTreeSet<i64> = rows.rows.iter().map(|r| r[0].get_int().unwrap()).collect();
        assert_eq!(got, want, "{engine} {rel}: exhaustive search from row {id}");
    }
    out
}

/// Seeded churn workloads in which, through 0.21.0, single-row deletes and
/// replaces fell back to one-edge reconnection on layer 0 and left rows
/// unreachable (m 2: the layer-0 cap is 4). Every engine, plain and
/// transaction-time relations.
#[test]
fn removal_never_disconnects_layer0_seeded() {
    let cases = [
        (2usize, 4usize, 6u64, 50usize),
        (2, 4, 8, 96),
        (2, 8, 2, 45),
    ];
    for (engine, db, _dir) in engines() {
        for tt in [false, true] {
            for (m, ef_construction, seed, steps) in cases {
                let w = Workload {
                    tt,
                    m,
                    ef_construction,
                    dim: 2,
                    data: Data::Clusters,
                    seed,
                    initial: 0,
                    steps,
                    mix: (2, 1, 1),
                };
                let out = run_workload(&db, engine, w);
                assert!(out.removal_breaks.is_empty(), "{:#?}", out.removal_breaks);
                assert_eq!(
                    out.removal_fallbacks, 0,
                    "{engine} tt={tt} seed={seed}: {out:?}"
                );
            }
        }
    }
}

/// Seeded workloads in which, through 0.21.0, an insert (or the insert half
/// of a replace) cut layer 0: every neighbour of the new vertex declined its
/// back-link at the degree cap, and the orphan guard then swapped out an edge
/// whose target merely kept another in-edge, which a vertex only that edge
/// reached could be providing. Every engine, plain and transaction-time.
#[test]
fn insert_never_disconnects_layer0_seeded() {
    // (data, dim, m, ef_construction, seed, steps, mix)
    let cases = [
        (
            Data::Clusters,
            2usize,
            2usize,
            4usize,
            5u64,
            85usize,
            (2u32, 1u32, 1u32),
        ),
        (Data::Clusters, 4, 2, 8, 19, 98, (2, 1, 1)),
        (Data::Grid, 2, 2, 4, 11, 94, (6, 1, 1)),
    ];
    for (engine, db, _dir) in engines() {
        for tt in [false, true] {
            for (data, dim, m, ef_construction, seed, steps, mix) in cases {
                let out = run_workload(
                    &db,
                    engine,
                    Workload {
                        tt,
                        m,
                        ef_construction,
                        dim,
                        data,
                        seed,
                        initial: 0,
                        steps,
                        mix,
                    },
                );
                assert!(
                    out.insertion_breaks.is_empty() && out.removal_breaks.is_empty(),
                    "{:#?}",
                    (out.insertion_breaks, out.removal_breaks)
                );
            }
        }
    }
}

/// Delete-heavy churn over a bulk-built graph: most operations delete or
/// replace rows, and no removal may leave a vertex the verifier reports
/// unreachable or orphaned, or break layer-0 strong connectivity.
#[test]
fn delete_heavy_churn_keeps_every_row_reachable() {
    let mut removals = 0;
    let mut layer0_fallbacks = 0;
    let mut breaks = Vec::new();
    for seed in 0..6u64 {
        for (m, data, dim) in [(2usize, Data::Clusters, 2usize), (3, Data::Grid, 4)] {
            let db = DbInstance::new("mem", "", Default::default()).unwrap();
            let out = run_workload(
                &db,
                "mem",
                Workload {
                    tt: seed % 2 == 1,
                    m,
                    ef_construction: 4,
                    dim,
                    data,
                    seed: 100 + seed,
                    initial: 80,
                    steps: 120,
                    mix: (2, 6, 2),
                },
            );
            removals += out.removals;
            layer0_fallbacks += out.removal_fallbacks_layer0;
            breaks.extend(out.removal_breaks);
            breaks.extend(out.insertion_breaks);
        }
    }
    assert!(removals > 500, "{removals}");
    assert!(breaks.is_empty(), "{breaks:#?}");
    assert_eq!(layer0_fallbacks, 0);
}

/// Sweep for measuring how often removals break layer 0 (not run by
/// default): `cargo test -p mnestic --lib sweep_removal_reachability --
/// --ignored --nocapture`, `SWEEP_SEEDS` seeds per configuration.
/// Counts removals and insertions that break layer 0 (both should be 0).
#[test]
#[ignore]
fn sweep_removal_reachability() {
    let seeds: u64 = std::env::var("SWEEP_SEEDS")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(20);
    // `SWEEP_MIX=6,1,1` weights inserts over deletes and replaces.
    let mix: Vec<u32> = std::env::var("SWEEP_MIX")
        .unwrap_or_else(|_| "2,1,1".to_string())
        .split(',')
        .map(|x| x.trim().parse().unwrap())
        .collect();
    for (data, dim) in [
        (Data::Grid, 4usize),
        (Data::Grid, 2),
        (Data::Clusters, 2),
        (Data::Clusters, 4),
    ] {
        for tt in [false, true] {
            for m in [2usize, 3, 4] {
                for ef_construction in [4usize, 8] {
                    let db = DbInstance::new("mem", "", Default::default()).unwrap();
                    let mut total = Outcome::default();
                    for seed in 0..seeds {
                        let out = run_workload(
                            &db,
                            "mem",
                            Workload {
                                tt,
                                m,
                                ef_construction,
                                dim,
                                data,
                                seed,
                                initial: 0,
                                steps: 150,
                                mix: (mix[0], mix[1], mix[2]),
                            },
                        );
                        total.removals += out.removals;
                        total.removal_fallbacks += out.removal_fallbacks;
                        total.removal_fallbacks_layer0 += out.removal_fallbacks_layer0;
                        total.insertion_breaks.extend(out.insertion_breaks);
                        total.removal_breaks.extend(out.removal_breaks);
                    }
                    for b in total.removal_breaks.iter().chain(&total.insertion_breaks) {
                        eprintln!("BREAK seed-run {b}");
                    }
                    eprintln!(
                        "SWEEP dim={dim} clustered={} tt={tt} m={m} efc={ef_construction}: \
                         removals {} removal_breaks {} removal_fallbacks {} (layer 0: {}) insertion_breaks {}",
                        matches!(data, Data::Clusters),
                        total.removals,
                        total.removal_breaks.len(),
                        total.removal_fallbacks,
                        total.removal_fallbacks_layer0,
                        total.insertion_breaks.len()
                    );
                }
            }
        }
    }
}
