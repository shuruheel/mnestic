// SPDX-License-Identifier: MPL-2.0
//! Bounded directed-path substitution when a graph vertex is removed.

use super::*;
use miette::Diagnostic;
use thiserror::Error;

const MAX_NEIGHBOURS: usize = 256;
const MAX_ADJACENCY_ROWS: usize = 4096;
const MAX_VECTOR_COMPONENTS: usize = 1_048_576;
const MAX_DISTANCE_COMPONENTS: usize = 16_777_216;
const MAX_REACH_STEPS: usize = 1_048_576;
const MAX_WITNESS_VERTICES: usize = 1024;
const MAX_WITNESS_ROWS: usize = 16_384;

struct PruningWitnesses {
    adjacency: FxHashMap<CompoundKey, WitnessNeighbours>,
    rows_left: usize,
    steps_left: usize,
}

struct WitnessNeighbours {
    raw_keys: Vec<CompoundKey>,
    outgoing: Option<Vec<CompoundKey>>,
    incoming: Option<Vec<CompoundKey>>,
}

/// Pre-computed read-only plan for `hnsw_repair_before_remove` on a single layer,
/// produced on a read snapshot outside `tt_commit_lock` and verified for exact
/// incident/witness/degree-cap soundness inside `tt_commit_lock`.
pub(crate) struct PrecomputedLayerRemoval {
    pub(crate) layer: i64,
    pub(crate) expected_incident: Vec<(CompoundKey, bool)>,
    pub(crate) expected_incoming: Vec<bool>,
    pub(crate) proof_edges: Vec<(CompoundKey, CompoundKey)>,
    pub(crate) added_edges: Vec<(CompoundKey, CompoundKey, f64)>,
    pub(crate) modified_sources: Vec<(CompoundKey, usize, bool)>,
}

struct WitnessOverlay<'a> {
    keys: &'a [CompoundKey],
    positions: &'a FxHashMap<CompoundKey, usize>,
    edges: &'a [Vec<bool>],
}

impl Default for PruningWitnesses {
    fn default() -> Self {
        Self {
            adjacency: FxHashMap::default(),
            rows_left: MAX_WITNESS_ROWS,
            steps_left: MAX_REACH_STEPS,
        }
    }
}

struct RawPruningWitnesses {
    adjacency: FxHashMap<Vec<u8>, RawWitnessNeighbours>,
    rows_left: usize,
    steps_left: usize,
}

struct RawWitnessNeighbours {
    outgoing: Option<Vec<Vec<u8>>>,
    incoming: Option<Vec<Vec<u8>>>,
}

impl Default for RawPruningWitnesses {
    fn default() -> Self {
        Self {
            adjacency: FxHashMap::default(),
            rows_left: MAX_WITNESS_ROWS,
            steps_left: MAX_REACH_STEPS,
        }
    }
}

#[derive(Debug, Error, Diagnostic)]
#[error("HNSW mutation repair limit: {0}; abort the mutation and rebuild the index or reduce the mutation scope")]
#[diagnostic(code(hnsw::repair_limit))]
struct RepairLimit(&'static str);

fn limit(reason: &'static str) -> miette::Report {
    RepairLimit(reason).into()
}

/// The bounded-work reason, if `err` is a repair limit rather than corruption or
/// an I/O failure. Callers fall back to unrepaired maintenance only for limits:
/// every limit is raised before the repair writes anything, so the fallback
/// starts from an untouched graph (0.19.1).
pub(super) fn repair_limit_reason(err: &miette::Report) -> Option<&'static str> {
    err.downcast_ref::<RepairLimit>().map(|limit| limit.0)
}

/// Record a bounded-repair fallback as a structured warning (`::warnings`,
/// `Db::recent_warnings`) instead of failing the write.
pub(super) fn emit_repair_fallback(relation: &str, op: &str, layer: i64, reason: &str) {
    crate::runtime::diagnostics::emit(
        "hnsw.repair_fallback",
        format!(
            "HNSW {op} on relation '{relation}' (layer {layer}) exceeded its repair work bound \
             ({reason}); applied the bounded fallback instead of the path-preserving repair"
        ),
        format!(
            "Search stays correct for rows it reaches, but repeated fallbacks can leave rows \
             unreachable by ANN. Run `::reindex {relation}` during maintenance to restore full \
             connectivity; count `hnsw.repair_fallback` warnings to decide when."
        ),
    );
}

fn edge_key(layer: i64, from: &CompoundKey, to: &CompoundKey) -> Tuple {
    let mut key = vec![DataValue::from(layer)];
    for node in [from, to] {
        key.extend_from_slice(&node.0);
        key.push(DataValue::from(node.1 as i64));
        key.push(DataValue::from(node.2 as i64));
    }
    key
}

#[derive(Default)]
struct ReachabilityScratch {
    seen: Vec<bool>,
    stack: Vec<usize>,
}

impl ReachabilityScratch {
    fn reachable(
        &mut self,
        edges: &[Vec<bool>],
        from: usize,
        to: usize,
        work: &mut usize,
    ) -> Result<bool> {
        self.seen.resize(edges.len(), false);
        self.seen.fill(false);
        self.stack.clear();
        self.stack.push(from);
        self.seen[from] = true;
        while let Some(node) = self.stack.pop() {
            if node == to {
                return Ok(true);
            }
            for (next, connected) in edges[node].iter().enumerate() {
                *work = work
                    .checked_sub(1)
                    .ok_or_else(|| limit("reachability work"))?;
                if *connected && !self.seen[next] {
                    self.seen[next] = true;
                    self.stack.push(next);
                }
            }
        }
        Ok(false)
    }
}

#[cfg(test)]
fn reachable(edges: &[Vec<bool>], from: usize, to: usize, work: &mut usize) -> Result<bool> {
    ReachabilityScratch::default().reachable(edges, from, to, work)
}

// Only new edges may be removed. Every removal preserves all existing paths by
// replacing that edge with a surviving path. Distance ordering is a heuristic;
// the reachability test, not that heuristic, establishes the safety condition.
#[cfg(test)]
fn prune_bypasses(
    edges: &mut [Vec<bool>],
    added: &[(usize, usize, f64)],
    degrees: &mut [usize],
    cap: usize,
) -> Result<()> {
    prune_redundant_edges(edges, added, degrees)?;
    if degrees.iter().any(|&degree| degree > cap) {
        return Err(limit("degree cap cannot preserve bypass paths"));
    }
    Ok(())
}

/// Remove every newly-added bypass edge `(from, to)` that already has a
/// surviving directed path `from ->* to` inside the local neighbourhood.
/// `added` is ordered farthest-first so minimal shorter bridges are kept.
/// Pruning unconditionally (not only while `degrees[from] > cap`) preserves
/// the exact same directed-reachability invariant while preventing O(in * out)
/// bypass bloat from saturating neighbour degrees and inflating the HNSW store.
fn prune_redundant_edges(
    edges: &mut [Vec<bool>],
    added: &[(usize, usize, f64)],
    degrees: &mut [usize],
) -> Result<()> {
    let mut work = MAX_REACH_STEPS;
    let mut scratch = ReachabilityScratch::default();
    for &(from, to, _) in added {
        edges[from][to] = false;
        if scratch.reachable(edges, from, to, &mut work)? {
            degrees[from] -= 1;
        } else {
            edges[from][to] = true;
        }
    }
    Ok(())
}

/// Incident vertices the connectivity planner accepts: every predecessor the
/// bounded `REV` scan can return plus a full out-list.
const MAX_CONNECT_VERTICES: usize = MAX_ADJACENCY_ROWS + MAX_NEIGHBOURS;

/// Strongly connected components of `adj` (iterative Kosaraju). Components
/// are numbered in topological order of the condensation: an edge never runs
/// from a component to an earlier one.
fn strongly_connected_components(adj: &[Vec<usize>]) -> (Vec<usize>, usize) {
    let n = adj.len();
    let mut visited = vec![false; n];
    let mut finished = Vec::with_capacity(n);
    let mut stack: Vec<(usize, usize)> = Vec::new();
    for start in 0..n {
        if visited[start] {
            continue;
        }
        visited[start] = true;
        stack.push((start, 0));
        while let Some((u, next)) = stack.last_mut() {
            let u = *u;
            if let Some(&v) = adj[u].get(*next) {
                *next += 1;
                if !visited[v] {
                    visited[v] = true;
                    stack.push((v, 0));
                }
            } else {
                finished.push(u);
                stack.pop();
            }
        }
    }
    let mut radj = vec![Vec::new(); n];
    for (u, outs) in adj.iter().enumerate() {
        for &v in outs {
            radj[v].push(u);
        }
    }
    let mut comp = vec![usize::MAX; n];
    let mut count = 0;
    let mut todo = Vec::new();
    for &start in finished.iter().rev() {
        if comp[start] != usize::MAX {
            continue;
        }
        comp[start] = count;
        todo.push(start);
        while let Some(u) = todo.pop() {
            for &v in &radj[u] {
                if comp[v] == usize::MAX {
                    comp[v] = count;
                    todo.push(v);
                }
            }
        }
        count += 1;
    }
    (comp, count)
}

/// Mark everything reachable from `seeds` over `adj` and `extra` as covered;
/// returns the newly covered vertices.
fn cover_from(
    adj: &[Vec<usize>],
    extra: &[Vec<usize>],
    covered: &mut [bool],
    seeds: impl IntoIterator<Item = usize>,
) -> Vec<usize> {
    let mut newly = Vec::new();
    let mut todo: Vec<usize> = Vec::new();
    for s in seeds {
        if !covered[s] {
            covered[s] = true;
            newly.push(s);
            todo.push(s);
        }
    }
    while let Some(u) = todo.pop() {
        for &v in adj[u].iter().chain(extra[u].iter()) {
            if !covered[v] {
                covered[v] = true;
                newly.push(v);
                todo.push(v);
            }
        }
    }
    newly
}

/// Whether `to` is reachable from `from` over `adj` and `extra`, charging
/// every traversed edge to `work`; `None` once `work` runs out.
fn local_reaches(
    adj: &[Vec<usize>],
    extra: &[Vec<usize>],
    from: usize,
    to: usize,
    work: &mut usize,
) -> Option<bool> {
    let mut seen = vec![false; adj.len()];
    let mut todo = vec![from];
    seen[from] = true;
    while let Some(u) = todo.pop() {
        if u == to {
            return Some(true);
        }
        for &v in adj[u].iter().chain(extra[u].iter()) {
            *work = work.checked_sub(1)?;
            if !seen[v] {
                seen[v] = true;
                todo.push(v);
            }
        }
    }
    Some(false)
}

impl SessionTx<'_> {
    /// Raw-byte layout v2 path-preserving shrink (`hnsw_preserve_pruned_paths`
    /// without `CompoundKey` decode/re-encode or per-candidate `REV` seeks).
    ///
    /// Preserves exact drop order, 2-hop-first preference, local reachability,
    /// external bidirectional witness proofs, and all work budgets.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn hnsw_preserve_pruned_paths_v2(
        &self,
        target_bytes: &[u8],
        layer: i64,
        table: &RelationHandle,
        candidates: &[(Vec<u8>, u16, f64)],
        preferred: &FxHashSet<Vec<u8>>,
        cap: usize,
        inserted_bytes: Option<&[u8]>,
    ) -> Result<Vec<layout_v2::V2NeighbourEntry>> {
        if candidates.len() > MAX_NEIGHBOURS {
            return Err(limit("pruning vertices"));
        }
        let mut sorted: Vec<(Vec<u8>, u16, f64)> = candidates.to_vec();
        sorted.sort_by(|a, b| a.0.cmp(&b.0));
        let n = sorted.len();
        let positions: FxHashMap<&[u8], usize> = sorted
            .iter()
            .enumerate()
            .map(|(i, (k, _, _))| (k.as_slice(), i))
            .collect();

        let mut removable: Vec<(usize, usize, f64)> = Vec::with_capacity(n);
        for (i, (_, _, d)) in sorted.iter().enumerate() {
            removable.push((n, i, *d));
        }
        removable.sort_by(|a, b| {
            preferred
                .contains(sorted[a.1].0.as_slice())
                .cmp(&preferred.contains(sorted[b.1].0.as_slice()))
                .then_with(|| OrderedFloat(b.2).cmp(&OrderedFloat(a.2)))
                .then_with(|| a.1.cmp(&b.1))
        });

        let mut degree = n;
        let mut kept = vec![true; n];

        // Fast path for the common single-edge shrink (`n == cap + 1`):
        // probe ONLY the first removable old candidate via a single raw-byte
        // early-exit `REV` scan (0 `CompoundKey` decodes, 0 `OUT` reads).
        if n == cap + 1 {
            if let Some(&(_, i, _)) = removable
                .iter()
                .find(|&&(_, i, _)| inserted_bytes != Some(sorted[i].0.as_slice()))
            {
                let (lower, upper) =
                    layout_v2::encode_rev_prefix_bounds(table.id, layer, &sorted[i].0);
                let prefix_len = lower.len();
                let mut has_two_hop = false;
                let mut row_count = 0usize;
                self.idx_range_visit(table, &lower, &upper, &mut |k, _v| {
                    if row_count >= MAX_ADJACENCY_ROWS {
                        return Err(limit("adjacency rows"));
                    }
                    row_count += 1;
                    if k.len() <= prefix_len {
                        bail!("corrupt HNSW v2 REV key: missing src suffix");
                    }
                    let src = &k[prefix_len..];
                    if let Some(&j) = positions.get(src) {
                        if j != i && kept[j] {
                            has_two_hop = true;
                            return Ok(false);
                        }
                    }
                    Ok(true)
                })?;
                if has_two_hop {
                    kept[i] = false;
                    let mut ret = Vec::with_capacity(cap);
                    for (idx, (kb, tlen, dist)) in sorted.into_iter().enumerate() {
                        if kept[idx] {
                            ret.push(layout_v2::V2NeighbourEntry {
                                dist,
                                tuple_key_len: tlen,
                                key_bytes: kb,
                            });
                        }
                    }
                    return Ok(ret);
                }
            }
        }

        // Batched `OUT` MultiGet: fetches the entire induced neighbourhood in
        // ONE RocksDB MultiGet (~25 us) instead of up to 33 serial `REV` seeks,
        // building `edges` directly on raw `key_bytes` with 0 `CompoundKey` decodes.
        let out_keys: Vec<Vec<u8>> = sorted
            .iter()
            .map(|(k, _, _)| layout_v2::encode_out_key_raw(table.id, layer, k))
            .collect();
        let raw_outs = self.idx_multi_get(table, &out_keys)?;
        let mut edges = vec![vec![false; n + 1]; n + 1];
        for (i, opt_val) in raw_outs.into_iter().enumerate() {
            edges[n][i] = kept[i];
            if let Some(val_bytes) = opt_val {
                let rec = layout_v2::V2VertexRecord::decode(&val_bytes)?;
                for entry in &rec.entries {
                    if entry.key_bytes.as_slice() == target_bytes {
                        edges[i][n] = true;
                    } else if let Some(&j) = positions.get(entry.key_bytes.as_slice()) {
                        edges[i][j] = true;
                    }
                }
            }
        }

        // Exact 2-hop pass in RAM over `edges` (matches v1's 2-hop-first order).
        for &(_, i, _) in &removable {
            if degree <= cap {
                break;
            }
            if inserted_bytes == Some(sorted[i].0.as_slice()) || !edges[n][i] {
                continue;
            }
            if (0..n).any(|j| j != i && edges[n][j] && edges[j][i]) {
                edges[n][i] = false;
                degree -= 1;
            }
        }
        if degree <= cap {
            let mut ret = Vec::with_capacity(degree);
            for (idx, (kb, tlen, dist)) in sorted.into_iter().enumerate() {
                if edges[n][idx] {
                    ret.push(layout_v2::V2NeighbourEntry {
                        dist,
                        tuple_key_len: tlen,
                        key_bytes: kb,
                    });
                }
            }
            return Ok(ret);
        }

        // Slow path: >= 3-hop local paths, then raw-byte external witnesses.
        let mut local_work = MAX_REACH_STEPS;
        let mut scratch = ReachabilityScratch::default();
        let mut witnesses = RawPruningWitnesses::default();
        for new_edge in [false, true] {
            let phase: Vec<usize> = removable
                .iter()
                .filter(|(_, i, _)| (inserted_bytes == Some(sorted[*i].0.as_slice())) == new_edge)
                .map(|(_, i, _)| *i)
                .collect();
            for &i in &phase {
                if degree <= cap {
                    break;
                }
                if !edges[n][i] {
                    continue;
                }
                edges[n][i] = false;
                if scratch.reachable(&edges, n, i, &mut local_work)? {
                    degree -= 1;
                } else {
                    edges[n][i] = true;
                }
            }
            for &i in &phase {
                if degree <= cap {
                    break;
                }
                if !edges[n][i] {
                    continue;
                }
                let sources: Vec<Vec<u8>> = (0..n)
                    .filter(|&j| j != i && edges[n][j])
                    .map(|j| sorted[j].0.clone())
                    .collect();
                if self.hnsw_pruning_witness_v2(
                    table,
                    layer,
                    target_bytes,
                    &sorted[i].0,
                    sources,
                    &mut witnesses,
                )? {
                    edges[n][i] = false;
                    degree -= 1;
                }
            }
        }
        if degree > cap {
            return Err(limit("insertion degree cap cannot preserve bypass paths"));
        }
        let mut ret = Vec::with_capacity(degree);
        for (idx, (kb, tlen, dist)) in sorted.into_iter().enumerate() {
            if edges[n][idx] {
                ret.push(layout_v2::V2NeighbourEntry {
                    dist,
                    tuple_key_len: tlen,
                    key_bytes: kb,
                });
            }
        }
        Ok(ret)
    }

    /// Raw-byte layout v2 bidirectional witness search (zero `CompoundKey`
    /// decoding, batched forward-frontier `OUT` MultiGet).
    fn hnsw_pruning_witness_v2(
        &self,
        table: &RelationHandle,
        layer: i64,
        target_bytes: &[u8],
        destination_bytes: &[u8],
        sources: Vec<Vec<u8>>,
        witnesses: &mut RawPruningWitnesses,
    ) -> Result<bool> {
        let mut forward_seen: FxHashSet<Vec<u8>> = sources.iter().cloned().collect();
        if forward_seen.contains(destination_bytes) {
            return Ok(true);
        }
        let mut backward_seen: FxHashSet<Vec<u8>> =
            FxHashSet::from_iter([destination_bytes.to_vec()]);
        if forward_seen.len() + backward_seen.len() > MAX_WITNESS_VERTICES {
            return Err(limit("pruning witness vertices"));
        }
        let mut forward = sources;
        let mut backward = vec![destination_bytes.to_vec()];
        while !forward.is_empty() && !backward.is_empty() {
            let reverse = backward.len() < forward.len();
            let mut next_frontier = Vec::new();
            let frontier_nodes: Vec<Vec<u8>> = if reverse {
                std::mem::take(&mut backward)
            } else {
                std::mem::take(&mut forward)
            };

            // Batch-load uncached forward frontier vertices in one MultiGet.
            if !reverse {
                let mut to_fetch: Vec<Vec<u8>> = Vec::new();
                for node in &frontier_nodes {
                    if !witnesses.adjacency.contains_key(node.as_slice()) {
                        if witnesses.adjacency.len() >= MAX_WITNESS_VERTICES {
                            return Err(limit("pruning witness vertices"));
                        }
                        witnesses.adjacency.insert(
                            node.clone(),
                            RawWitnessNeighbours {
                                outgoing: None,
                                incoming: None,
                            },
                        );
                    }
                    if witnesses.adjacency[node.as_slice()].outgoing.is_none() {
                        to_fetch.push(node.clone());
                    }
                }
                if !to_fetch.is_empty() {
                    witnesses.rows_left = witnesses
                        .rows_left
                        .checked_sub(to_fetch.len())
                        .ok_or_else(|| limit("pruning witness adjacency rows"))?;
                    let out_keys: Vec<Vec<u8>> = to_fetch
                        .iter()
                        .map(|n| layout_v2::encode_out_key_raw(table.id, layer, n))
                        .collect();
                    let raw_outs = self.idx_multi_get(table, &out_keys)?;
                    for (node, opt_val) in to_fetch.into_iter().zip(raw_outs) {
                        let outs = match opt_val {
                            Some(val_bytes) => {
                                let rec = layout_v2::V2VertexRecord::decode(&val_bytes)?;
                                rec.entries
                                    .into_iter()
                                    .map(|e| e.key_bytes)
                                    .filter(|k| k.as_slice() != target_bytes)
                                    .collect()
                            }
                            None => Vec::new(),
                        };
                        witnesses.adjacency.get_mut(node.as_slice()).unwrap().outgoing = Some(outs);
                    }
                }
            }

            for node in frontier_nodes {
                if reverse {
                    if !witnesses.adjacency.contains_key(node.as_slice()) {
                        if witnesses.adjacency.len() >= MAX_WITNESS_VERTICES {
                            return Err(limit("pruning witness vertices"));
                        }
                        witnesses.adjacency.insert(
                            node.clone(),
                            RawWitnessNeighbours {
                                outgoing: None,
                                incoming: None,
                            },
                        );
                    }
                    if witnesses.adjacency[node.as_slice()].incoming.is_none() {
                        let preds: Vec<Vec<u8>> = self
                            .v2_incoming_raw_with_budget(
                                table,
                                layer,
                                &node,
                                &mut witnesses.rows_left,
                            )?
                            .into_iter()
                            .filter(|k| k.as_slice() != target_bytes)
                            .collect();
                        witnesses.adjacency.get_mut(node.as_slice()).unwrap().incoming =
                            Some(preds);
                    }
                }
                let stored_entry = &witnesses.adjacency[node.as_slice()];
                let stored: &[Vec<u8>] = if reverse {
                    stored_entry.incoming.as_deref().unwrap()
                } else {
                    stored_entry.outgoing.as_deref().unwrap()
                };
                let (seen, opposite) = if reverse {
                    (&mut backward_seen, &forward_seen)
                } else {
                    (&mut forward_seen, &backward_seen)
                };
                for next in stored {
                    witnesses.steps_left = witnesses
                        .steps_left
                        .checked_sub(1)
                        .ok_or_else(|| limit("pruning witness reachability work"))?;
                    if opposite.contains(next.as_slice()) {
                        return Ok(true);
                    }
                    if !seen.contains(next.as_slice()) {
                        if seen.len() + opposite.len() >= MAX_WITNESS_VERTICES {
                            return Err(limit("pruning witness vertices"));
                        }
                        seen.insert(next.clone());
                        next_frontier.push(next.clone());
                    }
                }
            }
            if reverse {
                backward = next_frontier;
            } else {
                forward = next_frontier;
            }
        }
        Ok(false)
    }

    /// Raw-byte layout v2 fast 2-hop witness finder for `tt.prewarm`: probes
    /// the first removable old candidate via 1 early-exit `REV` scan, and if
    /// that misses, uses ONE batched `OUT` MultiGet instead of up to 32 more
    /// `REV` seeks. Decodes only the winning `(dropped_v, witness_u)` pair.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn hnsw_find_fast_drop_v2(
        &self,
        layer: i64,
        table: &RelationHandle,
        candidates: &[(Vec<u8>, u16, f64)],
        preferred: &FxHashSet<Vec<u8>>,
        inserted_bytes: &[u8],
        key_len: usize,
    ) -> Result<Option<(CompoundKey, CompoundKey)>> {
        if candidates.len() > MAX_NEIGHBOURS {
            return Ok(None);
        }
        let mut sorted: Vec<(Vec<u8>, u16, f64)> = candidates.to_vec();
        sorted.sort_by(|a, b| a.0.cmp(&b.0));
        let n = sorted.len();
        let positions: FxHashMap<&[u8], usize> = sorted
            .iter()
            .enumerate()
            .map(|(i, (k, _, _))| (k.as_slice(), i))
            .collect();
        let mut removable: Vec<(usize, usize, f64)> = Vec::with_capacity(n);
        for (i, (_, _, d)) in sorted.iter().enumerate() {
            removable.push((n, i, *d));
        }
        removable.sort_by(|a, b| {
            preferred
                .contains(sorted[a.1].0.as_slice())
                .cmp(&preferred.contains(sorted[b.1].0.as_slice()))
                .then_with(|| OrderedFloat(b.2).cmp(&OrderedFloat(a.2)))
                .then_with(|| a.1.cmp(&b.1))
        });

        let old_removable: Vec<usize> = removable
            .iter()
            .filter(|&&(_, i, _)| sorted[i].0.as_slice() != inserted_bytes)
            .map(|&(_, i, _)| i)
            .collect();
        let Some(&first_i) = old_removable.first() else {
            return Ok(None);
        };

        // 1. Single raw-byte early-exit REV probe on `first_i`.
        {
            let (lower, upper) =
                layout_v2::encode_rev_prefix_bounds(table.id, layer, &sorted[first_i].0);
            let prefix_len = lower.len();
            let mut found_u: Option<usize> = None;
            let mut row_count = 0usize;
            self.idx_range_visit(table, &lower, &upper, &mut |k, _v| {
                if row_count >= MAX_ADJACENCY_ROWS {
                    return Err(limit("adjacency rows"));
                }
                row_count += 1;
                if k.len() <= prefix_len {
                    bail!("corrupt HNSW v2 REV key: missing src suffix");
                }
                let src = &k[prefix_len..];
                if let Some(&j) = positions.get(src) {
                    if j != first_i {
                        found_u = Some(j);
                        return Ok(false);
                    }
                }
                Ok(true)
            })?;
            if let Some(j) = found_u {
                let dropped_ck = layout_v2::decode_compound_key(&sorted[first_i].0, key_len)?;
                let witness_ck = layout_v2::decode_compound_key(&sorted[j].0, key_len)?;
                return Ok(Some((dropped_ck, witness_ck)));
            }
        }

        // 2. One batched OUT MultiGet covers all remaining candidates in RAM.
        let out_keys: Vec<Vec<u8>> = sorted
            .iter()
            .map(|(k, _, _)| layout_v2::encode_out_key_raw(table.id, layer, k))
            .collect();
        let raw_outs = self.idx_multi_get(table, &out_keys)?;
        let mut edges = vec![vec![false; n]; n];
        for (u, opt_val) in raw_outs.into_iter().enumerate() {
            if let Some(val_bytes) = opt_val {
                let rec = layout_v2::V2VertexRecord::decode(&val_bytes)?;
                for entry in &rec.entries {
                    if let Some(&v) = positions.get(entry.key_bytes.as_slice()) {
                        edges[u][v] = true;
                    }
                }
            }
        }
        for &i in &old_removable[1..] {
            if let Some(j) = (0..n).find(|&j| j != i && edges[j][i]) {
                let dropped_ck = layout_v2::decode_compound_key(&sorted[i].0, key_len)?;
                let witness_ck = layout_v2::decode_compound_key(&sorted[j].0, key_len)?;
                return Ok(Some((dropped_ck, witness_ck)));
            }
        }
        Ok(None)
    }

    pub(super) fn has_other_live_in_raw(
        &self,
        table: &RelationHandle,
        layer: i64,
        dst_bytes: &[u8],
        exclude_bytes: &[u8],
    ) -> Result<bool> {
        let (lower, upper) = layout_v2::encode_rev_prefix_bounds(table.id, layer, dst_bytes);
        let prefix_len = lower.len();
        let mut found = false;
        self.idx_range_visit(table, &lower, &upper, &mut |k, _v| {
            if k.len() <= prefix_len {
                bail!("corrupt HNSW v2 REV key: missing src suffix");
            }
            if &k[prefix_len..] != exclude_bytes {
                found = true;
                return Ok(false);
            }
            Ok(true)
        })?;
        Ok(found)
    }

    pub(super) fn hnsw_protect_sole_in_edges_v2(
        &self,
        n_bytes: &[u8],
        layer: i64,
        table: &RelationHandle,
        candidates: &[(Vec<u8>, u16, f64)],
        mut selected: Vec<layout_v2::V2NeighbourEntry>,
    ) -> Result<Vec<layout_v2::V2NeighbourEntry>> {
        let mut selected_set: FxHashSet<Vec<u8>> =
            selected.iter().map(|e| e.key_bytes.clone()).collect();
        let mut dropped: Vec<(Vec<u8>, u16, f64)> = candidates
            .iter()
            .filter(|(k, _, _)| !selected_set.contains(k.as_slice()))
            .cloned()
            .collect();
        dropped.sort_by(|a, b| {
            OrderedFloat(a.2)
                .cmp(&OrderedFloat(b.2))
                .then_with(|| a.0.cmp(&b.0))
        });
        for (y_bytes, y_tlen, y_dist) in dropped {
            if self.has_other_live_in_raw(table, layer, &y_bytes, n_bytes)? {
                continue;
            }
            // Swap out the farthest selected edge whose target keeps another live in-edge.
            selected.sort_by(|a, b| b.sort_key().cmp(&a.sort_key()));
            if let Some(pos) = selected
                .iter()
                .position(|z| {
                    self.has_other_live_in_raw(table, layer, &z.key_bytes, n_bytes)
                        .unwrap_or(false)
                })
            {
                let removed = selected.remove(pos);
                selected_set.remove(removed.key_bytes.as_slice());
                selected_set.insert(y_bytes.clone());
                selected.push(layout_v2::V2NeighbourEntry {
                    dist: y_dist,
                    tuple_key_len: y_tlen,
                    key_bytes: y_bytes,
                });
            }
        }
        Ok(selected)
    }

    /// Preserve paths during incremental pruning too: a replacement insertion
    /// must not immediately discard the bridges just repaired by deletion.
    /// As in the bulk builder, shrinking does not extend the neighbourhood.
    pub(super) fn hnsw_preserve_pruned_paths(
        &self,
        target: &CompoundKey,
        layer: i64,
        table: &RelationHandle,
        candidates: &PriorityQueue<CompoundKey, OrderedFloat<f64>>,
        preferred: &PriorityQueue<CompoundKey, Reverse<OrderedFloat<f64>>>,
        cap: usize,
        inserted: Option<&CompoundKey>,
        is_v2: bool,
    ) -> Result<PriorityQueue<CompoundKey, Reverse<OrderedFloat<f64>>>> {
        if candidates.len() > MAX_NEIGHBOURS {
            return Err(limit("pruning vertices"));
        }
        let mut keys: Vec<_> = candidates.iter().map(|(k, _)| k.clone()).collect();
        keys.sort();
        let n = keys.len();
        let positions: FxHashMap<_, _> = keys
            .iter()
            .cloned()
            .enumerate()
            .map(|(i, k)| (k, i))
            .collect();
        let mut removable = Vec::new();
        for (i, key) in keys.iter().enumerate() {
            removable.push((n, i, candidates.get_priority(key).unwrap().0));
        }
        removable.sort_by(|a, b| {
            preferred
                .get_priority(&keys[a.1])
                .is_some()
                .cmp(&preferred.get_priority(&keys[b.1]).is_some())
                .then_with(|| OrderedFloat(b.2).cmp(&OrderedFloat(a.2)))
                .then_with(|| a.1.cmp(&b.1))
        });
        let mut degree = n;
        let mut kept = vec![true; n];
        // Fast path for the common case (e.g. single-edge shrink `degree == cap + 1`):
        // check whether old candidate edges (`inserted != Some(&keys[i])`) already
        // have a live 2-hop bypass `target -> keys[j] -> keys[i]`.
        for &(_, i, _) in &removable {
            if degree <= cap {
                break;
            }
            if inserted == Some(&keys[i]) || !kept[i] {
                continue;
            }
            let mut has_two_hop = false;
            if is_v2 {
                let mut rows_left = usize::MAX;
                let preds = self.v2_incoming_with_budget(table, layer, &keys[i], &mut rows_left)?;
                for cand_u in preds {
                    if let Some(&j) = positions.get(&cand_u) {
                        if j != i && kept[j] {
                            has_two_hop = true;
                            break;
                        }
                    }
                }
            } else {
                let incident = self.repair_neighbours(table, layer, &keys[i])?;
                for (cand_u, _) in incident {
                    if let Some(&j) = positions.get(&cand_u) {
                        if j != i
                            && kept[j]
                            && self.repair_edge_is_live_fast(table, layer, &cand_u, &keys[i])?
                        {
                            has_two_hop = true;
                            break;
                        }
                    }
                }
            }
            if has_two_hop {
                kept[i] = false;
                degree -= 1;
            }
        }
        if degree <= cap {
            let mut ret = PriorityQueue::new();
            for &(_, i, d) in &removable {
                if kept[i] {
                    ret.push(keys[i].clone(), Reverse(OrderedFloat(d)));
                }
            }
            return Ok(ret);
        }
        // Slow path: need >= 3-hop local paths or external witnesses to reach `cap`.
        let mut edges = vec![vec![false; n + 1]; n + 1];
        if is_v2 {
            let out_keys: Vec<Vec<u8>> = keys
                .iter()
                .map(|k| layout_v2::encode_out_key(table.id, layer, k))
                .collect::<Result<Vec<_>>>()?;
            let raw_outs = self.idx_multi_get(table, &out_keys)?;
            let key_len = target.0.len();
            for (i, opt_val) in raw_outs.into_iter().enumerate() {
                edges[n][i] = kept[i];
                if let Some(val_bytes) = opt_val {
                    let rec = layout_v2::V2VertexRecord::decode(&val_bytes)?;
                    for entry in rec.entries {
                        let dest = layout_v2::decode_compound_key(&entry.key_bytes, key_len)?;
                        if &dest == target {
                            edges[i][n] = true;
                        } else if let Some(&j) = positions.get(&dest) {
                            edges[i][j] = true;
                        }
                    }
                }
            }
        } else {
            for (i, key) in keys.iter().enumerate() {
                edges[n][i] = kept[i];
                for (dest, live) in self.repair_neighbours(table, layer, key)? {
                    if live {
                        if &dest == target {
                            edges[i][n] = true;
                        } else if let Some(&j) = positions.get(&dest) {
                            edges[i][j] = true;
                        }
                    }
                }
            }
        }
        let mut local_work = MAX_REACH_STEPS;
        let mut scratch = ReachabilityScratch::default();
        let mut witnesses = PruningWitnesses::default();
        for new_edge in [false, true] {
            let phase: Vec<_> = removable
                .iter()
                .filter(|(_, i, _)| (inserted == Some(&keys[*i])) == new_edge)
                .collect();
            for &&(_, i, _) in &phase {
                if degree <= cap {
                    break;
                }
                if !edges[n][i] {
                    continue;
                }
                edges[n][i] = false;
                if scratch.reachable(&edges, n, i, &mut local_work)? {
                    degree -= 1;
                } else {
                    edges[n][i] = true;
                }
            }
            for &&(_, i, _) in &phase {
                if degree <= cap {
                    break;
                }
                if !edges[n][i] {
                    continue;
                }
                let sources = keys
                    .iter()
                    .enumerate()
                    .filter(|(j, _)| *j != i && edges[n][*j])
                    .map(|(_, key)| key.clone())
                    .collect();
                if self.hnsw_pruning_witness(
                    table,
                    layer,
                    target,
                    &keys[i],
                    sources,
                    &mut witnesses,
                    None,
                    None,
                    is_v2,
                )? {
                    edges[n][i] = false;
                    degree -= 1;
                }
            }
        }
        if degree > cap {
            return Err(limit("insertion degree cap cannot preserve bypass paths"));
        }
        let mut ret = PriorityQueue::new();
        for (_, i, d) in removable {
            if edges[n][i] {
                ret.push(keys[i].clone(), Reverse(OrderedFloat(d)));
            }
        }
        Ok(ret)
    }

    #[allow(clippy::too_many_arguments)]
    fn hnsw_pruning_witness(
        &self,
        table: &RelationHandle,
        layer: i64,
        target: &CompoundKey,
        destination: &CompoundKey,
        sources: Vec<CompoundKey>,
        witnesses: &mut PruningWitnesses,
        overlay: Option<&WitnessOverlay<'_>>,
        mut out_proof_edges: Option<&mut Vec<(CompoundKey, CompoundKey)>>,
        is_v2: bool,
    ) -> Result<bool> {
        let mut forward_seen: FxHashSet<_> = sources.iter().cloned().collect();
        if forward_seen.contains(destination) {
            return Ok(true);
        }
        let mut backward_seen = FxHashSet::from_iter([destination.clone()]);
        if forward_seen.len() + backward_seen.len() > MAX_WITNESS_VERTICES {
            return Err(limit("pruning witness vertices"));
        }
        let mut forward_parent: FxHashMap<CompoundKey, CompoundKey> = FxHashMap::default();
        let mut backward_parent: FxHashMap<CompoundKey, CompoundKey> = FxHashMap::default();
        let track_path = out_proof_edges.is_some();
        let mut forward = sources;
        let mut backward = vec![destination.clone()];
        while !forward.is_empty() && !backward.is_empty() {
            let reverse = backward.len() < forward.len();
            let mut next_frontier = Vec::new();
            let frontier_nodes: Vec<CompoundKey> = if reverse {
                std::mem::take(&mut backward)
            } else {
                std::mem::take(&mut forward)
            };
            for node in frontier_nodes {
                if is_v2 {
                    if !witnesses.adjacency.contains_key(&node) {
                        if witnesses.adjacency.len() >= MAX_WITNESS_VERTICES {
                            return Err(limit("pruning witness vertices"));
                        }
                        witnesses.adjacency.insert(
                            node.clone(),
                            WitnessNeighbours {
                                raw_keys: Vec::new(),
                                outgoing: None,
                                incoming: None,
                            },
                        );
                    }
                    if reverse {
                        if witnesses.adjacency[&node].incoming.is_none() {
                            let preds = self
                                .v2_incoming_with_budget(
                                    table,
                                    layer,
                                    &node,
                                    &mut witnesses.rows_left,
                                )?
                                .into_iter()
                                .filter(|k| k != target)
                                .collect();
                            witnesses.adjacency.get_mut(&node).unwrap().incoming = Some(preds);
                        }
                    } else if witnesses.adjacency[&node].outgoing.is_none() {
                        let outs = self
                            .v2_outgoing_with_budget(
                                table,
                                layer,
                                &node,
                                &mut witnesses.rows_left,
                            )?
                            .into_iter()
                            .filter(|k| k != target)
                            .collect();
                        witnesses.adjacency.get_mut(&node).unwrap().outgoing = Some(outs);
                    }
                } else {
                    if !witnesses.adjacency.contains_key(&node) {
                        if witnesses.adjacency.len() >= MAX_WITNESS_VERTICES {
                            return Err(limit("pruning witness vertices"));
                        }
                        let mut raw_keys = Vec::new();
                        let mut outgoing = Vec::new();
                        for (key, live) in self.repair_neighbours_with_budget(
                            table,
                            layer,
                            &node,
                            &mut witnesses.rows_left,
                        )? {
                            if &key == target {
                                continue;
                            }
                            if live {
                                outgoing.push(key.clone());
                            }
                            raw_keys.push(key);
                        }
                        witnesses.adjacency.insert(
                            node.clone(),
                            WitnessNeighbours {
                                raw_keys,
                                outgoing: Some(outgoing),
                                incoming: None,
                            },
                        );
                    }
                    if reverse {
                        let needs_incoming = witnesses
                            .adjacency
                            .get(&node)
                            .is_some_and(|w| w.incoming.is_none());
                        if needs_incoming {
                            let raw_keys = witnesses.adjacency[&node].raw_keys.clone();
                            let mut incoming = Vec::new();
                            for key in raw_keys {
                                witnesses.rows_left = witnesses
                                    .rows_left
                                    .checked_sub(1)
                                    .ok_or_else(|| limit("pruning witness adjacency rows"))?;
                                let rev_key = table.encode_key_for_store(
                                    &edge_key(layer, &key, &node),
                                    Default::default(),
                                )?;
                                let rev_bytes = self.idx_get(table, &rev_key)?.ok_or_else(|| {
                                    miette!(
                                        "corrupt HNSW index: missing reverse edge during witness search"
                                    )
                                })?;
                                let ignored = match hnsw_edge_is_deleted_fast(&rev_bytes) {
                                    Some(b) => b,
                                    None => {
                                        let value = try_decode_val_only(&rev_key, &rev_bytes)?;
                                        value
                                            .get(2)
                                            .and_then(DataValue::get_bool)
                                            .ok_or_else(|| miette!("corrupt HNSW reverse flag"))?
                                    }
                                };
                                if !ignored {
                                    incoming.push(key);
                                }
                            }
                            witnesses.adjacency.get_mut(&node).unwrap().incoming = Some(incoming);
                        }
                    }
                }
                let stored_entry = &witnesses.adjacency[&node];
                let stored: &[CompoundKey] = if reverse {
                    stored_entry.incoming.as_deref().unwrap()
                } else {
                    stored_entry.outgoing.as_deref().unwrap()
                };
                let neighbours: Vec<CompoundKey> = if let Some((plan, from)) =
                    overlay.and_then(|plan| plan.positions.get(&node).map(|&i| (plan, i)))
                {
                    // Read the current plan in either direction; never cache
                    // proposed or previously pruned incident-to-incident edges.
                    (0..plan.keys.len())
                        .filter(|&j| {
                            if reverse {
                                plan.edges[j][from]
                            } else {
                                plan.edges[from][j]
                            }
                        })
                        .map(|j| plan.keys[j].clone())
                        .chain(
                            stored
                                .iter()
                                .filter(|key| !plan.positions.contains_key(*key))
                                .cloned(),
                        )
                        .collect()
                } else {
                    stored.to_vec()
                };
                let (seen, opposite) = if reverse {
                    (&mut backward_seen, &forward_seen)
                } else {
                    (&mut forward_seen, &backward_seen)
                };
                for next in neighbours {
                    witnesses.steps_left = witnesses
                        .steps_left
                        .checked_sub(1)
                        .ok_or_else(|| limit("pruning witness reachability work"))?;
                    // Check the proof before scheduling unrelated expansion.
                    if opposite.contains(&next) {
                        if let Some(proof_out) = out_proof_edges.as_deref_mut() {
                            // Reconstruct directed path edges from source -> ... -> destination.
                            if reverse {
                                // Directed edge: next -> node -> ... -> destination
                                proof_out.push((next.clone(), node.clone()));
                                let mut cur = next.clone();
                                while let Some(prev) = forward_parent.get(&cur) {
                                    proof_out.push((prev.clone(), cur.clone()));
                                    cur = prev.clone();
                                }
                                let mut cur = node.clone();
                                while let Some(succ) = backward_parent.get(&cur) {
                                    proof_out.push((cur.clone(), succ.clone()));
                                    cur = succ.clone();
                                }
                            } else {
                                // Directed edge: node -> next -> ... -> destination
                                proof_out.push((node.clone(), next.clone()));
                                let mut cur = node.clone();
                                while let Some(prev) = forward_parent.get(&cur) {
                                    proof_out.push((prev.clone(), cur.clone()));
                                    cur = prev.clone();
                                }
                                let mut cur = next.clone();
                                while let Some(succ) = backward_parent.get(&cur) {
                                    proof_out.push((cur.clone(), succ.clone()));
                                    cur = succ.clone();
                                }
                            }
                        }
                        return Ok(true);
                    }
                    if !seen.contains(&next) {
                        if seen.len() + opposite.len() >= MAX_WITNESS_VERTICES {
                            return Err(limit("pruning witness vertices"));
                        }
                        seen.insert(next.clone());
                        if track_path {
                            if reverse {
                                backward_parent.insert(next.clone(), node.clone());
                            } else {
                                forward_parent.insert(next.clone(), node.clone());
                            }
                        }
                        next_frontier.push(next);
                    }
                }
            }
            if reverse {
                backward = next_frontier;
            } else {
                forward = next_frontier;
            }
        }
        Ok(false)
    }

    /// During build reconciliation the base relation is already newer than the
    /// detached graph. Seed removed/changed vectors before removing any of them.
    pub(crate) fn hnsw_remove_snapshot_rows(
        &mut self,
        manifest: &HnswIndexManifest,
        orig: &RelationHandle,
        table: &RelationHandle,
        rows: &[&Tuple],
    ) -> Result<()> {
        self.hnsw_mutations_incomplete += 1;
        let mut cache = VectorCache::new(manifest.distance);
        for row in rows {
            let key = row[..orig.index_key_len()].to_vec();
            for &field in &manifest.vec_fields {
                match &row[field] {
                    DataValue::Vec(v) => {
                        cache.insert((key.clone(), field, -1), v.clone());
                    }
                    DataValue::List(values) => {
                        for (sub, value) in values.iter().enumerate() {
                            if let DataValue::Vec(v) = value {
                                cache.insert((key.clone(), field, sub as i32), v.clone());
                            }
                        }
                    }
                    _ => {}
                }
            }
        }
        for row in rows {
            self.hnsw_remove_except(
                manifest,
                orig,
                table,
                row,
                &FxHashSet::default(),
                &mut cache,
                None,
                false,
                None,
            )?;
        }
        self.hnsw_mutations_incomplete -= 1;
        Ok(())
    }

    /// Speculatively find the first old edge `(dropped_v, witness_u)` in
    /// `hnsw_preserve_pruned_paths` order that has a live 2-hop witness
    /// `target -> witness_u -> dropped_v` on a read snapshot outside
    /// `tt_commit_lock`. The caller re-verifies `witness_u -> dropped_v` is
    /// still live inside `tt_commit_lock` before dropping `dropped_v`.
    pub(super) fn hnsw_find_fast_drop(
        &self,
        layer: i64,
        table: &RelationHandle,
        candidates: &PriorityQueue<CompoundKey, OrderedFloat<f64>>,
        preferred: &PriorityQueue<CompoundKey, Reverse<OrderedFloat<f64>>>,
        inserted: Option<&CompoundKey>,
        is_v2: bool,
    ) -> Result<Option<(CompoundKey, CompoundKey)>> {
        if candidates.len() > MAX_NEIGHBOURS {
            return Ok(None);
        }
        let mut keys: Vec<_> = candidates.iter().map(|(k, _)| k.clone()).collect();
        keys.sort();
        let n = keys.len();
        let positions: FxHashMap<_, _> = keys
            .iter()
            .cloned()
            .enumerate()
            .map(|(i, k)| (k, i))
            .collect();
        let mut removable = Vec::with_capacity(n);
        for (i, key) in keys.iter().enumerate() {
            removable.push((n, i, candidates.get_priority(key).unwrap().0));
        }
        removable.sort_by(|a, b| {
            preferred
                .get_priority(&keys[a.1])
                .is_some()
                .cmp(&preferred.get_priority(&keys[b.1]).is_some())
                .then_with(|| OrderedFloat(b.2).cmp(&OrderedFloat(a.2)))
                .then_with(|| a.1.cmp(&b.1))
        });
        for &(_, i, _) in &removable {
            if inserted == Some(&keys[i]) {
                continue;
            }
            if is_v2 {
                let mut rows_left = usize::MAX;
                let preds = self.v2_incoming_with_budget(table, layer, &keys[i], &mut rows_left)?;
                for cand_u in preds {
                    if let Some(&j) = positions.get(&cand_u) {
                        if j != i {
                            return Ok(Some((keys[i].clone(), cand_u)));
                        }
                    }
                }
            } else {
                let incident = self.repair_neighbours(table, layer, &keys[i])?;
                for (cand_u, _) in incident {
                    if let Some(&j) = positions.get(&cand_u) {
                        if j != i
                            && self.repair_edge_is_live_fast(table, layer, &cand_u, &keys[i])?
                        {
                            return Ok(Some((keys[i].clone(), cand_u)));
                        }
                    }
                }
            }
        }
        Ok(None)
    }

    pub(super) fn v2_edge_is_live(
        &self,
        table: &RelationHandle,
        layer: i64,
        from: &CompoundKey,
        to: &CompoundKey,
    ) -> Result<bool> {
        let (from_bytes, _) = layout_v2::encode_compound_key(from)?;
        let (to_bytes, _) = layout_v2::encode_compound_key(to)?;
        let rev_key = layout_v2::encode_rev_key_raw(table.id, layer, &to_bytes, &from_bytes);
        self.idx_exists(table, &rev_key)
    }

    pub(super) fn v2_outgoing_with_budget(
        &self,
        table: &RelationHandle,
        layer: i64,
        node: &CompoundKey,
        rows_left: &mut usize,
    ) -> Result<Vec<CompoundKey>> {
        *rows_left = rows_left
            .checked_sub(1)
            .ok_or_else(|| limit("pruning witness adjacency rows"))?;
        let out_key = layout_v2::encode_out_key(table.id, layer, node)?;
        let Some(val_bytes) = self.idx_get(table, &out_key)? else {
            return Ok(Vec::new());
        };
        let rec = layout_v2::V2VertexRecord::decode(&val_bytes)?;
        let key_len = node.0.len();
        let mut out = Vec::with_capacity(rec.entries.len());
        for entry in rec.entries {
            out.push(layout_v2::decode_compound_key(&entry.key_bytes, key_len)?);
        }
        Ok(out)
    }

    pub(super) fn v2_incoming_raw_with_budget(
        &self,
        table: &RelationHandle,
        layer: i64,
        dst_bytes: &[u8],
        rows_left: &mut usize,
    ) -> Result<Vec<Vec<u8>>> {
        let (lower, upper) = layout_v2::encode_rev_prefix_bounds(table.id, layer, dst_bytes);
        let prefix_len = lower.len();
        let mut out = Vec::new();
        let mut count = 0usize;
        self.idx_range_visit(table, &lower, &upper, &mut |k, _v| {
            if count >= MAX_ADJACENCY_ROWS {
                return Err(limit("adjacency rows"));
            }
            count += 1;
            *rows_left = rows_left
                .checked_sub(1)
                .ok_or_else(|| limit("pruning witness adjacency rows"))?;
            if k.len() <= prefix_len {
                bail!("corrupt HNSW v2 REV key: missing src suffix");
            }
            out.push(k[prefix_len..].to_vec());
            Ok(true)
        })?;
        Ok(out)
    }

    pub(super) fn v2_incoming_with_budget(
        &self,
        table: &RelationHandle,
        layer: i64,
        node: &CompoundKey,
        rows_left: &mut usize,
    ) -> Result<Vec<CompoundKey>> {
        let (dst_bytes, _) = layout_v2::encode_compound_key(node)?;
        let raw_preds = self.v2_incoming_raw_with_budget(table, layer, &dst_bytes, rows_left)?;
        let key_len = node.0.len();
        raw_preds
            .into_iter()
            .map(|src| layout_v2::decode_compound_key(&src, key_len))
            .collect()
    }

    /// Fast point-get check returning whether edge `(from, to)` exists and has
    /// `ignore_link == false`, avoiding full MessagePack value allocation on
    /// standard 42-byte edge rows while preserving exact corruption errors.
    pub(super) fn repair_edge_is_live_fast(
        &self,
        table: &RelationHandle,
        layer: i64,
        from: &CompoundKey,
        to: &CompoundKey,
    ) -> Result<bool> {
        let key = table.encode_key_for_store(&edge_key(layer, from, to), Default::default())?;
        let Some(vvec) = self.idx_get(table, &key)? else {
            return Ok(false);
        };
        if let Some(is_deleted) = hnsw_edge_is_deleted_fast(&vvec) {
            return Ok(!is_deleted);
        }
        let val = try_decode_val_only(&key, &vvec)?;
        let ignored = val
            .get(2)
            .and_then(DataValue::get_bool)
            .ok_or_else(|| miette!("corrupt HNSW edge flag"))?;
        Ok(!ignored)
    }

    fn repair_edge_value(
        &self,
        table: &RelationHandle,
        layer: i64,
        from: &CompoundKey,
        to: &CompoundKey,
    ) -> Result<Option<Tuple>> {
        let key = table.encode_key_for_store(&edge_key(layer, from, to), Default::default())?;
        self.idx_get(table, &key)?
            .map(|v| try_decode_val_only(&key, &v))
            .transpose()
    }

    fn repair_put_edge(
        &mut self,
        table: &RelationHandle,
        layer: i64,
        from: &CompoundKey,
        to: &CompoundKey,
        value: &[DataValue],
    ) -> Result<()> {
        let key = table.encode_key_for_store(&edge_key(layer, from, to), Default::default())?;
        let val = table.encode_val_only_for_store(value, Default::default())?;
        self.idx_put(table, &key, &val)
    }

    fn repair_neighbours(
        &self,
        table: &RelationHandle,
        layer: i64,
        node: &CompoundKey,
    ) -> Result<Vec<(CompoundKey, bool)>> {
        let mut rows_left = usize::MAX;
        self.repair_neighbours_with_budget(table, layer, node, &mut rows_left)
    }

    fn repair_neighbours_with_budget(
        &self,
        table: &RelationHandle,
        layer: i64,
        node: &CompoundKey,
        rows_left: &mut usize,
    ) -> Result<Vec<(CompoundKey, bool)>> {
        let n = node.0.len();
        let mut prefix = Vec::with_capacity(n + 3);
        prefix.push(DataValue::from(layer));
        prefix.extend_from_slice(&node.0);
        prefix.push(DataValue::from(node.1 as i64));
        prefix.push(DataValue::from(node.2 as i64));
        let mut ret = Vec::new();
        let mut count = 0usize;
        table.scan_prefix_raw_visit(self, &prefix, &mut |kvec, suffix, vvec| {
            if count >= MAX_ADJACENCY_ROWS {
                return Err(limit("adjacency rows"));
            }
            count += 1;
            *rows_left = rows_left
                .checked_sub(1)
                .ok_or_else(|| limit("pruning witness adjacency rows"))?;
            let ignored = match hnsw_edge_is_deleted_fast(vvec) {
                Some(b) => b,
                None => {
                    let vals = try_decode_val_only(kvec, vvec)?;
                    if vals.len() != 3 {
                        bail!("corrupt HNSW edge row during repair");
                    }
                    vals[2]
                        .get_bool()
                        .ok_or_else(|| miette!("corrupt HNSW edge flag"))?
                }
            };
            let dst = decode_edge_destination(suffix, n).map_err(|e| {
                // Undecodable bytes keep their own error, which names the index.
                if e.downcast_ref::<super::damage::UndecodableIndexBytes>().is_some() {
                    e
                } else {
                    miette!("corrupt HNSW edge row during repair")
                }
            })?;
            if dst != *node {
                ret.push((dst, !ignored));
            }
            Ok(true)
        })?;
        Ok(ret)
    }

    /// Whether `node` has an active incoming edge on `layer` from a vertex
    /// outside `exclude` (0.19.2 orphan guard). Every active edge `u -> node`
    /// has a bookkeeping row `node -> u`, so `node`'s own rows enumerate its
    /// possible predecessors. Over the scan bound this answers `true`: the
    /// guard then leaves the vertex alone rather than failing the write.
    pub(super) fn has_other_live_in(
        &self,
        table: &RelationHandle,
        layer: i64,
        node: &CompoundKey,
        exclude: &[&CompoundKey],
        is_v2: bool,
    ) -> Result<bool> {
        if is_v2 {
            let (dst_bytes, _) = layout_v2::encode_compound_key(node)?;
            let exclude_bytes: Vec<Vec<u8>> = exclude
                .iter()
                .map(|k| layout_v2::encode_compound_key(k).map(|(b, _)| b))
                .collect::<Result<Vec<_>>>()?;
            let (lower, upper) = layout_v2::encode_rev_prefix_bounds(table.id, layer, &dst_bytes);
            let prefix_len = lower.len();
            let mut found = false;
            self.idx_range_visit(table, &lower, &upper, &mut |k, _v| {
                if k.len() <= prefix_len {
                    bail!("corrupt HNSW v2 REV key: missing src suffix");
                }
                let src = &k[prefix_len..];
                if !exclude_bytes.iter().any(|ex| ex.as_slice() == src) {
                    found = true;
                    return Ok(false);
                }
                Ok(true)
            })?;
            return Ok(found);
        }
        let mut rows = usize::MAX;
        let rows = match self.repair_neighbours_with_budget(table, layer, node, &mut rows) {
            Ok(rows) => rows,
            Err(err) if repair_limit_reason(&err).is_some() => return Ok(true),
            Err(err) => return Err(err),
        };
        for (u, _) in rows {
            if exclude.contains(&&u) {
                continue;
            }
            if self.repair_edge_is_live_fast(table, layer, &u, node)? {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Orphan guard for the heuristic fallback shrink (0.19.2). The heuristic
    /// selection may drop `n -> y` where that edge is `y`'s only active
    /// in-edge. Keep each such edge by swapping out the farthest selected edge
    /// whose target keeps another in-edge; the selection size never grows.
    pub(super) fn hnsw_protect_sole_in_edges(
        &self,
        n: &CompoundKey,
        layer: i64,
        table: &RelationHandle,
        candidates: &PriorityQueue<CompoundKey, OrderedFloat<f64>>,
        mut selected: PriorityQueue<CompoundKey, Reverse<OrderedFloat<f64>>>,
        is_v2: bool,
    ) -> Result<PriorityQueue<CompoundKey, Reverse<OrderedFloat<f64>>>> {
        let mut dropped: Vec<(CompoundKey, f64)> = candidates
            .iter()
            .filter(|(k, _)| selected.get(*k).is_none())
            .map(|(k, d)| (k.clone(), d.0))
            .collect();
        dropped.sort_by(|a, b| {
            OrderedFloat(a.1)
                .cmp(&OrderedFloat(b.1))
                .then_with(|| a.0.cmp(&b.0))
        });
        for (y, d) in dropped {
            if self.has_other_live_in(table, layer, &y, &[n], is_v2)? {
                continue;
            }
            let mut kept: Vec<(CompoundKey, f64)> = selected
                .iter()
                .map(|(k, Reverse(OrderedFloat(d)))| (k.clone(), *d))
                .collect();
            kept.sort_by(|a, b| {
                OrderedFloat(b.1)
                    .cmp(&OrderedFloat(a.1))
                    .then_with(|| a.0.cmp(&b.0))
            });
            for (z, _) in kept {
                if self.has_other_live_in(table, layer, &z, &[n], is_v2)? {
                    selected.remove(&z);
                    selected.push(y.clone(), Reverse(OrderedFloat(d)));
                    break;
                }
            }
        }
        Ok(selected)
    }

    /// Layout v2 orphan guard for insertion. Called when every neighbour of a
    /// newly inserted vertex `x` declined or pruned its link back on `layer`.
    /// Gives `x` an in-link without making any other vertex unreachable:
    ///
    /// 1. a neighbour with spare degree takes the link, nearest first;
    /// 2. else a full neighbour `n` swaps out its farthest edge `n -> y` that a
    ///    detour replaces: `x -> y` (so `n -> x -> y`), or an edge `w -> y`
    ///    from another out-neighbour of `n` or of `x`;
    /// 3. else a bounded forward search from the neighbours over stored edges
    ///    finds a vertex with spare degree, which takes the link.
    ///
    /// Through 0.21.0 step 2 swapped out any edge whose target kept another
    /// in-edge, which is not reachability: the other in-edge could come from a
    /// vertex only that edge reached. Returns whether a link was restored;
    /// when none was, `x` stays without an in-link on `layer` (the caller
    /// warns) and no existing path is lost.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn hnsw_restore_in_link_v2(
        &mut self,
        inserted_bytes: &[u8],
        inserted_tlen: u16,
        q: &Vector,
        x_out: &[layout_v2::V2NeighbourEntry],
        layer: i64,
        cap: usize,
        table: &RelationHandle,
        orig: &RelationHandle,
        cache: &mut VectorCache<'_, '_>,
    ) -> Result<bool> {
        let mut by_distance: Vec<&layout_v2::V2NeighbourEntry> = x_out.iter().collect();
        by_distance.sort_by(|a, b| a.sort_key().cmp(&b.sort_key()));
        let out_keys: Vec<Vec<u8>> = by_distance
            .iter()
            .map(|e| layout_v2::encode_out_key_raw(table.id, layer, &e.key_bytes))
            .collect();
        let mut recs = Vec::with_capacity(by_distance.len());
        for opt_val in self.idx_multi_get(table, &out_keys)? {
            let Some(val_bytes) = opt_val else {
                return Err(dangling("corrupt HNSW v2 index: missing neighbour OUT record"));
            };
            recs.push(layout_v2::V2VertexRecord::decode(&val_bytes)?);
        }
        if recs.iter().any(|r| r.find_entry(inserted_bytes).is_some()) {
            return Ok(true);
        }
        // 1. Spare degree.
        for (i, e) in by_distance.iter().enumerate() {
            if recs[i].entries.len() < cap {
                let rec = recs[i].clone();
                self.v2_link_inserted(
                    table,
                    layer,
                    &out_keys[i],
                    &e.key_bytes,
                    rec,
                    None,
                    e.dist,
                    inserted_bytes,
                    inserted_tlen,
                )?;
                return Ok(true);
            }
        }
        // 2. Swap out an edge a detour replaces.
        let x_targets: FxHashSet<&[u8]> = x_out.iter().map(|e| e.key_bytes.as_slice()).collect();
        let mut rows_left = MAX_WITNESS_ROWS;
        'neighbours: for (i, e) in by_distance.iter().enumerate() {
            let n = e.key_bytes.as_slice();
            for cand in recs[i].entries.iter().rev() {
                let y = cand.key_bytes.as_slice();
                let mut detour = x_targets.contains(y);
                if !detour {
                    let first_hops = recs[i]
                        .entries
                        .iter()
                        .map(|w| w.key_bytes.as_slice())
                        .chain(x_targets.iter().copied())
                        .filter(|&w| w != y && w != n);
                    for w in first_hops {
                        if rows_left == 0 {
                            break 'neighbours;
                        }
                        rows_left -= 1;
                        let rev = layout_v2::encode_rev_key_raw(table.id, layer, y, w);
                        if self.idx_exists(table, &rev)? {
                            detour = true;
                            break;
                        }
                    }
                }
                if detour {
                    let y = y.to_vec();
                    let rec = recs[i].clone();
                    self.v2_link_inserted(
                        table,
                        layer,
                        &out_keys[i],
                        n,
                        rec,
                        Some(&y),
                        e.dist,
                        inserted_bytes,
                        inserted_tlen,
                    )?;
                    return Ok(true);
                }
            }
        }
        // 3. A vertex with spare degree that the neighbours reach.
        let mut rows_left = MAX_WITNESS_ROWS;
        let mut seen: FxHashSet<Vec<u8>> =
            by_distance.iter().map(|e| e.key_bytes.clone()).collect();
        let mut queue: std::collections::VecDeque<(Vec<u8>, u16)> = recs
            .iter()
            .flat_map(|r| r.entries.iter())
            .map(|e| (e.key_bytes.clone(), e.tuple_key_len))
            .collect();
        while let Some((z, z_tlen)) = queue.pop_front() {
            if z.as_slice() == inserted_bytes || !seen.insert(z.clone()) {
                continue;
            }
            if seen.len() > MAX_WITNESS_VERTICES || rows_left == 0 {
                break;
            }
            rows_left -= 1;
            let z_out_key = layout_v2::encode_out_key_raw(table.id, layer, &z);
            let Some(val_bytes) = self.idx_get(table, &z_out_key)? else {
                continue;
            };
            let rec = layout_v2::V2VertexRecord::decode(&val_bytes)?;
            if rec.entries.len() < cap && rec.find_entry(inserted_bytes).is_none() {
                // A relay whose vector cannot be read (a row removed earlier
                // in this statement) is skipped.
                if cache
                    .ensure_raw_keys(&[(z.clone(), z_tlen)], orig, self)
                    .is_ok()
                {
                    let dist = cache.dist(q, cache.get_raw_key(&z));
                    self.v2_link_inserted(
                        table,
                        layer,
                        &z_out_key,
                        &z,
                        rec,
                        None,
                        dist,
                        inserted_bytes,
                        inserted_tlen,
                    )?;
                    return Ok(true);
                }
            }
            queue.extend(
                rec.entries
                    .iter()
                    .map(|e| (e.key_bytes.clone(), e.tuple_key_len)),
            );
        }
        Ok(false)
    }

    /// Link `src -> inserted` in `src`'s `OUT` record `rec` (at `out_key`),
    /// first removing `src -> drop` when given, and update `REV`.
    #[allow(clippy::too_many_arguments)]
    fn v2_link_inserted(
        &mut self,
        table: &RelationHandle,
        layer: i64,
        out_key: &[u8],
        src: &[u8],
        mut rec: layout_v2::V2VertexRecord,
        drop: Option<&[u8]>,
        dist: f64,
        inserted_bytes: &[u8],
        inserted_tlen: u16,
    ) -> Result<()> {
        if let Some(y) = drop {
            rec.remove_entry(y);
            let old_rev = layout_v2::encode_rev_key_raw(table.id, layer, y, src);
            self.idx_del(table, &old_rev)?;
        }
        rec.insert_non_shrinking(dist, inserted_tlen, inserted_bytes.to_vec());
        rec.clear_diverse_prefix();
        self.idx_put(table, out_key, &rec.encode()?)?;
        let rev = layout_v2::encode_rev_key_raw(table.id, layer, inserted_bytes, src);
        self.idx_put(table, &rev, &[])?;
        Ok(())
    }

    /// Orphan guard for insertion on layout v1 (0.19.2). Called when every
    /// neighbour of a newly inserted vertex declined or pruned its link back
    /// on `layer`. Tries the neighbours nearest first: one with spare degree
    /// simply takes the link; a full one swaps out its farthest edge whose
    /// target keeps another active in-edge, so its degree stays at `cap` and
    /// no other vertex is orphaned in exchange. Returns whether a link was
    /// restored.
    pub(super) fn hnsw_restore_in_link(
        &mut self,
        inserted: &CompoundKey,
        neighbours: &[(CompoundKey, f64)],
        layer: i64,
        cap: usize,
        table: &RelationHandle,
    ) -> Result<bool> {
        for (n, dist) in neighbours {
            let mut rows = usize::MAX;
            let outgoing = match self.repair_neighbours_with_budget(table, layer, n, &mut rows) {
                Ok(list) => list,
                Err(err) if repair_limit_reason(&err).is_some() => continue,
                Err(err) => return Err(err),
            };
            let live: Vec<CompoundKey> = outgoing
                .into_iter()
                .filter(|(k, live)| *live && k != inserted)
                .map(|(k, _)| k)
                .collect();
            let link = [
                DataValue::from(*dist),
                DataValue::Null,
                DataValue::from(false),
            ];
            if live.len() < cap {
                self.repair_put_edge(table, layer, n, inserted, &link)?;
                let mut value = self
                    .repair_edge_value(table, layer, n, n)?
                    .ok_or_else(|| dangling("corrupt HNSW index: missing neighbour self row"))?;
                value[0] = DataValue::from((live.len() + 1) as f64);
                self.repair_put_edge(table, layer, n, n, &value)?;
                return Ok(true);
            }
            let mut by_distance = Vec::with_capacity(live.len());
            for y in live {
                let value = self
                    .repair_edge_value(table, layer, n, &y)?
                    .ok_or_else(|| dangling("corrupt HNSW index: missing edge row"))?;
                let d = value[0]
                    .get_float()
                    .ok_or_else(|| miette!("corrupt HNSW edge distance"))?;
                by_distance.push((d, y));
            }
            by_distance.sort_by(|a, b| {
                OrderedFloat(b.0)
                    .cmp(&OrderedFloat(a.0))
                    .then_with(|| a.1.cmp(&b.1))
            });
            for (_, y) in by_distance {
                if !self.has_other_live_in(table, layer, &y, &[n], false)? {
                    continue;
                }
                // Same demotion `hnsw_shrink_neighbour` applies to a pruned
                // edge: the row stays as an ignored reverse-bookkeeping marker.
                let mut dropped = self
                    .repair_edge_value(table, layer, n, &y)?
                    .ok_or_else(|| dangling("corrupt HNSW index: missing edge row"))?;
                dropped[2] = DataValue::from(true);
                self.repair_put_edge(table, layer, n, &y, &dropped)?;
                self.repair_put_edge(table, layer, n, inserted, &link)?;
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Bounded-fallback removal (0.19.1), used when the path-preserving repair
    /// exceeds its work bounds. Each in-neighbour `u` of the removed vertex `x`
    /// replaces its edge `u -> x` with an edge to the out-neighbour of `x` nearest
    /// to `u` that `u` does not already link to. The unlink that follows removes
    /// `u -> x` and decrements `u`'s degree, so every in-neighbour ends at its
    /// prior degree: the degree cap that defeated the full repair cannot be
    /// exceeded. This is the one-edge localized reconnection of the
    /// topology-aware update strategy (arXiv 2503.00402), not a reachability
    /// proof; it keeps each in-neighbour attached to `x`'s neighbourhood instead
    /// of dropping the path as the pre-0.19 unlink did. Work is O(in x out)
    /// distance evaluations over vertices already adjacent to `x`; an
    /// in-neighbour whose own adjacency exceeds the scan bound is skipped (it
    /// keeps its other links), never failing the write.
    pub(super) fn hnsw_reconnect_before_unlink(
        &mut self,
        node: &CompoundKey,
        layer: i64,
        orig: &RelationHandle,
        table: &RelationHandle,
        cache: &mut VectorCache<'_, '_>,
    ) -> Result<usize> {
        let mut rows_left = usize::MAX;
        let incident = match self.repair_neighbours_with_budget(table, layer, node, &mut rows_left)
        {
            Ok(incident) => incident,
            Err(err) if repair_limit_reason(&err).is_some() => return Ok(0),
            Err(err) => return Err(err),
        };
        let outs: Vec<CompoundKey> = incident
            .iter()
            .filter(|(_, live)| *live)
            .map(|(key, _)| key.clone())
            .collect();
        if outs.is_empty() {
            return Ok(0);
        }
        // Active in-neighbours of x and their current out-sets.
        let mut ins: Vec<(CompoundKey, FxHashSet<CompoundKey>)> = Vec::new();
        for (u, _) in &incident {
            let rev_key = table.encode_key_for_store(&edge_key(layer, u, node), Default::default())?;
            let rev_bytes = self
                .idx_get(table, &rev_key)?
                .ok_or_else(|| dangling("corrupt HNSW index: missing reverse edge during repair"))?;
            let incoming_active = match hnsw_edge_is_deleted_fast(&rev_bytes) {
                Some(del) => !del,
                None => {
                    let reverse = try_decode_val_only(&rev_key, &rev_bytes)?;
                    !reverse[2]
                        .get_bool()
                        .ok_or_else(|| miette!("corrupt HNSW reverse flag"))?
                }
            };
            if !incoming_active {
                continue;
            }
            let mut u_rows = usize::MAX;
            let u_out: FxHashSet<CompoundKey> =
                match self.repair_neighbours_with_budget(table, layer, u, &mut u_rows) {
                    Ok(list) => list
                        .into_iter()
                        .filter(|(_, live)| *live)
                        .map(|(k, _)| k)
                        .collect(),
                    Err(err) if repair_limit_reason(&err).is_some() => continue,
                    Err(err) => return Err(err),
                };
            ins.push((u.clone(), u_out));
        }
        let mut warm_keys: Vec<CompoundKey> = ins.iter().map(|(u, _)| u.clone()).collect();
        warm_keys.extend(outs.iter().cloned());
        if !warm_keys.is_empty() {
            cache.ensure_keys(&warm_keys, orig, self)?;
        }
        // Orphan guard (0.19.2): an out-neighbour whose only active in-edge is
        // x -> v loses it in the unlink. Cover those first, each by its nearest
        // still-unassigned in-neighbour; everyone else then takes its nearest
        // target as before. Still one new edge per in-neighbour.
        let mut assigned: Vec<Option<(f64, CompoundKey)>> = vec![None; ins.len()];
        for v in &outs {
            if self.has_other_live_in(table, layer, v, &[node], false)? {
                continue;
            }
            let mut best: Option<(f64, usize)> = None;
            for (i, (u, u_out)) in ins.iter().enumerate() {
                if assigned[i].is_some() || u == v || u_out.contains(v) {
                    continue;
                }
                let d = cache.k_dist(u, v);
                if best.is_none_or(|(bd, bi)| {
                    OrderedFloat(d)
                        .cmp(&OrderedFloat(bd))
                        .then_with(|| u.cmp(&ins[bi].0))
                        .is_lt()
                }) {
                    best = Some((d, i));
                }
            }
            if let Some((d, i)) = best {
                assigned[i] = Some((d, v.clone()));
            }
        }
        for (i, (u, u_out)) in ins.iter().enumerate() {
            if assigned[i].is_some() {
                continue;
            }
            let mut best: Option<(f64, &CompoundKey)> = None;
            for v in &outs {
                if v == u || u_out.contains(v) {
                    continue;
                }
                let d = cache.k_dist(u, v);
                if best.is_none_or(|(bd, bv)| {
                    OrderedFloat(d)
                        .cmp(&OrderedFloat(bd))
                        .then_with(|| v.cmp(bv))
                        .is_lt()
                }) {
                    best = Some((d, v));
                }
            }
            // None: u already links to every out-neighbour of x; it stays attached.
            assigned[i] = best.map(|(d, v)| (d, v.clone()));
        }
        let mut reconnected = 0;
        for ((u, _), target) in ins.iter().zip(assigned) {
            let Some((distance, v)) = target else {
                continue;
            };
            self.repair_put_edge(
                table,
                layer,
                u,
                &v,
                &[
                    DataValue::from(distance),
                    DataValue::Null,
                    DataValue::from(false),
                ],
            )?;
            if self.repair_edge_value(table, layer, &v, u)?.is_none() {
                self.repair_put_edge(
                    table,
                    layer,
                    &v,
                    u,
                    &[
                        DataValue::from(distance),
                        DataValue::Null,
                        DataValue::from(true),
                    ],
                )?;
            }
            let mut value = self
                .repair_edge_value(table, layer, u, u)?
                .ok_or_else(|| dangling("corrupt HNSW index: missing neighbour self row"))?;
            let degree = value
                .first()
                .and_then(DataValue::get_float)
                .ok_or_else(|| miette!("corrupt HNSW self-row: missing numeric degree"))?;
            // +1 here, -1 when the unlink removes the active u -> x edge.
            value[0] = DataValue::from(degree + 1.0);
            self.repair_put_edge(table, layer, u, u, &value)?;
            reconnected += 1;
        }
        Ok(reconnected)
    }

    /// Read-only planning phase of `hnsw_repair_before_remove`, callable on a
    /// read snapshot outside `tt_commit_lock` to pre-compute surviving bypass
    /// edges and minimal liveness-checkable proof edges.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn hnsw_precompute_remove_layer(
        &self,
        node: &CompoundKey,
        layer: i64,
        manifest: &HnswIndexManifest,
        orig: &RelationHandle,
        table: &RelationHandle,
        cache: &mut VectorCache<'_, '_>,
    ) -> Result<PrecomputedLayerRemoval> {
        let is_v2 = manifest.is_layout_v2()?;
        let (incident, keys, positions, incoming, mut edges, mut degrees) = if is_v2 {
            let key_len = node.0.len();
            let (node_bytes, _) = layout_v2::encode_compound_key(node)?;
            let out_key = layout_v2::encode_out_key_raw(table.id, layer, &node_bytes);
            let out_set: FxHashSet<CompoundKey> = match self.idx_get(table, &out_key)? {
                Some(bytes) => {
                    let rec = layout_v2::V2VertexRecord::decode(&bytes)?;
                    rec.entries
                        .into_iter()
                        .map(|e| layout_v2::decode_compound_key(&e.key_bytes, key_len))
                        .collect::<Result<FxHashSet<_>>>()?
                }
                None => FxHashSet::default(),
            };
            let mut rows_left = usize::MAX;
            let in_set: FxHashSet<CompoundKey> = self
                .v2_incoming_raw_with_budget(table, layer, &node_bytes, &mut rows_left)?
                .into_iter()
                .map(|src| layout_v2::decode_compound_key(&src, key_len))
                .collect::<Result<FxHashSet<_>>>()?;
            let mut all_keys: Vec<CompoundKey> = out_set
                .iter()
                .chain(in_set.iter())
                .filter(|k| *k != node)
                .cloned()
                .collect();
            all_keys.sort();
            all_keys.dedup();
            if all_keys.len() > MAX_NEIGHBOURS {
                return Err(limit("incident vertices"));
            }
            let n = all_keys.len();
            let incident: Vec<(CompoundKey, bool)> = all_keys
                .iter()
                .map(|k| (k.clone(), out_set.contains(k)))
                .collect();
            let incoming: Vec<bool> = all_keys.iter().map(|k| in_set.contains(k)).collect();
            let positions: FxHashMap<_, _> = all_keys
                .iter()
                .cloned()
                .enumerate()
                .map(|(i, k)| (k, i))
                .collect();
            let mut edges = vec![vec![false; n]; n];
            let mut degrees = Vec::with_capacity(n);
            let out_keys: Vec<Vec<u8>> = all_keys
                .iter()
                .map(|k| layout_v2::encode_out_key(table.id, layer, k))
                .collect::<Result<Vec<_>>>()?;
            let raw_outs = self.idx_multi_get(table, &out_keys)?;
            for (i, opt_val) in raw_outs.into_iter().enumerate() {
                let mut deg = 0usize;
                if let Some(val_bytes) = opt_val {
                    let rec = layout_v2::V2VertexRecord::decode(&val_bytes)?;
                    for entry in rec.entries {
                        let dest = layout_v2::decode_compound_key(&entry.key_bytes, key_len)?;
                        if &dest != node {
                            deg += 1;
                            if let Some(&j) = positions.get(&dest) {
                                edges[i][j] = true;
                            }
                        }
                    }
                }
                degrees.push(deg);
            }
            (incident, all_keys, positions, incoming, edges, degrees)
        } else {
            let mut incident = self.repair_neighbours(table, layer, node)?;
            if incident.len() > MAX_NEIGHBOURS {
                return Err(limit("incident vertices"));
            }
            incident.sort_by(|a, b| a.0.cmp(&b.0));
            let keys: Vec<_> = incident.iter().map(|(key, _)| key.clone()).collect();
            let n = keys.len();
            let positions: FxHashMap<_, _> = keys
                .iter()
                .cloned()
                .enumerate()
                .map(|(i, k)| (k, i))
                .collect();
            let mut incoming = Vec::with_capacity(n);
            let mut edges = vec![vec![false; n]; n];
            let mut degrees = Vec::with_capacity(n);
            for (i, key) in keys.iter().enumerate() {
                let rev_key =
                    table.encode_key_for_store(&edge_key(layer, key, node), Default::default())?;
                let rev_bytes = self.idx_get(table, &rev_key)?.ok_or_else(|| {
                    dangling("corrupt HNSW index: missing reverse edge during repair")
                })?;
                let active = match hnsw_edge_is_deleted_fast(&rev_bytes) {
                    Some(del) => !del,
                    None => {
                        let reverse = try_decode_val_only(&rev_key, &rev_bytes)?;
                        !reverse[2]
                            .get_bool()
                            .ok_or_else(|| miette!("corrupt HNSW reverse flag"))?
                    }
                };
                incoming.push(active);
                let outgoing = self.repair_neighbours(table, layer, key)?;
                degrees.push(
                    outgoing
                        .iter()
                        .filter(|(dest, live)| *live && dest != node)
                        .count(),
                );
                for (dest, live) in outgoing {
                    if live {
                        if let Some(&j) = positions.get(&dest) {
                            edges[i][j] = true;
                        }
                    }
                }
            }
            (incident, keys, positions, incoming, edges, degrees)
        };
        let n = keys.len();
        let initial_degrees = degrees.clone();
        let mut added = Vec::new();
        let mut g0_seen = vec![false; n];
        let mut g0_stack = Vec::with_capacity(n);
        for i in 0..n {
            if !incoming[i] {
                continue;
            }
            g0_seen.fill(false);
            g0_stack.clear();
            g0_seen[i] = true;
            g0_stack.push(i);
            while let Some(u) = g0_stack.pop() {
                for (v, &connected) in edges[u].iter().enumerate() {
                    if connected && !g0_seen[v] {
                        g0_seen[v] = true;
                        g0_stack.push(v);
                    }
                }
            }
            for j in 0..n {
                if incident[j].1 && i != j && !g0_seen[j] {
                    added.push((i, j, 0.0));
                }
            }
        }
        for &(i, j, _) in &added {
            edges[i][j] = true;
            degrees[i] += 1;
        }
        if n.saturating_mul(manifest.vec_dim) > MAX_VECTOR_COMPONENTS
            || added.len().saturating_mul(manifest.vec_dim) > MAX_DISTANCE_COMPONENTS
        {
            return Err(limit("vector/distance components"));
        }
        if !added.is_empty() {
            cache.ensure_keys(&keys, orig, self)?;
            let vecs_and_norms: Vec<(&Vector, f64)> = keys
                .iter()
                .map(|k| {
                    let v = cache.get_key(k);
                    (v, cache.vec_norm_sq(v))
                })
                .collect();
            for (from, to, distance) in &mut added {
                let (v1, n1) = vecs_and_norms[*from];
                let (v2, n2) = vecs_and_norms[*to];
                *distance = cache.dist_with_both_norms(v1, n1, v2, n2);
            }
            added.sort_by(|a, b| {
                OrderedFloat(b.2)
                    .cmp(&OrderedFloat(a.2))
                    .then_with(|| (a.0, a.1).cmp(&(b.0, b.1)))
            });
        }
        let cap = if layer == 0 {
            manifest.m_max0
        } else {
            manifest.m_max
        };
        prune_redundant_edges(&mut edges, &added, &mut degrees)?;
        let mut ext_proof_edges: Vec<(CompoundKey, CompoundKey)> = Vec::new();
        if degrees.iter().any(|&degree| degree > cap) {
            let mut witnesses = PruningWitnesses::default();
            for &(from, to, _) in &added {
                if degrees[from] <= cap || !edges[from][to] {
                    continue;
                }
                edges[from][to] = false;
                let plan = WitnessOverlay {
                    keys: &keys,
                    positions: &positions,
                    edges: &edges,
                };
                let mut path_edges = Vec::new();
                if self.hnsw_pruning_witness(
                    table,
                    layer,
                    node,
                    &keys[to],
                    vec![keys[from].clone()],
                    &mut witnesses,
                    Some(&plan),
                    Some(&mut path_edges),
                    is_v2,
                )? {
                    degrees[from] -= 1;
                    ext_proof_edges.extend(path_edges);
                } else {
                    edges[from][to] = true;
                }
            }
            if degrees.iter().any(|&degree| degree > cap) {
                return Err(limit("removal degree cap cannot preserve bypass paths"));
            }
        }
        // Build surviving added edges and minimal spanning proof edges across
        // the combined surviving local + external witness graph so local edges
        // downstream of an external witness are also covered in `proof_edges`.
        let mut added_edges = Vec::new();
        for &(from, to, distance) in &added {
            if edges[from][to] {
                added_edges.push((keys[from].clone(), keys[to].clone(), distance));
            }
        }
        let added_key_set: FxHashSet<(CompoundKey, CompoundKey)> = added_edges
            .iter()
            .map(|(u, v, _)| (u.clone(), v.clone()))
            .collect();
        let mut combined_adj: FxHashMap<CompoundKey, Vec<CompoundKey>> = FxHashMap::default();
        for u in 0..n {
            let entry = combined_adj.entry(keys[u].clone()).or_default();
            for (v, &connected) in edges[u].iter().enumerate() {
                if connected {
                    entry.push(keys[v].clone());
                }
            }
        }
        for (u, v) in ext_proof_edges {
            // Skip any local proposed edge that was pruned by a later witness step.
            if let (Some(&ui), Some(&vi)) = (positions.get(&u), positions.get(&v)) {
                if !edges[ui][vi] {
                    continue;
                }
            }
            combined_adj.entry(u).or_default().push(v);
        }
        let mut proof_set: FxHashSet<(CompoundKey, CompoundKey)> = FxHashSet::default();
        let mut bfs_seen: FxHashSet<CompoundKey> = FxHashSet::default();
        let mut bfs_queue = std::collections::VecDeque::new();
        for i in 0..n {
            if !incoming[i] {
                continue;
            }
            bfs_seen.clear();
            bfs_queue.clear();
            bfs_seen.insert(keys[i].clone());
            bfs_queue.push_back(keys[i].clone());
            while let Some(u) = bfs_queue.pop_front() {
                if let Some(nbrs) = combined_adj.get(&u) {
                    for v in nbrs {
                        if bfs_seen.insert(v.clone()) {
                            let edge = (u.clone(), v.clone());
                            if !added_key_set.contains(&edge) {
                                proof_set.insert(edge);
                            }
                            bfs_queue.push_back(v.clone());
                        }
                    }
                }
            }
            for j in 0..n {
                if incident[j].1 && i != j && !bfs_seen.contains(&keys[j]) {
                    return Err(limit("precomputed removal proof incomplete"));
                }
            }
        }
        let mut modified_sources = Vec::new();
        for i in 0..n {
            if degrees[i] > initial_degrees[i] {
                modified_sources.push((
                    keys[i].clone(),
                    degrees[i] - initial_degrees[i],
                    incoming[i],
                ));
            }
        }
        Ok(PrecomputedLayerRemoval {
            layer,
            expected_incident: incident,
            expected_incoming: incoming,
            proof_edges: proof_set.into_iter().collect(),
            added_edges,
            modified_sources,
        })
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn hnsw_repair_before_remove_with_pre(
        &mut self,
        node: &CompoundKey,
        layer: i64,
        manifest: &HnswIndexManifest,
        orig: &RelationHandle,
        table: &RelationHandle,
        cache: &mut VectorCache<'_, '_>,
        pre: Option<&PrecomputedLayerRemoval>,
        no_concurrent_mutations: bool,
    ) -> Result<()> {
        if let Some(p) = pre.filter(|p| p.layer == layer) {
            let cap = if layer == 0 {
                manifest.m_max0
            } else {
                manifest.m_max
            };
            let mut valid = true;
            if !no_concurrent_mutations {
                let mut cur_inc = self.repair_neighbours(table, layer, node)?;
                cur_inc.sort_by(|a, b| a.0.cmp(&b.0));
                if cur_inc != p.expected_incident {
                    valid = false;
                }
                if valid {
                    for ((k, _), &exp_in) in cur_inc.iter().zip(&p.expected_incoming) {
                        let rev_key = table
                            .encode_key_for_store(&edge_key(layer, k, node), Default::default())?;
                        let Some(rev_bytes) = self.idx_get(table, &rev_key)? else {
                            valid = false;
                            break;
                        };
                        let active = match hnsw_edge_is_deleted_fast(&rev_bytes) {
                            Some(del) => !del,
                            None => {
                                let reverse = try_decode_val_only(&rev_key, &rev_bytes)?;
                                !reverse[2]
                                    .get_bool()
                                    .ok_or_else(|| miette!("corrupt HNSW reverse flag"))?
                            }
                        };
                        if active != exp_in {
                            valid = false;
                            break;
                        }
                    }
                }
                if valid {
                    for (u, v) in &p.proof_edges {
                        if !self.repair_edge_is_live_fast(table, layer, u, v)? {
                            valid = false;
                            break;
                        }
                    }
                }
                if valid {
                    for (from, to, _) in &p.added_edges {
                        if self.repair_edge_is_live_fast(table, layer, from, to)? {
                            valid = false;
                            break;
                        }
                    }
                }
            }
            let mut source_self_rows: Vec<(CompoundKey, Tuple, usize)> = Vec::new();
            if valid {
                for (from, delta, inc) in &p.modified_sources {
                    let Some(value) = self.repair_edge_value(table, layer, from, from)? else {
                        valid = false;
                        break;
                    };
                    let deg = value
                        .first()
                        .and_then(DataValue::get_float)
                        .ok_or_else(|| miette!("corrupt HNSW self-row: missing numeric degree"))?
                        as usize;
                    let after_unlink = deg.saturating_sub(usize::from(*inc)) + *delta;
                    if after_unlink > cap {
                        valid = false;
                        break;
                    }
                    source_self_rows.push((from.clone(), value, deg + *delta));
                }
            }
            if valid {
                for (from, to, distance) in &p.added_edges {
                    self.repair_put_edge(
                        table,
                        layer,
                        from,
                        to,
                        &[
                            DataValue::from(*distance),
                            DataValue::Null,
                            DataValue::from(false),
                        ],
                    )?;
                    let rev_key =
                        table.encode_key_for_store(&edge_key(layer, to, from), Default::default())?;
                    if !self.idx_exists(table, &rev_key)? {
                        self.repair_put_edge(
                            table,
                            layer,
                            to,
                            from,
                            &[
                                DataValue::from(*distance),
                                DataValue::Null,
                                DataValue::from(true),
                            ],
                        )?;
                    }
                }
                for (from, mut value, new_deg) in source_self_rows {
                    value[0] = DataValue::from(new_deg as f64);
                    self.repair_put_edge(table, layer, &from, &from, &value)?;
                }
                return Ok(());
            }
        }
        self.hnsw_repair_before_remove(node, layer, manifest, orig, table, cache)
    }

    /// Validate a `PrecomputedLayerRemoval` against live layout v2 `OUT`/`REV`
    /// state inside `tt_commit_lock` (§5.2 item 3).
    #[allow(clippy::too_many_arguments)]
    pub(super) fn hnsw_validate_precomputed_remove_v2(
        &self,
        node: &CompoundKey,
        layer: i64,
        out_rec: &layout_v2::V2VertexRecord,
        rev_raw: &[Vec<u8>],
        manifest: &HnswIndexManifest,
        table: &RelationHandle,
        p: &PrecomputedLayerRemoval,
        no_concurrent_mutations: bool,
    ) -> Result<bool> {
        if p.layer != layer {
            return Ok(false);
        }
        let cap = if layer == 0 {
            manifest.m_max0
        } else {
            manifest.m_max
        };
        if !no_concurrent_mutations {
            let key_len = node.0.len();
            let out_set: FxHashSet<CompoundKey> = out_rec
                .entries
                .iter()
                .map(|e| layout_v2::decode_compound_key(&e.key_bytes, key_len))
                .collect::<Result<FxHashSet<_>>>()?;
            let in_set: FxHashSet<CompoundKey> = rev_raw
                .iter()
                .map(|src| layout_v2::decode_compound_key(src, key_len))
                .collect::<Result<FxHashSet<_>>>()?;
            let mut all_keys: Vec<CompoundKey> = out_set
                .iter()
                .chain(in_set.iter())
                .filter(|k| *k != node)
                .cloned()
                .collect();
            all_keys.sort();
            all_keys.dedup();
            let cur_inc: Vec<(CompoundKey, bool)> = all_keys
                .iter()
                .map(|k| (k.clone(), out_set.contains(k)))
                .collect();
            let cur_in: Vec<bool> = all_keys.iter().map(|k| in_set.contains(k)).collect();
            if cur_inc != p.expected_incident || cur_in != p.expected_incoming {
                return Ok(false);
            }
            for (u, v) in &p.proof_edges {
                if !self.v2_edge_is_live(table, layer, u, v)? {
                    return Ok(false);
                }
            }
            for (from, to, _) in &p.added_edges {
                if self.v2_edge_is_live(table, layer, from, to)? {
                    return Ok(false);
                }
            }
        }
        for (from, delta, inc) in &p.modified_sources {
            let out_key = layout_v2::encode_out_key(table.id, layer, from)?;
            let Some(val_bytes) = self.idx_get(table, &out_key)? else {
                return Ok(false);
            };
            let rec = layout_v2::V2VertexRecord::decode(&val_bytes)?;
            let after_unlink = rec.entries.len().saturating_sub(usize::from(*inc)) + *delta;
            if after_unlink > cap {
                return Ok(false);
            }
        }
        Ok(true)
    }

    /// Read-only path-preserving bypass planner for layout v2 removal (§3.5).
    /// Checks every work limit before returning `added_edges`, so the caller
    /// can fuse bypasses and unlink in one atomic `OUT` write per predecessor.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn hnsw_plan_remove_layer_v2(
        &self,
        node: &CompoundKey,
        layer: i64,
        out_rec: &layout_v2::V2VertexRecord,
        rev_raw: &[Vec<u8>],
        manifest: &HnswIndexManifest,
        orig: &RelationHandle,
        table: &RelationHandle,
        cache: &mut VectorCache<'_, '_>,
    ) -> Result<Vec<(CompoundKey, CompoundKey, f64)>> {
        let key_len = node.0.len();
        let out_set: FxHashSet<CompoundKey> = out_rec
            .entries
            .iter()
            .map(|e| layout_v2::decode_compound_key(&e.key_bytes, key_len))
            .collect::<Result<FxHashSet<_>>>()?;
        let in_set: FxHashSet<CompoundKey> = rev_raw
            .iter()
            .map(|src| layout_v2::decode_compound_key(src, key_len))
            .collect::<Result<FxHashSet<_>>>()?;
        let mut keys: Vec<CompoundKey> = out_set
            .iter()
            .chain(in_set.iter())
            .filter(|k| *k != node)
            .cloned()
            .collect();
        keys.sort();
        keys.dedup();
        if keys.len() > MAX_NEIGHBOURS {
            return Err(limit("incident vertices"));
        }
        let n = keys.len();
        if n == 0 || in_set.is_empty() || out_set.is_empty() {
            return Ok(Vec::new());
        }
        let incident_is_out: Vec<bool> = keys.iter().map(|k| out_set.contains(k)).collect();
        let incoming: Vec<bool> = keys.iter().map(|k| in_set.contains(k)).collect();
        let positions: FxHashMap<_, _> = keys
            .iter()
            .cloned()
            .enumerate()
            .map(|(i, k)| (k, i))
            .collect();
        let mut edges = vec![vec![false; n]; n];
        let mut degrees = Vec::with_capacity(n);
        let out_keys: Vec<Vec<u8>> = keys
            .iter()
            .map(|k| layout_v2::encode_out_key(table.id, layer, k))
            .collect::<Result<Vec<_>>>()?;
        let raw_outs = self.idx_multi_get(table, &out_keys)?;
        for (i, opt_val) in raw_outs.into_iter().enumerate() {
            let mut deg = 0usize;
            if let Some(val_bytes) = opt_val {
                let rec = layout_v2::V2VertexRecord::decode(&val_bytes)?;
                for entry in rec.entries {
                    let dest = layout_v2::decode_compound_key(&entry.key_bytes, key_len)?;
                    if &dest != node {
                        deg += 1;
                        if let Some(&j) = positions.get(&dest) {
                            edges[i][j] = true;
                        }
                    }
                }
            }
            degrees.push(deg);
        }
        let mut added = Vec::new();
        let mut g0_seen = vec![false; n];
        let mut g0_stack = Vec::with_capacity(n);
        for i in 0..n {
            if !incoming[i] {
                continue;
            }
            g0_seen.fill(false);
            g0_stack.clear();
            g0_seen[i] = true;
            g0_stack.push(i);
            while let Some(u) = g0_stack.pop() {
                for (v, &connected) in edges[u].iter().enumerate() {
                    if connected && !g0_seen[v] {
                        g0_seen[v] = true;
                        g0_stack.push(v);
                    }
                }
            }
            for j in 0..n {
                if incident_is_out[j] && i != j && !g0_seen[j] {
                    added.push((i, j, 0.0));
                }
            }
        }
        if added.is_empty() {
            return Ok(Vec::new());
        }
        for &(i, j, _) in &added {
            edges[i][j] = true;
            degrees[i] += 1;
        }
        if n.saturating_mul(manifest.vec_dim) > MAX_VECTOR_COMPONENTS
            || added.len().saturating_mul(manifest.vec_dim) > MAX_DISTANCE_COMPONENTS
        {
            return Err(limit("vector/distance components"));
        }
        cache.ensure_keys(&keys, orig, self)?;
        let vecs_and_norms: Vec<(&Vector, f64)> = keys
            .iter()
            .map(|k| {
                let v = cache.get_key(k);
                (v, cache.vec_norm_sq(v))
            })
            .collect();
        for (from, to, distance) in &mut added {
            let (v1, n1) = vecs_and_norms[*from];
            let (v2, n2) = vecs_and_norms[*to];
            *distance = cache.dist_with_both_norms(v1, n1, v2, n2);
        }
        added.sort_by(|a, b| {
            OrderedFloat(b.2)
                .cmp(&OrderedFloat(a.2))
                .then_with(|| (a.0, a.1).cmp(&(b.0, b.1)))
        });
        let cap = if layer == 0 {
            manifest.m_max0
        } else {
            manifest.m_max
        };
        prune_redundant_edges(&mut edges, &added, &mut degrees)?;
        if degrees.iter().any(|&degree| degree > cap) {
            let mut witnesses = PruningWitnesses::default();
            for &(from, to, _) in &added {
                if degrees[from] <= cap || !edges[from][to] {
                    continue;
                }
                edges[from][to] = false;
                let plan = WitnessOverlay {
                    keys: &keys,
                    positions: &positions,
                    edges: &edges,
                };
                if self.hnsw_pruning_witness(
                    table,
                    layer,
                    node,
                    &keys[to],
                    vec![keys[from].clone()],
                    &mut witnesses,
                    Some(&plan),
                    None,
                    true,
                )? {
                    degrees[from] -= 1;
                } else {
                    edges[from][to] = true;
                }
            }
            if degrees.iter().any(|&degree| degree > cap) {
                return Err(limit("removal degree cap cannot preserve bypass paths"));
            }
        }
        let mut added_edges = Vec::new();
        for (from, to, distance) in added {
            if edges[from][to] {
                added_edges.push((keys[from].clone(), keys[to].clone(), distance));
            }
        }
        Ok(added_edges)
    }

    /// Read-only bounded-fallback reconnection planner for layout v2 (§3.5):
    /// assigns at most 1 replacement edge `u -> v` per `u ∈ I` (covering sole-in
    /// out-neighbours first), so every `u` preserves `deg(u) <= cap` after unlink.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn hnsw_plan_reconnect_fallback_v2(
        &self,
        node: &CompoundKey,
        layer: i64,
        out_rec: &layout_v2::V2VertexRecord,
        rev_raw: &[Vec<u8>],
        orig: &RelationHandle,
        table: &RelationHandle,
        cache: &mut VectorCache<'_, '_>,
    ) -> Result<Vec<(CompoundKey, CompoundKey, f64)>> {
        let key_len = node.0.len();
        let outs: Vec<CompoundKey> = out_rec
            .entries
            .iter()
            .map(|e| layout_v2::decode_compound_key(&e.key_bytes, key_len))
            .collect::<Result<Vec<_>>>()?;
        if outs.is_empty() || rev_raw.is_empty() {
            return Ok(Vec::new());
        }
        let in_keys: Vec<CompoundKey> = rev_raw
            .iter()
            .map(|src| layout_v2::decode_compound_key(src, key_len))
            .collect::<Result<Vec<_>>>()?;
        let out_keys: Vec<Vec<u8>> = rev_raw
            .iter()
            .map(|src| layout_v2::encode_out_key_raw(table.id, layer, src))
            .collect();
        let raw_outs = self.idx_multi_get(table, &out_keys)?;
        let mut ins: Vec<(CompoundKey, FxHashSet<CompoundKey>)> = Vec::with_capacity(in_keys.len());
        for (u, opt_val) in in_keys.into_iter().zip(raw_outs) {
            let mut u_out = FxHashSet::default();
            if let Some(val_bytes) = opt_val {
                let rec = layout_v2::V2VertexRecord::decode(&val_bytes)?;
                for entry in rec.entries {
                    u_out.insert(layout_v2::decode_compound_key(&entry.key_bytes, key_len)?);
                }
            }
            ins.push((u, u_out));
        }
        let mut warm_keys: Vec<CompoundKey> = ins.iter().map(|(u, _)| u.clone()).collect();
        warm_keys.extend(outs.iter().cloned());
        if !warm_keys.is_empty() {
            cache.ensure_keys(&warm_keys, orig, self)?;
        }
        let mut assigned: Vec<Option<(f64, CompoundKey)>> = vec![None; ins.len()];
        for v in &outs {
            if self.has_other_live_in(table, layer, v, &[node], true)? {
                continue;
            }
            let mut best: Option<(f64, usize)> = None;
            for (i, (u, u_out)) in ins.iter().enumerate() {
                if assigned[i].is_some() || u == v || u_out.contains(v) {
                    continue;
                }
                let d = cache.k_dist(u, v);
                if best.is_none_or(|(bd, bi)| {
                    OrderedFloat(d)
                        .cmp(&OrderedFloat(bd))
                        .then_with(|| u.cmp(&ins[bi].0))
                        .is_lt()
                }) {
                    best = Some((d, i));
                }
            }
            if let Some((d, i)) = best {
                assigned[i] = Some((d, v.clone()));
            }
        }
        for (i, (u, u_out)) in ins.iter().enumerate() {
            if assigned[i].is_some() {
                continue;
            }
            let mut best: Option<(f64, &CompoundKey)> = None;
            for v in &outs {
                if v == u || u_out.contains(v) {
                    continue;
                }
                let d = cache.k_dist(u, v);
                if best.is_none_or(|(bd, bv)| {
                    OrderedFloat(d)
                        .cmp(&OrderedFloat(bd))
                        .then_with(|| v.cmp(bv))
                        .is_lt()
                }) {
                    best = Some((d, v));
                }
            }
            assigned[i] = best.map(|(d, v)| (d, v.clone()));
        }
        let mut plan = Vec::new();
        for ((u, _), target) in ins.into_iter().zip(assigned) {
            if let Some((dist, v)) = target {
                plan.push((u, v, dist));
            }
        }
        Ok(plan)
    }

    /// Degree-aware connectivity plan for a layout v2 removal, used when the
    /// exact bypass plan (`hnsw_plan_remove_layer_v2`) hits a repair limit.
    ///
    /// The exact plan adds a bypass for every in-/out-neighbour pair it cannot
    /// prove connected and prunes them farthest first, without regard to
    /// degree. Several bypasses can then pile up on one in-neighbour near the
    /// cap while others have room, and the old bounded fallback (one edge per
    /// in-neighbour) cut whole regions off the entry point (0.21.0).
    ///
    /// This plan works on the strongly connected components of the incident
    /// vertices' surviving edges. It joins the components holding an
    /// in-neighbour in a cycle, one edge each from a vertex with spare degree
    /// (every in-neighbour has one: the slot of its edge to the removed
    /// vertex). Each component of out-neighbours the cycle does not reach
    /// then gets one edge from a reached incident vertex with spare degree,
    /// nearest first. When no reached incident vertex has room, a bounded
    /// forward search from the reached set over stored edges either finds the
    /// component already reachable or finds a reached vertex outside the
    /// neighbourhood with spare degree to link from. Afterwards an added edge
    /// whose source still reaches its target over the other local edges is
    /// dropped again, farthest first.
    ///
    /// Edges are only added, each within its source's cap, so every
    /// in-neighbour still reaches every out-neighbour: every path between
    /// surviving vertices survives the removal. Returns a repair limit when
    /// the bounded search finds no vertex with spare degree.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn hnsw_plan_remove_connect_v2(
        &self,
        node: &CompoundKey,
        layer: i64,
        out_rec: &layout_v2::V2VertexRecord,
        rev_raw: &[Vec<u8>],
        manifest: &HnswIndexManifest,
        orig: &RelationHandle,
        table: &RelationHandle,
        cache: &mut VectorCache<'_, '_>,
    ) -> Result<Vec<(CompoundKey, CompoundKey, f64)>> {
        let key_len = node.0.len();
        let cap = if layer == 0 {
            manifest.m_max0
        } else {
            manifest.m_max
        };
        let out_set: FxHashSet<CompoundKey> = out_rec
            .entries
            .iter()
            .map(|e| layout_v2::decode_compound_key(&e.key_bytes, key_len))
            .collect::<Result<FxHashSet<_>>>()?;
        let in_set: FxHashSet<CompoundKey> = rev_raw
            .iter()
            .map(|src| layout_v2::decode_compound_key(src, key_len))
            .collect::<Result<FxHashSet<_>>>()?;
        let mut keys: Vec<CompoundKey> = out_set
            .iter()
            .chain(in_set.iter())
            .filter(|k| *k != node)
            .cloned()
            .collect();
        keys.sort();
        keys.dedup();
        let n = keys.len();
        if !keys.iter().any(|k| in_set.contains(k)) || !keys.iter().any(|k| out_set.contains(k)) {
            return Ok(Vec::new());
        }
        if n > MAX_CONNECT_VERTICES {
            return Err(limit("incident vertices"));
        }
        if n.saturating_mul(manifest.vec_dim) > MAX_VECTOR_COMPONENTS {
            return Err(limit("vector/distance components"));
        }
        let positions: FxHashMap<CompoundKey, usize> = keys
            .iter()
            .cloned()
            .enumerate()
            .map(|(i, k)| (k, i))
            .collect();
        let is_in: Vec<bool> = keys.iter().map(|k| in_set.contains(k)).collect();

        // Surviving edges: local (between incident vertices) and external.
        let out_keys: Vec<Vec<u8>> = keys
            .iter()
            .map(|k| layout_v2::encode_out_key(table.id, layer, k))
            .collect::<Result<Vec<_>>>()?;
        let raw_outs = self.idx_multi_get(table, &out_keys)?;
        let mut adj: Vec<Vec<usize>> = vec![Vec::new(); n];
        let mut external: Vec<Vec<CompoundKey>> = vec![Vec::new(); n];
        let mut spare = Vec::with_capacity(n);
        for (i, opt_val) in raw_outs.into_iter().enumerate() {
            let mut degree = 0usize;
            if let Some(val_bytes) = opt_val {
                let rec = layout_v2::V2VertexRecord::decode(&val_bytes)?;
                for entry in rec.entries {
                    let dest = layout_v2::decode_compound_key(&entry.key_bytes, key_len)?;
                    if &dest == node {
                        continue;
                    }
                    degree += 1;
                    match positions.get(&dest) {
                        Some(&j) => adj[i].push(j),
                        None => external[i].push(dest),
                    }
                }
            }
            spare.push(cap.saturating_sub(degree));
        }
        let (comp, n_comps) = strongly_connected_components(&adj);
        let mut members: Vec<Vec<usize>> = vec![Vec::new(); n_comps];
        for (i, &c) in comp.iter().enumerate() {
            members[c].push(i);
        }
        cache.ensure_keys(&keys, orig, self)?;
        // Nearest pairs only while the all-pairs distance work stays within the
        // repair's distance bound; otherwise the first eligible pair.
        let use_distance =
            n.saturating_mul(n).saturating_mul(manifest.vec_dim) <= MAX_DISTANCE_COMPONENTS;
        let pick = |cache: &VectorCache<'_, '_>,
                    sources: &mut dyn Iterator<Item = usize>,
                    targets: &[usize]|
         -> Option<(usize, usize)> {
            let mut best: Option<(f64, usize, usize)> = None;
            for s in sources {
                for &t in targets {
                    if s == t {
                        continue;
                    }
                    if !use_distance {
                        return Some((s, t));
                    }
                    let d = cache.k_dist(&keys[s], &keys[t]);
                    if best.is_none_or(|(bd, _, _)| OrderedFloat(d) < OrderedFloat(bd)) {
                        best = Some((d, s, t));
                    }
                }
            }
            best.map(|(_, s, t)| (s, t))
        };

        let mut extra: Vec<Vec<usize>> = vec![Vec::new(); n];
        let mut added: Vec<(usize, usize)> = Vec::new();
        let mut work = MAX_REACH_STEPS;

        // 1. Join the components holding an in-neighbour in a cycle, ordered
        //    greedily by nearest link.
        let in_comps: Vec<usize> = (0..n_comps)
            .filter(|&c| members[c].iter().any(|&i| is_in[i]))
            .collect();
        if in_comps.len() > 1 {
            let mut tour = vec![in_comps[0]];
            let mut rest: Vec<usize> = in_comps[1..].to_vec();
            while !rest.is_empty() {
                let cur = *tour.last().unwrap();
                let mut best: Option<(f64, usize)> = None;
                for (ri, &c) in rest.iter().enumerate() {
                    let d = if use_distance {
                        let mut d = f64::INFINITY;
                        for &s in members[cur].iter().filter(|&&s| spare[s] > 0) {
                            for &t in &members[c] {
                                d = d.min(cache.k_dist(&keys[s], &keys[t]));
                            }
                        }
                        d
                    } else {
                        0.0
                    };
                    if best.is_none_or(|(bd, _)| OrderedFloat(d) < OrderedFloat(bd)) {
                        best = Some((d, ri));
                    }
                }
                tour.push(rest.remove(best.unwrap().1));
            }
            for (pos, &c) in tour.iter().enumerate() {
                let next = tour[(pos + 1) % tour.len()];
                let reached =
                    local_reaches(&adj, &extra, members[c][0], members[next][0], &mut work)
                        .ok_or_else(|| limit("reachability work"))?;
                if reached {
                    continue;
                }
                let choice = pick(
                    cache,
                    &mut members[c].iter().copied().filter(|&s| spare[s] > 0),
                    &members[next],
                );
                let (s, t) =
                    choice.ok_or_else(|| limit("removal connectivity: no spare degree"))?;
                spare[s] -= 1;
                extra[s].push(t);
                added.push((s, t));
            }
        }

        // 2. Reach every remaining component (they hold only out-neighbours),
        //    in topological order, so one link also covers its descendants.
        let mut covered = vec![false; n];
        cover_from(
            &adj,
            &extra,
            &mut covered,
            in_comps.iter().flat_map(|&c| members[c].iter().copied()),
        );
        let mut deferred = Vec::new();
        for c in 0..n_comps {
            if covered[members[c][0]] {
                continue;
            }
            let choice = pick(
                cache,
                &mut (0..n).filter(|&s| covered[s] && spare[s] > 0),
                &members[c],
            );
            match choice {
                Some((s, t)) => {
                    spare[s] -= 1;
                    extra[s].push(t);
                    added.push((s, t));
                    cover_from(&adj, &extra, &mut covered, [t]);
                }
                None => deferred.push(c),
            }
        }

        // 3. No reached incident vertex has room: search forward from the
        //    reached set over stored edges for the component itself or for a
        //    reached vertex with spare degree.
        let mut relays: Vec<(CompoundKey, usize)> = Vec::new();
        if !deferred.is_empty() {
            let mut rows_left = MAX_WITNESS_ROWS;
            let mut pool: Vec<(CompoundKey, usize)> = Vec::new();
            let mut seen: FxHashSet<CompoundKey> = FxHashSet::default();
            let mut queue: std::collections::VecDeque<CompoundKey> = (0..n)
                .filter(|&i| covered[i])
                .flat_map(|i| external[i].iter().cloned())
                .collect();
            let uncovered = |covered: &[bool]| deferred.iter().any(|&c| !covered[members[c][0]]);
            while uncovered(&covered) {
                let Some(z) = queue.pop_front() else {
                    break;
                };
                if !seen.insert(z.clone()) {
                    continue;
                }
                if let Some(&j) = positions.get(&z) {
                    for i in cover_from(&adj, &extra, &mut covered, [j]) {
                        queue.extend(external[i].iter().cloned());
                    }
                    continue;
                }
                if seen.len() > MAX_WITNESS_VERTICES {
                    break;
                }
                let outs = match self.v2_outgoing_with_budget(table, layer, &z, &mut rows_left) {
                    Ok(outs) => outs,
                    Err(err) if repair_limit_reason(&err).is_some() => break,
                    Err(err) => return Err(err),
                };
                if outs.len() < cap {
                    pool.push((z, cap - outs.len()));
                }
                queue.extend(outs.into_iter().filter(|k| k != node));
            }
            for &c in &deferred {
                if covered[members[c][0]] {
                    continue;
                }
                let choice = pick(
                    cache,
                    &mut (0..n).filter(|&s| covered[s] && spare[s] > 0),
                    &members[c],
                );
                if let Some((s, t)) = choice {
                    spare[s] -= 1;
                    extra[s].push(t);
                    added.push((s, t));
                    cover_from(&adj, &extra, &mut covered, [t]);
                    continue;
                }
                let t = members[c][0];
                let mut linked = false;
                for (z, room) in pool.iter_mut() {
                    if *room == 0 {
                        continue;
                    }
                    // A relay whose vector cannot be read (for example a row
                    // removed earlier in this statement) is skipped.
                    if cache
                        .ensure_keys(std::slice::from_ref(z), orig, self)
                        .is_err()
                    {
                        *room = 0;
                        continue;
                    }
                    *room -= 1;
                    relays.push((z.clone(), t));
                    linked = true;
                    break;
                }
                if !linked {
                    return Err(limit("removal connectivity: no spare degree"));
                }
                cover_from(&adj, &extra, &mut covered, [t]);
            }
        }

        // 4. Drop added local edges whose endpoints stay connected without
        //    them, farthest first.
        let mut weighted: Vec<(f64, usize, usize)> = added
            .iter()
            .map(|&(s, t)| (cache.k_dist(&keys[s], &keys[t]), s, t))
            .collect();
        weighted.sort_by(|a, b| {
            OrderedFloat(b.0)
                .cmp(&OrderedFloat(a.0))
                .then_with(|| (a.1, a.2).cmp(&(b.1, b.2)))
        });
        let mut plan = Vec::with_capacity(weighted.len() + relays.len());
        for (d, s, t) in weighted {
            let at = extra[s].iter().position(|&x| x == t).unwrap();
            extra[s].swap_remove(at);
            if local_reaches(&adj, &extra, s, t, &mut work) == Some(true) {
                continue;
            }
            extra[s].push(t);
            plan.push((keys[s].clone(), keys[t].clone(), d));
        }
        for (z, t) in relays {
            let d = cache.k_dist(&z, &keys[t]);
            plan.push((z, keys[t].clone(), d));
        }
        Ok(plan)
    }

    /// Removal plan after the exact plan hit a repair limit: the
    /// connectivity plan, else (it too exceeded its bound) the one-edge
    /// reconnect fallback with a `hnsw.repair_fallback` warning.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn hnsw_plan_remove_connect_or_fallback_v2(
        &self,
        node: &CompoundKey,
        layer: i64,
        out_rec: &layout_v2::V2VertexRecord,
        rev_raw: &[Vec<u8>],
        manifest: &HnswIndexManifest,
        orig: &RelationHandle,
        table: &RelationHandle,
        cache: &mut VectorCache<'_, '_>,
    ) -> Result<Vec<(CompoundKey, CompoundKey, f64)>> {
        match self.hnsw_plan_remove_connect_v2(
            node, layer, out_rec, rev_raw, manifest, orig, table, cache,
        ) {
            Ok(plan) => Ok(plan),
            Err(err) => match repair_limit_reason(&err) {
                Some(reason) => {
                    emit_repair_fallback(&orig.name, "removal", layer, reason);
                    self.hnsw_plan_reconnect_fallback_v2(
                        node, layer, out_rec, rev_raw, orig, table, cache,
                    )
                }
                None => Err(err),
            },
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn hnsw_repair_before_remove(
        &mut self,
        node: &CompoundKey,
        layer: i64,
        manifest: &HnswIndexManifest,
        orig: &RelationHandle,
        table: &RelationHandle,
        cache: &mut VectorCache<'_, '_>,
    ) -> Result<()> {
        let incident = self.repair_neighbours(table, layer, node)?;
        if incident.len() > MAX_NEIGHBOURS {
            return Err(limit("incident vertices"));
        }
        let keys: Vec<_> = incident.iter().map(|(key, _)| key.clone()).collect();
        let n = keys.len();
        let positions: FxHashMap<_, _> = keys
            .iter()
            .cloned()
            .enumerate()
            .map(|(i, k)| (k, i))
            .collect();
        let mut incoming = Vec::with_capacity(n);
        let mut edges = vec![vec![false; n]; n];
        let mut degrees = Vec::with_capacity(n);
        for (i, key) in keys.iter().enumerate() {
            let rev_key = table.encode_key_for_store(&edge_key(layer, key, node), Default::default())?;
            let rev_bytes = self
                .idx_get(table, &rev_key)?
                .ok_or_else(|| dangling("corrupt HNSW index: missing reverse edge during repair"))?;
            let active = match hnsw_edge_is_deleted_fast(&rev_bytes) {
                Some(del) => !del,
                None => {
                    let reverse = try_decode_val_only(&rev_key, &rev_bytes)?;
                    !reverse[2]
                        .get_bool()
                        .ok_or_else(|| miette!("corrupt HNSW reverse flag"))?
                }
            };
            incoming.push(active);
            let outgoing = self.repair_neighbours(table, layer, key)?;
            degrees.push(
                outgoing
                    .iter()
                    .filter(|(dest, live)| *live && dest != node)
                    .count(),
            );
            for (dest, live) in outgoing {
                if live {
                    if let Some(&j) = positions.get(&dest) {
                        edges[i][j] = true;
                    }
                }
            }
        }
        let initial_degrees = degrees.clone();
        // Exact G_0 reachability pre-filter: any pair `(i, j)` already reachable
        // via existing live edges in `edges` (before adding any bypass edge) can
        // never be the sole witness for any other pair and is guaranteed to be
        // dropped by `prune_redundant_edges`. Skipping them produces the exact
        // same final edge set while eliminating ~95%+ of wasted distance and DFS work.
        let mut added = Vec::new();
        let mut g0_seen = vec![false; n];
        let mut g0_stack = Vec::with_capacity(n);
        for i in 0..n {
            if !incoming[i] {
                continue;
            }
            g0_seen.fill(false);
            g0_stack.clear();
            g0_seen[i] = true;
            g0_stack.push(i);
            while let Some(u) = g0_stack.pop() {
                for (v, &connected) in edges[u].iter().enumerate() {
                    if connected && !g0_seen[v] {
                        g0_seen[v] = true;
                        g0_stack.push(v);
                    }
                }
            }
            for j in 0..n {
                if incident[j].1 && i != j && !g0_seen[j] {
                    added.push((i, j, 0.0));
                }
            }
        }
        for &(i, j, _) in &added {
            edges[i][j] = true;
            degrees[i] += 1;
        }
        if n.saturating_mul(manifest.vec_dim) > MAX_VECTOR_COMPONENTS
            || added.len().saturating_mul(manifest.vec_dim) > MAX_DISTANCE_COMPONENTS
        {
            return Err(limit("vector/distance components"));
        }
        if !added.is_empty() {
            cache.ensure_keys(&keys, orig, self)?;
            let vecs_and_norms: Vec<(&Vector, f64)> = keys
                .iter()
                .map(|k| {
                    let v = cache.get_key(k);
                    (v, cache.vec_norm_sq(v))
                })
                .collect();
            for (from, to, distance) in &mut added {
                let (v1, n1) = vecs_and_norms[*from];
                let (v2, n2) = vecs_and_norms[*to];
                *distance = cache.dist_with_both_norms(v1, n1, v2, n2);
            }
            added.sort_by(|a, b| {
                OrderedFloat(b.2)
                    .cmp(&OrderedFloat(a.2))
                    .then_with(|| (a.0, a.1).cmp(&(b.0, b.1)))
            });
        }
        let cap = if layer == 0 {
            manifest.m_max0
        } else {
            manifest.m_max
        };
        prune_redundant_edges(&mut edges, &added, &mut degrees)?;
        if degrees.iter().any(|&degree| degree > cap) {
            let mut witnesses = PruningWitnesses::default();
            for &(from, to, _) in &added {
                if degrees[from] <= cap || !edges[from][to] {
                    continue;
                }
                edges[from][to] = false;
                let plan = WitnessOverlay {
                    keys: &keys,
                    positions: &positions,
                    edges: &edges,
                };
                if self.hnsw_pruning_witness(
                    table,
                    layer,
                    node,
                    &keys[to],
                    vec![keys[from].clone()],
                    &mut witnesses,
                    Some(&plan),
                    None,
                    false,
                )? {
                    degrees[from] -= 1;
                } else {
                    edges[from][to] = true;
                }
            }
            if degrees.iter().any(|&degree| degree > cap) {
                return Err(limit("removal degree cap cannot preserve bypass paths"));
            }
        }
        for (from, to, distance) in added {
            if !edges[from][to] {
                continue;
            }
            self.repair_put_edge(
                table,
                layer,
                &keys[from],
                &keys[to],
                &[
                    DataValue::from(distance),
                    DataValue::Null,
                    DataValue::from(false),
                ],
            )?;
            // Retain existing reverse direction (including an ignored marker).
            if self
                .repair_edge_value(table, layer, &keys[to], &keys[from])?
                .is_none()
            {
                self.repair_put_edge(
                    table,
                    layer,
                    &keys[to],
                    &keys[from],
                    &[
                        DataValue::from(distance),
                        DataValue::Null,
                        DataValue::from(true),
                    ],
                )?;
            }
        }
        for (i, key) in keys.iter().enumerate() {
            if degrees[i] == initial_degrees[i] {
                continue;
            }
            let mut value = self
                .repair_edge_value(table, layer, key, key)?
                .ok_or_else(|| dangling("corrupt HNSW index: missing neighbour self row"))?;
            // Removal subsequently subtracts the live incoming connection to x.
            value[0] = DataValue::from((degrees[i] + usize::from(incoming[i])) as f64);
            self.repair_put_edge(table, layer, key, key, &value)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reachability_scratch_resets_after_success_failure_and_exhaustion() {
        let mut edges = vec![vec![false; 3]; 3];
        edges[0][1] = true;
        edges[0][2] = true;
        let mut scratch = ReachabilityScratch::default();
        let mut work = 3;
        assert!(scratch.reachable(&edges, 0, 2, &mut work).unwrap());
        assert_eq!(work, 0);
        // Reusing buffers must not replenish the caller's shared budget.
        assert!(scratch.reachable(&edges, 0, 1, &mut work).is_err());
        edges[0][1] = false;
        assert!(!scratch.reachable(&edges, 0, 1, &mut 100).unwrap());
        edges[0][1] = true;
        assert!(scratch.reachable(&edges, 0, 1, &mut 100).unwrap());
    }

    fn script(db: &crate::DbInstance, text: &str) -> crate::NamedRows {
        db.run_script(text, Default::default(), crate::ScriptMutability::Mutable)
            .unwrap()
    }

    #[test]
    fn upper_layer_repair_limit_falls_back_without_failing_the_write() {
        let db = crate::DbInstance::new("mem", "", "").unwrap();
        script(&db, ":create p {id:Int=>v:<F32;2>}");
        script(
            &db,
            "::hnsw create p:g {fields:[v],dim:2,m:8,dtype:F32,distance:L2,ef_construction:50,layout:1}",
        );
        for id in 0..5 {
            script(
                &db,
                &format!("?[id,v]<-[[{id},[{id},{id}]]] :put p{{id=>v}}"),
            );
        }
        let crate::DbInstance::Mem(inner) = &db else {
            unreachable!()
        };
        let mut tx = inner.transact_write().unwrap();
        let orig = tx.get_relation("p", false).unwrap();
        let (table, mut manifest) = orig.hnsw_indices.get("g").unwrap().clone();
        let rows: Vec<_> = table.scan_all(&tx).collect::<Result<_>>().unwrap();
        for row in rows {
            if row[0].get_int().unwrap() <= 0 {
                let key = table
                    .encode_key_for_store(&row[..table.metadata.keys.len()], Default::default())
                    .unwrap();
                tx.idx_del(&table, &key).unwrap();
            }
        }
        let node = |id| (vec![DataValue::from(id)], 1, -1);
        for (layer, edges) in [
            (
                0,
                vec![
                    (0, 1),
                    (1, 0),
                    (1, 2),
                    (2, 1),
                    (2, 3),
                    (3, 2),
                    (3, 4),
                    (4, 3),
                ],
            ),
            (-1, vec![(0, 1), (0, 3), (1, 2), (1, 4)]),
        ] {
            for id in 0..5 {
                let row = orig.get(&tx, &[DataValue::from(id)]).unwrap().unwrap();
                let DataValue::Vec(v) = &row[1] else {
                    unreachable!()
                };
                tx.repair_put_edge(&table,layer,&node(id),&node(id),&[
                    DataValue::from(edges.iter().filter(|(from,_)| *from==id).count() as f64),
                    DataValue::Bytes(v.get_hash().as_ref().to_vec()),DataValue::from(false)]).unwrap();
            }
            for &(from, to) in &edges {
                tx.repair_put_edge(
                    &table,
                    layer,
                    &node(from),
                    &node(to),
                    &[
                        DataValue::from(2. * ((from - to) * (from - to)) as f64),
                        DataValue::Null,
                        DataValue::from(false),
                    ],
                )
                .unwrap();
                if !edges.contains(&(to, from)) {
                    tx.repair_put_edge(
                        &table,
                        layer,
                        &node(to),
                        &node(from),
                        &[
                            DataValue::from(2. * ((from - to) * (from - to)) as f64),
                            DataValue::Null,
                            DataValue::from(true),
                        ],
                    )
                    .unwrap();
                }
            }
        }
        manifest.m_max = 2;
        tx.insert_hnsw_index_meta(orig, table, manifest, "g")
            .unwrap();
        tx.commit_tx().unwrap();
        drop(tx);
        let query = "?[l,a,f,s,b,g,t,d,h,i] := *p:g[l,a,f,s,b,g,t,d,h,i] :order l,a,f,s,b,g,t";
        let before = script(&db, query).rows;
        db.run_default("::warnings clear").unwrap();
        // 0.19.1: the upper layer's degree cap cannot be met, so that layer falls
        // back to unrepaired removal. The write succeeds instead of failing.
        script(&db, "?[id]<-[[1]] :rm p{id}");
        let warnings = db.run_default("::warnings").unwrap().rows;
        assert!(
            warnings
                .iter()
                .any(|row| row[1].get_str() == Some("hnsw.repair_fallback")),
            "{warnings:?}"
        );
        assert_ne!(script(&db, query).rows, before);
        let ids: Vec<_> = script(&db, "?[id] := *p{id} :order id")
            .rows
            .into_iter()
            .map(|row| row[0].get_int().unwrap())
            .collect();
        assert_eq!(ids, vec![0, 2, 3, 4]);
        // The lower layer was still repaired, so every survivor stays reachable.
        for id in [0, 2, 3, 4] {
            let found = script(
                &db,
                &format!("?[id] := ~p:g{{id | query: vec([{id},{id}]), k: 1, ef: 16}}"),
            )
            .rows;
            assert_eq!(found, vec![vec![DataValue::from(id)]], "survivor {id}");
        }
    }

    #[test]
    fn reconciliation_uses_vectors_from_deleted_snapshot_neighbours() {
        let db = crate::DbInstance::new("mem", "", "").unwrap();
        script(&db, ":create p {id:Int=>v:<F32;2>}");
        script(
            &db,
            "::hnsw create p:g {fields:[v],dim:2,m:8,dtype:F32,distance:L2,ef_construction:50}",
        );
        for id in 0..4 {
            script(
                &db,
                &format!("?[id,v]<-[[{id},[{id},{id}]]] :put p{{id=>v}}"),
            );
        }
        let crate::DbInstance::Mem(inner) = &db else {
            unreachable!()
        };
        let mut tx = inner.transact_write().unwrap();
        let orig = tx.get_relation("p", false).unwrap();
        let (table, manifest) = orig.hnsw_indices.get("g").unwrap();
        let snapshot: Vec<_> = orig.scan_all(&tx).collect::<Result<_>>().unwrap();
        // Simulate the live base advancing while a detached graph is built.
        for id in [1, 2] {
            let key = orig
                .encode_key_for_store(&[DataValue::from(id)], Default::default())
                .unwrap();
            tx.store_tx.del(&key).unwrap();
        }
        tx.reconcile_hnsw_index(manifest, &orig, table, None, &snapshot)
            .unwrap();
        tx.commit_tx().unwrap();
        drop(tx);
        assert_eq!(
            script(
                &db,
                "?[id] := ~p:g{id | query:vec([0,0]),k:30,ef:50} :order id"
            )
            .into_json()["rows"],
            serde_json::json!([[0], [3]])
        );
    }

    #[test]
    fn insertion_prunes_after_installing_all_selected_links() {
        let db = crate::DbInstance::new("mem", "", "").unwrap();
        script(&db, ":create p {id:Int=>v:<F32;2>}");
        script(&db, "?[id,v]<-[[0,[0,0]],[1,[1,0]],[2,[-1,0]],[3,[0,1]],[4,[0,-1]],[5,[0.1,0.1]]] :put p{id=>v}");
        script(
            &db,
            "::hnsw create p:g {fields:[v],dim:2,m:8,dtype:F32,distance:L2,ef_construction:50,layout:1}",
        );
        let crate::DbInstance::Mem(inner) = &db else {
            unreachable!()
        };
        let mut tx = inner.transact_write().unwrap();
        let orig = tx.get_relation("p", false).unwrap();
        let (table, mut manifest) = orig.hnsw_indices.get("g").unwrap().clone();
        for row in table.scan_all(&tx).collect::<Result<Vec<_>>>().unwrap() {
            let key = table
                .encode_key_for_store(&row[..table.metadata.keys.len()], Default::default())
                .unwrap();
            tx.idx_del(&table, &key).unwrap();
        }
        let node = |id| (vec![DataValue::from(id)], 1, -1);
        // A full star has no redundant edges until the new vertex's links to
        // multiple leaves exist. The centre is the first selected neighbour.
        for id in 0..5 {
            let row = orig.get(&tx, &[DataValue::from(id)]).unwrap().unwrap();
            let DataValue::Vec(v) = &row[1] else {
                unreachable!()
            };
            tx.repair_put_edge(
                &table,
                0,
                &node(id),
                &node(id),
                &[
                    DataValue::from(if id == 0 { 4. } else { 1. }),
                    DataValue::Bytes(v.get_hash().as_ref().to_vec()),
                    DataValue::from(false),
                ],
            )
            .unwrap();
            if id != 0 {
                for (from, to) in [(0, id), (id, 0)] {
                    tx.repair_put_edge(
                        &table,
                        0,
                        &node(from),
                        &node(to),
                        &[DataValue::from(1.), DataValue::Null, DataValue::from(false)],
                    )
                    .unwrap();
                }
            }
        }
        manifest.m_max0 = 4;
        manifest.keep_pruned_connections = true;
        let row = orig.get(&tx, &[DataValue::from(5)]).unwrap().unwrap();
        let DataValue::Vec(v) = &row[1] else {
            unreachable!()
        };
        let mut cache = VectorCache::new(manifest.distance);
        tx.hnsw_put_vector(
            &row, v, 1, -1, &manifest, &orig, &table, &mut cache, None, false, None,
        )
        .unwrap();
        for id in 0..6 {
            let actual = tx
                .hnsw_get_neighbours(&node(id), 0, &table, false)
                .unwrap()
                .count();
            let stored = tx
                .repair_edge_value(&table, 0, &node(id), &node(id))
                .unwrap()
                .unwrap();
            assert!(actual <= 4);
            assert_eq!(stored[0].get_float().unwrap() as usize, actual);
            let mut visited = std::collections::BTreeSet::new();
            let mut pending = vec![node(id)];
            while let Some(current) = pending.pop() {
                if visited.insert(current.clone()) {
                    pending.extend(
                        tx.hnsw_get_neighbours(&current, 0, &table, false)
                            .unwrap()
                            .map(|(key, _)| key),
                    );
                }
            }
            assert_eq!(visited.len(), 6, "reachability from {id}");
        }
    }

    #[test]
    fn removal_uses_external_witness_without_losing_survivor_paths() {
        let db = crate::DbInstance::new("mem", "", "").unwrap();
        script(&db, ":create p {id:Int=>v:<F32;2>}");
        script(
            &db,
            "?[id,v]<-[[0,[0,0]],[1,[-1,0]],[2,[10,0]],[3,[0,1]],[4,[5,0]]] :put p{id=>v}",
        );
        script(
            &db,
            "::hnsw create p:g {fields:[v],dim:2,m:8,dtype:F32,distance:L2,ef_construction:50,layout:1}",
        );
        let crate::DbInstance::Mem(inner) = &db else {
            unreachable!()
        };
        let mut tx = inner.transact_write().unwrap();
        let orig = tx.get_relation("p", false).unwrap();
        let (table, mut manifest) = orig.hnsw_indices.get("g").unwrap().clone();
        for row in table.scan_all(&tx).collect::<Result<Vec<_>>>().unwrap() {
            let key = table
                .encode_key_for_store(&row[..table.metadata.keys.len()], Default::default())
                .unwrap();
            tx.idx_del(&table, &key).unwrap();
        }
        let node = |id| (vec![DataValue::from(id)], 1, -1);
        let links = [(1, 0), (0, 2), (0, 3), (1, 4), (4, 2)];
        for id in 0..5 {
            let row = orig.get(&tx, &[DataValue::from(id)]).unwrap().unwrap();
            let DataValue::Vec(v) = &row[1] else {
                unreachable!()
            };
            tx.repair_put_edge(
                &table,
                0,
                &node(id),
                &node(id),
                &[
                    DataValue::from(links.iter().filter(|(from, _)| *from == id).count() as f64),
                    DataValue::Bytes(v.get_hash().as_ref().to_vec()),
                    DataValue::from(false),
                ],
            )
            .unwrap();
        }
        for (from, to) in links {
            tx.repair_put_edge(
                &table,
                0,
                &node(from),
                &node(to),
                &[DataValue::from(1.), DataValue::Null, DataValue::from(false)],
            )
            .unwrap();
            tx.repair_put_edge(
                &table,
                0,
                &node(to),
                &node(from),
                &[DataValue::from(1.), DataValue::Null, DataValue::from(true)],
            )
            .unwrap();
        }
        // Reuse stored-adjacency cache while changing the plan. Neither a
        // previously planned bypass nor a stored incident edge may reappear.
        let keys: Vec<_> = (1..5).map(node).collect();
        let positions = keys
            .iter()
            .cloned()
            .enumerate()
            .map(|(i, key)| (key, i))
            .collect();
        let mut edges = vec![vec![false; 4]; 4];
        edges[0][3] = true; // stored 1 -> 4
        edges[3][1] = true; // stored 4 -> 2
        edges[0][2] = true; // planned 1 -> 3
                            // One source selects forward expansion; two select backward expansion.
        for sources in [vec![node(1)], vec![node(1), node(4)]] {
            edges[0][2] = true;
            edges[3][1] = true;
            let mut witnesses = PruningWitnesses::default();
            for (destination, expected) in [(3, true), (3, false), (2, true), (2, false)] {
                let plan = WitnessOverlay {
                    keys: &keys,
                    positions: &positions,
                    edges: &edges,
                };
                assert_eq!(
                    tx.hnsw_pruning_witness(
                        &table,
                        0,
                        &node(0),
                        &node(destination),
                        sources.clone(),
                        &mut witnesses,
                        Some(&plan),
                        None,
                        false,
                    )
                    .unwrap(),
                    expected,
                );
                if destination == 3 {
                    edges[0][2] = false;
                } else {
                    edges[3][1] = false;
                }
            }
        }
        manifest.m_max0 = 2;
        let mut cache = VectorCache::new(manifest.distance);
        tx.hnsw_remove_vec(
            &[DataValue::from(0)],
            1,
            -1,
            &manifest,
            &orig,
            &table,
            &mut cache,
            None,
            false,
            None,
        )
        .unwrap();
        assert!(tx
            .repair_edge_value(&table, 0, &node(1), &node(2))
            .unwrap()
            .is_none());
        assert_eq!(
            tx.repair_edge_value(&table, 0, &node(1), &node(3))
                .unwrap()
                .unwrap()[2],
            DataValue::from(false)
        );
        assert_eq!(
            tx.repair_edge_value(&table, 0, &node(3), &node(1))
                .unwrap()
                .unwrap()[2],
            DataValue::from(true)
        );
        for id in 1..5 {
            let neighbours: Vec<_> = tx
                .hnsw_get_neighbours(&node(id), 0, &table, false)
                .unwrap()
                .collect();
            assert!(neighbours.len() <= 2);
            let stored = tx
                .repair_edge_value(&table, 0, &node(id), &node(id))
                .unwrap()
                .unwrap();
            assert_eq!(stored[0].get_float().unwrap() as usize, neighbours.len());
            assert!(neighbours.iter().all(|(key, _)| key != &node(0)));
        }
        let seen = tx
            .hnsw_get_neighbours(&node(1), 0, &table, false)
            .unwrap()
            .map(|(key, _)| key)
            .collect::<FxHashSet<_>>();
        assert!(seen.contains(&node(3)) && seen.contains(&node(4)));
        assert!(tx
            .hnsw_get_neighbours(&node(4), 0, &table, false)
            .unwrap()
            .any(|(key, _)| key == node(2)));
    }

    #[test]
    fn bidirectional_witness_keeps_vertex_row_and_step_limits() {
        let db = crate::DbInstance::new("mem", "", "").unwrap();
        script(&db, ":create p {id:Int=>v:<F32;2>}");
        script(
            &db,
            "::hnsw create p:g {fields:[v],dim:2,m:16,dtype:F32,distance:L2,ef_construction:50}",
        );
        let crate::DbInstance::Mem(inner) = &db else {
            unreachable!()
        };
        let mut tx = inner.transact_write().unwrap();
        let orig = tx.get_relation("p", false).unwrap();
        let (table, _) = orig.hnsw_indices.get("g").unwrap();
        let node = |id: usize| (vec![DataValue::from(id as i64)], 1, -1);
        let last = MAX_WITNESS_VERTICES + 2;
        for from in 1..last {
            for (a, b, ignored) in [(from, from + 1, false), (from + 1, from, true)] {
                tx.repair_put_edge(
                    table,
                    0,
                    &node(a),
                    &node(b),
                    &[
                        DataValue::from(1.),
                        DataValue::Null,
                        DataValue::from(ignored),
                    ],
                )
                .unwrap();
            }
        }
        for (mut budget, reason) in [
            (PruningWitnesses::default(), "witness vertices"),
            // One physical prefix row fits, but its reverse point read does not.
            (
                PruningWitnesses {
                    rows_left: 1,
                    ..Default::default()
                },
                "witness adjacency rows",
            ),
            (
                PruningWitnesses {
                    steps_left: 0,
                    ..Default::default()
                },
                "witness reachability work",
            ),
        ] {
            let error = tx
                .hnsw_pruning_witness(
                    table,
                    0,
                    &node(0),
                    &node(last),
                    vec![node(1)],
                    &mut budget,
                    None,
                    None,
                    false,
                )
                .unwrap_err();
            assert!(error.to_string().contains(reason), "{error:?}");
            assert!(budget.adjacency.len() <= MAX_WITNESS_VERTICES);
        }
    }

    #[test]
    fn insertion_pruning_preserves_new_links_until_old_proofs_are_exhausted() {
        let db = crate::DbInstance::new("mem", "", "").unwrap();
        script(&db, ":create p {id:Int=>v:<F32;2>}");
        script(
            &db,
            "::hnsw create p:g {fields:[v],dim:2,m:2,dtype:F32,distance:L2,ef_construction:50}",
        );
        let crate::DbInstance::Mem(inner) = &db else {
            unreachable!()
        };
        let mut tx = inner.transact_write().unwrap();
        let orig = tx.get_relation("p", false).unwrap();
        let (table, _) = orig.hnsw_indices.get("g").unwrap();
        // N=0, A=1, B=2, C=3, D=4, E=5. Existing graph is strongly
        // connected and capped at two. N selects A and B reciprocally.
        let node = |id| (vec![DataValue::from(id)], 1, -1);
        let links = [
            (1, 2),
            (1, 5),
            (2, 3),
            (2, 4),
            (3, 1),
            (4, 2),
            (5, 1),
            (0, 1),
            (0, 2),
            (1, 0),
            (2, 0),
        ];
        for &(a, b) in &links {
            for (from, to) in [(a, b), (b, a)] {
                tx.repair_put_edge(
                    table,
                    0,
                    &node(from),
                    &node(to),
                    &[DataValue::from(1.), DataValue::Null, DataValue::from(true)],
                )
                .unwrap();
            }
        }
        for &(a, b) in &links {
            tx.repair_put_edge(
                table,
                0,
                &node(a),
                &node(b),
                &[DataValue::from(1.), DataValue::Null, DataValue::from(false)],
            )
            .unwrap();
        }
        let a = [0, 2, 5]
            .into_iter()
            .map(|id| (node(id), OrderedFloat(1.)))
            .collect();
        let b = [0, 3, 4]
            .into_iter()
            .map(|id| (node(id), OrderedFloat(1.)))
            .collect();
        let greedy = tx
            .hnsw_preserve_pruned_paths(&node(1), 0, table, &a, &PriorityQueue::new(), 2, None, false)
            .unwrap();
        assert!(greedy.get_priority(&node(0)).is_none());
        // A->N was validly removed via A->B->N. That decision leaves B
        // with three indispensable branches, although a joint solution exists.
        tx.repair_put_edge(
            table,
            0,
            &node(1),
            &node(0),
            &[DataValue::from(1.), DataValue::Null, DataValue::from(true)],
        )
        .unwrap();
        let error = tx
            .hnsw_preserve_pruned_paths(&node(2), 0, table, &b, &PriorityQueue::new(), 2, None, false)
            .unwrap_err();
        assert!(format!("{error}").contains("insertion degree cap cannot preserve bypass paths"));
        // Undo A's choice. Keeping its new link instead allows A->B to
        // disappear through A->N->B, then B->N through B->C->A->N.
        tx.repair_put_edge(
            table,
            0,
            &node(1),
            &node(0),
            &[DataValue::from(1.), DataValue::Null, DataValue::from(false)],
        )
        .unwrap();
        let alternative = tx
            .hnsw_preserve_pruned_paths(
                &node(1),
                0,
                table,
                &a,
                &PriorityQueue::new(),
                2,
                Some(&node(0)),
                false,
            )
            .unwrap();
        assert!(alternative.get_priority(&node(2)).is_none());
        tx.repair_put_edge(
            table,
            0,
            &node(1),
            &node(2),
            &[DataValue::from(1.), DataValue::Null, DataValue::from(true)],
        )
        .unwrap();
        let last = tx
            .hnsw_preserve_pruned_paths(
                &node(2),
                0,
                table,
                &b,
                &PriorityQueue::new(),
                2,
                Some(&node(0)),
                false,
            )
            .unwrap();
        assert_eq!(last.len(), 2);
        assert!(last.get_priority(&node(0)).is_none());
        tx.repair_put_edge(
            table,
            0,
            &node(2),
            &node(0),
            &[DataValue::from(1.), DataValue::Null, DataValue::from(true)],
        )
        .unwrap();
        let mut edges = vec![vec![false; 6]; 6];
        for (i, row) in edges.iter_mut().enumerate() {
            for (dest, live) in tx.repair_neighbours(table, 0, &node(i as i64)).unwrap() {
                if live {
                    row[dest.0[0].get_int().unwrap() as usize] = true;
                }
            }
            assert!(row.iter().filter(|&&live| live).count() <= 2);
        }
        let mut work = MAX_REACH_STEPS;
        for i in 0..6 {
            for j in 0..6 {
                assert!(reachable(&edges, i, j, &mut work).unwrap());
            }
        }
    }

    #[test]
    fn insertion_tries_external_old_edge_proofs_before_new_edge_local_proof() {
        let db = crate::DbInstance::new("mem", "", "").unwrap();
        script(&db, ":create p {id:Int=>v:<F32;2>}");
        script(
            &db,
            "::hnsw create p:g {fields:[v],dim:2,m:2,dtype:F32,distance:L2,ef_construction:50}",
        );
        let crate::DbInstance::Mem(inner) = &db else {
            unreachable!()
        };
        let mut tx = inner.transact_write().unwrap();
        let orig = tx.get_relation("p", false).unwrap();
        let (table, _) = orig.hnsw_indices.get("g").unwrap();
        let node = |id| (vec![DataValue::from(id)], 1, -1);
        let links = [
            (1, 0),
            (1, 2),
            (1, 3),
            (2, 0),
            (0, 1),
            (0, 4),
            (4, 2),
            (3, 1),
        ];
        for &(a, b) in &links {
            for (from, to) in [(a, b), (b, a)] {
                tx.repair_put_edge(
                    table,
                    0,
                    &node(from),
                    &node(to),
                    &[DataValue::from(1.), DataValue::Null, DataValue::from(true)],
                )
                .unwrap();
            }
        }
        for &(a, b) in &links {
            tx.repair_put_edge(
                table,
                0,
                &node(a),
                &node(b),
                &[DataValue::from(1.), DataValue::Null, DataValue::from(false)],
            )
            .unwrap();
        }
        let before = table.scan_all(&tx).collect::<Result<Vec<_>>>().unwrap();
        let candidates = [0, 2, 3]
            .into_iter()
            .map(|id| (node(id), OrderedFloat(1.)))
            .collect();
        // 1->0 has a local alternate 1->2->0. Keep it until the external
        // alternate 1->0->4->2 for old edge 1->2 has been considered.
        let kept = tx
            .hnsw_preserve_pruned_paths(
                &node(1),
                0,
                table,
                &candidates,
                &PriorityQueue::new(),
                2,
                Some(&node(0)),
                false,
            )
            .unwrap();
        assert_eq!(kept.len(), 2);
        assert!(kept.get_priority(&node(0)).is_some());
        assert!(kept.get_priority(&node(3)).is_some());
        assert_eq!(
            before,
            table.scan_all(&tx).collect::<Result<Vec<_>>>().unwrap()
        );
    }

    #[test]
    fn pruning_witness_does_not_explore_a_wide_component_before_a_short_proof() {
        let db = crate::DbInstance::new("mem", "", "").unwrap();
        script(&db, ":create p {id:Int=>v:<F32;2>}");
        script(
            &db,
            "::hnsw create p:g {fields:[v],dim:2,m:16,dtype:F32,distance:L2,ef_construction:50}",
        );
        let crate::DbInstance::Mem(inner) = &db else {
            unreachable!()
        };
        let mut tx = inner.transact_write().unwrap();
        let orig = tx.get_relation("p", false).unwrap();
        let (table, _) = orig.hnsw_indices.get("g").unwrap();
        let node = |id| (vec![DataValue::from(id)], 1, -1);
        let mut links = vec![(0, 1), (0, 3), (0, 9999), (1, 4), (4, 3)];
        // Every stored vertex except the deliberately over-cap pruning target
        // stays within 32 outgoing edges. The unrelated component is wide
        // enough to exhaust a forward-only 1024-vertex search.
        for branch in 100..131 {
            links.push((1, branch));
            for leaf in 0..32 {
                links.push((branch, 1000 + (branch - 100) * 32 + leaf));
            }
        }
        for &(from, to) in &links {
            for (a, b, ignored) in [(from, to, false), (to, from, true)] {
                tx.repair_put_edge(
                    table,
                    0,
                    &node(a),
                    &node(b),
                    &[
                        DataValue::from(1.),
                        DataValue::Null,
                        DataValue::from(ignored),
                    ],
                )
                .unwrap();
            }
        }
        let before = table.scan_all(&tx).collect::<Result<Vec<_>>>().unwrap();
        let mut witnesses = PruningWitnesses::default();
        assert!(tx
            .hnsw_pruning_witness(
                table,
                0,
                &node(0),
                &node(3),
                vec![node(1)],
                &mut witnesses,
                None,
                None,
                false,
            )
            .unwrap());
        // 9999 is reachable only through excluded target 0. Retain that edge,
        // then prove the redundant 0 -> 3 through 0 -> 1 -> 4 -> 3.
        let candidates = [(1, 1.), (3, 90.), (9999, 100.)]
            .into_iter()
            .map(|(id, d)| (node(id), OrderedFloat(d)))
            .collect();
        let kept = tx
            .hnsw_preserve_pruned_paths(
                &node(0),
                0,
                table,
                &candidates,
                &PriorityQueue::new(),
                2,
                None,
                false,
            )
            .unwrap();
        assert_eq!(kept.len(), 2);
        assert!(kept.get_priority(&node(1)).is_some());
        assert!(kept.get_priority(&node(9999)).is_some());
        assert_eq!(
            before,
            table.scan_all(&tx).collect::<Result<Vec<_>>>().unwrap()
        );
    }

    #[test]
    fn incremental_pruning_finds_external_witness_without_changing_edges() {
        let db = crate::DbInstance::new("mem", "", "").unwrap();
        script(&db, ":create p {id:Int=>v:<F32;2>}");
        script(
            &db,
            "?[id,v]<-[[0,[0,0]],[1,[-1,0]],[2,[10,0]],[3,[0,1]],[4,[5,0]]] :put p{id=>v}",
        );
        script(
            &db,
            "::hnsw create p:g {fields:[v],dim:2,m:8,dtype:F32,distance:L2,ef_construction:50,layout:1}",
        );
        let crate::DbInstance::Mem(inner) = &db else {
            unreachable!()
        };
        let mut tx = inner.transact_write().unwrap();
        let orig = tx.get_relation("p", false).unwrap();
        let (table, _) = orig.hnsw_indices.get("g").unwrap();
        for row in table.scan_all(&tx).collect::<Result<Vec<_>>>().unwrap() {
            let key = table
                .encode_key_for_store(&row[..table.metadata.keys.len()], Default::default())
                .unwrap();
            tx.idx_del(table, &key).unwrap();
        }
        let node = |id| (vec![DataValue::from(id)], 1, -1);
        // No path between 1,2,3 is visible in their induced subgraph. But
        // 0->1->4->2 makes 0->2 redundant in the actual graph.
        for (from, to) in [
            (0, 1),
            (1, 0),
            (0, 2),
            (2, 0),
            (0, 3),
            (3, 0),
            (1, 4),
            (4, 2),
        ] {
            tx.repair_put_edge(
                table,
                0,
                &node(from),
                &node(to),
                &[DataValue::from(1.), DataValue::Null, DataValue::from(false)],
            )
            .unwrap();
        }
        let candidates = (1..4).map(|id| (node(id), OrderedFloat(1.))).collect();
        // The production index stores bookkeeping rows for both directions,
        // even when only one direction is traversable.
        for (from, to) in [(4, 1), (2, 4)] {
            tx.repair_put_edge(
                table,
                0,
                &node(from),
                &node(to),
                &[DataValue::from(1.), DataValue::Null, DataValue::from(true)],
            )
            .unwrap();
        }
        let preferred = [1, 3]
            .into_iter()
            .map(|id| (node(id), Reverse(OrderedFloat(1.))))
            .collect();
        let before = table.scan_all(&tx).collect::<Result<Vec<_>>>().unwrap();
        let kept = tx
            .hnsw_preserve_pruned_paths(&node(0), 0, table, &candidates, &preferred, 2, None, false)
            .unwrap();
        assert_eq!(kept.len(), 2);
        assert!(kept.get_priority(&node(1)).is_some());
        assert!(kept.get_priority(&node(3)).is_some());
        assert_eq!(
            before,
            table.scan_all(&tx).collect::<Result<Vec<_>>>().unwrap()
        );
        let mut budget = PruningWitnesses {
            rows_left: 0,
            ..Default::default()
        };
        let error = tx
            .hnsw_pruning_witness(
                table,
                0,
                &node(0),
                &node(2),
                vec![node(1)],
                &mut budget,
                None,
                None,
                false,
            )
            .unwrap_err();
        assert!(error.to_string().contains("witness adjacency rows"));
        // An ignored edge is bookkeeping, never a valid witness.
        tx.repair_put_edge(
            table,
            0,
            &node(4),
            &node(2),
            &[DataValue::from(1.), DataValue::Null, DataValue::from(true)],
        )
        .unwrap();
        let error = tx
            .hnsw_preserve_pruned_paths(&node(0), 0, table, &candidates, &preferred, 2, None, false)
            .unwrap_err();
        assert!(error.to_string().contains("degree cap"));
    }

    #[test]
    fn incremental_pruning_refuses_to_strand_a_leaf() {
        let db = crate::DbInstance::new("mem", "", "").unwrap();
        script(&db, ":create p {id:Int=>v:<F32;2>}");
        script(
            &db,
            "::hnsw create p:g {fields:[v],dim:2,m:8,dtype:F32,distance:L2,ef_construction:50,layout:1}",
        );
        script(
            &db,
            "?[id,v]<-[[0,[0,0]],[1,[-1,0]],[2,[10,0]],[3,[0,1]]] :put p{id=>v}",
        );
        let crate::DbInstance::Mem(inner) = &db else {
            unreachable!()
        };
        let mut tx = inner.transact_write().unwrap();
        let orig = tx.get_relation("p", false).unwrap();
        let (table, _) = orig.hnsw_indices.get("g").unwrap();
        let rows: Vec<_> = table.scan_all(&tx).collect::<Result<_>>().unwrap();
        for row in rows {
            let key = table
                .encode_key_for_store(&row[..table.metadata.keys.len()], Default::default())
                .unwrap();
            tx.idx_del(table, &key).unwrap();
        }
        let node = |id| (vec![DataValue::from(id)], 1, -1);
        let mut candidates = PriorityQueue::new();
        for id in 1..4 {
            tx.repair_put_edge(
                table,
                0,
                &node(0),
                &node(id),
                &[DataValue::from(1.), DataValue::Null, DataValue::from(false)],
            )
            .unwrap();
            tx.repair_put_edge(
                table,
                0,
                &node(id),
                &node(0),
                &[DataValue::from(1.), DataValue::Null, DataValue::from(false)],
            )
            .unwrap();
            candidates.push(node(id), OrderedFloat(1.));
        }
        let preferred = [
            (node(1), Reverse(OrderedFloat(1.))),
            (node(3), Reverse(OrderedFloat(1.))),
        ]
        .into_iter()
        .collect();
        let error = tx
            .hnsw_preserve_pruned_paths(&node(0), 0, table, &candidates, &preferred, 2, None, false)
            .unwrap_err();
        assert!(error.to_string().contains("degree cap"));
        // A surviving path through 1 now permits removal of the direct 0->2.
        tx.repair_put_edge(
            table,
            0,
            &node(1),
            &node(2),
            &[
                DataValue::from(121.),
                DataValue::Null,
                DataValue::from(false),
            ],
        )
        .unwrap();
        let kept = tx
            .hnsw_preserve_pruned_paths(&node(0), 0, table, &candidates, &preferred, 2, None, false)
            .unwrap();
        assert!(kept.get_priority(&node(1)).is_some() && kept.get_priority(&node(3)).is_some());
    }

    #[test]
    fn pruning_preserves_a_bypass_via_another_neighbour() {
        let mut edges = vec![
            vec![false, true, true],
            vec![false, false, true],
            vec![false, false, false],
        ];
        let mut degree = vec![2, 1, 0];
        prune_bypasses(&mut edges, &[(0, 2, 4.0), (0, 1, 1.0)], &mut degree, 1).unwrap();
        let mut work = MAX_REACH_STEPS;
        assert!(reachable(&edges, 0, 2, &mut work).unwrap());
        assert_eq!(degree, vec![1, 1, 0]);
    }

    #[test]
    fn necessary_bridges_are_never_pruned_to_meet_a_cap() {
        let mut edges = vec![
            vec![false, true, true],
            vec![false, false, false],
            vec![false, false, false],
        ];
        assert!(
            prune_bypasses(&mut edges, &[(0, 2, 4.0), (0, 1, 1.0)], &mut [2, 0, 0], 1).is_err()
        );
        assert!(edges[0][1] && edges[0][2]);
    }

    #[test]
    fn pruning_drops_redundant_bypasses_even_below_cap() {
        let mut edges = vec![
            vec![false, true, true],
            vec![false, false, true],
            vec![false, false, false],
        ];
        let mut degree = vec![2, 1, 0];
        // Degree 2 is already well below cap 32, yet (0, 2) is redundant via 0 -> 1 -> 2.
        prune_bypasses(&mut edges, &[(0, 2, 4.0), (0, 1, 1.0)], &mut degree, 32).unwrap();
        let mut work = MAX_REACH_STEPS;
        assert!(reachable(&edges, 0, 2, &mut work).unwrap());
        assert!(!edges[0][2], "redundant long bypass must be pruned even below cap");
        assert!(edges[0][1] && edges[1][2]);
        assert_eq!(degree, vec![1, 1, 0]);
    }

    #[test]
    fn reachability_budget_is_enforced() {
        assert!(reachable(&[vec![false, true], vec![false, false]], 0, 1, &mut 0).is_err());
    }

    #[test]
    fn insertion_repair_limit_falls_back_with_warning_and_no_orphans() {
        let db = crate::DbInstance::new("mem", "", "").unwrap();
        script(&db, ":create p {id:Int=>v:<F32;2>}");
        script(
            &db,
            "?[id,v]<-[[0,[0,0]],[1,[0.1,0]],[2,[10,0]],[3,[0,10]]] :put p{id=>v}",
        );
        script(
            &db,
            "::hnsw create p:g {fields:[v],dim:2,m:4,dtype:F32,distance:L2,ef_construction:50,layout:1}",
        );
        let crate::DbInstance::Mem(inner) = &db else {
            unreachable!()
        };
        let mut tx = inner.transact_write().unwrap();
        let orig = tx.get_relation("p", false).unwrap();
        let (table, mut manifest) = orig.hnsw_indices.get("g").unwrap().clone();
        let rows: Vec<_> = table.scan_all(&tx).collect::<Result<_>>().unwrap();
        for row in rows {
            if row[0].get_int().unwrap() <= 0 {
                let key = table
                    .encode_key_for_store(&row[..table.metadata.keys.len()], Default::default())
                    .unwrap();
                tx.idx_del(&table, &key).unwrap();
            }
        }
        let node = |id| (vec![DataValue::from(id)], 1, -1);
        // Entry point `0` links `0 -> 1`; hub `1` has cap 2 with indispensable
        // outgoing links `1 -> 2` and `1 -> 3` (`2 -> 1` and `3 -> 1` return to `1`
        // only, never to `0`). Inserting `4` at `[0.05, 0]` connects `4`
        // bidirectionally to `{0, 1}`. `0` accepts `0 -> 4` (degree 2 <= cap),
        // while `1` sees `{1->2, 1->3, 1->4}` with no bypass for any of the three,
        // hits `insertion degree cap cannot preserve bypass paths`, emits
        // `hnsw.repair_fallback`, and declines `1 -> 4` while `0 -> 4` keeps `4`
        // non-orphaned.
        let links = [(0, 1), (1, 2), (1, 3), (2, 1), (3, 1)];
        for id in 0..4 {
            let row = orig.get(&tx, &[DataValue::from(id)]).unwrap().unwrap();
            let DataValue::Vec(v) = &row[1] else {
                unreachable!()
            };
            tx.repair_put_edge(
                &table,
                0,
                &node(id),
                &node(id),
                &[
                    DataValue::from(links.iter().filter(|(f, _)| *f == id).count() as f64),
                    DataValue::Bytes(v.get_hash().as_ref().to_vec()),
                    DataValue::from(false),
                ],
            )
            .unwrap();
        }
        for &(from, to) in &links {
            tx.repair_put_edge(
                &table,
                0,
                &node(from),
                &node(to),
                &[DataValue::from(1.), DataValue::Null, DataValue::from(false)],
            )
            .unwrap();
            if !links.contains(&(to, from)) {
                tx.repair_put_edge(
                    &table,
                    0,
                    &node(to),
                    &node(from),
                    &[DataValue::from(1.), DataValue::Null, DataValue::from(true)],
                )
                .unwrap();
            }
        }
        manifest.m_max = 2;
        manifest.m_max0 = 2;
        manifest.m_neighbours = 2;
        tx.insert_hnsw_index_meta(orig, table.clone(), manifest, "g")
            .unwrap();
        tx.commit_tx().unwrap();
        drop(tx);

        db.run_default("::warnings clear").unwrap();
        script(&db, "?[id,v]<-[[4,[0.05,0]]] :put p{id=>v}");
        let warnings = db.run_default("::warnings").unwrap().rows;
        assert!(
            warnings
                .iter()
                .any(|r| r[1].get_str() == Some("hnsw.repair_fallback")),
            "insertion repair fallback must emit hnsw.repair_fallback warning: {warnings:?}"
        );
        // Verify degree cap and zero orphans on layer 0.
        let rtx = inner.transact().unwrap();
        for id in 0..=4 {
            let deg = rtx
                .hnsw_get_neighbours(&node(id), 0, &table, false)
                .unwrap()
                .count();
            assert!(deg <= 2, "node {id} exceeded cap: {deg}");
            let has_in = rtx
                .has_other_live_in(&table, 0, &node(id), &[], false)
                .unwrap();
            assert!(has_in, "node {id} was orphaned on layer 0");
        }
    }
}
