/*
 * Copyright 2026, Shan Rizvi (mnestic fork).
 * Portions Copyright 2023, The Cozo Project Authors.
 *
 * This Source Code Form is subject to the terms of the Mozilla Public License, v. 2.0.
 * If a copy of the MPL was not distributed with this file,
 * You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! Flat in-RAM HNSW bulk builder (mnestic fork).
//!
//! `::hnsw create` used to construct the graph through the temp-store BTreeMap,
//! paying tuple encode/decode, `CompoundKey` hashing and allocator traffic on
//! every neighbour access — measured at >50% of build CPU. This module builds
//! the graph in flat, integer-indexed memory instead (vector slab + per-node
//! adjacency, the hnswlib/pgvector/Lucene layout) with optional parallel
//! insertion guarded by per-node locks, then serialises the finished graph into
//! the index-relation tuple format in one pass. The on-disk format, the search
//! path, and incremental maintenance (`hnsw_put`/`hnsw_remove`) are unchanged.
//!
//! Insertion mirrors `hnsw.rs::hnsw_put_vector` (greedy descent, ef_construction
//! search per level, the select-neighbours heuristic with `extend_candidates` /
//! `keep_pruned_connections`, backlink shrinking), with two deliberate
//! deviations, both safe only because this path never runs concurrently with
//! the steady-state writer:
//! - shrinking an overflowing neighbour never extends candidates (avoids
//!   taking two node locks at once, which could deadlock under parallelism);
//! - a node never links to itself even if a concurrent insertion has already
//!   back-linked it into a neighbour list it then searches.
//!
//! Shrinking avoids orphaning vertices: a link the diversity heuristic
//! rejects is removed only while a 2-hop detour through a kept neighbour
//! survives, or another link into its target does
//! (`shrink_preserving_paths`). After insertion, `repair_connectivity` links
//! any vertex that is still unreachable from the entry point, or cannot reach
//! it, wherever a cap-respecting link exists; in the tests a bulk-built (or
//! `::reindex`ed) layer 0 always came out strongly connected.
//! Without the two (through 0.21.0) a few rows per build could become
//! unreturnable by any search, most often at small `m` and under parallel
//! insertion.
//!
//! When shrinking prunes one direction of an edge, the incremental path keeps a
//! tombstoned row. The bulk builder reconstructs those rows from the finished
//! adjacency so removal can always find and delete both directions. Search
//! ignores the tombstones, so the live graph is unchanged.
//!
//! Thread count: `MNESTIC_INDEX_BUILD_THREADS` (0 or unset = all available
//! cores; 1 = serial insertion in scan order, matching the old build).

use std::cmp::{max, Reverse};
use std::sync::atomic::{AtomicU32, AtomicUsize, Ordering};
use std::sync::{Mutex, RwLock};

use miette::{bail, Result};
use ordered_float::OrderedFloat;
use priority_queue::PriorityQueue;
use rustc_hash::{FxHashMap, FxHashSet};

use crate::data::relation::VecElementType;
use crate::data::value::Vector;
use crate::parse::sys::HnswDistance;
use crate::runtime::hnsw::{
    cosine_distance, distance_is_closer, distance_is_farther, kernels, HnswIndexManifest,
};

/// One indexed vector: its owning row's key part plus the field/sub-field that
/// held it, and the SHA-256 the self-row stores for change detection.
pub(crate) struct NodeMeta {
    pub(crate) key: Vec<crate::DataValue>,
    pub(crate) field_idx: usize,
    pub(crate) sub_idx: i32,
    pub(crate) hash: Vec<u8>,
}

enum VecSlab {
    F32(Vec<f32>),
    F64(Vec<f64>),
}

impl VecSlab {
    /// The shared HNSW kernels (`hnsw/kernels.rs`), so a bulk-built graph and
    /// incremental maintenance compute identical distances.
    fn dot(&self, i: usize, j: usize, dim: usize) -> f64 {
        match self {
            VecSlab::F32(s) => {
                kernels::dot_f32(&s[i * dim..(i + 1) * dim], &s[j * dim..(j + 1) * dim]) as f64
            }
            VecSlab::F64(s) => {
                kernels::dot_f64(&s[i * dim..(i + 1) * dim], &s[j * dim..(j + 1) * dim])
            }
        }
    }
    fn l2(&self, i: usize, j: usize, dim: usize) -> f64 {
        match self {
            VecSlab::F32(s) => {
                kernels::l2_sq_f32(&s[i * dim..(i + 1) * dim], &s[j * dim..(j + 1) * dim]) as f64
            }
            VecSlab::F64(s) => {
                kernels::l2_sq_f64(&s[i * dim..(i + 1) * dim], &s[j * dim..(j + 1) * dim])
            }
        }
    }
    fn self_dot(&self, i: usize, dim: usize) -> f64 {
        self.dot(i, i, dim)
    }
}

/// How many vertices of a component that cannot reach the entry point
/// `repair_connectivity` tries as the tail of a new link before giving up.
/// A bound on pathological cases only: the first vertex nearly always has room.
const MAX_BACKWARD_SOURCES: usize = 256;

/// Atomically decrement `a` if it is at least `min` (and above zero);
/// returns whether it did.
fn decrement_if_at_least(a: &AtomicU32, min: u32) -> bool {
    let mut v = a.load(Ordering::Relaxed);
    loop {
        if v < min.max(1) {
            return false;
        }
        match a.compare_exchange_weak(v, v - 1, Ordering::Relaxed, Ordering::Relaxed) {
            Ok(_) => return true,
            Err(current) => v = current,
        }
    }
}

/// In-links per vertex on one layer (CSR): the sources of links into `x`
/// are `sources[offsets[x]..offsets[x + 1]]`.
struct ReverseAdjacency {
    offsets: Vec<usize>,
    sources: Vec<u32>,
}

impl ReverseAdjacency {
    fn sources(&self, x: u32) -> &[u32] {
        let x = x as usize;
        &self.sources[self.offsets[x]..self.offsets[x + 1]]
    }
}

/// Per-worker scratch reused across insertions.
#[derive(Default)]
struct SearchBuffers {
    /// max-queue of the current nearest set, carried across levels of one insert
    found: PriorityQueue<u32, OrderedFloat<f64>>,
    visited: FxHashSet<u32>,
    /// min-queue (via `Reverse`) of nodes still to expand
    candidates: PriorityQueue<u32, Reverse<OrderedFloat<f64>>>,
    neigh: Vec<u32>,
    sel_candidates: PriorityQueue<u32, Reverse<OrderedFloat<f64>>>,
    sel_discarded: PriorityQueue<u32, Reverse<OrderedFloat<f64>>>,
    shrink: ShrinkScratch,
}

/// Scratch for `shrink_preserving_paths`, indexed by position in the list
/// being shrunk.
#[derive(Default)]
struct ShrinkScratch {
    pos: FxHashMap<u32, usize>,
    /// adj[j] = positions `i` with an edge list[j] -> list[i] on this layer
    adj: Vec<Vec<u32>>,
    /// witnesses[i] = kept positions `j` with an edge list[j] -> list[i]
    witnesses: Vec<u32>,
    preferred: Vec<bool>,
    kept: Vec<bool>,
    order: Vec<usize>,
}

pub(crate) struct FlatHnswGraph {
    pub(crate) metas: Vec<NodeMeta>,
    /// towers[i][d] = outgoing neighbours of node i at level `-(d as i64)`
    pub(crate) towers: Vec<Vec<Vec<(u32, f64)>>>,
    /// Tombstoned rows that restore the paired-row invariant after neighbour pruning.
    pub(crate) dead: Vec<Vec<Vec<(u32, f64)>>>,
    /// (node, topmost level) — the entry point a search will discover
    pub(crate) entry: Option<(u32, i64)>,
    /// Edges `repair_connectivity` added to reconnect the graph (diagnostic).
    pub(crate) repaired_edges: usize,
    /// Links `repair_connectivity` tried to add (diagnostic; bounds its work).
    pub(crate) repair_attempts: usize,
    /// Time `repair_connectivity` took (diagnostic).
    pub(crate) repair_elapsed: std::time::Duration,
}

pub(crate) struct FlatHnswBuilder {
    dim: usize,
    distance: HnswDistance,
    /// Links a new node selects per layer (`HnswIndexManifest::insert_degree`).
    m_neighbours: usize,
    m_max: usize,
    m_max0: usize,
    ef_construction: usize,
    extend_candidates: bool,
    keep_pruned_connections: bool,
    slab: VecSlab,
    norms_sq: Vec<f64>,
    levels: Vec<i64>,
    towers: Vec<Mutex<Vec<Vec<(u32, f64)>>>>,
    /// in_degree[i][d]: live links into node i at depth d, maintained during
    /// insertion (never above the true count) so a shrink can tell whether
    /// a link is its target's last way in. Not maintained by the repair pass.
    in_degree: Vec<Box<[AtomicU32]>>,
    entry: RwLock<Option<(u32, i64)>>,
    metas: Vec<NodeMeta>,
}

#[inline]
fn depth_of(level: i64) -> usize {
    (-level) as usize
}

impl FlatHnswBuilder {
    pub(crate) fn new(manifest: &HnswIndexManifest) -> Self {
        Self {
            dim: manifest.vec_dim,
            distance: manifest.distance,
            m_neighbours: manifest.m_neighbours,
            m_max: manifest.m_max,
            m_max0: manifest.m_max0,
            ef_construction: manifest.ef_construction,
            extend_candidates: manifest.extend_candidates,
            keep_pruned_connections: manifest.keep_pruned_connections,
            slab: match manifest.dtype {
                VecElementType::F32 => VecSlab::F32(vec![]),
                VecElementType::F64 => VecSlab::F64(vec![]),
            },
            norms_sq: vec![],
            levels: vec![],
            towers: vec![],
            in_degree: vec![],
            entry: RwLock::new(None),
            metas: vec![],
        }
    }

    /// Add one vector; nodes are inserted in the order added.
    pub(crate) fn add_node(&mut self, meta: NodeMeta, vec: &Vector) -> Result<()> {
        if vec.len() != self.dim {
            bail!(
                "vector dimension mismatch during HNSW build: expected {}, got {}",
                self.dim,
                vec.len()
            );
        }
        match (&mut self.slab, vec) {
            (VecSlab::F32(s), Vector::F32(v)) => s.extend(v.iter()),
            (VecSlab::F64(s), Vector::F64(v)) => s.extend(v.iter()),
            _ => bail!("vector element type does not match the index dtype"),
        }
        self.metas.push(meta);
        Ok(())
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.metas.is_empty()
    }

    #[inline]
    fn dist(&self, i: u32, j: u32) -> f64 {
        let (i, j) = (i as usize, j as usize);
        match self.distance {
            HnswDistance::L2 => self.slab.l2(i, j, self.dim),
            HnswDistance::Cosine => cosine_distance(
                self.norms_sq[i],
                self.norms_sq[j],
                self.slab.dot(i, j, self.dim),
            ),
            HnswDistance::InnerProduct => 1.0 - self.slab.dot(i, j, self.dim),
        }
    }

    /// Build the graph. `manifest.get_random_level()` semantics are preserved
    /// by drawing each node's level up front from the same distribution.
    pub(crate) fn build(mut self, manifest: &HnswIndexManifest, threads: usize) -> FlatHnswGraph {
        let n = self.metas.len();
        if matches!(self.distance, HnswDistance::Cosine) {
            self.norms_sq = (0..n).map(|i| self.slab.self_dot(i, self.dim)).collect();
        }
        self.levels = (0..n).map(|_| manifest.get_random_level()).collect();
        self.towers = self
            .levels
            .iter()
            .map(|l| Mutex::new(vec![vec![]; depth_of(*l) + 1]))
            .collect();
        self.in_degree = self
            .levels
            .iter()
            .map(|l| (0..=depth_of(*l)).map(|_| AtomicU32::new(0)).collect())
            .collect();

        // First node seeds the graph and the entry point, as in the serial path.
        *self.entry.write().unwrap() = Some((0, self.levels[0]));

        if n > 1 {
            let threads = threads.max(1).min(n - 1);
            let counter = AtomicUsize::new(1);
            if threads == 1 {
                let mut bufs = SearchBuffers::default();
                for i in 1..n {
                    self.insert(i as u32, &mut bufs);
                }
            } else {
                std::thread::scope(|s| {
                    for _ in 0..threads {
                        s.spawn(|| {
                            let mut bufs = SearchBuffers::default();
                            loop {
                                let i = counter.fetch_add(1, Ordering::Relaxed);
                                if i >= n {
                                    break;
                                }
                                self.insert(i as u32, &mut bufs);
                            }
                        });
                    }
                });
            }
        }
        let repair_start = std::time::Instant::now();
        let (repaired_edges, repair_attempts) = self.repair_connectivity();
        let repair_elapsed = repair_start.elapsed();

        let entry = *self.entry.read().unwrap();
        let towers: Vec<Vec<Vec<(u32, f64)>>> = self
            .towers
            .into_iter()
            .map(|m| m.into_inner().unwrap())
            .collect();

        let mut dead: Vec<Vec<Vec<(u32, f64)>>> =
            towers.iter().map(|t| vec![Vec::new(); t.len()]).collect();
        for (i, tower) in towers.iter().enumerate() {
            for (depth, list) in tower.iter().enumerate() {
                for &(j, dist) in list {
                    let linked_back = towers[j as usize]
                        .get(depth)
                        .map(|back| back.iter().any(|&(other, _)| other == i as u32))
                        .unwrap_or(true);
                    if !linked_back {
                        dead[j as usize][depth].push((i as u32, dist));
                    }
                }
            }
        }
        FlatHnswGraph {
            metas: self.metas,
            towers,
            dead,
            entry,
            repaired_edges,
            repair_attempts,
            repair_elapsed,
        }
    }

    /// Mirrors `hnsw_put_vector` for the fresh-build case.
    fn insert(&self, q: u32, bufs: &mut SearchBuffers) {
        let target_level = self.levels[q as usize];
        let (ep_id, ep_top) = self.entry.read().unwrap().expect("entry point must exist");

        bufs.found.clear();
        bufs.found.push(ep_id, OrderedFloat(self.dist(q, ep_id)));

        // Greedy descent through levels above the node's own top level.
        for level in ep_top..target_level {
            self.search_level(q, 1, level, bufs);
        }
        // Link levels, from the node's top (or the graph's top, whichever is
        // lower in the hierarchy) down to the base layer.
        for level in max(target_level, ep_top)..=0 {
            let m_max = if level == 0 { self.m_max0 } else { self.m_max };
            self.search_level(q, self.ef_construction, level, bufs);
            let neighbours = self.select_heuristic(
                q,
                self.m_neighbours.min(m_max),
                level,
                self.extend_candidates,
                &bufs.found,
                &mut bufs.sel_candidates,
                &mut bufs.sel_discarded,
                &mut bufs.neigh,
            );
            {
                let mut tower = self.towers[q as usize].lock().unwrap();
                let list = &mut tower[depth_of(level)];
                if list.is_empty() {
                    *list = neighbours.clone();
                    for &(nb, _) in &neighbours {
                        self.in_degree[nb as usize][depth_of(level)]
                            .fetch_add(1, Ordering::Relaxed);
                    }
                } else {
                    // A concurrent insertion has already back-linked into us;
                    // replacing the list would sever that edge (and, on
                    // chain-shaped data, break graph connectivity). Merge.
                    for &(nb, dist) in &neighbours {
                        if !list.iter().any(|&(e, _)| e == nb) {
                            list.push((nb, dist));
                            self.in_degree[nb as usize][depth_of(level)]
                                .fetch_add(1, Ordering::Relaxed);
                        }
                    }
                    if list.len() > m_max {
                        *list = self.shrink_preserving_paths(
                            list,
                            m_max,
                            depth_of(level),
                            &mut bufs.shrink,
                        );
                    }
                }
            }
            for &(nb, dist) in &neighbours {
                let mut tower = self.towers[nb as usize].lock().unwrap();
                let list = &mut tower[depth_of(level)];
                // The neighbour may already hold this edge (it selected us
                // concurrently); a duplicate would skew its stored degree.
                if !list.iter().any(|&(e, _)| e == q) {
                    list.push((q, dist));
                    self.in_degree[q as usize][depth_of(level)].fetch_add(1, Ordering::Relaxed);
                }
                if list.len() > m_max {
                    // Re-select the neighbour's links under its own lock:
                    // candidates are its current list, distances come from the
                    // slab, and (unlike the steady-state path) we never extend.
                    // Other lists are only `try_lock`ed, so no lock is waited
                    // on while this one is held.
                    let shrunk = self.shrink_preserving_paths(
                        list,
                        m_max,
                        depth_of(level),
                        &mut bufs.shrink,
                    );
                    *list = shrunk;
                }
            }
        }

        if target_level < ep_top {
            let mut entry = self.entry.write().unwrap();
            match *entry {
                Some((_, top)) if target_level < top => *entry = Some((q, target_level)),
                _ => {}
            }
        }
    }

    /// Mirrors `hnsw_search_level`: expands `bufs.found` (a max-queue capped at
    /// `ef`) with the closest reachable nodes at `level`.
    fn search_level(&self, q: u32, ef: usize, level: i64, bufs: &mut SearchBuffers) {
        let d = depth_of(level);
        bufs.visited.clear();
        bufs.candidates.clear();
        bufs.visited.insert(q);
        for (item, prio) in bufs.found.iter() {
            bufs.visited.insert(*item);
            bufs.candidates.push(*item, Reverse(*prio));
        }
        while let Some((cand, Reverse(OrderedFloat(cand_dist)))) = bufs.candidates.pop() {
            let (_, OrderedFloat(furthest)) = bufs.found.peek().expect("found is never empty");
            if distance_is_farther(cand_dist, *furthest) {
                break;
            }
            bufs.neigh.clear();
            {
                let tower = self.towers[cand as usize].lock().unwrap();
                if let Some(list) = tower.get(d) {
                    bufs.neigh.extend(list.iter().map(|&(nb, _)| nb));
                }
            }
            for k in 0..bufs.neigh.len() {
                let nb = bufs.neigh[k];
                if !bufs.visited.insert(nb) {
                    continue;
                }
                let nb_dist = self.dist(q, nb);
                let (_, OrderedFloat(furthest)) = bufs.found.peek().expect("found is never empty");
                if bufs.found.len() < ef || distance_is_closer(nb_dist, *furthest) {
                    bufs.candidates.push(nb, Reverse(OrderedFloat(nb_dist)));
                    bufs.found.push(nb, OrderedFloat(nb_dist));
                    if bufs.found.len() > ef {
                        bufs.found.pop();
                    }
                }
            }
        }
    }

    /// Mirrors `hnsw_select_neighbours_heuristic`: greedily keep the nearest
    /// candidate unless it is closer to an already-kept node than to the query
    /// (diversity pruning), optionally back-filling from the pruned set.
    /// `q` is the node being inserted, excluded from candidacy; `extend`
    /// carries the manifest's `extend_candidates` (always false for shrinks,
    /// see `insert`).
    #[allow(clippy::too_many_arguments)]
    fn select_heuristic(
        &self,
        q: u32,
        m: usize,
        level: i64,
        extend: bool,
        found: &PriorityQueue<u32, OrderedFloat<f64>>,
        candidates: &mut PriorityQueue<u32, Reverse<OrderedFloat<f64>>>,
        discarded: &mut PriorityQueue<u32, Reverse<OrderedFloat<f64>>>,
        neigh: &mut Vec<u32>,
    ) -> Vec<(u32, f64)> {
        candidates.clear();
        for (item, dist) in found.iter() {
            candidates.push(*item, Reverse(*dist));
        }
        if extend {
            let d = depth_of(level);
            for (item, _) in found.iter() {
                neigh.clear();
                {
                    let tower = self.towers[*item as usize].lock().unwrap();
                    if let Some(list) = tower.get(d) {
                        neigh.extend(list.iter().map(|&(nb, _)| nb));
                    }
                }
                for &nb in neigh.iter() {
                    if nb == q {
                        continue;
                    }
                    candidates.push(nb, Reverse(OrderedFloat(self.dist(q, nb))));
                }
            }
        }
        self.prune_candidates(candidates, discarded, m)
    }

    /// Shrink helper: re-select a node's neighbour list from its current list.
    /// Equivalent to the steady-state shrink with extension disabled; distances
    /// to the node are already stored on the list entries.
    fn select_from_list(&self, list: &[(u32, f64)], m: usize) -> Vec<(u32, f64)> {
        let mut candidates: PriorityQueue<u32, Reverse<OrderedFloat<f64>>> =
            PriorityQueue::with_capacity(list.len());
        for &(nb, dist) in list {
            candidates.push(nb, Reverse(OrderedFloat(dist)));
        }
        let mut discarded: PriorityQueue<u32, Reverse<OrderedFloat<f64>>> = PriorityQueue::new();
        self.prune_candidates(&mut candidates, &mut discarded, m)
    }

    /// Shrink an overflowing neighbour list (held under its owner's lock) to
    /// at most `cap` entries without cutting any vertex off.
    ///
    /// The diversity heuristic alone drops every link it does not prefer, and a
    /// dropped link can be the only way into its target: that left vertices
    /// unreachable from the entry point after a bulk build (and so after
    /// `::reindex`). A link `owner -> x` is now removed only if
    /// - a kept neighbour `y` still has `y -> x` (the incremental path's 2-hop
    ///   rule, `hnsw_preserve_pruned_paths_v2`), so every path through the
    ///   removed link survives as `owner -> y -> x`; or
    /// - another link into `x` survives (`in_degree`, taken atomically), so
    ///   `x` is never orphaned: the incremental path's orphan guard.
    ///
    /// The second rule is weaker than reachability but keeps the graph as
    /// sparse as the heuristic makes it: with the 2-hop rule alone, the
    /// unprovable rejected links stayed and graph construction took ~50%
    /// longer at `m = 16`. Removal order is the incremental one: links the
    /// heuristic rejects first, then (only if still over `cap`) preferred
    /// links, farthest first. Every removable rejected link goes, not just
    /// enough to reach `cap`.
    ///
    /// Neighbour lists are read with `try_lock`; a contended list simply
    /// provides no witnesses. If `cap` cannot be met under these rules the
    /// farthest links go anyway (rejected first). `repair_connectivity`
    /// reconnects whatever ends up cut off.
    fn shrink_preserving_paths(
        &self,
        list: &[(u32, f64)],
        cap: usize,
        depth: usize,
        s: &mut ShrinkScratch,
    ) -> Vec<(u32, f64)> {
        let preferred = self.select_from_list(list, cap);
        let n = list.len();
        s.pos.clear();
        for (i, &(nb, _)) in list.iter().enumerate() {
            s.pos.insert(nb, i);
        }
        s.preferred.clear();
        s.preferred.resize(n, false);
        for &(p, _) in &preferred {
            s.preferred[s.pos[&p]] = true;
        }
        if s.adj.len() < n {
            s.adj.resize_with(n, Vec::new);
        }
        s.witnesses.clear();
        s.witnesses.resize(n, 0);
        for (j, &(y, _)) in list.iter().enumerate() {
            s.adj[j].clear();
            if let Ok(tower) = self.towers[y as usize].try_lock() {
                if let Some(out) = tower.get(depth) {
                    for &(z, _) in out {
                        if let Some(&i) = s.pos.get(&z) {
                            s.adj[j].push(i as u32);
                            s.witnesses[i] += 1;
                        }
                    }
                }
            }
        }
        s.kept.clear();
        s.kept.resize(n, true);
        s.order.clear();
        s.order.extend(0..n);
        {
            let preferred = &s.preferred;
            s.order.sort_by(|&a, &b| {
                preferred[a]
                    .cmp(&preferred[b])
                    .then_with(|| OrderedFloat(list[b].1).cmp(&OrderedFloat(list[a].1)))
                    .then_with(|| a.cmp(&b))
            });
        }

        let mut degree = n;
        let in_degree = |i: usize| &self.in_degree[list[i].0 as usize][depth];
        // Remove link `i`. `counted` = its in-degree was already taken by
        // `spare` below.
        let drop = |i: usize, s: &mut ShrinkScratch, degree: &mut usize, counted: bool| {
            s.kept[i] = false;
            *degree -= 1;
            for k in 0..s.adj[i].len() {
                let t = s.adj[i][k] as usize;
                s.witnesses[t] -= 1;
            }
            if !counted {
                decrement_if_at_least(in_degree(i), 1);
            }
        };
        // Whether link `i` can go without orphaning its target: true (and its
        // in-degree taken) only while another link into the target survives.
        // Atomic, so two concurrent shrinks cannot both take the last but one.
        let spare = |i: usize| decrement_if_at_least(in_degree(i), 2);
        // 1. Every rejected link with a surviving 2-hop path or another way in.
        for k in 0..n {
            let i = s.order[k];
            if s.preferred[i] {
                continue;
            }
            if s.witnesses[i] > 0 {
                drop(i, s, &mut degree, false);
            } else if spare(i) {
                drop(i, s, &mut degree, true);
            }
        }
        // 2. Still over the cap: preferred links, by the same rule.
        for k in 0..n {
            if degree <= cap {
                break;
            }
            let i = s.order[k];
            if !s.preferred[i] || !s.kept[i] {
                continue;
            }
            if s.witnesses[i] > 0 {
                drop(i, s, &mut degree, false);
            } else if spare(i) {
                drop(i, s, &mut degree, true);
            }
        }
        // 3. Fallback: the cap wins; `repair_connectivity` restores reachability.
        for k in 0..n {
            if degree <= cap {
                break;
            }
            let i = s.order[k];
            if s.kept[i] {
                drop(i, s, &mut degree, false);
            }
        }
        list.iter()
            .zip(s.kept.iter())
            .filter(|(_, kept)| **kept)
            .map(|(e, _)| *e)
            .collect()
    }

    /// In-links of every vertex on layer `depth`, as one flat array. Repairs
    /// that add links afterwards need not update it: a new link always ends
    /// at a vertex the backward walk has already marked.
    fn reverse_adjacency(&self, depth: usize) -> ReverseAdjacency {
        let n = self.levels.len();
        let mut offsets = vec![0usize; n + 1];
        let lists: Vec<_> = self.towers.iter().map(|t| t.lock().unwrap()).collect();
        for tower in &lists {
            if let Some(list) = tower.get(depth) {
                for &(j, _) in list {
                    offsets[j as usize + 1] += 1;
                }
            }
        }
        for i in 0..n {
            offsets[i + 1] += offsets[i];
        }
        let mut fill = offsets.clone();
        let mut sources = vec![0u32; offsets[n]];
        for (i, tower) in lists.iter().enumerate() {
            if let Some(list) = tower.get(depth) {
                for &(j, _) in list {
                    sources[fill[j as usize]] = i as u32;
                    fill[j as usize] += 1;
                }
            }
        }
        ReverseAdjacency { offsets, sources }
    }

    /// Mark everything reachable from `from` on layer `depth` (following
    /// out-edges, or in-edges when `rev` is given), appending each newly
    /// marked vertex to `fresh` if given.
    fn mark_reachable(
        &self,
        from: u32,
        depth: usize,
        rev: Option<&ReverseAdjacency>,
        seen: &mut [bool],
        stack: &mut Vec<u32>,
        mut fresh: Option<&mut Vec<u32>>,
    ) {
        if seen[from as usize] {
            return;
        }
        seen[from as usize] = true;
        stack.clear();
        stack.push(from);
        while let Some(x) = stack.pop() {
            if let Some(fresh) = fresh.as_deref_mut() {
                fresh.push(x);
            }
            match rev {
                Some(rev) => {
                    for &y in rev.sources(x) {
                        if !seen[y as usize] {
                            seen[y as usize] = true;
                            stack.push(y);
                        }
                    }
                }
                None => {
                    let tower = self.towers[x as usize].lock().unwrap();
                    for &(y, _) in &tower[depth] {
                        if !seen[y as usize] {
                            seen[y as usize] = true;
                            stack.push(y);
                        }
                    }
                }
            }
        }
    }

    /// Up to `limit` vertices reachable from `from` on layer `depth`
    /// (`from` first), in breadth-first order.
    fn reachable_prefix(&self, from: u32, depth: usize, limit: usize) -> Vec<u32> {
        let mut out = vec![from];
        let mut seen: FxHashSet<u32> = FxHashSet::default();
        seen.insert(from);
        let mut k = 0;
        while k < out.len() && out.len() < limit {
            let x = out[k];
            k += 1;
            let tower = self.towers[x as usize].lock().unwrap();
            for &(y, _) in &tower[depth] {
                if out.len() < limit && seen.insert(y) {
                    out.push(y);
                }
            }
        }
        out
    }

    /// Add `from -> to` on layer `depth` without exceeding `cap` and without
    /// cutting any vertex off: append if there is room, else replace the
    /// farthest link of `from` that still has a 2-hop path. Returns whether
    /// the edge was added.
    fn add_edge_preserving(&self, from: u32, to: u32, depth: usize, cap: usize) -> bool {
        let dist = self.dist(from, to);
        let mut tower = self.towers[from as usize].lock().unwrap();
        let list = &mut tower[depth];
        if list.iter().any(|&(e, _)| e == to) {
            return true;
        }
        if list.len() < cap {
            list.push((to, dist));
            return true;
        }
        let ids: Vec<u32> = list.iter().map(|&(e, _)| e).collect();
        let mut best: Option<(usize, f64)> = None;
        for (i, &(x, dx)) in list.iter().enumerate() {
            let proven = ids.iter().any(|&y| {
                y != x
                    && self.towers[y as usize].lock().unwrap()[depth]
                        .iter()
                        .any(|&(z, _)| z == x)
            });
            if proven && best.is_none_or(|(_, d)| distance_is_farther(dx, d)) {
                best = Some((i, dx));
            }
        }
        match best {
            Some((i, _)) => {
                list[i] = (to, dist);
                true
            }
            None => false,
        }
    }

    /// Link partners for `u` on layer `depth`, nearest first: a beam search
    /// from the entry point at `ef_construction`, so every result is
    /// reachable from it on this layer.
    fn link_candidates(&self, u: u32, ep: u32, depth: usize, bufs: &mut SearchBuffers) -> Vec<u32> {
        bufs.found.clear();
        bufs.found.push(ep, OrderedFloat(self.dist(u, ep)));
        self.search_level(u, self.ef_construction.max(1), -(depth as i64), bufs);
        let mut cands: Vec<(u32, f64)> = bufs
            .found
            .iter()
            .map(|(&c, d)| (c, d.0))
            .filter(|&(c, _)| c != u)
            .collect();
        cands.sort_by(|a, b| {
            OrderedFloat(a.1)
                .cmp(&OrderedFloat(b.1))
                .then(a.0.cmp(&b.0))
        });
        cands.into_iter().map(|(c, _)| c).collect()
    }

    /// Make each layer strongly connected through the entry point, where it
    /// can: every vertex reachable from it and able to reach it. On layer 0
    /// that means a search landing anywhere can reach every vertex, so a beam
    /// at least as wide as the index returns every row. Shrinking keeps the
    /// build itself from orphaning vertices; this pass covers the rest:
    /// vertices whose in-links all come from vertices that are themselves cut
    /// off, cap-forced removals, and connectivity the insertion order never
    /// made.
    ///
    /// Every edge added respects the degree cap, and every edge replaced has
    /// a 2-hop detour, so a repair never undoes another. A link fails when
    /// every candidate tail is at its cap with no detour-backed link to
    /// spare. Such a tail is remembered for the rest of the layer, which
    /// keeps the pass near-linear when many links fail. Failures are common
    /// on upper layers at `m = 2` (cap 2) and on upper layers over many
    /// identical vectors, where they cost descent quality only. On layer 0
    /// (cap `2m`) the tests have not seen one, but a saturated structure with
    /// no detours (e.g. a complete bipartite block at the cap) would defeat
    /// it. Returns the edges added and the links attempted.
    fn repair_connectivity(&self) -> (usize, usize) {
        let Some((ep, top)) = *self.entry.read().unwrap() else {
            return (0, 0);
        };
        let n = self.levels.len();
        let mut bufs = SearchBuffers::default();
        let mut stack = vec![];
        let mut fresh = vec![];
        let mut added = 0;
        let attempts = std::cell::Cell::new(0usize);
        for depth in 0..=depth_of(top) {
            let cap = if depth == 0 { self.m_max0 } else { self.m_max };
            let on_layer = |i: usize| depth_of(self.levels[i]) >= depth;
            // Tails known to have no room and no detour-backed link to spare.
            // Whether a tail can take a link does not depend on the link's
            // head, so one failure rules it out for the layer (conservatively:
            // a later repair could give it a detour).
            let mut saturated = vec![false; n];
            let try_tail = |from: u32, to: u32, saturated: &mut [bool]| {
                if saturated[from as usize] {
                    return false;
                }
                attempts.set(attempts.get() + 1);
                let ok = self.add_edge_preserving(from, to, depth, cap);
                if !ok {
                    saturated[from as usize] = true;
                }
                ok
            };

            // Forward: link each unreachable vertex from the nearest reachable
            // vertex that can take a link, else from any that can.
            let mut fwd = vec![false; n];
            self.mark_reachable(ep, depth, None, &mut fwd, &mut stack, Some(&mut fresh));
            // Reachable tails not yet known to be saturated: the fallback,
            // consumed front to back, so each tail fails at most once.
            let mut usable: std::collections::VecDeque<u32> = fresh.drain(..).collect();
            for u in 0..n {
                if !on_layer(u) || fwd[u] {
                    continue;
                }
                let u = u as u32;
                if usable.is_empty() {
                    // Every reachable vertex is saturated: nothing can link u.
                    continue;
                }
                let mut linked = self
                    .link_candidates(u, ep, depth, &mut bufs)
                    .into_iter()
                    .any(|r| fwd[r as usize] && try_tail(r, u, &mut saturated));
                while !linked {
                    let Some(&r) = usable.front() else {
                        break;
                    };
                    if try_tail(r, u, &mut saturated) {
                        linked = true;
                    } else {
                        usable.pop_front();
                    }
                }
                if linked {
                    self.mark_reachable(u, depth, None, &mut fwd, &mut stack, Some(&mut fresh));
                    usable.extend(fresh.drain(..));
                    added += 1;
                }
            }

            // Backward: link each vertex that cannot reach the entry point to
            // the nearest one that can (else to the entry point itself). Its
            // own list may be full of links it cannot spare; then any vertex
            // it reaches (none of which reach the entry point either) can
            // carry the link instead.
            let rev = self.reverse_adjacency(depth);
            let mut bwd = vec![false; n];
            self.mark_reachable(ep, depth, Some(&rev), &mut bwd, &mut stack, None);
            for u in 0..n {
                if !on_layer(u) || bwd[u] {
                    continue;
                }
                let u = u as u32;
                let sources = self.reachable_prefix(u, depth, MAX_BACKWARD_SOURCES);
                if sources.iter().all(|&x| saturated[x as usize]) {
                    continue;
                }
                let target = self
                    .link_candidates(u, ep, depth, &mut bufs)
                    .into_iter()
                    .find(|&r| bwd[r as usize])
                    .unwrap_or(ep);
                if let Some(x) = sources
                    .into_iter()
                    .find(|&x| try_tail(x, target, &mut saturated))
                {
                    self.mark_reachable(x, depth, Some(&rev), &mut bwd, &mut stack, None);
                    added += 1;
                }
            }
        }
        (added, attempts.get())
    }

    /// The shared diversity-pruning core of the two selectors above.
    fn prune_candidates(
        &self,
        candidates: &mut PriorityQueue<u32, Reverse<OrderedFloat<f64>>>,
        discarded: &mut PriorityQueue<u32, Reverse<OrderedFloat<f64>>>,
        m: usize,
    ) -> Vec<(u32, f64)> {
        discarded.clear();
        let mut ret: Vec<(u32, f64)> = Vec::with_capacity(m);
        while ret.len() < m {
            let Some((cand, Reverse(OrderedFloat(cand_dist)))) = candidates.pop() else {
                break;
            };
            let mut should_add = true;
            for &(existing, _) in ret.iter() {
                if distance_is_closer(self.dist(existing, cand), cand_dist) {
                    should_add = false;
                    break;
                }
            }
            if should_add {
                ret.push((cand, cand_dist));
            } else if self.keep_pruned_connections {
                discarded.push(cand, Reverse(OrderedFloat(cand_dist)));
            }
        }
        if self.keep_pruned_connections {
            while ret.len() < m {
                let Some((cand, Reverse(OrderedFloat(cand_dist)))) = discarded.pop() else {
                    break;
                };
                ret.push((cand, cand_dist));
            }
        }
        ret
    }
}

/// Resolve the index-build thread count (shared by the HNSW and FTS bulk
/// builds): `MNESTIC_INDEX_BUILD_THREADS` wins (1 = serial, matching the old
/// builds' insertion order); otherwise all available cores.
pub(crate) fn build_threads() -> usize {
    match std::env::var("MNESTIC_INDEX_BUILD_THREADS")
        .ok()
        .and_then(|s| s.parse::<usize>().ok())
    {
        Some(0) | None => std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(1),
        Some(n) => n,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::data::value::DataValue;
    use rand::rngs::StdRng;
    use rand::{Rng, SeedableRng};

    fn manifest(m: usize, dim: usize, distance: HnswDistance) -> HnswIndexManifest {
        HnswIndexManifest {
            base_relation: "pts".into(),
            index_name: "idx".into(),
            vec_dim: dim,
            dtype: VecElementType::F32,
            vec_fields: vec![1],
            distance,
            ef_construction: 32,
            m_neighbours: m,
            m_max: m,
            m_max0: 2 * m,
            level_multiplier: 1.0 / (m as f64).ln(),
            index_filter: None,
            extend_candidates: false,
            keep_pruned_connections: false,
            layout_version: crate::runtime::hnsw::HNSW_LAYOUT_V2,
        }
    }

    fn build(manifest: &HnswIndexManifest, vecs: &[Vec<f32>], threads: usize) -> FlatHnswGraph {
        let mut b = FlatHnswBuilder::new(manifest);
        for (i, v) in vecs.iter().enumerate() {
            b.add_node(
                NodeMeta {
                    key: vec![DataValue::from(i as i64)],
                    field_idx: 1,
                    sub_idx: -1,
                    hash: vec![0; 32],
                },
                &Vector::F32(ndarray::Array1::from(v.clone())),
            )
            .unwrap();
        }
        b.build(manifest, threads)
    }

    /// Per layer, top first: (vertices, unreachable from the entry point,
    /// vertices that cannot reach the entry point).
    fn connectivity(g: &FlatHnswGraph) -> Vec<(usize, usize, usize)> {
        let Some((ep, top)) = g.entry else {
            return vec![];
        };
        let n = g.towers.len();
        let mut out = vec![];
        for d in (0..=depth_of(top)).rev() {
            let count = g.towers.iter().filter(|t| t.len() > d).count();
            let mut rev: Vec<Vec<u32>> = vec![vec![]; n];
            for (i, tower) in g.towers.iter().enumerate() {
                for &(j, _) in tower.get(d).into_iter().flatten() {
                    rev[j as usize].push(i as u32);
                }
            }
            let bfs = |adj: &dyn Fn(usize) -> Vec<u32>| {
                let mut seen = vec![false; n];
                seen[ep as usize] = true;
                let mut stack = vec![ep as usize];
                let mut c = 1;
                while let Some(x) = stack.pop() {
                    for y in adj(x) {
                        if !seen[y as usize] {
                            seen[y as usize] = true;
                            c += 1;
                            stack.push(y as usize);
                        }
                    }
                }
                c
            };
            let fwd = bfs(&|x| g.towers[x][d].iter().map(|e| e.0).collect());
            let bwd = bfs(&|x| rev[x].clone());
            out.push((count, count - fwd, count - bwd));
        }
        out
    }

    fn random_vecs(rng: &mut StdRng, n: usize, dim: usize) -> Vec<Vec<f32>> {
        (0..n)
            .map(|_| (0..dim).map(|_| rng.gen_range(-1.0f32..1.0)).collect())
            .collect()
    }

    /// Every bulk build leaves layer 0 strongly connected through the entry
    /// point (so any search landing on it can reach every vertex), keeps every
    /// list within its cap, and (for m >= 4) does the same on upper layers.
    /// Through 0.21.0, 63% of m = 2 builds and ~5% of m = 4 builds on 48
    /// vectors left layer-0 vertices unreachable from the entry point.
    /// Vectors are seeded; levels and parallel insertion order are not, but
    /// the property must hold for every draw.
    #[test]
    fn bulk_build_is_strongly_connected_at_small_m() {
        let mut rng = StdRng::seed_from_u64(0x5eed);
        for (m, n, trials) in [(2usize, 48usize, 60usize), (4, 48, 60), (4, 300, 12)] {
            for distance in [HnswDistance::L2, HnswDistance::Cosine] {
                for threads in [1usize, 4] {
                    let man = manifest(m, 8, distance);
                    for trial in 0..trials {
                        let vecs = random_vecs(&mut rng, n, 8);
                        let g = build(&man, &vecs, threads);
                        let ctx = format!("m={m} n={n} {distance:?} threads={threads} #{trial}");
                        for (i, tower) in g.towers.iter().enumerate() {
                            for (d, list) in tower.iter().enumerate() {
                                let cap = if d == 0 { man.m_max0 } else { man.m_max };
                                assert!(list.len() <= cap, "{ctx}: degree over cap");
                                let ids: FxHashSet<u32> = list.iter().map(|e| e.0).collect();
                                assert_eq!(ids.len(), list.len(), "{ctx}: duplicate link");
                                assert!(!ids.contains(&(i as u32)), "{ctx}: self link");
                            }
                        }
                        let layers = connectivity(&g);
                        let (count, unreachable, cannot_reach) = layers[layers.len() - 1];
                        assert_eq!(count, n, "{ctx}");
                        assert_eq!(unreachable, 0, "{ctx}: layer 0 unreachable from ep");
                        assert_eq!(cannot_reach, 0, "{ctx}: layer 0 cannot reach ep");
                        if m >= 4 {
                            assert!(
                                layers.iter().all(|l| l.1 == 0 && l.2 == 0),
                                "{ctx}: upper layer not strongly connected: {layers:?}"
                            );
                        }
                    }
                }
            }
        }
    }

    /// The repair pass stays linear when links fail en masse: every tail it
    /// tries either takes the link or is ruled out for the layer, so attempts
    /// are bounded by twice the vertices summed over layers. Inputs are the
    /// two that made it quadratic (random vectors at m = 2, where upper-layer
    /// links fail; identical vectors at m = 16, where lists saturate). Timing
    /// at scale: `probe_repair_scaling`.
    #[test]
    fn repair_work_is_linear() {
        let mut rng = StdRng::seed_from_u64(3);
        for (m, identical, n, threads) in [
            (2usize, false, 3000usize, 1usize),
            (16, true, 3000, 1),
            (16, true, 3000, 4),
        ] {
            let man = manifest(m, 8, HnswDistance::L2);
            let vecs = if identical {
                vec![vec![0.5f32; 8]; n]
            } else {
                random_vecs(&mut rng, n, 8)
            };
            let g = build(&man, &vecs, threads);
            let slots: usize = g.towers.iter().map(|t| t.len()).sum();
            assert!(
                g.repair_attempts <= 2 * slots,
                "m={m} identical={identical}: {} repair attempts for {slots} vertex-layers",
                g.repair_attempts
            );
            let layers = connectivity(&g);
            let l0 = layers[layers.len() - 1];
            assert_eq!(
                (l0.1, l0.2),
                (0, 0),
                "m={m} identical={identical}: {layers:?}"
            );
        }
    }

    /// Reachability rates of the bulk build, before repair (`repaired_edges`)
    /// and after (`connectivity`). Run with `--ignored --nocapture`.
    #[test]
    #[ignore]
    fn probe_bulk_reachability() {
        for (m, n, dim) in [
            (2usize, 48usize, 8usize),
            (4, 48, 8),
            (4, 300, 8),
            (8, 300, 8),
            (16, 2000, 32),
        ] {
            for threads in [1usize, 8] {
                let man = manifest(m, dim, HnswDistance::L2);
                let mut rng = StdRng::seed_from_u64(7);
                let (mut bad_fwd0, mut bad_fwd_up, mut bad_bwd0, mut miss0) = (0, 0, 0, 0);
                let (mut repaired_builds, mut repaired) = (0, 0);
                let (mut l0_links, mut l0_nodes) = (0usize, 0usize);
                let trials = 200;
                for _ in 0..trials {
                    let vecs = random_vecs(&mut rng, n, dim);
                    let g = build(&man, &vecs, threads);
                    if g.repaired_edges > 0 {
                        repaired_builds += 1;
                        repaired += g.repaired_edges;
                    }
                    l0_links += g.towers.iter().map(|t| t[0].len()).sum::<usize>();
                    l0_nodes += n;
                    let c = connectivity(&g);
                    let l0 = c[c.len() - 1];
                    if l0.1 > 0 {
                        bad_fwd0 += 1;
                        miss0 += l0.1;
                    }
                    if c[..c.len() - 1].iter().any(|l| l.1 > 0) {
                        bad_fwd_up += 1;
                    }
                    if l0.2 > 0 {
                        bad_bwd0 += 1;
                    }
                }
                eprintln!(
                    "m={m} n={n} threads={threads}: layer0 fwd-unreachable {bad_fwd0}/{trials} ({miss0} vertices), upper fwd {bad_fwd_up}/{trials}, layer0 cannot-reach-ep {bad_bwd0}/{trials}; repaired {repaired_builds}/{trials} builds ({repaired} edges); mean layer-0 degree {:.2}",
                    l0_links as f64 / l0_nodes as f64
                );
            }
        }
    }

    /// Repair-pass scaling on the inputs that used to make it quadratic:
    /// random vectors at `m = 2` (upper-layer repairs fail) and identical
    /// vectors at `m = 16` (every list saturates). Prints insertion and
    /// repair time and what stays unreachable; fails if repair time grows
    /// more than 8x for 4x the vectors (linear is 4x, quadratic 16x). Run in
    /// release with `--ignored --nocapture`.
    #[test]
    #[ignore]
    fn probe_repair_scaling() {
        let mut rng = StdRng::seed_from_u64(11);
        let mut failures = vec![];
        for (label, m, identical, threads) in [
            ("random m=2", 2usize, false, 1usize),
            ("identical m=16", 16, true, 1),
            ("identical m=16 8 threads", 16, true, 8),
        ] {
            let man = manifest(m, 8, HnswDistance::L2);
            let mut repair = vec![];
            for n in [10_000usize, 40_000] {
                let vecs = if identical {
                    vec![vec![0.5f32; 8]; n]
                } else {
                    random_vecs(&mut rng, n, 8)
                };
                let start = std::time::Instant::now();
                let g = build(&man, &vecs, threads);
                let total = start.elapsed();
                let layers = connectivity(&g);
                eprintln!(
                    "{label} n={n}: insert {:.2}s repair {:.2}s ({} edges, {} attempts); per \
                     layer (top first) (vertices, unreachable, cannot reach ep): {layers:?}",
                    (total - g.repair_elapsed).as_secs_f64(),
                    g.repair_elapsed.as_secs_f64(),
                    g.repaired_edges,
                    g.repair_attempts,
                );
                repair.push(g.repair_elapsed.as_secs_f64().max(0.01));
            }
            if repair[1] / repair[0] >= 8.0 {
                failures.push(format!("{label}: {:.1}x", repair[1] / repair[0]));
            }
        }
        assert!(
            failures.is_empty(),
            "repair time grew superlinearly for 4x the vectors: {failures:?}"
        );
    }
}
