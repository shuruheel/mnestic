// SPDX-License-Identifier: MPL-2.0
//
// Single-row write latency of a deferred HNSW index against a synchronous one
// on the same data, writer latency beside a drain loop, and query latency on a
// deferred index: the W4 qualification gate (spec
// `hnsw-deferred-maintenance.md` §9.1, parts 1 and 2).
//
//   cargo run --release -p mnestic --features storage-rocksdb \
//       --example hnsw_deferred_latency -- <n> <dim> [key=value ...]
//
// Options: mode=latency|drain|sustain|paced|query|scan (latency), ops=1000,
// tt=0|1 (transaction-time relations, `k: Int, tt: TxTime`), secs=60,
// rate=20 (writes per second), cap=N (the deferred index's `pending_cap`;
// default 512), ef=64 (query `ef`), queries=N (queries per phase),
// rounds=3, block=200 (writes per block in `paced`), quiet=L (in `paced`,
// `query` and `scan`: before each round, phase or query loop, wait, polling
// every 10 s for up to 2 hours, until the 1-minute load average is below L,
// so the benchmark's own bulk build and drains have died down and other
// tenants of a shared machine are quiet; 0, the default, does not wait).
//
// `latency`: loads `n` rows into two relations, bulk-builds a synchronous and
// a deferred index (`pending_cap` 512, automatic upkeep on, the defaults),
// then times `ops` single-row scripts per phase, alternating the relations:
// insert of a new key, replace of an existing key's vector, delete of an
// existing key. The deferred relation is drained (untimed) between phases.
//
// `drain`: one writer inserts new keys one row per script into the deferred
// relation (upkeep off) while a second thread, every 100 ms, drains the
// backlog with `drain_hnsw_pending(b)` calls (one b-row transaction each),
// for b in 64, 32, 16, 8; reports writer p50/p99/max and the drain rate. The
// drain holds the base relation's lock for one sub-batch, so a writer can
// wait up to one sub-batch.
//
// `sustain`: one writer at `rate` scripts per second for `secs` seconds
// against the deferred relation with automatic upkeep on (the background
// worker drains), alternating the insert of a new key and the replacement of
// an existing key's vector; reports writer p50/p99/max per operation, then
// turns upkeep off and drains what is left (the backlog the worker had not
// caught up with). Then it times a synchronous drain of `ops` new rows
// (drain throughput, same sub-batch path as the worker).
//
// `paced`: why a paced writer's p50 is higher than a back-to-back one's. For
// `rounds` rounds it runs blocks of `block` new-key inserts under each of
// these settings, in rotating order, draining (untimed) before each block:
// back-to-back, paced at `rate` with `sleep`, paced with a busy-wait (the
// thread never sleeps), paced with `sleep` followed by an untimed trivial
// read script just before each timed write (wakes the thread and warms the
// script front end without writing), and paced with `sleep` followed by an
// untimed one-row write to a third relation with no index (warms the whole
// write path but not the index); each with automatic upkeep on and off, on
// the deferred relation, plus the same pacings on a relation with no index
// (the control: costs that have nothing to do with HNSW). Reports, per setting,
// the median and range of the per-round p50, and the pooled p99, and splits
// each write's wall time (Linux) into time on a CPU (the thread's CPU clock),
// time runnable but waiting for a CPU (/proc/thread-self/schedstat), and the
// rest (blocked: a lock, a condvar, I/O); both are read outside the timed
// interval.
//
// `query`: query latency on the deferred index (one thread, back-to-back,
// `queries` per phase, k 10, `ef`) in four phases per round: quiet (nothing
// pending, no writes); under a writer at `rate` writes/s (insert/replace
// alternating) with the background drain; quiet with PENDING full (upkeep
// off, `pending_cap` new rows pending); and under the writer with PENDING
// full (every insert is then a synchronous cap fallback). Reports p50, p99 and
// max per phase and round, and each phase's p99 over the same round's quiet
// p99.
//
// `scan`: the exact cost of the PENDING scan. Four relations: `x` and `y`
// hold the same `n` rows and the same `pending_cap` extra rows, all pending
// in `x` and drained into the graph in `y`; `z` has an empty graph and the
// same extra rows pending; `w` is a synchronous index over the first 10 extra
// rows (so it, too, returns 10 rows, after a trivial graph walk). Queries go
// to the four in rotating order (same query vector, so the comparison is
// paired). x - y is the scan's cost on a real search (the graphs differ by
// `pending_cap` rows); z - w is the scan alone. The rotation also means each
// query runs with caches another relation has just used, so absolute
// latencies are higher than in `query` mode.
//
// Data: Gaussian vectors around 200 centres, Cosine, m 16, ef_construction 50.
// /proc/loadavg is printed before and after.
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use cozo::{DataValue, DbInstance, ScriptMutability};
use rand::rngs::StdRng;
use rand::{Rng, SeedableRng};

fn gauss(rng: &mut StdRng) -> f32 {
    let u1: f64 = rng.gen_range(1e-12..1.0);
    let u2: f64 = rng.gen_range(0.0..1.0);
    ((-2.0 * u1.ln()).sqrt() * (2.0 * std::f64::consts::PI * u2).cos()) as f32
}

struct Gen {
    rng: StdRng,
    centres: Vec<Vec<f32>>,
}

impl Gen {
    fn new(dim: usize, seed: u64) -> Self {
        let mut rng = StdRng::seed_from_u64(seed);
        let centres = (0..200)
            .map(|_| (0..dim).map(|_| gauss(&mut rng)).collect())
            .collect();
        Gen { rng, centres }
    }
    /// Same centres, independent stream (for a second thread).
    fn fork(&self, seed: u64) -> Self {
        Gen {
            rng: StdRng::seed_from_u64(seed),
            centres: self.centres.clone(),
        }
    }
    fn next(&mut self) -> Vec<f32> {
        let c = self.rng.gen_range(0..self.centres.len());
        let mut v = self.centres[c].clone();
        for x in v.iter_mut() {
            *x += 0.3 * gauss(&mut self.rng);
        }
        v
    }
}

fn vec_param(v: &[f32]) -> DataValue {
    DataValue::List(v.iter().map(|x| DataValue::from(*x as f64)).collect())
}

fn load(db: &DbInstance, rel: &str, rows: &[(i64, Vec<f32>)]) {
    for chunk in rows.chunks(2000) {
        let data = DataValue::List(
            chunk
                .iter()
                .map(|(k, v)| DataValue::List(vec![DataValue::from(*k), vec_param(v)]))
                .collect(),
        );
        let mut p = BTreeMap::new();
        p.insert("rows".to_string(), data);
        db.run_script(
            &format!(
                "input[k, x] <- $rows ?[k, e] := input[k, x], e = vec(x) :put {rel} {{k => e}}"
            ),
            p,
            ScriptMutability::Mutable,
        )
        .unwrap();
    }
}

fn put1(db: &DbInstance, rel: &str, k: i64, v: &[f32]) -> u64 {
    let mut p = BTreeMap::new();
    p.insert("k".to_string(), DataValue::from(k));
    p.insert("x".to_string(), vec_param(v));
    let t = Instant::now();
    db.run_script(
        &format!("?[k, e] <- [[$k, vec($x)]] :put {rel} {{k => e}}"),
        p,
        ScriptMutability::Mutable,
    )
    .unwrap();
    t.elapsed().as_nanos() as u64
}

fn rm1(db: &DbInstance, rel: &str, k: i64) -> u64 {
    let mut p = BTreeMap::new();
    p.insert("k".to_string(), DataValue::from(k));
    let t = Instant::now();
    db.run_script(
        &format!("?[k] <- [[$k]] :rm {rel} {{k}}"),
        p,
        ScriptMutability::Mutable,
    )
    .unwrap();
    t.elapsed().as_nanos() as u64
}

fn pct(v: &mut [u64], p: f64) -> f64 {
    v.sort_unstable();
    let i = ((v.len() as f64 - 1.0) * p).round() as usize;
    v[i] as f64 / 1e6
}

fn summary(v: &mut [u64]) -> String {
    let mean = v.iter().sum::<u64>() as f64 / v.len() as f64 / 1e6;
    format!(
        "p50 {:.3} ms  p99 {:.3} ms  mean {:.3} ms  max {:.1} ms",
        pct(v, 0.5),
        pct(v, 0.99),
        mean,
        pct(v, 1.0)
    )
}

fn loadavg() -> String {
    std::fs::read_to_string("/proc/loadavg")
        .unwrap_or_default()
        .trim()
        .to_string()
}

/// Benchmark settings from the command line (see the header).
struct Opts {
    n: usize,
    dim: usize,
    ops: usize,
    mode: String,
    tt: bool,
    secs: u64,
    rate: u64,
    cap: Option<u32>,
    ef: usize,
    queries: usize,
    rounds: usize,
    block: usize,
    quiet: f64,
}

impl Opts {
    fn parse() -> Self {
        let args: Vec<String> = std::env::args().collect();
        let mut o = Opts {
            n: args.get(1).and_then(|s| s.parse().ok()).unwrap_or(40_000),
            dim: args.get(2).and_then(|s| s.parse().ok()).unwrap_or(384),
            ops: 1000,
            mode: "latency".to_string(),
            tt: false,
            secs: 60,
            rate: 20,
            cap: None,
            ef: 64,
            queries: 5000,
            rounds: 3,
            block: 200,
            quiet: 0.0,
        };
        for a in args.iter().skip(3) {
            let (key, v) = a.split_once('=').expect("options are key=value");
            match key {
                "ops" => o.ops = v.parse().unwrap(),
                "mode" => o.mode = v.to_string(),
                "secs" => o.secs = v.parse().unwrap(),
                "rate" => o.rate = v.parse().unwrap(),
                "tt" => o.tt = v == "1" || v == "true",
                "cap" => o.cap = Some(v.parse().unwrap()),
                "ef" => o.ef = v.parse().unwrap(),
                "queries" => o.queries = v.parse().unwrap(),
                "rounds" => o.rounds = v.parse().unwrap(),
                "block" => o.block = v.parse().unwrap(),
                "quiet" => o.quiet = v.parse().unwrap(),
                _ => panic!("unknown option {key}"),
            }
        }
        o
    }

    /// `::hnsw create` options that make an index deferred.
    fn deferred(&self) -> String {
        match self.cap {
            Some(cap) => format!(", deferred_maintenance: true, pending_cap: {cap}"),
            None => ", deferred_maintenance: true".to_string(),
        }
    }
}

/// Wait until the 1-minute load average is below `o.quiet` (see the header).
fn wait_quiet(o: &Opts) {
    if o.quiet <= 0.0 {
        return;
    }
    let one_min = || -> f64 {
        loadavg()
            .split_whitespace()
            .next()
            .and_then(|s| s.parse().ok())
            .unwrap_or(0.0)
    };
    let start = Instant::now();
    while one_min() >= o.quiet && start.elapsed() < Duration::from_secs(7200) {
        std::thread::sleep(Duration::from_secs(10));
    }
    if start.elapsed() > Duration::from_secs(1) {
        println!(
            "(waited {:.0} s for load < {}: {})",
            start.elapsed().as_secs_f64(),
            o.quiet,
            loadavg()
        );
    }
}

fn create_rel(db: &DbInstance, rel: &str, dim: usize, tt: bool) {
    db.run_script(
        &format!(
            ":create {rel} {{k: Int{} => e: <F32; {dim}>}}",
            if tt { ", tt: TxTime" } else { "" }
        ),
        Default::default(),
        ScriptMutability::Mutable,
    )
    .unwrap();
}

fn create_idx(db: &DbInstance, rel: &str, dim: usize, extra: &str) {
    db.run_script(
        &format!("::hnsw create {rel}:idx {{ dim: {dim}, dtype: F32, fields: [e], distance: Cosine, m: 16, ef_construction: 50{extra} }}"),
        Default::default(),
        ScriptMutability::Mutable,
    )
    .unwrap();
}

fn main() {
    let o = Opts::parse();
    let (n, dim, ops, tt) = (o.n, o.dim, o.ops, o.tt);
    let mode = o.mode.as_str();
    let dir = tempfile::tempdir().unwrap();
    let db = DbInstance::new("rocksdb", dir.path().to_str().unwrap(), Default::default()).unwrap();
    println!(
        "n {n} dim {dim} ops {ops} mode {mode} tt {tt} cap {:?} ef {} queries {} rounds {} rate {}; loadavg at start: {}",
        o.cap,
        o.ef,
        o.queries,
        o.rounds,
        o.rate,
        loadavg()
    );
    let mut gen = Gen::new(dim, 1);
    let rows: Vec<(i64, Vec<f32>)> = (0..n as i64).map(|k| (k, gen.next())).collect();
    if mode == "scan" {
        scan_mode(&db, &o, &rows, &mut gen);
        println!("loadavg at end: {}", loadavg());
        return;
    }
    let deferred = o.deferred();
    let rels: Vec<(&str, &str)> = match mode {
        "drain" | "sustain" | "paced" | "query" => vec![("t_def", deferred.as_str())],
        _ => vec![("t_sync", ""), ("t_def", deferred.as_str())],
    };
    for (rel, extra) in &rels {
        create_rel(&db, rel, dim, tt);
        let t = Instant::now();
        load(&db, rel, &rows);
        create_idx(&db, rel, dim, extra);
        println!(
            "{rel}: loaded and built in {:.1} s",
            t.elapsed().as_secs_f64()
        );
    }

    if mode == "paced" {
        create_rel(&db, "t_plain", dim, tt);
        create_rel(&db, "t_warm", dim, tt);
        paced_mode(&db, &o, &mut gen);
        println!("loadavg at end: {}", loadavg());
        return;
    }
    if mode == "query" {
        query_mode(Arc::new(db), &o, &mut gen);
        println!("loadavg at end: {}", loadavg());
        return;
    }
    if mode == "sustain" {
        sustain_mode(&db, n, ops, o.secs, o.rate, &mut gen);
        println!("loadavg at end: {}", loadavg());
        return;
    }
    if mode == "drain" {
        drain_mode(Arc::new(db), n, ops, &mut gen);
        println!("loadavg at end: {}", loadavg());
        return;
    }

    wait_quiet(&o);
    println!("timed phases start, loadavg {}", loadavg());
    let mut rng = StdRng::seed_from_u64(2);
    let mut lat: BTreeMap<(&str, &str), Vec<u64>> = BTreeMap::new();
    // insert new keys
    for i in 0..ops {
        let k = (n + i) as i64;
        let v = gen.next();
        for (rel, _) in &rels {
            lat.entry(("insert", rel))
                .or_default()
                .push(put1(&db, rel, k, &v));
        }
    }
    db.drain_hnsw_pending(None).unwrap();
    // replace existing keys
    for _ in 0..ops {
        let k = rng.gen_range(0..n as i64);
        let v = gen.next();
        for (rel, _) in &rels {
            lat.entry(("replace", rel))
                .or_default()
                .push(put1(&db, rel, k, &v));
        }
    }
    db.drain_hnsw_pending(None).unwrap();
    // delete existing keys
    let mut keys: Vec<i64> = (0..n as i64).collect();
    for _ in 0..ops {
        let i = rng.gen_range(0..keys.len());
        let k = keys.swap_remove(i);
        for (rel, _) in &rels {
            lat.entry(("delete", rel))
                .or_default()
                .push(rm1(&db, rel, k));
        }
    }
    for phase in ["insert", "replace", "delete"] {
        for (rel, _) in &rels {
            let v = lat.get_mut(&(phase, *rel)).unwrap();
            println!("{phase:<8} {rel:<7} {}", summary(v));
        }
    }
    println!("loadavg at end: {}", loadavg());
}

fn drain_mode(db: Arc<DbInstance>, n: usize, ops: usize, gen: &mut Gen) {
    db.set_hnsw_deferred_upkeep(false);
    let mut next_key = n as i64;
    for batch in [64usize, 32, 16, 8] {
        let stop = Arc::new(AtomicBool::new(false));
        let drained = Arc::new(AtomicUsize::new(0));
        let drain_ns = Arc::new(AtomicUsize::new(0));
        let drainer = {
            let db = db.clone();
            let stop = stop.clone();
            let drained = drained.clone();
            let drain_ns = drain_ns.clone();
            std::thread::spawn(move || {
                // Every 100 ms, drain the whole backlog in `batch`-row
                // transactions, like the automatic upkeep's sub-batches.
                while !stop.load(Ordering::Acquire) {
                    std::thread::sleep(std::time::Duration::from_millis(100));
                    let t = Instant::now();
                    loop {
                        let k = db.drain_hnsw_pending(Some(batch)).unwrap();
                        drained.fetch_add(k, Ordering::Relaxed);
                        if k < batch {
                            break;
                        }
                    }
                    drain_ns.fetch_add(t.elapsed().as_nanos() as usize, Ordering::Relaxed);
                }
            })
        };
        let t = Instant::now();
        let mut lat = Vec::with_capacity(ops);
        for _ in 0..ops {
            let v = gen.next();
            lat.push(put1(&db, "t_def", next_key, &v));
            next_key += 1;
        }
        let secs = t.elapsed().as_secs_f64();
        stop.store(true, Ordering::Release);
        drainer.join().unwrap();
        let d = drained.load(Ordering::Relaxed);
        let dsecs = drain_ns.load(Ordering::Relaxed) as f64 / 1e9;
        let left = db.drain_hnsw_pending(None).unwrap();
        println!(
            "drain batch {batch:>2}: writer {}  writer {:.0} rows/s  drained {d} rows concurrently at {:.0} rows/s of drain time, {left} left",
            summary(&mut lat),
            ops as f64 / secs,
            d as f64 / dsecs
        );
    }
}

fn sustain_mode(db: &DbInstance, n: usize, ops: usize, secs: u64, rate: u64, gen: &mut Gen) {
    let mut rng = StdRng::seed_from_u64(3);
    let mut next_key = n as i64;
    let (mut ins, mut rep) = (vec![], vec![]);
    let period = std::time::Duration::from_nanos(1_000_000_000 / rate);
    let start = Instant::now();
    let mut i = 0u64;
    while start.elapsed().as_secs() < secs {
        let due = start + period * i as u32;
        if let Some(wait) = due.checked_duration_since(Instant::now()) {
            std::thread::sleep(wait);
        }
        let v = gen.next();
        if i.is_multiple_of(2) {
            ins.push(put1(db, "t_def", next_key, &v));
            next_key += 1;
        } else {
            let k = rng.gen_range(0..n as i64);
            rep.push(put1(db, "t_def", k, &v));
        }
        i += 1;
    }
    let elapsed = start.elapsed().as_secs_f64();
    db.set_hnsw_deferred_upkeep(false);
    let left = db.drain_hnsw_pending(None).unwrap();
    println!(
        "sustain {:.1} writes/s for {:.0} s with the background drain: insert {}  replace {}",
        i as f64 / elapsed,
        elapsed,
        summary(&mut ins),
        summary(&mut rep)
    );
    println!("backlog the worker had not drained at the end: {left} rows");
    for _ in 0..ops {
        let v = gen.next();
        put1(db, "t_def", next_key, &v);
        next_key += 1;
    }
    let t = Instant::now();
    let d = db.drain_hnsw_pending(None).unwrap();
    println!(
        "drain throughput: {d} rows in {:.2} s = {:.0} rows/s",
        t.elapsed().as_secs_f64(),
        d as f64 / t.elapsed().as_secs_f64()
    );
}

fn query1(db: &DbInstance, rel: &str, q: &[f32], ef: usize) -> u64 {
    let mut p = BTreeMap::new();
    p.insert("q".to_string(), vec_param(q));
    let t = Instant::now();
    db.run_script(
        &format!("?[k, d] := ~{rel}:idx{{k | query: vec($q), k: 10, ef: {ef}, bind_distance: d}}"),
        p,
        ScriptMutability::Immutable,
    )
    .unwrap();
    t.elapsed().as_nanos() as u64
}

/// Median and range of per-round values, e.g. `0.412 (0.398–0.431)`.
fn med_range(v: &[f64]) -> String {
    let mut s = v.to_vec();
    s.sort_by(|a, b| a.partial_cmp(b).unwrap());
    format!("{:.3} ({:.3}–{:.3})", s[s.len() / 2], s[0], s[s.len() - 1])
}

/// This thread's CPU time in ns, from `clock_gettime(CLOCK_THREAD_CPUTIME_ID)`
/// (exact; the schedstat runtime is only updated at ticks). 0 off Linux.
fn thread_cpu_ns() -> u64 {
    #[cfg(target_os = "linux")]
    {
        #[repr(C)]
        struct Timespec {
            tv_sec: i64,
            tv_nsec: i64,
        }
        extern "C" {
            fn clock_gettime(clock: i32, tp: *mut Timespec) -> i32;
        }
        const CLOCK_THREAD_CPUTIME_ID: i32 = 3;
        let mut t = Timespec {
            tv_sec: 0,
            tv_nsec: 0,
        };
        // SAFETY: `t` is a valid, writable timespec for the call.
        unsafe { clock_gettime(CLOCK_THREAD_CPUTIME_ID, &mut t) };
        t.tv_sec as u64 * 1_000_000_000 + t.tv_nsec as u64
    }
    #[cfg(not(target_os = "linux"))]
    {
        0
    }
}

/// This thread's total time runnable but waiting for a CPU, in ns, from
/// /proc/thread-self/schedstat (updated when the thread is switched in).
fn run_queue_wait_ns() -> u64 {
    std::fs::read_to_string("/proc/thread-self/schedstat")
        .unwrap_or_default()
        .split_whitespace()
        .nth(1)
        .and_then(|x| x.parse().ok())
        .unwrap_or(0)
}

#[derive(Clone, Copy, PartialEq)]
enum Pacing {
    BackToBack,
    Sleep,
    Spin,
    /// Sleep, then an untimed trivial read script, then the timed write.
    SleepWarm,
    /// Sleep, then an untimed one-row write to another relation with no
    /// index (`t_warm`), then the timed write.
    SleepWarmWrite,
}

fn wait_until(due: Instant, pacing: Pacing) {
    match pacing {
        Pacing::BackToBack => {}
        Pacing::Spin => {
            while Instant::now() < due {
                std::hint::spin_loop();
            }
        }
        Pacing::Sleep | Pacing::SleepWarm | Pacing::SleepWarmWrite => {
            if let Some(wait) = due.checked_duration_since(Instant::now()) {
                std::thread::sleep(wait);
            }
        }
    }
}

fn paced_mode(db: &DbInstance, o: &Opts, gen: &mut Gen) {
    let pacings = [
        (Pacing::BackToBack, "back-to-back"),
        (Pacing::Sleep, "sleep"),
        (Pacing::Spin, "spin"),
        (Pacing::SleepWarm, "sleep+read"),
        (Pacing::SleepWarmWrite, "sleep+write"),
    ];
    // (label, relation, pacing, automatic upkeep)
    let mut settings: Vec<(String, &str, Pacing, bool)> = vec![];
    for (rel, upkeeps) in [("t_def", &[true, false][..]), ("t_plain", &[true][..])] {
        for &upkeep in upkeeps {
            for (pacing, name) in pacings {
                let what = match (rel, upkeep) {
                    ("t_plain", _) => "no index",
                    (_, true) => "deferred, upkeep on",
                    _ => "deferred, upkeep off",
                };
                settings.push((format!("{what:<20} {name:<12}"), rel, pacing, upkeep));
            }
        }
    }
    let period = Duration::from_nanos(1_000_000_000 / o.rate);
    let mut next_key = o.n as i64;
    let mut p50s: Vec<Vec<f64>> = vec![vec![]; settings.len()];
    let mut pooled: Vec<Vec<u64>> = vec![vec![]; settings.len()];
    // per setting, pooled per-write (cpu, run-queue wait, blocked) in ns
    let mut split: Vec<[Vec<u64>; 3]> = vec![Default::default(); settings.len()];
    for round in 0..o.rounds {
        wait_quiet(o);
        println!("round {round} loadavg {}", loadavg());
        for j in 0..settings.len() {
            let si = (j + round) % settings.len();
            let (label, rel, pacing, upkeep) = settings[si].clone();
            db.set_hnsw_deferred_upkeep(true);
            db.drain_hnsw_pending(None).unwrap();
            db.set_hnsw_deferred_upkeep(upkeep);
            let mut lat = Vec::with_capacity(o.block);
            let start = Instant::now();
            for i in 0..o.block {
                let v = gen.next();
                wait_until(start + period * i as u32, pacing);
                if pacing == Pacing::SleepWarm {
                    db.run_script(
                        "?[x] <- [[1]]",
                        Default::default(),
                        ScriptMutability::Immutable,
                    )
                    .unwrap();
                }
                if pacing == Pacing::SleepWarmWrite {
                    put1(db, "t_warm", next_key, &v);
                }
                // The schedstat reads stay outside the CPU-clock interval.
                let rq0 = run_queue_wait_ns();
                let cpu0 = thread_cpu_ns();
                let wall = put1(db, rel, next_key, &v);
                let cpu = thread_cpu_ns() - cpu0;
                let rq = run_queue_wait_ns() - rq0;
                lat.push(wall);
                split[si][0].push(cpu);
                split[si][1].push(rq);
                split[si][2].push(wall.saturating_sub(cpu + rq));
                next_key += 1;
            }
            let p50 = pct(&mut lat, 0.5);
            p50s[si].push(p50);
            pooled[si].extend_from_slice(&lat);
            println!(
                "  {label} p50 {p50:.3} ms  p99 {:.3} ms  load after {}",
                pct(&mut lat, 0.99),
                loadavg()
            );
        }
    }
    db.set_hnsw_deferred_upkeep(true);
    println!(
        "paced summary, {} rounds of {} inserts, rate {}/s when paced: per-round p50 median (range), pooled p99",
        o.rounds, o.block, o.rate
    );
    for (si, (label, ..)) in settings.iter().enumerate() {
        println!(
            "  {label} p50 {} ms  p99 {:.3} ms  per-write median: on-CPU {:.3} ms, run-queue wait {:.3} ms, blocked {:.3} ms",
            med_range(&p50s[si]),
            pct(&mut pooled[si], 0.99),
            pct(&mut split[si][0], 0.5),
            pct(&mut split[si][1], 0.5),
            pct(&mut split[si][2], 0.5)
        );
    }
}

/// A writer at `rate` writes/s against `t_def` (insert of a new key and
/// replacement of an existing one, alternating) until `stop`.
fn spawn_writer(
    db: Arc<DbInstance>,
    mut gen: Gen,
    n: usize,
    next_key: Arc<AtomicI64>,
    rate: u64,
    stop: Arc<AtomicBool>,
) -> std::thread::JoinHandle<(Vec<u64>, Vec<u64>)> {
    std::thread::spawn(move || {
        let mut rng = StdRng::seed_from_u64(next_key.load(Ordering::Relaxed) as u64);
        let period = Duration::from_nanos(1_000_000_000 / rate);
        let (mut ins, mut rep) = (vec![], vec![]);
        let start = Instant::now();
        let mut i = 0u32;
        while !stop.load(Ordering::Acquire) {
            if let Some(wait) = (start + period * i).checked_duration_since(Instant::now()) {
                std::thread::sleep(wait);
            }
            let v = gen.next();
            if i.is_multiple_of(2) {
                let k = next_key.fetch_add(1, Ordering::Relaxed);
                ins.push(put1(&db, "t_def", k, &v));
            } else {
                rep.push(put1(&db, "t_def", rng.gen_range(0..n as i64), &v));
            }
            i += 1;
        }
        (ins, rep)
    })
}

fn query_mode(db: Arc<DbInstance>, o: &Opts, gen: &mut Gen) {
    let cap = o.cap.unwrap_or(512) as usize;
    let qs: Vec<Vec<f32>> = (0..1000).map(|_| gen.next()).collect();
    let next_key = Arc::new(AtomicI64::new(o.n as i64));
    let phases = ["quiet", "writes", "full_quiet", "full_writes"];
    // per phase: per-round p50, p99, p99 / quiet p99
    let mut stats: Vec<[Vec<f64>; 3]> = vec![Default::default(); phases.len()];
    let mut qi = 0usize;
    for round in 0..o.rounds {
        let mut quiet_p99 = 0.0;
        for (pi, phase) in phases.iter().enumerate() {
            let full = phase.starts_with("full");
            let writes = phase.ends_with("writes");
            wait_quiet(o);
            db.set_hnsw_deferred_upkeep(true);
            db.drain_hnsw_pending(None).unwrap();
            if full {
                db.set_hnsw_deferred_upkeep(false);
                for _ in 0..cap {
                    let k = next_key.fetch_add(1, Ordering::Relaxed);
                    put1(&db, "t_def", k, &gen.next());
                }
            }
            let stop = Arc::new(AtomicBool::new(false));
            let writer = writes.then(|| {
                spawn_writer(
                    db.clone(),
                    gen.fork(1000 + round as u64 * 10 + pi as u64),
                    o.n,
                    next_key.clone(),
                    o.rate,
                    stop.clone(),
                )
            });
            let load0 = loadavg();
            let t = Instant::now();
            let mut lat = Vec::with_capacity(o.queries);
            for _ in 0..o.queries {
                lat.push(query1(&db, "t_def", &qs[qi % qs.len()], o.ef));
                qi += 1;
            }
            let secs = t.elapsed().as_secs_f64();
            stop.store(true, Ordering::Release);
            let wlat = writer.map(|w| w.join().unwrap());
            let (p50, p99) = (pct(&mut lat, 0.5), pct(&mut lat, 0.99));
            if pi == 0 {
                quiet_p99 = p99;
            }
            stats[pi][0].push(p50);
            stats[pi][1].push(p99);
            stats[pi][2].push(p99 / quiet_p99);
            println!(
                "round {round} {phase:<11} queries {}  p99/quiet {:.2}  {:.1} s  load {} -> {}",
                summary(&mut lat),
                p99 / quiet_p99,
                secs,
                load0,
                loadavg()
            );
            if let Some((mut ins, mut rep)) = wlat {
                println!(
                    "      writer {:.1} writes/s: insert {}  replace {}",
                    (ins.len() + rep.len()) as f64 / secs,
                    summary(&mut ins),
                    summary(&mut rep)
                );
            }
        }
    }
    db.set_hnsw_deferred_upkeep(true);
    println!(
        "query summary, {} rounds of {} queries, ef {}, pending_cap {cap}: per-round median (range)",
        o.rounds, o.queries, o.ef
    );
    for (pi, phase) in phases.iter().enumerate() {
        println!(
            "  {phase:<11} p50 {} ms  p99 {} ms  p99/quiet p99 {}",
            med_range(&stats[pi][0]),
            med_range(&stats[pi][1]),
            med_range(&stats[pi][2])
        );
    }
}

fn scan_mode(db: &DbInstance, o: &Opts, rows: &[(i64, Vec<f32>)], gen: &mut Gen) {
    let (n, dim) = (o.n, o.dim);
    let cap = o.cap.unwrap_or(512);
    let deferred = format!(", deferred_maintenance: true, pending_cap: {cap}");
    let extra: Vec<(i64, Vec<f32>)> = (0..cap as i64)
        .map(|i| (n as i64 + i, gen.next()))
        .collect();
    for rel in ["x", "y", "z", "w"] {
        create_rel(db, rel, dim, false);
    }
    for rel in ["x", "y"] {
        let t = Instant::now();
        load(db, rel, rows);
        create_idx(db, rel, dim, &deferred);
        println!(
            "{rel}: loaded and built in {:.1} s",
            t.elapsed().as_secs_f64()
        );
    }
    create_idx(db, "z", dim, &deferred);
    create_idx(db, "w", dim, "");
    db.set_hnsw_deferred_upkeep(false);
    load(db, "y", &extra);
    let drained = db.drain_hnsw_pending(None).unwrap();
    load(db, "x", &extra);
    load(db, "z", &extra);
    load(db, "w", &extra[..10]);
    println!("y: {drained} extra rows drained into the graph; x, z: {cap} rows pending");
    for rel in ["x", "y", "z"] {
        let res = db.verify_hnsw_index(rel, "idx", Some(1)).unwrap();
        let col = res.headers.iter().position(|h| h == "stats").unwrap();
        if let DataValue::Json(j) = &res.rows[0][col] {
            println!(
                "  {rel}: pending_records {} layer0_vertices {}",
                j.0["pending_records"], j.0["layer0_vertices"]
            );
        }
    }
    let qs: Vec<Vec<f32>> = (0..1000).map(|_| gen.next()).collect();
    let rels = ["x", "y", "z", "w"];
    // warm-up
    for q in qs.iter().take(100) {
        for rel in rels {
            query1(db, rel, q, o.ef);
        }
    }
    let median = |v: &[f64]| {
        let mut s = v.to_vec();
        s.sort_by(|a, b| a.partial_cmp(b).unwrap());
        s[s.len() / 2]
    };
    let mean = |v: &[f64]| v.iter().sum::<f64>() / v.len() as f64;
    let labels = [
        "x  graph n + PENDING full",
        "y  graph n + cap, nothing pending",
        "z  empty graph + PENDING full",
        "w  synchronous index of 10 rows",
    ];
    // per round: median and mean of x - y and of z - w
    let mut per_round: [Vec<f64>; 4] = Default::default();
    for round in 0..o.rounds {
        wait_quiet(o);
        let load0 = loadavg();
        let mut lat: Vec<Vec<u64>> = vec![vec![]; 4];
        for i in 0..o.queries {
            let q = &qs[i % qs.len()];
            for j in 0..4 {
                let r = (i + j) % 4;
                lat[r].push(query1(db, rels[r], q, o.ef));
            }
        }
        let diff = |a: usize, b: usize| -> Vec<f64> {
            lat[a]
                .iter()
                .zip(&lat[b])
                .map(|(x, y)| (*x as f64 - *y as f64) / 1e6)
                .collect()
        };
        let (xy, zw) = (diff(0, 1), diff(2, 3));
        println!(
            "round {round}: n {n} dim {dim} pending_cap {cap} ef {} queries {} (load {load0} -> {})",
            o.ef,
            o.queries,
            loadavg()
        );
        for (r, label) in labels.iter().enumerate() {
            println!("  {label:<34} {}", summary(&mut lat[r].clone()));
        }
        println!(
            "  scan overhead on a real search (x - y, paired): median {:.3} ms  mean {:.3} ms",
            median(&xy),
            mean(&xy)
        );
        println!(
            "  scan alone (z - w, paired):                    median {:.3} ms  mean {:.3} ms",
            median(&zw),
            mean(&zw)
        );
        for (i, v) in [median(&xy), mean(&xy), median(&zw), mean(&zw)]
            .into_iter()
            .enumerate()
        {
            per_round[i].push(v);
        }
    }
    println!(
        "scan summary n {n} dim {dim} pending_cap {cap}, {} rounds: per-round median (range), ms",
        o.rounds
    );
    println!(
        "  x - y: median {}  mean {}",
        med_range(&per_round[0]),
        med_range(&per_round[1])
    );
    println!(
        "  z - w: median {}  mean {}",
        med_range(&per_round[2]),
        med_range(&per_round[3])
    );
}
