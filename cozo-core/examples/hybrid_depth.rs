// SPDX-License-Identifier: MPL-2.0
//
// Hybrid fusion-depth experiment, stage 1: run MindGraph's `/retrieve hybrid`
// query (mindgraph-rs `hybrid_search_fused` at d59e6866) on a copy of a real
// graph with the full-text leg's depth (`fts_k`, 1000 in production) varied,
// and record the fused top 10 and the latency at each depth.
//
//   cargo run --release -p mnestic --features storage-rocksdb --example hybrid_depth \
//       -- <db dir> <queries_vec.jsonl> <out.jsonl> [passes=5]
//
// queries_vec.jsonl: one `{"id", "form", "text", "vec"}` row per line; `vec` is
// the query embedding (same model and dimensions as the graph's index).
//
// The script is the production one: three FTS rules at `fts_k`, max-combined;
// both legs filtered to live nodes outside the nine default excluded types
// before fusion; vector leg k = ef = 30 (limit 10, filters present), similarity
// rounded to 1e-5; `ReciprocalRankFusion` with k = 60; top 10 by fused score,
// then uid. The query string is built as the server builds it: lowercase
// letters and digits, distinct terms, English stop words dropped when the
// query has 7 or more distinct terms, joined with " OR ".
//
// Output, one JSON line each:
//   {"kind":"result","id","form","depth","uids":[..],"scores":[..]}
//   {"kind":"legs","id","form","rows":[[uid, fused, leg, leg_rank], ..]}  (depth 1000)
//   {"kind":"timing","depth","form","n","p50","p90","mean"}
// The database is opened read-write (RocksDB replays its log) but only read.
use std::collections::{BTreeMap, HashSet};
use std::io::Write;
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
const STOPWORD_MIN_TERMS: usize = 7;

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

const NODE_COLS: &str = "uid, node_type, layer, label, summary, created_at, updated_at, version, \
    confidence, salience, privacy_level, embedding_ref, tombstone_at, tombstone_reason, \
    tombstone_by, props";

const LIMIT: usize = 10;
const VEC_K: usize = 30;
const DEPTHS: [i64; 5] = [1000, 300, 100, 30, 10];

fn or_query(raw: &str) -> String {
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
    let mut terms: Vec<String> = cleaned
        .split_whitespace()
        .map(str::to_lowercase)
        .filter(|t| seen.insert(t.clone()))
        .collect();
    if terms.len() >= STOPWORD_MIN_TERMS {
        let content: Vec<String> = terms
            .iter()
            .filter(|t| !STOPWORDS.contains(&t.as_str()))
            .cloned()
            .collect();
        if !content.is_empty() {
            terms = content;
        }
    }
    terms.join(" OR ")
}

fn shared_rules(vec_str: &str) -> String {
    let filter: String = (0..EXCLUDED.len())
        .map(|i| format!(", node_type != $excl_nt_{i}"))
        .collect();
    // HYBRID_LEGS=fts|vec times one leg alone (cost attribution only; the
    // fused results are then not production's).
    let fts = "rrf_in[lid, uid, score] := fts_eligible[uid, score], lid = 'fts'";
    let vec = "rrf_in[lid, uid, score] := vec_eligible[uid, score], lid = 'vec'";
    let rrf_in = match std::env::var("HYBRID_LEGS").as_deref() {
        Ok("fts") => fts.to_string(),
        Ok("vec") => vec.to_string(),
        _ => format!("{fts}\n        {vec}"),
    };
    format!(
        r#"
        label_matches[uid, score] := ~node:label_fts{{ uid, label | query: $q, k: $fts_k, bind_score: score }}, score >= $min_score
        summary_matches[uid, score] := ~node:summary_fts{{ uid, summary | query: $q, k: $fts_k, bind_score: score }}, score >= $min_score
        content_matches[uid, score] := ~node_search:search_text_fts{{ uid, search_text | query: $q, k: $fts_k, bind_score: score }}, score >= $min_score
        fts_combined[uid, max(score)] := label_matches[uid, score]
        fts_combined[uid, max(score)] := summary_matches[uid, score]
        fts_combined[uid, max(score)] := content_matches[uid, score]

        fts_eligible[uid, score] :=
            fts_combined[uid, score],
            *node{{uid, node_type, layer, tombstone_at}},
            tombstone_at == 0.0{filter}

        vec_eligible[uid, sim] :=
            ~node_embedding:semantic_idx{{ uid |
                query: vec([{vec_str}]), k: {VEC_K}, ef: {VEC_K}, bind_distance: dist }},
            *node{{uid, node_type, layer, tombstone_at}},
            tombstone_at == 0.0{filter},
            sim = round((1.0 - dist) * 100000.0) / 100000.0

        {rrf_in}
        "#
    )
}

/// HYBRID_FINAL=late: the fused query returns ids and scores only, and a second
/// query reads the full rows of the top 10 (same results as production's one
/// query, which joins the full row of every fused node before the limit).
fn late_fetch() -> bool {
    std::env::var("HYBRID_FINAL").as_deref() == Ok("late")
}

fn fused_script(vec_str: &str) -> String {
    let rules = shared_rules(vec_str);
    if late_fetch() {
        return format!(
            r#"
        {rules}
        fused[uid, fscore] <~ ReciprocalRankFusion(rrf_in[lid, uid, score], k: 60)

        ?[uid, fscore] := fused[uid, fscore]
        :order -fscore, uid
        :limit {LIMIT}
        "#
        );
    }
    format!(
        r#"
        {rules}
        fused[uid, fscore] <~ ReciprocalRankFusion(rrf_in[lid, uid, score], k: 60)

        ?[{NODE_COLS}, fscore] :=
            fused[uid, fscore],
            *node{{{NODE_COLS}}}
        :order -fscore, uid
        :limit {LIMIT}
        "#
    )
}

fn fetch_rows(db: &DbInstance, uids: &[String]) -> usize {
    if uids.is_empty() {
        return 0;
    }
    let mut p = BTreeMap::new();
    let rows: Vec<String> = (0..uids.len()).map(|i| format!("[$u{i}]")).collect();
    for (i, u) in uids.iter().enumerate() {
        p.insert(format!("u{i}"), DataValue::from(u.as_str()));
    }
    let script = format!(
        "input[uid] <- [{}]\n?[{NODE_COLS}] := input[uid], *node{{{NODE_COLS}}}",
        rows.join(", ")
    );
    db.run_script(&script, p, ScriptMutability::Immutable)
        .expect("fetch rows")
        .rows
        .len()
}

fn legs_script(vec_str: &str) -> String {
    format!(
        r#"
        {rules}
        detail[uid, fscore, lid, leg_rank, leg_score] <~
            ReciprocalRankFusion(rrf_in[lid, uid, score], k: 60, detailed: true)

        ?[uid, fscore, lid, leg_rank] :=
            detail[uid, fscore, lid, leg_rank, leg_score],
            *node{{uid}}
        :order -fscore, uid
        :limit 60
        "#,
        rules = shared_rules(vec_str)
    )
}

fn pct(xs: &mut [f64], p: f64) -> f64 {
    xs.sort_by(f64::total_cmp);
    let k = (xs.len() - 1) as f64 * p;
    let (lo, hi) = (k.floor() as usize, k.ceil() as usize);
    xs[lo] + (xs[hi] - xs[lo]) * (k - lo as f64)
}

struct Item {
    id: String,
    form: String,
    q: String,
    vec_str: String,
}

fn params(item: &Item, depth: i64) -> BTreeMap<String, DataValue> {
    let mut p = BTreeMap::new();
    p.insert("q".to_string(), DataValue::from(item.q.as_str()));
    p.insert(
        "fts_k".to_string(),
        DataValue::from(depth.max(LIMIT as i64)),
    );
    p.insert("min_score".to_string(), DataValue::from(0.0));
    for (i, t) in EXCLUDED.iter().enumerate() {
        p.insert(format!("excl_nt_{i}"), DataValue::from(*t));
    }
    p
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let (dir, qpath, opath) = (&args[1], &args[2], &args[3]);
    let passes: usize = args.get(4).and_then(|v| v.parse().ok()).unwrap_or(5);
    let db = DbInstance::new("rocksdb", dir, "").expect("open");
    let mut out = std::fs::File::create(opath).expect("create output");

    let items: Vec<Item> = std::fs::read_to_string(qpath)
        .unwrap()
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| {
            let r: serde_json::Value = serde_json::from_str(l).unwrap();
            let vec: Vec<f32> = serde_json::from_value(r["vec"].clone()).unwrap();
            Item {
                id: r["id"].as_str().unwrap().to_string(),
                form: r["form"].as_str().unwrap().to_string(),
                q: or_query(r["text"].as_str().unwrap()),
                vec_str: vec
                    .iter()
                    .map(|v| format!("{v}"))
                    .collect::<Vec<_>>()
                    .join(", "),
            }
        })
        .filter(|i| !i.q.is_empty())
        .collect();

    // Leg ranks of the fused head at production depth (not timed).
    for item in &items {
        let res = db
            .run_script(
                &legs_script(&item.vec_str),
                params(item, 1000),
                ScriptMutability::Immutable,
            )
            .unwrap_or_else(|e| panic!("legs {}: {e:?}", item.id));
        let rows: Vec<serde_json::Value> = res
            .rows
            .iter()
            .map(|r| {
                serde_json::json!([
                    r[0].get_str().unwrap_or_default(),
                    r[1].get_float().unwrap_or_default(),
                    r[2].get_str().unwrap_or_default(),
                    r[3].get_int().unwrap_or_default()
                ])
            })
            .collect();
        writeln!(
            out,
            "{}",
            serde_json::json!({"kind": "legs", "id": item.id, "form": item.form, "rows": rows})
        )
        .unwrap();
    }

    // Each depth is timed in whole passes over the query set, so a query's rows
    // were last read a full pass ago (not by a deeper run of the same query a
    // moment earlier). The depth order rotates by pass, after a warm-up pass.
    let mut times: BTreeMap<(i64, &str), Vec<f64>> = BTreeMap::new();
    for pass in 0..=passes {
        for d in 0..DEPTHS.len() {
            let depth = DEPTHS[(d + pass) % DEPTHS.len()];
            for item in &items {
                let script = fused_script(&item.vec_str);
                let t0 = Instant::now();
                let res = db
                    .run_script(&script, params(item, depth), ScriptMutability::Immutable)
                    .unwrap_or_else(|e| panic!("depth {depth} {}: {e:?}", item.id));
                let score_col = if late_fetch() { 1 } else { 16 };
                if late_fetch() {
                    let uids: Vec<String> = res
                        .rows
                        .iter()
                        .map(|r| r[0].get_str().unwrap_or_default().to_string())
                        .collect();
                    assert_eq!(fetch_rows(&db, &uids), uids.len());
                }
                let ms = t0.elapsed().as_secs_f64() * 1000.0;
                if pass == 0 {
                    continue;
                }
                times
                    .entry((depth, item.form.as_str()))
                    .or_default()
                    .push(ms);
                if pass == 1 {
                    let uids: Vec<&str> = res
                        .rows
                        .iter()
                        .map(|r| r[0].get_str().unwrap_or_default())
                        .collect();
                    let scores: Vec<f64> = res
                        .rows
                        .iter()
                        .map(|r| r[score_col].get_float().unwrap_or_default())
                        .collect();
                    writeln!(
                        out,
                        "{}",
                        serde_json::json!({
                            "kind": "result", "id": item.id, "form": item.form,
                            "depth": depth, "uids": uids, "scores": scores,
                        })
                    )
                    .unwrap();
                }
            }
        }
    }
    for ((depth, form), xs) in times.iter_mut().rev() {
        let mean = xs.iter().sum::<f64>() / xs.len() as f64;
        let line = serde_json::json!({
            "kind": "timing", "depth": depth, "form": form, "n": xs.len(),
            "p50": (pct(xs, 0.5) * 100.0).round() / 100.0,
            "p90": (pct(xs, 0.9) * 100.0).round() / 100.0,
            "mean": (mean * 100.0).round() / 100.0,
        });
        writeln!(out, "{line}").unwrap();
        println!("{line}");
    }
}
