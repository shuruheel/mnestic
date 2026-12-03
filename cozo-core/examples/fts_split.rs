// SPDX-License-Identifier: MPL-2.0
//
// Read-path plan O2: split the cost of MindGraph's `/retrieve text` query on a
// copy of a real graph into posting scans, the k = 1000 heap, and the node
// join. Every variant runs the same OR-joined query string the server builds
// (lowercase letters and digits, distinct terms, " OR "), on the three FTS
// indexes MindGraph searches (`node:label_fts`, `node:summary_fts`,
// `node_search:search_text_fts`).
//
//   cargo run --release -p mnestic --features storage-rocksdb --example fts_split \
//       -- <db dir> <queries.jsonl> [passes=5]
//
// queries.jsonl: one `{"id", "query", "intent"}` row per line (rank-eval
// format); `query` is timed as the keyword form, `intent` as the sentence form,
// and each again with English stop words dropped ("nostop").
//
// Variants:
//   prod      the production script: 3 FTS rules at k, max-combined, join the
//             full `*node` row, live only, 9 type exclusions, top 10
//   keys      as prod, joining only uid, node_type and tombstone_at
//   scan      the 3 FTS rules and the combine, top 10, no join
//   label | summary | text   one FTS rule alone
//   live-label | live-summary | live-text   one rule's top-k hits that pass
//             production's filters (count in `rows`; time includes the join)
// each at k = 1000 (production) and, for prod and scan, k = 10 and 100.
//
// The database is opened read-write (RocksDB replays its log) but only read.
// Output: one JSON line per (variant, k, form) with p50/p90/mean over passes
// after one warm-up pass, and the summed result count as a sanity check.
use std::collections::{BTreeMap, HashSet};
use std::time::Instant;

use cozo::{DataValue, DbInstance, ScriptMutability};

const STOPWORDS: &[&str] = &[
    "a", "an", "and", "are", "as", "at", "be", "by", "for", "from", "has", "have", "in", "is",
    "it", "its", "of", "on", "or", "that", "the", "this", "to", "was", "were", "will", "with",
    "what", "which", "who", "whom", "whose", "when", "where", "why", "how", "did", "do", "does",
    "i", "we", "you", "they", "he", "she", "our", "their", "his", "her", "them", "us", "me", "my",
    "your", "than", "then", "there", "these", "those", "into", "about", "after", "before", "over",
    "under", "all", "any", "each", "both", "few", "more", "most", "other", "some", "such", "no",
    "nor", "not", "only", "own", "same", "so", "too", "very", "can", "just", "should", "now",
    "been", "being", "had", "having", "would", "could",
];

const EXCLUDED: &[&str] = &[
    "Chunk",
    "Document",
    "Article",
    "PolicyDecision",
    "Session",
    "Execution",
    "Task",
    "Plan",
    "PlanStep",
];

fn or_query(raw: &str, nostop: bool) -> String {
    let cleaned: String = raw
        .chars()
        .map(|c| {
            if c.is_alphabetic() || c.is_ascii_digit() {
                c
            } else {
                ' '
            }
        })
        .collect();
    let mut seen = HashSet::new();
    cleaned
        .split_whitespace()
        .map(str::to_lowercase)
        .filter(|t| !(nostop && STOPWORDS.contains(&t.as_str())))
        .filter(|t| seen.insert(t.clone()))
        .collect::<Vec<_>>()
        .join(" OR ")
}

const RULES: [(&str, &str); 3] = [
    (
        "label",
        "~node:label_fts{ uid, label | query: $q, k: $k, bind_score: score }",
    ),
    (
        "summary",
        "~node:summary_fts{ uid, summary | query: $q, k: $k, bind_score: score }",
    ),
    (
        "text",
        "~node_search:search_text_fts{ uid, search_text | query: $q, k: $k, bind_score: score }",
    ),
];

fn script(variant: &str) -> String {
    let excl: String = (0..EXCLUDED.len())
        .map(|i| format!(", node_type != $x{i}"))
        .collect();
    if let Some(index) = variant.strip_prefix("live-") {
        // How many of one index's top-k hits pass production's filters:
        // the over-fetch a filtered top-k must cover. No limit.
        let (_, atom) = RULES.iter().find(|(n, _)| *n == index).unwrap();
        return format!(
            "?[uid] := {atom}, score >= 0.0, *node{{uid, node_type, tombstone_at}}, tombstone_at == 0.0{excl}"
        );
    }
    if let Some((_, atom)) = RULES.iter().find(|(n, _)| *n == variant) {
        return format!("?[uid, score] := {atom}, score >= 0.0 :order -score, uid :limit 10");
    }
    let mut s = String::new();
    for (name, atom) in RULES {
        s.push_str(&format!("{name}_m[uid, score] := {atom}, score >= 0.0\n"));
        s.push_str(&format!(
            "combined[uid, max(score)] := {name}_m[uid, score]\n"
        ));
    }
    match variant {
        "scan" => s.push_str("?[uid, score] := combined[uid, score]\n"),
        "keys" => s.push_str(&format!(
            "?[uid, score] := combined[uid, score], *node{{uid, node_type, tombstone_at}}, tombstone_at == 0.0{excl}\n"
        )),
        "prod" => s.push_str(&format!(
            "?[uid, node_type, layer, label, summary, created_at, updated_at, version, confidence, salience, privacy_level, embedding_ref, tombstone_at, tombstone_reason, tombstone_by, props, score] := combined[uid, score], *node{{uid, node_type, layer, label, summary, created_at, updated_at, version, confidence, salience, privacy_level, embedding_ref, tombstone_at, tombstone_reason, tombstone_by, props}}, tombstone_at == 0.0{excl}\n"
        )),
        _ => panic!("unknown variant {variant}"),
    }
    s.push_str(":order -score, uid\n:limit 10");
    s
}

fn pct(xs: &mut [f64], p: f64) -> f64 {
    xs.sort_by(f64::total_cmp);
    let k = (xs.len() - 1) as f64 * p;
    let (lo, hi) = (k.floor() as usize, k.ceil() as usize);
    xs[lo] + (xs[hi] - xs[lo]) * (k - lo as f64)
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let (dir, qpath) = (&args[1], &args[2]);
    let passes: usize = args.get(3).and_then(|v| v.parse().ok()).unwrap_or(5);
    let db = DbInstance::new("rocksdb", dir, "").expect("open");

    let mut forms: Vec<(&str, Vec<String>)> = Vec::new();
    let rows: Vec<serde_json::Value> = std::fs::read_to_string(qpath)
        .unwrap()
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    for (form, field, nostop) in [
        ("keyword", "query", false),
        ("sentence", "intent", false),
        ("keyword-nostop", "query", true),
        ("sentence-nostop", "intent", true),
    ] {
        let qs = rows
            .iter()
            .map(|r| or_query(r[field].as_str().unwrap(), nostop))
            .filter(|q| !q.is_empty())
            .collect();
        forms.push((form, qs));
    }

    let plan: Vec<(&str, i64)> = vec![
        ("prod", 1000),
        ("keys", 1000),
        ("scan", 1000),
        ("label", 1000),
        ("summary", 1000),
        ("text", 1000),
        ("live-label", 1000),
        ("live-summary", 1000),
        ("live-text", 1000),
        ("prod", 100),
        ("scan", 100),
        ("prod", 10),
        ("scan", 10),
    ];
    for (variant, k) in plan {
        let s = script(variant);
        for (form, qs) in &forms {
            let mut times = Vec::new();
            let mut rows_out = 0usize;
            for pass in 0..=passes {
                for q in qs {
                    let mut params = BTreeMap::new();
                    params.insert("q".to_string(), DataValue::from(q.as_str()));
                    params.insert("k".to_string(), DataValue::from(k));
                    for (i, t) in EXCLUDED.iter().enumerate() {
                        params.insert(format!("x{i}"), DataValue::from(*t));
                    }
                    let t0 = Instant::now();
                    let res = db
                        .run_script(&s, params, ScriptMutability::Immutable)
                        .unwrap_or_else(|e| panic!("{variant} {q}: {e:?}"));
                    let ms = t0.elapsed().as_secs_f64() * 1000.0;
                    if pass > 0 {
                        times.push(ms);
                        rows_out += res.rows.len();
                    }
                }
            }
            let mean = times.iter().sum::<f64>() / times.len() as f64;
            println!(
                "{}",
                serde_json::json!({
                    "variant": variant, "k": k, "form": form, "n": times.len(),
                    "p50": (pct(&mut times, 0.5) * 100.0).round() / 100.0,
                    "p90": (pct(&mut times, 0.9) * 100.0).round() / 100.0,
                    "mean": (mean * 100.0).round() / 100.0,
                    "rows": rows_out,
                })
            );
        }
    }
}
