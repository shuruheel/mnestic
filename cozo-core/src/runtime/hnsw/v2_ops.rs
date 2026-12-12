/*
 * Copyright 2026, The Mnestic Authors.
 *
 * This Source Code Form is subject to the terms of the Mozilla Public License, v. 2.0.
 * If a copy of the MPL was not distributed with this file,
 * You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! Incremental write, shrink, fused removal/repair, and TxTime presearch for
//! HNSW Graph Layout v2 (Packed Vertex Adjacency + Exact Reverse Edge Rows).

use super::layout_v2::{self, V2CanaryRecord, V2NeighbourEntry, V2VertexRecord};
use super::*;

impl SessionTx<'_> {
    fn check_removal_degree(
        &self,
        temporary: bool,
        out_key: &[u8],
        degree: usize,
        cap: usize,
        operation: &str,
    ) -> Result<()> {
        if degree <= cap {
            return Ok(());
        }
        // Planning and applying a repair read OUT separately. A concurrent
        // commit can consume the planned spare degree. Validate this exact
        // key against the write snapshot as the skipped put would have done.
        // A commit on an unrelated key must not hide an invalid plan.
        if !temporary && self.store_tx.read_skew_possible() {
            self.store_tx.get(out_key, true)?;
        }
        bail!("HNSW v2 internal error: {operation} produced degree {degree} > cap {cap}")
    }

    /// Layout v2 neighbour selection heuristic (§3.4).
    ///
    /// `candidates` MUST be sorted ascending by `(OrderedFloat(dist), key_bytes)`
    /// and deduplicated by `key_bytes` before calling.
    ///
    /// When `!manifest.extend_candidates && trusted_diverse_prefix > 0`, entries
    /// `0..trusted_diverse_prefix.min(m)` are seeded directly into `selected`
    /// without recomputing their pairwise distances.
    ///
    /// Returns `(entries_sorted, diverse_prefix_len)`.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn hnsw_select_neighbours_heuristic_v2(
        &self,
        q: &Vector,
        mut candidates: Vec<(Vec<u8>, u16, f64)>,
        m: usize,
        level: i64,
        manifest: &HnswIndexManifest,
        idx_table: &RelationHandle,
        orig_table: &RelationHandle,
        vec_cache: &mut VectorCache<'_, '_>,
        trusted_diverse_prefix: usize,
    ) -> Result<(Vec<V2NeighbourEntry>, usize)> {
        if manifest.extend_candidates && !candidates.is_empty() {
            let mut seen: FxHashSet<Vec<u8>> =
                candidates.iter().map(|(k, _, _)| k.clone()).collect();
            let out_keys: Vec<Vec<u8>> = candidates
                .iter()
                .map(|(k, _, _)| layout_v2::encode_out_key_raw(idx_table.id, level, k))
                .collect();
            let raw_outs = self.idx_multi_get(idx_table, &out_keys)?;
            let mut extra: Vec<(Vec<u8>, u16)> = Vec::new();
            for val_bytes in raw_outs.into_iter().flatten() {
                let rec = V2VertexRecord::decode(&val_bytes)?;
                for entry in rec.entries {
                    if seen.insert(entry.key_bytes.clone()) {
                        extra.push((entry.key_bytes, entry.tuple_key_len));
                    }
                }
            }
            if !extra.is_empty() {
                vec_cache.ensure_raw_keys(&extra, orig_table, self)?;
                let q_norm_sq = vec_cache.vec_norm_sq(q);
                for (k, tlen) in extra {
                    let d = vec_cache.v_dist_raw_with_norm(q, q_norm_sq, &k);
                    candidates.push((k, tlen, d));
                }
                candidates.sort_by(|a, b| {
                    OrderedFloat(a.2)
                        .cmp(&OrderedFloat(b.2))
                        .then_with(|| a.0.cmp(&b.0))
                });
            }
        }

        let ensure_list: Vec<(Vec<u8>, u16)> = candidates
            .iter()
            .map(|(k, tlen, _)| (k.clone(), *tlen))
            .collect();
        vec_cache.ensure_raw_keys(&ensure_list, orig_table, self)?;

        let effective_prefix = if manifest.extend_candidates {
            0
        } else {
            trusted_diverse_prefix.min(m).min(candidates.len())
        };

        let mut selected_vecs: Vec<(&Vector, f64)> = Vec::with_capacity(m);
        let mut chosen: Vec<(V2NeighbourEntry, bool)> = Vec::with_capacity(m);
        let mut discarded: Vec<V2NeighbourEntry> = Vec::new();

        for (idx, (key_bytes, tuple_key_len, cand_dist_to_q)) in candidates.into_iter().enumerate()
        {
            if chosen.len() >= m {
                break;
            }
            let cand_v = vec_cache.get_raw_key(&key_bytes);
            let cand_norm = vec_cache.vec_norm_sq(cand_v);
            if idx < effective_prefix {
                selected_vecs.push((cand_v, cand_norm));
                chosen.push((
                    V2NeighbourEntry {
                        dist: cand_dist_to_q,
                        tuple_key_len,
                        key_bytes,
                    },
                    true,
                ));
                continue;
            }
            let mut should_add = true;
            for &(existing_v, existing_norm) in &selected_vecs {
                let dist_to_existing =
                    vec_cache.dist_with_both_norms(existing_v, existing_norm, cand_v, cand_norm);
                if distance_is_closer(dist_to_existing, cand_dist_to_q) {
                    should_add = false;
                    break;
                }
            }
            if should_add {
                selected_vecs.push((cand_v, cand_norm));
                chosen.push((
                    V2NeighbourEntry {
                        dist: cand_dist_to_q,
                        tuple_key_len,
                        key_bytes,
                    },
                    true,
                ));
            } else if manifest.keep_pruned_connections {
                discarded.push(V2NeighbourEntry {
                    dist: cand_dist_to_q,
                    tuple_key_len,
                    key_bytes,
                });
            }
        }

        if manifest.keep_pruned_connections {
            for entry in discarded {
                if chosen.len() >= m {
                    break;
                }
                chosen.push((entry, false));
            }
        }

        chosen.sort_by(|a, b| a.0.sort_key().cmp(&b.0.sort_key()));
        let diverse_prefix_len = if manifest.extend_candidates {
            0
        } else {
            chosen.iter().take_while(|(_, is_div)| *is_div).count()
        };
        let entries = chosen.into_iter().map(|(e, _)| e).collect();
        Ok((entries, diverse_prefix_len))
    }

    /// Layout v2 incremental vector insert.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn hnsw_put_vector_v2(
        &mut self,
        tuple: &[DataValue],
        q: &Vector,
        idx: usize,
        subidx: i32,
        manifest: &HnswIndexManifest,
        orig_table: &RelationHandle,
        idx_table: &RelationHandle,
        vec_cache: &mut VectorCache<'_, '_>,
        presearch: Option<HnswPresearch>,
    ) -> Result<()> {
        let key_len = orig_table.index_key_len();
        let tuple_key = &tuple[..key_len];
        let inserted_key: CompoundKey = (tuple_key.to_vec(), idx, subidx);
        let (inserted_bytes, inserted_tlen) = layout_v2::encode_compound_key(&inserted_key)?;
        vec_cache.insert(inserted_key.clone(), q.clone());
        vec_cache
            .raw_cache
            .insert(inserted_bytes.clone(), q.clone());

        let hash_bytes = q.get_hash();
        let vec_hash: [u8; 32] = hash_bytes
            .as_ref()
            .try_into()
            .map_err(|_| miette!("corrupt HNSW vector hash length"))?;

        let out0_key = layout_v2::encode_out_key_raw(idx_table.id, 0, &inserted_bytes);
        let existing_out0 = {
            let _t = timer(Counter::HnswHashCheck, Counter::HnswHashCheckNs);
            self.idx_get(idx_table, &out0_key)?
        };
        if let Some(val_bytes) = existing_out0 {
            let existing_hash = V2VertexRecord::decode_vec_hash(&val_bytes)?;
            if existing_hash == vec_hash {
                count(Counter::HnswHashSkip, 1);
                return Ok(());
            }
            self.hnsw_remove_vec_v2(
                tuple_key, idx, subidx, manifest, orig_table, idx_table, vec_cache, None, false,
                None,
            )?;
        }

        count(Counter::HnswInsert, 1);
        let ep_opt = {
            let _t = timer(Counter::HnswEntryPoint, Counter::HnswEntryPointNs);
            self.hnsw_find_entry_point_v2(orig_table, idx_table)?
        };

        let Some((bottom_level, ep_bytes, ep_tlen, _ep_key)) = ep_opt else {
            // First vector in the index.
            let target_level = manifest.get_random_level();
            let empty_val = V2VertexRecord::new_empty(vec_hash).encode()?;
            for layer in target_level..=0 {
                let k = layout_v2::encode_out_key_raw(idx_table.id, layer, &inserted_bytes);
                self.idx_put(idx_table, &k, &empty_val)?;
            }
            let canary = V2CanaryRecord {
                top_level: target_level,
                ep_key_bytes: inserted_bytes,
            };
            let ck = layout_v2::encode_canary_key(idx_table.id);
            self.idx_put(idx_table, &ck, &canary.encode()?)?;
            return Ok(());
        };

        let presearch = presearch.filter(|pre| {
            pre.target_level >= bottom_level
                && pre.levels.first().map(|l| l.level) == Some(pre.target_level)
                && pre.levels.last().map(|l| l.level) == Some(0)
                && pre.is_usable(manifest)
        });

        let (target_level, mut found_nn_raw, mut pre_levels, pre_shrinks) = match presearch {
            Some(pre) => {
                let level_map: BTreeMap<i64, PresearchedLevel> =
                    pre.levels.into_iter().map(|l| (l.level, l)).collect();
                (
                    pre.target_level,
                    PriorityQueue::new(),
                    Some(level_map),
                    Some(pre.shrinks),
                )
            }
            None => {
                vec_cache.ensure_raw_keys(&[(ep_bytes.clone(), ep_tlen)], orig_table, self)?;
                let q_norm_sq = vec_cache.vec_norm_sq(q);
                let ep_distance = vec_cache.v_dist_raw_with_norm(q, q_norm_sq, &ep_bytes);
                let mut found_nn = PriorityQueue::new();
                found_nn.push((ep_bytes, ep_tlen), OrderedFloat(ep_distance));
                let target_level = manifest.get_random_level();
                if target_level < bottom_level {
                    // New global entry point on layers `target_level..bottom_level`.
                    let empty_val = V2VertexRecord::new_empty(vec_hash).encode()?;
                    for layer in target_level..bottom_level {
                        let k = layout_v2::encode_out_key_raw(idx_table.id, layer, &inserted_bytes);
                        self.idx_put(idx_table, &k, &empty_val)?;
                    }
                    let canary = V2CanaryRecord {
                        top_level: target_level,
                        ep_key_bytes: inserted_bytes.clone(),
                    };
                    let ck = layout_v2::encode_canary_key(idx_table.id);
                    self.idx_put(idx_table, &ck, &canary.encode()?)?;
                }
                for current_level in bottom_level..target_level {
                    self.hnsw_search_level_v2(
                        q,
                        1,
                        current_level,
                        orig_table,
                        idx_table,
                        &mut found_nn,
                        vec_cache,
                    )?;
                }
                (target_level, found_nn, None, None)
            }
        };

        for current_level in max(target_level, bottom_level)..=0 {
            let m_max = if current_level == 0 {
                manifest.m_max0
            } else {
                manifest.m_max
            };
            let insert_cap = manifest.insert_degree(m_max);

            let (mut x_entries, x_diverse_prefix) = if let Some(pre_lvl) = pre_levels
                .as_mut()
                .and_then(|map| map.remove(&current_level))
            {
                if let Some(tn) = pre_lvl.tentative_neighbours {
                    let mut entries = Vec::with_capacity(tn.len());
                    for (nb_key, Reverse(OrderedFloat(dist))) in tn {
                        let (nb_bytes, nb_tlen) = layout_v2::encode_compound_key(&nb_key)?;
                        entries.push(V2NeighbourEntry {
                            dist,
                            tuple_key_len: nb_tlen,
                            key_bytes: nb_bytes,
                        });
                    }
                    entries.sort_by(|a, b| a.sort_key().cmp(&b.sort_key()));
                    (entries, 0usize)
                } else {
                    let mut cands: Vec<(Vec<u8>, u16, f64)> =
                        Vec::with_capacity(pre_lvl.candidates.len());
                    for (ck, OrderedFloat(dist)) in pre_lvl.candidates {
                        let (nb_bytes, nb_tlen) = layout_v2::encode_compound_key(&ck)?;
                        cands.push((nb_bytes, nb_tlen, dist));
                    }
                    cands.sort_by(|a, b| {
                        OrderedFloat(a.2)
                            .cmp(&OrderedFloat(b.2))
                            .then_with(|| a.0.cmp(&b.0))
                    });
                    self.hnsw_select_neighbours_heuristic_v2(
                        q,
                        cands,
                        insert_cap,
                        current_level,
                        manifest,
                        idx_table,
                        orig_table,
                        vec_cache,
                        0,
                    )?
                }
            } else {
                self.hnsw_search_level_v2(
                    q,
                    manifest.ef_construction,
                    current_level,
                    orig_table,
                    idx_table,
                    &mut found_nn_raw,
                    vec_cache,
                )?;
                let mut cands: Vec<(Vec<u8>, u16, f64)> = Vec::with_capacity(found_nn_raw.len());
                for ((raw_ck, nb_tlen), OrderedFloat(dist)) in found_nn_raw.iter() {
                    cands.push((raw_ck.clone(), *nb_tlen, *dist));
                }
                cands.sort_by(|a, b| {
                    OrderedFloat(a.2)
                        .cmp(&OrderedFloat(b.2))
                        .then_with(|| a.0.cmp(&b.0))
                });
                self.hnsw_select_neighbours_heuristic_v2(
                    q,
                    cands,
                    insert_cap,
                    current_level,
                    manifest,
                    idx_table,
                    orig_table,
                    vec_cache,
                    0,
                )?
            };

            let _connect = timer(Counter::HnswConnect, Counter::HnswConnectNs);

            // 1. Write OUT(current_level, x) and all REV(current_level, n_i, x)
            //    so every outgoing edge from x is visible before any neighbour shrinks (§5.1).
            x_entries.sort_by(|a, b| a.sort_key().cmp(&b.sort_key()));
            let mut x_rec = V2VertexRecord {
                flags: 0,
                diverse_prefix: 0,
                vec_hash,
                entries: x_entries.clone(),
            };
            if x_diverse_prefix > 0 {
                x_rec.set_diverse_prefix(x_diverse_prefix)?;
            }
            let x_out_key =
                layout_v2::encode_out_key_raw(idx_table.id, current_level, &inserted_bytes);
            self.idx_put(idx_table, &x_out_key, &x_rec.encode()?)?;
            for nb in &x_entries {
                let rev_key = layout_v2::encode_rev_key_raw(
                    idx_table.id,
                    current_level,
                    &nb.key_bytes,
                    &inserted_bytes,
                );
                self.idx_put(idx_table, &rev_key, &[])?;
            }

            if x_entries.is_empty() {
                continue;
            }

            // 2. Sort selected neighbours in canonical ascending `key_bytes` order
            //    to eliminate AB-BA per-key lock deadlocks on plain relations (§5.1).
            let mut canonical_nbs = x_entries.clone();
            canonical_nbs.sort_by(|a, b| a.key_bytes.cmp(&b.key_bytes));

            // 3. Batch-read all neighbour OUT records in one multi_get.
            let nb_out_keys: Vec<Vec<u8>> = canonical_nbs
                .iter()
                .map(|nb| layout_v2::encode_out_key_raw(idx_table.id, current_level, &nb.key_bytes))
                .collect();
            let nb_out_vals = self.idx_multi_get(idx_table, &nb_out_keys)?;

            let mut kept_links = 0usize;
            for ((nb, nb_out_key), opt_val) in canonical_nbs
                .iter()
                .zip(nb_out_keys.iter())
                .zip(nb_out_vals)
            {
                let Some(val_bytes) = opt_val else {
                    bail_dangling!(
                        "Indexed vector not found, this signifies a bug in the index implementation"
                    );
                };
                let mut nb_rec = V2VertexRecord::decode(&val_bytes)?;
                let already_present = nb_rec.find_entry(&inserted_bytes).is_some();

                if !already_present && nb_rec.entries.len() + 1 > m_max {
                    let pre_shrink = match pre_shrinks.as_ref() {
                        Some(map) => {
                            let nb_ck = layout_v2::decode_compound_key(&nb.key_bytes, key_len)?;
                            map.get(&(current_level, nb_ck))
                        }
                        None => None,
                    };
                    let (new_rec, dropped_bytes, kept_inserted) = self.hnsw_shrink_neighbour_v2(
                        nb_rec,
                        &nb.key_bytes,
                        nb.tuple_key_len,
                        &inserted_key,
                        &inserted_bytes,
                        inserted_tlen,
                        nb.dist,
                        m_max,
                        current_level,
                        manifest,
                        idx_table,
                        orig_table,
                        vec_cache,
                        pre_shrink,
                    )?;
                    // Unconditional OUT(layer, n_i) write even when `kept_inserted == false`
                    // so RocksDB detects write-write conflicts with concurrent deletes of n_i (§5.1).
                    self.idx_put(idx_table, nb_out_key, &new_rec.encode()?)?;
                    for dropped in dropped_bytes {
                        let rev_del = layout_v2::encode_rev_key_raw(
                            idx_table.id,
                            current_level,
                            &dropped,
                            &nb.key_bytes,
                        );
                        self.idx_del(idx_table, &rev_del)?;
                    }
                    if kept_inserted {
                        let rev_add = layout_v2::encode_rev_key_raw(
                            idx_table.id,
                            current_level,
                            &inserted_bytes,
                            &nb.key_bytes,
                        );
                        self.idx_put(idx_table, &rev_add, &[])?;
                    }
                    kept_links += usize::from(kept_inserted);
                } else {
                    nb_rec.insert_non_shrinking(nb.dist, inserted_tlen, inserted_bytes.clone());
                    self.idx_put(idx_table, nb_out_key, &nb_rec.encode()?)?;
                    if !already_present {
                        let rev_add = layout_v2::encode_rev_key_raw(
                            idx_table.id,
                            current_level,
                            &inserted_bytes,
                            &nb.key_bytes,
                        );
                        self.idx_put(idx_table, &rev_add, &[])?;
                    }
                    kept_links += 1;
                }
            }

            // Orphan guard: if every neighbour declined its back-link, restore
            // one without cutting any existing path.
            if kept_links == 0
                && !x_entries.is_empty()
                && !self.hnsw_restore_in_link_v2(
                    &inserted_bytes,
                    inserted_tlen,
                    q,
                    &x_entries,
                    current_level,
                    m_max,
                    idx_table,
                    orig_table,
                    vec_cache,
                )?
            {
                repair::emit_repair_fallback(
                    &orig_table.name,
                    "insertion",
                    current_level,
                    "no in-link for the inserted vertex within the search bound",
                );
            }
        }

        Ok(())
    }

    /// Layout v2 neighbour shrink with `!extend_candidates`-gated `diverse_prefix`
    /// acceleration, live `PrecomputedShrink` validation (§5.2), and mandatory
    /// path-preserving shrink (`hnsw_preserve_pruned_paths`).
    #[allow(clippy::too_many_arguments)]
    fn hnsw_shrink_neighbour_v2(
        &self,
        mut nb_rec: V2VertexRecord,
        target_bytes: &[u8],
        target_tlen: u16,
        inserted: &CompoundKey,
        inserted_bytes: &[u8],
        inserted_tlen: u16,
        dist_to_inserted: f64,
        m: usize,
        level: i64,
        manifest: &HnswIndexManifest,
        idx_table: &RelationHandle,
        orig_table: &RelationHandle,
        vec_cache: &mut VectorCache<'_, '_>,
        pre_shrink: Option<&PrecomputedShrink>,
    ) -> Result<(V2VertexRecord, Vec<Vec<u8>>, bool)> {
        let _shrink = timer(Counter::HnswShrink, Counter::HnswShrinkNs);

        // Exact live validation of `PrecomputedShrink` (§5.2 item 2) only when
        // a precomputation is supplied (txtime path). Plain relations skip all
        // `CompoundKey` decoding here.
        let matched_pre = if let Some(pre) = pre_shrink {
            if nb_rec.entries.len() == pre.expected_existing.len() {
                let mut expected_raw: Vec<Vec<u8>> = pre
                    .expected_existing
                    .iter()
                    .map(|ck| layout_v2::encode_compound_key(ck).map(|(b, _)| b))
                    .collect::<Result<Vec<_>>>()?;
                expected_raw.sort();
                let mut live_raw: Vec<&[u8]> = nb_rec
                    .entries
                    .iter()
                    .map(|e| e.key_bytes.as_slice())
                    .collect();
                live_raw.sort();
                if live_raw
                    .iter()
                    .zip(expected_raw.iter())
                    .all(|(a, b)| *a == b.as_slice())
                {
                    Some(pre)
                } else {
                    None
                }
            } else {
                None
            }
        } else {
            None
        };

        // Fast 2-hop witness drop if precomputed shrink matched live `OUT`.
        if let Some(pre) = matched_pre {
            if nb_rec.entries.len() == m {
                if let Some((dropped_v, witness_u)) = &pre.fast_drop {
                    if dropped_v != inserted {
                        let (dropped_bytes, _) = layout_v2::encode_compound_key(dropped_v)?;
                        let (witness_bytes, _) = layout_v2::encode_compound_key(witness_u)?;
                        if nb_rec.find_entry(&dropped_bytes).is_some()
                            && nb_rec.find_entry(&witness_bytes).is_some()
                        {
                            let rev_key = layout_v2::encode_rev_key_raw(
                                idx_table.id,
                                level,
                                &dropped_bytes,
                                &witness_bytes,
                            );
                            if self.idx_exists(idx_table, &rev_key)? {
                                nb_rec.remove_entry(&dropped_bytes);
                                nb_rec.insert_non_shrinking(
                                    dist_to_inserted,
                                    inserted_tlen,
                                    inserted_bytes.to_vec(),
                                );
                                nb_rec.clear_diverse_prefix();
                                count(Counter::HnswShrinkFast, 1);
                                return Ok((nb_rec, vec![dropped_bytes], true));
                            }
                        }
                    }
                }
            }
        }

        // Build sorted raw candidate list `nb_rec.entries ∪ {inserted}` once.
        let p = nb_rec.sorted_insertion_index(dist_to_inserted, inserted_bytes);
        let mut sorted_cands: Vec<(Vec<u8>, u16, f64)> =
            Vec::with_capacity(nb_rec.entries.len() + 1);
        for entry in &nb_rec.entries[..p] {
            sorted_cands.push((entry.key_bytes.clone(), entry.tuple_key_len, entry.dist));
        }
        sorted_cands.push((inserted_bytes.to_vec(), inserted_tlen, dist_to_inserted));
        for entry in &nb_rec.entries[p..] {
            sorted_cands.push((entry.key_bytes.clone(), entry.tuple_key_len, entry.dist));
        }

        // Compute heuristic preferred set (either from matched precomputation
        // or live with `!extend_candidates`-gated `diverse_prefix` shortcut).
        let (heuristic_entries, heuristic_set, heuristic_diverse_prefix) = if let Some(pre) =
            matched_pre
        {
            let mut h_entries = Vec::with_capacity(pre.heuristic.len());
            let mut h_set =
                FxHashSet::with_capacity_and_hasher(pre.heuristic.len(), Default::default());
            for (k, d) in &pre.heuristic {
                let (kb, tlen) = layout_v2::encode_compound_key(k)?;
                h_set.insert(kb.clone());
                h_entries.push(V2NeighbourEntry {
                    dist: *d,
                    tuple_key_len: tlen,
                    key_bytes: kb,
                });
            }
            (h_entries, h_set, 0usize)
        } else {
            vec_cache.ensure_raw_keys(&[(target_bytes.to_vec(), target_tlen)], orig_table, self)?;
            let target_vec = vec_cache.get_raw_key(target_bytes).clone();

            let trusted_prefix = if !manifest.extend_candidates
                && nb_rec.diverse_prefix_valid()
                && nb_rec.diverse_prefix > 0
            {
                p.min(nb_rec.diverse_prefix as usize)
            } else {
                0
            };

            let (h_entries, h_div_prefix) = self.hnsw_select_neighbours_heuristic_v2(
                &target_vec,
                sorted_cands.clone(),
                m,
                level,
                manifest,
                idx_table,
                orig_table,
                vec_cache,
                trusted_prefix,
            )?;
            let h_set: FxHashSet<Vec<u8>> = h_entries.iter().map(|e| e.key_bytes.clone()).collect();
            (h_entries, h_set, h_div_prefix)
        };

        // Hard invariant (§3.4): path-preserving shrink ALWAYS runs.
        let mut used_fallback = false;
        let preserved = {
            let _t = timer(Counter::HnswPathProof, Counter::HnswPathProofNs);
            self.hnsw_preserve_pruned_paths_v2(
                target_bytes,
                level,
                idx_table,
                &sorted_cands,
                &heuristic_set,
                m,
                Some(inserted_bytes),
            )
        };
        let mut new_entries = match preserved {
            Ok(p) => p,
            Err(err) => match repair::repair_limit_reason(&err) {
                Some(reason) => {
                    used_fallback = true;
                    repair::emit_repair_fallback(&orig_table.name, "insertion", level, reason);
                    if sorted_cands.len() - 1 <= m {
                        sorted_cands
                            .iter()
                            .filter(|(k, _, _)| k.as_slice() != inserted_bytes)
                            .map(|(k, tlen, d)| V2NeighbourEntry {
                                dist: *d,
                                tuple_key_len: *tlen,
                                key_bytes: k.clone(),
                            })
                            .collect()
                    } else {
                        self.hnsw_protect_sole_in_edges_v2(
                            target_bytes,
                            level,
                            idx_table,
                            &sorted_cands,
                            heuristic_entries,
                        )?
                    }
                }
                None => return Err(err),
            },
        };

        let matches_heuristic = !used_fallback
            && new_entries.len() == heuristic_set.len()
            && new_entries
                .iter()
                .all(|e| heuristic_set.contains(e.key_bytes.as_slice()));

        new_entries.sort_by(|a, b| a.sort_key().cmp(&b.sort_key()));
        let new_raw_set: FxHashSet<&[u8]> =
            new_entries.iter().map(|e| e.key_bytes.as_slice()).collect();

        let dropped_bytes: Vec<Vec<u8>> = nb_rec
            .entries
            .iter()
            .filter(|e| !new_raw_set.contains(e.key_bytes.as_slice()))
            .map(|e| e.key_bytes.clone())
            .collect();
        let kept_inserted = new_raw_set.contains(inserted_bytes);

        let mut new_rec = V2VertexRecord {
            flags: 0,
            diverse_prefix: 0,
            vec_hash: nb_rec.vec_hash,
            entries: new_entries,
        };
        if matches_heuristic && !manifest.extend_candidates && heuristic_diverse_prefix > 0 {
            new_rec.set_diverse_prefix(heuristic_diverse_prefix)?;
        }

        Ok((new_rec, dropped_bytes, kept_inserted))
    }

    /// Layout v2 stale sub-vector scan (`hnsw_remove_except`, §3.1 property 2).
    /// Scans ONLY `[RelId, 0, tuple_key...]` `OUT` vertex records for the base row.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn hnsw_remove_except_v2(
        &mut self,
        manifest: &HnswIndexManifest,
        orig_table: &RelationHandle,
        idx_table: &RelationHandle,
        tuple: &[DataValue],
        keep: &FxHashSet<(usize, i32)>,
        vec_cache: &mut VectorCache<'_, '_>,
        pre_removals: Option<&BTreeMap<(usize, i32), Vec<PrecomputedLayerRemoval>>>,
        no_concurrent_mutations: bool,
        mut touched_neighbours: Option<&mut FxHashSet<CompoundKey>>,
    ) -> Result<()> {
        let key_len = orig_table.index_key_len();
        let tuple_key = &tuple[..key_len];
        let (lower, upper) = layout_v2::encode_out_layer_tuple_bounds(idx_table.id, 0, tuple_key);
        let mut candidates: Vec<(usize, i32)> = Vec::new();
        self.idx_range_visit(idx_table, &lower, &upper, &mut |k, _v| {
            count(Counter::HnswStaleScanRows, 1);
            let (_layer, raw_ck) = layout_v2::split_out_key(k)?;
            let ck = layout_v2::decode_compound_key(raw_ck, key_len)?;
            candidates.push((ck.1, ck.2));
            Ok(true)
        })?;

        let multi = candidates.len() > 1;
        for (idx, subidx) in candidates {
            if !keep.contains(&(idx, subidx)) {
                let pre = pre_removals.and_then(|m| m.get(&(idx, subidx)).map(Vec::as_slice));
                self.hnsw_remove_vec_v2(
                    tuple_key,
                    idx,
                    subidx,
                    manifest,
                    orig_table,
                    idx_table,
                    vec_cache,
                    pre,
                    no_concurrent_mutations && !multi,
                    touched_neighbours.as_deref_mut(),
                )?;
            }
        }
        Ok(())
    }

    /// Fused layout v2 removal & repair protocol (§3.5).
    #[allow(clippy::too_many_arguments)]
    pub(super) fn hnsw_remove_vec_v2(
        &mut self,
        tuple_key: &[DataValue],
        idx: usize,
        subidx: i32,
        manifest: &HnswIndexManifest,
        orig_table: &RelationHandle,
        idx_table: &RelationHandle,
        vec_cache: &mut VectorCache<'_, '_>,
        pre_removals: Option<&[PrecomputedLayerRemoval]>,
        no_concurrent_mutations: bool,
        mut touched_neighbours: Option<&mut FxHashSet<CompoundKey>>,
    ) -> Result<()> {
        let key_len = orig_table.index_key_len();
        let compound_key: CompoundKey = (tuple_key.to_vec(), idx, subidx);
        let (node_bytes, _) = layout_v2::encode_compound_key(&compound_key)?;

        let mut encountered_singletons = false;

        for neg_layer in 0i64.. {
            let layer = -neg_layer;
            let cap = if layer == 0 {
                manifest.m_max0
            } else {
                manifest.m_max
            };

            // 1. Collect incident sets O (from OUT) and I (from REV).
            let node_out_key = layout_v2::encode_out_key_raw(idx_table.id, layer, &node_bytes);
            let Some(out_val_bytes) = self.idx_get(idx_table, &node_out_key)? else {
                break;
            };
            let out_rec = V2VertexRecord::decode(&out_val_bytes)?;
            let mut rows_left = usize::MAX;
            let mut rev_raw = match self.v2_incoming_raw_with_budget(
                idx_table,
                layer,
                &node_bytes,
                &mut rows_left,
            ) {
                Ok(r) => r,
                Err(err) if repair::repair_limit_reason(&err).is_some() => {
                    // Unbounded fallback scan of REV so every predecessor is still unlinked.
                    let (lower, upper) =
                        layout_v2::encode_rev_prefix_bounds(idx_table.id, layer, &node_bytes);
                    let prefix_len = lower.len();
                    let mut all_rev = Vec::new();
                    self.idx_range_visit(idx_table, &lower, &upper, &mut |k, _v| {
                        if k.len() <= prefix_len {
                            bail!("corrupt HNSW v2 REV key: missing src suffix");
                        }
                        all_rev.push(k[prefix_len..].to_vec());
                        Ok(true)
                    })?;
                    all_rev
                }
                Err(err) => return Err(err),
            };
            rev_raw.sort();
            rev_raw.dedup();

            encountered_singletons |= out_rec.entries.is_empty() && rev_raw.is_empty();

            if let Some(touched) = touched_neighbours.as_deref_mut() {
                for entry in &out_rec.entries {
                    touched.insert(layout_v2::decode_compound_key(&entry.key_bytes, key_len)?);
                }
                for src_bytes in &rev_raw {
                    touched.insert(layout_v2::decode_compound_key(src_bytes, key_len)?);
                }
            }

            // 2. Compute bypass plan (read-only, all limits checked before any write).
            let pre_layer = pre_removals.and_then(|s| s.iter().find(|p| p.layer == layer));
            let added_edges: Vec<(CompoundKey, CompoundKey, f64)> = if let Some(p) = pre_layer {
                if self.hnsw_validate_precomputed_remove_v2(
                    &compound_key,
                    layer,
                    &out_rec,
                    &rev_raw,
                    manifest,
                    idx_table,
                    p,
                    no_concurrent_mutations,
                )? {
                    p.added_edges.clone()
                } else {
                    match self.hnsw_plan_remove_layer_v2(
                        &compound_key,
                        layer,
                        &out_rec,
                        &rev_raw,
                        manifest,
                        orig_table,
                        idx_table,
                        vec_cache,
                    ) {
                        Ok(plan) => plan,
                        Err(err) => match repair::repair_limit_reason(&err) {
                            Some(_) => self.hnsw_plan_remove_connect_or_fallback_v2(
                                &compound_key,
                                layer,
                                &out_rec,
                                &rev_raw,
                                manifest,
                                orig_table,
                                idx_table,
                                vec_cache,
                            )?,
                            None => return Err(err),
                        },
                    }
                }
            } else {
                match self.hnsw_plan_remove_layer_v2(
                    &compound_key,
                    layer,
                    &out_rec,
                    &rev_raw,
                    manifest,
                    orig_table,
                    idx_table,
                    vec_cache,
                ) {
                    Ok(plan) => plan,
                    Err(err) => match repair::repair_limit_reason(&err) {
                        Some(_) => self.hnsw_plan_remove_connect_or_fallback_v2(
                            &compound_key,
                            layer,
                            &out_rec,
                            &rev_raw,
                            manifest,
                            orig_table,
                            idx_table,
                            vec_cache,
                        )?,
                        None => return Err(err),
                    },
                }
            };

            // 3. Fused predecessor update in canonical ascending `key_bytes` order (§3.5).
            let mut bypasses_by_src: FxHashMap<Vec<u8>, Vec<(Vec<u8>, u16, f64)>> =
                FxHashMap::default();
            for (u_ck, v_ck, dist) in added_edges {
                let (u_bytes, _) = layout_v2::encode_compound_key(&u_ck)?;
                let (v_bytes, v_tlen) = layout_v2::encode_compound_key(&v_ck)?;
                bypasses_by_src
                    .entry(u_bytes)
                    .or_default()
                    .push((v_bytes, v_tlen, dist));
            }

            if !rev_raw.is_empty() {
                let pred_out_keys: Vec<Vec<u8>> = rev_raw
                    .iter()
                    .map(|u_bytes| layout_v2::encode_out_key_raw(idx_table.id, layer, u_bytes))
                    .collect();
                let pred_out_vals = self.idx_multi_get(idx_table, &pred_out_keys)?;

                for ((u_bytes, u_out_key), opt_val) in rev_raw
                    .iter()
                    .zip(pred_out_keys.iter())
                    .zip(pred_out_vals)
                {
                    let Some(val_bytes) = opt_val else {
                        bail_dangling!("corrupt HNSW v2 index: missing predecessor OUT record for REV");
                    };
                    let mut u_rec = V2VertexRecord::decode(&val_bytes)?;
                    if !u_rec.remove_entry(&node_bytes) {
                        bail_dangling!("corrupt HNSW v2 index: missing forward edge for REV");
                    }
                    if let Some(bypasses) = bypasses_by_src.remove(u_bytes.as_slice()) {
                        let mut added_any = false;
                        for (v_bytes, v_tlen, dist) in bypasses {
                            if u_rec.find_entry(&v_bytes).is_none() {
                                u_rec.entries.push(V2NeighbourEntry {
                                    dist,
                                    tuple_key_len: v_tlen,
                                    key_bytes: v_bytes.clone(),
                                });
                                let rev_add = layout_v2::encode_rev_key_raw(
                                    idx_table.id,
                                    layer,
                                    &v_bytes,
                                    u_bytes,
                                );
                                self.idx_put(idx_table, &rev_add, &[])?;
                                added_any = true;
                            }
                        }
                        if added_any {
                            u_rec.sort_entries();
                            u_rec.clear_diverse_prefix();
                        }
                    }
                    self.check_removal_degree(
                        idx_table.is_temp,
                        u_out_key,
                        u_rec.entries.len(),
                        cap,
                        "fused removal",
                    )?;
                    self.idx_put(idx_table, u_out_key, &u_rec.encode()?)?;
                    let rev_del =
                        layout_v2::encode_rev_key_raw(idx_table.id, layer, &node_bytes, u_bytes);
                    self.idx_del(idx_table, &rev_del)?;
                }
            }

            // 3b. Connectivity-plan edges from vertices that do not link to the
            //     removed vertex (`hnsw_plan_remove_connect_v2`), in canonical
            //     ascending `key_bytes` order.
            let mut other_sources: Vec<(Vec<u8>, Vec<(Vec<u8>, u16, f64)>)> =
                bypasses_by_src.into_iter().collect();
            other_sources.sort_by(|a, b| a.0.cmp(&b.0));
            for (u_bytes, bypasses) in other_sources {
                if u_bytes == node_bytes {
                    bail!("HNSW v2 internal error: removal plan links from the removed vertex");
                }
                let u_out_key = layout_v2::encode_out_key_raw(idx_table.id, layer, &u_bytes);
                let Some(val_bytes) = self.idx_get(idx_table, &u_out_key)? else {
                    bail_dangling!("HNSW v2 internal error: removal plan links from a missing vertex");
                };
                let mut u_rec = V2VertexRecord::decode(&val_bytes)?;
                let mut added_any = false;
                for (v_bytes, v_tlen, dist) in bypasses {
                    if u_rec.find_entry(&v_bytes).is_none() {
                        u_rec.entries.push(V2NeighbourEntry {
                            dist,
                            tuple_key_len: v_tlen,
                            key_bytes: v_bytes.clone(),
                        });
                        let rev_add =
                            layout_v2::encode_rev_key_raw(idx_table.id, layer, &v_bytes, &u_bytes);
                        self.idx_put(idx_table, &rev_add, &[])?;
                        added_any = true;
                    }
                }
                if !added_any {
                    continue;
                }
                self.check_removal_degree(
                    idx_table.is_temp,
                    &u_out_key,
                    u_rec.entries.len(),
                    cap,
                    "removal connectivity",
                )?;
                u_rec.sort_entries();
                u_rec.clear_diverse_prefix();
                self.idx_put(idx_table, &u_out_key, &u_rec.encode()?)?;
                if let Some(touched) = touched_neighbours.as_deref_mut() {
                    touched.insert(layout_v2::decode_compound_key(&u_bytes, key_len)?);
                }
            }

            // 4. Unlink outgoing edges & delete vertex.
            for entry in &out_rec.entries {
                let rev_del = layout_v2::encode_rev_key_raw(
                    idx_table.id,
                    layer,
                    &entry.key_bytes,
                    &node_bytes,
                );
                self.idx_del(idx_table, &rev_del)?;
            }
            self.idx_del(idx_table, &node_out_key)?;
        }

        // 5. Canary check (§3.3, §3.5): refresh if `encountered_singletons` or
        //    the removed vertex was the current canary entry point.
        let canary_key = layout_v2::encode_canary_key(idx_table.id);
        let removed_was_canary_ep = match self.idx_get(idx_table, &canary_key)? {
            Some(bytes) => {
                let canary = V2CanaryRecord::decode(&bytes)?;
                canary.ep_key_bytes == node_bytes
            }
            None => false,
        };
        if encountered_singletons || removed_was_canary_ep {
            let (lower, upper) = layout_v2::encode_out_range_bounds(idx_table.id);
            let mut next_ep: Option<(i64, Vec<u8>)> = None;
            self.idx_range_visit(idx_table, &lower, &upper, &mut |k, _v| {
                let (top_level, raw_ck) = layout_v2::split_out_key(k)?;
                next_ep = Some((top_level, raw_ck.to_vec()));
                Ok(false)
            })?;
            match next_ep {
                Some((top_level, ep_key_bytes)) => {
                    let canary = V2CanaryRecord {
                        top_level,
                        ep_key_bytes,
                    };
                    self.idx_put(idx_table, &canary_key, &canary.encode()?)?;
                }
                None => {
                    self.idx_del(idx_table, &canary_key)?;
                }
            }
        }

        Ok(())
    }

    /// Layout v2 read-only presearch & warm-up outside `tt_commit_lock` (§5.2).
    pub(super) fn hnsw_presearch_and_warm_v2(
        &self,
        old_row: Option<&Tuple>,
        new_row: Option<&Tuple>,
        manifest: &HnswIndexManifest,
        orig_table: &RelationHandle,
        idx_table: &RelationHandle,
        vec_cache: &mut VectorCache<'_, '_>,
    ) -> Result<HnswPrewarmResult> {
        let mut res = HnswPrewarmResult::default();
        let key_len = orig_table.index_key_len();

        // 1. Pre-compute removal repair plans for `old_row`.
        if let Some(old) = old_row {
            let old_key = &old[..key_len];
            for &field in &manifest.vec_fields {
                let subs: Vec<i32> = match old.get(field) {
                    Some(DataValue::Vec(_)) => vec![-1],
                    Some(DataValue::List(l)) => l
                        .iter()
                        .enumerate()
                        .filter_map(|(i, v)| matches!(v, DataValue::Vec(_)).then_some(i as i32))
                        .collect(),
                    _ => vec![],
                };
                for sub in subs {
                    let compound = (old_key.to_vec(), field, sub);
                    let (compound_bytes, _) = layout_v2::encode_compound_key(&compound)?;
                    let mut layer_plans = Vec::new();
                    for neg_layer in 0i64.. {
                        let layer = -neg_layer;
                        let out_key =
                            layout_v2::encode_out_key_raw(idx_table.id, layer, &compound_bytes);
                        if !self.idx_exists(idx_table, &out_key)? {
                            break;
                        }
                        if let Ok(plan) = self.hnsw_precompute_remove_layer(
                            &compound, layer, manifest, orig_table, idx_table, vec_cache,
                        ) {
                            layer_plans.push(plan);
                        }
                    }
                    if !layer_plans.is_empty() {
                        res.removals.insert((field, sub), layer_plans);
                    }
                }
            }
        }

        // 2. Pre-search all levels for `new_row`.
        let Some(new) = new_row else {
            return Ok(res);
        };
        let Some((bottom_level, ep_bytes, ep_tlen, _ep_key)) =
            self.hnsw_find_entry_point_v2(orig_table, idx_table)?
        else {
            return Ok(res);
        };
        vec_cache.ensure_raw_keys(&[(ep_bytes.clone(), ep_tlen)], orig_table, self)?;

        let mut extracted: Vec<(&Vector, usize, i32)> = Vec::new();
        for &idx in &manifest.vec_fields {
            match new.get(idx) {
                Some(DataValue::Vec(v)) => extracted.push((v, idx, -1)),
                Some(DataValue::List(l)) => {
                    for (sidx, v) in l.iter().enumerate() {
                        if let DataValue::Vec(v) = v {
                            extracted.push((v, idx, sidx as i32));
                        }
                    }
                }
                _ => {}
            }
        }
        let tuple_key = &new[..key_len];

        for (q, idx, subidx) in extracted {
            let target_level = manifest.get_random_level();
            if target_level < bottom_level {
                continue;
            }
            let inserted_key: CompoundKey = (tuple_key.to_vec(), idx, subidx);
            let (inserted_bytes, inserted_tlen) = layout_v2::encode_compound_key(&inserted_key)?;
            let q_norm_sq = vec_cache.vec_norm_sq(q);
            let ep_distance = vec_cache.v_dist_raw_with_norm(q, q_norm_sq, &ep_bytes);
            let mut found_nn_raw = PriorityQueue::new();
            found_nn_raw.push((ep_bytes.clone(), ep_tlen), OrderedFloat(ep_distance));

            for current_level in bottom_level..target_level {
                self.hnsw_search_level_v2(
                    q,
                    1,
                    current_level,
                    orig_table,
                    idx_table,
                    &mut found_nn_raw,
                    vec_cache,
                )?;
            }

            let mut levels = Vec::with_capacity((1 - target_level) as usize);
            let mut shrinks: FxHashMap<(i64, CompoundKey), PrecomputedShrink> =
                FxHashMap::default();
            let tuple_key_bytes = &inserted_bytes[..inserted_tlen as usize];

            for current_level in target_level..=0 {
                let m_max = if current_level == 0 {
                    manifest.m_max0
                } else {
                    manifest.m_max
                };
                self.hnsw_search_level_v2(
                    q,
                    manifest.ef_construction,
                    current_level,
                    orig_table,
                    idx_table,
                    &mut found_nn_raw,
                    vec_cache,
                )?;

                let mut level_candidates: PriorityQueue<CompoundKey, OrderedFloat<f64>> =
                    PriorityQueue::with_capacity(found_nn_raw.len());
                let mut raw_cands: Vec<(Vec<u8>, u16, f64)> =
                    Vec::with_capacity(found_nn_raw.len());
                for ((raw_ck, tlen), OrderedFloat(dist)) in found_nn_raw.iter() {
                    if &raw_ck[..*tlen as usize] == tuple_key_bytes {
                        continue;
                    }
                    raw_cands.push((raw_ck.clone(), *tlen, *dist));
                    let ck = layout_v2::decode_compound_key(raw_ck, key_len)?;
                    level_candidates.push(ck, OrderedFloat(*dist));
                }
                raw_cands.sort_by(|a, b| {
                    OrderedFloat(a.2)
                        .cmp(&OrderedFloat(b.2))
                        .then_with(|| a.0.cmp(&b.0))
                });

                let tentative_opt = if manifest.extend_candidates {
                    None
                } else {
                    let (tentative_entries, _) = self.hnsw_select_neighbours_heuristic_v2(
                        q,
                        raw_cands,
                        manifest.insert_degree(m_max),
                        current_level,
                        manifest,
                        idx_table,
                        orig_table,
                        vec_cache,
                        0,
                    )?;
                    let mut tentative_pq = PriorityQueue::with_capacity(tentative_entries.len());
                    let nb_out_keys: Vec<Vec<u8>> = tentative_entries
                        .iter()
                        .map(|e| {
                            layout_v2::encode_out_key_raw(idx_table.id, current_level, &e.key_bytes)
                        })
                        .collect();
                    let nb_out_vals = self.idx_multi_get(idx_table, &nb_out_keys)?;

                    let mut full_neighbours: Vec<(CompoundKey, Vec<u8>, u16, f64, V2VertexRecord)> =
                        Vec::new();
                    let mut shrink_warm: Vec<(Vec<u8>, u16)> = Vec::new();

                    for (entry, opt_val) in tentative_entries.iter().zip(nb_out_vals) {
                        let nb_ck = layout_v2::decode_compound_key(&entry.key_bytes, key_len)?;
                        tentative_pq.push(nb_ck.clone(), Reverse(OrderedFloat(entry.dist)));
                        if &entry.key_bytes[..entry.tuple_key_len as usize] == tuple_key_bytes {
                            continue;
                        }
                        if let Some(val_bytes) = opt_val {
                            if let Ok(rec) = V2VertexRecord::decode(&val_bytes) {
                                if rec.entries.len() + 1 > m_max {
                                    for e in &rec.entries {
                                        if !vec_cache.raw_cache.contains_key(e.key_bytes.as_slice())
                                        {
                                            shrink_warm
                                                .push((e.key_bytes.clone(), e.tuple_key_len));
                                        }
                                    }
                                    full_neighbours.push((
                                        nb_ck,
                                        entry.key_bytes.clone(),
                                        entry.tuple_key_len,
                                        entry.dist,
                                        rec,
                                    ));
                                }
                            }
                        }
                    }

                    if !shrink_warm.is_empty() {
                        shrink_warm.sort_by(|a, b| a.0.cmp(&b.0));
                        shrink_warm.dedup_by(|a, b| a.0 == b.0);
                        let _ = vec_cache.ensure_raw_keys(&shrink_warm, orig_table, self);
                    }

                    if !full_neighbours.is_empty() {
                        let prev_raw = vec_cache
                            .raw_cache
                            .insert(inserted_bytes.clone(), q.clone());
                        for (nb_ck, nb_bytes, nb_tlen, dist_to_q, rec) in full_neighbours {
                            if vec_cache
                                .ensure_raw_keys(&[(nb_bytes.clone(), nb_tlen)], orig_table, self)
                                .is_err()
                            {
                                continue;
                            }
                            let nb_vec = vec_cache.get_raw_key(&nb_bytes).clone();
                            let mut existing_cks = Vec::with_capacity(rec.entries.len());
                            let mut raw_shrink_cands = Vec::with_capacity(rec.entries.len() + 1);
                            let mut filtered_any = false;
                            for e in &rec.entries {
                                if &e.key_bytes[..e.tuple_key_len as usize] == tuple_key_bytes {
                                    filtered_any = true;
                                    continue;
                                }
                                let Ok(ck) = layout_v2::decode_compound_key(&e.key_bytes, key_len)
                                else {
                                    continue;
                                };
                                existing_cks.push(ck);
                                raw_shrink_cands.push((
                                    e.key_bytes.clone(),
                                    e.tuple_key_len,
                                    e.dist,
                                ));
                            }
                            if existing_cks.len() < m_max {
                                continue;
                            }
                            existing_cks.sort();
                            let trusted_prefix = if !filtered_any
                                && !manifest.extend_candidates
                                && rec.diverse_prefix_valid()
                                && rec.diverse_prefix > 0
                            {
                                let p = rec.sorted_insertion_index(dist_to_q, &inserted_bytes);
                                p.min(rec.diverse_prefix as usize)
                            } else {
                                0
                            };
                            raw_shrink_cands.push((
                                inserted_bytes.clone(),
                                inserted_tlen,
                                dist_to_q,
                            ));
                            raw_shrink_cands.sort_by(|a, b| {
                                OrderedFloat(a.2)
                                    .cmp(&OrderedFloat(b.2))
                                    .then_with(|| a.0.cmp(&b.0))
                            });

                            let Ok((h_entries, _)) = self.hnsw_select_neighbours_heuristic_v2(
                                &nb_vec,
                                raw_shrink_cands.clone(),
                                m_max,
                                current_level,
                                manifest,
                                idx_table,
                                orig_table,
                                vec_cache,
                                trusted_prefix,
                            ) else {
                                continue;
                            };
                            let mut h_set = FxHashSet::with_capacity_and_hasher(
                                h_entries.len(),
                                Default::default(),
                            );
                            let mut heuristic = Vec::with_capacity(h_entries.len());
                            for e in h_entries {
                                h_set.insert(e.key_bytes.clone());
                                if let Ok(ck) =
                                    layout_v2::decode_compound_key(&e.key_bytes, key_len)
                                {
                                    heuristic.push((ck, e.dist));
                                }
                            }
                            let fast_drop = if existing_cks.len() == m_max {
                                self.hnsw_find_fast_drop_v2(
                                    current_level,
                                    idx_table,
                                    &raw_shrink_cands,
                                    &h_set,
                                    &inserted_bytes,
                                    key_len,
                                )
                                .ok()
                                .flatten()
                            } else {
                                None
                            };
                            shrinks.insert(
                                (current_level, nb_ck),
                                PrecomputedShrink {
                                    expected_existing: existing_cks,
                                    heuristic,
                                    fast_drop,
                                },
                            );
                        }
                        match prev_raw {
                            Some(v) => {
                                vec_cache.raw_cache.insert(inserted_bytes.clone(), v);
                            }
                            None => {
                                vec_cache.raw_cache.remove(inserted_bytes.as_slice());
                            }
                        }
                    }

                    Some(tentative_pq)
                };

                levels.push(PresearchedLevel {
                    level: current_level,
                    candidates: level_candidates,
                    tentative_neighbours: tentative_opt,
                });
            }

            res.inserts.insert(
                (idx, subidx),
                HnswPresearch {
                    target_level,
                    levels,
                    shrinks,
                },
            );
        }

        Ok(res)
    }

    /// Extract all valid `(field, sub_idx, vec)` pairs matching `(manifest.vec_dim, manifest.dtype)`.
    pub(crate) fn extract_hnsw_pending_entries(
        manifest: &HnswIndexManifest,
        tuple: &[DataValue],
    ) -> Vec<layout_v2::V2PendingEntry> {
        let mut out = Vec::new();
        for &field in &manifest.vec_fields {
            let Some(val) = tuple.get(field) else {
                continue;
            };
            match val {
                DataValue::Vec(v) => {
                    if Self::vec_matches_manifest(v, manifest) {
                        out.push(layout_v2::V2PendingEntry {
                            field,
                            sub_idx: -1,
                            vec: v.clone(),
                        });
                    }
                }
                DataValue::List(list) => {
                    for (sidx, el) in list.iter().enumerate() {
                        if let DataValue::Vec(v) = el {
                            if Self::vec_matches_manifest(v, manifest) {
                                out.push(layout_v2::V2PendingEntry {
                                    field,
                                    sub_idx: sidx as i32,
                                    vec: v.clone(),
                                });
                            }
                        }
                    }
                }
                _ => {}
            }
        }
        out
    }

    #[inline]
    fn vec_matches_manifest(v: &Vector, manifest: &HnswIndexManifest) -> bool {
        match (v, manifest.dtype) {
            (Vector::F32(arr), crate::data::relation::VecElementType::F32) => {
                arr.len() == manifest.vec_dim
            }
            (Vector::F64(arr), crate::data::relation::VecElementType::F64) => {
                arr.len() == manifest.vec_dim
            }
            _ => false,
        }
    }

    /// Count on-disk `PENDING` keys in `idx_table` (used for serialized lazy counter init).
    pub(crate) fn count_hnsw_pending_keys(&self, idx_table: &RelationHandle) -> Result<u32> {
        let (lower, upper) = layout_v2::encode_all_pending_bounds(idx_table.id);
        let mut n: u32 = 0;
        self.idx_range_visit(idx_table, &lower, &upper, &mut |_k, _v| {
            n = n.saturating_add(1);
            Ok(true)
        })?;
        Ok(n)
    }

    /// Whether `PENDING(raw_tuple_key)` exists in this transaction's view.
    fn hnsw_pending_exists(
        &self,
        idx_table: &RelationHandle,
        raw_tuple_key: &[u8],
    ) -> Result<bool> {
        let pending_key = layout_v2::encode_pending_key_raw(idx_table.id, raw_tuple_key);
        self.idx_exists(idx_table, &pending_key)
    }

    /// The indexed sub-vectors of `row` if it passes `index_filter`, else none.
    fn hnsw_deferred_entries(
        manifest: &HnswIndexManifest,
        filter: Option<&Vec<Bytecode>>,
        stack: &mut Vec<DataValue>,
        row: &[DataValue],
    ) -> Result<Vec<layout_v2::V2PendingEntry>> {
        if let Some(code) = filter {
            if !eval_bytecode_pred(code, row, stack, Default::default())? {
                return Ok(vec![]);
            }
        }
        Ok(Self::extract_hnsw_pending_entries(manifest, row))
    }

    /// Live-write entrypoint for HNSW upserts on plain relations. Without
    /// deferred maintenance this is the synchronous path. With it, the row
    /// moves as spec §3.3 says: out of the graph (synchronous removal) or out
    /// of PENDING, then into PENDING (or into the graph at the cap). The base
    /// row must still hold `old` when this runs, as it does in `stored.rs`.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn hnsw_put_deferred_or_sync(
        &mut self,
        manifest: &HnswIndexManifest,
        orig_table: &RelationHandle,
        idx_table: &RelationHandle,
        filter: Option<&Vec<Bytecode>>,
        stack: &mut Vec<DataValue>,
        old: Option<&[DataValue]>,
        new_kv: &[DataValue],
        vec_cache: Option<&mut VectorCache<'static, 'static>>,
    ) -> Result<()> {
        let res = self.hnsw_put_deferred_or_sync_unnamed(
            manifest, orig_table, idx_table, filter, stack, old, new_kv, vec_cache,
        );
        damage::with_index(res, idx_table)
    }

    #[allow(clippy::too_many_arguments)]
    fn hnsw_put_deferred_or_sync_unnamed(
        &mut self,
        manifest: &HnswIndexManifest,
        orig_table: &RelationHandle,
        idx_table: &RelationHandle,
        filter: Option<&Vec<Bytecode>>,
        stack: &mut Vec<DataValue>,
        old: Option<&[DataValue]>,
        new_kv: &[DataValue],
        vec_cache: Option<&mut VectorCache<'static, 'static>>,
    ) -> Result<()> {
        if !manifest.deferred_maintenance {
            match vec_cache {
                Some(cache) => {
                    self.hnsw_put_with_cache(
                        manifest, orig_table, idx_table, filter, stack, new_kv, cache,
                    )?;
                }
                None => {
                    self.hnsw_put(manifest, orig_table, idx_table, filter, stack, new_kv)?;
                }
            }
            return Ok(());
        }
        manifest.validate_deferred_config()?;
        let entries = Self::hnsw_deferred_entries(manifest, filter, stack, new_kv)?;
        let tuple_key = &new_kv[..orig_table.index_key_len()];
        let mut local_cache;
        let cache = match vec_cache {
            Some(c) => c,
            None => {
                local_cache = VectorCache::new(manifest.distance);
                &mut local_cache
            }
        };
        self.hnsw_deferred_write(
            manifest, orig_table, idx_table, tuple_key, old, entries, 0, cache,
        )
    }

    /// Live-write entrypoint for HNSW deletes on plain relations. What is
    /// removed is decided by what is stored (a PENDING record, graph
    /// vertices), never by re-evaluating `index_filter` on the old row: a
    /// filter such as `exp > now()` can have held when the row was written
    /// and fail now. A row with neither costs one lookup and one empty scan.
    pub(crate) fn hnsw_remove_deferred_or_sync(
        &mut self,
        manifest: &HnswIndexManifest,
        orig_table: &RelationHandle,
        idx_table: &RelationHandle,
        old_row: &[DataValue],
    ) -> Result<()> {
        let res =
            self.hnsw_remove_deferred_or_sync_unnamed(manifest, orig_table, idx_table, old_row);
        damage::with_index(res, idx_table)
    }

    fn hnsw_remove_deferred_or_sync_unnamed(
        &mut self,
        manifest: &HnswIndexManifest,
        orig_table: &RelationHandle,
        idx_table: &RelationHandle,
        old_row: &[DataValue],
    ) -> Result<()> {
        if !manifest.deferred_maintenance {
            return self.hnsw_remove(manifest, orig_table, idx_table, old_row);
        }
        manifest.validate_deferred_config()?;
        let tuple_key = &old_row[..orig_table.index_key_len()];
        let mut cache = VectorCache::new(manifest.distance);
        self.hnsw_deferred_write(
            manifest,
            orig_table,
            idx_table,
            tuple_key,
            Some(old_row),
            vec![],
            0,
            &mut cache,
        )
    }

    /// Move one base key of a deferred index to its new state (spec §3.3).
    ///
    /// Invariant: a key is in the graph, in PENDING, or in neither, never in
    /// both. `old` is the row before this write (`None` for a new key) and
    /// `entries` the indexed sub-vectors after it (empty when the row is
    /// deleted, leaves `index_filter`, or has no valid vector).
    ///
    /// - Pending-only key: overwrite its record (no new slot), or delete it
    ///   and release its slot when the transaction commits.
    /// - Otherwise: remove every graph vertex of the key (synchronous v2
    ///   removal and repair; a no-op when it has none), then write a new
    ///   PENDING record, or insert synchronously when `pending_cap` is full.
    ///
    /// Removal reads neighbour vectors from the base relation, so every other
    /// graph vertex must agree with its base row when this runs.
    #[allow(clippy::too_many_arguments)]
    fn hnsw_deferred_write(
        &mut self,
        manifest: &HnswIndexManifest,
        orig_table: &RelationHandle,
        idx_table: &RelationHandle,
        tuple_key: &[DataValue],
        old: Option<&[DataValue]>,
        entries: Vec<layout_v2::V2PendingEntry>,
        commit_tt: i64,
        cache: &mut VectorCache<'_, '_>,
    ) -> Result<()> {
        if old.is_none() && entries.is_empty() {
            return Ok(());
        }
        let counter = self.hnsw_deferred.counter(idx_table.id);
        counter.ensure_initialized(|| self.count_hnsw_pending_keys(idx_table))?;
        let raw_tuple_key = layout_v2::encode_tuple_key(tuple_key);
        let pending = self.hnsw_pending_exists(idx_table, &raw_tuple_key)?;

        self.hnsw_mutations_incomplete += 1;
        let result = (|| -> Result<()> {
            if pending {
                return self.hnsw_write_pending_record(
                    manifest,
                    idx_table,
                    &raw_tuple_key,
                    entries,
                    commit_tt,
                    true,
                );
            }
            if let Some(old) = old {
                self.hnsw_remove_except_v2(
                    manifest,
                    orig_table,
                    idx_table,
                    tuple_key,
                    &FxHashSet::default(),
                    cache,
                    None,
                    false,
                    None,
                )?;
                cache.evict_row(manifest, orig_table, &old.to_vec());
            }
            self.hnsw_add_deferred(
                manifest,
                orig_table,
                idx_table,
                tuple_key,
                &raw_tuple_key,
                entries,
                commit_tt,
                cache,
            )
        })();
        if result.is_ok() {
            self.hnsw_mutations_incomplete -= 1;
        }
        result
    }

    /// Write or delete `PENDING(raw_tuple_key)` for a key that already has a
    /// record (`existing`) or that is in neither the graph nor PENDING.
    /// Deleting an existing record releases its slot when the transaction
    /// commits; a new record must already hold a reserved slot.
    fn hnsw_write_pending_record(
        &mut self,
        manifest: &HnswIndexManifest,
        idx_table: &RelationHandle,
        raw_tuple_key: &[u8],
        entries: Vec<layout_v2::V2PendingEntry>,
        commit_tt: i64,
        existing: bool,
    ) -> Result<()> {
        let pending_key = layout_v2::encode_pending_key_raw(idx_table.id, raw_tuple_key);
        if entries.is_empty() {
            if existing {
                self.idx_del(idx_table, &pending_key)?;
                *self
                    .hnsw_deferred_released_on_commit
                    .entry(idx_table.id)
                    .or_default() += 1;
            }
            return Ok(());
        }
        let rec = layout_v2::V2PendingRecord { commit_tt, entries };
        let val = rec.encode(manifest.dtype, manifest.vec_dim)?;
        self.idx_put(idx_table, &pending_key, &val)
    }

    /// Put a key that is in neither the graph nor PENDING into PENDING, or
    /// into the graph synchronously when `pending_cap` is full.
    #[allow(clippy::too_many_arguments)]
    fn hnsw_add_deferred(
        &mut self,
        manifest: &HnswIndexManifest,
        orig_table: &RelationHandle,
        idx_table: &RelationHandle,
        tuple_key: &[DataValue],
        raw_tuple_key: &[u8],
        entries: Vec<layout_v2::V2PendingEntry>,
        commit_tt: i64,
        cache: &mut VectorCache<'_, '_>,
    ) -> Result<()> {
        if entries.is_empty() {
            return Ok(());
        }
        let counter = self.hnsw_deferred.counter(idx_table.id);
        if let Some(new_count) = counter.try_reserve(manifest.pending_cap) {
            *self.hnsw_deferred_reserved.entry(idx_table.id).or_default() += 1;
            if new_count >= self.hnsw_deferred.drain_trigger(manifest.pending_cap) {
                self.hnsw_deferred_mark_on_commit.insert(idx_table.id);
            }
            return self.hnsw_write_pending_record(
                manifest,
                idx_table,
                raw_tuple_key,
                entries,
                commit_tt,
                false,
            );
        }
        // At `pending_cap`: ask for a drain and insert synchronously.
        self.hnsw_deferred.want(idx_table.id);
        self.hnsw_deferred_mark_on_commit.insert(idx_table.id);
        for entry in entries {
            self.hnsw_put_vector_v2(
                tuple_key,
                &entry.vec,
                entry.field,
                entry.sub_idx,
                manifest,
                orig_table,
                idx_table,
                cache,
                None,
            )?;
        }
        Ok(())
    }

    /// Deferred HNSW maintenance for one committing batch of a
    /// transaction-time relation (spec §3.3). `stamp_pending_tt_writes` has
    /// already written the new rows, so graph removal cannot read a changed
    /// neighbour's old vector from the base relation: every old row of the
    /// batch is seeded into the vector cache first and evicted before any
    /// insert, as the synchronous path does.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn maintain_tt_hnsw_deferred(
        &mut self,
        manifest: &HnswIndexManifest,
        orig_table: &RelationHandle,
        idx_table: &RelationHandle,
        filter: Option<&Vec<Bytecode>>,
        stack: &mut Vec<DataValue>,
        changes: &[(Option<&Tuple>, Option<Tuple>)],
        commit_tt: i64,
    ) -> Result<()> {
        let res = self.maintain_tt_hnsw_deferred_unnamed(
            manifest, orig_table, idx_table, filter, stack, changes, commit_tt,
        );
        damage::with_index(res, idx_table)
    }

    #[allow(clippy::too_many_arguments)]
    fn maintain_tt_hnsw_deferred_unnamed(
        &mut self,
        manifest: &HnswIndexManifest,
        orig_table: &RelationHandle,
        idx_table: &RelationHandle,
        filter: Option<&Vec<Bytecode>>,
        stack: &mut Vec<DataValue>,
        changes: &[(Option<&Tuple>, Option<Tuple>)],
        commit_tt: i64,
    ) -> Result<()> {
        manifest.validate_deferred_config()?;
        let key_len = orig_table.index_key_len();
        // (old row, new entries, tuple key). Whether the old row is in the
        // graph or in PENDING is read from storage below, not from the filter
        // (which may be time-dependent).
        let mut items: Vec<(
            Option<&Tuple>,
            Vec<layout_v2::V2PendingEntry>,
            Vec<DataValue>,
        )> = Vec::new();
        for (old, new) in changes {
            if let (Some(old), Some(new)) = (old, new) {
                let same_vectors = manifest
                    .vec_fields
                    .iter()
                    .all(|&i| old.get(i) == new.get(i));
                let same_filter = match filter {
                    None => true,
                    Some(code) => {
                        eval_bytecode_pred(code, old, stack, Default::default())?
                            == eval_bytecode_pred(code, new, stack, Default::default())?
                    }
                };
                if same_vectors && same_filter {
                    continue;
                }
            }
            let entries = match new {
                Some(row) => Self::hnsw_deferred_entries(manifest, filter, stack, row)?,
                None => vec![],
            };
            if old.is_none() && entries.is_empty() {
                continue;
            }
            let tuple_key = match (new, old) {
                (Some(row), _) => row[..key_len].to_vec(),
                (None, Some(row)) => row[..key_len].to_vec(),
                (None, None) => continue,
            };
            items.push((*old, entries, tuple_key));
        }
        if items.is_empty() {
            return Ok(());
        }
        let counter = self.hnsw_deferred.counter(idx_table.id);
        counter.ensure_initialized(|| self.count_hnsw_pending_keys(idx_table))?;

        self.hnsw_mutations_incomplete += 1;
        let result = (|| -> Result<()> {
            let mut pending = Vec::with_capacity(items.len());
            for (_, _, tuple_key) in &items {
                let raw = layout_v2::encode_tuple_key(tuple_key);
                let is_pending = self.hnsw_pending_exists(idx_table, &raw)?;
                pending.push((raw, is_pending));
            }
            // 1. Remove every graph vertex of the batch's graph keys, with the
            //    old vectors of the whole batch seeded.
            let mut cache = VectorCache::new(manifest.distance);
            let graph_old: Vec<&Tuple> = items
                .iter()
                .zip(&pending)
                .filter_map(|((old, _, _), (_, is_pending))| old.filter(|_| !is_pending))
                .collect();
            for row in &graph_old {
                cache.seed_row(manifest, orig_table, row);
            }
            for row in &graph_old {
                self.hnsw_remove_except_v2(
                    manifest,
                    orig_table,
                    idx_table,
                    row,
                    &FxHashSet::default(),
                    &mut cache,
                    None,
                    false,
                    None,
                )?;
            }
            for row in &graph_old {
                cache.evict_row(manifest, orig_table, row);
            }
            // 2. PENDING records, or synchronous inserts at the cap.
            for ((_, entries, tuple_key), (raw, is_pending)) in items.into_iter().zip(pending) {
                if is_pending {
                    self.hnsw_write_pending_record(
                        manifest, idx_table, &raw, entries, commit_tt, true,
                    )?;
                } else {
                    self.hnsw_add_deferred(
                        manifest, orig_table, idx_table, &tuple_key, &raw, entries, commit_tt,
                        &mut cache,
                    )?;
                }
            }
            Ok(())
        })();
        if result.is_ok() {
            self.hnsw_mutations_incomplete -= 1;
        }
        result
    }

    /// List all `(base_handle, idx_handle, manifest)` triples in the catalog
    /// that have `deferred_maintenance == true`.
    pub(crate) fn list_deferred_hnsw_indexes(
        &self,
    ) -> Result<Vec<(RelationHandle, RelationHandle, HnswIndexManifest)>> {
        use crate::data::tuple::TupleT;
        use crate::data::value::LARGEST_UTF_CHAR;
        use crate::runtime::relation::RelationId;

        let lower = vec![DataValue::from("")].encode_as_key(RelationId::SYSTEM);
        let upper =
            vec![DataValue::from(String::from(LARGEST_UTF_CHAR))].encode_as_key(RelationId::SYSTEM);
        let mut out = Vec::new();
        for item in self.store_tx.range_scan(&lower, &upper) {
            let (k, v) = item?;
            if upper <= k {
                break;
            }
            let handle = RelationHandle::decode(&v)?;
            for (idx_handle, manifest) in handle.hnsw_indices.values() {
                if manifest.deferred_maintenance {
                    out.push((handle.clone(), idx_handle.clone(), manifest.clone()));
                }
            }
        }
        Ok(out)
    }

    /// Resolve a specific deferred HNSW index by `RelationId` against the
    /// current catalog. Returns `None` if the index was dropped or reindexed.
    pub(crate) fn resolve_deferred_hnsw_index(
        &self,
        target_idx_id: crate::runtime::relation::RelationId,
    ) -> Result<Option<(RelationHandle, RelationHandle, HnswIndexManifest)>> {
        for triple in self.list_deferred_hnsw_indexes()? {
            if triple.1.id == target_idx_id {
                return Ok(Some(triple));
            }
        }
        Ok(None)
    }

    /// Fold up to `max_rows` PENDING records into the Layout v2 graph in
    /// this transaction (spec §7.2), stopping after the record that takes
    /// the sub-batch past `time_budget` (at least one record is folded in):
    /// each record's sub-vectors are inserted
    /// with the ordinary synchronous insert (its key has no graph vertex, by
    /// the invariant) and the record is deleted. Uses the inline vectors, so
    /// it reads no base row for the drained keys.
    ///
    /// Returns `(batch_drained, has_more_pending)`.
    pub(crate) fn drain_hnsw_pending_batch_v2(
        &mut self,
        orig_table: &RelationHandle,
        idx_table: &RelationHandle,
        manifest: &HnswIndexManifest,
        max_rows: usize,
        time_budget: std::time::Duration,
    ) -> Result<(usize, bool)> {
        let res = self.drain_hnsw_pending_batch_v2_unnamed(
            orig_table,
            idx_table,
            manifest,
            max_rows,
            time_budget,
        );
        damage::with_index(res, idx_table)
    }

    fn drain_hnsw_pending_batch_v2_unnamed(
        &mut self,
        orig_table: &RelationHandle,
        idx_table: &RelationHandle,
        manifest: &HnswIndexManifest,
        max_rows: usize,
        time_budget: std::time::Duration,
    ) -> Result<(usize, bool)> {
        let started = std::time::Instant::now();
        manifest.validate_deferred_config()?;
        if max_rows == 0 {
            return Ok((0, false));
        }

        let (pend_lo, pend_hi) = layout_v2::encode_all_pending_bounds(idx_table.id);
        let mut batch: Vec<(Vec<u8>, Vec<u8>, Vec<u8>)> = Vec::new();
        let mut has_more = false;
        self.idx_range_visit(idx_table, &pend_lo, &pend_hi, &mut |k, v| {
            if batch.len() == max_rows {
                has_more = true;
                return Ok(false);
            }
            let raw_tk = layout_v2::split_pending_key(k)?;
            batch.push((k.to_vec(), raw_tk.to_vec(), v.to_vec()));
            Ok(true)
        })?;
        if batch.is_empty() {
            return Ok((0, false));
        }

        let key_len = orig_table.index_key_len();
        let mut vec_cache = VectorCache::new(manifest.distance);
        let batch_len = batch.len();
        let mut batch_drained = 0usize;

        self.hnsw_mutations_incomplete += 1;
        let result = (|| -> Result<()> {
            for (pending_key, raw_tk, raw_val) in batch {
                if batch_drained > 0 && started.elapsed() >= time_budget {
                    break;
                }
                let tuple_key = layout_v2::decode_tuple_key(&raw_tk, key_len)?;
                let rec =
                    layout_v2::V2PendingRecord::decode(&raw_val, manifest.dtype, manifest.vec_dim)?;
                for entry in rec.entries {
                    self.hnsw_put_vector_v2(
                        &tuple_key,
                        &entry.vec,
                        entry.field,
                        entry.sub_idx,
                        manifest,
                        orig_table,
                        idx_table,
                        &mut vec_cache,
                        None,
                    )?;
                }
                self.idx_del(idx_table, &pending_key)?;
                batch_drained += 1;
            }
            Ok(())
        })();

        if result.is_ok() {
            self.hnsw_mutations_incomplete -= 1;
        }
        result?;

        Ok((batch_drained, has_more || batch_drained < batch_len))
    }
}

#[cfg(all(test, feature = "storage-rocksdb"))]
#[test]
fn removal_degree_overflow_checks_only_the_planned_vertex() -> Result<()> {
    use crate::storage::rocks::new_cozo_rocksdb;
    let dir = tempfile::tempdir().unwrap();
    let db = new_cozo_rocksdb(dir.path())?;
    let key = b"\xfemg-test-out";
    let plan = db.transact_write()?;
    assert!(plan.store_tx.get(key, false)?.is_none());
    let mut other = db.transact_write()?;
    other.store_tx.put(key, b"full")?;
    other.commit_tx()?;
    assert_eq!(
        plan.store_tx.get(key, false)?.as_deref(),
        Some(&b"full"[..])
    );
    plan.check_removal_degree(false, key, 16, 16, "fused removal")?;
    let unrelated = plan
        .check_removal_degree(false, b"\xfemg-test-other", 17, 16, "fused removal")
        .unwrap_err();
    let unrelated = plan.classify_failure(unrelated);
    assert!(!crate::is_tx_conflict(&unrelated));
    assert!(unrelated.to_string().contains("degree 17 > cap 16"));
    let stale = plan
        .check_removal_degree(false, key, 17, 16, "fused removal")
        .unwrap_err();
    assert!(crate::is_tx_conflict(&plan.classify_failure(stale)));
    Ok(())
}
