// SPDX-License-Identifier: MPL-2.0
use super::{word, K};
use cozo::{
    DataValue, DbInstance, NamedRows, ScriptMutability, FTS_BASE_ROW_FETCHES, FTS_FORCE_EXHAUSTIVE,
    FTS_LITERAL_SCANS, FTS_PREDICATES, FTS_TOPK_SEARCHES, FTS_WIDENINGS,
};
use rand::rngs::StdRng;
use rand::seq::SliceRandom;
use rand::Rng;
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::path::Path;
use std::time::Instant;

pub fn hash_document(digest: &mut Sha256, id: &str, text: &str, bucket: i64) {
    for s in [id, text] {
        digest.update((s.len() as u64).to_le_bytes());
        digest.update(s);
    }
    digest.update(bucket.to_le_bytes());
}

// Generator from the #120 timing prototype, without the MaxScore changes.
pub fn add_stopwords(words: &mut Vec<usize>, start: usize, rng: &mut StdRng) {
    for i in 0..24 {
        if rng.gen_bool(0.75 * 0.88f64.powi(i)) {
            words.push(start + i as usize);
            if i < 3 && rng.gen_bool(0.3) {
                words.push(start + i as usize);
            }
        }
    }
}

pub fn sentence_query(rng: &mut StdRng, topics: &[usize], start: usize) -> String {
    let common: Vec<_> = (start..start + 12).collect();
    let nc = rng.gen_range(4..=5);
    let nr = rng.gen_range(2..=3);
    let mut words: Vec<_> = common.choose_multiple(rng, nc).copied().collect();
    words.extend(topics.choose_multiple(rng, nr).copied());
    words.shuffle(rng);
    words.into_iter().map(word).collect::<Vec<_>>().join(" OR ")
}

const FILTERS: [&str; 5] = [
    "bucket < 700",
    "bucket < 10",
    "bucket < 1",
    "bucket < 0",
    "score < $cut",
];
const ARMS: usize = 1 + 2 * FILTERS.len();

fn execute(db: &DbInstance, script: &str, params: BTreeMap<String, DataValue>) -> NamedRows {
    db.run_script(script, params, ScriptMutability::Immutable)
        .unwrap()
}

fn script(predicate: Option<&str>, k: i64) -> String {
    let filter = predicate.map_or(String::new(), |p| format!(", filter:{p}"));
    format!("?[cid,score] := ~chunk:fts{{cid,bucket | query:$q, k:{k}, bind_score:score{filter}}} :order -score,cid")
}

fn counters() -> [u64; 5] {
    [
        FTS_TOPK_SEARCHES.with(|c| c.get()),
        FTS_LITERAL_SCANS.with(|c| c.get()),
        FTS_WIDENINGS.with(|c| c.get()),
        FTS_BASE_ROW_FETCHES.with(|c| c.get()),
        FTS_PREDICATES.with(|c| c.get()),
    ]
}

fn rss() -> (String, String) {
    let stat =
        std::fs::read_to_string("/proc/self/status").expect("RSS probes require Linux procfs");
    let field = |key| {
        stat.lines()
            .find(|line| line.starts_with(key))
            .unwrap()
            .split_whitespace()
            .nth(1)
            .unwrap()
            .to_string()
    };
    (field("VmRSS:"), field("VmHWM:"))
}

pub fn run(
    mode: &str,
    db: &DbInstance,
    dir: &Path,
    docs: usize,
    queries: &[String],
    rounds: usize,
) {
    let input =
        std::fs::read_to_string(dir.join("filtered-input")).expect("filtered corpus provenance");
    assert_eq!(
        input
            .split_whitespace()
            .next()
            .unwrap()
            .parse::<usize>()
            .unwrap(),
        docs
    );
    let qhash = format!("{:x}", Sha256::digest(serde_json::to_vec(queries).unwrap()));
    println!("input {input} query_sha256 {qhash}");
    let calibration = dir.join(format!("cutoffs-{qhash}.json"));
    if mode == "build" {
        assert_eq!(
            execute(db, "?[count(cid)] := *chunk{cid}", BTreeMap::new()).rows[0][0].get_int(),
            Some(docs as i64)
        );
        let cuts: Vec<_> = queries
            .iter()
            .map(|q| {
                let hits = execute(
                    db,
                    &script(None, 2 * K + 16),
                    BTreeMap::from([("q".into(), q.as_str().into())]),
                );
                assert_eq!(hits.rows.len(), (2 * K + 16) as usize);
                hits.rows.last().unwrap()[1].get_float().unwrap().to_bits()
            })
            .collect();
        std::fs::write(calibration, serde_json::to_vec(&cuts).unwrap()).unwrap();
        return;
    }
    if mode == "interrupt" {
        #[cfg(feature = "test-hooks")]
        {
            interrupt(db, queries);
            return;
        }
        #[cfg(not(feature = "test-hooks"))]
        panic!("interrupt probes require --features test-hooks");
    }
    let cutoffs: Vec<u64> = serde_json::from_slice(&std::fs::read(calibration).unwrap()).unwrap();
    let memory_arm = (mode == "memory").then(|| {
        std::env::var("FTS_MEMORY_ARM")
            .unwrap()
            .parse::<usize>()
            .unwrap()
    });
    assert!(memory_arm.is_none_or(|a| a < ARMS));
    if memory_arm.is_some() {
        println!("startup_rss_kib {:?}", rss());
    }
    let passes = if memory_arm.is_some() { 1 } else { rounds + 1 };
    for round in 0..passes {
        for (qi, q) in queries.iter().enumerate() {
            let mut signatures = [None; ARMS];
            for i in 0..ARMS {
                let offset = round + qi;
                let arm = (offset
                    + if offset.is_multiple_of(2) {
                        i
                    } else {
                        ARMS - i
                    })
                    % ARMS;
                if memory_arm.is_some_and(|a| a != arm) {
                    continue;
                }
                let filter = arm.checked_sub(1).map(|a| FILTERS[a / 2]);
                let exhaustive = arm > 0 && arm.is_multiple_of(2);
                FTS_FORCE_EXHAUSTIVE.with(|f| f.set(exhaustive));
                let params = BTreeMap::from([
                    ("q".into(), q.as_str().into()),
                    ("cut".into(), f64::from_bits(cutoffs[qi]).into()),
                ]);
                let script = script(filter, K);
                let before = counters();
                let t = Instant::now();
                let rows = execute(db, &script, params).rows;
                let us = t.elapsed().as_micros();
                let after = counters();
                let [top, scans, widen, reads, predicates] =
                    std::array::from_fn(|i| after[i] - before[i]);
                assert_eq!(top, u64::from(!exhaustive));
                assert_eq!(scans, q.split(" OR ").count() as u64);
                if matches!(arm, 7 | 9) {
                    assert_eq!(widen, 1);
                }
                let mut digest = Sha256::new();
                for row in &rows {
                    let id = row[0].get_str().unwrap();
                    digest.update((id.len() as u64).to_le_bytes());
                    digest.update(id);
                    digest.update(row[1].get_float().unwrap().to_bits().to_le_bytes());
                }
                let sig = digest.finalize();
                println!(
                    "{}",
                    serde_json::json!({"round":round,"query":qi,"arm":arm,"us":us,"cut_bits":cutoffs[qi],"hits":rows.len(),"hash":format!("{sig:x}"),"top":top,"scans":scans,"widen":widen,"reads":reads,"predicates":predicates})
                );
                signatures[arm] = Some(sig);
            }
            if memory_arm.is_none() {
                for [fast, full] in signatures[1..].as_chunks::<2>().0 {
                    assert_eq!(fast, full);
                }
            }
        }
    }
    if memory_arm.is_some() {
        println!("end_rss_kib {:?}", rss());
    }
}

#[cfg(feature = "test-hooks")]
fn interrupt(db: &DbInstance, queries: &[String]) {
    use cozo::measurement::{capture, now_ns, probe_fts_interruption};
    let phases = [
        "cold statistics",
        "term scan",
        "exhaustive term scan",
        "exhaustive ordering",
        "first merge",
        "list extraction",
        "second merge",
        "heap build",
        "heap extraction",
        "read",
    ];
    let only = std::env::var("FTS_INTERRUPT_PHASE").ok();
    assert!(only.as_ref().is_none_or(|p| phases.contains(&p.as_str())));
    for phase in phases {
        if only.as_deref().is_some_and(|p| p != phase) {
            continue;
        }
        for timeout in [false, true] {
            FTS_FORCE_EXHAUSTIVE.with(|f| f.set(phase.starts_with("exhaustive")));
            // TF avoids seeding the disabled statistics cache in the later phases.
            let kind = if phase == "cold statistics" {
                "bm25"
            } else {
                "tf"
            };
            let query=format!("?[cid] := ~chunk:fts{{cid | query:$q,k:100,score_kind:'{kind}',filter:false}} :timeout 20");
            let params = BTreeMap::from([("q".into(), queries[0].as_str().into())]);
            let ((result, probe), trace) = capture(0, true, || {
                probe_fts_interruption(phase, timeout, || {
                    let result = db.run_script(&query, params, ScriptMutability::Immutable);
                    (result, now_ns())
                })
            });
            let (result, returned_ns) = result;
            let error = result.unwrap_err();
            let code = error.code().unwrap().to_string();
            assert_eq!(
                code,
                if timeout {
                    "eval::timeout"
                } else {
                    "eval::killed"
                },
                "{error:?}"
            );
            let armed = probe.armed_ns.expect(phase);
            let delay = returned_ns.saturating_sub(armed);
            println!(
                "{}",
                serde_json::json!({"phase":phase,"timeout":timeout,"detected":probe.detected_in,"armed_ns":armed,"returned_ns":returned_ns,"overshoot_ns":delay,"store_max_ns":trace.counters.get("store.read_max_ns"),"code":code})
            );
            assert!(probe.detected_in.is_some());
        }
    }
}
