// SPDX-License-Identifier: MPL-2.0
//
// Measurements for the filtered ranked retrieval specification (v4), on a copy
// of a real MindGraph graph. Needs the prototype in `fts_search` (a filtered
// atom ranks 2k + 16 hits without reading rows, then reads best first with the
// filter); FTS_PROTO_FILTERED_TOPK=0 runs filtered atoms on the exhaustive path.
//
//   cargo run --release -p mnestic --features storage-rocksdb --example fts_filtered \
//       -- <db dir> <queries_vec.jsonl> <out.jsonl> [passes=5]
//
// queries_vec.jsonl: one `{"id", "form", "text", "vec"}` row per line.
//
// Parts, one JSON line each in <out.jsonl>:
//   census      live nodes by type
//   chunk_rank  per query, where chunks sit in the content index's ranking
//               (unfiltered top 10,000 hits): rank of the 1st, 5th, 25th and
//               100th chunk, chunks within the top 100, 300, 1,000 and 10,000
//   text        `/retrieve text` shapes, top 10:
//                 today   3 atoms at k = 1000, combine, join `*node`, filter
//                 v4      label and summary atoms filtered in the atom at k = 10;
//                         content atom at k = 36 joined to `*node` and filtered
//                         (stands in for the keyed lookup); combine; join
//                 floor   3 atoms at k = 10, no filter, combine, join
//   chunk       the source-text search of `/retrieve/context` (content atom
//               only, Chunk nodes only, vector leg k = 15, fusion, top 5) with
//               the full-text depth at 1,000, 3,000 and 10,000, and its
//               full-text leg alone ("chunk-fts")
// Timing lines carry p50/p90/mean in ms over passes after a warm-up pass; each
// variant is timed in whole passes over the query set, order rotated by pass.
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

fn excl_rule() -> String {
    (0..EXCLUDED.len())
        .map(|i| format!(", node_type != $x{i}"))
        .collect()
}

fn excl_expr() -> String {
    (0..EXCLUDED.len())
        .map(|i| format!(" && node_type != $x{i}"))
        .collect()
}

fn text_script(variant: &str) -> String {
    let excl = excl_rule();
    let tail = format!(
        "?[{NODE_COLS}, score] := combined[uid, score], *node{{{NODE_COLS}}}, tombstone_at == 0.0{excl}\n:order -score, uid\n:limit 10"
    );
    let combine = "combined[uid, max(score)] := label_m[uid, score]\n\
                   combined[uid, max(score)] := summary_m[uid, score]\n\
                   combined[uid, max(score)] := text_m[uid, score]\n";
    match variant {
        "today" | "floor" => format!(
            "label_m[uid, score] := ~node:label_fts{{ uid, label | query: $q, k: $k, bind_score: score }}, score >= 0.0\n\
             summary_m[uid, score] := ~node:summary_fts{{ uid, summary | query: $q, k: $k, bind_score: score }}, score >= 0.0\n\
             text_m[uid, score] := ~node_search:search_text_fts{{ uid, search_text | query: $q, k: $k, bind_score: score }}, score >= 0.0\n\
             {combine}{tail}"
        ),
        "v4" => {
            let f = format!("tombstone_at == 0.0{}", excl_expr());
            format!(
                "label_m[uid, score] := ~node:label_fts{{ uid, label, node_type, tombstone_at | query: $q, k: $k, bind_score: score, filter: {f} }}, score >= 0.0\n\
                 summary_m[uid, score] := ~node:summary_fts{{ uid, summary, node_type, tombstone_at | query: $q, k: $k, bind_score: score, filter: {f} }}, score >= 0.0\n\
                 text_m[uid, score] := ~node_search:search_text_fts{{ uid, search_text | query: $q, k: $k2, bind_score: score }}, score >= 0.0, *node{{uid, node_type, tombstone_at}}, tombstone_at == 0.0{excl}\n\
                 {combine}{tail}"
            )
        }
        _ => panic!("unknown variant {variant}"),
    }
}

fn chunk_script(vec_str: &str, legs: &str) -> String {
    let fts = "rrf_in[lid, uid, score] := fts_eligible[uid, score], lid = 'fts'";
    let vec = "rrf_in[lid, uid, score] := vec_eligible[uid, score], lid = 'vec'";
    let (vec_rule, rrf_in) = if legs == "fts" {
        (String::new(), fts.to_string())
    } else {
        (
            format!(
                "vec_eligible[uid, sim] :=
                    ~node_embedding:semantic_idx{{ uid |
                        query: vec([{vec_str}]), k: 15, ef: 15, bind_distance: dist }},
                    *node{{uid, node_type, layer, tombstone_at}},
                    tombstone_at == 0.0, is_in(node_type, [$chunk]),
                    sim = round((1.0 - dist) * 100000.0) / 100000.0"
            ),
            format!("{fts}\n{vec}"),
        )
    };
    format!(
        r#"
        content_matches[uid, score] := ~node_search:search_text_fts{{ uid, search_text | query: $q, k: $k, bind_score: score }}, score >= 0.0
        fts_combined[uid, max(score)] := content_matches[uid, score]
        fts_eligible[uid, score] :=
            fts_combined[uid, score],
            *node{{uid, node_type, layer, tombstone_at}},
            tombstone_at == 0.0, is_in(node_type, [$chunk])
        {vec_rule}
        {rrf_in}
        fused[uid, fscore] <~ ReciprocalRankFusion(rrf_in[lid, uid, score], k: 60)
        ?[uid, fscore] := fused[uid, fscore]
        :order -fscore, uid
        :limit 5
        "#
    )
}

/// The chunk search with the full-text leg restricted to a candidate set (the
/// live chunks, read from `node:type_tombstone_idx`), so the content atom ranks
/// chunks only and `k` counts chunks.
fn chunk_cand_script(vec_str: &str) -> String {
    format!(
        r#"
        content_matches[uid, score] := ~node_search:search_text_fts{{ uid, search_text | query: $q, k: $k, bind_score: score, candidates: $cand }}, score >= 0.0
        fts_eligible[uid, max(score)] := content_matches[uid, score]
        vec_eligible[uid, sim] :=
            ~node_embedding:semantic_idx{{ uid |
                query: vec([{vec_str}]), k: 15, ef: 15, bind_distance: dist }},
            *node{{uid, node_type, layer, tombstone_at}},
            tombstone_at == 0.0, is_in(node_type, [$chunk]),
            sim = round((1.0 - dist) * 100000.0) / 100000.0
        rrf_in[lid, uid, score] := fts_eligible[uid, score], lid = 'fts'
        rrf_in[lid, uid, score] := vec_eligible[uid, score], lid = 'vec'
        fused[uid, fscore] <~ ReciprocalRankFusion(rrf_in[lid, uid, score], k: 60)
        ?[uid, fscore] := fused[uid, fscore]
        :order -fscore, uid
        :limit 5
        "#
    )
}

/// The node type the candidate-set part restricts to (FTS_CAND_TYPE, default
/// `Chunk`); other types calibrate the cost against the size of the set.
fn cand_type() -> String {
    std::env::var("FTS_CAND_TYPE").unwrap_or_else(|_| "Chunk".to_string())
}

fn live_chunk_uids(db: &DbInstance) -> DataValue {
    let mut p = BTreeMap::new();
    p.insert("nt".to_string(), DataValue::from(cand_type().as_str()));
    let res = db
        .run_script(
            "?[uid] := nt = $nt, ts = 0.0, *node:type_tombstone_idx{node_type: nt, tombstone_at: ts, uid}",
            p,
            ScriptMutability::Immutable,
        )
        .expect("live chunk uids");
    DataValue::List(res.rows.into_iter().map(|mut r| r.swap_remove(0)).collect())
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

fn base_params(item: &Item) -> BTreeMap<String, DataValue> {
    let mut p = BTreeMap::new();
    p.insert("q".to_string(), DataValue::from(item.q.as_str()));
    for (i, t) in EXCLUDED.iter().enumerate() {
        p.insert(format!("x{i}"), DataValue::from(*t));
    }
    p.insert("chunk".to_string(), DataValue::from(cand_type().as_str()));
    p
}

fn timing_lines(
    out: &mut std::fs::File,
    part: &str,
    times: &mut BTreeMap<(String, String), Vec<f64>>,
) {
    for ((variant, form), xs) in times.iter_mut() {
        let mean = xs.iter().sum::<f64>() / xs.len() as f64;
        let line = serde_json::json!({
            "kind": "timing", "part": part, "variant": variant, "form": form, "n": xs.len(),
            "p50": (pct(xs, 0.5) * 100.0).round() / 100.0,
            "p90": (pct(xs, 0.9) * 100.0).round() / 100.0,
            "mean": (mean * 100.0).round() / 100.0,
        });
        writeln!(out, "{line}").unwrap();
        println!("{line}");
    }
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

    // ---- census ----
    let res = db
        .run_script(
            "?[node_type, count(uid)] := *node{uid, node_type, tombstone_at}, tombstone_at == 0.0",
            BTreeMap::new(),
            ScriptMutability::Immutable,
        )
        .expect("census");
    let census: BTreeMap<String, i64> = res
        .rows
        .iter()
        .map(|r| {
            (
                r[0].get_str().unwrap_or_default().to_string(),
                r[1].get_int().unwrap_or_default(),
            )
        })
        .collect();
    let line = serde_json::json!({"kind": "census", "live_by_type": census});
    writeln!(out, "{line}").unwrap();
    println!("{line}");

    // ---- where chunks sit in the content index's ranking ----
    // FTS_PARTS=text runs the text part only.
    let parts = std::env::var("FTS_PARTS").unwrap_or_default();
    let text_only = parts == "text";
    let cand_only = parts == "cand";
    for item in items.iter().filter(|_| !text_only && !cand_only) {
        let mut p = base_params(item);
        p.insert("k".to_string(), DataValue::from(10_000));
        let res = db
            .run_script(
                "?[uid, score, node_type] := ~node_search:search_text_fts{ uid | query: $q, k: $k, bind_score: score }, *node{uid, node_type, tombstone_at}, tombstone_at == 0.0",
                p,
                ScriptMutability::Immutable,
            )
            .unwrap_or_else(|e| panic!("chunk_rank {}: {e:?}", item.id));
        let mut rows: Vec<(f64, String, bool)> = res
            .rows
            .iter()
            .map(|r| {
                (
                    r[1].get_float().unwrap_or_default(),
                    r[0].get_str().unwrap_or_default().to_string(),
                    r[2].get_str().unwrap_or_default() == "Chunk",
                )
            })
            .collect();
        rows.sort_by(|a, b| b.0.total_cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
        let chunk_ranks: Vec<usize> = rows
            .iter()
            .enumerate()
            .filter(|(_, r)| r.2)
            .map(|(i, _)| i + 1)
            .collect();
        let nth = |n: usize| chunk_ranks.get(n - 1).copied();
        let within = |d: usize| chunk_ranks.iter().filter(|r| **r <= d).count();
        let line = serde_json::json!({
            "kind": "chunk_rank", "id": item.id, "form": item.form, "live_hits": rows.len(),
            "chunks": chunk_ranks.len(),
            "rank_of_1st": nth(1), "rank_of_5th": nth(5), "rank_of_25th": nth(25),
            "rank_of_100th": nth(100),
            "in_100": within(100), "in_300": within(300), "in_1000": within(1000),
            "in_10000": within(10_000),
        });
        writeln!(out, "{line}").unwrap();
    }

    // ---- /retrieve text shapes ----
    let text_variants: [(&str, i64); 3] = [("today", 1000), ("v4", 10), ("floor", 10)];
    let mut times: BTreeMap<(String, String), Vec<f64>> = BTreeMap::new();
    for pass in (0..=passes).filter(|_| !cand_only) {
        for v in 0..text_variants.len() {
            let (variant, k) = text_variants[(v + pass) % text_variants.len()];
            let script = text_script(variant);
            for item in &items {
                let mut p = base_params(item);
                p.insert("k".to_string(), DataValue::from(k));
                // FTS_K2 overrides the content atom's stand-in depth (default 2k + 16).
                let k2 = std::env::var("FTS_K2")
                    .ok()
                    .and_then(|v| v.parse::<i64>().ok())
                    .unwrap_or(2 * k + 16);
                p.insert("k2".to_string(), DataValue::from(k2));
                let t0 = Instant::now();
                let res = db
                    .run_script(&script, p, ScriptMutability::Immutable)
                    .unwrap_or_else(|e| panic!("text {variant} {}: {e:?}", item.id));
                let ms = t0.elapsed().as_secs_f64() * 1000.0;
                if pass == 0 {
                    continue;
                }
                times
                    .entry((variant.to_string(), item.form.clone()))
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
                        .map(|r| r[16].get_float().unwrap_or_default())
                        .collect();
                    writeln!(
                        out,
                        "{}",
                        serde_json::json!({
                            "kind": "text", "variant": variant, "id": item.id,
                            "form": item.form, "uids": uids, "scores": scores,
                        })
                    )
                    .unwrap();
                }
            }
        }
    }
    timing_lines(&mut out, "text", &mut times);
    if text_only {
        return;
    }
    let chunk_passes = if cand_only { 0 } else { passes + 1 };

    // ---- source-text (chunk) search ----
    let chunk_variants: [(&str, &str, i64); 6] = [
        ("chunk", "both", 1000),
        ("chunk", "both", 3000),
        ("chunk", "both", 10_000),
        ("chunk-fts", "fts", 1000),
        ("chunk-fts", "fts", 3000),
        ("chunk-fts", "fts", 10_000),
    ];
    let mut times: BTreeMap<(String, String), Vec<f64>> = BTreeMap::new();
    for pass in 0..chunk_passes {
        for v in 0..chunk_variants.len() {
            let (variant, legs, depth) = chunk_variants[(v + pass) % chunk_variants.len()];
            for item in &items {
                let script = chunk_script(&item.vec_str, legs);
                let mut p = base_params(item);
                p.insert("k".to_string(), DataValue::from(depth));
                let t0 = Instant::now();
                let res = db
                    .run_script(&script, p, ScriptMutability::Immutable)
                    .unwrap_or_else(|e| panic!("{variant} {depth} {}: {e:?}", item.id));
                let uids: Vec<String> = res
                    .rows
                    .iter()
                    .map(|r| r[0].get_str().unwrap_or_default().to_string())
                    .collect();
                assert_eq!(fetch_rows(&db, &uids), uids.len());
                let ms = t0.elapsed().as_secs_f64() * 1000.0;
                if pass == 0 {
                    continue;
                }
                times
                    .entry((format!("{variant}-{depth:05}"), item.form.clone()))
                    .or_default()
                    .push(ms);
                if pass == 1 {
                    writeln!(
                        out,
                        "{}",
                        serde_json::json!({
                            "kind": "chunk", "variant": variant, "depth": depth,
                            "id": item.id, "form": item.form, "uids": uids,
                        })
                    )
                    .unwrap();
                }
            }
        }
    }
    timing_lines(&mut out, "chunk", &mut times);

    // ---- source-text search, full-text leg restricted to the live chunks ----
    // Each call reads the candidate set again (it is part of the cost).
    let cand_depths: [i64; 4] = [5, 20, 100, 1000];
    let n_cand = live_chunk_uids(&db)
        .get_slice()
        .map(<[_]>::len)
        .unwrap_or(0);
    let line = serde_json::json!({"kind": "cand_set", "live_chunks": n_cand});
    writeln!(out, "{line}").unwrap();
    println!("{line}");
    let mut times: BTreeMap<(String, String), Vec<f64>> = BTreeMap::new();
    let mut set_ms: Vec<f64> = Vec::new();
    for pass in 0..=passes {
        for v in 0..cand_depths.len() {
            let depth = cand_depths[(v + pass) % cand_depths.len()];
            for item in &items {
                let script = chunk_cand_script(&item.vec_str);
                let t0 = Instant::now();
                let cand = live_chunk_uids(&db);
                let t_set = t0.elapsed().as_secs_f64() * 1000.0;
                let mut p = base_params(item);
                p.insert("k".to_string(), DataValue::from(depth));
                p.insert("cand".to_string(), cand);
                let res = db
                    .run_script(&script, p, ScriptMutability::Immutable)
                    .unwrap_or_else(|e| panic!("chunk-cand {depth} {}: {e:?}", item.id));
                let uids: Vec<String> = res
                    .rows
                    .iter()
                    .map(|r| r[0].get_str().unwrap_or_default().to_string())
                    .collect();
                assert_eq!(fetch_rows(&db, &uids), uids.len());
                let ms = t0.elapsed().as_secs_f64() * 1000.0;
                if pass == 0 {
                    continue;
                }
                set_ms.push(t_set);
                times
                    .entry((format!("chunk-cand-{depth:05}"), item.form.clone()))
                    .or_default()
                    .push(ms);
                if pass == 1 {
                    writeln!(
                        out,
                        "{}",
                        serde_json::json!({
                            "kind": "chunk", "variant": "chunk-cand", "depth": depth,
                            "id": item.id, "form": item.form, "uids": uids,
                        })
                    )
                    .unwrap();
                }
            }
        }
    }
    timing_lines(&mut out, "chunk-cand", &mut times);
    let line = serde_json::json!({
        "kind": "timing", "part": "chunk-cand", "variant": "candidate-set read alone",
        "n": set_ms.len(), "p50": (pct(&mut set_ms, 0.5) * 100.0).round() / 100.0,
        "p90": (pct(&mut set_ms, 0.9) * 100.0).round() / 100.0,
    });
    writeln!(out, "{line}").unwrap();
    println!("{line}");
}
