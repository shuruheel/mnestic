/*
 * Copyright 2026, Shan Rizvi (mnestic fork).
 * This Source Code Form is subject to the terms of the Mozilla Public License, v. 2.0.
 * If a copy of the MPL was not distributed with this file, You can obtain one at
 * https://mozilla.org/MPL/2.0/.
 */

//! Differential correctness and physical-plan contracts for local keyed access.
#![cfg(feature = "test-hooks")]

use cozo::{DbInstance, NamedRows, ScriptMutability};
use serde_json::{json, Value};
use std::collections::BTreeMap;

fn run(db: &DbInstance, script: &str) -> NamedRows {
    db.run_script(script, BTreeMap::new(), ScriptMutability::Mutable)
        .unwrap_or_else(|e| panic!("{script}\n{e:?}"))
}

fn rows(db: &DbInstance, script: &str) -> Value {
    run(db, script).into_json()["rows"].clone()
}

fn engines(mut test: impl FnMut(&DbInstance)) {
    let dir = tempfile::tempdir().unwrap();
    let mut names = vec!["mem"];
    #[cfg(feature = "storage-sqlite")]
    names.push("sqlite");
    #[cfg(feature = "storage-rocksdb")]
    names.push("rocksdb");
    for engine in names {
        let path = dir.path().join(engine);
        let db = DbInstance::new(engine, path.to_str().unwrap(), "{}").unwrap();
        test(&db);
    }
}

fn equivalent(db: &DbInstance, query: &str, expected: Value) {
    for enabled in [false, true] {
        db.set_keyed_access_for_tests(enabled);
        assert_eq!(rows(db, query), expected, "enabled={enabled}: {query}");
    }
}

fn plan(db: &DbInstance, query: &str, enabled: bool) -> Vec<BTreeMap<String, Value>> {
    db.set_keyed_access_for_tests(enabled);
    let result = run(db, &format!("::explain {{ {query} }}")).into_json();
    let headers = result["headers"].as_array().unwrap();
    result["rows"]
        .as_array()
        .unwrap()
        .iter()
        .map(|row| {
            headers
                .iter()
                .zip(row.as_array().unwrap())
                .map(|(h, v)| (h.as_str().unwrap().to_owned(), v.clone()))
                .collect()
        })
        .collect()
}

fn ops(plan: &[BTreeMap<String, Value>]) -> Vec<&str> {
    plan.iter().map(|r| r["op"].as_str().unwrap()).collect()
}

fn refs(plan: &[BTreeMap<String, Value>]) -> Vec<&Value> {
    plan.iter()
        .filter(|r| r["op"].as_str().unwrap().starts_with("load_stored"))
        .map(|r| &r["ref"])
        .collect()
}

#[test]
fn scalar_producers_and_generator_multiplicity_survive() {
    engines(|db| {
        run(db, ":create m {k:Int}");
        run(db, "?[k] <- [[5]] :put m{k}");
        equivalent(db, "?[k] := k=5.0, *m{k}, k=5", json!([]));
        run(db, ":create s {k:String}");
        run(db, "?[k] <- [['a']] :put s{k}");
        equivalent(
            db,
            "?[count(k)] := k in ['a','a'], *s{k}, k='a'",
            json!([[2]]),
        );
        equivalent(db, "?[count(k)] := z in [1,1], *s{k}, k='a'", json!([[2]]));
        equivalent(
            db,
            "?[collect(k)] := k in ['a','a'], *s{k}, k='a'",
            json!([[['a', 'a']]]),
        );
        equivalent(db, "?[k] := k in [], *s{k}, k='a'", json!([]));
    });
}

#[test]
fn constants_and_rule_aliases_enable_points_without_changing_results() {
    engines(|db| {
        run(db, ":create node {uid:String => name:String}");
        run(
            db,
            "?[uid,name] <- [['a','alpha'],['b','beta']] :put node{uid=>name}",
        );
        for suffix in ["", ":limit 1", ":reorder written"] {
            let query = format!("?[uid,name] := *node{{uid,name}}, uid='a' {suffix}");
            equivalent(db, &query, json!([["a", "alpha"]]));
            assert!(ops(&plan(db, &query, true)).contains(&"stored_point_join"));
        }
        let query = "f[x] <- [['a']] ?[u,n] := f[x], *node{uid:u,name:n}, u=x :reorder written";
        equivalent(db, query, json!([["a", "alpha"]]));
        assert!(ops(&plan(db, query, true)).contains(&"stored_point_join"));
    });
}

#[test]
fn full_key_with_nonadjacent_residual_uses_point_and_checks_value() {
    engines(|db| {
        run(db, ":create n {id:String => a:String, b:String}");
        run(
            db,
            "?[id,a,b] <- [['x','gap','yes'],['y','gap','no']] :put n{id=>a,b}",
        );
        for (value, want) in [("yes", json!([["x"]])), ("no", json!([]))] {
            let q = format!("?[id] := id='x', b='{value}', *n{{id,a,b}} :reorder written");
            equivalent(db, &q, want);
            assert!(ops(&plan(db, &q, false)).contains(&"stored_mat_join"));
            let optimized = plan(db, &q, true);
            let point = optimized
                .iter()
                .find(|r| r["op"] == "stored_point_join")
                .unwrap();
            assert_eq!(point["joins_on"].as_object().unwrap().len(), 1);
            assert!(point.values().any(|v| v.as_array().is_some_and(|a| a
                .iter()
                .any(|v| v.as_str().is_some_and(|s| s.contains("=="))))));
        }
    });
}

#[test]
fn partial_composite_key_never_becomes_point() {
    engines(|db| {
        run(db, ":create c {a:String,b:String => c:String,d:String}");
        run(
            db,
            "?[a,b,c,d] <- [['x','1','yes','yes'],['x','2','no','no']] :put c{a,b=>c,d}",
        );
        for q in [
            "?[b] := a='x', c='yes', *c{a,b,c,d} :reorder written",
            "?[b] := a='x', d='yes', *c{a,b,c,d} :reorder written",
        ] {
            equivalent(db, q, json!([["1"]]));
            assert!(ops(&plan(db, q, true)).contains(&"stored_mat_join"));
        }
        let q = "?[d] := a='x', b='1', d='yes', *c{a,b,c,d} :reorder written";
        equivalent(db, q, json!([["yes"]]));
        assert!(ops(&plan(db, q, true)).contains(&"stored_point_join"));
    });
}

#[test]
fn secondary_prefixes_and_index_to_base_fetch_are_preserved() {
    engines(|db| {
        run(db, ":create s {k:String => name:String,payload:String}");
        run(db, "::index create s:by_name {name}");
        run(
            db,
            "?[k,name,payload] <- [['a','match','p'],['b','miss','q']] :put s{k=>name,payload}",
        );
        for equality in ["=", "=="] {
            for projection in ["k", "k,payload"] {
                let q = format!("?[{projection}] := *s{{k,name,payload}}, name {equality} 'match'");
                let expected = if projection == "k" {
                    json!([["a"]])
                } else {
                    json!([["a", "p"]])
                };
                equivalent(db, &q, expected);
                let p = plan(db, &q, true);
                assert!(refs(&p).contains(&&json!(":s:by_name")), "{p:?}");
                assert!(!ops(&p).contains(&"stored_mat_join"));
            }
        }
    });
}

#[test]
fn local_binding_preserves_other_join_order_and_access() {
    engines(|db| {
        run(db, ":create a {x:String => y:String}");
        run(db, ":create b {y:String => z:String}");
        run(db, ":create c {k:String => z:String}");
        run(db, "?[x,y] <- [['x','y']] :put a{x=>y}");
        run(db, "?[y,z] <- [['y','z']] :put b{y=>z}");
        run(db, "?[k,z] <- [['pick','z']] :put c{k=>z}");
        for suffix in ["", ":reorder written", ":limit 1"] {
            let q = format!("?[x] := *a{{x,y}}, *b{{y,z}}, *c{{k,z}}, k='pick' {suffix}");
            equivalent(db, &q, json!([["x"]]));
            let before = plan(db, &q, false);
            let after = plan(db, &q, true);
            assert_eq!(refs(&before), refs(&after));
            assert!(!ops(&after).contains(&"stored_mat_join"), "{after:?}");
        }
    });
}

#[test]
fn numeric_type_fence_and_empty_input_error_behavior() {
    engines(|db| {
        run(db, ":create n {k:Int}");
        run(
            db,
            "?[k] <- [[5],[9007199254740992],[9007199254740993]] :put n{k}",
        );
        equivalent(db, "?[k] := *n{k}, k=5.0", json!([[5]]));
        equivalent(
            db,
            "?[k] := *n{k}, k=9007199254740992.0",
            json!([[9007199254740992i64], [9007199254740993i64]]),
        );
        assert!(!ops(&plan(db, "?[k] := *n{k}, k=5.0", true)).contains(&"stored_point_join"));
        equivalent(db, "?[k] := *n{k}, k=5", json!([[5]]));
        assert!(ops(&plan(db, "?[k] := *n{k}, k=5", true)).contains(&"stored_point_join"));
        run(db, ":create empty {k:String}");
        equivalent(
            db,
            "?[k] := *empty{k}, k=to_string(assert(false))",
            json!([]),
        );
        for q in ["?[k] := *n{k}, k=rand_int(0,9)", "?[k] := *n{k}, k=now()"] {
            assert_eq!(plan(db, q, false), plan(db, q, true));
        }
    });
}

#[test]
fn temporal_and_negated_access_remain_unchanged() {
    engines(|db| {
        run(db, ":create vt {k:String, at:Validity => v:String}");
        run(
            db,
            "?[k,at,v] <- [['a',[1000000,true],'old'],['a',[2000000,true],'new']] :put vt{k,at=>v}",
        );
        for q in [
            "?[v] := *vt{k,v @ 1500000}, k='a'",
            "?[v] := *vt{k,v}, k='a'",
        ] {
            assert_eq!(plan(db, q, false), plan(db, q, true));
        }
        run(db, ":create tt {k:String, tt:TxTime => v:String}");
        run(db, "?[k,v] <- [['a','new']] :put tt{k=>v}");
        let q = "?[v] := *tt{k,v}, k='a'";
        equivalent(db, q, json!([["new"]]));
        assert_eq!(plan(db, q, false), plan(db, q, true));
        run(
            db,
            ":create bt {k:String, vt:Validity, tt:TxTime => v:String}",
        );
        let q = "?[v] := *bt{k,v @ 'NOW'}, k='a'";
        assert_eq!(plan(db, q, false), plan(db, q, true));
        run(db, ":create other {k:String}");
        let q = "?[k] := k='a', not *other{k}";
        equivalent(db, q, json!([["a"]]));
        assert_eq!(plan(db, q, false), plan(db, q, true));
    });
}

#[test]
fn nullable_any_and_float_keys_preserve_filter_equality() {
    engines(|db| {
        run(db, ":create nullable {k:String?}");
        run(db, "?[k] <- [[null],['a']] :put nullable{k}");
        equivalent(db, "?[k] := *nullable{k}, k=null", json!([[null]]));
        run(db, ":create untyped {k:Any}");
        run(db, "?[k] <- [[5],[5.0]] :put untyped{k}");
        equivalent(db, "?[count(k)] := *untyped{k}, k=5", json!([[2]]));
        run(db, ":create floats {k:Float}");
        run(
            db,
            "?[k] <- [[0.0],[-0.0],[to_float('NaN')],[5.0]] :put floats{k}",
        );
        for expr in ["0.0", "-0.0", "to_float('NaN')", "5.0", "5"] {
            let q = format!("?[k] := *floats{{k}}, k={expr}");
            db.set_keyed_access_for_tests(false);
            let expected = run(db, &q).rows;
            db.set_keyed_access_for_tests(true);
            assert_eq!(run(db, &q).rows, expected, "{q}");
        }
    });
}

#[test]
fn a_partial_primary_prefix_cannot_displace_a_secondary_seek() {
    engines(|db| {
        run(
            db,
            ":create s {a:String,b:String => name:String,payload:String}",
        );
        run(db, "::index create s:by_name {name}");
        run(
            db,
            "?[a,b,name,payload] <- [['x','y','match','p']] :put s{a,b=>name,payload}",
        );
        let q = "?[b,payload] := name='match', *s{a,b,name,payload}, a='x' :reorder written";
        equivalent(db, q, json!([["y", "p"]]));
        assert_eq!(plan(db, q, false), plan(db, q, true));
        let q = "?[payload] := name='match', *s{a,b,name,payload}, a='x', b='y' :reorder written";
        equivalent(db, q, json!([["p"]]));
        let p = plan(db, q, true);
        assert!(!refs(&p).contains(&&json!(":s:by_name")));
        assert!(ops(&p).contains(&"stored_point_join"));
    });
}

#[test]
fn volatile_filters_keep_their_baseline_evaluation_location() {
    engines(|db| {
        run(db, ":create s {k:String => name:String}");
        run(db, "::index create s:by_name {name}");
        run(db, "?[k,name] <- [['x','a'],['y','a']] :put s{k=>name}");
        let q = "?[k] := *s{k,name}, name=rand_choose(['a','b']), name='a'";
        assert_eq!(plan(db, q, false), plan(db, q, true));
        run(db, ":create n {id:String => a:String,b:String}");
        run(db, "?[id,a,b] <- [['x','gap','yes']] :put n{id=>a,b}");
        let q = "?[count(id)] := z in [1,1], id='x', b='yes', *n{id,a,b}, a=rand_choose(['gap','other']) :reorder written";
        assert_eq!(plan(db, q, false), plan(db, q, true));
    });
}

#[test]
fn vector_equality_is_not_replaced_by_bitwise_key_identity() {
    engines(|db| {
        run(db, ":create v {k:<F32;1> => a:String,label:String}");
        run(
            db,
            "?[k,a,label] <- [[vec([-0.0]),'gap','hit']] :put v{k=>a,label}",
        );
        let q = "?[label] := *v{k,label}, k=vec([0.0])";
        equivalent(db, q, json!([["hit"]]));
        assert_eq!(plan(db, q, false), plan(db, q, true));
        let q = "?[label] := k=vec([0.0]), label='hit', *v{k,a,label} :reorder written";
        equivalent(db, q, json!([["hit"]]));
        assert_eq!(plan(db, q, false), plan(db, q, true));
    });
}

#[test]
fn new_bindings_do_not_evaluate_fallible_filters_before_an_empty_lookup() {
    engines(|db| {
        run(db, ":create empty {k:String}");
        for q in [
            "?[k] := *empty{k}, k='a', k in 5 :reorder written",
            "?[k] := source=5, *empty{k}, k='a', k in source :reorder written",
        ] {
            equivalent(db, q, json!([]));
            assert_eq!(plan(db, q, false), plan(db, q, true));
        }
        let q = "?[k] := *empty{k}, k='a', assert(k=='b')";
        equivalent(db, q, json!([]));
        assert_eq!(plan(db, q, false), plan(db, q, true));
    });
}

#[test]
fn fallible_right_filters_are_not_skipped_on_nonmatching_rows() {
    engines(|db| {
        run(db, ":create n {id:String => a:String,b:String}");
        run(
            db,
            "?[id,a,b] <- [['x','1','yes'],['z','invalid','no']] :put n{id=>a,b}",
        );
        for q in [
            "?[id] := id='x', b='yes', *n{id,a,b}, assert(to_int(a)>0) :reorder written",
            "?[id] := *n{id,a,b}, id='x', assert(to_int(a)>0) :reorder written",
        ] {
            for enabled in [false, true] {
                db.set_keyed_access_for_tests(enabled);
                assert!(
                    db.run_script(q, BTreeMap::new(), ScriptMutability::Immutable)
                        .is_err(),
                    "{enabled}: {q}"
                );
            }
            assert_eq!(plan(db, q, false), plan(db, q, true));
        }
    });
}

#[test]
fn a_folded_noncandidate_filter_cannot_turn_a_point_into_materialization() {
    engines(|db| {
        run(db, ":create n {id:String => a:String,b:String}");
        run(db, ":create other {a:String}");
        run(db, "?[id,a,b] <- [['x','gap','yes']] :put n{id=>a,b}");
        run(db, "?[a] <- [['gap']] :put other{a}");
        for q in [
            "?[id] := id='x', *n{id,a,b}, a=concat('g','ap'), b='yes', *other{a} :reorder written",
            "?[id] := id='x', *n{id,a,b}, a in ['gap'], b='yes', *other{a} :reorder written",
        ] {
            equivalent(db, q, json!([["x"]]));
            assert_eq!(plan(db, q, false), plan(db, q, true));
        }
    });
}

#[test]
fn consumer_lint_positive_fixtures_have_keyed_plans_with_declared_string_keys() {
    // Complete the five positive query snippets in MindGraph's
    // scripts/fixtures/cozo-query-lint/cases.rs with explicit schema/params.
    engines(|db| {
        run(
            db,
            ":create node {uid:String => node_type:String,tombstone_at:Float}",
        );
        run(db, "?[uid,node_type,tombstone_at] <- [['u','memory',0.0],['v','memory',1.0]] :put node{uid=>node_type,tombstone_at}");
        run(db, ":create edge {uid:String => a:String}");
        run(db, "?[uid,a] <- [['u','v']] :put edge{uid=>a}");
        run(db, ":create adjacency {from_uid:String,to_uid:String}");
        run(
            db,
            "?[from_uid,to_uid] <- [['u','v']] :put adjacency{from_uid,to_uid}",
        );
        // The positional node fixture has a two-column schema in the lint;
        // append an anonymous column here because this shared fixture also has tombstone_at.
        for (query, expected) in [
            ("?[uid] := *node[uid,node_type,_], uid == 'u'", json!([["u"]])),
            ("frontier[s] <- [['u']] ?[t] := frontier[s], *adjacency{from_uid,to_uid:t}, from_uid == s", json!([["v"]])),
            ("?[uid] := *node{uid}, uid = 'u' :limit 1", json!([["u"]])),
            ("?[uid] := *node{uid,tombstone_at}, uid = 'u', tombstone_at == 0.0", json!([["u"]])),
            ("?[a] := *edge[uid,a], uid = 'u'", json!([["v"]])),
        ] {
            equivalent(db, query, expected);
            let optimized = plan(db, query, true);
            assert!(ops(&optimized).iter().any(|op| matches!(*op, "stored_point_join" | "stored_prefix_join")), "{query}: {optimized:?}");
            assert!(!ops(&optimized).contains(&"materialized_join"), "{query}: {optimized:?}");
        }
    });
}

/// Timing check for the three target shapes of the keyed-access spec (T1, T2, T3), with the
/// optimization off and on. Not a correctness test and not part of the default run:
///
/// ```text
/// cargo test --release -p mnestic --features test-hooks --test keyed_access -- \
///     --ignored --nocapture keyed_access_timing
/// ```
///
/// Add `storage-rocksdb` to the features to include RocksDB. `KEYED_ACCESS_BENCH_ROWS` sets the
/// size of the `node` relation (default 50,000). The effect being checked is a full scan or a
/// whole-relation materialization becoming a point lookup, so it grows with the relation; the
/// test fails only if the optimized plan is slower than the baseline by more than half.
#[test]
#[ignore = "timing: run by hand in release mode"]
fn keyed_access_timing() {
    use std::time::Instant;

    let n: usize = std::env::var("KEYED_ACCESS_BENCH_ROWS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(50_000);
    engines(|db| {
        run(
            db,
            ":create node {uid: String => name: String, tombstone_reason: String}",
        );
        run(db, ":create link {src: String, dst: String}");
        let hub = format!("u{:08}", 1);
        for start in (0..n).step_by(5_000) {
            let end = (start + 5_000).min(n);
            let nodes: Vec<String> = (start..end)
                .map(|i| {
                    let reason = if i % 100 == 0 { "deleted" } else { "" };
                    format!("['u{i:08}','n{i}','{reason}']")
                })
                .collect();
            run(
                db,
                &format!(
                    "?[uid,name,tombstone_reason] <- [{}] :put node{{uid=>name,tombstone_reason}}",
                    nodes.join(",")
                ),
            );
        }
        // Forty links out of one node, some of them to tombstoned nodes.
        let links: Vec<String> = (0..40)
            .map(|i| format!("['{hub}','u{:08}']", (i * 25) % n))
            .collect();
        run(
            db,
            &format!("?[src,dst] <- [{}] :put link{{src,dst}}", links.join(",")),
        );
        let frontier: Vec<String> = (0..20).map(|i| format!("['u{:08}']", (i * 997) % n)).collect();
        let shapes = [
            (
                "T1 trailing unification",
                format!("?[name] := *node{{uid, name}}, uid = 'u{:08}'", n / 2),
            ),
            (
                "T2 key plus non-adjacent value",
                format!(
                    "?[t] := *link{{src: '{hub}', dst: t}}, *node{{uid: t, tombstone_reason: 'deleted'}}"
                ),
            ),
            (
                "T3 equality with a rule-bound variable",
                format!(
                    "f[x] <- [{}] ?[n] := f[x], *node{{uid: u, name: n}}, u == x",
                    frontier.join(",")
                ),
            ),
        ];
        for (label, query) in shapes {
            let mut medians = [0f64; 2];
            let mut results = Vec::new();
            for (slot, enabled) in [(0usize, false), (1usize, true)] {
                db.set_keyed_access_for_tests(enabled);
                results.push(rows(db, &query));
                let mut samples: Vec<f64> = (0..15)
                    .map(|_| {
                        let started = Instant::now();
                        let _ = rows(db, &query);
                        started.elapsed().as_secs_f64() * 1e3
                    })
                    .collect();
                samples.sort_by(|a, b| a.partial_cmp(b).unwrap());
                medians[slot] = samples[samples.len() / 2];
            }
            let mut baseline = results[0].as_array().unwrap().clone();
            let mut optimized = results[1].as_array().unwrap().clone();
            baseline.sort_by_key(|v| v.to_string());
            optimized.sort_by_key(|v| v.to_string());
            assert_eq!(baseline, optimized, "{label}: results differ");
            println!(
                "keyed_access_timing rows={n} {label}: off {:.3} ms, on {:.3} ms, ratio {:.1}x",
                medians[0],
                medians[1],
                medians[0] / medians[1].max(1e-6)
            );
            assert!(
                medians[1] <= medians[0] * 1.5 + 0.05,
                "{label}: optimized plan is slower ({:.3} ms against {:.3} ms)",
                medians[1],
                medians[0]
            );
        }
        db.set_keyed_access_for_tests(true);
    });
}

fn neg_op<'a>(plan: &'a [BTreeMap<String, Value>]) -> &'a str {
    ops(plan)
        .into_iter()
        .find(|op| op.starts_with("stored_neg_"))
        .unwrap()
}

/// Stored negation on a full key plus a value column seeks the key and checks
/// the value (MindGraph `not *node{uid: source, tombstone_at: 0.0}`), while a
/// partial composite key and an `Any` key keep materializing.
#[test]
fn negated_full_key_plus_value_seeks_and_checks_every_pair() {
    engines(|db| {
        run(
            db,
            ":create node {uid:String => node_type:String, layer:String, tombstone_at:Float}",
        );
        run(
            db,
            "?[uid,node_type,layer,tombstone_at] <- [['a','Chunk','l',0.0],['b','Note','l',0.0],['c','Chunk','l',5.0]] :put node{uid=>node_type,layer,tombstone_at}",
        );
        let q = "?[s] := s in ['a','b','c','d'], not *node{uid: s, tombstone_at: 0.0}";
        equivalent(db, q, json!([["c"], ["d"]]));
        assert_eq!(neg_op(&plan(db, q, false)), "stored_neg_mat_join");
        assert_eq!(neg_op(&plan(db, q, true)), "stored_neg_point_join");

        // Already a leading run today: unchanged execution, full-key label.
        let q = "?[s] := s in ['a','b','c','d'], not *node{uid: s, node_type: 'Chunk'}";
        equivalent(db, q, json!([["b"], ["d"]]));
        assert_eq!(plan(db, q, false), plan(db, q, true));

        // Mixed numeric variants: both arms compare the same values.
        run(db, ":create m {k:String => n:Int, f:Float}");
        run(db, "?[k,n,f] <- [['x',5,0.0]] :put m{k=>n,f}");
        for q in [
            "?[s] := s in ['x','y'], not *m{k: s, f: 0}",
            "?[s] := s in ['x','y'], not *m{k: s, f: -0.0}",
        ] {
            db.set_keyed_access_for_tests(false);
            let baseline = rows(db, q);
            equivalent(db, q, baseline);
        }

        run(db, ":create c {a:String, b:String => v:String}");
        run(
            db,
            "?[a,b,v] <- [['x','1','yes'],['x','2','no']] :put c{a,b=>v}",
        );
        // Full composite key plus value: point lookup with a residual check.
        let q = "?[a,b] := a='x', b in ['1','2','3'], not *c{a, b, v: 'yes'}";
        equivalent(db, q, json!([["x", "2"], ["x", "3"]]));
        assert_eq!(neg_op(&plan(db, q, true)), "stored_neg_point_join");
        // Partial composite key plus value: never a seek on [a, v].
        let q = "?[a] := a in ['x','y'], not *c{a, v: 'no'}";
        equivalent(db, q, json!([["y"]]));
        assert_eq!(neg_op(&plan(db, q, true)), "stored_neg_mat_join");

        // An untyped (Any) key gets no new seek-based equality: with a value
        // column that is not adjacent to the key, the join stays materialized.
        run(db, ":create anyk {k => w, v}");
        run(db, "?[k,w,v] <- [['x','-','yes']] :put anyk{k=>w,v}");
        let q = "?[s] := s in ['x','y'], not *anyk{k: s, v: 'yes'}";
        equivalent(db, q, json!([["y"]]));
        assert_eq!(neg_op(&plan(db, q, true)), "stored_neg_mat_join");
        // A key plus the adjacent value column was a leading-run seek before
        // this change and still is; only its label names the full key.
        run(db, ":create anyadj {k => v}");
        run(db, "?[k,v] <- [['x','yes']] :put anyadj{k=>v}");
        let q = "?[s] := s in ['x','y'], not *anyadj{k: s, v: 'yes'}";
        equivalent(db, q, json!([["y"]]));
        assert_eq!(neg_op(&plan(db, q, true)), "stored_neg_point_join");
    });
}

fn join_ops(plan: &[BTreeMap<String, Value>]) -> Vec<&str> {
    ops(plan)
        .into_iter()
        .filter(|op| op.starts_with("stored_") && op.ends_with("_join"))
        .collect()
}

/// Same rows with the full-key rule on and off, whatever they are.
fn same_rows_either_way(db: &DbInstance, query: &str) -> Value {
    db.set_keyed_access_for_tests(false);
    let baseline = rows(db, query);
    equivalent(db, query, baseline.clone());
    baseline
}

fn now_micros() -> i64 {
    std::thread::sleep(std::time::Duration::from_millis(3));
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_micros() as i64;
    std::thread::sleep(std::time::Duration::from_millis(3));
    now
}

/// Batch 3: the full-key rule on temporal relations. A transaction-time
/// relation keeps a hidden `tt` key column between the key and the values, so
/// a join on the key plus any value column was never a leading run: it
/// materialized the relation (MindGraph `allowed[space], *node_space{node_uid,
/// space_uid}` with both bound, 255 ms against 18 ms at 160k rows). It now
/// seeks on the plain key and checks the value on the resolved row.
#[test]
fn temporal_full_key_plus_value_seeks_the_plain_key_and_checks_the_resolved_row() {
    engines(|db| {
        // Transaction time, current state.
        run(db, ":create tt {k:String, tt:TxTime => a:String, b:String}");
        run(
            db,
            "?[k,a,b] <- [['x','gap','yes'],['y','gap','no']] :put tt{k=>a,b}",
        );
        let before_correction = now_micros();
        // A correction: the resolved row for `x` now says `no`.
        run(db, "?[k,a,b] <- [['x','gap','no']] :put tt{k=>a,b}");
        let q = |value: &str| format!("?[k] := k='x', b='{value}', *tt{{k,a,b}} :reorder written");
        equivalent(db, &q("no"), json!([["x"]]));
        equivalent(db, &q("yes"), json!([]));
        assert_eq!(join_ops(&plan(db, &q("no"), false)), ["stored_mat_join"]);
        let optimized = plan(db, &q("no"), true);
        assert_eq!(join_ops(&optimized), ["stored_vld_point_join"]);
        let point = optimized
            .iter()
            .find(|r| r["op"] == "stored_vld_point_join")
            .unwrap();
        // One sought pair (the key), one checked pair (the value).
        assert_eq!(point["joins_on"].as_object().unwrap().len(), 1);
        assert!(point.values().any(|v| v.as_array().is_some_and(|a| a
            .iter()
            .any(|v| v.as_str().is_some_and(|s| s.contains("=="))))));
        // The consumer shape: both columns bound by derived rules.
        let scoped = "wanted[k] <- [['x'],['y'],['z']]\n\
                      allowed[b] <- [['no']]\n\
                      ?[k] := wanted[k], allowed[b], *tt{k, b}";
        equivalent(db, scoped, json!([["x"], ["y"]]));
        assert_eq!(join_ops(&plan(db, scoped, true)), ["stored_vld_point_join"]);
        assert!(!ops(&plan(db, scoped, true)).contains(&"missing_index_advisory"));
        assert!(ops(&plan(db, scoped, false)).contains(&"missing_index_advisory"));
        // History: the row as it stood before the correction.
        let historical = |value: &str| format!("{} :as_of {before_correction}", q(value));
        equivalent(db, &historical("yes"), json!([["x"]]));
        equivalent(db, &historical("no"), json!([]));
        assert_eq!(
            join_ops(&plan(db, &historical("yes"), true)),
            ["stored_history_point_join"]
        );

        // Validity, selected with `@`.
        run(
            db,
            ":create vt {k:String, at:Validity => a:String, b:String}",
        );
        run(
            db,
            "?[k,at,a,b] <- [['x',[1000000,true],'gap','old'],['x',[2000000,true],'gap','new']] :put vt{k,at=>a,b}",
        );
        for (at, value, want) in [
            (1500000, "old", json!([["x"]])),
            (1500000, "new", json!([])),
            (2500000, "new", json!([["x"]])),
            (500000, "old", json!([])),
        ] {
            let q = format!("?[k] := k='x', b='{value}', *vt{{k,a,b @ {at}}} :reorder written");
            equivalent(db, &q, want);
            assert_eq!(join_ops(&plan(db, &q, false)), ["stored_mat_join"]);
            assert_eq!(join_ops(&plan(db, &q, true)), ["stored_vld_point_join"]);
        }

        // Bitemporal.
        run(
            db,
            ":create bt {k:String, vt:Validity, tt:TxTime => a:String, b:String}",
        );
        run(
            db,
            "?[k,vt,a,b] <- [['x',[1000000,true],'gap','yes'],['y',[1000000,true],'gap','no']] :put bt{k,vt=>a,b}",
        );
        for (value, want) in [("yes", json!([["x"]])), ("no", json!([]))] {
            let q = format!("?[k] := k='x', b='{value}', *bt{{k,a,b @ 'NOW'}} :reorder written");
            equivalent(db, &q, want);
            assert_eq!(join_ops(&plan(db, &q, false)), ["stored_bt_mat_join"]);
            assert_eq!(join_ops(&plan(db, &q, true)), ["stored_bt_point_join"]);
        }
    });
}

/// What batch 3 leaves alone: a partial plain key, a join pair on a temporal
/// column, an untyped key, and a right side whose filters can fail.
#[test]
fn temporal_joins_outside_the_full_key_rule_keep_their_plans() {
    engines(|db| {
        run(db, ":create c {a:String, b:String, tt:TxTime => v:String}");
        run(
            db,
            "?[a,b,v] <- [['x','1','yes'],['x','2','no']] :put c{a,b=>v}",
        );
        // Partial composite key plus value: a seek on `a` could scan a wide
        // range per left row, so it stays a materialization.
        let q = "?[b] := a='x', v='no', *c{a,b,v} :reorder written";
        equivalent(db, q, json!([["2"]]));
        assert_eq!(plan(db, q, false), plan(db, q, true));
        assert_eq!(join_ops(&plan(db, q, true)), ["stored_mat_join"]);
        // Full composite key plus value: the rule applies.
        let q = "?[b] := a='x', b='2', v='no', *c{a,b,v} :reorder written";
        equivalent(db, q, json!([["2"]]));
        assert_eq!(join_ops(&plan(db, q, true)), ["stored_vld_point_join"]);

        // A join pair on the temporal column itself: never part of a seek,
        // and never a checked pair either.
        run(db, ":create tt {k:String, tt:TxTime => v:String}");
        run(db, "?[k,v] <- [['x','yes']] :put tt{k=>v}");
        let q = "stamp[k, tt] := *tt{k, tt}\n\
                 ?[k, v] := stamp[k, tt], v='yes', *tt{k, tt, v} :reorder written";
        same_rows_either_way(db, q);
        assert_eq!(plan(db, q, false), plan(db, q, true));

        // An untyped key gets no new seek-based equality.
        run(db, ":create anyk {k, tt:TxTime => w, v}");
        run(db, "?[k,w,v] <- [['x','-','yes']] :put anyk{k=>w,v}");
        let q = "?[k] := k='x', v='yes', *anyk{k,w,v} :reorder written";
        equivalent(db, q, json!([["x"]]));
        assert_eq!(plan(db, q, false), plan(db, q, true));

        // A fallible right-side filter is evaluated on every row by the
        // materialization; a seek would skip the failing row.
        run(db, ":create f {k:String, tt:TxTime => a:String, b:String}");
        run(
            db,
            "?[k,a,b] <- [['x','1','yes'],['z','invalid','no']] :put f{k=>a,b}",
        );
        let q = "?[k] := k='x', b='yes', *f{k,a,b}, assert(to_int(a)>0) :reorder written";
        for enabled in [false, true] {
            db.set_keyed_access_for_tests(enabled);
            assert!(
                db.run_script(q, BTreeMap::new(), ScriptMutability::Immutable)
                    .is_err(),
                "{enabled}: {q}"
            );
        }
        assert_eq!(plan(db, q, false), plan(db, q, true));
    });
}

/// Numeric keys and values: the seek and the check agree with the
/// materialization for every cross-type probe.
#[test]
fn temporal_full_key_rule_preserves_numeric_equality() {
    engines(|db| {
        run(db, ":create n {k:Int, tt:TxTime => f:Float, s:String}");
        run(
            db,
            "?[k,f,s] <- [[5,0.0,'five'],[6,2.5,'six']] :put n{k=>f,s}",
        );
        for key in ["5", "5.0", "6", "7"] {
            for value in ["0", "0.0", "-0.0", "2.5", "to_float('NaN')"] {
                let q = format!("?[s] := k={key}, f={value}, *n{{k,f,s}} :reorder written");
                same_rows_either_way(db, &q);
            }
            let q = format!("?[k] := k={key}, s='five', *n{{k,f,s}} :reorder written");
            same_rows_either_way(db, &q);
        }
        run(db, ":create fk {k:Float, tt:TxTime => a:String, s:String}");
        run(
            db,
            "?[k,a,s] <- [[0.0,'-','zero'],[5.0,'-','five']] :put fk{k=>a,s}",
        );
        for key in ["0.0", "-0.0", "0", "5", "5.0", "to_float('NaN')"] {
            for value in ["zero", "five"] {
                let q = format!("?[k] := k={key}, s='{value}', *fk{{k,a,s}} :reorder written");
                same_rows_either_way(db, &q);
            }
        }
    });
}
