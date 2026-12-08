/*
 * Copyright 2026, The Mnestic Authors.
 *
 * This Source Code Form is subject to the terms of the Mozilla Public License, v. 2.0.
 * If a copy of the MPL was not distributed with this file,
 * You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! Damaged index bytes never panic a user operation.
//!
//! Each damage class from the parent corpus whose bytes the memcmp key
//! decoder cannot decode (D10, D16-D19, P4 and their relatives) is applied to
//! a fresh index, then every user-reachable operation runs once: search
//! (plain, filtered, hybrid), `:put` and `:rm` maintenance, the deferred
//! drain, a Datalog read of the index relation, export, backup, `::hnsw
//! verify`, `::index drop`, `::remove` and `::reindex`. An operation may
//! succeed or fail; it must not panic, and an error caused by undecodable
//! index bytes names the index and the repair (`::hnsw verify`, then
//! `::reindex`). `::reindex` heals every class.

use super::*;
use crate::data::memcmp::MemCmpEncoder;
use crate::data::tuple::TupleT;
use crate::runtime::hybrid::{HybridSearch, MmrParams};
use std::panic::{catch_unwind, AssertUnwindSafe};

/// A number tag followed by 2 of the 9 bytes a number needs.
const TRUNCATED_NUM: [u8; 3] = [0x05, 0x7f, 0xff];

#[derive(Clone, Copy, PartialEq, Debug)]
enum Setup {
    V1,
    V2,
    Deferred,
}

/// Rows a damage case points the operations at: `src` owns the damaged
/// record (or a record next to the damage), `target` is a neighbour of it.
#[derive(Clone, Copy, Debug)]
struct Ctx {
    src: i64,
    target: i64,
}

type Damage = fn(&DbInstance) -> Ctx;

fn idx_id(db: &DbInstance) -> RelationId {
    read(db, |tx| handles(tx).1.id)
}

fn key_with(db: &DbInstance, parts: &[DataValue], raw_tail: &[u8]) -> Vec<u8> {
    let mut k = idx_id(db).0.to_be_bytes().to_vec();
    for p in parts {
        k.encode_datavalue(p);
    }
    k.extend_from_slice(raw_tail);
    k
}

fn put_raw(db: &DbInstance, k: &[u8], v: &[u8]) {
    write(db, |tx| tx.store_tx.put(k, v).unwrap());
}

/// Rewrite entry 0 of the layer-0 record of a plain vertex.
fn damage_entry(db: &DbInstance, f: impl Fn(&mut V2NeighbourEntry)) -> Ctx {
    let g = graph(db);
    let src = g.plain_vertex();
    let mut rec = g.out[&(0, src)].clone();
    let target = id_of(&rec.entries[0].key_bytes);
    f(&mut rec.entries[0]);
    write(db, |tx| put_out(tx, g.idx_id, 0, src, &rec));
    Ctx { src, target }
}

fn plain_ctx(db: &DbInstance) -> Ctx {
    let g = graph(db);
    let src = g.plain_vertex();
    let target = id_of(&g.out[&(0, src)].entries[0].key_bytes);
    Ctx { src, target }
}

fn int_tail() -> Vec<u8> {
    let mut t = vec![];
    t.encode_datavalue(&DataValue::from(1i64));
    t.encode_datavalue(&DataValue::from(-1i64));
    t
}

/// D17: tuple key intact, field/sub-index suffix replaced by an unknown tag.
fn entry_suffix(db: &DbInstance) -> Ctx {
    damage_entry(db, |e| {
        e.key_bytes.truncate(e.tuple_key_len as usize);
        e.key_bytes.push(0xEE);
    })
}

/// Tuple key bytes truncated mid-number, suffix intact.
fn entry_tuple(db: &DbInstance) -> Ctx {
    damage_entry(db, |e| {
        e.key_bytes = TRUNCATED_NUM.to_vec();
        e.tuple_key_len = TRUNCATED_NUM.len() as u16;
        e.key_bytes.extend(int_tail());
    })
}

/// Tuple key is a string value with a broken group encoding.
fn entry_tuple_str(db: &DbInstance) -> Ctx {
    damage_entry(db, |e| {
        e.key_bytes = vec![0x06, 0x41, 0x42];
        e.tuple_key_len = 3;
        e.key_bytes.extend(int_tail());
    })
}

/// `tuple_key_len` points inside the tuple key's number encoding.
fn entry_tlen(db: &DbInstance) -> Ctx {
    damage_entry(db, |e| e.tuple_key_len = 4)
}

/// An `OUT` key whose vertex part is a truncated number; the value is a
/// healthy record copied from a real vertex.
fn out_key_vertex(db: &DbInstance) -> Ctx {
    let g = graph(db);
    let ctx = plain_ctx(db);
    let val = g.out[&(0, ctx.src)].encode().unwrap();
    put_raw(
        db,
        &key_with(db, &[DataValue::from(0i64)], &TRUNCATED_NUM),
        &val,
    );
    ctx
}

/// D19: an `OUT` key with no vertex part.
fn out_key_no_vertex(db: &DbInstance) -> Ctx {
    let ctx = plain_ctx(db);
    put_raw(db, &key_with(db, &[DataValue::from(0i64)], &[]), &[0xAB; 4]);
    ctx
}

/// D19: a canary-tag key with trailing bytes.
fn canary_trailing(db: &DbInstance) -> Ctx {
    let ctx = plain_ctx(db);
    let k = key_with(db, &[DataValue::from(1i64), DataValue::from(5i64)], &[]);
    put_raw(db, &k, &[0xAB; 4]);
    ctx
}

/// D19: a key whose leading value does not decode.
fn bad_tag_bytes(db: &DbInstance) -> Ctx {
    let ctx = plain_ctx(db);
    put_raw(db, &key_with(db, &[], &TRUNCATED_NUM), &[0xAB; 4]);
    ctx
}

/// D16: a record under an undefined subspace tag.
fn unknown_subspace(db: &DbInstance) -> Ctx {
    let ctx = plain_ctx(db);
    let k = key_with(db, &[DataValue::from(7i64), DataValue::from(1i64)], &[]);
    put_raw(db, &k, &[0xAB; 4]);
    ctx
}

/// D10: a truncated `REV` key.
fn rev_truncated(db: &DbInstance) -> Ctx {
    let ctx = plain_ctx(db);
    let mut k = encode_rev_key_raw(idx_id(db), 0, &ck(1), &ck(2));
    k.truncate(k.len() - 3);
    put_raw(db, &k, &[]);
    ctx
}

/// A `REV` key whose destination is a truncated number.
fn rev_dst(db: &DbInstance) -> Ctx {
    let ctx = plain_ctx(db);
    let k = key_with(
        db,
        &[DataValue::from(2i64), DataValue::from(0i64)],
        &TRUNCATED_NUM,
    );
    put_raw(db, &k, &[]);
    ctx
}

/// A `REV` key for a real edge of `src` whose source part is damaged.
fn rev_src(db: &DbInstance) -> Ctx {
    let ctx = plain_ctx(db);
    let mut k = encode_rev_key_raw(idx_id(db), 0, &ck(ctx.target), &[]);
    k.extend_from_slice(&TRUNCATED_NUM);
    put_raw(db, &k, &[]);
    ctx
}

/// A canary whose header is valid and whose entry-point key is not.
fn canary_ep(db: &DbInstance) -> Ctx {
    let ctx = plain_ctx(db);
    let g = graph(db);
    let c = V2CanaryRecord {
        top_level: g.canary.unwrap().top_level,
        ep_key_bytes: TRUNCATED_NUM.to_vec(),
    };
    put_raw(db, &encode_canary_key(g.idx_id), &c.encode().unwrap());
    ctx
}

/// P4: an undecodable `PENDING` value.
fn pending_value(db: &DbInstance) -> Ctx {
    let ctx = plain_ctx(db);
    let k = layout_v2::encode_pending_key(idx_id(db), &[DataValue::from(N + 3)]);
    put_raw(db, &k, &[0x02, 0x01, 0x00]);
    ctx
}

/// A `PENDING` key whose tuple key is a truncated number; the value is the
/// healthy record of a real pending row.
fn pending_key(db: &DbInstance) -> Ctx {
    let ctx = plain_ctx(db);
    let id = idx_id(db);
    let good = layout_v2::encode_pending_key(id, &[DataValue::from(N + 3)]);
    let val = read(db, |tx| tx.store_tx.get(&good, false).unwrap()).unwrap();
    let k = key_with(db, &[DataValue::from(3i64)], &TRUNCATED_NUM);
    put_raw(db, &k, &val);
    ctx
}

/// The raw layout-v1 edge keys `(key, value, decoded)` on layer 0.
fn v1_edges(db: &DbInstance) -> Vec<(Vec<u8>, Vec<u8>, Vec<DataValue>)> {
    read(db, |tx| {
        let idx = handles(tx).1;
        let lo = vec![DataValue::from(0i64)].encode_as_key(idx.id);
        let hi = vec![DataValue::from(1i64)].encode_as_key(idx.id);
        tx.store_tx
            .range_scan(&lo, &hi)
            .map(|r| {
                let (k, v) = r.unwrap();
                let t = crate::data::tuple::decode_tuple_from_key(&k, 8);
                (k, v, t)
            })
            .filter(|(_, _, t)| t[1] != t[4])
            .collect()
    })
}

/// D18: a v1 key whose leading value is truncated.
fn v1_leading(db: &DbInstance) -> Ctx {
    let (_, _, t) = v1_edges(db).swap_remove(0);
    put_raw(db, &key_with(db, &[], &TRUNCATED_NUM), &[]);
    Ctx {
        src: t[1].get_int().unwrap(),
        target: t[4].get_int().unwrap(),
    }
}

/// A v1 layer-0 key whose source vertex is a truncated number.
fn v1_from(db: &DbInstance) -> Ctx {
    let (_, v, t) = v1_edges(db).swap_remove(0);
    put_raw(
        db,
        &key_with(db, &[DataValue::from(0i64)], &TRUNCATED_NUM),
        &v,
    );
    Ctx {
        src: t[1].get_int().unwrap(),
        target: t[4].get_int().unwrap(),
    }
}

/// A real v1 edge key whose destination sub-index is replaced by an unknown
/// tag (the v1 analogue of D17).
fn v1_to(db: &DbInstance) -> Ctx {
    let (k, v, t) = v1_edges(db).swap_remove(0);
    let mut bad = k.clone();
    // The encoded sub-index (-1) is a number: tag + 9 bytes.
    bad.truncate(bad.len() - 10);
    bad.push(0xEE);
    put_raw(db, &bad, &v);
    Ctx {
        src: t[1].get_int().unwrap(),
        target: t[4].get_int().unwrap(),
    }
}

type Op = fn(&DbInstance, Ctx) -> std::result::Result<(), String>;

fn knn_with(db: &DbInstance, q: &[f32], extra: &str) -> std::result::Result<(), String> {
    let params = BTreeMap::from([("q".to_string(), dv(q))]);
    try_run(
        db,
        &format!("?[id] := ~pts:idx{{id | query: $q, k: 10, ef: {EF}{extra}}}"),
        params,
    )
    .map(|_| ())
}

fn op_search(db: &DbInstance, _: Ctx) -> std::result::Result<(), String> {
    for id in 0..N {
        knn_with(db, &vector(id), "")?;
    }
    Ok(())
}

fn op_search_filter(db: &DbInstance, _: Ctx) -> std::result::Result<(), String> {
    for id in 0..N {
        knn_with(db, &vector(id), ", filter: id >= 0")?;
    }
    Ok(())
}

fn op_hybrid(db: &DbInstance, _: Ctx) -> std::result::Result<(), String> {
    for id in 0..N {
        let q = HybridSearch {
            relation: "pts".into(),
            vector_index: Some("idx".into()),
            query_vector: vector(id),
            vector_k: 10,
            ef: EF,
            mmr: Some(MmrParams {
                lambda: 0.5,
                k: 5,
                embedding_col: "v".into(),
            }),
            ..Default::default()
        };
        db.hybrid_search(&q).map_err(|e| format!("{e:?}"))?;
    }
    Ok(())
}

/// A new row right next to `src`, so the insert links to it.
fn op_put_near(db: &DbInstance, c: Ctx) -> std::result::Result<(), String> {
    let mut v = vector(c.src);
    v[0] += 1e-3;
    put_rows(db, &[(N + 20, v)])
}

fn op_put_update(db: &DbInstance, c: Ctx) -> std::result::Result<(), String> {
    put_rows(db, &[(c.src, vector(N + 21))])
}

fn op_rm_src(db: &DbInstance, c: Ctx) -> std::result::Result<(), String> {
    rm_row(db, c.src)
}

fn op_rm_target(db: &DbInstance, c: Ctx) -> std::result::Result<(), String> {
    rm_row(db, c.target)
}

fn op_rm_all(db: &DbInstance, _: Ctx) -> std::result::Result<(), String> {
    try_run(db, "?[id] := *pts{id} :rm pts {id}", BTreeMap::new()).map(|_| ())
}

fn op_drain(db: &DbInstance, _: Ctx) -> std::result::Result<(), String> {
    db.drain_hnsw_pending(None)
        .map(|_| ())
        .map_err(|e| format!("{e:?}"))
}

fn op_read_index(db: &DbInstance, _: Ctx) -> std::result::Result<(), String> {
    read_index_relation(db).map(|_| ())
}

fn op_export_index(db: &DbInstance, _: Ctx) -> std::result::Result<(), String> {
    db.export_relations(["pts:idx"].into_iter())
        .map(|_| ())
        .map_err(|e| format!("{e:?}"))
}

fn op_export_base(db: &DbInstance, _: Ctx) -> std::result::Result<(), String> {
    db.export_relations(["pts"].into_iter())
        .map(|_| ())
        .map_err(|e| format!("{e:?}"))
}

fn op_backup(db: &DbInstance, _: Ctx) -> std::result::Result<(), String> {
    let dir = tempfile::tempdir().unwrap();
    db.backup_db(dir.path().join("backup.db").to_str().unwrap())
        .map_err(|e| format!("{e:?}"))
}

fn op_verify(db: &DbInstance, _: Ctx) -> std::result::Result<(), String> {
    verify_script(db, "::hnsw verify pts:idx").map(|_| ())
}

fn op_index_drop(db: &DbInstance, _: Ctx) -> std::result::Result<(), String> {
    try_run(db, "::index drop pts:idx", BTreeMap::new()).map(|_| ())
}

/// `::remove` refuses a relation with indexes: drop the index first.
fn op_remove(db: &DbInstance, _: Ctx) -> std::result::Result<(), String> {
    try_run(db, "::index drop pts:idx", BTreeMap::new())?;
    try_run(db, "::remove pts", BTreeMap::new()).map(|_| ())
}

/// `::reindex` must succeed and leave a searchable, error-free index.
fn op_reindex(db: &DbInstance, _: Ctx) -> std::result::Result<(), String> {
    reindex_heals(db);
    Ok(())
}

fn ops() -> Vec<(&'static str, Op)> {
    vec![
        ("search", op_search),
        ("search_filter", op_search_filter),
        ("hybrid", op_hybrid),
        ("put_near", op_put_near),
        ("put_update", op_put_update),
        ("rm_src", op_rm_src),
        ("rm_target", op_rm_target),
        ("rm_all", op_rm_all),
        ("drain", op_drain),
        ("read_index", op_read_index),
        ("export_index", op_export_index),
        ("export_base", op_export_base),
        ("backup", op_backup),
        ("verify", op_verify),
        ("index_drop", op_index_drop),
        ("remove", op_remove),
        ("reindex", op_reindex),
    ]
}

fn fresh(backend: usize, setup: Setup) -> Fixture {
    let fx = backends().swap_remove(backend);
    match setup {
        Setup::V1 => super::setup(&fx.db, HNSW_LAYOUT_V1),
        Setup::V2 => super::setup(&fx.db, HNSW_LAYOUT_V2),
        Setup::Deferred => setup_deferred(&fx.db, 64),
    }
    fx
}

#[derive(Debug, Clone, PartialEq)]
enum Outcome {
    Ok,
    Err(String),
    Panic(String),
}

impl Outcome {
    fn short(&self) -> &'static str {
        match self {
            Outcome::Ok => "ok",
            Outcome::Err(_) => "err",
            Outcome::Panic(_) => "PANIC",
        }
    }
}

fn panic_text(p: Box<dyn std::any::Any + Send>) -> String {
    p.downcast_ref::<String>()
        .cloned()
        .or_else(|| p.downcast_ref::<&str>().map(|s| s.to_string()))
        .unwrap_or_default()
}

fn probe(backend: usize, setup: Setup, damage: Damage, op: Op) -> (String, Outcome) {
    let fx = fresh(backend, setup);
    let name = fx.name.to_string();
    let db = &fx.db;
    let outcome = match catch_unwind(AssertUnwindSafe(|| {
        let ctx = damage(db);
        op(db, ctx)
    })) {
        Ok(Ok(())) => Outcome::Ok,
        Ok(Err(e)) => Outcome::Err(flat(&e)),
        Err(p) => Outcome::Panic(panic_text(p)),
    };
    (name, outcome)
}

/// Errors that come from undecodable index bytes name the index and the
/// repair.
fn is_damage_error(e: &str) -> bool {
    e.contains("undecodable") || e.contains("damaged")
}

fn check_guidance(e: &str) -> std::result::Result<(), String> {
    if !is_damage_error(e) {
        return Ok(());
    }
    for needle in ["pts:idx", "::hnsw verify pts:idx", "::reindex pts"] {
        if !e.contains(needle) {
            return Err(format!("missing {needle:?} in {e}"));
        }
    }
    Ok(())
}

/// Every operation on every backend after `damage`: no panic, damage errors
/// carry the repair guidance, and `::reindex` heals. Prints the outcomes.
fn check_damage(dname: &str, setup: Setup, damage: Damage) {
    let n_backends = backends().len();
    let dkey = format!("{dname} ({setup:?})");
    let mut table: BTreeMap<(String, &str), Vec<String>> = BTreeMap::new();
    let mut failures = vec![];
    for (oname, op) in ops() {
        for b in 0..n_backends {
            let (bname, outcome) = probe(b, setup, damage, op);
            table
                .entry((oname.to_string(), outcome.short()))
                .or_default()
                .push(bname.clone());
            match &outcome {
                Outcome::Panic(p) => {
                    failures.push(format!("[{dkey} / {oname} / {bname}] panic: {p}"))
                }
                Outcome::Err(e) => {
                    if b == 0 {
                        let cut: String = e.chars().take(160).collect();
                        eprintln!("[damage-err] {dkey} / {oname}: {cut}");
                    }
                    if oname == "reindex" {
                        failures.push(format!("[{dkey} / reindex / {bname}] {e}"));
                    }
                    if let Err(m) = check_guidance(e) {
                        failures.push(format!("[{dkey} / {oname} / {bname}] {m}"));
                    }
                }
                Outcome::Ok => {}
            }
        }
    }
    for ((o, s), b) in &table {
        eprintln!("[damage-table] {dkey:<30} {o:<14} {s:<5} {}", b.join(","));
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

/// One test per damage class. The comment names what panicked before the
/// checked decoding (mnestic 0.21.0).
macro_rules! damage_tests {
    ($($(#[$doc:meta])* $test:ident: $setup:ident, $damage:ident;)*) => {
        $(
            $(#[$doc])*
            #[test]
            fn $test() {
                check_damage(stringify!($damage), Setup::$setup, $damage);
            }
        )*
    };
}

damage_tests! {
    /// Panicked: search (plain, filtered, hybrid), `:put`, `:rm`, index read, export.
    v2_entry_suffix: V2, entry_suffix;
    /// Panicked: `:put` of the row, `:rm`, index read, export.
    v2_entry_tuple: V2, entry_tuple;
    /// Panicked: `:put` of the row, `:rm`, index read, export.
    v2_entry_tuple_str: V2, entry_tuple_str;
    /// No panic before (search failed as a missing row).
    v2_entry_tlen: V2, entry_tlen;
    /// Panicked: index read, export.
    v2_out_key_vertex: V2, out_key_vertex;
    /// No panic before (D19).
    v2_out_key_no_vertex: V2, out_key_no_vertex;
    /// No panic before (D19).
    v2_canary_trailing: V2, canary_trailing;
    /// Panicked: `:rm` of every row, index read, export (D19).
    v2_bad_tag_bytes: V2, bad_tag_bytes;
    /// No panic before (D16).
    v2_unknown_subspace: V2, unknown_subspace;
    /// Panicked: `:rm` of every row (D10).
    v2_rev_truncated: V2, rev_truncated;
    /// No panic before.
    v2_rev_dst: V2, rev_dst;
    /// Panicked: `:rm` of the edge's destination.
    v2_rev_src: V2, rev_src;
    /// Panicked: index read, export.
    v2_canary_ep: V2, canary_ep;
    /// Panicked: search, drain, `:put` of the row, `:rm`, index read, export.
    deferred_entry_suffix: Deferred, entry_suffix;
    /// Panicked: `:put` of the row, `:rm`, index read, export.
    deferred_entry_tuple: Deferred, entry_tuple;
    /// Panicked: index read, export.
    deferred_out_key_vertex: Deferred, out_key_vertex;
    /// Panicked: `:rm` of every row, index read, export.
    deferred_bad_tag_bytes: Deferred, bad_tag_bytes;
    /// No panic before (P4).
    deferred_pending_value: Deferred, pending_value;
    /// Panicked: search (plain, filtered, hybrid), drain.
    deferred_pending_key: Deferred, pending_key;
    /// Panicked: `:rm` of every row, index read, export (D18).
    v1_leading_value: V1, v1_leading;
    /// Panicked: `:rm` of every row, index read, export.
    v1_damaged_source: V1, v1_from;
    /// Panicked: `:put` of the row, `:rm`, index read, export.
    v1_damaged_destination: V1, v1_to;
}

/// Search latency on a healthy index, for checking that the decode checks
/// cost nothing measurable: RocksDB, 40,000 rows of 384-dim `F32` (layout
/// v2, `m: 16`, Cosine), 2,000 queries at `k: 10, ef: 64` after 300 warm-up
/// queries, three rounds. The index is built once into
/// `MNESTIC_SEARCH_BENCH_DIR` and reused, so runs before and after a change
/// search the same graph; the result checksum must match between them.
///
/// `MNESTIC_SEARCH_BENCH_DIR=/path cargo test --release -p mnestic --lib
/// --features storage-rocksdb search_latency_measurement -- --ignored
/// --nocapture`
#[cfg(feature = "storage-rocksdb")]
#[test]
#[ignore = "measurement; needs MNESTIC_SEARCH_BENCH_DIR"]
fn search_latency_measurement() {
    use std::hash::{Hash, Hasher};
    use std::time::Instant;
    let dir = std::env::var("MNESTIC_SEARCH_BENCH_DIR").expect("MNESTIC_SEARCH_BENCH_DIR");
    let n: i64 = 40_000;
    let dim = 384;
    let mut s = 0x2545_F491_4F6C_DD1Du64;
    let mut next = move || {
        s ^= s << 13;
        s ^= s >> 7;
        s ^= s << 17;
        (s >> 40) as f32 / (1u64 << 24) as f32 - 0.5
    };
    let db = DbInstance::new("rocksdb", &dir, "").unwrap();
    if try_run(
        &db,
        &format!(":create pts {{ id: Int => v: <F32; {dim}> }}"),
        BTreeMap::new(),
    )
    .is_ok()
    {
        for start in (0..n).step_by(2000) {
            let rows = (start..(start + 2000).min(n))
                .map(|id| {
                    let v: Vec<f32> = (0..dim).map(|_| next()).collect();
                    DataValue::List(vec![DataValue::from(id), dv(&v)])
                })
                .collect();
            let params = BTreeMap::from([("rows".to_string(), DataValue::List(rows))]);
            try_run(&db, "?[id, v] <- $rows :put pts { id => v }", params).unwrap();
        }
        run(
            &db,
            &format!(
                "::hnsw create pts:idx {{ fields: [v], dim: {dim}, m: 16, dtype: F32, \
                 distance: Cosine, ef_construction: 64, layout: 2 }}"
            ),
        );
    }
    let mut q = 0x9E37_79B9_7F4A_7C15u64;
    let queries: Vec<DataValue> = (0..2300)
        .map(|_| {
            let v: Vec<f32> = (0..dim)
                .map(|_| {
                    q ^= q << 13;
                    q ^= q >> 7;
                    q ^= q << 17;
                    (q >> 40) as f32 / (1u64 << 24) as f32 - 0.5
                })
                .collect();
            dv(&v)
        })
        .collect();
    let script = "?[id] := ~pts:idx{id | query: $q, k: 10, ef: 64}";
    for round in 0..3 {
        let mut lat = Vec::with_capacity(2000);
        let mut h = std::collections::hash_map::DefaultHasher::new();
        for (i, qv) in queries.iter().enumerate() {
            let params = BTreeMap::from([("q".to_string(), qv.clone())]);
            let t = Instant::now();
            let rows = try_run(&db, script, params).unwrap();
            let el = t.elapsed();
            if i >= 300 {
                lat.push(el.as_nanos() as u64);
                for r in &rows.rows {
                    r[0].get_int().hash(&mut h);
                }
            }
        }
        lat.sort_unstable();
        let pct = |p: f64| lat[((lat.len() as f64 * p) as usize).min(lat.len() - 1)] as f64 / 1e3;
        let mean = lat.iter().sum::<u64>() as f64 / lat.len() as f64 / 1e3;
        eprintln!(
            "[search-latency] round {round}: p50 {:.1} us, p99 {:.1} us, mean {mean:.1} us, results {:016x}",
            pct(0.50),
            pct(0.99),
            h.finish()
        );
    }
}

/// What the decode checks cost a search, measured as work rather than wall
/// time (which a loaded machine makes too noisy for a few-percent effect):
/// the index of `search_latency_measurement` (build it with that test
/// first), 300 queries at `k: 10, ef: 64` with engine counters on, then the
/// per-call cost of the two checks the search path gained, on the keys the
/// index actually stores. `check_neighbour_key` runs once per neighbour
/// vector fetched; the checked field/sub-index decode replaces an unchecked
/// one at the same place.
#[cfg(all(feature = "storage-rocksdb", feature = "test-hooks"))]
#[test]
#[ignore = "measurement; needs MNESTIC_SEARCH_BENCH_DIR with the built index"]
fn neighbour_check_cost_measurement() {
    use crate::counters::imp as counters;
    use std::hint::black_box;
    use std::time::Instant;
    let dir = std::env::var("MNESTIC_SEARCH_BENCH_DIR").expect("MNESTIC_SEARCH_BENCH_DIR");
    let db = DbInstance::new("rocksdb", &dir, "").unwrap();
    let dim = 384;
    let mut q = 0x9E37_79B9_7F4A_7C15u64;
    let script = "?[id] := ~pts:idx{id | query: $q, k: 10, ef: 64}";
    let queries = 300u64;
    counters::reset(true);
    let t = Instant::now();
    for _ in 0..queries {
        let v: Vec<f32> = (0..dim)
            .map(|_| {
                q ^= q << 13;
                q ^= q >> 7;
                q ^= q << 17;
                (q >> 40) as f32 / (1u64 << 24) as f32 - 0.5
            })
            .collect();
        let params = BTreeMap::from([("q".to_string(), dv(&v))]);
        try_run(&db, script, params).unwrap();
    }
    let wall = t.elapsed().as_nanos() as f64 / queries as f64;
    let snap = counters::snapshot();
    counters::stop();
    let per_q = |label: &str| *snap.get(label).unwrap_or(&0) as f64 / queries as f64;
    let fetched = per_q("hnsw.vec_fetch_keys");
    eprintln!(
        "[check-cost] per query: {:.0} records expanded, {:.0} neighbour vectors fetched, wall {:.0} us",
        per_q("hnsw.adj_scan"),
        fetched,
        wall / 1e3
    );
    // The entries the index stores: every neighbour key of every layer-0 record.
    let keys: Vec<(Vec<u8>, u16)> = read(&db, |tx| {
        let (_, idx, _, _) = handles(tx);
        let (lo, hi) = encode_out_range_bounds(idx.id);
        let mut keys = vec![];
        tx.idx_range_visit(&idx, &lo, &hi, &mut |_, v| {
            for e in V2VertexRecord::decode(v)?.entries {
                keys.push((e.key_bytes, e.tuple_key_len));
            }
            Ok(keys.len() < 200_000)
        })
        .unwrap();
        keys
    });
    let reps = 20;
    let t = Instant::now();
    for _ in 0..reps {
        for (k, tlen) in &keys {
            black_box(layout_v2::check_neighbour_key(black_box(k), *tlen)).unwrap();
        }
    }
    let check_ns = t.elapsed().as_nanos() as f64 / (reps * keys.len()) as f64;
    let t = Instant::now();
    for _ in 0..reps {
        for (k, tlen) in &keys {
            black_box(layout_v2::decode_field_and_sub(black_box(
                &k[*tlen as usize..],
            )))
            .unwrap();
        }
    }
    let checked_ns = t.elapsed().as_nanos() as f64 / (reps * keys.len()) as f64;
    let t = Instant::now();
    for _ in 0..reps {
        for (k, tlen) in &keys {
            let tail = black_box(&k[*tlen as usize..]);
            let (f, rest) = DataValue::decode_from_key(tail);
            let (s, _) = DataValue::decode_from_key(rest);
            black_box((f.get_int(), s.get_int()));
        }
    }
    let unchecked_ns = t.elapsed().as_nanos() as f64 / (reps * keys.len()) as f64;
    let added = fetched * (check_ns + checked_ns - unchecked_ns);
    eprintln!(
        "[check-cost] {} stored keys: check_neighbour_key {check_ns:.1} ns, field/sub decode \
         checked {checked_ns:.1} ns vs unchecked {unchecked_ns:.1} ns; added per query \
         {:.2} us = {:.3}% of {:.0} us",
        keys.len(),
        added / 1e3,
        100.0 * added / wall,
        wall / 1e3
    );
}
