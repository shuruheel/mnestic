/*
 * Copyright 2026, The Mnestic Authors.
 *
 * This Source Code Form is subject to the terms of the Mozilla Public License, v. 2.0.
 * If a copy of the MPL was not distributed with this file,
 * You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! A layout-v2 HNSW index stays readable as the documented graph relation
//! `{layer, fr…, fr__field, fr__sub_idx, to…, to__field, to__sub_idx =>
//! dist, hash, ignore_link}`: full scans, prefix scans, range scans, point
//! lookups and exports all serve v1-shaped rows. Runs on mem (its own join
//! operator) and SQLite (the stored-relation joins), and RocksDB when built.

// Rows are compared as sets; `DataValue` holds a regex cache, which is never
// populated for these key and distance values.
#![allow(clippy::mutable_key_type)]

use cozo::{DataValue, DbInstance, NamedRows, ScriptMutability};
use std::collections::{BTreeMap, BTreeSet};

fn run(db: &DbInstance, script: &str) -> NamedRows {
    db.run_script(script, Default::default(), ScriptMutability::Mutable)
        .unwrap_or_else(|e| panic!("script failed: {e:?}\n--- script ---\n{script}"))
}

fn layout_of(db: &DbInstance, rel: &str) -> u64 {
    let rows = run(db, &format!("::indices {rel}"));
    match &rows.rows[0][3] {
        DataValue::Json(j) => j.0["layout_version"].as_u64().unwrap(),
        other => panic!("expected json, got {other:?}"),
    }
}

fn vec_lit(i: i64, dim: usize) -> String {
    let xs: Vec<String> = (0..dim)
        .map(|d| {
            format!(
                "{:.4}",
                ((i * 7 + d as i64 * 13) % 31) as f64 / 31.0 + d as f64 * 0.01
            )
        })
        .collect();
    format!("vec([{}])", xs.join(","))
}

fn with_backends(f: impl Fn(&DbInstance)) {
    f(&DbInstance::new("mem", "", "").unwrap());
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("v.db");
    f(&DbInstance::new("sqlite", path.to_str().unwrap(), "").unwrap());
    #[cfg(feature = "storage-rocksdb")]
    {
        let dir = tempfile::tempdir().unwrap();
        f(&DbInstance::new("rocksdb", dir.path().to_str().unwrap(), "").unwrap());
    }
}

/// Checks every structural property the documented v1 view promises.
fn check_view(db: &DbInstance, idx: &str, key_cols: &[&str], n: usize) {
    let fr: Vec<String> = key_cols.iter().map(|c| format!("fr_{c}")).collect();
    let to: Vec<String> = key_cols.iter().map(|c| format!("to_{c}")).collect();
    let all_cols = format!(
        "layer, {}, fr__field, fr__sub_idx, {}, to__field, to__sub_idx, dist, hash, ignore_link",
        fr.join(", "),
        to.join(", ")
    );
    let all = run(db, &format!("?[{all_cols}] := *{idx}{{{all_cols}}}"));
    let k = key_cols.len();
    let (fr_at, to_at) = (1, 1 + k + 2);
    let dist_at = 1 + 2 * (k + 2);

    // Exactly one entry-point row on layer 1, every other column null.
    let canary: Vec<_> = all
        .rows
        .iter()
        .filter(|r| r[0] == DataValue::from(1))
        .collect();
    assert_eq!(canary.len(), 1, "one entry-point row");
    assert!(canary[0][1..dist_at].iter().all(|v| *v == DataValue::Null));
    assert!(matches!(canary[0][dist_at + 1], DataValue::Bytes(_)));
    assert!(all.rows.iter().all(|r| r[0].get_int().unwrap() <= 1));

    // No pruned links in v2.
    assert!(all
        .rows
        .iter()
        .all(|r| r[dist_at + 2] == DataValue::from(false)));

    // Every vector has a layer-0 self-loop whose `dist` is its out-degree and
    // whose `hash` is set; every other row has a null hash.
    let mut degree: BTreeMap<(i64, Vec<DataValue>), (f64, usize)> = BTreeMap::new();
    for r in all.rows.iter().filter(|r| r[0].get_int().unwrap() <= 0) {
        let layer = r[0].get_int().unwrap();
        let from = r[fr_at..fr_at + k + 2].to_vec();
        let dest = r[to_at..to_at + k + 2].to_vec();
        let e = degree.entry((layer, from.clone())).or_insert((-1.0, 0));
        if from == dest {
            assert!(matches!(r[dist_at + 1], DataValue::Bytes(_)));
            e.0 = r[dist_at].get_float().unwrap();
        } else {
            assert_eq!(r[dist_at + 1], DataValue::Null);
            e.1 += 1;
        }
    }
    let layer0 = degree.keys().filter(|(l, _)| *l == 0).count();
    assert_eq!(layer0, n, "every vector is on layer 0");
    for ((l, v), (self_dist, out)) in &degree {
        assert_eq!(
            *self_dist, *out as f64,
            "self-loop dist is out-degree at {l} {v:?}"
        );
    }

    // Rows come out in key order (a stored relation's scan order).
    let keys: Vec<Vec<DataValue>> = all.rows.iter().map(|r| r[..dist_at].to_vec()).collect();
    let mut sorted = keys.clone();
    sorted.sort();
    assert_eq!(keys, sorted, "rows in key order");

    // A layer-bound prefix scan returns the matching rows of the full scan.
    let some_vertex = &all
        .rows
        .iter()
        .find(|r| r[0] == DataValue::from(0))
        .unwrap();
    let bind: Vec<String> = key_cols
        .iter()
        .zip(&some_vertex[fr_at..fr_at + k])
        .map(|(c, v)| format!("fr_{c}: {}", lit(v)))
        .collect();
    let prefix = run(
        db,
        &format!(
            "?[{}, dist] := *{idx}{{layer: 0, {}, {}, dist}}",
            to.join(", "),
            bind.join(", "),
            to.join(", ")
        ),
    );
    let expect: BTreeSet<Vec<DataValue>> = all
        .rows
        .iter()
        .filter(|r| {
            r[0] == DataValue::from(0) && r[fr_at..fr_at + k] == some_vertex[fr_at..fr_at + k]
        })
        .map(|r| {
            let mut t = r[to_at..to_at + k].to_vec();
            t.push(r[dist_at].clone());
            t
        })
        .collect();
    let got: BTreeSet<Vec<DataValue>> = prefix.rows.into_iter().collect();
    assert_eq!(got, expect, "prefix scan");

    // A range on the leading column.
    let upper = run(
        db,
        &format!("?[count(layer)] := *{idx}{{layer}}, layer < 0"),
    );
    let expect_upper = all
        .rows
        .iter()
        .filter(|r| r[0].get_int().unwrap() < 0)
        .count();
    assert_eq!(
        upper.rows[0][0].get_int().unwrap() as usize,
        expect_upper,
        "range scan"
    );

    // A fully bound key is a point lookup, as is the same key in a join.
    let edge = all
        .rows
        .iter()
        .find(|r| r[0] == DataValue::from(0) && r[fr_at..fr_at + k + 2] != r[to_at..to_at + k + 2])
        .unwrap();
    let bound: Vec<String> = std::iter::once("layer: 0".to_string())
        .chain(
            key_cols
                .iter()
                .zip(&edge[fr_at..])
                .map(|(c, v)| format!("fr_{c}: {}", lit(v))),
        )
        .chain([
            format!("fr__field: {}", lit(&edge[fr_at + k])),
            format!("fr__sub_idx: {}", lit(&edge[fr_at + k + 1])),
        ])
        .chain(
            key_cols
                .iter()
                .zip(&edge[to_at..])
                .map(|(c, v)| format!("to_{c}: {}", lit(v))),
        )
        .chain([
            format!("to__field: {}", lit(&edge[to_at + k])),
            format!("to__sub_idx: {}", lit(&edge[to_at + k + 1])),
        ])
        .collect();
    let point = run(
        db,
        &format!("?[dist] := *{idx}{{{}, dist}}", bound.join(", ")),
    );
    assert_eq!(
        point.rows,
        vec![vec![edge[dist_at].clone()]],
        "point lookup"
    );
    let missing = run(
        db,
        &format!(
            "?[dist] := *{idx}{{{}, dist}}",
            bound.join(", ").replacen("layer: 0", "layer: -40", 1)
        ),
    );
    assert!(missing.rows.is_empty(), "absent key");

    // Export serves the same rows.
    let exported = db.export_relations([idx].iter()).unwrap();
    assert_eq!(exported[idx].rows.len(), all.rows.len(), "export");
}

fn lit(v: &DataValue) -> String {
    match v {
        DataValue::Str(s) => format!("{:?}", s.as_str()),
        DataValue::Num(n) => format!("{n}"),
        other => panic!("unexpected key value {other:?}"),
    }
}

#[test]
fn v2_index_reads_as_the_documented_graph_relation() {
    with_backends(|db| {
        let n = 60;
        run(db, ":create pts {g: Int, id: String => emb: <F32; 4>}");
        let rows: Vec<String> = (0..n as i64)
            .map(|i| format!("[{}, 'p{i}', {}]", i % 3, vec_lit(i, 4)))
            .collect();
        run(
            db,
            &format!(
                "?[g, id, emb] <- [{}] :put pts {{g, id => emb}}",
                rows.join(",")
            ),
        );
        run(
            db,
            "::hnsw create pts:idx { dim: 4, m: 4, dtype: F32, fields: [emb], \
             distance: L2, ef_construction: 32 }",
        );
        assert_eq!(layout_of(db, "pts"), 2);
        check_view(db, "pts:idx", &["g", "id"], n);

        // Incremental writes and deletes keep the view consistent.
        let more: Vec<String> = (n as i64..n as i64 + 20)
            .map(|i| format!("[{}, 'p{i}', {}]", i % 3, vec_lit(i, 4)))
            .collect();
        run(
            db,
            &format!(
                "?[g, id, emb] <- [{}] :put pts {{g, id => emb}}",
                more.join(",")
            ),
        );
        run(db, "?[g, id] <- [[0, 'p0'], [1, 'p1']] :rm pts {g, id}");
        check_view(db, "pts:idx", &["g", "id"], n + 20 - 2);
    });
}

#[test]
fn v2_index_on_a_transaction_time_relation_reads_without_tt() {
    with_backends(|db| {
        let n = 40;
        run(db, ":create doc {id: String, tt: TxTime => v: <F32; 4>}");
        let rows: Vec<String> = (0..n as i64)
            .map(|i| format!("['d{i}', {}]", vec_lit(i, 4)))
            .collect();
        run(
            db,
            &format!("?[id, v] <- [{}] :put doc {{id => v}}", rows.join(",")),
        );
        run(
            db,
            "::hnsw create doc:vec { fields: [v], dim: 4, m: 4, dtype: F32, \
             distance: L2, ef_construction: 32 }",
        );
        assert_eq!(layout_of(db, "doc"), 2);
        check_view(db, "doc:vec", &["id"], n);
    });
}

#[test]
fn layout_option_pins_a_new_index_to_v1() {
    let db = DbInstance::new("mem", "", "").unwrap();
    run(&db, ":create p {id: Int => v: <F32; 2>}");
    run(
        &db,
        "::hnsw create p:g { fields: [v], dim: 2, m: 4, dtype: F32, \
         distance: L2, ef_construction: 16, layout: 1 }",
    );
    assert_eq!(layout_of(&db, "p"), 1);
    let err = db
        .run_script(
            "::hnsw create p:h { fields: [v], dim: 2, m: 4, dtype: F32, \
             distance: L2, ef_construction: 16, layout: 3 }",
            Default::default(),
            ScriptMutability::Mutable,
        )
        .unwrap_err();
    assert!(format!("{err:?}").contains("Invalid layout"), "{err:?}");
}

/// The entry-point row's key is `[1, null, …]` while a v2 canary is stored
/// under `[1]` alone, so bounds past the layer must still reach it.
#[test]
fn entry_point_row_is_found_by_bound_keys_on_both_layouts() {
    with_backends(|db| {
        run(db, ":create p {id: Int => v: <F32; 2>}");
        let rows: Vec<String> = (0..30i64)
            .map(|i| format!("[{i}, {}]", vec_lit(i, 2)))
            .collect();
        run(
            db,
            &format!("?[id, v] <- [{}] :put p {{id => v}}", rows.join(",")),
        );
        for layout in [1, 2] {
            run(
                db,
                &format!(
                    "::hnsw create p:g{layout} {{ fields: [v], dim: 2, m: 4, dtype: F32, \
                     distance: L2, ef_construction: 16, layout: {layout} }}"
                ),
            );
            let idx = format!("p:g{layout}");
            for q in [
                format!("?[d] := *{idx}{{layer: 1, fr_id: null, dist: d}}"),
                format!(
                    "?[d] := *{idx}{{layer: 1, fr_id: null, fr__field: null, fr__sub_idx: null, \
                     to_id: null, to__field: null, to__sub_idx: null, dist: d}}"
                ),
                format!("?[d] := *{idx}[1, null, null, null, null, null, null, d, h, i]"),
                format!("?[c] := c = 1, *{idx}{{layer: 1}}"),
            ] {
                assert_eq!(run(db, &q).rows.len(), 1, "layout {layout}: {q}");
            }
            let neg = format!(
                "?[x] := x = 1, not *{idx}{{layer: 1, fr_id: null, fr__field: null, \
                 fr__sub_idx: null, to_id: null, to__field: null, to__sub_idx: null}}"
            );
            assert!(run(db, &neg).rows.is_empty(), "layout {layout}: {neg}");
        }
    });
}

#[test]
fn deferred_index_reads_the_graph_and_skips_pending_records() {
    with_backends(|db| {
        db.set_hnsw_deferred_upkeep(false);
        let n = 40;
        run(db, ":create pts {g: Int, id: String => emb: <F32; 4>}");
        let rows: Vec<String> = (0..n as i64)
            .map(|i| format!("[{}, 'p{i}', {}]", i % 3, vec_lit(i, 4)))
            .collect();
        run(
            db,
            &format!(
                "?[g, id, emb] <- [{}] :put pts {{g, id => emb}}",
                rows.join(",")
            ),
        );
        run(
            db,
            "::hnsw create pts:idx { dim: 4, m: 4, dtype: F32, fields: [emb], \
             distance: L2, ef_construction: 32, deferred_maintenance: true }",
        );
        assert_eq!(layout_of(db, "pts"), 2);
        check_view(db, "pts:idx", &["g", "id"], n);

        // With upkeep off the inserts stay PENDING and the view never shows a
        // PENDING record; the deletes of graph rows are synchronous.
        let more: Vec<String> = (n as i64..n as i64 + 10)
            .map(|i| format!("[{}, 'p{i}', {}]", i % 3, vec_lit(i, 4)))
            .collect();
        run(
            db,
            &format!(
                "?[g, id, emb] <- [{}] :put pts {{g, id => emb}}",
                more.join(",")
            ),
        );
        run(db, "?[g, id] <- [[0, 'p0'], [1, 'p1']] :rm pts {g, id}");
        check_view(db, "pts:idx", &["g", "id"], n - 2);
        let pending_new = run(
            db,
            &format!(
                "?[fr_id] := *pts:idx{{layer: 0, fr_g: 1, fr_id}}, fr_id == 'p{}'",
                n + 1
            ),
        );
        assert!(
            pending_new.rows.is_empty(),
            "a pending row is not in the graph"
        );
        // Searches see the pending rows all the same (read-your-writes). `vec_lit`
        // repeats every 31 ids, so p10 shares p41's vector: ask for both.
        let hits = run(
            db,
            &format!(
                "?[id] := ~pts:idx{{id | query: {}, k: 2, ef: 32}}",
                vec_lit(n as i64 + 1, 4)
            ),
        );
        let ids: BTreeSet<_> = hits.rows.iter().map(|r| r[0].clone()).collect();
        assert!(
            ids.contains(&DataValue::from(format!("p{}", n + 1))),
            "{ids:?}"
        );

        assert_eq!(db.drain_hnsw_pending(None).unwrap(), 10);
        check_view(db, "pts:idx", &["g", "id"], n + 10 - 2);
    });
}
