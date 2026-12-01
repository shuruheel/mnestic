// SPDX-License-Identifier: MPL-2.0
//
// Full-text top-k timing harness on a corpus shaped like the hybrid-recall
// benchmark (mnestic-benchmarks `hybrid_recall/workload/generate.py`): each
// document is 10 words drawn from its cluster's 200 topic words plus 2 of 20
// shared filler words; each query is 4 topic words of one cluster plus 2
// fillers, OR-joined, k = 100. At 400k documents a filler word has ~40k
// postings and a topic word ~80, so the filler lists dominate the work.
//
//   cargo run --release -p mnestic --features storage-rocksdb --example fts_topk \
//       -- <db dir> [docs=400000] [queries=200] [rounds=3]
//
// `FTS_TOPK_MIXED=<seconds>` instead runs a mixed phase (a writer at 20 new
// documents a second against back-to-back searches); `FTS_UPKEEP=0` turns
// off the engine's persisted-totals upkeep for an on/off comparison.
//
// Production-shaped variant (read-path plan B3): `FTS_TOPK_STOPWORDS=1` builds
// the corpus with a stop-word layer (24 words; the commonest in ~75% of
// documents, with repeats, so tf and document length vary) — use a separate
// <db dir>, the flag only matters when the corpus is built. `FTS_TOPK_MIX=prod`
// then asks sentence-shaped queries: 4-5 common words (stop words on that
// corpus, the shared fillers otherwise) and 2-3 topic words, OR-joined.
// `FTS_MAXSCORE=0` turns off MaxScore pruning so one binary times both paths;
// `FTS_SHORT_LIST=<n>` sets its short-list cut (default 2048 postings).
// After the warm rounds, a `first use` round puts or removes one document
// before each query, which drops the in-memory term statistics, so each query
// pays its first-use cost (the cost under a steady write load).
//
// The corpus is built once into <db dir> (index built after the load, as the
// benchmark does) and reused by later runs. Output: p50/p90/p99/mean per
// round, and a checksum of the returned ids and scores so two builds can be
// compared for identical results (`FTS_TOPK_DUMP=<file>` writes every result).
use std::collections::BTreeMap;
use std::io::Write;
use std::time::Instant;

use cozo::{
    DataValue, DbInstance, ScriptMutability, FTS_DISABLE_MAXSCORE, FTS_MAXSCORE_PROBES,
    FTS_MAXSCORE_SEARCHES, FTS_MAXSCORE_SHORT_LIST, FTS_TERM_STAT_SCANS,
};
use rand::rngs::StdRng;
use rand::seq::SliceRandom;
use rand::{Rng, SeedableRng};

const CLUSTERS: usize = 256;
const TOPIC: usize = 200;
const FILLERS: usize = 20;
const K: i64 = 100;

/// `FTS_TOPK_K=<n>` overrides K (mindgraph-rs asks for k = max(limit, 1000)).
fn k() -> i64 {
    std::env::var("FTS_TOPK_K").ok().and_then(|v| v.parse().ok()).unwrap_or(K)
}
const STOPWORDS: usize = 24;

/// Share of documents carrying stop word `i` (geometric: 75% down to ~4%).
fn stop_share(i: usize) -> f64 {
    0.75 * 0.88f64.powi(i as i32)
}

fn word(i: usize) -> String {
    // Pseudo-words of 5-9 letters, distinct per index.
    const SYL: [&str; 16] = [
        "ka", "lo", "mi", "ne", "ru", "sa", "to", "vi", "be", "da", "fo", "gu", "ha", "ji", "pe",
        "zu",
    ];
    let mut s = String::new();
    let mut x = i + 1;
    while x > 0 {
        s.push_str(SYL[x % 16]);
        x /= 16;
    }
    s.push('x');
    s
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let dir = args.get(1).expect("db dir");
    let docs: usize = args.get(2).map_or(400_000, |s| s.parse().unwrap());
    let nq: usize = args.get(3).map_or(200, |s| s.parse().unwrap());
    let rounds: usize = args.get(4).map_or(3, |s| s.parse().unwrap());

    let mut rng = StdRng::seed_from_u64(1234);
    let vocab = CLUSTERS * TOPIC;
    let topics: Vec<Vec<usize>> = (0..CLUSTERS)
        .map(|_| (0..TOPIC).map(|_| rng.gen_range(0..vocab)).collect())
        .collect();
    let fillers: Vec<usize> = (0..FILLERS).map(|i| vocab + i).collect();
    let stops: Vec<usize> = (0..STOPWORDS).map(|i| vocab + FILLERS + i).collect();
    let with_stops = std::env::var("FTS_TOPK_STOPWORDS").as_deref() == Ok("1");
    let prod_mix = std::env::var("FTS_TOPK_MIX").as_deref() == Ok("prod");
    if std::env::var("FTS_MAXSCORE").as_deref() == Ok("0") {
        FTS_DISABLE_MAXSCORE.with(|d| d.set(true));
    }
    if let Ok(v) = std::env::var("FTS_SHORT_LIST") {
        FTS_MAXSCORE_SHORT_LIST.with(|c| c.set(v.parse().unwrap()));
    }

    let fresh = !std::path::Path::new(dir).join("manifest").exists();
    let db = DbInstance::new("rocksdb", dir, "").unwrap();
    if fresh {
        let t = Instant::now();
        db.run_script(
            ":create chunk {cid: String => text: String}",
            BTreeMap::new(),
            ScriptMutability::Mutable,
        )
        .unwrap();
        let mut doc_rng = StdRng::seed_from_u64(99);
        for start in (0..docs).step_by(2000) {
            let rows: Vec<DataValue> = (start..(start + 2000).min(docs))
                .map(|i| {
                    let c = doc_rng.gen_range(0..CLUSTERS);
                    let mut ws: Vec<usize> = topics[c]
                        .choose_multiple(&mut doc_rng, 10)
                        .copied()
                        .collect();
                    ws.extend(fillers.choose_multiple(&mut doc_rng, 2).copied());
                    if with_stops {
                        for (si, &sw) in stops.iter().enumerate() {
                            if doc_rng.gen_bool(stop_share(si)) {
                                ws.push(sw);
                                if si < 3 && doc_rng.gen_bool(0.3) {
                                    ws.push(sw);
                                }
                            }
                        }
                    }
                    ws.shuffle(&mut doc_rng);
                    let text = ws.iter().map(|&w| word(w)).collect::<Vec<_>>().join(" ");
                    DataValue::List(vec![
                        DataValue::from(format!("c{i}")),
                        DataValue::from(text),
                    ])
                })
                .collect();
            let mut p = BTreeMap::new();
            p.insert("rows".to_string(), DataValue::List(rows));
            db.run_script(
                "?[cid, text] <- $rows :put chunk {cid => text}",
                p,
                ScriptMutability::Mutable,
            )
            .unwrap();
        }
        db.run_script(
            "::fts create chunk:fts {extractor: text, tokenizer: Simple, filters: [Lowercase]}",
            BTreeMap::new(),
            ScriptMutability::Mutable,
        )
        .unwrap();
        eprintln!("built {docs} docs in {:.1}s", t.elapsed().as_secs_f64());
    }

    let mut q_rng = StdRng::seed_from_u64(7);
    let queries: Vec<String> = (0..nq)
        .map(|_| {
            let c = q_rng.gen_range(0..CLUSTERS);
            if prod_mix {
                // A sentence: common words first, as in "how did X ...".
                let common = if with_stops { &stops[..12] } else { &fillers[..] };
                let nc = q_rng.gen_range(4..=5);
                let nr = q_rng.gen_range(2..=3);
                let mut ws: Vec<usize> = common.choose_multiple(&mut q_rng, nc).copied().collect();
                ws.extend(topics[c].choose_multiple(&mut q_rng, nr).copied());
                ws.shuffle(&mut q_rng);
                return ws.iter().map(|&w| word(w)).collect::<Vec<_>>().join(" OR ");
            }
            let mut ws: Vec<usize> = topics[c].choose_multiple(&mut q_rng, 4).copied().collect();
            ws.extend(fillers.choose_multiple(&mut q_rng, 2).copied());
            ws.iter().map(|&w| word(w)).collect::<Vec<_>>().join(" OR ")
        })
        .collect();
    let script = "?[cid, score] := ~chunk:fts{cid | query: $q, k: $k, bind_score: score} \
                  :order -score, cid :limit $k";
    let run = |q: &str| {
        let mut p = BTreeMap::new();
        p.insert("q".to_string(), DataValue::from(q));
        p.insert("k".to_string(), DataValue::from(k()));
        db.run_script(script, p, ScriptMutability::Immutable).unwrap()
    };
    if let Ok(secs) = std::env::var("FTS_TOPK_MIXED") {
        mixed(&db, &queries, secs.parse().unwrap(), docs);
        return;
    }
    let pct_of = |times: &mut Vec<f64>| {
        times.sort_by(|a, b| a.partial_cmp(b).unwrap());
        let pct = |p: f64| times[((times.len() as f64 * p) as usize).min(times.len() - 1)];
        let mean = times.iter().sum::<f64>() / times.len() as f64;
        format!(
            "p50 {:.2} ms  p90 {:.2}  p95 {:.2}  p99 {:.2}  mean {:.2}",
            pct(0.5),
            pct(0.9),
            pct(0.95),
            pct(0.99),
            mean
        )
    };
    let counters = || {
        (
            FTS_MAXSCORE_SEARCHES.with(|c| c.get()),
            FTS_TERM_STAT_SCANS.with(|c| c.get()),
            FTS_MAXSCORE_PROBES.with(|c| c.get()),
        )
    };
    println!(
        "mix {} corpus {} maxscore {}",
        if prod_mix { "prod" } else { "bench" },
        if with_stops { "stopwords" } else { "plain" },
        if FTS_DISABLE_MAXSCORE.with(|d| d.get()) { "off" } else { "on" }
    );
    // Warm the cache and the persisted totals. The very first query after
    // open also seeds the corpus totals; the pass is reported, not compared.
    let mut times = Vec::with_capacity(nq);
    let c0 = counters();
    for q in &queries {
        let t = Instant::now();
        run(q);
        times.push(t.elapsed().as_secs_f64() * 1e3);
    }
    let c1 = counters();
    let first = times[0];
    println!(
        "warm-up pass: first query {:.2} ms; {}  (maxscore searches {}, term-stat scans {})",
        first,
        pct_of(&mut times),
        c1.0 - c0.0,
        c1.1 - c0.1
    );
    let mut dump = std::env::var("FTS_TOPK_DUMP")
        .ok()
        .map(|p| std::fs::File::create(p).unwrap());
    for round in 0..rounds {
        let mut times = Vec::with_capacity(nq);
        let mut checksum = 0u64;
        for (qi, q) in queries.iter().enumerate() {
            let t = Instant::now();
            let rows = run(q).rows;
            times.push(t.elapsed().as_secs_f64() * 1e3);
            for r in &rows {
                let id = r[0].get_str().unwrap();
                let score = r[1].get_float().unwrap();
                checksum = checksum
                    .wrapping_mul(31)
                    .wrapping_add(id.bytes().map(u64::from).sum::<u64>())
                    .wrapping_add((score * 1e6).round() as u64);
                if round == 0 {
                    if let Some(f) = dump.as_mut() {
                        writeln!(f, "{qi}\t{id}\t{score:.9}").unwrap();
                    }
                }
            }
        }
        let c = counters();
        println!(
            "round {round}: {}  checksum {checksum:x}  (term-stat scans {}, probes/query {:.0})",
            pct_of(&mut times),
            c.1 - c1.1,
            (c.2 - c1.2) as f64 / ((round + 1) * nq) as f64
        );
    }
    // Breakdown in place of a sampling profile (perf events are not open to
    // the benchmark user): with `--features test-hooks` and
    // `FTS_TOPK_PROFILE=1`, one more pass runs each query under a measurement
    // capture and prints where the wall time went by storage call.
    #[cfg(feature = "test-hooks")]
    if std::env::var("FTS_TOPK_PROFILE").as_deref() == Ok("1") {
        let mut totals: BTreeMap<&'static str, u64> = BTreeMap::new();
        let mut wall = 0u64;
        for (qi, q) in queries.iter().enumerate() {
            let (_, trace) = cozo::measurement::capture(qi as u64, true, || run(q));
            wall += trace.end_ns - trace.start_ns;
            for (label, n) in trace.counters {
                *totals.entry(label).or_default() += n;
            }
        }
        let per_q = |ns: u64| ns as f64 / 1e6 / nq as f64;
        println!("profile: wall {:.3} ms/query", per_q(wall));
        let mut storage = 0u64;
        for (label, n) in &totals {
            if label.ends_with("_ns") {
                storage += n;
                println!(
                    "  {label:<24} {:.3} ms/query  ({:.0}% of wall)",
                    per_q(*n),
                    100.0 * *n as f64 / wall as f64
                );
            } else {
                println!("  {label:<24} {:.1} calls/query", *n as f64 / nq as f64);
            }
        }
        println!(
            "  outside storage calls  {:.3} ms/query  ({:.0}% of wall; decode, scoring, merge, query engine)",
            per_q(wall.saturating_sub(storage)),
            100.0 * wall.saturating_sub(storage) as f64 / wall as f64
        );
    }
    // First use: a one-document write before each query drops the index's
    // in-memory term statistics (and changes the corpus by that document,
    // so this round has no checksum).
    if std::env::var("FTS_TOPK_FIRST").as_deref() != Ok("0") {
        let mut times = Vec::with_capacity(nq);
        let c0 = counters();
        for (qi, q) in queries.iter().enumerate() {
            let script = if qi % 2 == 0 {
                "?[cid, text] <- [['zz-first-use', 'zzfirstuse']] :put chunk {cid => text}"
            } else {
                "?[cid] <- [['zz-first-use']] :rm chunk {cid}"
            };
            db.run_script(script, BTreeMap::new(), ScriptMutability::Mutable)
                .unwrap();
            let t = Instant::now();
            run(q);
            times.push(t.elapsed().as_secs_f64() * 1e3);
        }
        if nq % 2 == 1 {
            db.run_script(
                "?[cid] <- [['zz-first-use']] :rm chunk {cid}",
                BTreeMap::new(),
                ScriptMutability::Mutable,
            )
            .unwrap();
        }
        let c = counters();
        println!(
            "first use (after a write): {}  (term-stat scans {})",
            pct_of(&mut times),
            c.1 - c0.1
        );
    }
}

/// Mixed phase like the benchmark's: one thread writes a new document 20
/// times a second while this one searches back to back. `FTS_UPKEEP=0` turns
/// the engine's persisted-totals upkeep off. Prints write and search
/// latency percentiles.
fn mixed(db: &DbInstance, queries: &[String], secs: u64, docs: usize) {
    #[cfg(feature = "storage-rocksdb")]
    if std::env::var("FTS_UPKEEP").as_deref() == Ok("0") {
        if let DbInstance::RocksDb(inner) = db {
            inner.set_fts_stats_upkeep(false);
        }
    }
    let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let writer = {
        let (db, stop) = (db.clone(), stop.clone());
        std::thread::spawn(move || {
            let mut lat = Vec::new();
            let start = Instant::now();
            let mut i = 0u64;
            while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                let due = start + std::time::Duration::from_millis(50 * i);
                if let Some(wait) = due.checked_duration_since(Instant::now()) {
                    std::thread::sleep(wait);
                }
                let mut p = BTreeMap::new();
                p.insert(
                    "rows".to_string(),
                    DataValue::List(vec![DataValue::List(vec![
                        DataValue::from(format!("m{}-{i}", docs)),
                        DataValue::from(format!("{} {} {}", word(i as usize % 5000), word(51200), word(51201))),
                    ])]),
                );
                let t = Instant::now();
                db.run_script(
                    "?[cid, text] <- $rows :put chunk {cid => text}",
                    p,
                    ScriptMutability::Mutable,
                )
                .unwrap();
                lat.push(t.elapsed().as_secs_f64() * 1e3);
                i += 1;
            }
            lat
        })
    };
    let script = "?[cid, score] := ~chunk:fts{cid | query: $q, k: $k, bind_score: score}";
    let mut qlat = Vec::new();
    let start = Instant::now();
    let mut qi = 0;
    while start.elapsed().as_secs() < secs {
        let mut p = BTreeMap::new();
        p.insert("q".to_string(), DataValue::from(queries[qi % queries.len()].as_str()));
        p.insert("k".to_string(), DataValue::from(k()));
        let t = Instant::now();
        db.run_script(script, p, ScriptMutability::Immutable).unwrap();
        qlat.push(t.elapsed().as_secs_f64() * 1e3);
        qi += 1;
    }
    stop.store(true, std::sync::atomic::Ordering::Relaxed);
    let mut wlat = writer.join().unwrap();
    let pct = |v: &mut Vec<f64>, p: f64| {
        v.sort_by(|a, b| a.partial_cmp(b).unwrap());
        v[((v.len() as f64 * p) as usize).min(v.len() - 1)]
    };
    println!(
        "mixed {secs}s: writes {} p50 {:.2} p95 {:.2} p99 {:.2} max {:.2} | searches {} p50 {:.2} p99 {:.2}",
        wlat.len(),
        pct(&mut wlat, 0.5),
        pct(&mut wlat, 0.95),
        pct(&mut wlat, 0.99),
        pct(&mut wlat, 1.0),
        qlat.len(),
        pct(&mut qlat, 0.5),
        pct(&mut qlat, 0.99)
    );
}
