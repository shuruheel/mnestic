/*
 * Copyright 2026, The Mnestic Authors.
 *
 * This Source Code Form is subject to the terms of the Mozilla Public License, v. 2.0.
 * If a copy of the MPL was not distributed with this file,
 * You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! HNSW Graph Layout v2 (Packed Vertex Adjacency + Exact Reverse Edge Rows).
//!
//! All keys inside `idx_table` begin with the 8-byte big-endian `RelationId`,
//! followed by memcmp-encoded `DataValue`s written directly via `MemCmpEncoder`
//! (never `RelationHandle::encode_key_for_store`, which assumes v1 arity).
//!
//! Disjoint key subspaces:
//! - `OUT`:     `[RelId][encode(layer <= 0)][encode(tuple_key...)][encode(field)][encode(sub_idx)]`
//! - `Canary`:  `[RelId][encode(1i64)]`
//! - `REV`:     `[RelId][encode(2i64)][encode(layer <= 0)][dst_compound_bytes][src_compound_bytes]`
//! - `PENDING`: `[RelId][encode(3i64)][encode(tuple_key...)]`

use crate::data::memcmp::MemCmpEncoder;
use crate::data::relation::VecElementType;
use crate::data::tuple::{decode_values_from_key_bytes, ENCODED_KEY_MIN_LEN};
use crate::data::value::{DataValue, Vector};
use crate::runtime::hnsw::{decode_edge_destination, CompoundKey};
use crate::runtime::relation::RelationId;
use miette::{bail, miette, Result};
use ndarray::Array1;
use ordered_float::OrderedFloat;

pub(crate) const V2_VERSION: u8 = 0x02;
pub(crate) const V2_FLAG_DIVERSE_PREFIX_VALID: u8 = 0x01;
pub(crate) const V2_HEADER_LEN: usize = 40;
pub(crate) const V2_ENTRY_HEADER_LEN: usize = 12;
pub(crate) const V2_CANARY_HEADER_LEN: usize = 9;

pub(crate) const V2_CANARY_TAG: i64 = 1;
pub(crate) const V2_REV_TAG: i64 = 2;
pub(crate) const V2_PENDING_TAG: i64 = 3;

pub(crate) const V2_PENDING_VERSION: u8 = 0x01;
pub(crate) const V2_PENDING_OP_UPSERT: u8 = 0x01;
pub(crate) const V2_PENDING_OP_DELETE: u8 = 0x02;
pub(crate) const V2_PENDING_DTYPE_F32: u8 = 0x00;
pub(crate) const V2_PENDING_DTYPE_F64: u8 = 0x01;
pub(crate) const V2_PENDING_HEADER_LEN: usize = 16;
pub(crate) const V2_PENDING_ENTRY_HEADER_LEN: usize = 6;

/// Encode a `CompoundKey = (tuple_key, field, sub_idx)` into raw memcmp bytes
/// (without `RelationId` or `layer`), returning `(key_bytes, tuple_key_len)`.
pub(crate) fn encode_compound_key(key: &CompoundKey) -> Result<(Vec<u8>, u16)> {
    let mut buf = Vec::with_capacity(key.0.len() * 12 + 20);
    for val in &key.0 {
        buf.encode_datavalue(val);
    }
    let tuple_key_len = u16::try_from(buf.len()).map_err(|_| {
        miette!(
            "HNSW v2 encoded tuple_key length {} exceeds u16::MAX",
            buf.len()
        )
    })?;
    buf.encode_datavalue(&DataValue::from(key.1 as i64));
    buf.encode_datavalue(&DataValue::from(key.2 as i64));
    let _total_key_len = u16::try_from(buf.len())
        .map_err(|_| miette!("HNSW v2 encoded key length {} exceeds u16::MAX", buf.len()))?;
    Ok((buf, tuple_key_len))
}

/// Encode an `OUT(layer, compound_bytes)` key.
pub(crate) fn encode_out_key_raw(idx_id: RelationId, layer: i64, compound_bytes: &[u8]) -> Vec<u8> {
    let mut buf = Vec::with_capacity(ENCODED_KEY_MIN_LEN + 10 + compound_bytes.len());
    buf.extend_from_slice(&idx_id.0.to_be_bytes());
    buf.encode_datavalue(&DataValue::from(layer));
    buf.extend_from_slice(compound_bytes);
    buf
}

/// Encode an `OUT(layer, key)` key from a `CompoundKey`.
pub(crate) fn encode_out_key(idx_id: RelationId, layer: i64, key: &CompoundKey) -> Result<Vec<u8>> {
    let (compound_bytes, _) = encode_compound_key(key)?;
    Ok(encode_out_key_raw(idx_id, layer, &compound_bytes))
}

/// Inclusive lower and exclusive upper bounds covering all `OUT` records in `idx_id`
/// (from `layer = i64::MIN` up to, but excluding, the Canary at `1i64`).
pub(crate) fn encode_out_range_bounds(idx_id: RelationId) -> (Vec<u8>, Vec<u8>) {
    let mut lower = Vec::with_capacity(ENCODED_KEY_MIN_LEN + 10);
    lower.extend_from_slice(&idx_id.0.to_be_bytes());
    lower.encode_datavalue(&DataValue::from(i64::MIN));

    let upper = encode_canary_key(idx_id);
    (lower, upper)
}

/// Inclusive lower and exclusive upper bounds for all `OUT` records on `layer`
/// belonging to base row `tuple_key` (all `(field, sub_idx)` sub-vectors).
pub(crate) fn encode_out_layer_tuple_bounds(
    idx_id: RelationId,
    layer: i64,
    tuple_key: &[DataValue],
) -> (Vec<u8>, Vec<u8>) {
    let mut lower = Vec::with_capacity(ENCODED_KEY_MIN_LEN + 10 + tuple_key.len() * 12);
    lower.extend_from_slice(&idx_id.0.to_be_bytes());
    lower.encode_datavalue(&DataValue::from(layer));
    for val in tuple_key {
        lower.encode_datavalue(val);
    }
    let mut upper = Vec::with_capacity(lower.len() + 1);
    upper.extend_from_slice(&lower);
    upper.encode_datavalue(&DataValue::Bot);
    (lower, upper)
}

/// Encode the Canary key `[RelId][encode(1i64)]`.
pub(crate) fn encode_canary_key(idx_id: RelationId) -> Vec<u8> {
    let mut buf = Vec::with_capacity(ENCODED_KEY_MIN_LEN + 10);
    buf.extend_from_slice(&idx_id.0.to_be_bytes());
    buf.encode_datavalue(&DataValue::from(V2_CANARY_TAG));
    buf
}

/// Encode a `REV(layer, dst, src)` key from raw encoded compound keys.
pub(crate) fn encode_rev_key_raw(
    idx_id: RelationId,
    layer: i64,
    dst_bytes: &[u8],
    src_bytes: &[u8],
) -> Vec<u8> {
    let mut buf = Vec::with_capacity(ENCODED_KEY_MIN_LEN + 20 + dst_bytes.len() + src_bytes.len());
    buf.extend_from_slice(&idx_id.0.to_be_bytes());
    buf.encode_datavalue(&DataValue::from(V2_REV_TAG));
    buf.encode_datavalue(&DataValue::from(layer));
    buf.extend_from_slice(dst_bytes);
    buf.extend_from_slice(src_bytes);
    buf
}

/// Inclusive lower and exclusive upper bounds covering all `REV(layer, dst, *)` rows.
pub(crate) fn encode_rev_prefix_bounds(
    idx_id: RelationId,
    layer: i64,
    dst_bytes: &[u8],
) -> (Vec<u8>, Vec<u8>) {
    let mut lower = Vec::with_capacity(ENCODED_KEY_MIN_LEN + 20 + dst_bytes.len());
    lower.extend_from_slice(&idx_id.0.to_be_bytes());
    lower.encode_datavalue(&DataValue::from(V2_REV_TAG));
    lower.encode_datavalue(&DataValue::from(layer));
    lower.extend_from_slice(dst_bytes);

    let mut upper = Vec::with_capacity(lower.len() + 1);
    upper.extend_from_slice(&lower);
    upper.encode_datavalue(&DataValue::Bot);
    (lower, upper)
}

/// Inclusive lower and exclusive upper bounds covering all `REV` rows in `idx_id`.
pub(crate) fn encode_all_rev_bounds(idx_id: RelationId) -> (Vec<u8>, Vec<u8>) {
    let mut lower = Vec::with_capacity(ENCODED_KEY_MIN_LEN + 10);
    lower.extend_from_slice(&idx_id.0.to_be_bytes());
    lower.encode_datavalue(&DataValue::from(V2_REV_TAG));

    let mut upper = Vec::with_capacity(ENCODED_KEY_MIN_LEN + 10);
    upper.extend_from_slice(&idx_id.0.to_be_bytes());
    upper.encode_datavalue(&DataValue::from(V2_REV_TAG + 1));
    (lower, upper)
}

/// Encode a base-relation `tuple_key` slice into raw memcmp bytes.
pub(crate) fn encode_tuple_key(tuple_key: &[DataValue]) -> Vec<u8> {
    let mut buf = Vec::with_capacity(tuple_key.len() * 12);
    for val in tuple_key {
        buf.encode_datavalue(val);
    }
    buf
}

/// Encode a `PENDING(raw_tuple_key)` key `[RelId][encode(3i64)][raw_tuple_key]`.
pub(crate) fn encode_pending_key_raw(idx_id: RelationId, raw_tuple_key: &[u8]) -> Vec<u8> {
    let mut buf = Vec::with_capacity(ENCODED_KEY_MIN_LEN + 10 + raw_tuple_key.len());
    buf.extend_from_slice(&idx_id.0.to_be_bytes());
    buf.encode_datavalue(&DataValue::from(V2_PENDING_TAG));
    buf.extend_from_slice(raw_tuple_key);
    buf
}

/// Encode a `PENDING(tuple_key)` key `[RelId][encode(3i64)][encode(tuple_key...)]`.
pub(crate) fn encode_pending_key(idx_id: RelationId, tuple_key: &[DataValue]) -> Vec<u8> {
    let mut buf = Vec::with_capacity(ENCODED_KEY_MIN_LEN + 10 + tuple_key.len() * 12);
    buf.extend_from_slice(&idx_id.0.to_be_bytes());
    buf.encode_datavalue(&DataValue::from(V2_PENDING_TAG));
    for val in tuple_key {
        buf.encode_datavalue(val);
    }
    buf
}

/// Inclusive lower and exclusive upper bounds covering all `PENDING` rows in `idx_id`.
pub(crate) fn encode_all_pending_bounds(idx_id: RelationId) -> (Vec<u8>, Vec<u8>) {
    let mut lower = Vec::with_capacity(ENCODED_KEY_MIN_LEN + 10);
    lower.extend_from_slice(&idx_id.0.to_be_bytes());
    lower.encode_datavalue(&DataValue::from(V2_PENDING_TAG));

    let mut upper = Vec::with_capacity(ENCODED_KEY_MIN_LEN + 10);
    upper.extend_from_slice(&idx_id.0.to_be_bytes());
    upper.encode_datavalue(&DataValue::from(V2_PENDING_TAG + 1));
    (lower, upper)
}

/// Split a raw `PENDING` key into its encoded `raw_tuple_key` suffix.
pub(crate) fn split_pending_key(raw_key: &[u8]) -> Result<&[u8]> {
    if raw_key.len() <= ENCODED_KEY_MIN_LEN {
        bail!(
            "corrupt HNSW pending key: length {} too short",
            raw_key.len()
        );
    }
    let (tag_val, rest) = DataValue::decode_from_key(&raw_key[ENCODED_KEY_MIN_LEN..]);
    if tag_val.get_int() != Some(V2_PENDING_TAG) {
        bail!("corrupt HNSW pending key: unexpected tag {:?}", tag_val);
    }
    if rest.is_empty() {
        bail!("corrupt HNSW pending key: empty tuple key");
    }
    Ok(rest)
}

/// Decode `(field, sub_idx)` from the tail `key_bytes[tuple_key_len..total_key_len]`.
#[inline]
pub(crate) fn decode_field_and_sub(tail: &[u8]) -> Result<(usize, i32)> {
    let (field_val, rest) = DataValue::decode_from_key(tail);
    let (sub_val, end) = DataValue::decode_from_key(rest);
    if !end.is_empty() {
        bail!("corrupt HNSW v2 compound key tail: unexpected trailing bytes");
    }
    let field = field_val
        .get_int()
        .ok_or_else(|| miette!("corrupt HNSW v2 compound key: field is not an integer"))?;
    let sub = sub_val
        .get_int()
        .ok_or_else(|| miette!("corrupt HNSW v2 compound key: sub_idx is not an integer"))?;
    if field < 0 {
        bail!("corrupt HNSW v2 compound key: negative field {}", field);
    }
    Ok((field as usize, sub as i32))
}

/// Decode a raw `OUT` key into `(layer, compound_key_bytes)`.
pub(crate) fn split_out_key(raw_key: &[u8]) -> Result<(i64, &[u8])> {
    if raw_key.len() <= ENCODED_KEY_MIN_LEN {
        bail!(
            "corrupt HNSW v2 OUT key: length {} too short",
            raw_key.len()
        );
    }
    let (layer_val, rest) = DataValue::decode_from_key(&raw_key[ENCODED_KEY_MIN_LEN..]);
    let layer = layer_val
        .get_int()
        .ok_or_else(|| miette!("corrupt HNSW v2 OUT key: layer is not an integer"))?;
    if layer > 0 {
        bail!("corrupt HNSW v2 OUT key: layer {} > 0", layer);
    }
    if rest.is_empty() {
        bail!("corrupt HNSW v2 OUT key: empty compound key");
    }
    Ok((layer, rest))
}

/// Decode a raw `REV` key into `(layer, dst_and_src_bytes)`.
pub(crate) fn split_rev_key(raw_key: &[u8]) -> Result<(i64, &[u8])> {
    if raw_key.len() <= ENCODED_KEY_MIN_LEN {
        bail!(
            "corrupt HNSW v2 REV key: length {} too short",
            raw_key.len()
        );
    }
    let (tag_val, rest) = DataValue::decode_from_key(&raw_key[ENCODED_KEY_MIN_LEN..]);
    if tag_val.get_int() != Some(V2_REV_TAG) {
        bail!("corrupt HNSW v2 REV key: unexpected tag {:?}", tag_val);
    }
    let (layer_val, rest) = DataValue::decode_from_key(rest);
    let layer = layer_val
        .get_int()
        .ok_or_else(|| miette!("corrupt HNSW v2 REV key: layer is not an integer"))?;
    if layer > 0 {
        bail!("corrupt HNSW v2 REV key: layer {} > 0", layer);
    }
    Ok((layer, rest))
}

/// Split `dst_and_src_bytes` (the part of a `REV` key after `[RelId][2][layer]`)
/// into `(dst_bytes, src_bytes)` given base relation `key_len`.
pub(crate) fn split_rev_dst_src(bytes: &[u8], key_len: usize) -> Result<(&[u8], &[u8])> {
    let mut cursor = bytes;
    for _ in 0..(key_len + 2) {
        if cursor.is_empty() {
            bail!("corrupt HNSW v2 REV key: truncated dst compound key");
        }
        let (_, next) = DataValue::decode_from_key(cursor);
        cursor = next;
    }
    let dst_len = bytes.len() - cursor.len();
    if cursor.is_empty() {
        bail!("corrupt HNSW v2 REV key: empty src compound key");
    }
    Ok((&bytes[..dst_len], cursor))
}

/// Decode a raw `compound_bytes` slice into a `CompoundKey`.
pub(crate) fn decode_compound_key(compound_bytes: &[u8], key_len: usize) -> Result<CompoundKey> {
    decode_edge_destination(compound_bytes, key_len)
}

/// Decode a raw base-relation tuple key from `compound_bytes[..tuple_key_len]`.
pub(crate) fn decode_tuple_key(tuple_bytes: &[u8], key_len: usize) -> Result<Vec<DataValue>> {
    let vals = decode_values_from_key_bytes(tuple_bytes, key_len);
    if vals.len() != key_len {
        bail!(
            "corrupt HNSW v2 tuple key: expected {} values, got {}",
            key_len,
            vals.len()
        );
    }
    Ok(vals)
}

/// Build a base-relation point-get key `[orig_id(8B)][tuple_key_bytes]` directly
/// from a neighbour's `key_bytes[..tuple_key_len]` without decoding `DataValue`s.
#[inline]
pub(crate) fn encode_base_key_from_slice(orig_id: RelationId, tuple_key_bytes: &[u8]) -> Vec<u8> {
    let mut buf = Vec::with_capacity(ENCODED_KEY_MIN_LEN + tuple_key_bytes.len());
    buf.extend_from_slice(&orig_id.0.to_be_bytes());
    buf.extend_from_slice(tuple_key_bytes);
    buf
}

/// Build transaction-time `get_current_batch` bounds `(lower, upper)` directly
/// from `key_bytes[..tuple_key_len]` without decoding `DataValue`s.
#[inline]
pub(crate) fn encode_base_tt_bounds_from_slice(
    orig_id: RelationId,
    tuple_key_bytes: &[u8],
) -> (Vec<u8>, Vec<u8>) {
    let lower = encode_base_key_from_slice(orig_id, tuple_key_bytes);
    let mut upper = Vec::with_capacity(lower.len() + 1);
    upper.extend_from_slice(&lower);
    upper.encode_datavalue(&DataValue::Bot);
    (lower, upper)
}

/// A single packed neighbour entry inside an `OUT` vertex record.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct V2NeighbourEntry {
    pub(crate) dist: f64,
    pub(crate) tuple_key_len: u16,
    pub(crate) key_bytes: Vec<u8>,
}

impl V2NeighbourEntry {
    #[inline]
    pub(crate) fn sort_key(&self) -> (OrderedFloat<f64>, &[u8]) {
        (OrderedFloat(self.dist), self.key_bytes.as_slice())
    }

    #[inline]
    pub(crate) fn tuple_key_bytes(&self) -> &[u8] {
        &self.key_bytes[..self.tuple_key_len as usize]
    }

    #[inline]
    pub(crate) fn field_sub_bytes(&self) -> &[u8] {
        &self.key_bytes[self.tuple_key_len as usize..]
    }
}

/// Packed `OUT(layer, vertex)` record value (§3.2).
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct V2VertexRecord {
    pub(crate) flags: u8,
    pub(crate) diverse_prefix: u16,
    pub(crate) vec_hash: [u8; 32],
    pub(crate) entries: Vec<V2NeighbourEntry>,
}

impl V2VertexRecord {
    pub(crate) fn new_empty(vec_hash: [u8; 32]) -> Self {
        Self {
            flags: 0,
            diverse_prefix: 0,
            vec_hash,
            entries: Vec::new(),
        }
    }

    #[inline]
    pub(crate) fn diverse_prefix_valid(&self) -> bool {
        (self.flags & V2_FLAG_DIVERSE_PREFIX_VALID) != 0
    }

    #[inline]
    pub(crate) fn clear_diverse_prefix(&mut self) {
        self.flags = 0;
        self.diverse_prefix = 0;
    }

    pub(crate) fn set_diverse_prefix(&mut self, len: usize) -> Result<()> {
        if len > self.entries.len() {
            bail!(
                "HNSW v2 diverse_prefix {} exceeds degree {}",
                len,
                self.entries.len()
            );
        }
        let len_u16 = u16::try_from(len)
            .map_err(|_| miette!("HNSW v2 diverse_prefix {} exceeds u16::MAX", len))?;
        if len_u16 == 0 {
            self.flags = 0;
            self.diverse_prefix = 0;
        } else {
            self.flags = V2_FLAG_DIVERSE_PREFIX_VALID;
            self.diverse_prefix = len_u16;
        }
        Ok(())
    }

    pub(crate) fn sort_entries(&mut self) {
        self.entries.sort_by(|a, b| a.sort_key().cmp(&b.sort_key()));
    }

    #[inline]
    pub(crate) fn find_entry(&self, key_bytes: &[u8]) -> Option<usize> {
        self.entries.iter().position(|e| e.key_bytes == key_bytes)
    }

    /// Find the sorted insertion index of `(OrderedFloat(dist), key_bytes)` in
    /// `self.entries` (assumed sorted).
    #[inline]
    pub(crate) fn sorted_insertion_index(&self, dist: f64, key_bytes: &[u8]) -> usize {
        let target = (OrderedFloat(dist), key_bytes);
        self.entries
            .binary_search_by(|e| e.sort_key().cmp(&target))
            .unwrap_or_else(|idx| idx)
    }

    /// Non-shrinking back-link append (§3.4): inserts `(dist, tuple_key_len, key_bytes)`
    /// at its sorted index `p` (updating in place if already present) and clamps
    /// `diverse_prefix = diverse_prefix.min(p)` (clearing `flags` if 0).
    pub(crate) fn insert_non_shrinking(
        &mut self,
        dist: f64,
        tuple_key_len: u16,
        key_bytes: Vec<u8>,
    ) {
        if let Some(existing_idx) = self.find_entry(&key_bytes) {
            self.entries.remove(existing_idx);
            if self.diverse_prefix_valid() && existing_idx < self.diverse_prefix as usize {
                self.diverse_prefix -= 1;
                if self.diverse_prefix == 0 {
                    self.flags = 0;
                }
            }
        }
        let p = self.sorted_insertion_index(dist, &key_bytes);
        self.entries.insert(
            p,
            V2NeighbourEntry {
                dist,
                tuple_key_len,
                key_bytes,
            },
        );
        if self.diverse_prefix_valid() {
            let clamped = (self.diverse_prefix as usize).min(p) as u16;
            self.diverse_prefix = clamped;
            if clamped == 0 {
                self.flags = 0;
            }
        }
    }

    /// Remove an edge without adding a bypass (§3.4): decrements `diverse_prefix`
    /// if `flags & 0x01 == 1 && q < diverse_prefix` (clearing `flags` if 0),
    /// and leaves `diverse_prefix` unchanged if `q >= diverse_prefix`.
    pub(crate) fn remove_entry(&mut self, key_bytes: &[u8]) -> bool {
        let Some(q) = self.find_entry(key_bytes) else {
            return false;
        };
        self.entries.remove(q);
        if self.diverse_prefix_valid() && q < self.diverse_prefix as usize {
            self.diverse_prefix -= 1;
            if self.diverse_prefix == 0 {
                self.flags = 0;
            }
        }
        true
    }

    /// Encode the packed vertex record with checked `u16::try_from` bounds (§3.2).
    pub(crate) fn encode(&self) -> Result<Vec<u8>> {
        if (self.flags & !V2_FLAG_DIVERSE_PREFIX_VALID) != 0 {
            bail!("HNSW v2 invalid flags byte {:#04x}", self.flags);
        }
        let degree = u16::try_from(self.entries.len()).map_err(|_| {
            miette!(
                "HNSW v2 vertex degree {} exceeds u16::MAX",
                self.entries.len()
            )
        })?;
        if self.diverse_prefix > degree {
            bail!(
                "HNSW v2 diverse_prefix {} exceeds degree {}",
                self.diverse_prefix,
                degree
            );
        }
        if !self.diverse_prefix_valid() && self.diverse_prefix != 0 {
            bail!(
                "HNSW v2 diverse_prefix {} must be 0 when flags & 0x01 == 0",
                self.diverse_prefix
            );
        }

        let total_size = V2_HEADER_LEN
            + self
                .entries
                .iter()
                .map(|e| V2_ENTRY_HEADER_LEN + e.key_bytes.len())
                .sum::<usize>();
        let mut buf = Vec::with_capacity(total_size);
        buf.push(V2_VERSION);
        buf.push(self.flags);
        buf.extend_from_slice(&degree.to_le_bytes());
        buf.extend_from_slice(&self.diverse_prefix.to_le_bytes());
        buf.extend_from_slice(&0u16.to_le_bytes()); // reserved
        buf.extend_from_slice(&self.vec_hash);

        for entry in &self.entries {
            let total_key_len = u16::try_from(entry.key_bytes.len()).map_err(|_| {
                miette!(
                    "HNSW v2 encoded key length {} exceeds u16::MAX",
                    entry.key_bytes.len()
                )
            })?;
            if entry.tuple_key_len >= total_key_len {
                bail!(
                    "HNSW v2 invalid key lengths: tuple_key_len {} >= total_key_len {}",
                    entry.tuple_key_len,
                    total_key_len
                );
            }
            buf.extend_from_slice(&entry.dist.to_le_bytes());
            buf.extend_from_slice(&entry.tuple_key_len.to_le_bytes());
            buf.extend_from_slice(&total_key_len.to_le_bytes());
            buf.extend_from_slice(&entry.key_bytes);
        }

        Ok(buf)
    }

    /// Decode and strictly validate a packed vertex record (§3.2).
    pub(crate) fn decode(buf: &[u8]) -> Result<Self> {
        if buf.len() < V2_HEADER_LEN {
            bail!(
                "corrupt HNSW v2 vertex record: buffer length {} < {}",
                buf.len(),
                V2_HEADER_LEN
            );
        }
        let version = buf[0];
        if version != V2_VERSION {
            bail!(
                "corrupt HNSW v2 vertex record: unexpected version {:#04x}",
                version
            );
        }
        let flags = buf[1];
        if (flags & !V2_FLAG_DIVERSE_PREFIX_VALID) != 0 {
            bail!(
                "corrupt HNSW v2 vertex record: reserved flags set ({:#04x})",
                flags
            );
        }
        let degree = u16::from_le_bytes([buf[2], buf[3]]);
        let diverse_prefix = u16::from_le_bytes([buf[4], buf[5]]);
        let reserved = u16::from_le_bytes([buf[6], buf[7]]);
        if reserved != 0 {
            bail!(
                "corrupt HNSW v2 vertex record: non-zero reserved field {}",
                reserved
            );
        }
        if diverse_prefix > degree {
            bail!(
                "corrupt HNSW v2 vertex record: diverse_prefix {} > degree {}",
                diverse_prefix,
                degree
            );
        }
        if (flags & V2_FLAG_DIVERSE_PREFIX_VALID) == 0 && diverse_prefix != 0 {
            bail!(
                "corrupt HNSW v2 vertex record: diverse_prefix {} non-zero with flags {:#04x}",
                diverse_prefix,
                flags
            );
        }

        let mut vec_hash = [0u8; 32];
        vec_hash.copy_from_slice(&buf[8..40]);

        let mut entries = Vec::with_capacity(degree as usize);
        let mut cursor = V2_HEADER_LEN;
        for i in 0..degree {
            if cursor + V2_ENTRY_HEADER_LEN > buf.len() {
                bail!(
                    "corrupt HNSW v2 vertex record: truncated header for entry {}",
                    i
                );
            }
            let dist = f64::from_le_bytes(buf[cursor..cursor + 8].try_into().unwrap());
            let tuple_key_len = u16::from_le_bytes([buf[cursor + 8], buf[cursor + 9]]);
            let total_key_len = u16::from_le_bytes([buf[cursor + 10], buf[cursor + 11]]);
            cursor += V2_ENTRY_HEADER_LEN;
            if tuple_key_len >= total_key_len {
                bail!(
                    "corrupt HNSW v2 vertex record: entry {} has tuple_key_len {} >= total_key_len {}",
                    i,
                    tuple_key_len,
                    total_key_len
                );
            }
            let end = cursor + total_key_len as usize;
            if end > buf.len() {
                bail!(
                    "corrupt HNSW v2 vertex record: truncated key_bytes for entry {}",
                    i
                );
            }
            entries.push(V2NeighbourEntry {
                dist,
                tuple_key_len,
                key_bytes: buf[cursor..end].to_vec(),
            });
            cursor = end;
        }
        if cursor != buf.len() {
            bail!(
                "corrupt HNSW v2 vertex record: {} trailing bytes after {} entries",
                buf.len() - cursor,
                degree
            );
        }

        Ok(Self {
            flags,
            diverse_prefix,
            vec_hash,
            entries,
        })
    }

    /// Extract only the 32-byte `vec_hash` after validating header framing.
    pub(crate) fn decode_vec_hash(buf: &[u8]) -> Result<[u8; 32]> {
        if buf.len() < V2_HEADER_LEN {
            bail!(
                "corrupt HNSW v2 vertex record: buffer length {} < {}",
                buf.len(),
                V2_HEADER_LEN
            );
        }
        if buf[0] != V2_VERSION {
            bail!(
                "corrupt HNSW v2 vertex record: unexpected version {:#04x}",
                buf[0]
            );
        }
        let mut vec_hash = [0u8; 32];
        vec_hash.copy_from_slice(&buf[8..40]);
        Ok(vec_hash)
    }
}

/// Entry-point Canary value (§3.3).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct V2CanaryRecord {
    pub(crate) top_level: i64,
    pub(crate) ep_key_bytes: Vec<u8>,
}

impl V2CanaryRecord {
    pub(crate) fn encode(&self) -> Result<Vec<u8>> {
        if self.top_level > 0 {
            bail!("HNSW v2 canary top_level {} > 0", self.top_level);
        }
        if self.ep_key_bytes.is_empty() {
            bail!("HNSW v2 canary ep_key_bytes is empty");
        }
        let mut buf = Vec::with_capacity(V2_CANARY_HEADER_LEN + self.ep_key_bytes.len());
        buf.push(V2_VERSION);
        buf.extend_from_slice(&self.top_level.to_le_bytes());
        buf.extend_from_slice(&self.ep_key_bytes);
        Ok(buf)
    }

    pub(crate) fn decode(buf: &[u8]) -> Result<Self> {
        if buf.len() <= V2_CANARY_HEADER_LEN {
            bail!(
                "corrupt HNSW v2 canary record: buffer length {} <= {}",
                buf.len(),
                V2_CANARY_HEADER_LEN
            );
        }
        if buf[0] != V2_VERSION {
            bail!(
                "corrupt HNSW v2 canary record: unexpected version {:#04x}",
                buf[0]
            );
        }
        let top_level = i64::from_le_bytes(buf[1..9].try_into().unwrap());
        if top_level > 0 {
            bail!("corrupt HNSW v2 canary record: top_level {} > 0", top_level);
        }
        Ok(Self {
            top_level,
            ep_key_bytes: buf[9..].to_vec(),
        })
    }
}

/// A single inline vector entry inside a `V2PendingRecord` (`Upsert`).
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct V2PendingEntry {
    pub(crate) field: usize,
    pub(crate) sub_idx: i32,
    pub(crate) vec: Vector,
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) enum V2PendingOp {
    Upsert(Vec<V2PendingEntry>),
    Delete,
}

/// Packed `PENDING(tuple_key)` record value (§3.2).
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct V2PendingRecord {
    pub(crate) commit_tt: i64,
    pub(crate) op: V2PendingOp,
}

/// Zero-copy borrowed view over a validated `PENDING` binary record.
#[derive(Debug, Clone, Copy)]
pub(crate) enum V2PendingBorrowed<'a> {
    Delete {
        commit_tt: i64,
    },
    Upsert {
        commit_tt: i64,
        dtype: VecElementType,
        vec_dim: usize,
        vec_count: usize,
        entries_bytes: &'a [u8],
    },
}

#[inline]
pub(crate) fn copy_le_bytes_to_f32(raw: &[u8], out: &mut [f32]) {
    debug_assert_eq!(raw.len(), out.len() * 4);
    #[cfg(target_endian = "little")]
    {
        // SAFETY: copying raw bytes into a mutable `&mut [f32]` of matching byte length.
        unsafe {
            std::ptr::copy_nonoverlapping(raw.as_ptr(), out.as_mut_ptr() as *mut u8, raw.len());
        }
    }
    #[cfg(not(target_endian = "little"))]
    {
        for (dst, chunk) in out.iter_mut().zip(raw.chunks_exact(4)) {
            *dst = f32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]);
        }
    }
}

#[inline]
pub(crate) fn copy_le_bytes_to_f64(raw: &[u8], out: &mut [f64]) {
    debug_assert_eq!(raw.len(), out.len() * 8);
    #[cfg(target_endian = "little")]
    {
        // SAFETY: copying raw bytes into a mutable `&mut [f64]` of matching byte length.
        unsafe {
            std::ptr::copy_nonoverlapping(raw.as_ptr(), out.as_mut_ptr() as *mut u8, raw.len());
        }
    }
    #[cfg(not(target_endian = "little"))]
    {
        for (dst, chunk) in out.iter_mut().zip(raw.chunks_exact(8)) {
            *dst = f64::from_le_bytes([
                chunk[0], chunk[1], chunk[2], chunk[3], chunk[4], chunk[5], chunk[6], chunk[7],
            ]);
        }
    }
}

impl<'a> V2PendingBorrowed<'a> {
    /// Validate and decode a `PENDING` binary buffer without allocating.
    pub(crate) fn decode(
        buf: &'a [u8],
        expected_dtype: VecElementType,
        expected_vec_dim: usize,
    ) -> Result<Self> {
        if buf.len() < V2_PENDING_HEADER_LEN {
            bail!(
                "corrupt HNSW pending record: length {} < {}",
                buf.len(),
                V2_PENDING_HEADER_LEN
            );
        }
        if buf[0] != V2_PENDING_VERSION {
            bail!(
                "corrupt HNSW pending record: unexpected version {:#04x}",
                buf[0]
            );
        }
        let op = buf[1];
        let dtype_byte = buf[2];
        let reserved = buf[3];
        if reserved != 0 {
            bail!(
                "corrupt HNSW pending record: non-zero reserved byte {:#04x}",
                reserved
            );
        }
        let vec_count = u16::from_le_bytes([buf[4], buf[5]]) as usize;
        let vec_dim = u16::from_le_bytes([buf[6], buf[7]]) as usize;
        let commit_tt = i64::from_le_bytes(buf[8..16].try_into().unwrap());

        match op {
            V2_PENDING_OP_DELETE => {
                if vec_count != 0 || vec_dim != 0 || buf.len() != V2_PENDING_HEADER_LEN {
                    bail!(
                        "corrupt HNSW pending record: Delete must have vec_count=0, vec_dim=0, len=16 (got vec_count={}, vec_dim={}, len={})",
                        vec_count,
                        vec_dim,
                        buf.len()
                    );
                }
                Ok(Self::Delete { commit_tt })
            }
            V2_PENDING_OP_UPSERT => {
                let dtype = match dtype_byte {
                    V2_PENDING_DTYPE_F32 => VecElementType::F32,
                    V2_PENDING_DTYPE_F64 => VecElementType::F64,
                    _ => bail!(
                        "corrupt HNSW pending record: invalid dtype byte {:#04x}",
                        dtype_byte
                    ),
                };
                if dtype != expected_dtype {
                    bail!(
                        "corrupt HNSW pending record: dtype {:?} does not match manifest {:?}",
                        dtype,
                        expected_dtype
                    );
                }
                if vec_dim != expected_vec_dim || vec_dim == 0 {
                    bail!(
                        "corrupt HNSW pending record: vec_dim {} does not match manifest {}",
                        vec_dim,
                        expected_vec_dim
                    );
                }
                if vec_count == 0 {
                    bail!("corrupt HNSW pending record: Upsert must have vec_count > 0");
                }
                let elem_size = match dtype {
                    VecElementType::F32 => 4usize,
                    VecElementType::F64 => 8usize,
                };
                let entry_size = V2_PENDING_ENTRY_HEADER_LEN
                    .checked_add(
                        vec_dim
                            .checked_mul(elem_size)
                            .ok_or_else(|| miette!("corrupt HNSW pending record: dim overflow"))?,
                    )
                    .ok_or_else(|| miette!("corrupt HNSW pending record: entry size overflow"))?;
                let expected_len = V2_PENDING_HEADER_LEN
                    .checked_add(
                        vec_count
                            .checked_mul(entry_size)
                            .ok_or_else(|| miette!("corrupt HNSW pending record: total size overflow"))?,
                    )
                    .ok_or_else(|| miette!("corrupt HNSW pending record: total size overflow"))?;
                if buf.len() != expected_len {
                    bail!(
                        "corrupt HNSW pending record: expected {} bytes for {} entries of dim {}, got {}",
                        expected_len,
                        vec_count,
                        vec_dim,
                        buf.len()
                    );
                }
                Ok(Self::Upsert {
                    commit_tt,
                    dtype,
                    vec_dim,
                    vec_count,
                    entries_bytes: &buf[V2_PENDING_HEADER_LEN..],
                })
            }
            _ => bail!("corrupt HNSW pending record: invalid op byte {:#04x}", op),
        }
    }

    /// Iterate over `(field, sub_idx, raw_vec_le_bytes)` in an `Upsert` record.
    pub(crate) fn iter_upsert_entries(&self) -> V2PendingEntryIter<'a> {
        match *self {
            Self::Delete { .. } => V2PendingEntryIter {
                entries_bytes: &[],
                entry_size: 0,
                remaining: 0,
                offset: 0,
            },
            Self::Upsert {
                dtype,
                vec_dim,
                vec_count,
                entries_bytes,
                ..
            } => {
                let elem_size = match dtype {
                    VecElementType::F32 => 4usize,
                    VecElementType::F64 => 8usize,
                };
                V2PendingEntryIter {
                    entries_bytes,
                    entry_size: V2_PENDING_ENTRY_HEADER_LEN + vec_dim * elem_size,
                    remaining: vec_count,
                    offset: 0,
                }
            }
        }
    }
}

pub(crate) struct V2PendingEntryIter<'a> {
    entries_bytes: &'a [u8],
    entry_size: usize,
    remaining: usize,
    offset: usize,
}

impl<'a> Iterator for V2PendingEntryIter<'a> {
    type Item = (usize, i32, &'a [u8]);

    #[inline]
    fn next(&mut self) -> Option<Self::Item> {
        if self.remaining == 0 {
            return None;
        }
        let chunk = &self.entries_bytes[self.offset..self.offset + self.entry_size];
        let field = u16::from_le_bytes([chunk[0], chunk[1]]) as usize;
        let sub_idx = i32::from_le_bytes([chunk[2], chunk[3], chunk[4], chunk[5]]);
        let vec_bytes = &chunk[V2_PENDING_ENTRY_HEADER_LEN..];
        self.offset += self.entry_size;
        self.remaining -= 1;
        Some((field, sub_idx, vec_bytes))
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        (self.remaining, Some(self.remaining))
    }
}

impl V2PendingRecord {
    pub(crate) fn encode(&self, dtype: VecElementType, vec_dim: usize) -> Result<Vec<u8>> {
        let dtype_byte = match dtype {
            VecElementType::F32 => V2_PENDING_DTYPE_F32,
            VecElementType::F64 => V2_PENDING_DTYPE_F64,
        };
        match &self.op {
            V2PendingOp::Delete => {
                let mut buf = Vec::with_capacity(V2_PENDING_HEADER_LEN);
                buf.push(V2_PENDING_VERSION);
                buf.push(V2_PENDING_OP_DELETE);
                buf.push(dtype_byte);
                buf.push(0);
                buf.extend_from_slice(&0u16.to_le_bytes());
                buf.extend_from_slice(&0u16.to_le_bytes());
                buf.extend_from_slice(&self.commit_tt.to_le_bytes());
                Ok(buf)
            }
            V2PendingOp::Upsert(entries) => {
                if entries.is_empty() {
                    bail!("HNSW pending Upsert record must contain at least one vector");
                }
                let vec_count_u16 = u16::try_from(entries.len()).map_err(|_| {
                    miette!(
                        "HNSW pending record vec_count {} exceeds u16::MAX",
                        entries.len()
                    )
                })?;
                let vec_dim_u16 = u16::try_from(vec_dim).map_err(|_| {
                    miette!("HNSW pending record vec_dim {} exceeds u16::MAX", vec_dim)
                })?;
                let elem_size = match dtype {
                    VecElementType::F32 => 4usize,
                    VecElementType::F64 => 8usize,
                };
                let total_len =
                    V2_PENDING_HEADER_LEN + entries.len() * (V2_PENDING_ENTRY_HEADER_LEN + vec_dim * elem_size);
                let mut buf = Vec::with_capacity(total_len);
                buf.push(V2_PENDING_VERSION);
                buf.push(V2_PENDING_OP_UPSERT);
                buf.push(dtype_byte);
                buf.push(0);
                buf.extend_from_slice(&vec_count_u16.to_le_bytes());
                buf.extend_from_slice(&vec_dim_u16.to_le_bytes());
                buf.extend_from_slice(&self.commit_tt.to_le_bytes());

                for entry in entries {
                    let field_u16 = u16::try_from(entry.field).map_err(|_| {
                        miette!(
                            "HNSW pending record field {} exceeds u16::MAX",
                            entry.field
                        )
                    })?;
                    buf.extend_from_slice(&field_u16.to_le_bytes());
                    buf.extend_from_slice(&entry.sub_idx.to_le_bytes());
                    match (&entry.vec, dtype) {
                        (Vector::F32(arr), VecElementType::F32) => {
                            if arr.len() != vec_dim {
                                bail!(
                                    "HNSW pending record F32 vector length {} != manifest dim {}",
                                    arr.len(),
                                    vec_dim
                                );
                            }
                            if let Some(slice) = arr.as_slice() {
                                #[cfg(target_endian = "little")]
                                {
                                    let bytes = unsafe {
                                        std::slice::from_raw_parts(
                                            slice.as_ptr() as *const u8,
                                            slice.len() * 4,
                                        )
                                    };
                                    buf.extend_from_slice(bytes);
                                }
                                #[cfg(not(target_endian = "little"))]
                                {
                                    for &x in slice {
                                        buf.extend_from_slice(&x.to_le_bytes());
                                    }
                                }
                            } else {
                                for &x in arr.iter() {
                                    buf.extend_from_slice(&x.to_le_bytes());
                                }
                            }
                        }
                        (Vector::F64(arr), VecElementType::F64) => {
                            if arr.len() != vec_dim {
                                bail!(
                                    "HNSW pending record F64 vector length {} != manifest dim {}",
                                    arr.len(),
                                    vec_dim
                                );
                            }
                            if let Some(slice) = arr.as_slice() {
                                #[cfg(target_endian = "little")]
                                {
                                    let bytes = unsafe {
                                        std::slice::from_raw_parts(
                                            slice.as_ptr() as *const u8,
                                            slice.len() * 8,
                                        )
                                    };
                                    buf.extend_from_slice(bytes);
                                }
                                #[cfg(not(target_endian = "little"))]
                                {
                                    for &x in slice {
                                        buf.extend_from_slice(&x.to_le_bytes());
                                    }
                                }
                            } else {
                                for &x in arr.iter() {
                                    buf.extend_from_slice(&x.to_le_bytes());
                                }
                            }
                        }
                        _ => bail!(
                            "HNSW pending record vector dtype does not match manifest {:?}",
                            dtype
                        ),
                    }
                }
                debug_assert_eq!(buf.len(), total_len);
                Ok(buf)
            }
        }
    }

    pub(crate) fn decode(
        buf: &[u8],
        expected_dtype: VecElementType,
        expected_vec_dim: usize,
    ) -> Result<Self> {
        let borrowed = V2PendingBorrowed::decode(buf, expected_dtype, expected_vec_dim)?;
        match borrowed {
            V2PendingBorrowed::Delete { commit_tt } => Ok(Self {
                commit_tt,
                op: V2PendingOp::Delete,
            }),
            V2PendingBorrowed::Upsert {
                commit_tt,
                dtype,
                vec_dim,
                vec_count,
                ..
            } => {
                let mut entries = Vec::with_capacity(vec_count);
                for (field, sub_idx, raw_vec) in borrowed.iter_upsert_entries() {
                    let vec = match dtype {
                        VecElementType::F32 => {
                            let mut vals = vec![0.0f32; vec_dim];
                            copy_le_bytes_to_f32(raw_vec, &mut vals);
                            Vector::F32(Array1::from_vec(vals))
                        }
                        VecElementType::F64 => {
                            let mut vals = vec![0.0f64; vec_dim];
                            copy_le_bytes_to_f64(raw_vec, &mut vals);
                            Vector::F64(Array1::from_vec(vals))
                        }
                    };
                    entries.push(V2PendingEntry {
                        field,
                        sub_idx,
                        vec,
                    });
                }
                Ok(Self {
                    commit_tt,
                    op: V2PendingOp::Upsert(entries),
                })
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::data::relation::VecElementType;
    use crate::parse::sys::HnswDistance;
    use crate::runtime::hnsw::{HnswIndexManifest, HNSW_LAYOUT_V1, HNSW_LAYOUT_V2};

    fn sample_compound_key(id: i64, field: usize, sub: i32) -> CompoundKey {
        (vec![DataValue::from(id)], field, sub)
    }

    #[test]
    fn key_space_ordering_out_before_canary_before_rev() {
        let rel = RelationId(42);
        let (k1, _) = encode_compound_key(&sample_compound_key(1, 1, 0)).unwrap();
        let (k2, _) = encode_compound_key(&sample_compound_key(2, 1, 0)).unwrap();

        let out_top = encode_out_key_raw(rel, -3, &k1);
        let out_mid = encode_out_key_raw(rel, -1, &k2);
        let out_l0 = encode_out_key_raw(rel, 0, &k1);
        let canary = encode_canary_key(rel);
        let rev_top = encode_rev_key_raw(rel, -3, &k1, &k2);
        let rev_l0 = encode_rev_key_raw(rel, 0, &k1, &k2);

        let (out_lo, out_hi) = encode_out_range_bounds(rel);
        assert!(out_lo <= out_top);
        assert!(out_top < out_mid);
        assert!(out_mid < out_l0);
        assert!(out_l0 < out_hi);
        assert_eq!(out_hi, canary);
        assert!(canary < rev_top);
        assert!(rev_top < rev_l0);

        let (layer, raw_ck) = split_out_key(&out_mid).unwrap();
        assert_eq!(layer, -1);
        assert_eq!(raw_ck, k2.as_slice());

        let (rev_layer, dst_src) = split_rev_key(&rev_l0).unwrap();
        assert_eq!(rev_layer, 0);
        let (dst, src) = split_rev_dst_src(dst_src, 1).unwrap();
        assert_eq!(dst, k1.as_slice());
        assert_eq!(src, k2.as_slice());
    }

    #[test]
    fn vertex_record_round_trip_and_diverse_prefix_maintenance() {
        let (k1, t1) = encode_compound_key(&sample_compound_key(10, 1, 0)).unwrap();
        let (k2, t2) = encode_compound_key(&sample_compound_key(20, 1, 0)).unwrap();
        let (k3, t3) = encode_compound_key(&sample_compound_key(30, 1, 0)).unwrap();

        let mut rec = V2VertexRecord::new_empty([0xAB; 32]);
        rec.entries.push(V2NeighbourEntry {
            dist: 0.25,
            tuple_key_len: t1,
            key_bytes: k1.clone(),
        });
        rec.entries.push(V2NeighbourEntry {
            dist: 0.75,
            tuple_key_len: t3,
            key_bytes: k3.clone(),
        });
        rec.sort_entries();
        rec.set_diverse_prefix(2).unwrap();

        let encoded = rec.encode().unwrap();
        let decoded = V2VertexRecord::decode(&encoded).unwrap();
        assert_eq!(rec, decoded);
        assert_eq!(
            V2VertexRecord::decode_vec_hash(&encoded).unwrap(),
            [0xAB; 32]
        );

        // Non-shrinking insert at index 1 clamps diverse_prefix from 2 -> 1.
        rec.insert_non_shrinking(0.50, t2, k2.clone());
        assert_eq!(rec.entries.len(), 3);
        assert!(rec.diverse_prefix_valid());
        assert_eq!(rec.diverse_prefix, 1);

        // Removing entry at index 2 (>= diverse_prefix) leaves diverse_prefix at 1.
        assert!(rec.remove_entry(&k3));
        assert!(rec.diverse_prefix_valid());
        assert_eq!(rec.diverse_prefix, 1);

        // Removing entry at index 0 (< diverse_prefix) decrements diverse_prefix to 0 and clears flag.
        assert!(rec.remove_entry(&k1));
        assert!(!rec.diverse_prefix_valid());
        assert_eq!(rec.diverse_prefix, 0);

        let encoded2 = rec.encode().unwrap();
        assert_eq!(V2VertexRecord::decode(&encoded2).unwrap(), rec);
    }

    #[test]
    fn vertex_record_rejects_u16_overflow_and_corruption() {
        let huge = vec![b'a'; (u16::MAX as usize) + 1];
        let mut rec = V2VertexRecord::new_empty([0; 32]);
        rec.entries.push(V2NeighbourEntry {
            dist: 0.1,
            tuple_key_len: 10,
            key_bytes: huge,
        });
        assert!(rec.encode().is_err());

        // Short buffer
        assert!(V2VertexRecord::decode(&[V2_VERSION; 10]).is_err());

        // Valid base buffer to mutate for corruption checks
        let (k1, t1) = encode_compound_key(&sample_compound_key(1, 1, 0)).unwrap();
        let mut valid = V2VertexRecord::new_empty([0x11; 32]);
        valid.entries.push(V2NeighbourEntry {
            dist: 0.5,
            tuple_key_len: t1,
            key_bytes: k1,
        });
        let raw = valid.encode().unwrap();

        // Wrong version
        let mut bad = raw.clone();
        bad[0] = 0x01;
        assert!(V2VertexRecord::decode(&bad).is_err());

        // Reserved flags
        let mut bad = raw.clone();
        bad[1] = 0x02;
        assert!(V2VertexRecord::decode(&bad).is_err());

        // Non-zero reserved u16
        let mut bad = raw.clone();
        bad[6] = 1;
        assert!(V2VertexRecord::decode(&bad).is_err());

        // diverse_prefix > degree
        let mut bad = raw.clone();
        bad[1] = V2_FLAG_DIVERSE_PREFIX_VALID;
        bad[4] = 2;
        assert!(V2VertexRecord::decode(&bad).is_err());

        // diverse_prefix != 0 when flag == 0
        let mut bad = raw.clone();
        bad[1] = 0;
        bad[4] = 1;
        assert!(V2VertexRecord::decode(&bad).is_err());

        // Trailing bytes
        let mut bad = raw.clone();
        bad.push(0x00);
        assert!(V2VertexRecord::decode(&bad).is_err());

        // Truncated entry
        let bad = raw[..raw.len() - 1].to_vec();
        assert!(V2VertexRecord::decode(&bad).is_err());

        // tuple_key_len >= total_key_len
        let mut bad = raw.clone();
        let total = u16::from_le_bytes([bad[50], bad[51]]);
        bad[48..50].copy_from_slice(&total.to_le_bytes());
        assert!(V2VertexRecord::decode(&bad).is_err());
    }

    #[test]
    fn canary_round_trip_and_validation() {
        let (k1, _) = encode_compound_key(&sample_compound_key(7, 2, 0)).unwrap();
        let c = V2CanaryRecord {
            top_level: -2,
            ep_key_bytes: k1,
        };
        let encoded = c.encode().unwrap();
        let decoded = V2CanaryRecord::decode(&encoded).unwrap();
        assert_eq!(c, decoded);

        // Positive top_level rejected
        assert!(V2CanaryRecord {
            top_level: 1,
            ep_key_bytes: vec![1, 2, 3],
        }
        .encode()
        .is_err());

        // Truncated canary rejected
        assert!(V2CanaryRecord::decode(&encoded[..9]).is_err());
    }

    #[test]
    fn legacy_14_field_manifest_deserializes_as_layout_v1() {
        #[derive(serde_derive::Serialize)]
        struct LegacyManifest14 {
            base_relation: String,
            index_name: String,
            vec_dim: usize,
            dtype: VecElementType,
            vec_fields: Vec<usize>,
            distance: HnswDistance,
            ef_construction: usize,
            m_neighbours: usize,
            m_max: usize,
            m_max0: usize,
            level_multiplier: f64,
            index_filter: Option<String>,
            extend_candidates: bool,
            keep_pruned_connections: bool,
        }

        let legacy = LegacyManifest14 {
            base_relation: "items".into(),
            index_name: "idx".into(),
            vec_dim: 4,
            dtype: VecElementType::F32,
            vec_fields: vec![1],
            distance: HnswDistance::L2,
            ef_construction: 50,
            m_neighbours: 16,
            m_max: 16,
            m_max0: 32,
            level_multiplier: 1.0 / 16.0f64.ln(),
            index_filter: None,
            extend_candidates: false,
            keep_pruned_connections: true,
        };

        // 1) Legacy positional MessagePack array (pre-with_struct_map)
        let bytes_array = rmp_serde::to_vec(&legacy).unwrap();
        let m_array: HnswIndexManifest = rmp_serde::from_slice(&bytes_array).unwrap();
        assert_eq!(m_array.layout_version, HNSW_LAYOUT_V1);
        assert!(!m_array.is_layout_v2().unwrap());

        // 2) Named struct map (14 keys, no layout_version)
        let bytes_map = rmp_serde::to_vec_named(&legacy).unwrap();
        let m_map: HnswIndexManifest = rmp_serde::from_slice(&bytes_map).unwrap();
        assert_eq!(m_map.layout_version, HNSW_LAYOUT_V1);
        assert!(!m_map.is_layout_v2().unwrap());

        // 3) Version 2 & in-memory version 3 (3 exists only on disk, for a
        //    deferred v2 index; see `HnswIndexManifest`)
        let mut m_v2 = m_map.clone();
        m_v2.layout_version = HNSW_LAYOUT_V2;
        assert!(m_v2.is_layout_v2().unwrap());
        assert!(!m_v2.deferred_maintenance);
        assert_eq!(m_v2.pending_cap, 0);

        let mut m_v3 = m_map;
        m_v3.layout_version = 3;
        assert!(m_v3.is_layout_v2().is_err());

        // 4) Legacy 15-field manifest (with layout_version = 2, without deferred fields)
        #[derive(serde_derive::Serialize)]
        struct LegacyManifest15 {
            base_relation: String,
            index_name: String,
            vec_dim: usize,
            dtype: VecElementType,
            vec_fields: Vec<usize>,
            distance: HnswDistance,
            ef_construction: usize,
            m_neighbours: usize,
            m_max: usize,
            m_max0: usize,
            level_multiplier: f64,
            index_filter: Option<String>,
            extend_candidates: bool,
            keep_pruned_connections: bool,
            layout_version: u8,
        }
        let legacy15 = LegacyManifest15 {
            base_relation: "items".into(),
            index_name: "idx".into(),
            vec_dim: 4,
            dtype: VecElementType::F32,
            vec_fields: vec![1],
            distance: HnswDistance::L2,
            ef_construction: 50,
            m_neighbours: 16,
            m_max: 16,
            m_max0: 32,
            level_multiplier: 1.0 / 16.0f64.ln(),
            index_filter: None,
            extend_candidates: false,
            keep_pruned_connections: true,
            layout_version: HNSW_LAYOUT_V2,
        };
        let bytes15_arr = rmp_serde::to_vec(&legacy15).unwrap();
        let m15_arr: HnswIndexManifest = rmp_serde::from_slice(&bytes15_arr).unwrap();
        assert_eq!(m15_arr.layout_version, HNSW_LAYOUT_V2);
        assert!(!m15_arr.deferred_maintenance);
        assert_eq!(m15_arr.pending_cap, 0);
        assert!(m15_arr.validate_deferred_config().is_ok());

        let bytes15_map = rmp_serde::to_vec_named(&legacy15).unwrap();
        let m15_map: HnswIndexManifest = rmp_serde::from_slice(&bytes15_map).unwrap();
        assert_eq!(m15_map.layout_version, HNSW_LAYOUT_V2);
        assert!(!m15_map.deferred_maintenance);
        assert_eq!(m15_map.pending_cap, 0);

        // 5) Deferred config validation
        let mut bad_v1 = m_array;
        bad_v1.deferred_maintenance = true;
        bad_v1.pending_cap = 512;
        assert!(bad_v1.validate_deferred_config().is_err());

        let mut bad_zero = m15_arr.clone();
        bad_zero.deferred_maintenance = true;
        bad_zero.pending_cap = 0;
        assert!(bad_zero.validate_deferred_config().is_err());

        let mut bad_large = m15_arr.clone();
        bad_large.deferred_maintenance = true;
        bad_large.pending_cap = crate::runtime::hnsw::HNSW_MAX_PENDING_CAP + 1;
        assert!(bad_large.validate_deferred_config().is_err());

        let mut good_deferred = m15_arr;
        good_deferred.deferred_maintenance = true;
        good_deferred.pending_cap = 512;
        assert!(good_deferred.validate_deferred_config().is_ok());
        assert_eq!(good_deferred.drain_trigger(), 256);
    }

    #[test]
    fn pending_key_space_disjoint_and_record_codec_round_trip() {
        let rel = RelationId(99);
        let (k1, _) = encode_compound_key(&sample_compound_key(1, 1, 0)).unwrap();
        let rev_l0 = encode_rev_key_raw(rel, 0, &k1, &k1);
        let (_, rev_hi) = encode_all_rev_bounds(rel);
        let tk = vec![DataValue::from(1i64)];
        let pend_k = encode_pending_key(rel, &tk);
        let (pend_lo, pend_hi) = encode_all_pending_bounds(rel);

        assert!(rev_l0 < rev_hi);
        assert_eq!(rev_hi, pend_lo);
        assert!(pend_lo < pend_k);
        assert!(pend_k < pend_hi);
        assert_eq!(
            split_pending_key(&pend_k).unwrap(),
            encode_tuple_key(&tk).as_slice()
        );

        // F32 multi-vector upsert round-trip
        let rec_f32 = V2PendingRecord {
            commit_tt: 12345,
            op: V2PendingOp::Upsert(vec![
                V2PendingEntry {
                    field: 1,
                    sub_idx: -1,
                    vec: Vector::F32(Array1::from_vec(vec![1.0, -2.5, 3.25])),
                },
                V2PendingEntry {
                    field: 2,
                    sub_idx: 0,
                    vec: Vector::F32(Array1::from_vec(vec![0.5, 0.25, -1.0])),
                },
            ]),
        };
        let encoded_f32 = rec_f32.encode(VecElementType::F32, 3).unwrap();
        assert_eq!(encoded_f32.len(), 16 + 2 * (6 + 3 * 4));
        let decoded_f32 = V2PendingRecord::decode(&encoded_f32, VecElementType::F32, 3).unwrap();
        assert_eq!(rec_f32, decoded_f32);

        // F64 upsert round-trip
        let rec_f64 = V2PendingRecord {
            commit_tt: 0,
            op: V2PendingOp::Upsert(vec![V2PendingEntry {
                field: 1,
                sub_idx: -1,
                vec: Vector::F64(Array1::from_vec(vec![1.5, -2.25])),
            }]),
        };
        let encoded_f64 = rec_f64.encode(VecElementType::F64, 2).unwrap();
        assert_eq!(encoded_f64.len(), 16 + (6 + 2 * 8));
        assert_eq!(
            V2PendingRecord::decode(&encoded_f64, VecElementType::F64, 2).unwrap(),
            rec_f64
        );

        // Delete tombstone round-trip
        let rec_del = V2PendingRecord {
            commit_tt: 777,
            op: V2PendingOp::Delete,
        };
        let encoded_del = rec_del.encode(VecElementType::F32, 3).unwrap();
        assert_eq!(encoded_del.len(), 16);
        assert_eq!(
            V2PendingRecord::decode(&encoded_del, VecElementType::F32, 3).unwrap(),
            rec_del
        );

        // Strict corruption checks
        assert!(V2PendingRecord::decode(&encoded_del[..15], VecElementType::F32, 3).is_err());
        let mut bad = encoded_f32.clone();
        bad[0] = 0x02; // bad version
        assert!(V2PendingRecord::decode(&bad, VecElementType::F32, 3).is_err());
        let mut bad = encoded_f32.clone();
        bad[1] = 0x03; // bad op
        assert!(V2PendingRecord::decode(&bad, VecElementType::F32, 3).is_err());
        let mut bad = encoded_f32.clone();
        bad[3] = 0x01; // non-zero reserved
        assert!(V2PendingRecord::decode(&bad, VecElementType::F32, 3).is_err());
        // dtype mismatch
        assert!(V2PendingRecord::decode(&encoded_f32, VecElementType::F64, 3).is_err());
        // dim mismatch
        assert!(V2PendingRecord::decode(&encoded_f32, VecElementType::F32, 4).is_err());
        // trailing byte
        let mut bad = encoded_f32.clone();
        bad.push(0);
        assert!(V2PendingRecord::decode(&bad, VecElementType::F32, 3).is_err());
        // Delete with trailing byte
        let mut bad_del = encoded_del.clone();
        bad_del.push(0);
        assert!(V2PendingRecord::decode(&bad_del, VecElementType::F32, 3).is_err());
    }
}
