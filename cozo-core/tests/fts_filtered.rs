// SPDX-License-Identifier: MPL-2.0
use cozo::{
    DataValue, DbInstance, NamedRows, ScriptMutability, FTS_FORCE_EXHAUSTIVE, FTS_LITERAL_SCANS,
    FTS_TOPK_SEARCHES,
};
use rand::rngs::StdRng;
use rand::{Rng, SeedableRng};
use std::collections::BTreeMap;

fn query(db: &DbInstance, script: &str) -> NamedRows {
    db.run_script(script, BTreeMap::new(), ScriptMutability::Mutable)
        .unwrap_or_else(|e| panic!("{script}: {e:?}"))
}
fn error(db: &DbInstance, script: &str) -> String {
    format!(
        "{:?}",
        db.run_script(script, BTreeMap::new(), ScriptMutability::Mutable)
            .unwrap_err()
    )
}
fn index(db: &DbInstance) {
    query(db, "::fts create doc:f {extractor:body, tokenizer:Simple}");
}

#[derive(Clone)]
struct Doc {
    counts: [usize; 3],
    present: bool,
    lookup: Option<i64>,
}

// The reference scores postings (including stranded ones) independently of
// the engine. Only after sorting does it visit rows and evaluate the predicate.
fn reference(
    docs: &[Doc],
    terms: &[(usize, f64)],
    bm25: bool,
    candidates: bool,
    k: usize,
    mut predicate: impl FnMut(usize, i64, f64) -> Result<bool, ()>,
) -> Result<Vec<Vec<DataValue>>, ()> {
    let n = docs.len() as f64;
    let avgdl = docs.iter().flat_map(|d| d.counts).sum::<usize>() as f64 / n;
    let mut ranked = Vec::new();
    for (id, d) in docs.iter().enumerate() {
        if candidates && id % 4 == 1 {
            continue;
        }
        let mut score = None;
        for &(t, boost) in terms {
            let tf = d.counts[t] as f64;
            if tf == 0.0 {
                continue;
            }
            let df = docs.iter().filter(|d| d.counts[t] > 0).count() as f64;
            let part = if bm25 {
                let idf = (1.0 + (n - df + 0.5) / (df + 0.5)).ln();
                let dl = d.counts.iter().sum::<usize>() as f64;
                let norm = 0.25 + 0.75 * dl / avgdl;
                idf * (tf * 2.2 / (tf + 1.2 * norm)) * boost
            } else {
                tf * boost
            };
            score = Some(match score {
                None => part,
                Some(old) if bm25 => old + part,
                Some(old) => f64::max(old, part),
            });
        }
        if let Some(score) = score {
            ranked.push((id, score));
        }
    }
    ranked.sort_by(|(a, x), (b, y)| y.total_cmp(x).then(a.cmp(b)));
    let mut rows = Vec::new();
    for (id, score) in ranked {
        let d = &docs[id];
        if !d.present {
            continue;
        }
        if let Some(tag) = d.lookup {
            if predicate(id, tag, score)? {
                rows.push(vec![DataValue::from(id as i64), DataValue::from(score)]);
                if rows.len() == k {
                    break;
                }
            }
        }
    }
    Ok(rows)
}

#[test]
fn ranked_lookup_matches_independent_reference() {
    for seed in [42, 1003] {
        let db = DbInstance::new("mem", "", "").unwrap();
        query(&db, ":create doc {id:Int => body:String}");
        query(&db, ":create gate {id:Int => tag:Int}");
        index(&db);
        let mut rng = StdRng::seed_from_u64(seed);
        let mut docs = Vec::new();
        for id in 0..96 {
            let counts = [1, rng.gen_range(0..4), rng.gen_range(0..4)];
            let body = ["a", "b", "c"]
                .iter()
                .zip(counts)
                .flat_map(|(&word, n)| std::iter::repeat_n(word, n))
                .collect::<Vec<_>>()
                .join(" ");
            query(
                &db,
                &format!("?[id,body] <- [[{id},'{body}']] :put doc {{id=>body}}"),
            );
            let lookup = (id % 7 != 0).then(|| rng.gen_range(0..9));
            if let Some(tag) = lookup {
                query(
                    &db,
                    &format!("?[id,tag] <- [[{id},{tag}]] :put gate {{id=>tag}}"),
                );
            }
            let present = id % 11 != 0;
            if !present {
                db.import_relations_str_with_err(
                    &serde_json::json!({"-doc":{"headers":["id"],"rows":[[id]]}}).to_string(),
                )
                .unwrap();
            }
            docs.push(Doc {
                counts,
                present,
                lookup,
            });
        }
        for (q, terms) in [
            ("a", vec![(0, 1.0)]),
            ("b^2 OR c OR b^0.5", vec![(1, 2.0), (2, 1.0), (1, 0.5)]),
        ] {
            for bm25 in [true, false] {
                for (condition, cut, k) in [
                    ("tag >= 0", 0, 3),
                    ("tag >= 7", 7, 8),
                    ("id > 80", -1, 7),
                    ("tag > 9", 10, 5),
                    ("tag >= 4", 4, 100),
                ] {
                    for candidates in [true, false] {
                        let options = if candidates {
                            format!(
                                ", candidates: {:?}",
                                (0..96).filter(|i| i % 4 != 1).collect::<Vec<_>>()
                            )
                        } else {
                            String::new()
                        };
                        let script = format!("?[id,s] := ~doc:f{{id | query:'{q}', k:{k}, score_kind:'{}', bind_score:s, lookup:'gate',lookup_bind:['tag'],filter:({condition}) && s >= 0 {options}}} :order -s,id", if bm25 {"bm25"} else {"tf"});
                        let expected =
                            reference(&docs, &terms, bm25, candidates, k, |id, tag, _| {
                                Ok(if cut == -1 { id > 80 } else { tag >= cut })
                            })
                            .unwrap();
                        for exhaustive in [false, true] {
                            FTS_FORCE_EXHAUSTIVE.with(|x| x.set(exhaustive));
                            let scans = FTS_LITERAL_SCANS.with(|x| x.get());
                            let actual = query(&db, &script).rows;
                            assert_eq!(
                                actual, expected,
                                "seed={seed}, exhaustive={exhaustive}, {script}"
                            );
                            assert_eq!(
                                FTS_LITERAL_SCANS.with(|x| x.get()) - scans,
                                terms.len() as u64
                            );
                        }
                    }
                }
            }
        }
        FTS_FORCE_EXHAUSTIVE.with(|x| x.set(false));
    }
}

#[test]
fn current_rows_and_filter_local_bindings_on_every_path() {
    for base_tt in ["", ",tt:TxTime"] {
        for lookup_tt in ["", ",tt:TxTime"] {
            let db = DbInstance::new("mem", "", "").unwrap();
            query(
                &db,
                &format!(":create doc {{id:Int{base_tt} => body:String}}"),
            );
            query(
                &db,
                &format!(":create gate {{gid:Int{lookup_tt} => tag:Int}}"),
            );
            index(&db);
            query(&db, "?[id,body] <- [[0,'old'],[1,'green tea'],[2,'green tea'],[3,'green tea']] :put doc {id=>body}");
            query(&db, "?[id,body] <- [[0,'green tea']] :put doc {id=>body}");
            query(&db, "?[id] <- [[1]] :rm doc {id}");
            query(
                &db,
                "?[gid,tag] <- [[0,0],[1,1],[2,1],[3,0]] :put gate {gid=>tag}",
            );
            query(&db, "?[gid,tag] <- [[0,1]] :put gate {gid=>tag}");
            query(&db, "?[gid] <- [[2]] :rm gate {gid}");
            for (q, extra) in [
                ("green", ""),
                ("gree*", ""),
                ("\"green tea\"", ""),
                ("green", ",bind_spans:sp"),
            ] {
                let rows = query(&db,&format!("?[id,tag] := tag=123, ~doc:f{{id | query:'{q}',k:5,lookup:concat('ga','te'),lookup_bind:['tag','gid'],filter:tag == 1 && gid == id{extra}}}"));
                assert_eq!(
                    rows.rows,
                    vec![vec![DataValue::from(0), DataValue::from(123)]]
                );
            }
        }
    }
}

#[test]
fn predicate_errors_stop_at_the_same_boundary_as_reference() {
    let db = DbInstance::new("mem", "", "").unwrap();
    query(&db, ":create doc {id:Int => body:String}");
    query(&db, ":create gate {id:Int => tag:Int}");
    index(&db);
    let docs: Vec<_> = (0..60)
        .map(|id| {
            query(
                &db,
                &format!("?[id,body] <- [[{id},'a']] :put doc {{id=>body}}"),
            );
            query(
                &db,
                &format!("?[id,tag] <- [[{id},{id}]] :put gate {{id=>tag}}"),
            );
            Doc {
                counts: [1, 0, 0],
                present: id != 2,
                lookup: Some(id),
            }
        })
        .collect();
    db.import_relations_str_with_err(r#"{"-doc":{"headers":["id"],"rows":[[2]]}}"#)
        .unwrap();
    for bad in [2, 35, 39, 40, 41] {
        let expected = reference(&docs, &[(0, 1.0)], false, false, 2, |_, tag, _| {
            if tag == bad {
                Err(())
            } else {
                Ok(tag >= 39)
            }
        });
        let script=format!("?[id,s] := ~doc:f{{id|query:'a', k:2,score_kind:'tf',bind_score:s,lookup:'gate',lookup_bind:['tag'],filter:assert(tag != {bad}) && tag >= 39}} :order -s,id");
        for exhaustive in [false, true] {
            FTS_FORCE_EXHAUSTIVE.with(|x| x.set(exhaustive));
            match &expected {
                Ok(rows) => assert_eq!(&query(&db, &script).rows, rows),
                Err(()) => assert!(error(&db, &script).to_lowercase().contains("assert")),
            }
        }
    }
    FTS_FORCE_EXHAUSTIVE.with(|x| x.set(false));
}

#[test]
fn lookup_validation() {
    let db = DbInstance::new("mem", "", "").unwrap();
    for ddl in [
        ":create doc {id:Int => body:String}",
        ":create gate {id:Int => tag:Int, s:Int, sp:Int}",
        ":create tt {id:Int, tt:TxTime => tag:Int}",
        ":create nullable {id:Int? => tag:Int}",
        ":create validity {vt:Validity, id:Int => tag:Int}",
        ":create hidden {id:Int => tag:Int}",
        "::access_level hidden hidden",
    ] {
        query(&db, ddl);
    }
    index(&db);
    for (opts, expected) in [
        ("lookup:'gate',filter:true", "together"),
        ("lookup_bind:['tag'],filter:true", "together"),
        ("lookup:'gate',lookup_bind:['tag']", "together"),
        ("lookup:'gate',lookup_bind:[],filter:true", "non-empty"),
        (
            "lookup:'gate',lookup_bind:['tag','tag'],filter:true",
            "duplicate",
        ),
        (
            "lookup:'gate',lookup_bind:['missing'],filter:true",
            "unknown FTS lookup column",
        ),
        ("lookup:'gate',lookup_bind:['id'],filter:true", "duplicate"),
        (
            "lookup:'gate',lookup_bind:['s'],bind_score:s,filter:true",
            "duplicate",
        ),
        (
            "lookup:'gate',lookup_bind:['sp'],bind_spans:sp,filter:true",
            "duplicate",
        ),
        (
            "lookup:'doc:f',lookup_bind:['tag'],filter:true",
            "stored base relation",
        ),
        (
            "lookup:'_temp',lookup_bind:['tag'],filter:true",
            "stored base relation",
        ),
        (
            "lookup:'nullable',lookup_bind:['tag'],filter:true",
            "logical key",
        ),
        (
            "lookup:'validity',lookup_bind:['tag'],filter:true",
            "Validity",
        ),
        ("lookup:'hidden',lookup_bind:['tag'],filter:true", "access"),
    ] {
        let script = format!("?[id] := ~doc:f{{id, body:id | query:'a', k:1,{opts}}}");
        let msg = error(&db, &script);
        assert!(msg.contains(expected), "{script}: {msg}");
    }
    let script="?[id] := ~doc:f{id | query:'a',k:1,lookup:concat('t','t'),lookup_bind:['tag'],filter:true} :as_of 1";
    assert!(error(&db, script).contains("search::as_of_unsupported"));
}

#[test]
fn vector_key_tie_and_large_k() {
    let db = DbInstance::new("mem", "", "").unwrap();
    query(&db, ":create doc {v:<F32;1> => body:String}");
    index(&db);
    query(
        &db,
        "?[v,body] <- [[[1],'a'],[[-1],'a']] :put doc {v=>body}",
    );
    let before = FTS_TOPK_SEARCHES.with(|c| c.get());
    assert_eq!(
        query(&db, "?[v] := ~doc:f{v|query:'a',k:1,filter:true}").rows,
        query(&db, "?[v] <- [[vec([-1])]]").rows
    );
    assert_eq!(FTS_TOPK_SEARCHES.with(|c| c.get()), before);
    query(&db, ":create tiny {id:Int=>body:String}");
    query(&db, "::fts create tiny:f {extractor:body,tokenizer:Simple}");
    query(&db, "?[id,body] <- [[3,'a'],[9,'a']] :put tiny {id=>body}");
    for k in ["4294967296", "9223372036854775807"] {
        assert_eq!(
            query(
                &db,
                &format!("?[id] := ~tiny:f{{id|query:'a',k:{k},filter:true}} :order id")
            )
            .rows,
            vec![vec![DataValue::from(3)], vec![DataValue::from(9)]]
        );
    }
}

#[test]
fn memory_limit_applies_to_prefix_and_widening() {
    let db = DbInstance::new("mem", "", "").unwrap();
    query(&db, ":create doc {id:Int=>body:String}");
    index(&db);
    query(
        &db,
        "?[id,body] := id in int_range(0,2000), body='a' :put doc {id=>body}",
    );
    for (k, widened) in [(2000, 0), (1, 1)] {
        let before = cozo::FTS_WIDENINGS.with(|c| c.get());
        assert!(error(
            &db,
            &format!("?[id] := ~doc:f{{id|query:'a',k:{k},filter:false}} :mem_limit 6000")
        )
        .contains("eval::mem_budget_exceeded"));
        assert_eq!(cozo::FTS_WIDENINGS.with(|c| c.get()) - before, widened);
    }
}

#[cfg(feature = "test-hooks")]
#[test]
fn cancel_and_deadline_reach_each_ranked_stage() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("db");
    {
        let db = DbInstance::new("sqlite", &path, "").unwrap();
        query(&db, ":create doc {id:Int=>body:String}");
        index(&db);
        query(
            &db,
            "?[id,body] := id in int_range(0,5000), body='a' :put doc {id=>body}",
        );
    }
    for phase in [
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
    ] {
        for timeout in [false, true] {
            let db = DbInstance::new("sqlite", &path, "").unwrap();
            let kind = if phase == "cold statistics" {
                "bm25"
            } else {
                "tf"
            };
            FTS_FORCE_EXHAUSTIVE.with(|f| f.set(phase.starts_with("exhaustive")));
            let (msg, probe) = cozo::measurement::probe_fts_interruption(phase, timeout, || {
                error(&db,&format!("?[id] := ~doc:f{{id|query:'a',k:32,score_kind:'{kind}',filter:false}} :timeout 2"))
            });
            assert!(
                probe.armed_ns.is_some() && probe.detected_in.is_some(),
                "{phase} {probe:?}: {msg}"
            );
            assert!(
                msg.contains(if timeout {
                    "eval::timeout"
                } else {
                    "eval::killed"
                }),
                "{phase}: {msg}"
            );
        }
    }
    FTS_FORCE_EXHAUSTIVE.with(|f| f.set(false));
}

#[test]
fn parent_binding_and_local_predicate_share_a_name() {
    let db = DbInstance::new("mem", "", "").unwrap();
    query(&db, ":create doc {id:Int => body:String}");
    query(&db, ":create gate {id:Int => tag:Int}");
    index(&db);
    query(&db, "?[id,body] <- [[1,'a'],[2,'a']] :put doc {id=>body}");
    query(&db, "?[id,tag] <- [[1,1],[2,1]] :put gate {id=>tag}");
    let rows = query(&db, "?[id,s] := id=1,s=1.0, ~doc:f{id | query:'a',k:5,score_kind:'tf',bind_score:s,lookup:'gate',lookup_bind:['tag'],filter:id == tag && s > 0} :reorder written");
    assert_eq!(
        rows.rows,
        vec![vec![DataValue::from(1), DataValue::from(1.0)]]
    );
}

#[cfg(feature = "test-hooks")]
#[test]
fn interrupt_inside_the_final_read() {
    let db = DbInstance::new("mem", "", "").unwrap();
    query(&db, ":create doc {id:Int => body:String}");
    index(&db);
    query(&db, "?[id,body] <- [[1,'a']] :put doc {id=>body}");
    let (msg, probe) = cozo::measurement::probe_fts_interruption("read", false, || {
        error(&db, "?[id] := ~doc:f{id | query:'a', k:1}")
    });
    assert!(msg.contains("eval::killed"));
    assert_eq!(probe.detected_in, Some("read complete"));
}

#[cfg(feature = "test-hooks")]
#[test]
fn historical_query_resolves_its_plain_lookup_once() {
    let db = DbInstance::new("mem", "", "").unwrap();
    query(&db, ":create clock {id:Int, tt:TxTime => value:Int}");
    query(&db, ":create doc {id:Int => body:String}");
    query(&db, ":create gate {id:Int => tag:Int}");
    query(&db, "?[id,value] <- [[1,9]] :put clock {id=>value}");
    query(&db, "?[id,body] <- [[1,'a']] :put doc {id=>body}");
    query(&db, "?[id,tag] <- [[1,1]] :put gate {id=>tag}");
    index(&db);
    let (hits, trace) = cozo::measurement::capture(1, true, || {
        query(&db,
        "?[id] := *clock{id}, ~doc:f{id | query:'a',k:1,lookup:concat('ga','te'),lookup_bind:['tag'],filter:tag == 1} :as_of 9223372036854775807")
    });
    assert_eq!(hits.rows, vec![vec![DataValue::from(1)]]);
    assert_eq!(trace.counters["fts.lookup_resolution"], 1);
}

#[test]
fn missing_lookup_and_dangling_postings_have_distinct_diagnostics() {
    let db = DbInstance::new("mem", "", "").unwrap();
    query(&db, ":create doc {id:Int => body:String}");
    query(&db, ":create gate {id:Int => tag:Int}");
    index(&db);
    query(
        &db,
        "?[id,body] <- [[0,'a'],[1,'a'],[2,'a']] :put doc {id=>body}",
    );
    query(&db, "?[id,tag] <- [[2,1]] :put gate {id=>tag}");
    db.import_relations_str_with_err(r#"{"-doc":{"headers":["id"],"rows":[[0]]}}"#)
        .unwrap();
    let before = cozo::fts_missing_lookup_rows();
    let dangling = cozo::fts_dangling_postings_skipped();
    query(&db, "::warnings clear");
    let hits = query(
        &db,
        "?[id] := ~doc:f{id|query:'a',k:2,lookup:'gate',lookup_bind:['tag'],filter:true}",
    );
    assert_eq!(hits.rows, vec![vec![DataValue::from(2)]]);
    assert!(cozo::fts_missing_lookup_rows() > before);
    assert!(cozo::fts_dangling_postings_skipped() > dangling);
    let warnings = query(&db, "::warnings").rows;
    for (code, target) in [
        ("fts.missing_lookup_row", "gate"),
        ("fts.dangling_posting", "doc"),
    ] {
        assert!(
            warnings
                .iter()
                .any(|r| r[1].get_str() == Some(code) && r[2].get_str().unwrap().contains(target)),
            "{warnings:?}"
        );
    }
}
