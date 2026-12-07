/*
 * Copyright 2026, The Mnestic Authors.
 *
 * This Source Code Form is subject to the terms of the Mozilla Public License, v. 2.0.
 * If a copy of the MPL was not distributed with this file,
 * You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! Dual-layout structural verifier for HNSW indexes (v1 and v2).
//!
//! The shipped check is [`SessionTx::hnsw_integrity_check`] (`integrity.rs`,
//! behind `::hnsw verify`): structured findings, scan continues past damage.
//! [`SessionTx::verify_hnsw_index`] wraps it for tests and returns the first
//! error-severity finding as `Err`. The first-error verifiers below it
//! (`verify_hnsw_index_v2`, `_v1`, `_v2_supplementary`) predate issue #56 and
//! are kept, test-only, as the failure corpus's baseline.

use super::layout_v2::{self, V2CanaryRecord, V2VertexRecord};
use super::*;
use std::collections::VecDeque;

mod integrity;
pub(crate) use integrity::sysop_poison;

#[derive(Debug, Clone)]
pub(crate) struct HnswVerifyReport {
    pub(crate) layout_version: u8,
    pub(crate) layer0_vertices: usize,
    pub(crate) total_out_edges: usize,
    pub(crate) top_level: Option<i64>,
    pub(crate) unreachable_from_ep: usize,
    pub(crate) bottom_layer_orphans: usize,
    pub(crate) diverse_prefix_checked: usize,
    /// Deferred-maintenance `PENDING` records.
    pub(crate) pending_records: usize,
}

impl SessionTx<'_> {
    /// Structurally verify an HNSW index on `orig` (both layouts) with
    /// [`Self::hnsw_integrity_check`]. Returns the first error-severity
    /// finding as an error; warnings (orphans, unreachable vertices, canary,
    /// degree cap) only show up in the counts.
    #[allow(dead_code)]
    pub(crate) fn verify_hnsw_index(
        &self,
        orig: &RelationHandle,
        idx: &RelationHandle,
        manifest: &HnswIndexManifest,
        filter: Option<&Vec<Bytecode>>,
    ) -> Result<HnswVerifyReport> {
        let rep = self.hnsw_integrity_check(
            orig,
            idx,
            manifest,
            filter,
            &FxHashSet::default(),
            usize::MAX,
            &crate::runtime::db::Poison::default(),
        )?;
        if let Some(f) = rep
            .findings
            .iter()
            .find(|f| f.severity == integrity::Severity::Error)
        {
            bail!(
                "HNSW verify: {} (layer {:?}, vertex {:?}, other {:?}): {}",
                f.code,
                f.layer,
                f.vertex,
                f.other,
                f.detail
            );
        }
        Ok(HnswVerifyReport {
            layout_version: rep.layout_version,
            layer0_vertices: rep.layer0_vertices,
            total_out_edges: rep.edges,
            top_level: rep.top_layer,
            unreachable_from_ep: rep.unreachable,
            bottom_layer_orphans: rep.orphans,
            diverse_prefix_checked: rep.diverse_prefix_checked,
            pending_records: rep.pending_records,
        })
    }

    #[cfg(test)]
    fn expected_base_vectors(
        &self,
        orig: &RelationHandle,
        manifest: &HnswIndexManifest,
        filter: Option<&Vec<Bytecode>>,
    ) -> Result<FxHashSet<CompoundKey>> {
        let key_len = orig.index_key_len();
        let mut expected = FxHashSet::default();
        let mut stack = Vec::new();
        for row in orig.scan_current(self) {
            let tuple = row?;
            if let Some(code) = filter {
                if !eval_bytecode_pred(code, &tuple, &mut stack, Default::default())? {
                    continue;
                }
            }
            for &field in &manifest.vec_fields {
                match tuple.get(field) {
                    Some(DataValue::Vec(_)) => {
                        expected.insert((tuple[..key_len].to_vec(), field, -1));
                    }
                    Some(DataValue::List(l)) => {
                        for (sidx, v) in l.iter().enumerate() {
                            if matches!(v, DataValue::Vec(_)) {
                                expected.insert((tuple[..key_len].to_vec(), field, sidx as i32));
                            }
                        }
                    }
                    _ => {}
                }
            }
        }
        Ok(expected)
    }

    #[cfg(test)]
    fn verify_hnsw_index_v2(
        &self,
        orig: &RelationHandle,
        idx: &RelationHandle,
        manifest: &HnswIndexManifest,
        filter: Option<&Vec<Bytecode>>,
    ) -> Result<HnswVerifyReport> {
        let key_len = orig.index_key_len();
        let expected_base = self.expected_base_vectors(orig, manifest, filter)?;

        // 1. Scan all OUT records.
        let (out_lo, out_hi) = layout_v2::encode_out_range_bounds(idx.id);
        let mut out_edges_by_layer: BTreeMap<i64, FxHashMap<Vec<u8>, Vec<Vec<u8>>>> =
            BTreeMap::new();
        let mut total_out_edges = 0usize;
        let mut top_level: Option<i64> = None;
        let mut diverse_prefix_checked = 0usize;
        let mut vec_cache = VectorCache::new(manifest.distance);

        self.idx_range_visit(idx, &out_lo, &out_hi, &mut |k, v| {
            let (layer, raw_src) = layout_v2::split_out_key(k)?;
            let rec = V2VertexRecord::decode(v)?;
            let cap = if layer == 0 {
                manifest.m_max0
            } else {
                manifest.m_max
            };
            if rec.entries.len() > cap {
                bail!(
                    "HNSW v2 verify: vertex on layer {} has degree {} > cap {}",
                    layer,
                    rec.entries.len(),
                    cap
                );
            }
            let mut seen_nbs = FxHashSet::default();
            for w in rec.entries.windows(2) {
                if w[0].sort_key() > w[1].sort_key() {
                    bail!(
                        "HNSW v2 verify: OUT entries not sorted on layer {}",
                        layer
                    );
                }
            }
            let mut nbs = Vec::with_capacity(rec.entries.len());
            for e in &rec.entries {
                if e.key_bytes.as_slice() == raw_src {
                    bail!("HNSW v2 verify: self-edge found on layer {}", layer);
                }
                if !seen_nbs.insert(e.key_bytes.clone()) {
                    bail!("HNSW v2 verify: duplicate neighbour on layer {}", layer);
                }
                nbs.push(e.key_bytes.clone());
            }

            // Verify `diverse_prefix` soundness when flag is set.
            if rec.diverse_prefix_valid() && rec.diverse_prefix > 0 {
                let prefix_len = rec.diverse_prefix as usize;
                let mut to_ensure = Vec::with_capacity(prefix_len);
                for e in &rec.entries[..prefix_len] {
                    to_ensure.push((e.key_bytes.clone(), e.tuple_key_len));
                }
                vec_cache.ensure_raw_keys(&to_ensure, orig, self)?;
                let mut prev: Vec<(&Vector, f64)> = Vec::with_capacity(prefix_len);
                for e in &rec.entries[..prefix_len] {
                    let v = vec_cache.get_raw_key(&e.key_bytes);
                    let vn = vec_cache.vec_norm_sq(v);
                    for &(pv, pn) in &prev {
                        let d_prev = vec_cache.dist_with_both_norms(pv, pn, v, vn);
                        if distance_is_closer(d_prev, e.dist) {
                            bail!(
                                "HNSW v2 verify: diverse_prefix violated on layer {} (d_prev={} < dist={})",
                                layer,
                                d_prev,
                                e.dist
                            );
                        }
                    }
                    prev.push((v, vn));
                }
                diverse_prefix_checked += 1;
            }

            top_level = Some(match top_level {
                Some(cur) => cur.min(layer),
                None => layer,
            });
            total_out_edges += nbs.len();
            out_edges_by_layer
                .entry(layer)
                .or_default()
                .insert(raw_src.to_vec(), nbs);
            Ok(true)
        })?;

        // 2. Scan all REV records and verify exact bijection with OUT.
        let (rev_lo, rev_hi) = layout_v2::encode_all_rev_bounds(idx.id);
        let mut rev_set: FxHashSet<(i64, Vec<u8>, Vec<u8>)> = FxHashSet::default();
        self.idx_range_visit(idx, &rev_lo, &rev_hi, &mut |k, v| {
            if !v.is_empty() {
                bail!(
                    "HNSW v2 verify: REV row has non-empty value ({} bytes)",
                    v.len()
                );
            }
            let (layer, dst_src) = layout_v2::split_rev_key(k)?;
            let (dst, src) = layout_v2::split_rev_dst_src(dst_src, key_len)?;
            if !rev_set.insert((layer, dst.to_vec(), src.to_vec())) {
                bail!("HNSW v2 verify: duplicate REV row on layer {}", layer);
            }
            Ok(true)
        })?;

        let mut expected_rev_count = 0usize;
        for (&layer, adj) in &out_edges_by_layer {
            for (src, nbs) in adj {
                for dst in nbs {
                    expected_rev_count += 1;
                    if !rev_set.contains(&(layer, dst.clone(), src.clone())) {
                        bail!(
                            "HNSW v2 verify: missing REV row for OUT edge on layer {}",
                            layer
                        );
                    }
                }
            }
        }
        if rev_set.len() != expected_rev_count {
            bail!(
                "HNSW v2 verify: REV count {} != OUT edge count {}",
                rev_set.len(),
                expected_rev_count
            );
        }

        // 3. Check Canary liveness.
        let canary_key = layout_v2::encode_canary_key(idx.id);
        let canary_opt = self.idx_get(idx, &canary_key)?;
        match (top_level, canary_opt) {
            (None, None) => {}
            (None, Some(_)) => {
                bail!("HNSW v2 verify: Canary present in empty index");
            }
            (Some(actual_top), None) => {
                bail!(
                    "HNSW v2 verify: missing Canary for non-empty index (top_level={})",
                    actual_top
                );
            }
            (Some(actual_top), Some(bytes)) => {
                let canary = V2CanaryRecord::decode(&bytes)?;
                if canary.top_level != actual_top {
                    bail!(
                        "HNSW v2 verify: Canary top_level {} != actual top_level {}",
                        canary.top_level,
                        actual_top
                    );
                }
                let exists_at_top = out_edges_by_layer
                    .get(&actual_top)
                    .is_some_and(|m| m.contains_key(&canary.ep_key_bytes));
                if !exists_at_top {
                    bail!(
                        "HNSW v2 verify: Canary ep_key_bytes does not exist at layer {}",
                        actual_top
                    );
                }
            }
        }

        // 4. Verify layer-0 presence, zero bottom-layer orphans, and reachability.
        let empty_map = FxHashMap::default();
        let l0 = out_edges_by_layer.get(&0).unwrap_or(&empty_map);
        let mut l0_decoded: FxHashSet<CompoundKey> = FxHashSet::default();
        for raw_k in l0.keys() {
            l0_decoded.insert(layout_v2::decode_compound_key(raw_k, key_len)?);
        }
        if l0_decoded != expected_base {
            bail!(
                "HNSW v2 verify: layer-0 vertex set ({}) != expected base vectors ({})",
                l0_decoded.len(),
                expected_base.len()
            );
        }

        let mut bottom_layer_orphans = 0usize;
        if l0.len() > 1 {
            let mut in_deg: FxHashMap<&[u8], usize> = FxHashMap::default();
            for nbs in l0.values() {
                for dst in nbs {
                    *in_deg.entry(dst.as_slice()).or_insert(0) += 1;
                }
            }
            for k in l0.keys() {
                if in_deg.get(k.as_slice()).copied().unwrap_or(0) == 0 {
                    bottom_layer_orphans += 1;
                }
            }
        }

        let mut unreachable_from_ep = 0usize;
        if let Some((_, ep_bytes, _, _)) = self.hnsw_find_entry_point_v2(orig, idx)? {
            let mut seen: FxHashSet<&[u8]> = FxHashSet::default();
            let mut q = VecDeque::new();
            if l0.contains_key(&ep_bytes) {
                seen.insert(ep_bytes.as_slice());
                q.push_back(ep_bytes.as_slice());
            }
            while let Some(u) = q.pop_front() {
                if let Some(nbs) = l0.get(u) {
                    for v in nbs {
                        if seen.insert(v.as_slice()) {
                            q.push_back(v.as_slice());
                        }
                    }
                }
            }
            unreachable_from_ep = l0.len().saturating_sub(seen.len());
        }

        Ok(HnswVerifyReport {
            pending_records: 0,
            layout_version: HNSW_LAYOUT_V2,
            layer0_vertices: l0.len(),
            total_out_edges,
            top_level,
            unreachable_from_ep,
            bottom_layer_orphans,
            diverse_prefix_checked,
        })
    }

    #[cfg(test)]
    fn verify_hnsw_index_v1(
        &self,
        orig: &RelationHandle,
        idx: &RelationHandle,
        manifest: &HnswIndexManifest,
        filter: Option<&Vec<Bytecode>>,
    ) -> Result<HnswVerifyReport> {
        let key_len = orig.index_key_len();
        let expected_base = self.expected_base_vectors(orig, manifest, filter)?;
        let mut l0_adj: FxHashMap<CompoundKey, Vec<CompoundKey>> = FxHashMap::default();
        let mut top_level: Option<i64> = None;
        let mut total_out_edges = 0usize;

        for ck in &expected_base {
            let mut nbs = Vec::new();
            for (nb, _) in self.hnsw_get_neighbours(ck, 0, idx, false)? {
                nbs.push(nb);
            }
            if nbs.len() > manifest.m_max0 {
                bail!(
                    "HNSW v1 verify: vertex degree {} > m_max0 {}",
                    nbs.len(),
                    manifest.m_max0
                );
            }
            total_out_edges += nbs.len();
            l0_adj.insert(ck.clone(), nbs);
        }

        let ep_res = idx
            .scan_bounded_prefix(
                self,
                &[],
                &[DataValue::from(i64::MIN)],
                &[DataValue::from(1)],
            )
            .next();
        let mut unreachable_from_ep = 0usize;
        if let Some(ep) = ep_res {
            let ep = ep?;
            let bl = ep[0].get_int().unwrap();
            top_level = Some(bl);
            if let Some(ep_idx) = ep[key_len + 1].get_int() {
                let ep_ck = (
                    ep[1..key_len + 1].to_vec(),
                    ep_idx as usize,
                    ep[key_len + 2].get_int().unwrap() as i32,
                );
                let mut seen: FxHashSet<&CompoundKey> = FxHashSet::default();
                let mut q = VecDeque::new();
                if l0_adj.contains_key(&ep_ck) {
                    seen.insert(&ep_ck);
                    q.push_back(&ep_ck);
                }
                while let Some(u) = q.pop_front() {
                    if let Some(nbs) = l0_adj.get(u) {
                        for v in nbs {
                            if seen.insert(v) {
                                q.push_back(v);
                            }
                        }
                    }
                }
                unreachable_from_ep = l0_adj.len().saturating_sub(seen.len());
            }
        }

        let mut bottom_layer_orphans = 0usize;
        if l0_adj.len() > 1 {
            let mut in_deg: FxHashMap<&CompoundKey, usize> = FxHashMap::default();
            for nbs in l0_adj.values() {
                for dst in nbs {
                    *in_deg.entry(dst).or_insert(0) += 1;
                }
            }
            for k in l0_adj.keys() {
                if in_deg.get(k).copied().unwrap_or(0) == 0 {
                    bottom_layer_orphans += 1;
                }
            }
        }

        Ok(HnswVerifyReport {
            pending_records: 0,
            layout_version: HNSW_LAYOUT_V1,
            layer0_vertices: l0_adj.len(),
            total_out_edges,
            top_level,
            unreachable_from_ep,
            bottom_layer_orphans,
            diverse_prefix_checked: 0,
        })
    }
}

/// Counts from [`SessionTx::verify_hnsw_index_v2_supplementary`].
#[cfg(test)]
#[derive(Debug, Clone, Default)]
pub(crate) struct HnswV2SupplementaryReport {
    /// `OUT` records seen, over all layers.
    pub(crate) out_records: usize,
    /// Neighbour entries whose destination vertex was looked up.
    pub(crate) edges_checked: usize,
    /// Layer-0 vertices whose `vec_hash` was compared with the base row.
    pub(crate) hashes_checked: usize,
    /// Layer-0 vertices skipped by the base-row hash check (`exempt_tuple_keys`).
    pub(crate) hashes_exempt: usize,
}

#[cfg(test)]
impl SessionTx<'_> {
    /// Layout-v2 invariants that [`Self::verify_hnsw_index_v2`] does not check
    /// (issue #56 phase 1; see `docs/specs/hnsw-integrity-verification.md`).
    /// Returns an error on the first violation, like the main verifier:
    ///
    /// 1. every `OUT` neighbour entry names a vertex that has its own `OUT`
    ///    record on the same layer (no dangling neighbour);
    /// 2. a vertex on layer `L < 0` also has an `OUT` record on layer `L + 1`,
    ///    so each vertex occupies a contiguous run of layers ending at 0;
    /// 3. every `OUT` record of a vertex carries the same `vec_hash`, and on
    ///    layer 0 it equals the hash of the vector the base row holds now.
    ///
    /// `exempt_tuple_keys` (raw memcmp tuple-key bytes) skips the base-row half
    /// of check 3 for rows whose graph state may legitimately lag the base
    /// relation (deferred-maintenance `PENDING` rows). Checks 1 and 2 and the
    /// cross-layer half of check 3 apply to every vertex.
    ///
    /// Read-only. Two sequential scans of the `OUT` subspace and one of the
    /// base relation; memory is one entry (key bytes and 32-byte hash) per
    /// `OUT` record.
    pub(crate) fn verify_hnsw_index_v2_supplementary(
        &self,
        orig: &RelationHandle,
        idx: &RelationHandle,
        manifest: &HnswIndexManifest,
        filter: Option<&Vec<Bytecode>>,
        exempt_tuple_keys: &FxHashSet<Vec<u8>>,
    ) -> Result<HnswV2SupplementaryReport> {
        let key_len = orig.index_key_len();
        let mut report = HnswV2SupplementaryReport::default();
        let (out_lo, out_hi) = layout_v2::encode_out_range_bounds(idx.id);

        // Pass 1: every (layer, vertex) and its vec_hash.
        let mut vertices: FxHashMap<(i64, Vec<u8>), [u8; 32]> = FxHashMap::default();
        self.idx_range_visit(idx, &out_lo, &out_hi, &mut |k, v| {
            let (layer, raw_ck) = layout_v2::split_out_key(k)?;
            let vec_hash = V2VertexRecord::decode_vec_hash(v)?;
            vertices.insert((layer, raw_ck.to_vec()), vec_hash);
            report.out_records += 1;
            Ok(true)
        })?;

        // Checks 2 and 3 (cross-layer half).
        for ((layer, raw_ck), vec_hash) in &vertices {
            if *layer == 0 {
                continue;
            }
            let above = (layer + 1, raw_ck.clone());
            if !vertices.contains_key(&above) {
                bail!(
                    "HNSW v2 verify: vertex {:?} on layer {} has no OUT record on layer {}",
                    layout_v2::decode_compound_key(raw_ck, key_len)?,
                    layer,
                    layer + 1
                );
            }
            let l0_hash = vertices.get(&(0, raw_ck.clone()));
            if l0_hash.is_some_and(|h| h != vec_hash) {
                bail!(
                    "HNSW v2 verify: vertex {:?} has a different vec_hash on layer {} than on layer 0",
                    layout_v2::decode_compound_key(raw_ck, key_len)?,
                    layer
                );
            }
        }

        // Pass 2, check 1: every neighbour entry names an existing vertex.
        let mut dangling: Option<(i64, Vec<u8>, Vec<u8>)> = None;
        self.idx_range_visit(idx, &out_lo, &out_hi, &mut |k, v| {
            let (layer, raw_src) = layout_v2::split_out_key(k)?;
            let rec = V2VertexRecord::decode(v)?;
            for e in rec.entries {
                report.edges_checked += 1;
                if !vertices.contains_key(&(layer, e.key_bytes.clone())) {
                    dangling = Some((layer, raw_src.to_vec(), e.key_bytes));
                    return Ok(false);
                }
            }
            Ok(true)
        })?;
        if let Some((layer, src, dst)) = dangling {
            bail!(
                "HNSW v2 verify: dangling neighbour on layer {}: {:?} -> {:?} (no OUT record for the destination)",
                layer,
                layout_v2::decode_compound_key(&src, key_len)?,
                layout_v2::decode_compound_key(&dst, key_len)?
            );
        }

        // Check 3 (base half): layer-0 vec_hash equals the base row's vector.
        let mut stack = Vec::new();
        for row in orig.scan_current(self) {
            let tuple = row?;
            if let Some(code) = filter {
                if !eval_bytecode_pred(code, &tuple, &mut stack, Default::default())? {
                    continue;
                }
            }
            let mut base_vecs: Vec<(usize, i32, &Vector)> = Vec::new();
            for &field in &manifest.vec_fields {
                match tuple.get(field) {
                    Some(DataValue::Vec(v)) => base_vecs.push((field, -1, v)),
                    Some(DataValue::List(l)) => {
                        for (sidx, el) in l.iter().enumerate() {
                            if let DataValue::Vec(v) = el {
                                base_vecs.push((field, sidx as i32, v));
                            }
                        }
                    }
                    _ => {}
                }
            }
            for (field, sub, vec) in base_vecs {
                let ck: CompoundKey = (tuple[..key_len].to_vec(), field, sub);
                let (raw_ck, tlen) = layout_v2::encode_compound_key(&ck)?;
                // Presence is checked by `verify_hnsw_index_v2` (layer-0 set equality).
                let Some(stored) = vertices.get(&(0, raw_ck.clone())) else {
                    continue;
                };
                if !exempt_tuple_keys.is_empty()
                    && exempt_tuple_keys.contains(&raw_ck[..tlen as usize])
                {
                    report.hashes_exempt += 1;
                    continue;
                }
                let base_hash = vec.get_hash();
                if stored.as_slice() != base_hash.as_ref() {
                    bail!(
                        "HNSW v2 verify: vertex {:?} vec_hash does not match the base row's vector",
                        ck
                    );
                }
                report.hashes_checked += 1;
            }
        }
        Ok(report)
    }
}

#[cfg(all(test, feature = "storage-sqlite"))]
mod corpus;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runtime::hnsw::{TestHnswLayoutGuard, HNSW_LAYOUT_V1, HNSW_LAYOUT_V2};
    use crate::{DbInstance, ScriptMutability};
    use rand::rngs::StdRng;
    use rand::{Rng, SeedableRng};

    fn run(db: &DbInstance, script: &str) -> crate::NamedRows {
        db.run_script(script, Default::default(), ScriptMutability::Mutable)
            .unwrap_or_else(|e| panic!("script failed: {e:?}\n--- script ---\n{script}"))
    }

    fn run_params(
        db: &DbInstance,
        script: &str,
        params: BTreeMap<String, DataValue>,
    ) -> crate::NamedRows {
        db.run_script(script, params, ScriptMutability::Mutable)
            .unwrap_or_else(|e| panic!("script failed: {e:?}\n--- script ---\n{script}"))
    }

    fn verify_index(db: &DbInstance, rel: &str, idx: &str) -> HnswVerifyReport {
        match db {
            DbInstance::Mem(inner) => {
                let tx = inner.transact().unwrap();
                let orig = tx.get_relation(rel, false).unwrap();
                let (idx_handle, manifest) = orig.hnsw_indices.get(idx).unwrap();
                let filters = SessionTx::make_hnsw_filters(&orig).unwrap();
                tx.verify_hnsw_index(&orig, idx_handle, manifest, filters.get(idx))
                    .unwrap()
            }
            #[cfg(feature = "storage-rocksdb")]
            DbInstance::RocksDb(inner) => {
                let tx = inner.transact().unwrap();
                let orig = tx.get_relation(rel, false).unwrap();
                let (idx_handle, manifest) = orig.hnsw_indices.get(idx).unwrap();
                let filters = SessionTx::make_hnsw_filters(&orig).unwrap();
                tx.verify_hnsw_index(&orig, idx_handle, manifest, filters.get(idx))
                    .unwrap()
            }
            #[cfg(feature = "storage-sqlite")]
            DbInstance::Sqlite(inner) => {
                let tx = inner.transact().unwrap();
                let orig = tx.get_relation(rel, false).unwrap();
                let (idx_handle, manifest) = orig.hnsw_indices.get(idx).unwrap();
                let filters = SessionTx::make_hnsw_filters(&orig).unwrap();
                tx.verify_hnsw_index(&orig, idx_handle, manifest, filters.get(idx))
                    .unwrap()
            }
            #[allow(unreachable_patterns)]
            _ => panic!("unsupported backend in verify_index"),
        }
    }

    fn gen_unit_vec(rng: &mut StdRng, dim: usize) -> DataValue {
        let mut v: Vec<f32> = (0..dim).map(|_| rng.gen_range(-1.0f32..1.0f32)).collect();
        let norm = v
            .iter()
            .map(|x| (*x as f64) * (*x as f64))
            .sum::<f64>()
            .sqrt();
        if norm > 0.0 {
            for x in &mut v {
                *x = (*x as f64 / norm) as f32;
            }
        }
        DataValue::Vec(Vector::F32(ndarray::Array1::from(v)))
    }

    fn exact_top_k(vecs: &[(i64, Vec<f32>)], query: &[f32], k: usize) -> FxHashSet<i64> {
        let mut scored: Vec<(f64, i64)> = vecs
            .iter()
            .map(|(id, v)| {
                let mut dot = 0.0f64;
                let mut na = 0.0f64;
                let mut nb = 0.0f64;
                for (&a, &b) in v.iter().zip(query.iter()) {
                    dot += (a as f64) * (b as f64);
                    na += (a as f64) * (a as f64);
                    nb += (b as f64) * (b as f64);
                }
                let d = cosine_distance(na, nb, dot);
                (d, *id)
            })
            .collect();
        scored.sort_by(|a, b| {
            OrderedFloat(a.0)
                .cmp(&OrderedFloat(b.0))
                .then_with(|| a.1.cmp(&b.1))
        });
        scored.into_iter().take(k).map(|(_, id)| id).collect()
    }

    #[test]
    fn v2_structural_verification_and_diverse_prefix_soundness() {
        for extend_candidates in [false, true] {
            for is_txtime in [false, true] {
                let _g = TestHnswLayoutGuard::set(HNSW_LAYOUT_V2);
                let db = DbInstance::new("mem", "", "").unwrap();
                if is_txtime {
                    run(&db, ":create pts { id: Int, at: TxTime => v: <F32; 16> }");
                } else {
                    run(&db, ":create pts { id: Int => v: <F32; 16> }");
                }
                run(
                    &db,
                    &format!(
                        "::hnsw create pts:idx {{ fields: [v], dim: 16, m: 6, dtype: F32, \
                         distance: Cosine, ef_construction: 32, extend_candidates: {extend_candidates}, \
                         keep_pruned_connections: true }}"
                    ),
                );
                let mut rng = StdRng::seed_from_u64(42);
                // Insert 80 rows in 10-row batches (forces repeated shrinks & diverse_prefix use).
                for batch in 0..8 {
                    let rows: Vec<DataValue> = (0..10)
                        .map(|j| {
                            let id = (batch * 10 + j) as i64;
                            DataValue::List(vec![DataValue::from(id), gen_unit_vec(&mut rng, 16)])
                        })
                        .collect();
                    let mut params = BTreeMap::new();
                    params.insert("rows".to_string(), DataValue::List(rows));
                    run_params(&db, "?[id, v] <- $rows :put pts { id => v }", params);
                }
                let rep = verify_index(&db, "pts", "idx");
                assert_eq!(rep.layout_version, HNSW_LAYOUT_V2);
                assert_eq!(rep.layer0_vertices, 80);
                assert_eq!(rep.bottom_layer_orphans, 0);
                assert_eq!(rep.unreachable_from_ep, 0);
                if !extend_candidates {
                    assert!(
                        rep.diverse_prefix_checked > 0,
                        "expected diverse_prefix to be populated and verified"
                    );
                }

                // Replace 20 rows and delete 20 rows (exercises fused v2 removal & repair).
                let replace_rows: Vec<DataValue> = (0..20)
                    .map(|id| {
                        DataValue::List(vec![
                            DataValue::from(id as i64),
                            gen_unit_vec(&mut rng, 16),
                        ])
                    })
                    .collect();
                let mut params = BTreeMap::new();
                params.insert("rows".to_string(), DataValue::List(replace_rows));
                run_params(&db, "?[id, v] <- $rows :put pts { id => v }", params);

                let del_rows: Vec<DataValue> = (20..40)
                    .map(|id| DataValue::List(vec![DataValue::from(id as i64)]))
                    .collect();
                let mut del_params = BTreeMap::new();
                del_params.insert("rows".to_string(), DataValue::List(del_rows));
                run_params(&db, "?[id] <- $rows :rm pts { id }", del_params);

                let rep2 = verify_index(&db, "pts", "idx");
                assert_eq!(rep2.layout_version, HNSW_LAYOUT_V2);
                assert_eq!(rep2.layer0_vertices, 60);
                assert_eq!(rep2.bottom_layer_orphans, 0);
                assert_eq!(rep2.unreachable_from_ep, 0);

                // 100% self-recall on all 60 surviving rows.
                let all = run(&db, "?[id, v] := *pts{id, v}");
                assert_eq!(all.rows.len(), 60);
                for row in &all.rows {
                    let id = row[0].get_int().unwrap();
                    let mut qparams = BTreeMap::new();
                    qparams.insert("q".to_string(), row[1].clone());
                    let res = run_params(
                        &db,
                        "?[id] := ~pts:idx{id | query: $q, k: 1, ef: 32}",
                        qparams,
                    );
                    assert_eq!(
                        res.rows.first().and_then(|r| r[0].get_int()),
                        Some(id),
                        "self-recall failed for id={id} (extend={extend_candidates}, txtime={is_txtime})"
                    );
                }
            }
        }
    }

    #[test]
    fn v1_v2_coexistence_reindex_upgrade_and_unknown_version_rejection() {
        for is_txtime in [false, true] {
            let db = DbInstance::new("mem", "", "").unwrap();
            if is_txtime {
                run(&db, ":create docs { id: Int, at: TxTime => v: <F32; 8> }");
            } else {
                run(&db, ":create docs { id: Int => v: <F32; 8> }");
            }
            let mut rng = StdRng::seed_from_u64(77);
            let rows: Vec<DataValue> = (0..30)
                .map(|id| {
                    DataValue::List(vec![DataValue::from(id as i64), gen_unit_vec(&mut rng, 8)])
                })
                .collect();
            let mut params = BTreeMap::new();
            params.insert("rows".to_string(), DataValue::List(rows));
            run_params(&db, "?[id, v] <- $rows :put docs { id => v }", params);

            // Create idx_v1 under layout v1.
            {
                let _g = TestHnswLayoutGuard::set(HNSW_LAYOUT_V1);
                run(
                    &db,
                    "::hnsw create docs:idx_v1 { fields: [v], dim: 8, m: 8, dtype: F32, \
                     distance: Cosine, ef_construction: 32 }",
                );
            }
            // Create idx_v2 under layout v2 on the same relation.
            {
                let _g = TestHnswLayoutGuard::set(HNSW_LAYOUT_V2);
                run(
                    &db,
                    "::hnsw create docs:idx_v2 { fields: [v], dim: 8, m: 8, dtype: F32, \
                     distance: Cosine, ef_construction: 32 }",
                );
            }

            // Verify ::indices reports layout_version 1 and 2 respectively.
            let indices = run(&db, "::indices docs");
            let mut versions = BTreeMap::new();
            for row in &indices.rows {
                let name = row[0].get_str().unwrap().to_string();
                let meta = match &row[3] {
                    DataValue::Json(j) => j.0.clone(),
                    other => panic!("expected json meta, got {other:?}"),
                };
                versions.insert(name, meta["layout_version"].as_u64().unwrap());
            }
            assert_eq!(versions.get("idx_v1"), Some(&1));
            assert_eq!(versions.get("idx_v2"), Some(&2));

            // Coexistence: insert, update, delete affect both v1 and v2 cleanly.
            let more: Vec<DataValue> = (30..45)
                .map(|id| {
                    DataValue::List(vec![DataValue::from(id as i64), gen_unit_vec(&mut rng, 8)])
                })
                .collect();
            let mut p2 = BTreeMap::new();
            p2.insert("rows".to_string(), DataValue::List(more));
            run_params(&db, "?[id, v] <- $rows :put docs { id => v }", p2);
            run(&db, "?[id] <- [[0], [1], [2]] :rm docs { id }");

            let r1 = verify_index(&db, "docs", "idx_v1");
            let r2 = verify_index(&db, "docs", "idx_v2");
            assert_eq!(r1.layout_version, 1);
            assert_eq!(r2.layout_version, 2);
            assert_eq!(r1.layer0_vertices, 42);
            assert_eq!(r2.layer0_vertices, 42);
            assert_eq!(r1.bottom_layer_orphans, 0);
            assert_eq!(r2.bottom_layer_orphans, 0);

            // Explicit ::reindex upgrades idx_v1 -> layout_version 2 atomically.
            run(&db, "::reindex docs");
            let indices_after = run(&db, "::indices docs");
            for row in &indices_after.rows {
                let meta = match &row[3] {
                    DataValue::Json(j) => j.0.clone(),
                    other => panic!("expected json meta, got {other:?}"),
                };
                assert_eq!(meta["layout_version"].as_u64(), Some(2));
            }
            let r1_after = verify_index(&db, "docs", "idx_v1");
            let r2_after = verify_index(&db, "docs", "idx_v2");
            assert_eq!(r1_after.layout_version, 2);
            assert_eq!(r2_after.layout_version, 2);
            assert_eq!(r1_after.layer0_vertices, 42);
            assert_eq!(r1_after.bottom_layer_orphans, 0);
            assert_eq!(r1_after.unreachable_from_ep, 0);
        }

        // Verify an unknown layout_version (4: 3 is a deferred v2 index on disk) fails loudly on read, write, and reindex.
        let db = DbInstance::new("mem", "", "").unwrap();
        run(&db, ":create bad { id: Int => v: <F32; 4> }");
        {
            let _g = TestHnswLayoutGuard::set(HNSW_LAYOUT_V2);
            run(
                &db,
                "::hnsw create bad:idx { fields: [v], dim: 4, m: 4, dtype: F32, \
                 distance: L2, ef_construction: 16 }",
            );
        }
        // Mutate persisted manifest to layout_version = 4 directly.
        if let DbInstance::Mem(inner) = &db {
            use crate::data::tuple::TupleT;
            use crate::runtime::relation::RelationId;
            use rmp_serde::Serializer;
            use serde::Serialize;

            let mut tx = inner.transact_write().unwrap();
            let mut rel = tx.get_relation("bad", true).unwrap();
            rel.hnsw_indices.get_mut("idx").unwrap().1.layout_version = 4;
            let k = vec![DataValue::from("bad")].encode_as_key(RelationId::SYSTEM);
            let mut v = vec![];
            rel.serialize(&mut Serializer::new(&mut v).with_struct_map())
                .unwrap();
            tx.store_tx.put(&k, &v).unwrap();
            tx.commit_tx().unwrap();
        }
        let read_err = db
            .run_script(
                "?[id] := ~bad:idx{id | query: vec([1.0, 0.0, 0.0, 0.0]), k: 1, ef: 8}",
                Default::default(),
                ScriptMutability::Immutable,
            )
            .unwrap_err();
        assert!(read_err
            .to_string()
            .contains("unsupported HNSW layout version 4"));

        let write_err = db
            .run_script(
                "?[id, v] := id = 1, v = vec([1.0, 0.0, 0.0, 0.0]) :put bad { id => v }",
                Default::default(),
                ScriptMutability::Mutable,
            )
            .unwrap_err();
        assert!(
            format!("{write_err:?}").contains("unsupported HNSW layout version 4"),
            "unexpected write_err: {write_err:?}"
        );

        let reindex_err = db
            .run_script(
                "::reindex bad",
                Default::default(),
                ScriptMutability::Mutable,
            )
            .unwrap_err();
        assert!(reindex_err
            .to_string()
            .contains("unsupported HNSW layout version 4"));
    }

    #[test]
    fn v2_oracle_parity_384d_and_1536d_plain_and_txtime() {
        for dim in [384usize, 1536usize] {
            for is_txtime in [false, true] {
                let mut rng = StdRng::seed_from_u64(1000 + dim as u64 + u64::from(is_txtime));
                let n = if dim == 384 { 120 } else { 60 };
                let raw_vecs: Vec<(i64, Vec<f32>)> = (0..n)
                    .map(|id| {
                        let mut v: Vec<f32> =
                            (0..dim).map(|_| rng.gen_range(-1.0f32..1.0f32)).collect();
                        let norm = v
                            .iter()
                            .map(|x| (*x as f64) * (*x as f64))
                            .sum::<f64>()
                            .sqrt();
                        for x in &mut v {
                            *x = (*x as f64 / norm) as f32;
                        }
                        (id as i64, v)
                    })
                    .collect();

                let mut recalls = [0.0f64; 2];
                for (slot, version) in [HNSW_LAYOUT_V1, HNSW_LAYOUT_V2].into_iter().enumerate() {
                    let _g = TestHnswLayoutGuard::set(version);
                    let db = DbInstance::new("mem", "", "").unwrap();
                    if is_txtime {
                        run(
                            &db,
                            &format!(":create emb {{ id: Int, at: TxTime => v: <F32; {dim}> }}"),
                        );
                    } else {
                        run(
                            &db,
                            &format!(":create emb {{ id: Int => v: <F32; {dim}> }}"),
                        );
                    }
                    run(
                        &db,
                        &format!(
                            "::hnsw create emb:idx {{ fields: [v], dim: {dim}, m: 16, dtype: F32, \
                             distance: Cosine, ef_construction: 64 }}"
                        ),
                    );
                    for chunk in raw_vecs.chunks(20) {
                        let rows: Vec<DataValue> = chunk
                            .iter()
                            .map(|(id, v)| {
                                DataValue::List(vec![
                                    DataValue::from(*id),
                                    DataValue::Vec(Vector::F32(ndarray::Array1::from(v.clone()))),
                                ])
                            })
                            .collect();
                        let mut params = BTreeMap::new();
                        params.insert("rows".to_string(), DataValue::List(rows));
                        run_params(&db, "?[id, v] <- $rows :put emb { id => v }", params);
                    }

                    let rep = verify_index(&db, "emb", "idx");
                    assert_eq!(rep.layout_version, version);
                    assert_eq!(rep.layer0_vertices, n);
                    assert_eq!(rep.bottom_layer_orphans, 0);
                    assert_eq!(rep.unreachable_from_ep, 0);

                    // Measure recall@10 across ef=64 on 10 random queries.
                    let mut hit = 0usize;
                    let queries = 10usize;
                    for qi in 0..queries {
                        let (_, ref qvec) = raw_vecs[qi * 3];
                        let truth = exact_top_k(&raw_vecs, qvec, 10);
                        let mut qp = BTreeMap::new();
                        qp.insert(
                            "q".to_string(),
                            DataValue::Vec(Vector::F32(ndarray::Array1::from(qvec.clone()))),
                        );
                        let res = run_params(
                            &db,
                            "?[id, d] := ~emb:idx{id | query: $q, k: 10, ef: 64, bind_distance: d} :order d",
                            qp,
                        );
                        // Self-recall check
                        assert_eq!(res.rows[0][0].get_int(), Some((qi * 3) as i64));
                        for r in &res.rows {
                            if truth.contains(&r[0].get_int().unwrap()) {
                                hit += 1;
                            }
                        }
                    }
                    recalls[slot] = hit as f64 / (queries * 10) as f64;
                }
                assert!(
                    recalls[1] >= 0.90,
                    "v2 recall@10 too low ({:.3}) at dim={dim}, txtime={is_txtime} (v1={:.3})",
                    recalls[1],
                    recalls[0]
                );
            }
        }
    }

    #[test]
    fn v2_plain_vector_cache_replacement_list_and_partial_filter() {
        let _g = TestHnswLayoutGuard::set(HNSW_LAYOUT_V2);
        let db = DbInstance::new("mem", "", "").unwrap();
        run(
            &db,
            ":create items { id: Int => active: Bool, vecs: [<F32; 4>] }",
        );
        run(
            &db,
            "::hnsw create items:idx { fields: [vecs], dim: 4, m: 4, dtype: F32, \
             distance: L2, ef_construction: 24, filter: active }",
        );

        // Single :put statement with duplicate key replacement + list truncation + filter toggle
        // exercises Decision 1's statement-scoped VectorCache eviction.
        // Note: CozoScript inline relations sort tuples lexicographically, so
        // `[vec([1,0,0,0])]` sorts after `[vec([0,0,0,1]), vec([0,0,1,0])]` and
        // is applied second for `id = 1`.
        run(
            &db,
            "?[id, active, vecs] <- [\
                [1, true, [vec([0.0, 0.0, 0.0, 1.0]), vec([0.0, 0.0, 1.0, 0.0])]], \
                [2, true, [vec([0.0, 1.0, 0.0, 0.0])]], \
                [3, false, [vec([0.0, 0.0, 0.0, 1.0])]], \
                [1, true, [vec([1.0, 0.0, 0.0, 0.0])]] \
             ] :put items { id => active, vecs }",
        );

        let rep = verify_index(&db, "items", "idx");
        assert_eq!(rep.layout_version, HNSW_LAYOUT_V2);
        assert_eq!(rep.layer0_vertices, 2); // id=1 (1 vec) + id=2 (1 vec); id=3 filtered out
        assert_eq!(rep.bottom_layer_orphans, 0);
        assert_eq!(rep.unreachable_from_ep, 0);

        // Query near [1,0,0,0] must find id=1 (replaced vector), NOT old [0,0,0,1].
        let res = run(
            &db,
            "?[id, d] := ~items:idx{id | query: vec([1.0, 0.0, 0.0, 0.0]), k: 2, ef: 16, bind_distance: d} :order d",
        );
        assert_eq!(res.rows[0][0].get_int(), Some(1));
        assert!(res.rows[0][1].get_float().unwrap() < 1e-6);

        // Activate id=3, deactivate id=2.
        run(
            &db,
            "?[id, active, vecs] <- [\
                [3, true, [vec([0.0, 1.0, 0.0, 0.0])]], \
                [2, false, [vec([0.0, 0.0, 1.0, 0.0])]] \
             ] :put items { id => active, vecs }",
        );
        let rep2 = verify_index(&db, "items", "idx");
        assert_eq!(rep2.layer0_vertices, 2);
        assert_eq!(rep2.bottom_layer_orphans, 0);
        assert_eq!(rep2.unreachable_from_ep, 0);
    }

    #[test]
    fn v2_incomplete_mutation_guard_blocks_commit_on_corrupt_out() {
        let _g = TestHnswLayoutGuard::set(HNSW_LAYOUT_V2);
        let db = DbInstance::new("mem", "", "").unwrap();
        run(&db, ":create g { id: Int => v: <F32; 2> }");
        run(
            &db,
            "::hnsw create g:idx { fields: [v], dim: 2, m: 4, dtype: F32, \
             distance: L2, ef_construction: 16 }",
        );
        run(
            &db,
            "?[id, v] <- [[1, vec([1.0, 0.0])], [2, vec([0.0, 1.0])]] :put g { id => v }",
        );

        let DbInstance::Mem(inner) = &db else {
            unreachable!()
        };
        let mut tx = inner.transact_write().unwrap();
        let orig = tx.get_relation("g", true).unwrap();
        let (idx_handle, manifest) = orig.hnsw_indices.get("idx").unwrap().clone();

        // Corrupt node 1's OUT record in this tx, then attempt removal of node 1.
        let ck1: CompoundKey = (vec![DataValue::from(1i64)], 1, -1);
        let out_k1 = layout_v2::encode_out_key(idx_handle.id, 0, &ck1).unwrap();
        tx.store_tx.put(&out_k1, &[0xFF, 0x00, 0x00]).unwrap();

        let err = tx.hnsw_remove(&manifest, &orig, &idx_handle, &[DataValue::from(1i64)]);
        assert!(err.is_err(), "corrupt OUT must fail removal");
        assert!(
            tx.hnsw_mutations_incomplete > 0,
            "hnsw_mutations_incomplete must remain non-zero on error"
        );
        assert!(
            tx.commit_tx().is_err(),
            "commit_tx must refuse commit while hnsw_mutations_incomplete > 0"
        );
        drop(tx);

        // Original committed graph must remain intact after abort.
        let rep = verify_index(&db, "g", "idx");
        assert_eq!(rep.layer0_vertices, 2);
        assert_eq!(rep.bottom_layer_orphans, 0);
    }

    /// Regression (bulk build reachability): `::hnsw create` over existing
    /// rows and `::reindex` use the flat bulk builder, which through 0.21.0
    /// had no path-preserving shrink, so at small `m` some rows became
    /// unreachable from the entry point and no search could return them (at
    /// m = 2 on 48 rows, most builds). Every rebuild must verify with zero
    /// unreachable vertices and full self-recall at a beam wider than the
    /// index, on both layouts. SQLite, so stored-relation paths are exercised.
    #[cfg(feature = "storage-sqlite")]
    #[test]
    fn bulk_build_reaches_every_row_at_small_m() {
        const N: i64 = 48;
        const DIM: usize = 8;
        let mut rng = StdRng::seed_from_u64(0xb01d);
        for layout in [HNSW_LAYOUT_V1, HNSW_LAYOUT_V2] {
            for m in [2usize, 4] {
                let dir = tempfile::tempdir().unwrap();
                let path = dir.path().join("bulk.db");
                let db = DbInstance::new("sqlite", path.to_str().unwrap(), "").unwrap();
                run(
                    &db,
                    &format!(":create pts {{ id: Int => v: <F32; {DIM}> }}"),
                );
                let rows: Vec<DataValue> = (0..N)
                    .map(|id| {
                        DataValue::List(vec![DataValue::from(id), gen_unit_vec(&mut rng, DIM)])
                    })
                    .collect();
                let params = BTreeMap::from([("rows".to_string(), DataValue::List(rows))]);
                run_params(&db, "?[id, v] <- $rows :put pts { id => v }", params);
                let create = format!(
                    "::hnsw create pts:idx {{ fields: [v], dim: {DIM}, m: {m}, dtype: F32, \
                     distance: L2, ef_construction: 32, layout: {layout} }}"
                );
                let all = run(&db, "?[id, v] := *pts{id, v}");
                for round in 0..15 {
                    // v1 can only be bulk-built by `::hnsw create`: `::reindex`
                    // upgrades to v2.
                    if round == 0 || layout == HNSW_LAYOUT_V1 {
                        if round > 0 {
                            run(&db, "::hnsw drop pts:idx");
                        }
                        run(&db, &create);
                    } else {
                        run(&db, "::reindex pts");
                    }
                    let ctx = format!("layout {layout} m {m} round {round}");
                    let rep = verify_index(&db, "pts", "idx");
                    assert_eq!(rep.layout_version, layout, "{ctx}");
                    assert_eq!(rep.layer0_vertices, N as usize, "{ctx}");
                    assert_eq!(rep.unreachable_from_ep, 0, "{ctx}");
                    assert_eq!(rep.bottom_layer_orphans, 0, "{ctx}");
                    let mut missed = vec![];
                    for row in &all.rows {
                        let params = BTreeMap::from([("q".to_string(), row[1].clone())]);
                        let hit = run_params(
                            &db,
                            "?[id] := ~pts:idx{id | query: $q, k: 1, ef: 64}",
                            params,
                        );
                        if hit.rows.first().map(|r| &r[0]) != Some(&row[0]) {
                            missed.push(row[0].clone());
                        }
                    }
                    assert!(missed.is_empty(), "{ctx}: self-search missed {missed:?}");
                }
            }
        }
    }
}
