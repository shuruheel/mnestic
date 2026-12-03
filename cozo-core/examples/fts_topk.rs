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
// The corpus is built once into <db dir> (index built after the load, as the
// benchmark does) and reused by later runs. Output: p50/p90/p99/mean per
// round, and a checksum of the returned ids and scores so two builds can be
// compared for identical results (`FTS_TOPK_DUMP=<file>` writes every result).
// With FTS_FILTERED=build|timing|memory|interrupt this example runs the
// filtered retrieval acceptance protocol on its own stop-word corpus.
#[path = "fts_topk/filtered.rs"]
mod filtered;
use std::collections::BTreeMap;
use std::io::Write;
use std::time::Instant;

use cozo::{DataValue, DbInstance, ScriptMutability};
use rand::rngs::StdRng;
use rand::seq::SliceRandom;
use rand::{Rng, SeedableRng};

const CLUSTERS: usize = 256;
const TOPIC: usize = 200;
const FILLERS: usize = 20;
const K: i64 = 100;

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
    let mode = std::env::var("FTS_FILTERED").ok();
    let vocab = CLUSTERS * TOPIC;
    let topics: Vec<Vec<usize>> = (0..CLUSTERS)
        .map(|_| (0..TOPIC).map(|_| rng.gen_range(0..vocab)).collect())
        .collect();
    let fillers: Vec<usize> = (0..FILLERS).map(|i| vocab + i).collect();

    let fresh = !std::path::Path::new(dir).join("manifest").exists();
    if let Some(mode) = mode.as_deref() {
        assert!(matches!(mode, "build" | "timing" | "memory" | "interrupt"));
        assert!(
            !fresh || mode == "build",
            "build the acceptance corpus first"
        );
    }
    let opts = if mode.as_deref() == Some("interrupt") {
        r#"{"persisted_fts_stats":false}"#
    } else {
        ""
    };
    let db = DbInstance::new("rocksdb", dir, opts).unwrap();
    let mut digest = sha2::Sha256::default();
    if fresh {
        let t = Instant::now();
        db.run_script(
            if mode.is_some() {
                ":create chunk {cid:String => text:String, bucket:Int}"
            } else {
                ":create chunk {cid: String => text: String}"
            },
            BTreeMap::new(),
            ScriptMutability::Mutable,
        )
        .unwrap();
        let create_index =
            || {
                db.run_script(
            "::fts create chunk:fts {extractor: text, tokenizer: Simple, filters: [Lowercase]}",
            BTreeMap::new(), ScriptMutability::Mutable,
        ).unwrap()
            };
        // Bound index-construction memory on the 1.5M-document fixture.
        // Both acceptance corpora maintain postings in 2000-document commits.
        if mode.is_some() {
            create_index();
        }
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
                    if mode.is_some() {
                        filtered::add_stopwords(&mut ws, vocab + FILLERS, &mut doc_rng);
                    }
                    ws.shuffle(&mut doc_rng);
                    let text = ws.iter().map(|&w| word(w)).collect::<Vec<_>>().join(" ");
                    let id = format!("c{i}");
                    let bucket = (i % 1000) as i64;
                    if mode.is_some() {
                        filtered::hash_document(&mut digest, &id, &text, bucket);
                    }
                    let mut row = vec![DataValue::from(id), DataValue::from(text)];
                    if mode.is_some() {
                        row.push(DataValue::from(bucket));
                    }
                    DataValue::List(row)
                })
                .collect();
            let mut p = BTreeMap::new();
            p.insert("rows".to_string(), DataValue::List(rows));
            db.run_script(
                if mode.is_some() {
                    "?[cid,text,bucket] <- $rows :put chunk {cid=>text,bucket}"
                } else {
                    "?[cid, text] <- $rows :put chunk {cid => text}"
                },
                p,
                ScriptMutability::Mutable,
            )
            .unwrap();
        }
        if mode.is_none() {
            create_index();
        }
        if mode.is_some() {
            use sha2::Digest;
            std::fs::write(
                std::path::Path::new(dir).join("filtered-input"),
                format!("{docs} {:x}", digest.finalize()),
            )
            .unwrap();
        }
        eprintln!("built {docs} docs in {:.1}s", t.elapsed().as_secs_f64());
    }

    let mut q_rng = StdRng::seed_from_u64(7);
    let queries: Vec<String> = (0..nq)
        .map(|_| {
            let c = q_rng.gen_range(0..CLUSTERS);
            if mode.is_some() {
                return filtered::sentence_query(&mut q_rng, &topics[c], vocab + FILLERS);
            }
            let mut ws: Vec<usize> = topics[c].choose_multiple(&mut q_rng, 4).copied().collect();
            ws.extend(fillers.choose_multiple(&mut q_rng, 2).copied());
            ws.iter().map(|&w| word(w)).collect::<Vec<_>>().join(" OR ")
        })
        .collect();
    if let Some(mode) = mode {
        filtered::run(
            &mode,
            &db,
            std::path::Path::new(dir),
            docs,
            &queries,
            rounds,
        );
        return;
    }
    let script = "?[cid, score] := ~chunk:fts{cid | query: $q, k: $k, bind_score: score} \
                  :order -score, cid :limit $k";
    let run = |q: &str| {
        let mut p = BTreeMap::new();
        p.insert("q".to_string(), DataValue::from(q));
        p.insert("k".to_string(), DataValue::from(K));
        db.run_script(script, p, ScriptMutability::Immutable).unwrap()
    };
    if let Ok(secs) = std::env::var("FTS_TOPK_MIXED") {
        mixed(&db, &queries, secs.parse().unwrap(), docs);
        return;
    }
    // Warm the cache and the persisted totals.
    for q in &queries {
        run(q);
    }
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
        times.sort_by(|a, b| a.partial_cmp(b).unwrap());
        let pct = |p: f64| times[((times.len() as f64 * p) as usize).min(times.len() - 1)];
        let mean = times.iter().sum::<f64>() / times.len() as f64;
        println!(
            "round {round}: p50 {:.2} ms  p90 {:.2}  p99 {:.2}  mean {:.2}  checksum {checksum:x}",
            pct(0.5),
            pct(0.9),
            pct(0.99),
            mean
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
        p.insert("k".to_string(), DataValue::from(K));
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
