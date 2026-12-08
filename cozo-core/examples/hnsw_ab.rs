// SPDX-License-Identifier: MPL-2.0
//
// HNSW A/B harness: insert/replace cost and recall@10 against brute force, on
// three paths (incremental build on a plain relation, the same on a tt-only
// relation, and the `::hnsw create` bulk build). RocksDB by default; any
// engine compiled in can be named (the default build has only sqlite/mem).
//
//   cargo run --release -p mnestic --features storage-rocksdb --example hnsw_ab \
//       -- <n> <dim> <seed> [m=16] [ef_construction=50] [engine=rocksdb] [key=value ...]
//
// Options after the positional arguments:
//   stmt=100          rows per insert statement (each statement is one script
//                     and one transaction)
//   replace_stmt=10   rows per replacement statement
//   paths=inc,tt,bulk which paths to run (`tt` alone is the product's shape:
//                     run it at dim=1536 with stmt=100)
//   queries=200       recall queries; 0 skips recall
//   deferred=true     build every index with `deferred_maintenance: true`
//   pending_cap=N     the deferred indexes' `pending_cap` (default 512)
//   order=random      key order of the rows: `random` (centres drawn per row)
//                     or `sorted` (keys run cluster by cluster, and by the
//                     first coordinate within one, so the bulk build inserts
//                     spatial neighbours one after another)
//
// `paths=pending` is the W4 recall-parity check (spec
// `hnsw-deferred-maintenance.md` §9.1 part 4). It bulk-builds two indexes
// over the same `n` rows, one synchronous and one deferred (`pending_cap`,
// default 512), turns automatic upkeep off, then inserts the same
// `pending_cap` new rows into both (`stmt` rows per statement): the
// synchronous index links them into the graph, the deferred one keeps every
// one of them in PENDING. It reports recall@10 against brute force over all
// `n + pending_cap` rows for (a) the synchronous index, (b) the deferred
// index with its PENDING list full, (c) the deferred index after a full
// drain; `::hnsw verify` stats (orphans, unreachable, pending records) for
// each; and self-recall of the rows that were pending (each queried with its
// own vector, k 10, at ef 16, 64 and 128) before and after the drain. With
// `sync2=true` it builds a second synchronous index the same way, (a2): the
// gap between (a) and (a2) is the run-to-run noise of building the graph
// (the bulk build is parallel and levels are unseeded), the yardstick for
// (a) against (b) and (c). It ignores
// `deferred=`.
//
// Data: `n` vectors drawn around 200 Gaussian centres, `n/10` replacements and
// the queries from the same distribution; Cosine distance. Defaults match
// mindgraph's index (`m: 16`, `ef_construction: 50`). Output is one line per
// phase with per-row cost and per-statement p50/p99, plus recall@10 and mean
// query time at ef 16/32/64/128.
//
// Built with `--features test-hooks` as well, every statement runs inside
// `cozo::measurement::capture`, and each phase also prints the write-path
// counters per row (`cozo-core/src/counters.rs`), commit time, the time each
// transaction-time commit waited for and held the commit lock, and the cost
// of one distance evaluation. Timers add overhead: take per-row costs from a
// build without `test-hooks` and attribution from a build with it.
//
// For an A/B, run it at the same arguments in two checkouts (e.g. a worktree
// of origin/main and your branch), with two or more seeds each, on one
// otherwise idle machine. Level assignment uses an unseeded RNG, so a seed
// fixes the data but not the graph: treat recall differences under ~0.5
// points and timing differences under ~5% as noise. First used for the
// layer-0 insertion-degree change (mnestic #105).
use std::collections::BTreeMap;
use std::time::Instant;

use cozo::{DataValue, DbInstance, ScriptMutability};
use rand::rngs::StdRng;
use rand::{Rng, SeedableRng};

const K: usize = 10;

fn gauss(rng: &mut StdRng) -> f32 {
    // Box-Muller
    let u1: f64 = rng.gen_range(1e-12..1.0);
    let u2: f64 = rng.gen_range(0.0..1.0);
    ((-2.0 * u1.ln()).sqrt() * (2.0 * std::f64::consts::PI * u2).cos()) as f32
}

fn cos_dist(a: &[f32], b: &[f32]) -> f64 {
    let (mut d, mut na, mut nb) = (0f64, 0f64, 0f64);
    for i in 0..a.len() {
        d += (a[i] * b[i]) as f64;
        na += (a[i] * a[i]) as f64;
        nb += (b[i] * b[i]) as f64;
    }
    1.0 - d / (na.sqrt() * nb.sqrt())
}

fn rows_param(data: &[(i64, Vec<f32>)]) -> DataValue {
    DataValue::List(
        data.iter()
            .map(|(k, v)| {
                DataValue::List(vec![
                    DataValue::from(*k),
                    DataValue::List(v.iter().map(|x| DataValue::from(*x as f64)).collect()),
                ])
            })
            .collect(),
    )
}

fn put(db: &DbInstance, rel: &str, data: &[(i64, Vec<f32>)]) {
    let mut p = BTreeMap::new();
    p.insert("rows".to_string(), rows_param(data));
    db.run_script(
        &format!("input[k, x] <- $rows ?[k, e] := input[k, x], e = vec(x) :put {rel} {{k => e}}"),
        p,
        ScriptMutability::Mutable,
    )
    .unwrap();
}

fn create_index(
    db: &DbInstance,
    rel: &str,
    dim: usize,
    m: usize,
    efc: usize,
    deferred: bool,
    pending_cap: Option<u32>,
) {
    let extra = if deferred {
        match pending_cap {
            Some(cap) => format!(", deferred_maintenance: true, pending_cap: {cap}"),
            None => ", deferred_maintenance: true".to_string(),
        }
    } else {
        String::new()
    };
    db.run_script(
        &format!("::hnsw create {rel}:idx {{ dim: {dim}, dtype: F32, fields: [e], distance: Cosine, m: {m}, ef_construction: {efc}, extend_candidates: false, keep_pruned_connections: false{extra} }}"),
        Default::default(),
        ScriptMutability::Mutable,
    )
    .unwrap();
}

/// Statement timings and, with `test-hooks`, the counters of one phase.
#[derive(Default)]
struct Phase {
    stmt_ns: Vec<u64>,
    rows: usize,
    counters: BTreeMap<&'static str, u64>,
    commit_ns: u64,
    commits: u64,
    lock_wait_ns: u64,
    lock_hold_ns: u64,
    lock_holds: u64,
}

impl Phase {
    fn run(&mut self, db: &DbInstance, rel: &str, chunk: &[(i64, Vec<f32>)]) {
        self.rows += chunk.len();
        #[cfg(feature = "test-hooks")]
        {
            let id = self.stmt_ns.len() as u64;
            let ((), trace) = cozo::measurement::capture(id, true, || put(db, rel, chunk));
            self.stmt_ns.push(trace.end_ns - trace.start_ns);
            for (label, n) in trace.counters {
                *self.counters.entry(label).or_default() += n;
            }
            for e in &trace.events {
                match e.phase {
                    "commit" => {
                        self.commits += 1;
                        self.commit_ns += e.end_ns - e.start_ns;
                    }
                    "tt_commit_section" => {
                        if let (Some(acq), Some(rel)) = (e.acquired_ns, e.release_begin_ns) {
                            self.lock_holds += 1;
                            self.lock_wait_ns += acq - e.start_ns;
                            self.lock_hold_ns += rel - acq;
                        }
                    }
                    _ => {}
                }
            }
        }
        #[cfg(not(feature = "test-hooks"))]
        {
            let t = Instant::now();
            put(db, rel, chunk);
            self.stmt_ns.push(t.elapsed().as_nanos() as u64);
        }
    }

    fn report(&self, label: &str, what: &str, kernel_ns: Option<f64>) {
        let mut sorted = self.stmt_ns.clone();
        sorted.sort_unstable();
        let pct = |p: f64| -> f64 {
            if sorted.is_empty() {
                return 0.0;
            }
            let i = ((sorted.len() as f64 - 1.0) * p).round() as usize;
            sorted[i] as f64 / 1e6
        };
        let total: u64 = self.stmt_ns.iter().sum();
        println!(
            "{label} {what} rows={} stmts={} total_s={:.2} per_row_us={:.0} stmt_p50_ms={:.2} stmt_p99_ms={:.2}",
            self.rows,
            self.stmt_ns.len(),
            total as f64 / 1e9,
            total as f64 / 1e3 / self.rows.max(1) as f64,
            pct(0.5),
            pct(0.99),
        );
        if self.counters.is_empty() && self.commits == 0 {
            return;
        }
        let rows = self.rows.max(1) as f64;
        println!("{label} {what} per_row_us_traced={:.1}", total as f64 / 1e3 / rows);
        for (name, n) in &self.counters {
            if let Some(base) = name.strip_suffix("_ns") {
                // A timer's call count lives under its base name, except where
                // the count has a name of its own.
                let base = match *name {
                    "hnsw.adj_decode_ns" => "hnsw.adj_rows",
                    _ => base,
                };
                let calls = self.counters.get(base).copied().unwrap_or(0);
                println!(
                    "  {name:<28} {:>10.1} us/row {:>10.3} us/call",
                    *n as f64 / 1e3 / rows,
                    if calls > 0 { *n as f64 / 1e3 / calls as f64 } else { 0.0 },
                );
            } else {
                println!("  {name:<28} {:>10.2} /row", *n as f64 / rows);
            }
        }
        if let (Some(k), Some(d)) = (kernel_ns, self.counters.get("hnsw.dist")) {
            println!(
                "  {:<28} {:>10.1} us/row (hnsw.dist x {k:.0} ns, kernel alone)",
                "est.distance_kernel",
                *d as f64 * k / 1e3 / rows
            );
        }
        if self.commits > 0 {
            println!(
                "  {:<28} {:>10.1} us/row {:>10.3} ms/commit",
                "commit",
                self.commit_ns as f64 / 1e3 / rows,
                self.commit_ns as f64 / 1e6 / self.commits as f64
            );
        }
        if self.lock_holds > 0 {
            println!(
                "  {:<28} {:>10.3} ms/commit hold {:>8.3} ms/commit wait",
                "tt_commit_lock",
                self.lock_hold_ns as f64 / 1e6 / self.lock_holds as f64,
                self.lock_wait_ns as f64 / 1e6 / self.lock_holds as f64
            );
        }
    }
}

fn recall(
    db: &DbInstance,
    rel: &str,
    data: &BTreeMap<i64, Vec<f32>>,
    queries: &[Vec<f32>],
    label: &str,
) {
    if queries.is_empty() {
        return;
    }
    let truth: Vec<Vec<i64>> = queries
        .iter()
        .map(|q| {
            let mut d: Vec<(f64, i64)> = data.iter().map(|(k, v)| (cos_dist(q, v), *k)).collect();
            d.sort_by(|a, b| a.0.partial_cmp(&b.0).unwrap());
            d.into_iter().take(K).map(|x| x.1).collect()
        })
        .collect();
    for ef in [16usize, 32, 64, 128] {
        let mut hit = 0usize;
        let t = Instant::now();
        for (q, tr) in queries.iter().zip(&truth) {
            let mut p = BTreeMap::new();
            p.insert(
                "q".to_string(),
                DataValue::List(q.iter().map(|x| DataValue::from(*x as f64)).collect()),
            );
            let res = db
                .run_script(
                    &format!("?[k] := ~{rel}:idx{{k | query: vec($q), k: {K}, ef: {ef}}}"),
                    p,
                    ScriptMutability::Immutable,
                )
                .unwrap();
            for row in res.rows {
                if tr.contains(&row[0].get_int().unwrap()) {
                    hit += 1;
                }
            }
        }
        let us = t.elapsed().as_micros() as f64 / queries.len() as f64;
        println!(
            "{label} ef={ef:<3} recall@10={:.4} query_us={us:.0}",
            hit as f64 / (queries.len() * K) as f64
        );
    }
}

/// Self-recall of `rows`: the share found in the top 10 of a search for
/// their own vector.
fn self_recall(db: &DbInstance, rel: &str, rows: &[(i64, Vec<f32>)], ef: usize) -> f64 {
    let mut hit = 0usize;
    for (k, v) in rows {
        let mut p = BTreeMap::new();
        p.insert(
            "q".to_string(),
            DataValue::List(v.iter().map(|x| DataValue::from(*x as f64)).collect()),
        );
        let res = db
            .run_script(
                &format!("?[k] := ~{rel}:idx{{k | query: vec($q), k: {K}, ef: {ef}}}"),
                p,
                ScriptMutability::Immutable,
            )
            .unwrap();
        if res.rows.iter().any(|r| r[0].get_int() == Some(*k)) {
            hit += 1;
        }
    }
    hit as f64 / rows.len().max(1) as f64
}

fn self_recall_line(db: &DbInstance, rel: &str, rows: &[(i64, Vec<f32>)], label: &str) {
    let r: Vec<String> = [16usize, 64, 128]
        .iter()
        .map(|&ef| format!("ef{ef}={:.4}", self_recall(db, rel, rows, ef)))
        .collect();
    println!("{label} self_recall_new_rows {}", r.join(" "));
}

/// `::hnsw verify` summary: status, orphans, unreachable, pending records.
fn verify_line(db: &DbInstance, rel: &str) -> String {
    let res = db.verify_hnsw_index(rel, "idx", Some(10)).unwrap();
    let col = res.headers.iter().position(|h| h == "stats").unwrap();
    match &res.rows[0][col] {
        DataValue::Json(j) => {
            let f = |name: &str| j.0.get(name).map_or("?".to_string(), |v| v.to_string());
            format!(
                "status={} orphans={} unreachable={} pending_records={} layer0_vertices={}",
                f("status"),
                f("orphans"),
                f("unreachable"),
                f("pending_records"),
                f("layer0_vertices")
            )
        }
        other => format!("{other:?}"),
    }
}

/// `paths=pending`: recall of a synchronous index, a deferred index with a
/// full PENDING list, and the same after a drain (see the header).
#[allow(clippy::too_many_arguments)]
fn pending_parity(
    db: &DbInstance,
    data: &[(i64, Vec<f32>)],
    extra: &[(i64, Vec<f32>)],
    queries: &[Vec<f32>],
    dim: usize,
    m: usize,
    efc: usize,
    cap: u32,
    stmt: usize,
    sync2: bool,
) {
    println!("loadavg at start: {}", loadavg());
    let all: BTreeMap<i64, Vec<f32>> = data.iter().chain(extra).cloned().collect();
    db.set_hnsw_deferred_upkeep(false);
    let mut arms = vec![("psync", false), ("pdef", true)];
    if sync2 {
        arms.push(("psync2", false));
    }
    for (rel, deferred) in arms {
        db.run_script(
            &format!(":create {rel} {{k: Int => e: <F32; {dim}>}}"),
            Default::default(),
            ScriptMutability::Mutable,
        )
        .unwrap();
        for chunk in data.chunks(1000) {
            put(db, rel, chunk);
        }
        let t = Instant::now();
        create_index(db, rel, dim, m, efc, deferred, deferred.then_some(cap));
        println!("{rel} build_s={:.2}", t.elapsed().as_secs_f64());
        let t = Instant::now();
        for chunk in extra.chunks(stmt) {
            put(db, rel, chunk);
        }
        println!(
            "{rel} inserted {} new rows in {:.2} s",
            extra.len(),
            t.elapsed().as_secs_f64()
        );
    }
    println!("(a) sync           {}", verify_line(db, "psync"));
    recall(db, "psync", &all, queries, "(a) sync          ");
    self_recall_line(db, "psync", extra, "(a) sync          ");
    if sync2 {
        println!("(a2) sync again    {}", verify_line(db, "psync2"));
        recall(db, "psync2", &all, queries, "(a2) sync again   ");
        self_recall_line(db, "psync2", extra, "(a2) sync again   ");
    }
    println!("(b) deferred_full  {}", verify_line(db, "pdef"));
    recall(db, "pdef", &all, queries, "(b) deferred_full ");
    self_recall_line(db, "pdef", extra, "(b) deferred_full ");
    let t = Instant::now();
    let drained = db.drain_hnsw_pending(None).unwrap();
    println!(
        "drained {drained} rows in {:.2} s",
        t.elapsed().as_secs_f64()
    );
    println!("(c) drained        {}", verify_line(db, "pdef"));
    recall(db, "pdef", &all, queries, "(c) drained       ");
    self_recall_line(db, "pdef", extra, "(c) drained       ");
    println!("loadavg at end: {}", loadavg());
}

fn loadavg() -> String {
    std::fs::read_to_string("/proc/loadavg")
        .unwrap_or_default()
        .trim()
        .to_string()
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let (opts, pos): (Vec<&String>, Vec<&String>) = args.iter().partition(|a| a.contains('='));
    if pos.len() < 3 {
        eprintln!(
            "usage: hnsw_ab <n> <dim> <seed> [m=16] [ef_construction=50] [engine=rocksdb] \
             [stmt=100] [replace_stmt=10] [paths=inc,tt,bulk] [queries=200] [order=random|sorted]"
        );
        std::process::exit(2);
    }
    let opt = |name: &str| -> Option<&str> {
        opts.iter()
            .find_map(|a| a.strip_prefix(name).and_then(|r| r.strip_prefix('=')))
    };
    let n: usize = pos[0].parse().unwrap();
    let dim: usize = pos[1].parse().unwrap();
    let seed: u64 = pos[2].parse().unwrap();
    let m: usize = pos.get(3).map_or(16, |s| s.parse().unwrap());
    let efc: usize = pos.get(4).map_or(50, |s| s.parse().unwrap());
    let engine = pos.get(5).map_or("rocksdb", |s| s.as_str());
    let stmt: usize = opt("stmt").map_or(100, |s| s.parse().unwrap());
    let replace_stmt: usize = opt("replace_stmt").map_or(10, |s| s.parse().unwrap());
    let n_queries: usize = opt("queries").map_or(200, |s| s.parse().unwrap());
    let paths: Vec<&str> = opt("paths").unwrap_or("inc,tt,bulk").split(',').collect();
    let deferred: bool = opt("deferred").is_some_and(|s| s == "true" || s == "1");
    let pending_cap: Option<u32> = opt("pending_cap").map(|s| s.parse().unwrap());
    let order = opt("order").unwrap_or("random");
    println!(
        "n={n} dim={dim} seed={seed} m={m} ef_construction={efc} engine={engine} \
         stmt={stmt} replace_stmt={replace_stmt} paths={} deferred={deferred} pending_cap={pending_cap:?} order={order} test_hooks={}",
        paths.join(","),
        cfg!(feature = "test-hooks")
    );
    #[cfg(feature = "test-hooks")]
    let kernel_ns = {
        let k = cozo::measurement::hnsw_distance_kernel_ns(dim, 200_000);
        println!("kernel cosine_f32 dim={dim} ns_per_eval={k:.1}");
        Some(k)
    };
    #[cfg(not(feature = "test-hooks"))]
    let kernel_ns: Option<f64> = None;

    let mut rng = StdRng::seed_from_u64(seed);
    let n_centers = 200;
    let centers: Vec<Vec<f32>> = (0..n_centers)
        .map(|_| (0..dim).map(|_| gauss(&mut rng)).collect())
        .collect();
    let centred_point = |rng: &mut StdRng| -> (usize, Vec<f32>) {
        let ci = rng.gen_range(0..n_centers);
        (
            ci,
            centers[ci].iter().map(|x| x + 0.6 * gauss(rng)).collect(),
        )
    };
    let point = |rng: &mut StdRng| -> Vec<f32> { centred_point(rng).1 };
    let mut points: Vec<(usize, Vec<f32>)> = (0..n).map(|_| centred_point(&mut rng)).collect();
    if order == "sorted" {
        points.sort_by(|a, b| a.0.cmp(&b.0).then(a.1[0].total_cmp(&b.1[0])));
    }
    let data: Vec<(i64, Vec<f32>)> = points
        .into_iter()
        .enumerate()
        .map(|(k, (_, v))| (k as i64, v))
        .collect();
    let n_upd = n / 10;
    let updates: Vec<(i64, Vec<f32>)> = (0..n_upd)
        .map(|_| (rng.gen_range(0..n as i64), point(&mut rng)))
        .collect();
    let queries: Vec<Vec<f32>> = (0..n_queries).map(|_| point(&mut rng)).collect();
    if paths.contains(&"pending") {
        let cap = pending_cap.unwrap_or(512);
        let extra: Vec<(i64, Vec<f32>)> = (0..cap as i64)
            .map(|i| (n as i64 + i, point(&mut rng)))
            .collect();
        let dir = tempfile::tempdir().unwrap();
        let db = DbInstance::new(engine, dir.path().join("db").to_str().unwrap(), "").unwrap();
        let sync2 = opt("sync2").is_some_and(|s| s == "true" || s == "1");
        pending_parity(&db, &data, &extra, &queries, dim, m, efc, cap, stmt, sync2);
        return;
    }

    let dir = tempfile::tempdir().unwrap();
    let db = DbInstance::new(engine, dir.path().join("db").to_str().unwrap(), "").unwrap();
    let schema = |rel: &str| format!(":create {rel} {{k: Int => e: <F32; {dim}>}}");
    for script in [
        schema("inc"),
        schema("bulk"),
        format!(":create ttinc {{k: Int, tt: TxTime => e: <F32; {dim}>}}"),
    ] {
        db.run_script(&script, Default::default(), ScriptMutability::Mutable)
            .unwrap();
    }
    let mut cur: BTreeMap<i64, Vec<f32>> = data.iter().cloned().collect();
    for (k, v) in &updates {
        cur.insert(*k, v.clone());
    }

    // Incremental, on a plain and on a tt-only (TxTime) relation: index first,
    // then `stmt`-row statements through the insert path, then replacements.
    for (path, rel, label) in [("inc", "inc", "incremental"), ("tt", "ttinc", "txtime")] {
        if !paths.contains(&path) {
            continue;
        }
        create_index(&db, rel, dim, m, efc, deferred, pending_cap);
        let mut ins = Phase::default();
        for chunk in data.chunks(stmt) {
            ins.run(&db, rel, chunk);
        }
        ins.report(label, "insert", kernel_ns);
        let mut upd = Phase::default();
        for chunk in updates.chunks(replace_stmt) {
            upd.run(&db, rel, chunk);
        }
        upd.report(label, "replace", kernel_ns);
        recall(&db, rel, &cur, &queries, label);
    }

    // Bulk: data first, then the parallel flat build.
    if paths.contains(&"bulk") {
        for chunk in data.chunks(1000) {
            put(&db, "bulk", chunk);
        }
        let t = Instant::now();
        create_index(&db, "bulk", dim, m, efc, deferred, pending_cap);
        println!("bulk build_s={:.2}", t.elapsed().as_secs_f64());
        let base: BTreeMap<i64, Vec<f32>> = data.iter().cloned().collect();
        recall(&db, "bulk", &base, &queries, "bulk");
    }
}
