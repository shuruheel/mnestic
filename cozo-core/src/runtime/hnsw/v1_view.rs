/*
 * Copyright 2026, The Mnestic Authors.
 *
 * This Source Code Form is subject to the terms of the Mozilla Public License, v. 2.0.
 * If a copy of the MPL was not distributed with this file,
 * You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! Read view of a layout-v2 HNSW index in the documented v1 row shape.
//!
//! An HNSW index relation keeps its v1 declared schema
//! `{layer, fr…, fr__field, fr__sub_idx, to…, to__field, to__sub_idx =>
//! dist, hash, ignore_link}` whatever its layout, and Datalog reads of it
//! (`*rel:idx{layer: 0, fr_id, to_id, dist}`) are a documented surface. A v2
//! index stores packed `OUT` records, `REV` rows and a canary instead, so a
//! plain scan cannot decode it. This module turns a range of v2 records back
//! into the rows a v1 index would hold for the same graph:
//!
//! - each `OUT(layer, v)` record yields the self-loop row
//!   `(layer, v, v) => (out-degree, vector hash, false)` and one row
//!   `(layer, v, u) => (dist, null, false)` per out-neighbour `u`;
//! - the canary yields `(1, null…) => (entry level, encoded entry key, false)`;
//! - `REV` rows are internal and yield nothing;
//! - `PENDING` records (deferred maintenance) yield nothing: the view shows
//!   the graph, and a row whose index write is still pending is not in the
//!   graph until the drain folds it in.
//!
//! v2 keeps no pruned links, so `ignore_link` is always `false` and only live
//! directed links appear. Rows come out in key order, so prefix and range
//! scans behave as on a v1 relation.
//!
//! A layout-v1 index is read through the same view, which serves its stored
//! rows as they are but checks each key before decoding it: damaged index
//! bytes fail the read with [`HnswIndexDamaged`](super::damage::HnswIndexDamaged)
//! instead of panicking the key decoder.

use std::cmp::Ordering;

use miette::Result;

use crate::data::tuple::{Tuple, TupleT, ENCODED_KEY_MIN_LEN};
use crate::data::value::DataValue;
use crate::runtime::hnsw::damage::{decode_index_key, decode_value, name_damaged_index};
use crate::runtime::hnsw::layout_v2::{
    decode_compound_key, split_out_key, V2CanaryRecord, V2VertexRecord, V2_CANARY_TAG,
    V2_PENDING_TAG, V2_REV_TAG,
};
use crate::runtime::relation::{try_extend_tuple_from_v, RelationHandle};
use crate::runtime::transact::SessionTx;
use crate::storage::StoreTx;

/// Marks a handle returned for a Datalog read of an HNSW index relation.
/// Never persisted (`#[serde(skip)]` on the handle).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct HnswReadView {
    /// Key length of the base relation as the index sees it
    /// (`RelationHandle::index_key_len`: transaction-time relations exclude `tt`).
    pub(crate) base_key_len: usize,
    /// The index stores layout-v2 records (expanded into rows); otherwise it
    /// stores v1 rows, served as they are.
    pub(crate) layout_v2: bool,
}

/// Rows of the v1 view whose encoded key lies in `[lower, upper)`, where both
/// bounds are key tuples of the index relation (`upper` exclusive, usually
/// ending in `DataValue::Bot`).
pub(crate) fn view_range<'a>(
    handle: &RelationHandle,
    view: &HnswReadView,
    tx: &'a SessionTx<'_>,
    lower: &[DataValue],
    upper: &[DataValue],
) -> Box<dyn Iterator<Item = Result<Tuple>> + 'a> {
    if !view.layout_v2 {
        return checked_range(handle, tx, lower, upper);
    }
    let id = handle.id;
    let key_len = view.base_key_len;
    let name = handle.name.clone();
    let named = move |e| name_damaged_index(e, &name);
    // An OUT key (layer <= 0) is the first `1 + key_len + 2` components of
    // every row it expands to, so its encoding is a byte prefix of theirs:
    // scanning from the lower bound truncated to that length up to the full
    // upper bound visits every record that can contribute a row in range.
    // The canary's raw key is only `[1]` while its row is `[1, null, …]`, so
    // a lower bound past layer 0 is truncated to its layer alone.
    let out_len = 1 + key_len + 2;
    let raw_len = match lower.first().and_then(|v| v.get_int()) {
        Some(layer) if layer <= 0 => out_len,
        _ => 1,
    };
    let raw_lower = lower[..lower.len().min(raw_len)].to_vec().encode_as_key(id);
    let raw_upper = upper.to_vec().encode_as_key(id);
    let lower_full = lower.to_vec().encode_as_key(id);
    let upper_full = raw_upper.clone();
    let raw = if handle.is_temp {
        tx.temp_store_tx.range_scan(&raw_lower, &raw_upper)
    } else {
        tx.store_tx.range_scan(&raw_lower, &raw_upper)
    };
    Box::new(
        raw.map(move |kv| -> Result<Vec<Tuple>> {
            let (k, v) = kv?;
            let mut rows = expand_record(id, key_len, &k, &v).map_err(&named)?;
            rows.retain(|(enc, _)| {
                enc.as_slice().cmp(lower_full.as_slice()) != Ordering::Less
                    && enc.as_slice().cmp(upper_full.as_slice()) == Ordering::Less
            });
            rows.sort_by(|a, b| a.0.cmp(&b.0));
            Ok(rows.into_iter().map(|(_, t)| t).collect())
        })
        .flat_map(|res| match res {
            Ok(rows) => itertools::Either::Left(rows.into_iter().map(Ok)),
            Err(e) => itertools::Either::Right(std::iter::once(Err(e))),
        }),
    )
}

/// The stored rows of a layout-v1 index relation whose encoded key lies in
/// `[lower, upper)`, each key checked before it is decoded.
pub(crate) fn checked_range<'a>(
    handle: &RelationHandle,
    tx: &'a SessionTx<'_>,
    lower: &[DataValue],
    upper: &[DataValue],
) -> Box<dyn Iterator<Item = Result<Tuple>> + 'a> {
    let lower = lower.to_vec().encode_as_key(handle.id);
    let upper = upper.to_vec().encode_as_key(handle.id);
    let raw = if handle.is_temp {
        tx.temp_store_tx.range_scan(&lower, &upper)
    } else {
        tx.store_tx.range_scan(&lower, &upper)
    };
    let arity = handle.metadata.keys.len() + handle.metadata.non_keys.len();
    let name = handle.name.clone();
    Box::new(raw.map(move |kv| -> Result<Tuple> {
        let (k, v) = kv?;
        let mut row = decode_index_key(&k, arity).map_err(|e| name_damaged_index(e, &name))?;
        try_extend_tuple_from_v(&mut row, &v)?;
        Ok(row)
    }))
}

/// [`RelationHandle::scan_bounded_prefix`] over a layout-v1 index relation,
/// with [`checked_range`]'s key checks.
pub(crate) fn checked_scan_bounded_prefix<'a>(
    handle: &RelationHandle,
    tx: &'a SessionTx<'_>,
    prefix: &[DataValue],
    lower: &[DataValue],
    upper: &[DataValue],
) -> Box<dyn Iterator<Item = Result<Tuple>> + 'a> {
    let mut lower_t = prefix.to_vec();
    lower_t.extend_from_slice(lower);
    let mut upper_t = prefix.to_vec();
    upper_t.extend_from_slice(upper);
    upper_t.push(DataValue::Bot);
    checked_range(handle, tx, &lower_t, &upper_t)
}

/// [`RelationHandle::scan_prefix`] over a layout-v1 index relation, with
/// [`checked_range`]'s key checks.
pub(crate) fn checked_scan_prefix<'a>(
    handle: &RelationHandle,
    tx: &'a SessionTx<'_>,
    prefix: &[DataValue],
) -> Box<dyn Iterator<Item = Result<Tuple>> + 'a> {
    let mut lower = prefix.to_vec();
    lower.truncate(handle.metadata.keys.len());
    let mut upper = lower.clone();
    upper.push(DataValue::Bot);
    checked_range(handle, tx, &lower, &upper)
}

/// The view row whose key is exactly `key`, if any.
pub(crate) fn view_get(
    handle: &RelationHandle,
    view: &HnswReadView,
    tx: &SessionTx<'_>,
    key: &[DataValue],
) -> Result<Option<Tuple>> {
    let nkeys = handle.metadata.keys.len();
    if key.len() < nkeys {
        return Ok(None);
    }
    let key = &key[..nkeys];
    let mut upper = key.to_vec();
    upper.push(DataValue::Bot);
    for row in view_range(handle, view, tx, key, &upper) {
        let row = row?;
        if row[..nkeys] == *key {
            return Ok(Some(row));
        }
    }
    Ok(None)
}

/// Expand one raw index entry into `(encoded key, row)` pairs.
fn expand_record(
    id: crate::runtime::relation::RelationId,
    key_len: usize,
    raw_key: &[u8],
    raw_val: &[u8],
) -> Result<Vec<(Vec<u8>, Tuple)>> {
    if raw_key.len() <= ENCODED_KEY_MIN_LEN {
        return Ok(vec![]);
    }
    let (tag, _) = decode_value(&raw_key[ENCODED_KEY_MIN_LEN..], "index key")?;
    let half = key_len + 2;
    match tag.get_int() {
        Some(V2_REV_TAG) | Some(V2_PENDING_TAG) => Ok(vec![]),
        Some(V2_CANARY_TAG) => {
            let canary = V2CanaryRecord::decode(raw_val)?;
            let (ep, f, s) = decode_compound_key(&canary.ep_key_bytes, key_len)?;
            let mut target = Vec::with_capacity(1 + 2 * half);
            target.push(DataValue::Null);
            for _ in 0..2 {
                target.extend(ep.iter().cloned());
                target.push(DataValue::from(f as i64));
                target.push(DataValue::from(s as i64));
            }
            let mut row = Vec::with_capacity(1 + 2 * half + 3);
            row.push(DataValue::from(V2_CANARY_TAG));
            row.extend(std::iter::repeat_n(DataValue::Null, 2 * half));
            let enc = row.encode_as_key(id);
            row.push(DataValue::from(canary.top_level));
            row.push(DataValue::Bytes(target.encode_as_key(id)));
            row.push(DataValue::from(false));
            Ok(vec![(enc, row)])
        }
        _ => {
            let (layer, compound) = split_out_key(raw_key)?;
            let (fr, ff, fs) = decode_compound_key(compound, key_len)?;
            let rec = V2VertexRecord::decode(raw_val)?;
            let mut out = Vec::with_capacity(rec.entries.len() + 1);
            let push_row = |out: &mut Vec<(Vec<u8>, Tuple)>,
                            to: &[DataValue],
                            tf: usize,
                            ts: i32,
                            vals: [DataValue; 3]| {
                let mut row = Vec::with_capacity(1 + 2 * half + 3);
                row.push(DataValue::from(layer));
                row.extend(fr.iter().cloned());
                row.push(DataValue::from(ff as i64));
                row.push(DataValue::from(fs as i64));
                row.extend(to.iter().cloned());
                row.push(DataValue::from(tf as i64));
                row.push(DataValue::from(ts as i64));
                let enc = row.encode_as_key(id);
                row.extend(vals);
                out.push((enc, row));
            };
            push_row(
                &mut out,
                &fr,
                ff,
                fs,
                [
                    DataValue::from(rec.entries.len() as f64),
                    DataValue::Bytes(rec.vec_hash.to_vec()),
                    DataValue::from(false),
                ],
            );
            for entry in &rec.entries {
                let (to, tf, ts) = decode_compound_key(&entry.key_bytes, key_len)?;
                push_row(
                    &mut out,
                    &to,
                    tf,
                    ts,
                    [
                        DataValue::from(entry.dist),
                        DataValue::Null,
                        DataValue::from(false),
                    ],
                );
            }
            Ok(out)
        }
    }
}
