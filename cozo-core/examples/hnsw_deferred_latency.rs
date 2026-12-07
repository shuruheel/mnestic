// SPDX-License-Identifier: MPL-2.0
//
// Single-row write latency of a deferred HNSW index against a synchronous one
// on the same data (spec `hnsw-deferred-maintenance.md` §6.2, part 1), and
// writer latency beside a drain loop at several drain batch sizes.
//
//   cargo run --release -p mnestic --features storage-rocksdb \
//       --example hnsw_deferred_latency -- <n> <dim> [ops=1000] [mode=latency|drain|sustain] [tt=0|1] [secs=60] [rate=20]
//
// `tt=1` makes the relations transaction-time (`k: Int, tt: TxTime`).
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
// Data: Gaussian vectors around 200 centres, Cosine, m 16, ef_construction 50.
// /proc/loadavg is printed before and after.
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Instant;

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

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let n: usize = args.get(1).and_then(|s| s.parse().ok()).unwrap_or(40_000);
    let dim: usize = args.get(2).and_then(|s| s.parse().ok()).unwrap_or(384);
    let mut ops = 1000usize;
    let mut mode = "latency".to_string();
    let mut tt = false;
    let mut secs = 60u64;
    let mut rate = 20u64;
    for a in args.iter().skip(3) {
        if let Some(v) = a.strip_prefix("ops=") {
            ops = v.parse().unwrap();
        } else if let Some(v) = a.strip_prefix("mode=") {
            mode = v.to_string();
        } else if let Some(v) = a.strip_prefix("secs=") {
            secs = v.parse().unwrap();
        } else if let Some(v) = a.strip_prefix("rate=") {
            rate = v.parse().unwrap();
        } else if let Some(v) = a.strip_prefix("tt=") {
            tt = v == "1" || v == "true";
        }
    }
    let dir = tempfile::tempdir().unwrap();
    let db = DbInstance::new("rocksdb", dir.path().to_str().unwrap(), Default::default()).unwrap();
    println!(
        "n {n} dim {dim} ops {ops} mode {mode} tt {tt}; loadavg at start: {}",
        loadavg()
    );
    let mut gen = Gen::new(dim, 1);
    let rows: Vec<(i64, Vec<f32>)> = (0..n as i64).map(|k| (k, gen.next())).collect();
    let rels: &[(&str, &str)] = if mode == "drain" || mode == "sustain" {
        &[("t_def", ", deferred_maintenance: true")]
    } else {
        &[("t_sync", ""), ("t_def", ", deferred_maintenance: true")]
    };
    for (rel, extra) in rels {
        db.run_script(
            &format!(
                ":create {rel} {{k: Int{} => e: <F32; {dim}>}}",
                if tt { ", tt: TxTime" } else { "" }
            ),
            Default::default(),
            ScriptMutability::Mutable,
        )
        .unwrap();
        let t = Instant::now();
        load(&db, rel, &rows);
        db.run_script(
            &format!("::hnsw create {rel}:idx {{ dim: {dim}, dtype: F32, fields: [e], distance: Cosine, m: 16, ef_construction: 50{extra} }}"),
            Default::default(),
            ScriptMutability::Mutable,
        )
        .unwrap();
        println!(
            "{rel}: loaded and built in {:.1} s",
            t.elapsed().as_secs_f64()
        );
    }

    if mode == "sustain" {
        sustain_mode(&db, n, ops, secs, rate, &mut gen);
        println!("loadavg at end: {}", loadavg());
        return;
    }
    if mode == "drain" {
        drain_mode(Arc::new(db), n, ops, &mut gen);
        println!("loadavg at end: {}", loadavg());
        return;
    }

    let mut rng = StdRng::seed_from_u64(2);
    let mut lat: BTreeMap<(&str, &str), Vec<u64>> = BTreeMap::new();
    // insert new keys
    for i in 0..ops {
        let k = (n + i) as i64;
        let v = gen.next();
        for (rel, _) in rels {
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
        for (rel, _) in rels {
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
        for (rel, _) in rels {
            lat.entry(("delete", rel))
                .or_default()
                .push(rm1(&db, rel, k));
        }
    }
    for phase in ["insert", "replace", "delete"] {
        for (rel, _) in rels {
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
