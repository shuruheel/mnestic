/*
 * Copyright 2026, The Mnestic Authors.
 *
 * This Source Code Form is subject to the terms of the Mozilla Public License, v. 2.0.
 * If a copy of the MPL was not distributed with this file,
 * You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! HNSW integrity failure corpus (issue #56, phase 1).
//!
//! Each test builds a small healthy index, damages it in one deterministic way
//! (raw writes through `store_tx`, or the public `import_relations` bulk path,
//! which does not maintain search indexes), and pins:
//!
//! - what the pre-#56 verifier (`verify_hnsw_index_v2` / `_v1`) reports;
//! - what the phase-1 supplementary layout-v2 checks report
//!   (`verify_hnsw_index_v2_supplementary`);
//! - the finding codes `::hnsw verify pts:idx` reports, run as an immutable
//!   script, with every stored byte unchanged by it (`expect_codes`);
//! - what a user sees today: search, `:put`, `:rm`, a Datalog read of the
//!   index relation, and whether `::reindex` heals it.
//!
//! The graph shape depends on random levels, so damage is aimed at vertices
//! chosen from the built graph, never at fixed ids. Every case runs on the mem,
//! SQLite and (with `storage-rocksdb`) RocksDB backends.
//! `docs/specs/hnsw-integrity-verification.md` tabulates the results.

use super::*;
use crate::runtime::hnsw::layout_v2::{
    decode_compound_key, encode_all_rev_bounds, encode_canary_key, encode_compound_key,
    encode_out_key_raw, encode_out_range_bounds, encode_rev_key_raw, split_out_key,
    split_rev_dst_src, split_rev_key, V2NeighbourEntry,
};
use crate::runtime::relation::RelationId;
use crate::{DbInstance, NamedRows, ScriptMutability};
use std::collections::BTreeSet;

const N: i64 = 48;
const DIM: usize = 8;
/// `ef` at or above the row count makes the layer-0 beam exhaustive over the
/// component reachable from the entry point, so damage there is always hit.
const EF: usize = 64;

// ---------------------------------------------------------------- fixtures

struct Fixture {
    name: &'static str,
    db: DbInstance,
    _dir: Option<tempfile::TempDir>,
}

fn backends() -> Vec<Fixture> {
    let mut out = vec![Fixture {
        name: "mem",
        db: DbInstance::new("mem", "", "").unwrap(),
        _dir: None,
    }];
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("corpus.db");
    out.push(Fixture {
        name: "sqlite",
        db: DbInstance::new("sqlite", path.to_str().unwrap(), "").unwrap(),
        _dir: Some(dir),
    });
    #[cfg(feature = "storage-rocksdb")]
    {
        let dir = tempfile::tempdir().unwrap();
        out.push(Fixture {
            name: "rocksdb",
            db: DbInstance::new("rocksdb", dir.path().to_str().unwrap(), "").unwrap(),
            _dir: Some(dir),
        });
    }
    out
}

/// Deterministic, well-spread vectors (no duplicates).
fn vector(id: i64) -> Vec<f32> {
    let mut s = (id as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15) ^ 0xD1B5_4A32_D192_ED03;
    (0..DIM)
        .map(|_| {
            s ^= s << 13;
            s ^= s >> 7;
            s ^= s << 17;
            ((s >> 11) as f64 / (1u64 << 53) as f64) as f32 * 2.0 - 1.0
        })
        .collect()
}

fn dv(v: &[f32]) -> DataValue {
    DataValue::Vec(Vector::F32(ndarray::Array1::from(v.to_vec())))
}

fn run(db: &DbInstance, script: &str) -> NamedRows {
    try_run(db, script, BTreeMap::new())
        .unwrap_or_else(|e| panic!("script failed: {e}\n--- script ---\n{script}"))
}

fn try_run(
    db: &DbInstance,
    script: &str,
    params: BTreeMap<String, DataValue>,
) -> std::result::Result<NamedRows, String> {
    db.run_script(script, params, ScriptMutability::Mutable)
        .map_err(|e| format!("{e:?}"))
}

fn put_rows(db: &DbInstance, rows: &[(i64, Vec<f32>)]) -> std::result::Result<(), String> {
    let rows = rows
        .iter()
        .map(|(id, v)| DataValue::List(vec![DataValue::from(*id), dv(v)]))
        .collect();
    let params = BTreeMap::from([("rows".to_string(), DataValue::List(rows))]);
    try_run(db, "?[id, v] <- $rows :put pts { id => v }", params).map(|_| ())
}

fn rm_row(db: &DbInstance, id: i64) -> std::result::Result<(), String> {
    try_run(
        db,
        &format!("?[id] <- [[{id}]] :rm pts {{ id }}"),
        BTreeMap::new(),
    )
    .map(|_| ())
}

fn setup(db: &DbInstance, layout: u8) {
    run(db, &format!(":create pts {{ id: Int => v: <F32; {DIM}> }}"));
    run(
        db,
        &format!(
            "::hnsw create pts:idx {{ fields: [v], dim: {DIM}, m: 4, dtype: F32, \
             distance: L2, ef_construction: 32, layout: {layout} }}"
        ),
    );
    let rows: Vec<(i64, Vec<f32>)> = (0..N).map(|id| (id, vector(id))).collect();
    for chunk in rows.chunks(8) {
        put_rows(db, chunk).unwrap();
    }
}

/// Bulk-load base rows without index maintenance (cozodb/cozo#231 path).
fn import_put(db: &DbInstance, rows: &[(i64, Vec<f32>)]) {
    let rows = rows
        .iter()
        .map(|(id, v)| vec![DataValue::from(*id), dv(v)])
        .collect();
    let data = BTreeMap::from([(
        "pts".to_string(),
        NamedRows::new(vec!["id".into(), "v".into()], rows),
    )]);
    db.import_relations(data).unwrap();
}

/// Bulk-delete base rows without index maintenance.
fn import_delete(db: &DbInstance, ids: &[i64]) {
    let rows = ids.iter().map(|id| vec![DataValue::from(*id)]).collect();
    let data = BTreeMap::from([("-pts".to_string(), NamedRows::new(vec!["id".into()], rows))]);
    db.import_relations(data).unwrap();
}

// ------------------------------------------------------- transaction access

macro_rules! on_db {
    ($db:expr, $inner:ident => $body:expr) => {
        match $db {
            DbInstance::Mem($inner) => $body,
            DbInstance::Sqlite($inner) => $body,
            #[cfg(feature = "storage-rocksdb")]
            DbInstance::RocksDb($inner) => $body,
            #[allow(unreachable_patterns)]
            _ => unreachable!("backend not used by the corpus"),
        }
    };
}

fn read<R>(db: &DbInstance, f: impl FnOnce(&SessionTx<'_>) -> R) -> R {
    on_db!(db, inner => {
        let tx = inner.transact().unwrap();
        f(&tx)
    })
}

fn write(db: &DbInstance, f: impl FnOnce(&mut SessionTx<'_>)) {
    on_db!(db, inner => {
        let mut tx = inner.transact_write().unwrap();
        f(&mut tx);
        tx.commit_tx().unwrap();
    })
}

type Handles = (
    RelationHandle,
    RelationHandle,
    HnswIndexManifest,
    Option<Vec<Bytecode>>,
);

fn handles(tx: &SessionTx<'_>) -> Handles {
    let orig = tx.get_relation("pts", false).unwrap();
    let (idx, manifest) = orig.hnsw_indices.get("idx").unwrap().clone();
    let filter = SessionTx::make_hnsw_filters(&orig)
        .unwrap()
        .get("idx")
        .cloned();
    (orig, idx, manifest, filter)
}

/// `verify_hnsw_index`: the structured check, first error finding as `Err`.
fn verify(db: &DbInstance) -> std::result::Result<HnswVerifyReport, String> {
    read(db, |tx| {
        let (orig, idx, manifest, filter) = handles(tx);
        tx.verify_hnsw_index(&orig, &idx, &manifest, filter.as_ref())
            .map_err(|e| format!("{e:?}"))
    })
}

/// Only the checks that existed before #56 phase 1.
fn verify_base(db: &DbInstance) -> std::result::Result<HnswVerifyReport, String> {
    read(db, |tx| {
        let (orig, idx, manifest, filter) = handles(tx);
        if manifest.is_layout_v2().unwrap() {
            tx.verify_hnsw_index_v2(&orig, &idx, &manifest, filter.as_ref())
        } else {
            tx.verify_hnsw_index_v1(&orig, &idx, &manifest, filter.as_ref())
        }
        .map_err(|e| format!("{e:?}"))
    })
}

fn verify_supp(db: &DbInstance) -> std::result::Result<HnswV2SupplementaryReport, String> {
    read(db, |tx| {
        let (orig, idx, manifest, filter) = handles(tx);
        tx.verify_hnsw_index_v2_supplementary(
            &orig,
            &idx,
            &manifest,
            filter.as_ref(),
            &FxHashSet::default(),
        )
        .map_err(|e| format!("{e:?}"))
    })
}

/// Every key/value pair in the store, for before/after comparison.
fn raw_dump(db: &DbInstance) -> Vec<(Vec<u8>, Vec<u8>)> {
    read(db, |tx| {
        tx.store_tx
            .total_scan()
            .collect::<Result<Vec<_>>>()
            .unwrap()
    })
}

// ------------------------------------------------------------ ::hnsw verify

use super::integrity::code::*;
use super::integrity::HNSW_VERIFY_COLUMNS;

fn verify_script(db: &DbInstance, script: &str) -> std::result::Result<NamedRows, String> {
    db.run_script(script, BTreeMap::new(), ScriptMutability::Immutable)
        .map_err(|e| format!("{e:?}"))
}

/// `::hnsw verify pts:idx` as an immutable script. Asserts the output shape
/// (fixed columns, summary row first) and that no stored byte changed.
fn sysop_verify(db: &DbInstance) -> NamedRows {
    let before = raw_dump(db);
    let out = verify_script(db, "::hnsw verify pts:idx { limit: 10000 }").unwrap();
    assert_eq!(raw_dump(db), before, "::hnsw verify mutated the store");
    assert_eq!(out.headers, HNSW_VERIFY_COLUMNS.map(String::from).to_vec());
    assert_eq!(out.rows[0][2], DataValue::from(SUMMARY));
    assert!(out.rows[1..]
        .iter()
        .all(|r| r[2] != DataValue::from(SUMMARY)));
    out
}

fn summary_stats(out: &NamedRows) -> serde_json::Value {
    match &out.rows[0][8] {
        DataValue::Json(j) => j.0.clone(),
        other => panic!("summary stats is not JSON: {other:?}"),
    }
}

/// `(severity, code)` of every finding row.
fn findings(out: &NamedRows) -> BTreeSet<(String, String)> {
    out.rows[1..]
        .iter()
        .map(|r| {
            (
                r[1].get_str().unwrap().to_string(),
                r[2].get_str().unwrap().to_string(),
            )
        })
        .collect()
}

/// `::hnsw verify` reports every code in `expected`, and no error-severity
/// code outside it (warnings such as orphans may follow from the damage).
fn expect_codes(db: &DbInstance, expected: &[&str]) {
    let out = sysop_verify(db);
    let got = findings(&out);
    for c in expected {
        assert!(
            got.iter().any(|(_, g)| g == c),
            "expected {c} from ::hnsw verify, got {got:?}"
        );
    }
    for (sev, c) in &got {
        assert!(
            sev != "error" || expected.contains(&c.as_str()),
            "unexpected error finding {c} (expected {expected:?}); all: {got:?}"
        );
    }
    let stats = summary_stats(&out);
    let errors = got.iter().filter(|(s, _)| s == "error").count();
    assert_eq!(stats["status"] == "errors", errors > 0, "{stats}");
}

/// `::hnsw verify` reports no error or warning.
fn expect_clean(db: &DbInstance) -> NamedRows {
    let out = sysop_verify(db);
    let got = findings(&out);
    assert!(
        got.iter().all(|(s, _)| s == "info"),
        "expected a clean index, got {got:?}"
    );
    assert_eq!(summary_stats(&out)["status"], "clean");
    assert_eq!(out.rows[0][6], DataValue::from("clean"));
    out
}

// ------------------------------------------------------------ v2 graph view

fn ck(id: i64) -> Vec<u8> {
    encode_compound_key(&(vec![DataValue::from(id)], 1, -1))
        .unwrap()
        .0
}

fn id_of(raw: &[u8]) -> i64 {
    decode_compound_key(raw, 1).unwrap().0[0].get_int().unwrap()
}

fn entry(dist: f64, id: i64) -> V2NeighbourEntry {
    let (key_bytes, tuple_key_len) =
        encode_compound_key(&(vec![DataValue::from(id)], 1, -1)).unwrap();
    V2NeighbourEntry {
        dist,
        tuple_key_len,
        key_bytes,
    }
}

struct Graph {
    idx_id: RelationId,
    out: BTreeMap<(i64, i64), V2VertexRecord>,
    rev: BTreeSet<(i64, i64, i64)>,
    canary: Option<V2CanaryRecord>,
}

impl Graph {
    /// The vertex search starts from: the first `OUT` key.
    fn entry_point(&self) -> (i64, i64) {
        *self.out.keys().next().unwrap()
    }
    fn layers_of(&self, id: i64) -> Vec<i64> {
        self.out
            .keys()
            .filter(|(_, v)| *v == id)
            .map(|(l, _)| *l)
            .collect()
    }
    fn in_neighbours(&self, layer: i64, id: i64) -> Vec<i64> {
        let target = ck(id);
        self.out
            .iter()
            .filter(|((l, _), rec)| *l == layer && rec.find_entry(&target).is_some())
            .map(|((_, src), _)| *src)
            .collect()
    }
    /// A layer-0-only vertex, not the entry point, with in- and out-edges.
    fn plain_vertex(&self) -> i64 {
        let ep = self.entry_point().1;
        (0..N)
            .find(|&id| {
                id != ep
                    && self.layers_of(id) == vec![0]
                    && !self.out[&(0, id)].entries.is_empty()
                    && !self.in_neighbours(0, id).is_empty()
            })
            .expect("a plain layer-0 vertex")
    }
}

fn graph(db: &DbInstance) -> Graph {
    read(db, |tx| {
        let (_, idx, _, _) = handles(tx);
        let mut out = BTreeMap::new();
        let (lo, hi) = encode_out_range_bounds(idx.id);
        tx.idx_range_visit(&idx, &lo, &hi, &mut |k, v| {
            let (layer, raw) = split_out_key(k)?;
            out.insert((layer, id_of(raw)), V2VertexRecord::decode(v)?);
            Ok(true)
        })
        .unwrap();
        let mut rev = BTreeSet::new();
        let (lo, hi) = encode_all_rev_bounds(idx.id);
        tx.idx_range_visit(&idx, &lo, &hi, &mut |k, _| {
            let (layer, rest) = split_rev_key(k)?;
            let (dst, src) = split_rev_dst_src(rest, 1)?;
            rev.insert((layer, id_of(dst), id_of(src)));
            Ok(true)
        })
        .unwrap();
        let canary = tx
            .idx_get(&idx, &encode_canary_key(idx.id))
            .unwrap()
            .map(|b| V2CanaryRecord::decode(&b).unwrap());
        Graph {
            idx_id: idx.id,
            out,
            rev,
            canary,
        }
    })
}

fn put_out(tx: &mut SessionTx<'_>, idx: RelationId, layer: i64, id: i64, rec: &V2VertexRecord) {
    let k = encode_out_key_raw(idx, layer, &ck(id));
    tx.store_tx.put(&k, &rec.encode().unwrap()).unwrap();
}
fn del_out(tx: &mut SessionTx<'_>, idx: RelationId, layer: i64, id: i64) {
    tx.store_tx
        .del(&encode_out_key_raw(idx, layer, &ck(id)))
        .unwrap();
}
fn put_rev(tx: &mut SessionTx<'_>, idx: RelationId, layer: i64, dst: i64, src: i64) {
    let k = encode_rev_key_raw(idx, layer, &ck(dst), &ck(src));
    tx.store_tx.put(&k, &[]).unwrap();
}
fn del_rev(tx: &mut SessionTx<'_>, idx: RelationId, layer: i64, dst: i64, src: i64) {
    let k = encode_rev_key_raw(idx, layer, &ck(dst), &ck(src));
    tx.store_tx.del(&k).unwrap();
}

/// Drop every `OUT` record of `id` and the `REV` rows of its out-edges;
/// leave in-edges (and their `REV` rows) pointing at it. Predecessors'
/// `diverse_prefix` is cleared so the old verifier's prefix check, which
/// fetches vectors, does not trip over the damage by accident.
fn drop_vertex_keep_in_edges(db: &DbInstance, g: &Graph, id: i64) {
    write(db, |tx| {
        for ((layer, src), rec) in &g.out {
            if *src == id {
                for e in &rec.entries {
                    del_rev(tx, g.idx_id, *layer, id_of(&e.key_bytes), id);
                }
                del_out(tx, g.idx_id, *layer, id);
            } else if rec.find_entry(&ck(id)).is_some() {
                let mut rec = rec.clone();
                rec.clear_diverse_prefix();
                put_out(tx, g.idx_id, *layer, *src, &rec);
            }
        }
    });
}

/// Unlink `id` on `layer` cleanly (as a finished removal would), keeping its
/// records on other layers.
fn unlink_on_layer(db: &DbInstance, g: &Graph, layer: i64, id: i64) {
    write(db, |tx| {
        for e in &g.out[&(layer, id)].entries {
            del_rev(tx, g.idx_id, layer, id_of(&e.key_bytes), id);
        }
        del_out(tx, g.idx_id, layer, id);
        for src in g.in_neighbours(layer, id) {
            let mut rec = g.out[&(layer, src)].clone();
            assert!(rec.remove_entry(&ck(id)));
            rec.clear_diverse_prefix();
            put_out(tx, g.idx_id, layer, src, &rec);
            del_rev(tx, g.idx_id, layer, id, src);
        }
    });
}

fn clear_all_diverse_prefixes(db: &DbInstance, g: &Graph) {
    write(db, |tx| {
        for ((layer, src), rec) in &g.out {
            if rec.diverse_prefix_valid() {
                let mut rec = rec.clone();
                rec.clear_diverse_prefix();
                put_out(tx, g.idx_id, *layer, *src, &rec);
            }
        }
    });
}

fn set_manifest_layout(db: &DbInstance, layout: u8) {
    use crate::data::tuple::TupleT;
    use rmp_serde::Serializer;
    use serde::Serialize;
    write(db, |tx| {
        let mut rel = tx.get_relation("pts", true).unwrap();
        rel.hnsw_indices.get_mut("idx").unwrap().1.layout_version = layout;
        let k = vec![DataValue::from("pts")].encode_as_key(RelationId::SYSTEM);
        let mut v = vec![];
        rel.serialize(&mut Serializer::new(&mut v).with_struct_map())
            .unwrap();
        tx.store_tx.put(&k, &v).unwrap();
    });
}

// ---------------------------------------------------------------- symptoms

/// The ids a k-NN search returns, nearest first.
fn knn(db: &DbInstance, q: &[f32], k: usize) -> std::result::Result<Vec<i64>, String> {
    let params = BTreeMap::from([("q".to_string(), dv(q))]);
    let rows = try_run(
        db,
        &format!(
            "?[id, d] := ~pts:idx{{id | query: $q, k: {k}, ef: {EF}, bind_distance: d}} :order d"
        ),
        params,
    )?;
    Ok(rows.rows.iter().map(|r| r[0].get_int().unwrap()).collect())
}

/// Self-recall over every base row: how many rows find themselves at k = 1,
/// or the first search error.
fn self_recall(db: &DbInstance) -> std::result::Result<(usize, usize), String> {
    let rows = run(db, "?[id, v] := *pts{id, v}");
    let mut hits = 0;
    for r in &rows.rows {
        let id = r[0].get_int().unwrap();
        let DataValue::Vec(Vector::F32(v)) = &r[1] else {
            unreachable!()
        };
        if knn(db, v.as_slice().unwrap(), 1)?.first() == Some(&id) {
            hits += 1;
        }
    }
    Ok((hits, rows.rows.len()))
}

/// A Datalog read of the index relation (the documented v1 row shape).
fn read_index_relation(db: &DbInstance) -> std::result::Result<usize, String> {
    try_run(
        db,
        "?[layer, fr_id, to_id, dist] := *pts:idx{layer, fr_id, to_id, dist}",
        BTreeMap::new(),
    )
    .map(|r| r.rows.len())
}

fn err_of<T: std::fmt::Debug>(r: std::result::Result<T, String>) -> String {
    match r {
        Ok(v) => panic!("expected an error, got {v:?}"),
        Err(e) => e,
    }
}

/// Error text with miette's line wrapping and frame characters removed.
fn flat(e: &str) -> String {
    e.replace(['│', '×', '╰', '─', '▶'], " ")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

fn assert_err_contains<T: std::fmt::Debug>(r: std::result::Result<T, String>, needle: &str) {
    let e = err_of(r);
    assert!(
        flat(&e).contains(needle),
        "expected {needle:?} in error:\n{e}"
    );
}

/// `::reindex` clears every class in this corpus: the rebuilt index verifies
/// without error and every vertex reachable on layer 0 from the entry point is
/// found (at `ef >= N` the layer-0 beam is exhaustive). It does not promise
/// full reachability: the bulk builder, unlike the incremental path, has no
/// path-preserving pruning, so at small `m` a few vertices can end up
/// unreachable (`bulk_build_reachability_rate`). `unreachable_from_ep` is a
/// layer-0 BFS from the entry point, so it over-counts: search may still reach
/// such a vertex by descending the upper layers into another component.
fn reindex_heals(db: &DbInstance) {
    run(db, "::reindex pts");
    let rep = verify(db).unwrap();
    let (hits, total) = self_recall(db).unwrap();
    assert!(
        hits >= total - rep.unreachable_from_ep,
        "self-recall after ::reindex: {hits}/{total}, unreachable {}",
        rep.unreachable_from_ep
    );
}

fn for_each_backend(layout: u8, case: impl Fn(&str, &DbInstance)) {
    for fx in backends() {
        setup(&fx.db, layout);
        case(fx.name, &fx.db);
    }
}

// ------------------------------------------------------------------- cases

/// I0: a healthy index verifies clean on every backend and layout, and
/// verification leaves every stored byte unchanged.
#[test]
fn healthy_index_verifies_clean_and_verification_is_read_only() {
    for layout in [HNSW_LAYOUT_V1, HNSW_LAYOUT_V2] {
        for_each_backend(layout, |_, db| {
            let before = raw_dump(db);
            let rep = verify(db).unwrap();
            assert_eq!(rep.layout_version, layout);
            assert_eq!(rep.layer0_vertices, N as usize);
            assert_eq!(rep.bottom_layer_orphans, 0);
            assert_eq!(rep.unreachable_from_ep, 0);
            let out = expect_clean(db);
            let stats = summary_stats(&out);
            assert_eq!(stats["layout_version"], layout);
            assert_eq!(stats["layer0_vertices"], N);
            assert_eq!(stats["base_rows_checked"], N);
            assert_eq!(stats["unreachable"], 0);
            assert_eq!(stats["orphans"], 0);
            assert!(stats["entry_point"].is_array(), "{stats}");
            let infos = findings(&out);
            if layout == HNSW_LAYOUT_V1 {
                assert_eq!(
                    infos,
                    BTreeSet::from([("info".to_string(), LIMITED_VERIFICATION.to_string())])
                );
            } else {
                assert!(infos.is_empty(), "{infos:?}");
            }
            if layout == HNSW_LAYOUT_V2 {
                let supp = verify_supp(db).unwrap();
                assert_eq!(supp.hashes_checked, N as usize);
                assert_eq!(supp.hashes_exempt, 0);
                assert!(supp.out_records >= N as usize);
                assert!(supp.edges_checked > 0);
            }
            assert_eq!(raw_dump(db), before, "verification mutated the store");
            let (hits, total) = self_recall(db).unwrap();
            assert_eq!((hits, total), (N as usize, N as usize));
        });
    }
}

/// D1 (cozodb/cozo#231): a base row the index never saw. Bulk import is the
/// public path. Verified: v2 hard error; v1 only as orphan/unreachable counts.
/// Search silently omits the row; an identical `:put` does not heal it.
#[test]
fn d1_base_row_missing_from_index() {
    for layout in [HNSW_LAYOUT_V1, HNSW_LAYOUT_V2] {
        for_each_backend(layout, |_, db| {
            let v = vector(1000);
            import_put(db, &[(N, v.clone())]);
            if layout == HNSW_LAYOUT_V2 {
                assert_err_contains(verify_base(db), "layer-0 vertex set");
                verify_supp(db).unwrap();
            } else {
                let rep = verify_base(db).unwrap();
                assert!(rep.bottom_layer_orphans >= 1 && rep.unreachable_from_ep >= 1);
            }
            expect_codes(db, &[MISSING_VERTEX]);
            assert_ne!(knn(db, &v, 1).unwrap().first(), Some(&N));
            // An identical re-put is short-circuited (vectors and filter unchanged).
            put_rows(db, &[(N, v.clone())]).unwrap();
            assert_ne!(knn(db, &v, 1).unwrap().first(), Some(&N));
            expect_codes(db, &[MISSING_VERTEX]);
            reindex_heals(db);
            assert_eq!(knn(db, &v, 1).unwrap().first(), Some(&N));
        });
    }
}

/// D2: the base row's vector changed under the index (bulk import). Missed
/// by the old verifier on both layouts; caught by the v2 vec_hash check.
/// Search keeps working (it scores base vectors), but the vertex sits where
/// the old vector was. An identical `:put` does not heal it.
#[test]
fn d2_stale_vector_under_index() {
    for layout in [HNSW_LAYOUT_V1, HNSW_LAYOUT_V2] {
        for_each_backend(layout, |_, db| {
            let target = 7;
            let v = vector(2000);
            import_put(db, &[(target, v.clone())]);
            // The old v2 verifier only notices when a neighbour's
            // `diverse_prefix` recheck happens to read the changed vector.
            if let Err(e) = verify_base(db) {
                assert!(layout == HNSW_LAYOUT_V2, "{e}");
                assert!(flat(&e).contains("diverse_prefix violated"), "{e}");
            }
            if layout == HNSW_LAYOUT_V2 {
                assert_err_contains(verify_supp(db), "does not match the base row's vector");
            }
            // Both layouts: v1 vertex rows carry the vector hash too.
            expect_codes(db, &[STALE_VECTOR]);
            knn(db, &v, 5).unwrap();
            put_rows(db, &[(target, v.clone())]).unwrap();
            expect_codes(db, &[STALE_VECTOR]);
            reindex_heals(db);
        });
    }
}

/// D3 (cozodb/cozo#232 shape): an index vertex whose base row is gone.
/// v2: caught by layer-0 set equality (or earlier by the diverse-prefix
/// vector fetch). v1: MISSED. Search fails on both with
/// "Cannot find compound key for HNSW".
#[test]
fn d3_index_vertex_without_base_row() {
    for layout in [HNSW_LAYOUT_V1, HNSW_LAYOUT_V2] {
        for_each_backend(layout, |name, db| {
            let target = 11;
            import_delete(db, &[target]);
            let before = raw_dump(db);
            if layout == HNSW_LAYOUT_V2 {
                let e = err_of(verify_base(db));
                assert!(
                    flat(&e).contains("layer-0 vertex set")
                        || flat(&e).contains("Cannot find compound key"),
                    "{e}"
                );
                verify_supp(db).unwrap();
            } else {
                // The v1 verifier walks base rows only, so it never meets the vertex.
                verify_base(db).unwrap();
            }
            assert_eq!(raw_dump(db), before, "verification mutated a damaged store");
            // Both layouts: the vertex-without-row check scans the index side.
            expect_codes(db, &[VERTEX_WITHOUT_ROW]);
            assert_err_contains(self_recall(db), "Cannot find compound key for HNSW");
            // A fresh insert usually searches through the dead vertex too.
            let put = put_rows(db, &[(N + 1, vector(N + 1))]);
            eprintln!("[d3 {name} v{layout}] put after base-row loss: {put:?}");
            if let Err(e) = &put {
                assert!(flat(e).contains("Cannot find compound key"), "{e}");
            }
            // `:rm` of the vanished row is a no-op for the index.
            rm_row(db, target).unwrap();
            assert_err_contains(self_recall(db), "Cannot find compound key for HNSW");
            reindex_heals(db);
        });
    }
}

/// D4: a dangling neighbour. The vertex's records and base row are gone but
/// in-edges (with consistent `REV` rows) still name it, as after an
/// interrupted removal. The old verifier passes; the dangling-neighbour check
/// catches it. Search fails.
#[test]
fn d4_dangling_neighbour() {
    for_each_backend(HNSW_LAYOUT_V2, |_, db| {
        let g = graph(db);
        let target = g.plain_vertex();
        drop_vertex_keep_in_edges(db, &g, target);
        import_delete(db, &[target]);
        verify_base(db).unwrap();
        assert_err_contains(verify_supp(db), "dangling neighbour");
        expect_codes(db, &[DANGLING_NEIGHBOUR]);
        assert_err_contains(self_recall(db), "Cannot find compound key for HNSW v2");
        reindex_heals(db);
    });
}

/// D4b: as D4 but the base row survives (only the graph vertex vanished).
/// The old verifier catches the set mismatch; search fails on the missing
/// `OUT` record instead of the vector fetch.
#[test]
fn d4b_dangling_neighbour_base_row_present() {
    for_each_backend(HNSW_LAYOUT_V2, |_, db| {
        let g = graph(db);
        let target = g.plain_vertex();
        drop_vertex_keep_in_edges(db, &g, target);
        assert_err_contains(verify_base(db), "layer-0 vertex set");
        expect_codes(db, &[DANGLING_NEIGHBOUR, MISSING_VERTEX]);
        assert_err_contains(self_recall(db), "missing OUT record on layer 0");
        reindex_heals(db);
    });
}

/// D5: a missing `REV` row. Caught. Harmless to search, but the next
/// ordinary `:rm` of the destination leaves the forward edge behind (removal
/// finds predecessors through `REV`), which then breaks search: benign damage
/// becomes fatal through normal writes.
#[test]
fn d5_missing_rev_row_turns_fatal_after_rm() {
    for_each_backend(HNSW_LAYOUT_V2, |_, db| {
        let g = graph(db);
        let target = g.plain_vertex();
        let src = g.in_neighbours(0, target)[0];
        write(db, |tx| del_rev(tx, g.idx_id, 0, target, src));
        assert_err_contains(verify_base(db), "missing REV row");
        expect_codes(db, &[REV_MISSING]);
        let (hits, total) = self_recall(db).unwrap();
        assert_eq!(hits, total);
        rm_row(db, target).unwrap();
        let after = graph(db);
        assert!(after.out[&(0, src)].find_entry(&ck(target)).is_some());
        expect_codes(db, &[DANGLING_NEIGHBOUR]);
        assert_err_contains(self_recall(db), "Cannot find compound key for HNSW v2");
        reindex_heals(db);
    });
}

/// D6: an extra `REV` row with no forward edge. Caught. Search unaffected;
/// `:rm` of the destination fails and rolls back.
#[test]
fn d6_extra_rev_row_blocks_rm() {
    for_each_backend(HNSW_LAYOUT_V2, |_, db| {
        let g = graph(db);
        let target = g.plain_vertex();
        let preds = g.in_neighbours(0, target);
        let stranger = (0..N)
            .find(|id| *id != target && !preds.contains(id) && g.out.contains_key(&(0, *id)))
            .unwrap();
        write(db, |tx| put_rev(tx, g.idx_id, 0, target, stranger));
        assert_err_contains(verify_base(db), "REV count");
        expect_codes(db, &[REV_EXTRA]);
        let (hits, total) = self_recall(db).unwrap();
        assert_eq!(hits, total);
        assert_err_contains(rm_row(db, target), "missing forward edge for REV");
        assert_eq!(
            run(db, &format!("?[id] := *pts{{id}}, id = {target}"))
                .rows
                .len(),
            1
        );
        reindex_heals(db);
    });
}

/// D7: canary damage (points at a missing vertex, wrong level, absent).
/// Caught. No user-visible effect: search takes its entry point from the
/// first `OUT` key, not the canary.
#[test]
fn d7_canary_damage_is_invisible_to_search() {
    for variant in ["missing_vertex", "wrong_level", "absent"] {
        for_each_backend(HNSW_LAYOUT_V2, |_, db| {
            let g = graph(db);
            let canary = g.canary.clone().unwrap();
            assert_eq!(
                (canary.top_level, id_of(&canary.ep_key_bytes)),
                g.entry_point()
            );
            let key = encode_canary_key(g.idx_id);
            write(db, |tx| match variant {
                "missing_vertex" => {
                    let c = V2CanaryRecord {
                        top_level: canary.top_level,
                        ep_key_bytes: ck(9999),
                    };
                    tx.store_tx.put(&key, &c.encode().unwrap()).unwrap();
                }
                "wrong_level" => {
                    let c = V2CanaryRecord {
                        top_level: canary.top_level - 1,
                        ep_key_bytes: canary.ep_key_bytes.clone(),
                    };
                    tx.store_tx.put(&key, &c.encode().unwrap()).unwrap();
                }
                _ => tx.store_tx.del(&key).unwrap(),
            });
            let needle = match variant {
                "missing_vertex" => "does not exist at layer",
                "wrong_level" => "Canary top_level",
                _ => "missing Canary",
            };
            assert_err_contains(verify_base(db), needle);
            // A warning: search never reads the canary.
            expect_codes(db, &[CANARY_INVALID]);
            verify(db).unwrap();
            let (hits, total) = self_recall(db).unwrap();
            assert_eq!(hits, total);
            put_rows(db, &[(N + 1, vector(N + 1))]).unwrap();
            reindex_heals(db);
        });
    }
}

/// D8: undecodable `OUT` value. Caught (decode error). Search, `:rm` of the
/// row and a Datalog read of the index relation all fail.
#[test]
fn d8_undecodable_out_record() {
    for_each_backend(HNSW_LAYOUT_V2, |_, db| {
        let g = graph(db);
        let target = g.plain_vertex();
        write(db, |tx| {
            let k = encode_out_key_raw(g.idx_id, 0, &ck(target));
            tx.store_tx.put(&k, &[0xFF, 0x00, 0x00]).unwrap();
        });
        assert_err_contains(verify_base(db), "corrupt HNSW v2 vertex record");
        expect_codes(db, &[UNDECODABLE]);
        assert_err_contains(self_recall(db), "corrupt HNSW v2 vertex record");
        assert_err_contains(rm_row(db, target), "corrupt HNSW v2 vertex record");
        assert_err_contains(read_index_relation(db), "corrupt HNSW v2 vertex record");
        reindex_heals(db);
    });
}

/// D9: undecodable canary. Caught. Search still works, but every `:rm` of an
/// indexed row fails (removal re-reads the canary) and so does a full
/// Datalog read of the index relation.
#[test]
fn d9_undecodable_canary_blocks_every_rm() {
    for_each_backend(HNSW_LAYOUT_V2, |_, db| {
        let g = graph(db);
        let target = g.plain_vertex();
        write(db, |tx| {
            tx.store_tx
                .put(&encode_canary_key(g.idx_id), &[0xFF])
                .unwrap();
        });
        assert_err_contains(verify_base(db), "corrupt HNSW v2 canary record");
        expect_codes(db, &[UNDECODABLE]);
        let (hits, total) = self_recall(db).unwrap();
        assert_eq!(hits, total);
        assert_err_contains(rm_row(db, target), "corrupt HNSW v2 canary record");
        assert_err_contains(read_index_relation(db), "corrupt HNSW v2 canary record");
        reindex_heals(db);
    });
}

/// D10: a truncated key in the `REV` subspace. Caught (as a count mismatch);
/// search unaffected.
#[test]
fn d10_undecodable_rev_key() {
    for_each_backend(HNSW_LAYOUT_V2, |_, db| {
        let g = graph(db);
        let mut k = encode_rev_key_raw(g.idx_id, 0, &ck(1), &ck(2));
        k.truncate(k.len() - 3);
        write(db, |tx| tx.store_tx.put(&k, &[]).unwrap());
        // The truncated key still "decodes" (the key decoder is lenient), so it
        // is caught only as a REV/OUT count mismatch, not as a decode error.
        assert_err_contains(verify_base(db), "REV count");
        // The structured check validates the key bytes, so it names the cause.
        expect_codes(db, &[UNDECODABLE]);
        let (hits, total) = self_recall(db).unwrap();
        assert_eq!(hits, total);
        reindex_heals(db);
    });
}

/// D11: a vertex over its degree cap. Caught; search unaffected.
#[test]
fn d11_degree_over_cap() {
    for_each_backend(HNSW_LAYOUT_V2, |_, db| {
        let g = graph(db);
        let src = g.plain_vertex();
        let mut rec = g.out[&(0, src)].clone();
        let cap = read(db, |tx| handles(tx).2.m_max0);
        let candidates: Vec<i64> = (0..N)
            .filter(|id| *id != src && rec.find_entry(&ck(*id)).is_none())
            .collect();
        let mut extra = candidates.into_iter();
        let mut added = vec![];
        while rec.entries.len() <= cap {
            let id = extra.next().unwrap();
            rec.entries.push(entry(10.0 + id as f64, id));
            added.push(id);
        }
        rec.sort_entries();
        rec.clear_diverse_prefix();
        write(db, |tx| {
            put_out(tx, g.idx_id, 0, src, &rec);
            for id in &added {
                put_rev(tx, g.idx_id, 0, *id, src);
            }
        });
        assert_err_contains(verify_base(db), "> cap");
        expect_codes(db, &[DEGREE_OVER_CAP]);
        let (hits, total) = self_recall(db).unwrap();
        assert_eq!(hits, total);
        reindex_heals(db);
    });
}

/// D12 (cozodb/cozo#232 shape): the entry point lost its layer-0 record and
/// base row (interrupted removal) but its upper-layer records remain. The old
/// verifier passes because the canary still names a vertex on the top layer;
/// the layer-contiguity check catches it. Every search and every insert fails.
#[test]
fn d12_upper_layer_vertex_without_layer0_record() {
    for_each_backend(HNSW_LAYOUT_V2, |_, db| {
        let g = graph(db);
        let (top, ep) = g.entry_point();
        assert!(top < 0, "fixture needs a multi-layer graph");
        unlink_on_layer(db, &g, 0, ep);
        import_delete(db, &[ep]);
        clear_all_diverse_prefixes(db, &graph(db));
        verify_base(db).unwrap();
        assert_err_contains(verify_supp(db), "has no OUT record on layer 0");
        expect_codes(db, &[LAYER_GAP]);
        assert_err_contains(self_recall(db), "Cannot find compound key for HNSW v2");
        assert_err_contains(
            put_rows(db, &[(N + 1, vector(N + 1))]),
            "Cannot find compound key for HNSW v2",
        );
        reindex_heals(db);
    });
}

/// D13: a layer-0 vertex with no in-edges. Not an error to either verifier:
/// reported only as `bottom_layer_orphans` / `unreachable_from_ep`. Search
/// can never return it.
#[test]
fn d13_unreachable_vertex_reported_as_counts() {
    for_each_backend(HNSW_LAYOUT_V2, |_, db| {
        let g = graph(db);
        let target = g.plain_vertex();
        write(db, |tx| {
            for src in g.in_neighbours(0, target) {
                let mut rec = g.out[&(0, src)].clone();
                rec.remove_entry(&ck(target));
                rec.clear_diverse_prefix();
                put_out(tx, g.idx_id, 0, src, &rec);
                del_rev(tx, g.idx_id, 0, target, src);
            }
        });
        let rep = verify(db).unwrap();
        assert_eq!(rep.bottom_layer_orphans, 1);
        assert_eq!(rep.unreachable_from_ep, 1);
        expect_codes(db, &[ORPHAN]);
        assert_ne!(knn(db, &vector(target), 1).unwrap().first(), Some(&target));
        reindex_heals(db);
    });
}

/// D14: stale `dist` on neighbour entries (order kept, prefix flag cleared).
/// NOT detected: neither verifier recomputes edge distances. Search is
/// unaffected (it scores vectors); later shrink decisions read the stored
/// distances.
#[test]
fn d14_stale_edge_distances_undetected() {
    for_each_backend(HNSW_LAYOUT_V2, |_, db| {
        let g = graph(db);
        let src = g.plain_vertex();
        let mut rec = g.out[&(0, src)].clone();
        for e in &mut rec.entries {
            e.dist = e.dist * 10.0 + 5.0;
        }
        rec.clear_diverse_prefix();
        write(db, |tx| put_out(tx, g.idx_id, 0, src, &rec));
        verify(db).unwrap();
        expect_clean(db);
        let (hits, total) = self_recall(db).unwrap();
        assert_eq!(hits, total);
    });
}

/// D15: manifest says layout 1 over v2 records. The v1 verifier and v1 search
/// misread the v2 key space; pinned so a verifier that checks the stored key
/// space against the manifest can be told apart from today's behaviour.
#[test]
fn d15_manifest_layout_mismatch() {
    // v2 records read as v1 rows: the v1 value decoder rejects them.
    for_each_backend(HNSW_LAYOUT_V2, |_, db| {
        set_manifest_layout(db, HNSW_LAYOUT_V1);
        assert_err_contains(verify_base(db), "corrupt value blob");
        expect_codes(db, &[LAYOUT_MISMATCH]);
        assert_err_contains(self_recall(db), "corrupt value blob");
        assert_err_contains(read_index_relation(db), "corrupt value blob");
        // The help text points at `::repair_corrupt`, which would delete these
        // "unreadable" rows; `::reindex` rebuilds them under the default
        // layout (v2) and rewrites the manifest.
        reindex_heals(db);
        assert_eq!(read(db, |tx| handles(tx).2.layout_version), HNSW_LAYOUT_V2);
    });
    // v1 rows read as v2 records.
    for_each_backend(HNSW_LAYOUT_V1, |_, db| {
        set_manifest_layout(db, HNSW_LAYOUT_V2);
        assert_err_contains(verify_base(db), "corrupt HNSW v2 vertex record");
        expect_codes(db, &[LAYOUT_MISMATCH]);
        assert_err_contains(self_recall(db), "corrupt HNSW v2 vertex record");
        assert_err_contains(read_index_relation(db), "corrupt HNSW edge row");
        reindex_heals(db);
    });
}

/// D16: a record under an index key tag no layout defines (here 7; tag 3 is
/// W4 `PENDING`, which the main-line verifier also skips). Invisible to the
/// verifier and to search; a Datalog read of the index relation fails,
/// because the v1 view decodes every unknown tag as an `OUT` key.
#[test]
fn d16_unknown_subspace_record() {
    use crate::data::memcmp::MemCmpEncoder;
    for_each_backend(HNSW_LAYOUT_V2, |_, db| {
        let g = graph(db);
        write(db, |tx| {
            let mut k = g.idx_id.0.to_be_bytes().to_vec();
            k.encode_datavalue(&DataValue::from(7i64));
            k.encode_datavalue(&DataValue::from(1i64));
            tx.store_tx.put(&k, &[0xAB; 4]).unwrap();
        });
        verify_base(db).unwrap();
        expect_codes(db, &[UNKNOWN_SUBSPACE]);
        let (hits, total) = self_recall(db).unwrap();
        assert_eq!(hits, total);
        assert_err_contains(
            read_index_relation(db),
            "corrupt HNSW v2 OUT key: layer 7 > 0",
        );
        reindex_heals(db);
        read_index_relation(db).unwrap();
    });
}

/// D17 (PR #133 review): a `diverse_prefix` neighbour entry whose tuple key
/// is intact (its base row exists) but whose field/sub-index suffix is
/// damaged. The prefix check used to hand it to the vector fetch, which
/// panicked decoding the suffix. Now every entry is checked first: the entry
/// is `undecodable`, its REV row no longer matches a forward edge
/// (`rev_extra`), and the prefix check skips the record.
#[test]
fn d17_damaged_neighbour_entry_suffix() {
    for_each_backend(HNSW_LAYOUT_V2, |name, db| {
        let g = graph(db);
        let ((layer, src), rec) = g
            .out
            .iter()
            .find(|(_, r)| r.diverse_prefix_valid() && r.diverse_prefix > 0)
            .map(|(k, r)| (*k, r.clone()))
            .expect("a record with a diverse prefix");
        let mut rec = rec;
        let e = &mut rec.entries[0];
        e.key_bytes.truncate(e.tuple_key_len as usize);
        e.key_bytes.push(0xEE);
        write(db, |tx| put_out(tx, g.idx_id, layer, src, &rec));
        expect_codes(db, &[UNDECODABLE, REV_EXTRA]);
        let out = sysop_verify(db);
        assert!(
            out.rows[1..]
                .iter()
                .any(|r| r[2] == DataValue::from(UNDECODABLE)
                    && matches!(r[5], DataValue::Bytes(_))
                    && r[6].get_str().unwrap().contains("neighbour entry")),
            "[{name}] {:?}",
            out.rows
        );
        reindex_heals(db);
    });
}

/// D18 (PR #133 review): a key in a layout-v1 index whose leading value is
/// truncated. The v1 pass used the relation scan, whose key decoder panicked.
/// Now a raw visit checks every key, reports it and checks the rest.
#[test]
fn d18_damaged_v1_index_key() {
    for_each_backend(HNSW_LAYOUT_V1, |name, db| {
        let idx_id = read(db, |tx| handles(tx).1.id);
        write(db, |tx| {
            let mut k = idx_id.0.to_be_bytes().to_vec();
            // Number tag, then 2 of the 9 bytes a number needs.
            k.extend_from_slice(&[0x05, 0x7f, 0xff]);
            tx.store_tx.put(&k, &[]).unwrap();
        });
        expect_codes(db, &[UNDECODABLE]);
        let out = sysop_verify(db);
        assert_eq!(summary_stats(&out)["layer0_vertices"], N, "[{name}]");
        reindex_heals(db);
    });
}

/// D19 (PR #133 review): malformed keys under defined tags are damage
/// (`undecodable`, action `reindex`), not data from a newer engine
/// (`unknown_subspace`, action `inspect`): an `OUT` key with no vertex part,
/// a canary-tag key with trailing bytes, and a key whose leading value does
/// not decode.
#[test]
fn d19_malformed_keys_under_defined_tags() {
    use crate::data::memcmp::MemCmpEncoder;
    for variant in ["out_without_vertex", "canary_trailing", "bad_tag_bytes"] {
        for_each_backend(HNSW_LAYOUT_V2, |name, db| {
            let g = graph(db);
            let mut k = g.idx_id.0.to_be_bytes().to_vec();
            match variant {
                "out_without_vertex" => k.encode_datavalue(&DataValue::from(0i64)),
                "canary_trailing" => {
                    k.encode_datavalue(&DataValue::from(1i64));
                    k.encode_datavalue(&DataValue::from(5i64));
                }
                _ => k.extend_from_slice(&[0x05, 0x7f, 0xff]),
            }
            write(db, |tx| tx.store_tx.put(&k, &[0xAB; 4]).unwrap());
            expect_codes(db, &[UNDECODABLE]);
            let out = sysop_verify(db);
            assert_eq!(
                out.rows[0][7],
                DataValue::from("reindex"),
                "[{name} {variant}]"
            );
            reindex_heals(db);
        });
    }
}

/// `checked_key_value_len` accepts exactly what the key decoder can decode
/// without panicking.
#[test]
fn checked_key_value_len_rejects_malformed_encodings() {
    use crate::data::memcmp::{checked_key_value_len, MemCmpEncoder};
    let enc = |v: DataValue| {
        let mut b = vec![];
        b.encode_datavalue(&v);
        b
    };
    for v in [
        DataValue::from(7i64),
        DataValue::from(1.5f64),
        DataValue::from(i64::MAX),
        DataValue::from("héllo, a string longer than one group"),
        DataValue::Bytes(vec![0, 1, 2, 255]),
        DataValue::List(vec![DataValue::from(1i64), DataValue::from("x")]),
        DataValue::Null,
        dv(&[1.0, 2.0]),
    ] {
        let b = enc(v.clone());
        assert_eq!(checked_key_value_len(&b), Some(b.len()), "{v:?}");
        let mut longer = b.clone();
        longer.extend_from_slice(&[0x05]);
        assert_eq!(checked_key_value_len(&longer), Some(b.len()), "{v:?}");
        for cut in 0..b.len() {
            if matches!(v, DataValue::Null) {
                break;
            }
            assert_eq!(checked_key_value_len(&b[..cut]), None, "{v:?} cut at {cut}");
        }
    }
    // Invalid UTF-8 in a string: the decoder would build a `str` from it.
    let mut bad = enc(DataValue::from("abc"));
    bad[1] = 0xC3;
    bad[2] = 0x28;
    assert_eq!(checked_key_value_len(&bad), None);
    let mut as_bytes = bad.clone();
    as_bytes[0] = enc(DataValue::Bytes(vec![]))[0];
    assert_eq!(checked_key_value_len(&as_bytes), Some(as_bytes.len()));
    // Unknown tags and an unknown number subtag.
    assert_eq!(checked_key_value_len(&[0xEE]), None);
    assert_eq!(
        checked_key_value_len(&[0x05, 0, 0, 0, 0, 0, 0, 0, 0, 0x77]),
        None
    );
}

/// The `::hnsw verify` surface: result limit and truncation, options,
/// missing relation or index, access level, mutable and imperative scripts,
/// the Rust method, and the per-call time and memory budgets.
#[test]
fn hnsw_verify_sysop_surface() {
    use crate::data::memcmp::MemCmpEncoder;
    use crate::ScriptRunOptions;
    for_each_backend(HNSW_LAYOUT_V2, |name, db| {
        // Five records under an undefined tag: five error findings.
        let g = graph(db);
        write(db, |tx| {
            for i in 1..=5i64 {
                let mut k = g.idx_id.0.to_be_bytes().to_vec();
                k.encode_datavalue(&DataValue::from(7i64));
                k.encode_datavalue(&DataValue::from(i));
                tx.store_tx.put(&k, &[0xAB; 4]).unwrap();
            }
        });
        let all = sysop_verify(db);
        assert_eq!(all.rows.len(), 6, "[{name}] summary + 5 findings");
        assert!(all.rows[1..]
            .iter()
            .all(|r| r[2] == DataValue::from(UNKNOWN_SUBSPACE)
                && r[1] == DataValue::from("error")
                && r[7] == DataValue::from("inspect")
                && r[0] == DataValue::from("pts:idx")));
        assert_eq!(all.rows[0][7], DataValue::from("inspect"));

        let two = verify_script(db, "::hnsw verify pts:idx { limit: $n }");
        assert!(two.is_err(), "unbound parameter must fail");
        let two = db
            .run_script(
                "::hnsw verify pts:idx { limit: $n }",
                BTreeMap::from([("n".to_string(), DataValue::from(2))]),
                ScriptMutability::Immutable,
            )
            .unwrap();
        assert_eq!(two.rows.len(), 3);
        let stats = summary_stats(&two);
        assert_eq!(stats["findings_total"], 5);
        assert_eq!(stats["findings_returned"], 2);
        assert_eq!(stats["truncated"], true);
        assert!(two.rows[0][6].get_str().unwrap().contains("showing 2 of 5"));

        let zero = verify_script(db, "::hnsw verify pts:idx { limit: 0 }").unwrap();
        assert_eq!(zero.rows.len(), 1);
        assert_eq!(summary_stats(&zero)["errors"], 5);

        // Default limit: 100.
        let dflt = verify_script(db, "::hnsw verify pts:idx").unwrap();
        assert_eq!(summary_stats(&dflt)["limit"], 100);

        // The Rust method returns the same rows (elapsed time aside).
        let via_method = db.verify_hnsw_index("pts", "idx", Some(10000)).unwrap();
        assert_eq!(via_method.headers, all.headers);
        assert_eq!(via_method.rows[1..], all.rows[1..]);

        // A mutable script and an imperative block are read-only too.
        let before = raw_dump(db);
        let m = try_run(
            db,
            "::hnsw verify pts:idx { limit: 10000 }",
            BTreeMap::new(),
        )
        .unwrap();
        assert_eq!(m.rows[1..], all.rows[1..]);
        let imp = verify_script(db, "{::hnsw verify pts:idx { limit: 10000 }}").unwrap();
        assert_eq!(imp.rows[1..], all.rows[1..]);
        assert_eq!(raw_dump(db), before);

        // Bad option, negative limit, missing relation, missing index.
        assert_err_contains(
            verify_script(db, "::hnsw verify pts:idx { deep: true }"),
            "Invalid option",
        );
        assert_err_contains(
            verify_script(db, "::hnsw verify pts:idx { limit: -1 }"),
            "Invalid limit",
        );
        assert_err_contains(
            verify_script(db, "::hnsw verify nope:idx"),
            "Cannot find requested stored relation 'nope'",
        );
        assert_err_contains(
            verify_script(db, "::hnsw verify pts:nope"),
            "Relation 'pts' has no HNSW index named 'nope'",
        );
        run(db, "::index create pts:by_v { v }");
        assert_err_contains(
            verify_script(db, "::hnsw verify pts:by_v"),
            "Relation 'pts' has no HNSW index named 'by_v'",
        );

        // An empty index is clean.
        run(
            db,
            &format!(":create empty {{ id: Int => v: <F32; {DIM}> }}"),
        );
        run(
            db,
            &format!("::hnsw create empty:idx {{ fields: [v], dim: {DIM}, m: 4, ef: 16 }}"),
        );
        let e = verify_script(db, "::hnsw verify empty:idx").unwrap();
        assert_eq!(e.rows.len(), 1);
        assert_eq!(e.rows[0][6], DataValue::from("clean"));
        assert_eq!(summary_stats(&e)["top_layer"], serde_json::Value::Null);

        // Access: allowed wherever reading the index is, refused on hidden.
        run(db, "::access_level read_only pts");
        verify_script(db, "::hnsw verify pts:idx").unwrap();
        run(db, "::access_level hidden pts");
        assert_err_contains(
            verify_script(db, "::hnsw verify pts:idx"),
            "Insufficient access level",
        );
        run(db, "::access_level normal pts");

        let before = raw_dump(db);
        // Budgets: an already-expired per-call timeout (1 ns rounds down to
        // a deadline at the call's start) and a 1-byte memory limit abort it.
        let opts = ScriptRunOptions::new().with_timeout(1e-9);
        let e = db
            .run_script_with_options(
                "::hnsw verify pts:idx",
                BTreeMap::new(),
                ScriptMutability::Immutable,
                opts,
            )
            .unwrap_err();
        assert!(format!("{e:?}").contains("time budget"), "{e:?}");
        let opts = ScriptRunOptions::new().with_mem_limit(1);
        let e = db
            .run_script_with_options(
                "::hnsw verify pts:idx",
                BTreeMap::new(),
                ScriptMutability::Immutable,
                opts,
            )
            .unwrap_err();
        assert!(format!("{e:?}").contains("mem_budget_exceeded"), "{e:?}");
        assert_eq!(raw_dump(db), before);
    });
}

/// Measurement, not a gate: wall time of each verifier pass against a
/// `::reindex` of the same index, on RocksDB when built with it.
/// `MNESTIC_VERIFY_COST_ROWS` (default 20000) rows of 384-d F32, m = 16.
/// Run with `--release --ignored --nocapture`.
#[test]
#[ignore]
fn verify_cost_measurement() {
    use std::time::Instant;
    let n: i64 = std::env::var("MNESTIC_VERIFY_COST_ROWS")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(20_000);
    let dim = 384;
    let fx = backends().pop().unwrap();
    let db = &fx.db;
    run(db, &format!(":create pts {{ id: Int => v: <F32; {dim}> }}"));
    let mut s = 0x2545_F491_4F6C_DD1Du64;
    for start in (0..n).step_by(2000) {
        let rows = (start..(start + 2000).min(n))
            .map(|id| {
                let v: Vec<f32> = (0..dim)
                    .map(|_| {
                        s ^= s << 13;
                        s ^= s >> 7;
                        s ^= s << 17;
                        (s >> 40) as f32 / (1u64 << 24) as f32 - 0.5
                    })
                    .collect();
                DataValue::List(vec![DataValue::from(id), dv(&v)])
            })
            .collect();
        let params = BTreeMap::from([("rows".to_string(), DataValue::List(rows))]);
        try_run(db, "?[id, v] <- $rows :put pts { id => v }", params).unwrap();
    }
    let t = Instant::now();
    run(
        db,
        &format!(
            "::hnsw create pts:idx {{ fields: [v], dim: {dim}, m: 16, dtype: F32, \
             distance: Cosine, ef_construction: 64 }}"
        ),
    );
    let build = t.elapsed();
    let t = Instant::now();
    let base = verify_base(db).unwrap();
    let t_base = t.elapsed();
    let t = Instant::now();
    let supp = verify_supp(db).unwrap();
    let t_supp = t.elapsed();
    let t = Instant::now();
    run(db, "::reindex pts");
    let t_reindex = t.elapsed();
    eprintln!(
        "[cost {} n={n} dim={dim}] build {build:?}, reindex {t_reindex:?}, \
         base verify {t_base:?} ({} OUT edges, top {:?}), supplementary {t_supp:?} \
         ({} OUT records, {} edges, {} hashes)",
        fx.name,
        base.total_out_edges,
        base.top_level,
        supp.out_records,
        supp.edges_checked,
        supp.hashes_checked
    );
}

/// Measurement, not a gate: how often a bulk build (`::reindex`, or
/// `::hnsw create` over existing rows) leaves layer-0 vertices unreachable
/// from the entry point, which search can then never return. The incremental
/// path (`setup`) never does. Observed on 2026-12-06: 8/100 rebuilds at m = 4
/// (9 rows unreturnable in total), 0/100 at m = 8.
#[test]
#[ignore]
fn bulk_build_reachability_rate() {
    let (mut bad, mut missed) = (0, 0);
    for _ in 0..100 {
        let db = DbInstance::new("mem", "", "").unwrap();
        setup(&db, HNSW_LAYOUT_V2);
        let r0 = verify(&db).unwrap();
        assert_eq!(r0.unreachable_from_ep, 0);
        run(&db, "::reindex pts");
        let r1 = verify(&db).unwrap();
        if r1.unreachable_from_ep > 0 {
            bad += 1;
            let (hits, total) = self_recall(&db).unwrap();
            missed += total - hits;
        }
    }
    eprintln!(
        "[probe] reindex runs with unreachable vertices: {bad}/100, self-recall misses {missed}"
    );
    let mut bad2 = 0;
    for _ in 0..100 {
        let db = DbInstance::new("mem", "", "").unwrap();
        run(&db, ":create pts { id: Int => v: <F32; 8> }");
        let rows: Vec<(i64, Vec<f32>)> = (0..N).map(|id| (id, vector(id))).collect();
        put_rows(&db, &rows).unwrap();
        run(&db, "::hnsw create pts:idx { fields: [v], dim: 8, m: 8, dtype: F32, distance: Cosine, ef_construction: 32 }");
        if verify(&db).unwrap().unreachable_from_ep > 0 {
            bad2 += 1;
        }
    }
    eprintln!("[probe] m=8 cosine bulk create runs with unreachable vertices: {bad2}/100");
}

// ------------------------------------------------- deferred maintenance (W4)

/// `pts` with a deferred index (`pending_cap`), automatic upkeep off: `N`
/// rows drained into the graph, then 8 more rows (`N..N+8`) left pending.
fn setup_deferred(db: &DbInstance, pending_cap: u32) {
    db.set_hnsw_deferred_upkeep(false);
    run(db, &format!(":create pts {{ id: Int => v: <F32; {DIM}> }}"));
    run(
        db,
        &format!(
            "::hnsw create pts:idx {{ fields: [v], dim: {DIM}, m: 4, dtype: F32, \
             distance: L2, ef_construction: 32, deferred_maintenance: true, \
             pending_cap: {pending_cap} }}"
        ),
    );
    let rows: Vec<(i64, Vec<f32>)> = (0..N).map(|id| (id, vector(id))).collect();
    for chunk in rows.chunks(8) {
        put_rows(db, chunk).unwrap();
    }
    db.drain_hnsw_pending(None).unwrap();
    let more: Vec<(i64, Vec<f32>)> = (N..N + 8).map(|id| (id, vector(id))).collect();
    put_rows(db, &more).unwrap();
}

fn for_each_deferred_backend(pending_cap: u32, case: impl Fn(&str, &DbInstance)) {
    for fx in backends() {
        setup_deferred(&fx.db, pending_cap);
        case(fx.name, &fx.db);
    }
}

/// Write `PENDING(id)` directly, holding `v` as the row's only vector.
fn put_pending(db: &DbInstance, id: i64, v: &[f32]) {
    write(db, |tx| {
        let (_, idx, manifest, _) = handles(tx);
        let rec = layout_v2::V2PendingRecord {
            commit_tt: 0,
            entries: vec![layout_v2::V2PendingEntry {
                field: 1,
                sub_idx: -1,
                vec: Vector::F32(ndarray::Array1::from_vec(v.to_vec())),
            }],
        };
        let key = layout_v2::encode_pending_key(idx.id, &[DataValue::from(id)]);
        let val = rec.encode(manifest.dtype, manifest.vec_dim).unwrap();
        tx.store_tx.put(&key, &val).unwrap();
    });
}

/// P0: a healthy deferred index with pending rows verifies clean; pending
/// rows are not missing vertices, and the summary counts them.
#[test]
fn p0_deferred_index_with_pending_rows_verifies_clean() {
    for_each_deferred_backend(64, |_, db| {
        let rep = verify(db).unwrap();
        assert_eq!((rep.layer0_vertices, rep.pending_records), (N as usize, 8));
        let out = expect_clean(db);
        let stats = summary_stats(&out);
        assert_eq!(stats["pending_records"], 8);
        assert_eq!(stats["layer0_vertices"], N);
        assert_eq!(stats["base_rows_checked"], N + 8);
    });
}

/// P1: a row both in the graph and in PENDING.
#[test]
fn p1_pending_record_for_a_graph_row() {
    for_each_deferred_backend(64, |_, db| {
        put_pending(db, 3, &vector(3));
        expect_codes(db, &[PENDING_IN_GRAPH]);
    });
}

/// P2: a PENDING record whose vector differs from its base row's.
#[test]
fn p2_pending_record_stale() {
    for_each_deferred_backend(64, |_, db| {
        put_pending(db, N + 1, &vector(9999));
        expect_codes(db, &[PENDING_STALE]);
    });
}

/// P3: a PENDING record whose base row is gone (bulk delete skips index
/// maintenance).
#[test]
fn p3_pending_record_without_row() {
    for_each_deferred_backend(64, |_, db| {
        import_delete(db, &[N + 2]);
        expect_codes(db, &[PENDING_WITHOUT_ROW]);
    });
}

/// P4: a PENDING value that does not decode.
#[test]
fn p4_undecodable_pending_record() {
    for_each_deferred_backend(64, |_, db| {
        write(db, |tx| {
            let (_, idx, _, _) = handles(tx);
            let key = layout_v2::encode_pending_key(idx.id, &[DataValue::from(N + 3)]);
            tx.store_tx.put(&key, &[0x02, 0x01, 0x00]).unwrap();
        });
        expect_codes(db, &[UNDECODABLE]);
    });
}

/// P5: a PENDING record on an index without deferred maintenance.
#[test]
fn p5_pending_record_on_a_synchronous_index() {
    for_each_backend(HNSW_LAYOUT_V2, |_, db| {
        put_pending(db, 3, &vector(3));
        expect_codes(db, &[PENDING_UNEXPECTED]);
    });
}

/// P6: more PENDING records than `pending_cap` (a warning: results stay
/// right, searches scan more).
#[test]
fn p6_pending_over_cap() {
    for_each_deferred_backend(8, |_, db| {
        let v = vector(N + 100);
        import_put(db, &[(N + 100, v.clone())]);
        put_pending(db, N + 100, &v);
        expect_codes(db, &[PENDING_OVER_CAP]);
        let out = sysop_verify(db);
        assert_eq!(summary_stats(&out)["status"], "warnings");
    });
}

mod panics;
mod workloads;
