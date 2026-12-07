/*
 * Copyright 2026, The Mnestic Authors.
 *
 * This Source Code Form is subject to the terms of the Mozilla Public License, v. 2.0.
 * If a copy of the MPL was not distributed with this file,
 * You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! `::hnsw verify` on undamaged indexes under real workloads (from the PR #133
//! review probes): no error finding after random puts, replaces and deletes
//! on both layouts, every distance, list-of-vector, filtered, composite-key,
//! `Validity` and transaction-time relations, concurrent writers and builds
//! during writes; plus its options, budgets and summary action (the damage
//! cases the review found are D17–D19 in the parent module). Orphan and
//! unreachable warnings are tolerated after incremental maintenance: an
//! undamaged index can have them (design doc F1). A fresh bulk build
//! (`::hnsw create` over existing rows, `::reindex`) must have none: the bulk
//! builder links every layer-0 vertex (`hnsw_build.rs`,
//! `repair_connectivity`). Runs on SQLite and RocksDB.

use super::*;

struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }
    fn f(&mut self) -> f32 {
        ((self.next() >> 11) as f64 / (1u64 << 53) as f64) as f32 * 2.0 - 1.0
    }
    fn vec(&mut self, dim: usize, coarse: bool) -> Vec<f32> {
        (0..dim)
            .map(|_| {
                if coarse {
                    (self.below(3) as f32) - 1.0
                } else {
                    self.f()
                }
            })
            .collect()
    }
}

fn backends_rs() -> Vec<Fixture> {
    backends().into_iter().filter(|f| f.name != "mem").collect()
}

type Finding = (String, String, String, String, String);

fn vfy(db: &DbInstance, target: &str) -> (String, Vec<Finding>) {
    let out = db
        .run_script(
            &format!("::hnsw verify {target} {{ limit: 100000 }}"),
            BTreeMap::new(),
            ScriptMutability::Immutable,
        )
        .unwrap_or_else(|e| panic!("verify failed: {e:?}"));
    let status = match &out.rows[0][8] {
        DataValue::Json(j) => j.0["status"].to_string(),
        _ => panic!(),
    };
    let f = out.rows[1..]
        .iter()
        .map(|r| {
            (
                r[1].get_str().unwrap().to_string(),
                r[2].get_str().unwrap().to_string(),
                format!("{:?}", r[4]),
                format!("{:?}", r[5]),
                r[6].get_str().unwrap().to_string(),
            )
        })
        .collect();
    (status, f)
}

/// Anything other than orphan/unreachable warnings and the v1 info finding.
fn serious(f: &[Finding]) -> Vec<Finding> {
    f.iter()
        .filter(|x| {
            !(x.1 == "hnsw.orphan"
                || x.1 == "hnsw.unreachable"
                || x.1 == "hnsw.limited_verification")
        })
        .cloned()
        .collect()
}

/// Everything but the v1 info finding: what a freshly bulk-built index may
/// report (orphan and unreachable included, which the builder now prevents
/// on layer 0).
fn after_bulk_build(f: &[Finding]) -> Vec<Finding> {
    f.iter()
        .filter(|x| x.1 != "hnsw.limited_verification")
        .cloned()
        .collect()
}

fn vparam(v: &[f32], f64v: bool) -> DataValue {
    if f64v {
        DataValue::Vec(Vector::F64(ndarray::Array1::from(
            v.iter().map(|x| *x as f64).collect::<Vec<_>>(),
        )))
    } else {
        dv(v)
    }
}

struct Cfg {
    name: &'static str,
    layout: u8,
    distance: &'static str,
    m: usize,
    extra: &'static str,
    coarse: bool,
    bulk_first: bool,
    f64v: bool,
}

fn random_workload(fx: &Fixture, cfg: &Cfg, seed: u64) -> Vec<(String, Vec<Finding>)> {
    let db = &fx.db;
    let dim = 6;
    let dt = if cfg.f64v { "F64" } else { "F32" };
    run(db, &format!(":create w {{ id: Int => v: <{dt}; {dim}> }}"));
    let idx = format!(
        "::hnsw create w:idx {{ fields: [v], dim: {dim}, m: {}, dtype: {dt}, distance: {}, \
         ef_construction: 16, layout: {} {} }}",
        cfg.m, cfg.distance, cfg.layout, cfg.extra
    );
    let mut rng = Rng(seed);
    let put = |rows: Vec<(i64, Vec<f32>)>| {
        let rows = rows
            .iter()
            .map(|(id, v)| DataValue::List(vec![DataValue::from(*id), vparam(v, cfg.f64v)]))
            .collect();
        let params = BTreeMap::from([("rows".to_string(), DataValue::List(rows))]);
        try_run(db, "?[id, v] <- $rows :put w { id => v }", params).unwrap();
    };
    let rm = |ids: Vec<i64>| {
        let rows = ids
            .iter()
            .map(|id| DataValue::List(vec![DataValue::from(*id)]))
            .collect();
        let params = BTreeMap::from([("rows".to_string(), DataValue::List(rows))]);
        try_run(db, "?[id] <- $rows :rm w { id }", params).unwrap();
    };
    let mut bad = vec![];
    if cfg.bulk_first {
        let rows = (0..150).map(|i| (i, rng.vec(dim, cfg.coarse))).collect();
        put(rows);
        run(db, &idx);
        let (st, f) = vfy(db, "w:idx");
        let s = after_bulk_build(&f);
        if !s.is_empty() {
            bad.push((
                format!(
                    "{} {} seed={seed} after bulk build status={st}",
                    fx.name, cfg.name
                ),
                s,
            ));
        }
    } else {
        run(db, &idx);
    }
    for round in 0..12 {
        // batch put (new + replace)
        let n = 1 + rng.below(40) as usize;
        let rows: Vec<_> = (0..n)
            .map(|_| (rng.below(250) as i64, rng.vec(dim, cfg.coarse)))
            .collect();
        let mut seen = std::collections::BTreeMap::new();
        for (i, v) in rows {
            seen.insert(i, v);
        }
        put(seen.into_iter().collect());
        // single puts
        for _ in 0..rng.below(10) {
            put(vec![(rng.below(250) as i64, rng.vec(dim, cfg.coarse))]);
        }
        // batch delete
        let k = rng.below(30) as usize;
        let mut ids: Vec<i64> = (0..k).map(|_| rng.below(250) as i64).collect();
        ids.sort();
        ids.dedup();
        rm(ids);
        for _ in 0..rng.below(8) {
            rm(vec![rng.below(250) as i64]);
        }
        let (st, f) = vfy(db, "w:idx");
        let s = serious(&f);
        if !s.is_empty() {
            bad.push((
                format!(
                    "{} {} seed={seed} round={round} status={st}",
                    fx.name, cfg.name
                ),
                s,
            ));
        }
    }
    if cfg.layout == 2 {
        run(db, "::reindex w");
        let (st, f) = vfy(db, "w:idx");
        let s = after_bulk_build(&f);
        if !s.is_empty() {
            bad.push((
                format!(
                    "{} {} seed={seed} after reindex status={st}",
                    fx.name, cfg.name
                ),
                s,
            ));
        }
    }
    bad
}

#[test]
fn random_workloads_report_no_errors() {
    let cfgs = [
        Cfg {
            name: "v2 L2 m4",
            layout: 2,
            distance: "L2",
            m: 4,
            extra: "",
            coarse: false,
            bulk_first: false,
            f64v: false,
        },
        Cfg {
            name: "v2 L2 m4 coarse",
            layout: 2,
            distance: "L2",
            m: 4,
            extra: "",
            coarse: true,
            bulk_first: false,
            f64v: false,
        },
        Cfg {
            name: "v2 Cos m6",
            layout: 2,
            distance: "Cosine",
            m: 6,
            extra: "",
            coarse: false,
            bulk_first: false,
            f64v: false,
        },
        Cfg {
            name: "v2 IP m4",
            layout: 2,
            distance: "IP",
            m: 4,
            extra: "",
            coarse: false,
            bulk_first: false,
            f64v: false,
        },
        Cfg {
            name: "v2 L2 m4 extend+keep",
            layout: 2,
            distance: "L2",
            m: 4,
            extra: ", extend_candidates: true, keep_pruned_connections: true",
            coarse: false,
            bulk_first: false,
            f64v: false,
        },
        Cfg {
            name: "v2 L2 m4 keep",
            layout: 2,
            distance: "L2",
            m: 4,
            extra: ", keep_pruned_connections: true",
            coarse: true,
            bulk_first: false,
            f64v: false,
        },
        Cfg {
            name: "v2 L2 m4 bulk",
            layout: 2,
            distance: "L2",
            m: 4,
            extra: "",
            coarse: false,
            bulk_first: true,
            f64v: false,
        },
        Cfg {
            name: "v2 Cos m4 bulk coarse",
            layout: 2,
            distance: "Cosine",
            m: 4,
            extra: "",
            coarse: true,
            bulk_first: true,
            f64v: false,
        },
        Cfg {
            name: "v2 L2 F64",
            layout: 2,
            distance: "L2",
            m: 4,
            extra: "",
            coarse: false,
            bulk_first: false,
            f64v: true,
        },
        Cfg {
            name: "v1 L2 m4",
            layout: 1,
            distance: "L2",
            m: 4,
            extra: "",
            coarse: false,
            bulk_first: false,
            f64v: false,
        },
        Cfg {
            name: "v1 Cos m4 bulk coarse",
            layout: 1,
            distance: "Cosine",
            m: 4,
            extra: "",
            coarse: true,
            bulk_first: true,
            f64v: false,
        },
    ];
    let mut all = vec![];
    for cfg in &cfgs {
        for seed in [0x1234_5678u64, 0x9abc_def1] {
            for fx in backends_rs() {
                all.extend(random_workload(&fx, cfg, seed));
            }
        }
    }
    for (ctx, f) in &all {
        eprintln!("FP? {ctx}");
        for x in f.iter().take(5) {
            eprintln!("    {x:?}");
        }
        eprintln!("    ({} findings)", f.len());
    }
    assert!(all.is_empty(), "{} non-clean verifications", all.len());
}

/// Measurement, not a gate: orphan/unreachable warnings on undamaged
/// indexes, incremental and after `::reindex` (the latter now always zero;
/// gated in `random_workloads_report_no_errors`).
#[test]
#[ignore]
fn warning_rate_on_healthy_indexes() {
    for fx in backends_rs() {
        let db = &fx.db;
        run(db, ":create w { id: Int => v: <F32; 6> }");
        run(db, "::hnsw create w:idx { fields: [v], dim: 6, m: 4, dtype: F32, distance: L2, ef_construction: 16 }");
        let mut rng = Rng(42);
        let rows: Vec<DataValue> = (0..400)
            .map(|i| DataValue::List(vec![DataValue::from(i as i64), dv(&rng.vec(6, true))]))
            .collect();
        let params = BTreeMap::from([("rows".to_string(), DataValue::List(rows))]);
        try_run(db, "?[id, v] <- $rows :put w { id => v }", params).unwrap();
        let (st, f) = vfy(db, "w:idx");
        eprintln!(
            "[{}] incremental coarse 400 rows: status {st}, {} findings: {:?}",
            fx.name,
            f.len(),
            f.iter().map(|x| &x.1).collect::<BTreeSet<_>>()
        );
        run(db, "::reindex w");
        let (st, f) = vfy(db, "w:idx");
        eprintln!(
            "[{}] after reindex: status {st}, {} findings: {:?}",
            fx.name,
            f.len(),
            f.iter().map(|x| &x.1).collect::<BTreeSet<_>>()
        );
    }
}

#[test]
fn list_filter_composite_validity_and_txtime_relations_report_no_errors() {
    let mut bad = vec![];
    for fx in backends_rs() {
        let db = &fx.db;
        let mut rng = Rng(7);
        // list of vectors + filter + composite key
        run(
            db,
            ":create lv { a: String, b: Int => tag: Int, vs: [<F32; 4>]? }",
        );
        run(db, "::hnsw create lv:idx { fields: [vs], dim: 4, m: 4, dtype: F32, distance: L2, ef_construction: 16, filter: tag > 0 }");
        for round in 0..15 {
            let mut rows = vec![];
            for _ in 0..20 {
                let a = format!("k{}", rng.below(5));
                let b = rng.below(30) as i64;
                let tag = rng.below(3) as i64 - 1;
                let nv = rng.below(4);
                let vs = if nv == 3 {
                    DataValue::Null
                } else {
                    DataValue::List((0..nv).map(|_| dv(&rng.vec(4, false))).collect())
                };
                rows.push(DataValue::List(vec![
                    DataValue::from(a),
                    DataValue::from(b),
                    DataValue::from(tag),
                    vs,
                ]));
            }
            // dedupe keys within batch
            let mut m = BTreeMap::new();
            for r in rows {
                if let DataValue::List(l) = &r {
                    m.insert((l[0].clone(), l[1].clone()), r.clone());
                }
            }
            let params = BTreeMap::from([(
                "rows".to_string(),
                DataValue::List(m.into_values().collect()),
            )]);
            try_run(
                db,
                "?[a, b, tag, vs] <- $rows :put lv { a, b => tag, vs }",
                params,
            )
            .unwrap();
            let k = format!("k{}", rng.below(5));
            let b = rng.below(30) as i64;
            run(db, &format!("?[a, b] <- [['{k}', {b}]] :rm lv {{ a, b }}"));
            let (st, f) = vfy(db, "lv:idx");
            let s = serious(&f);
            if !s.is_empty() {
                bad.push((format!("{} list/filter round {round} {st}", fx.name), s));
            }
        }
        // validity relation
        run(db, ":create vr { id: Int, at: Validity => v: <F32; 4> }");
        run(db, "::hnsw create vr:idx { fields: [v], dim: 4, m: 4, dtype: F32, distance: L2, ef_construction: 16 }");
        for round in 0..10 {
            for i in 0..10 {
                let id = rng.below(15);
                let t = round * 10 + i + 1;
                let params = BTreeMap::from([("v".to_string(), dv(&rng.vec(4, false)))]);
                try_run(
                    db,
                    &format!("?[id, at, v] <- [[{id}, [{t}, true], $v]] :put vr {{ id, at => v }}"),
                    params,
                )
                .unwrap();
            }
            let id = rng.below(15);
            let _ = try_run(db, &format!("?[id, at, v] <- [[{id}, [{}, false], vec([0,0,0,0])]] :put vr {{ id, at => v }}", round * 10 + 10), BTreeMap::new());
            let (st, f) = vfy(db, "vr:idx");
            let s = serious(&f);
            if !s.is_empty() {
                bad.push((format!("{} validity round {round} {st}", fx.name), s));
            }
        }
        // transaction-time relation
        run(db, ":create tr { id: Int, tt: TxTime => v: <F32; 4> }");
        run(db, "::hnsw create tr:idx { fields: [v], dim: 4, m: 4, dtype: F32, distance: L2, ef_construction: 16 }");
        for round in 0..10 {
            for _ in 0..8 {
                let id = rng.below(20);
                let params = BTreeMap::from([("v".to_string(), dv(&rng.vec(4, false)))]);
                try_run(
                    db,
                    &format!("?[id, v] <- [[{id}, $v]] :put tr {{ id => v }}"),
                    params,
                )
                .unwrap();
            }
            let id = rng.below(20);
            let _ = try_run(
                db,
                &format!("?[id] <- [[{id}]] :rm tr {{ id }}"),
                BTreeMap::new(),
            );
            let (st, f) = vfy(db, "tr:idx");
            let s = serious(&f);
            if !s.is_empty() {
                bad.push((format!("{} tt round {round} {st}", fx.name), s));
            }
        }
        // A retraction removes the row from the current view and the index.
        try_run(
            db,
            "?[id, at, v] <- [[1, [1000, false], vec([0,0,0,0])]] :put vr { id, at => v }",
            BTreeMap::new(),
        )
        .unwrap();
        let (st, f) = vfy(db, "vr:idx");
        assert!(
            serious(&f).is_empty(),
            "[{}] after retraction {st}: {f:?}",
            fx.name
        );
    }
    for (ctx, f) in &bad {
        eprintln!("FP? {ctx}");
        for x in f.iter().take(5) {
            eprintln!("    {x:?}");
        }
        eprintln!("    ({} findings)", f.len());
    }
    assert!(bad.is_empty());
}

#[test]
fn imperative_scripts_and_option_errors() {
    let fx = &backends_rs()[0];
    let db = &fx.db;
    setup(db, HNSW_LAYOUT_V2);
    let r = verify_script(db, "{::hnsw verify pts:idx}").unwrap();
    assert_eq!(r.rows[0][6], DataValue::from("clean"));
    // In a mutable imperative script it sees the script's own uncommitted write.
    let r = db
        .run_script(
            "{?[id, v] <- [[1000, vec([0.1,0.2,0.3,0.4,0.5,0.6,0.7,0.8])]] :put pts {id => v}} \
             {::hnsw verify pts:idx}",
            BTreeMap::new(),
            ScriptMutability::Mutable,
        )
        .unwrap();
    assert_eq!(summary_stats(&r)["base_rows_checked"], N + 1);
    assert_eq!(summary_stats(&r)["status"], "clean");
    for (script, needle) in [
        ("::hnsw verify pts:idx { limit: -1 }", "Invalid limit"),
        ("::hnsw verify pts:idx { limit: 1.5 }", "Invalid limit"),
        ("::hnsw verify pts:idx { limit: 100001 }", "Invalid limit"),
        ("::hnsw verify pts:idx { foo: 1 }", "Invalid option"),
        ("::hnsw verify pts", "unexpected input"),
    ] {
        assert_err_contains(verify_script(db, script), needle);
    }
    assert_eq!(
        verify_script(db, "::hnsw verify pts:idx {}")
            .unwrap()
            .rows
            .len(),
        1
    );
    let max = verify_script(db, "::hnsw verify pts:idx { limit: 100000 }").unwrap();
    assert_eq!(summary_stats(&max)["limit"], 100_000);
    assert_err_contains(
        db.verify_hnsw_index("pts", "idx", Some(100_001))
            .map_err(|e| format!("{e:?}")),
        "Invalid limit",
    );
    run(db, "::access_level hidden pts");
    // The index lookup runs before the access check: a hidden relation's
    // index names are not secret from `::indices` either.
    assert_err_contains(
        verify_script(db, "::hnsw verify pts:nope"),
        "no HNSW index named",
    );
    run(db, "::access_level normal pts");
}

/// Verify concurrently with writers (RocksDB snapshot reads).
#[test]
fn concurrent_writers_rocksdb_report_no_errors() {
    let Some(fx) = backends().into_iter().find(|f| f.name == "rocksdb") else {
        return;
    };
    let db = fx.db.clone();
    run(&db, ":create w { id: Int => v: <F32; 6> }");
    run(&db, "::hnsw create w:idx { fields: [v], dim: 6, m: 4, dtype: F32, distance: L2, ef_construction: 16 }");
    {
        let mut rng = Rng(99);
        let rows: Vec<DataValue> = (0..300)
            .map(|i| DataValue::List(vec![DataValue::from(i as i64), dv(&rng.vec(6, false))]))
            .collect();
        let params = BTreeMap::from([("rows".to_string(), DataValue::List(rows))]);
        try_run(&db, "?[id, v] <- $rows :put w { id => v }", params).unwrap();
    }
    let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let mut handles = vec![];
    for t in 0..3u64 {
        let db = db.clone();
        let stop = stop.clone();
        handles.push(std::thread::spawn(move || {
            let mut rng = Rng(0x5555 + t * 7919);
            let mut n = 0;
            while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                let id = rng.below(300) as i64;
                if rng.below(4) == 0 {
                    let _ = try_run(
                        &db,
                        &format!("?[id] <- [[{id}]] :rm w {{ id }}"),
                        BTreeMap::new(),
                    );
                } else {
                    let params = BTreeMap::from([("v".to_string(), dv(&rng.vec(6, false)))]);
                    let _ = try_run(
                        &db,
                        &format!("?[id, v] <- [[{id}, $v]] :put w {{ id => v }}"),
                        params,
                    );
                }
                n += 1;
            }
            n
        }));
    }
    let mut bad = vec![];
    for i in 0..150 {
        let (st, f) = vfy(&db, "w:idx");
        let s = serious(&f);
        if !s.is_empty() {
            bad.push((i, st, s));
        }
    }
    stop.store(true, std::sync::atomic::Ordering::Relaxed);
    let ops: usize = handles.into_iter().map(|h| h.join().unwrap()).sum();
    eprintln!("writer ops: {ops}");
    for (i, st, s) in &bad {
        eprintln!(
            "FP? iter {i} {st}: {:?}",
            s.iter().take(4).collect::<Vec<_>>()
        );
    }
    assert!(bad.is_empty());
}

/// The Db default memory budget and timeout stop the check, through the
/// sysop and the Rust method; without them it completes.
#[test]
fn db_default_budgets_stop_the_check() {
    for fx in backends_rs() {
        let db = &fx.db;
        run(db, ":create w { id: Int => v: <F32; 6> }");
        run(
            db,
            "::hnsw create w:idx { fields: [v], dim: 6, m: 4, dtype: F32, distance: L2, \
             ef_construction: 16 }",
        );
        let mut rng = Rng(99);
        let rows: Vec<DataValue> = (0..3000)
            .map(|i| DataValue::List(vec![DataValue::from(i as i64), dv(&rng.vec(6, false))]))
            .collect();
        let params = BTreeMap::from([("rows".to_string(), DataValue::List(rows))]);
        try_run(db, "?[id, v] <- $rows :put w { id => v }", params).unwrap();
        db.set_default_query_mem_limit(Some(50_000));
        assert_err_contains(verify_script(db, "::hnsw verify w:idx"), "memory budget");
        assert_err_contains(
            db.verify_hnsw_index("w", "idx", None)
                .map_err(|e| format!("{e:?}")),
            "memory budget",
        );
        db.set_default_query_mem_limit(None);
        db.set_default_query_timeout(Some(0.001));
        assert_err_contains(verify_script(db, "::hnsw verify w:idx"), "time budget");
        db.set_default_query_timeout(None);
        let out = verify_script(db, "::hnsw verify w:idx").unwrap();
        assert_eq!(
            summary_stats(&out)["base_rows_checked"],
            3000,
            "[{}]",
            fx.name
        );
    }
}

/// Build an index on RocksDB (off-lock path) while writers mutate the base.
#[test]
fn build_during_writes_rocksdb_reports_no_errors() {
    for rep in 0..3u64 {
        let Some(fx) = backends().into_iter().find(|f| f.name == "rocksdb") else {
            return;
        };
        let db = fx.db.clone();
        run(&db, ":create w { id: Int => v: <F32; 6> }");
        let mut rng = Rng(1234 + rep);
        let rows: Vec<DataValue> = (0..2000)
            .map(|i| DataValue::List(vec![DataValue::from(i as i64), dv(&rng.vec(6, false))]))
            .collect();
        let params = BTreeMap::from([("rows".to_string(), DataValue::List(rows))]);
        try_run(&db, "?[id, v] <- $rows :put w { id => v }", params).unwrap();
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let h = {
            let db = db.clone();
            let stop = stop.clone();
            std::thread::spawn(move || {
                let mut rng = Rng(0x7777 + rep);
                let mut n = 0;
                while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                    let id = rng.below(2200) as i64;
                    if rng.below(3) == 0 {
                        let _ = try_run(
                            &db,
                            &format!("?[id] <- [[{id}]] :rm w {{ id }}"),
                            BTreeMap::new(),
                        );
                    } else {
                        let params = BTreeMap::from([("v".to_string(), dv(&rng.vec(6, false)))]);
                        let _ = try_run(
                            &db,
                            &format!("?[id, v] <- [[{id}, $v]] :put w {{ id => v }}"),
                            params,
                        );
                    }
                    n += 1;
                }
                n
            })
        };
        std::thread::sleep(std::time::Duration::from_millis(20));
        run(&db, "::hnsw create w:idx { fields: [v], dim: 6, m: 4, dtype: F32, distance: L2, ef_construction: 16 }");
        std::thread::sleep(std::time::Duration::from_millis(200));
        stop.store(true, std::sync::atomic::Ordering::Relaxed);
        let n = h.join().unwrap();
        let (st, f) = vfy(&db, "w:idx");
        let s = serious(&f);
        eprintln!(
            "rep {rep}: writer ops {n}, status {st}, serious {}: {:?}",
            s.len(),
            s.iter().take(4).collect::<Vec<_>>()
        );
        assert!(s.is_empty());
    }
}

/// Empty, single-vertex, duplicate-vector and emptied indexes are clean.
#[test]
fn tiny_and_emptied_indexes_are_clean() {
    for layout in [1u8, 2] {
        for fx in backends_rs() {
            let db = &fx.db;
            let clean = |what: &str| {
                let (st, f) = vfy(db, "w:idx");
                assert_eq!(st, "\"clean\"", "[{} v{layout}] {what}: {f:?}", fx.name);
                assert!(
                    f.iter().all(|x| x.0 == "info"),
                    "[{} v{layout}] {what}: {f:?}",
                    fx.name
                );
            };
            run(db, ":create w { id: Int => v: <F32; 3> }");
            run(
                db,
                &format!(
                    "::hnsw create w:idx {{ fields: [v], dim: 3, m: 4, dtype: F32, \
                     distance: L2, ef_construction: 16, layout: {layout} }}"
                ),
            );
            clean("empty");
            run(db, "?[id, v] <- [[1, vec([1,2,3])]] :put w { id => v }");
            clean("single");
            run(
                db,
                "?[id, v] <- [[2, vec([1,2,3])], [3, vec([1,2,3])]] :put w { id => v }",
            );
            clean("three equal vectors");
            run(db, "?[id] <- [[1],[2]] :rm w { id }");
            clean("back to one");
            run(db, "?[id] <- [[3]] :rm w { id }");
            clean("all deleted");
        }
    }
}

/// The summary action comes from every finding, not only the returned
/// ones: an `inspect` finding cut by `limit` still makes the summary say
/// `inspect` (never `reindex`, which would discard data it may not
/// understand).
#[test]
fn summary_action_counts_findings_cut_by_limit() {
    use crate::data::memcmp::MemCmpEncoder;
    for fx in backends_rs() {
        let db = &fx.db;
        setup(db, HNSW_LAYOUT_V2);
        let g = graph(db);
        write(db, |tx| {
            let mut k = g.idx_id.0.to_be_bytes().to_vec();
            k.encode_datavalue(&DataValue::from(7i64));
            k.encode_datavalue(&DataValue::from(1i64));
            tx.store_tx.put(&k, &[0xAB; 4]).unwrap();
        });
        let action = |lim: usize| {
            let out =
                verify_script(db, &format!("::hnsw verify pts:idx {{ limit: {lim} }}")).unwrap();
            (out.rows[0][7].clone(), out.rows.len() - 1)
        };
        assert_eq!(action(100), (DataValue::from("inspect"), 1));
        assert_eq!(action(0), (DataValue::from("inspect"), 0));
        // Two `missing_vertex` errors sort before the `unknown_subspace` one.
        import_put(db, &[(1000, vector(1000)), (1001, vector(1001))]);
        assert_eq!(action(100), (DataValue::from("inspect"), 3));
        assert_eq!(action(1), (DataValue::from("inspect"), 1));
        let out = verify_script(db, "::hnsw verify pts:idx { limit: 2 }").unwrap();
        assert!(out.rows[1..]
            .iter()
            .all(|r| r[2] == DataValue::from(MISSING_VERTEX)));
        assert_eq!(out.rows[0][7], DataValue::from("inspect"));
    }
}

#[test]
fn delete_heavy_workloads_report_no_errors() {
    let mut bad = vec![];
    for (coarse, dist, bulk) in [
        (false, "L2", false),
        (true, "L2", false),
        (true, "Cosine", true),
        (false, "IP", true),
    ] {
        for fx in backends_rs() {
            let db = &fx.db;
            run(db, ":create w { id: Int => v: <F32; 5> }");
            let idx = format!("::hnsw create w:idx {{ fields: [v], dim: 5, m: 4, dtype: F32, distance: {dist}, ef_construction: 12 }}");
            if !bulk {
                run(db, &idx);
            }
            let mut rng = Rng(31337);
            let rows: Vec<DataValue> = (0..500)
                .map(|i| DataValue::List(vec![DataValue::from(i as i64), dv(&rng.vec(5, coarse))]))
                .collect();
            let params = BTreeMap::from([("rows".to_string(), DataValue::List(rows))]);
            try_run(db, "?[id, v] <- $rows :put w { id => v }", params).unwrap();
            if bulk {
                run(db, &idx);
                let (st, f) = vfy(db, "w:idx");
                let s = after_bulk_build(&f);
                if !s.is_empty() {
                    bad.push((
                        format!("{} {dist} coarse={coarse} after bulk build {st}", fx.name),
                        s,
                    ));
                }
            }
            let mut ids: Vec<i64> = (0..500).collect();
            for i in (1..ids.len()).rev() {
                let j = rng.below(i as u64 + 1) as usize;
                ids.swap(i, j);
            }
            for (n, chunk) in ids[..480].chunks(15).enumerate() {
                if n % 2 == 0 {
                    let rows = chunk
                        .iter()
                        .map(|id| DataValue::List(vec![DataValue::from(*id)]))
                        .collect();
                    let params = BTreeMap::from([("rows".to_string(), DataValue::List(rows))]);
                    try_run(db, "?[id] <- $rows :rm w { id }", params).unwrap();
                } else {
                    for id in chunk {
                        run(db, &format!("?[id] <- [[{id}]] :rm w {{ id }}"));
                    }
                }
                let (st, f) = vfy(db, "w:idx");
                let s = serious(&f);
                if !s.is_empty() {
                    bad.push((
                        format!(
                            "{} {dist} coarse={coarse} bulk={bulk} step {n} {st}",
                            fx.name
                        ),
                        s,
                    ));
                }
            }
        }
    }
    for (ctx, f) in &bad {
        eprintln!("FP? {ctx}: {:?}", f.iter().take(3).collect::<Vec<_>>());
    }
    assert!(bad.is_empty());
}
