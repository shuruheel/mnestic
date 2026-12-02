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
//! - `OUT`:    `[RelId][encode(layer <= 0)][encode(tuple_key...)][encode(field)][encode(sub_idx)]`
//! - `Canary`: `[RelId][encode(1i64)]`
//! - `REV`:    `[RelId][encode(2i64)][encode(layer <= 0)][dst_compound_bytes][src_compound_bytes]`

use crate::data::memcmp::MemCmpEncoder;
use crate::data::tuple::{decode_values_from_key_bytes, ENCODED_KEY_MIN_LEN};
use crate::data::value::DataValue;
use crate::runtime::hnsw::{decode_edge_destination, CompoundKey};
use crate::runtime::relation::RelationId;
use miette::{bail, miette, Result};
use ordered_float::OrderedFloat;

pub(crate) const V2_VERSION: u8 = 0x02;
pub(crate) const V2_FLAG_DIVERSE_PREFIX_VALID: u8 = 0x01;
pub(crate) const V2_HEADER_LEN: usize = 40;
pub(crate) const V2_ENTRY_HEADER_LEN: usize = 12;
pub(crate) const V2_CANARY_HEADER_LEN: usize = 9;

pub(crate) const V2_CANARY_TAG: i64 = 1;
pub(crate) const V2_REV_TAG: i64 = 2;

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

        // 3) Version 2 & unknown version 3
        let mut m_v2 = m_map.clone();
        m_v2.layout_version = HNSW_LAYOUT_V2;
        assert!(m_v2.is_layout_v2().unwrap());

        let mut m_v3 = m_map;
        m_v3.layout_version = 3;
        assert!(m_v3.is_layout_v2().is_err());
    }
}
