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
//! Parallel insertion has two hazards a serial build does not, both worst on
//! ordered data (keys, and so insertion order, following position), where
//! concurrent insertions are each other's nearest neighbours. A node joins
//! the graph only once its links are written, so concurrent insertions
//! cannot find each other: each worker announces the node it is inserting,
//! and `add_peer_links` links a node to the announced ones it would have
//! found. And a node writes its links top layer first, so a search can reach
//! it on an upper layer while its lists below are still empty: searches above
//! layer 0 skip nodes still being inserted (`search_level`).
//!
//! When shrinking prunes one direction of an edge, the incremental path keeps a
//! tombstoned row. The bulk builder reconstructs those rows from the finished
//! adjacency so removal can always find and delete both directions. Search
//! ignores the tombstones, so the live graph is unchanged.
//!
//! Thread count: `MNESTIC_INDEX_BUILD_THREADS` (0 or unset = all available
//! cores; 1 = serial insertion in scan order, matching the old build).

use std::cmp::{max, Reverse};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering};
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

/// In-links per vertex on one layer (CSR over the layer's vertices): the
/// sources of links into `x` are `sources[offsets[k]..offsets[k + 1]]`,
/// where `k = local[x]` is `x`'s position among the layer's vertices.
struct ReverseAdjacency<'a> {
    local: &'a [u32],
    offsets: Vec<usize>,
    sources: Vec<u32>,
}

impl ReverseAdjacency<'_> {
    fn sources(&self, x: u32) -> &[u32] {
        let k = self.local[x as usize] as usize;
        &self.sources[self.offsets[k]..self.offsets[k + 1]]
    }
}

/// Per-vertex state of `repair_connectivity`, sized to the whole graph once
/// and reset per layer only where the layer touched it, so a layer costs
/// time in proportion to its own vertices.
struct RepairScratch {
    fwd: Vec<bool>,
    bwd: Vec<bool>,
    /// Tails known to have no room and no detour-backed link to spare.
    saturated: Vec<bool>,
    /// Position of each vertex among its layer's (`ReverseAdjacency`).
    local: Vec<u32>,
    /// Tarjan state (`cut_off_components`); `UNSEEN` when not yet visited.
    index: Vec<u32>,
    low: Vec<u32>,
    on_stack: Vec<bool>,
}

const UNSEEN: u32 = u32::MAX;
/// An idle worker's in-flight slot (`build`).
const NONE: u32 = u32::MAX;

impl RepairScratch {
    fn new(n: usize) -> Self {
        Self {
            fwd: vec![false; n],
            bwd: vec![false; n],
            saturated: vec![false; n],
            local: vec![0; n],
            index: vec![UNSEEN; n],
            low: vec![0; n],
            on_stack: vec![false; n],
        }
    }

    /// Clear what a layer over `members` set (`local` and `low` need no
    /// reset; `on_stack` is clear once `cut_off_components` returns).
    fn reset(&mut self, members: &[u32]) {
        for &v in members {
            let v = v as usize;
            self.fwd[v] = false;
            self.bwd[v] = false;
            self.saturated[v] = false;
            self.index[v] = UNSEEN;
        }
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
    /// peers that qualify as link candidates (`add_peer_links`)
    peer_cands: Vec<(u32, f64)>,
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
    /// linked[i]: node i's insertion has written all of its links. Searches
    /// above layer 0 skip nodes not yet linked (`search_level`).
    linked: Vec<AtomicBool>,
    entry: RwLock<Option<(u32, i64)>>,
    metas: Vec<NodeMeta>,
    /// Test hook: every `every`-th node's thread sleeps, as a descheduled
    /// one would, at the given point of its insertion.
    #[cfg(test)]
    stall: Option<Stall>,
    /// Test hook: build without peer links (`add_peer_links`), as before.
    #[cfg(test)]
    no_peers: bool,
}

#[cfg(test)]
#[derive(Clone, Copy, Debug)]
struct Stall {
    every: u32,
    pause: std::time::Duration,
    at: StallAt,
}

#[cfg(test)]
#[derive(Clone, Copy, Debug, PartialEq)]
enum StallAt {
    /// After taking the node, before announcing it in flight (parallel only).
    Ticket,
    /// Before the search.
    Search,
    /// Between choosing its layer-0 links and writing them.
    Link,
}

impl FlatHnswBuilder {
    #[cfg(test)]
    fn stall_at(&self, q: u32, at: StallAt) {
        if let Some(s) = self.stall {
            if s.at == at && q % s.every == 0 {
                std::thread::sleep(s.pause);
            }
        }
    }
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
            linked: vec![],
            entry: RwLock::new(None),
            metas: vec![],
            #[cfg(test)]
            stall: None,
            #[cfg(test)]
            no_peers: false,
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

    /// Size the per-node state for nodes at `levels` and seed the graph
    /// with node 0.
    fn prepare(&mut self, levels: Vec<i64>) {
        let n = self.metas.len();
        if matches!(self.distance, HnswDistance::Cosine) {
            self.norms_sq = (0..n).map(|i| self.slab.self_dot(i, self.dim)).collect();
        }
        self.levels = levels;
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
        self.linked = (0..n).map(|i| AtomicBool::new(i == 0)).collect();
        // First node seeds the graph and the entry point, as in the serial path.
        *self.entry.write().unwrap() = Some((0, self.levels[0]));
    }

    /// Build the graph. `manifest.get_random_level()` semantics are preserved
    /// by drawing each node's level up front from the same distribution.
    pub(crate) fn build(mut self, manifest: &HnswIndexManifest, threads: usize) -> FlatHnswGraph {
        let n = self.metas.len();
        self.prepare((0..n).map(|_| manifest.get_random_level()).collect());

        if n > 1 {
            let threads = threads.max(1).min(n - 1);
            let counter = AtomicUsize::new(1);
            if threads == 1 {
                let mut bufs = SearchBuffers::default();
                for i in 1..n {
                    self.insert(i as u32, &[], &mut bufs);
                }
            } else {
                // in_flight[t]: the node worker `t` is inserting, or `NONE`.
                let in_flight: Vec<AtomicU32> =
                    (0..threads).map(|_| AtomicU32::new(NONE)).collect();
                let this = &self;
                std::thread::scope(|s| {
                    for t in 0..threads {
                        let (counter, in_flight) = (&counter, &in_flight);
                        s.spawn(move || {
                            let mut bufs = SearchBuffers::default();
                            let mut peers = vec![];
                            loop {
                                let i = counter.fetch_add(1, Ordering::Relaxed);
                                if i >= n {
                                    break;
                                }
                                #[cfg(test)]
                                this.stall_at(i as u32, StallAt::Ticket);
                                // SeqCst store-then-load on both sides: of two
                                // overlapping insertions, at least one sees the
                                // other in flight (the store-buffering pattern
                                // SeqCst forbids). One that has already cleared
                                // its slot has written all of its links.
                                in_flight[t].store(i as u32, Ordering::SeqCst);
                                peers.clear();
                                peers.extend(
                                    in_flight
                                        .iter()
                                        .enumerate()
                                        .filter(|&(u, _)| u != t)
                                        .map(|(_, slot)| slot.load(Ordering::SeqCst))
                                        .filter(|&p| p != NONE),
                                );
                                this.insert(i as u32, &peers, &mut bufs);
                                in_flight[t].store(NONE, Ordering::SeqCst);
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

    /// Mirrors `hnsw_put_vector` for the fresh-build case. `peers`: nodes
    /// other workers were inserting when this one started
    /// (`add_peer_links`).
    fn insert(&self, q: u32, peers: &[u32], bufs: &mut SearchBuffers) {
        #[cfg(test)]
        self.stall_at(q, StallAt::Search);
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
            let m = self.m_neighbours.min(m_max);
            let mut neighbours = self.select_heuristic(
                q,
                m,
                level,
                self.extend_candidates,
                &[],
                &bufs.found,
                &mut bufs.sel_candidates,
                &mut bufs.sel_discarded,
                &mut bufs.neigh,
            );
            #[cfg(test)]
            let peers = if self.no_peers { &[] } else { peers };
            if !peers.is_empty() {
                self.add_peer_links(q, m, level, peers, &mut neighbours, bufs);
            }
            #[cfg(test)]
            if level == 0 {
                self.stall_at(q, StallAt::Link);
            }
            {
                let mut tower = self.towers[q as usize].lock().unwrap();
                let list = &mut tower[depth_of(level)];
                // A concurrent insertion may already have back-linked into
                // us; replacing the list would sever that edge (and, on
                // chain-shaped data, break graph connectivity). Merge.
                for &(nb, dist) in &neighbours {
                    if !list.iter().any(|&(e, _)| e == nb) {
                        list.push((nb, dist));
                        self.in_degree[nb as usize][depth_of(level)]
                            .fetch_add(1, Ordering::Relaxed);
                    }
                }
                // Over the cap only with back-links or peer links (a
                // selection alone never exceeds `m <= m_max`).
                if list.len() > m_max {
                    *list = self.shrink_preserving_paths(
                        list,
                        m_max,
                        depth_of(level),
                        &mut bufs.shrink,
                    );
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

        self.linked[q as usize].store(true, Ordering::Release);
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
    ///
    /// Above layer 0 it skips nodes whose insertion is still running. One
    /// writes its links top layer first, so another search can reach it on
    /// an upper layer while its lists below are still empty; the descent
    /// (a beam of 1) then stopped there. On ordered data, where the latest
    /// insertions sit at the edge of the inserted region, a descending
    /// search that landed on one linked the new node next to that edge,
    /// far from where it belonged, and no other node linked to it.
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
                if d > 0 && !self.linked[nb as usize].load(Ordering::Acquire) {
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

    /// Add links to `peers`, the nodes other workers were inserting when
    /// `q`'s insertion started, on top of `neighbours` (selected from what
    /// the search found).
    ///
    /// The search cannot find a peer: a node joins the graph only when its
    /// links are written, after its own search. On ordered data (keys, and
    /// so insertion order, following position) concurrent insertions are
    /// each other's nearest neighbours, so without this two of them rarely
    /// linked: each linked to older, farther nodes instead. On 100,000
    /// clustered 384-dim vectors keyed cluster by cluster, recall@10 at
    /// ef 128 rose from about 0.83 (serial and parallel alike) to about 0.97.
    ///
    /// A peer on this layer is a candidate when it would have made `found`
    /// (nearer than its farthest, or `found` not full), as it would have had
    /// it been inserted first; `q` links to the peers that the selection
    /// over `found` and those candidates keeps. The selection over `found`
    /// alone is kept whole: a peer may not have linked into the graph yet,
    /// and dropping a visible link in its favour cut ordered data in two
    /// until it did (for good, if its own search then landed on the far
    /// side). Each overlapping pair is covered: the later one to start sees
    /// the earlier in flight (`build`). It costs one distance per peer per
    /// layer, and a second selection only when a peer qualifies, which on
    /// unordered data is rare.
    fn add_peer_links(
        &self,
        q: u32,
        m: usize,
        level: i64,
        peers: &[u32],
        neighbours: &mut Vec<(u32, f64)>,
        bufs: &mut SearchBuffers,
    ) {
        let d = depth_of(level);
        let furthest = bufs.found.peek().map(|(_, f)| f.0);
        let room = bufs.found.len() < self.ef_construction;
        bufs.peer_cands.clear();
        for &p in peers {
            if p == q || depth_of(self.levels[p as usize]) < d || bufs.found.get(&p).is_some() {
                continue;
            }
            let dist = self.dist(q, p);
            if room || furthest.is_none_or(|f| distance_is_closer(dist, f)) {
                bufs.peer_cands.push((p, dist));
            }
        }
        if bufs.peer_cands.is_empty() {
            return;
        }
        let chosen = self.select_heuristic(
            q,
            m,
            level,
            false,
            &bufs.peer_cands,
            &bufs.found,
            &mut bufs.sel_candidates,
            &mut bufs.sel_discarded,
            &mut bufs.neigh,
        );
        for (p, dist) in chosen {
            if bufs.peer_cands.iter().any(|e| e.0 == p) && !neighbours.iter().any(|e| e.0 == p) {
                neighbours.push((p, dist));
            }
        }
    }

    /// Mirrors `hnsw_select_neighbours_heuristic`: greedily keep the nearest
    /// candidate unless it is closer to an already-kept node than to the query
    /// (diversity pruning), optionally back-filling from the pruned set.
    /// `q` is the node being inserted, excluded from candidacy; `extend`
    /// carries the manifest's `extend_candidates` (always false for shrinks,
    /// see `insert`); `extra` adds candidates the search could not find
    /// (`add_peer_links`).
    #[allow(clippy::too_many_arguments)]
    fn select_heuristic(
        &self,
        q: u32,
        m: usize,
        level: i64,
        extend: bool,
        extra: &[(u32, f64)],
        found: &PriorityQueue<u32, OrderedFloat<f64>>,
        candidates: &mut PriorityQueue<u32, Reverse<OrderedFloat<f64>>>,
        discarded: &mut PriorityQueue<u32, Reverse<OrderedFloat<f64>>>,
        neigh: &mut Vec<u32>,
    ) -> Vec<(u32, f64)> {
        candidates.clear();
        for (item, dist) in found.iter() {
            candidates.push(*item, Reverse(*dist));
        }
        for &(p, dist) in extra {
            candidates.push(p, Reverse(OrderedFloat(dist)));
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

    /// In-links of every vertex on layer `depth` (`members`, its vertices),
    /// as one flat array. Repairs that add links afterwards need not update
    /// it: a new link always ends at a vertex the backward walk has already
    /// marked.
    fn reverse_adjacency<'a>(
        &self,
        depth: usize,
        members: &[u32],
        local: &'a mut [u32],
    ) -> ReverseAdjacency<'a> {
        for (k, &v) in members.iter().enumerate() {
            local[v as usize] = k as u32;
        }
        let len = members.len();
        let mut offsets = vec![0usize; len + 1];
        let lists: Vec<_> = members
            .iter()
            .map(|&v| self.towers[v as usize].lock().unwrap())
            .collect();
        for tower in &lists {
            for &(j, _) in &tower[depth] {
                offsets[local[j as usize] as usize + 1] += 1;
            }
        }
        for k in 0..len {
            offsets[k + 1] += offsets[k];
        }
        let mut fill = offsets.clone();
        let mut sources = vec![0u32; offsets[len]];
        for (tower, &v) in lists.iter().zip(members) {
            for &(j, _) in &tower[depth] {
                let t = local[j as usize] as usize;
                sources[fill[t]] = v;
                fill[t] += 1;
            }
        }
        ReverseAdjacency {
            local,
            offsets,
            sources,
        }
    }

    /// Mark everything reachable from `from` on layer `depth` (following
    /// out-edges, or in-edges when `rev` is given), appending each newly
    /// marked vertex to `fresh` if given.
    fn mark_reachable(
        &self,
        from: u32,
        depth: usize,
        rev: Option<&ReverseAdjacency<'_>>,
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

    /// Strongly connected components of the vertices of layer `depth`
    /// (`members`) that cannot reach the entry point (`!s.bwd`), in Tarjan's
    /// order: a component comes after every component it reaches, so sinks
    /// come first. Such a vertex links only to others of its kind (a link to
    /// one that reaches the entry point would make it reach it too). Linear
    /// in the layer's vertices and links.
    fn cut_off_components(
        &self,
        depth: usize,
        members: &[u32],
        s: &mut RepairScratch,
    ) -> Vec<Vec<u32>> {
        let RepairScratch {
            bwd,
            index,
            low,
            on_stack,
            ..
        } = s;
        let mut stack: Vec<u32> = vec![];
        // (vertex, position of the next out-link to follow)
        let mut frames: Vec<(u32, usize)> = vec![];
        let mut next = 0u32;
        let mut comps = vec![];
        let out_link = |v: u32, i: usize| {
            self.towers[v as usize].lock().unwrap()[depth]
                .get(i)
                .map(|e| e.0)
        };
        for &root in members {
            let root = root as usize;
            if bwd[root] || index[root] != UNSEEN {
                continue;
            }
            index[root] = next;
            low[root] = next;
            next += 1;
            stack.push(root as u32);
            on_stack[root] = true;
            frames.push((root as u32, 0));
            while let Some(&(v, i)) = frames.last() {
                let vi = v as usize;
                match out_link(v, i) {
                    Some(w) => {
                        frames.last_mut().unwrap().1 += 1;
                        let wi = w as usize;
                        if bwd[wi] {
                            continue;
                        }
                        if index[wi] == UNSEEN {
                            index[wi] = next;
                            low[wi] = next;
                            next += 1;
                            stack.push(w);
                            on_stack[wi] = true;
                            frames.push((w, 0));
                        } else if on_stack[wi] {
                            low[vi] = low[vi].min(index[wi]);
                        }
                    }
                    None => {
                        frames.pop();
                        if let Some(&(p, _)) = frames.last() {
                            low[p as usize] = low[p as usize].min(low[vi]);
                        }
                        if low[vi] == index[vi] {
                            let mut comp = vec![];
                            loop {
                                let w = stack.pop().expect("v is on the stack");
                                on_stack[w as usize] = false;
                                comp.push(w);
                                if w == v {
                                    break;
                                }
                            }
                            comps.push(comp);
                        }
                    }
                }
            }
        }
        comps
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

    /// Link partners for `u` on layer `depth`, nearest first: a greedy
    /// descent from the entry point (on layer `top`) through the layers above,
    /// then a beam search at `ef_construction` on this one, as an insertion
    /// does. The cost does not grow with the layer the way a beam search
    /// started at the entry point does. Results need not be reachable from
    /// the entry point; callers filter.
    fn link_candidates(
        &self,
        u: u32,
        (ep, top): (u32, i64),
        depth: usize,
        bufs: &mut SearchBuffers,
    ) -> Vec<u32> {
        let level = -(depth as i64);
        bufs.found.clear();
        bufs.found.push(ep, OrderedFloat(self.dist(u, ep)));
        for upper in top..level {
            self.search_level(u, 1, upper, bufs);
        }
        self.search_level(u, self.ef_construction.max(1), level, bufs);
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
    /// spare. Such a tail is remembered for the rest of the layer, so each
    /// vertex fails as a tail at most once per layer and the pass stays
    /// linear when many links fail. Layers are repaired top first, so the
    /// descent that picks link partners runs over repaired layers. Failures
    /// are common on upper layers at `m = 2` (cap 2) and on upper layers over
    /// many identical vectors, where they cost descent quality only. On layer 0
    /// (cap `2m`) the tests have not seen one, but a saturated structure with
    /// no detours (e.g. a complete bipartite block at the cap) would defeat
    /// it. Returns the edges added and the links attempted.
    fn repair_connectivity(&self) -> (usize, usize) {
        let Some((ep, top)) = *self.entry.read().unwrap() else {
            return (0, 0);
        };
        let max_depth = depth_of(top);
        // members[d]: the vertices on layer `d`, in id order.
        let mut members: Vec<Vec<u32>> = vec![vec![]; max_depth + 1];
        for (i, &level) in self.levels.iter().enumerate() {
            for layer in &mut members[..=depth_of(level).min(max_depth)] {
                layer.push(i as u32);
            }
        }
        let mut s = RepairScratch::new(self.levels.len());
        let mut bufs = SearchBuffers::default();
        let mut stack = vec![];
        let mut fresh = vec![];
        let mut added = 0;
        let attempts = std::cell::Cell::new(0usize);
        for depth in (0..=max_depth).rev() {
            let cap = if depth == 0 { self.m_max0 } else { self.m_max };
            let members = &members[depth];
            // `s.saturated`: whether a tail can take a link does not depend
            // on the link's head, so one failure rules it out for the layer
            // (conservatively: a later repair could give it a detour).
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
            self.mark_reachable(ep, depth, None, &mut s.fwd, &mut stack, Some(&mut fresh));
            // Reachable tails not yet known to be saturated: the fallback,
            // consumed front to back, so each tail fails at most once.
            let mut usable: std::collections::VecDeque<u32> = fresh.drain(..).collect();
            for &u in members {
                if s.fwd[u as usize] {
                    continue;
                }
                if usable.is_empty() {
                    // Every reachable vertex is saturated: nothing can link u.
                    continue;
                }
                let mut linked = self
                    .link_candidates(u, (ep, top), depth, &mut bufs)
                    .into_iter()
                    .any(|r| s.fwd[r as usize] && try_tail(r, u, &mut s.saturated));
                while !linked {
                    let Some(&r) = usable.front() else {
                        break;
                    };
                    if try_tail(r, u, &mut s.saturated) {
                        linked = true;
                    } else {
                        usable.pop_front();
                    }
                }
                if linked {
                    self.mark_reachable(u, depth, None, &mut s.fwd, &mut stack, Some(&mut fresh));
                    usable.extend(fresh.drain(..));
                    added += 1;
                }
            }

            // Backward: the vertices that cannot reach the entry point each
            // reach a sink among their strongly connected components. Visit
            // the components sinks first; give each one not yet fixed by a
            // component it reaches a link from one of its own vertices to the
            // vertex nearest that one that reaches the entry point (else to
            // the entry point itself). By the time a component is visited,
            // every component it reaches has had each of its vertices tried
            // as a tail, so its own are the only ones left.
            let mut local = std::mem::take(&mut s.local);
            {
                let rev = self.reverse_adjacency(depth, members, &mut local);
                self.mark_reachable(ep, depth, Some(&rev), &mut s.bwd, &mut stack, None);
                for comp in self.cut_off_components(depth, members, &mut s) {
                    // A link from one vertex of a component lets all of it
                    // reach the entry point, so `bwd` is uniform within one.
                    if s.bwd[comp[0] as usize] {
                        continue;
                    }
                    let Some(&first) = comp.iter().find(|&&x| !s.saturated[x as usize]) else {
                        continue;
                    };
                    let target = self
                        .link_candidates(first, (ep, top), depth, &mut bufs)
                        .into_iter()
                        .find(|&r| s.bwd[r as usize])
                        .unwrap_or(ep);
                    if let Some(x) = comp
                        .into_iter()
                        .find(|&x| try_tail(x, target, &mut s.saturated))
                    {
                        self.mark_reachable(x, depth, Some(&rev), &mut s.bwd, &mut stack, None);
                        added += 1;
                    }
                }
            }
            s.local = local;
            s.reset(members);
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
            deferred_maintenance: false,
            pending_cap: 0,
        }
    }

    fn build(manifest: &HnswIndexManifest, vecs: &[Vec<f32>], threads: usize) -> FlatHnswGraph {
        build_stalling(manifest, vecs, threads, None)
    }

    /// A builder holding `vecs`, not yet built. `MNESTIC_PROBE_NO_PEERS=1`
    /// turns peer links off (the old build).
    fn unbuilt(manifest: &HnswIndexManifest, vecs: Vec<Vec<f32>>) -> FlatHnswBuilder {
        let mut b = FlatHnswBuilder::new(manifest);
        for (i, v) in vecs.into_iter().enumerate() {
            b.add_node(
                NodeMeta {
                    key: vec![DataValue::from(i as i64)],
                    field_idx: 1,
                    sub_idx: -1,
                    hash: vec![0; 32],
                },
                &Vector::F32(ndarray::Array1::from(v)),
            )
            .unwrap();
        }
        b.no_peers = std::env::var("MNESTIC_PROBE_NO_PEERS").is_ok_and(|v| v == "1");
        b
    }

    fn build_stalling(
        manifest: &HnswIndexManifest,
        vecs: &[Vec<f32>],
        threads: usize,
        stall: Option<Stall>,
    ) -> FlatHnswGraph {
        let mut b = unbuilt(manifest, vecs.to_vec());
        b.stall = stall;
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
    /// repair time and what stays unreachable. Fails if, over any 4x step in
    /// the vectors, repair time grows 8x or more and also at least twice as
    /// fast as insertion time (linear is 4x, quadratic 16x). Insertion is the
    /// yardstick because a larger graph also makes every memory access
    /// slower: on a loaded 12-core host insertion itself grew 6-7x from 40,000
    /// to 160,000 vectors. Each time is the best of two builds, floored at
    /// 20 ms, since one build's repair at 10,000-40,000 vectors takes only
    /// milliseconds and a load spike can double it. Run in release with
    /// `--ignored --nocapture`.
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
            let mut insert = vec![];
            for n in [10_000usize, 40_000, 160_000] {
                let (mut best_repair, mut best_insert) = (f64::MAX, f64::MAX);
                for _ in 0..2 {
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
                        "{label} n={n}: insert {:.2}s repair {:.3}s ({} edges, {} attempts); \
                         per layer (top first) (vertices, unreachable, cannot reach ep): \
                         {layers:?}",
                        (total - g.repair_elapsed).as_secs_f64(),
                        g.repair_elapsed.as_secs_f64(),
                        g.repaired_edges,
                        g.repair_attempts,
                    );
                    best_repair = best_repair.min(g.repair_elapsed.as_secs_f64());
                    best_insert = best_insert.min((total - g.repair_elapsed).as_secs_f64());
                }
                repair.push(best_repair.max(0.02));
                insert.push(best_insert.max(0.02));
            }
            for k in 1..repair.len() {
                let grew = repair[k] / repair[k - 1];
                let build_grew = insert[k] / insert[k - 1];
                if grew >= 8.0 && grew >= 2.0 * build_grew {
                    failures.push(format!(
                        "{label} step {k}: repair {grew:.1}x, insertion {build_grew:.1}x"
                    ));
                }
            }
        }
        assert!(
            failures.is_empty(),
            "repair time grew superlinearly for 4x the vectors: {failures:?}"
        );
    }

    /// The nearest `k` to `q`, nearest first, searched over the built graph
    /// the way `hnsw_knn` searches the stored one: greedy descent from the
    /// entry point through the upper layers, then a beam of `ef` on layer 0.
    /// L2 only.
    fn knn(
        g: &FlatHnswGraph,
        vecs: &[Vec<f32>],
        q: &[f32],
        k: usize,
        ef: usize,
    ) -> Vec<(u32, f64)> {
        let l2 = |i: u32| -> f64 {
            vecs[i as usize]
                .iter()
                .zip(q)
                .map(|(a, b)| ((a - b) as f64).powi(2))
                .sum()
        };
        let Some((ep, top)) = g.entry else {
            return vec![];
        };
        let mut found: PriorityQueue<u32, OrderedFloat<f64>> = PriorityQueue::new();
        found.push(ep, OrderedFloat(l2(ep)));
        for d in (0..=depth_of(top)).rev() {
            let ef = if d == 0 { ef.max(k) } else { 1 };
            let mut visited: FxHashSet<u32> = found.iter().map(|(&x, _)| x).collect();
            let mut cands: PriorityQueue<u32, Reverse<OrderedFloat<f64>>> =
                found.iter().map(|(&x, &dx)| (x, Reverse(dx))).collect();
            while let Some((c, Reverse(cd))) = cands.pop() {
                if cd > *found.peek().unwrap().1 {
                    break;
                }
                for &(nb, _) in &g.towers[c as usize][d] {
                    if !visited.insert(nb) {
                        continue;
                    }
                    let nd = OrderedFloat(l2(nb));
                    if found.len() < ef || nd < *found.peek().unwrap().1 {
                        cands.push(nb, Reverse(nd));
                        found.push(nb, nd);
                        if found.len() > ef {
                            found.pop();
                        }
                    }
                }
            }
        }
        let mut out: Vec<(u32, f64)> = found.into_iter().map(|(x, dx)| (x, dx.0)).collect();
        out.sort_by(|a, b| {
            OrderedFloat(a.1)
                .cmp(&OrderedFloat(b.1))
                .then(a.0.cmp(&b.0))
        });
        out.truncate(k);
        out
    }

    /// Vectors whose k = 1 self-search at `ef` returns neither the vector
    /// nor an identical copy.
    fn self_search_misses(g: &FlatHnswGraph, vecs: &[Vec<f32>], ef: usize) -> usize {
        (0..vecs.len())
            .filter(|&i| {
                knn(g, vecs, &vecs[i], 1, ef)
                    .first()
                    .is_none_or(|e| e.1 > 0.0)
            })
            .count()
    }

    /// Points on a line, `x = i`, in insertion (key) order: the ordered case
    /// where concurrently inserted vertices are each other's nearest.
    fn line(n: usize) -> Vec<Vec<f32>> {
        (0..n).map(|i| vec![i as f32, 0.0]).collect()
    }

    /// Gaussian clusters in `dim` dimensions, inserted one cluster after
    /// another (sorted order), each point `copies` times in a row.
    fn sorted_clusters(
        rng: &mut StdRng,
        n: usize,
        dim: usize,
        clusters: usize,
        copies: usize,
    ) -> Vec<Vec<f32>> {
        let centres = random_vecs(rng, clusters, dim);
        let mut out = Vec::with_capacity(n);
        for (c, centre) in centres.iter().enumerate() {
            while out.len() < n * (c + 1) / clusters {
                let p: Vec<f32> = centre
                    .iter()
                    .map(|x| x * 4.0 + rng.gen_range(-0.5f32..0.5))
                    .collect();
                for _ in 0..copies.min(n - out.len()) {
                    out.push(p.clone());
                }
            }
        }
        out
    }

    /// Recall@10 against brute force over `queries` stored vectors, counting
    /// a result as a hit when it is no farther than the true 10th nearest
    /// (so duplicates are interchangeable).
    fn recall_at_10(g: &FlatHnswGraph, vecs: &[Vec<f32>], queries: usize, ef: usize) -> f64 {
        let l2 = |a: &[f32], b: &[f32]| -> f64 {
            a.iter().zip(b).map(|(x, y)| ((x - y) as f64).powi(2)).sum()
        };
        let step = (vecs.len() / queries.max(1)).max(1);
        let (mut hits, mut total) = (0usize, 0usize);
        for qi in (0..vecs.len()).step_by(step).take(queries) {
            let q = &vecs[qi];
            let mut ds: Vec<f64> = vecs.iter().map(|v| l2(q, v)).collect();
            ds.sort_by(|a, b| a.partial_cmp(b).unwrap());
            let kth = ds[9.min(ds.len() - 1)];
            hits += knn(g, vecs, q, 10, ef)
                .iter()
                .filter(|e| e.1 <= kth)
                .count();
            total += 10.min(vecs.len());
        }
        hits as f64 / total as f64
    }

    /// Search quality of parallel builds on ordered data, against the serial
    /// build: self-search misses (k = 1, ef 80) on a 5050-point line, and
    /// recall@10 on sorted clusters with and without duplicates and on
    /// shuffled ones (`MNESTIC_PROBE_N` vectors, default 20,000, of
    /// `MNESTIC_PROBE_DIM` dimensions, default 16). Arms come
    /// from `MNESTIC_PROBE_THREADS` (comma-separated, default `1,0`; 0 = all
    /// cores), builds per arm from `MNESTIC_PROBE_BUILDS` (default 30), and an
    /// optional stall from
    /// `MNESTIC_PROBE_STALL=<every>:<ms>[:ticket|search|link]`. Run in release
    /// with `--ignored --nocapture`, under CPU load for the loaded arms.
    /// `MNESTIC_PROBE_NO_PEERS=1` builds without peer links (the old build).
    #[test]
    #[ignore]
    fn probe_ordered_build_quality() {
        let env = |k: &str| std::env::var(k).ok();
        let builds: usize = env("MNESTIC_PROBE_BUILDS")
            .and_then(|s| s.parse().ok())
            .unwrap_or(30);
        let arms: Vec<usize> = env("MNESTIC_PROBE_THREADS")
            .unwrap_or_else(|| "1,0".into())
            .split(',')
            .map(|s| s.parse().unwrap())
            .collect();
        let stall = env("MNESTIC_PROBE_STALL").map(|s| {
            let parts: Vec<&str> = s.split(':').collect();
            Stall {
                every: parts[0].parse().unwrap(),
                pause: std::time::Duration::from_millis(parts[1].parse().unwrap()),
                at: match parts.get(2).copied().unwrap_or("link") {
                    "ticket" => StallAt::Ticket,
                    "search" => StallAt::Search,
                    _ => StallAt::Link,
                },
            }
        });
        let only = env("MNESTIC_PROBE_DATA");
        let cores = std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(1);
        let n: usize = env("MNESTIC_PROBE_N")
            .and_then(|s| s.parse().ok())
            .unwrap_or(20_000);
        let dim: usize = env("MNESTIC_PROBE_DIM")
            .and_then(|s| s.parse().ok())
            .unwrap_or(16);
        let mut rng = StdRng::seed_from_u64(42);
        let mut shuffled = sorted_clusters(&mut rng, n, dim, 200, 1);
        rand::seq::SliceRandom::shuffle(&mut shuffled[..], &mut rng);
        let sets: Vec<(&str, Vec<Vec<f32>>, usize)> = vec![
            ("line", line(5050), 2),
            (
                "sorted-clusters",
                sorted_clusters(&mut rng, n, dim, 40, 1),
                dim,
            ),
            (
                "sorted-dups",
                sorted_clusters(&mut rng, n, dim, 40, 20),
                dim,
            ),
            ("clusters", shuffled, dim),
        ];
        for (name, vecs, dim) in &sets {
            if only.as_deref().is_some_and(|o| o != *name) {
                continue;
            }
            let mut man = manifest(16, *dim, HnswDistance::L2);
            man.ef_construction = 50;
            for &t in &arms {
                let threads = if t == 0 { cores } else { t };
                let (mut missed, mut bad, mut secs) = (0usize, 0usize, 0f64);
                let mut recalls = [0f64; 3];
                for _ in 0..builds {
                    let start = std::time::Instant::now();
                    let g = build_stalling(&man, vecs, threads, stall);
                    secs += start.elapsed().as_secs_f64();
                    if *name == "line" {
                        let m = self_search_misses(&g, vecs, 80);
                        missed += m;
                        bad += usize::from(m > 0);
                    } else {
                        for (r, ef) in recalls.iter_mut().zip([16, 32, 64]) {
                            *r += recall_at_10(&g, vecs, 300, ef);
                        }
                    }
                }
                let b = builds as f64;
                if *name == "line" {
                    eprintln!(
                        "[{name}] threads={threads} stall={stall:?}: {bad}/{builds} builds missed, \
                         {missed} misses; build {:.3}s",
                        secs / b
                    );
                } else {
                    eprintln!(
                        "[{name}] threads={threads} stall={stall:?}: recall@10 ef16 {:.4} ef32 {:.4} \
                         ef64 {:.4}; build {:.3}s",
                        recalls[0] / b,
                        recalls[1] / b,
                        recalls[2] / b,
                        secs / b
                    );
                }
            }
        }
    }

    /// A descending search does not stop on a node whose insertion is still
    /// running. Points on a line at x = 0..=60; node 0 is on layers 0 to 2,
    /// nodes 30 and 60 on layers 0 and 1, the rest on layer 0. Nodes 1 to 54
    /// are inserted; node 60 is mid-insertion, with its layer-1 links
    /// written and its layer-0 list still empty. Inserting node 55 must link
    /// it to node 54. Through 0.21.0 the layer-1 descent moved to node 60
    /// (nearer than node 30), found nothing below it, and linked node 55 to
    /// node 60 alone.
    #[test]
    fn descent_skips_nodes_still_being_inserted() {
        let man = manifest(16, 2, HnswDistance::L2);
        let mut b = unbuilt(&man, line(61));
        let mut levels = vec![0i64; 61];
        levels[0] = -2;
        levels[30] = -1;
        levels[60] = -1;
        b.prepare(levels);
        let mut bufs = SearchBuffers::default();
        for i in 1..=54 {
            b.insert(i, &[], &mut bufs);
        }
        let d = b.dist(60, 30);
        b.towers[60].lock().unwrap()[1].push((30, d));
        b.towers[30].lock().unwrap()[1].push((60, d));
        b.insert(55, &[], &mut bufs);
        let links: Vec<u32> = b.towers[55].lock().unwrap()[0]
            .iter()
            .map(|e| e.0)
            .collect();
        assert!(links.contains(&54), "node 55 linked to {links:?}");
    }

    /// A parallel build of ordered data finds every point, as a serial one
    /// does: k = 1 self-search at ef 80 over 1,500 points on a line, inserted
    /// in line order by 8 threads, some of them descheduled (injected
    /// stalls) right after taking a node or between choosing a node's links
    /// and writing them. End to end and timing-dependent: the old build
    /// failed it in about half of the runs (a few points unfound per failing
    /// build); `descent_skips_nodes_still_being_inserted` pins the cause.
    #[test]
    fn parallel_build_of_a_line_finds_every_point() {
        let vecs = line(1500);
        let mut man = manifest(16, 2, HnswDistance::L2);
        man.ef_construction = 50;
        for (at, trials) in [(StallAt::Ticket, 6), (StallAt::Link, 2)] {
            for trial in 0..trials {
                let stall = Stall {
                    every: 7,
                    pause: std::time::Duration::from_millis(2),
                    at,
                };
                let g = build_stalling(&man, &vecs, 8, Some(stall));
                let missed = self_search_misses(&g, &vecs, 80);
                assert_eq!(missed, 0, "{at:?} #{trial}: {missed} points not found");
            }
        }
    }

    /// A node links to a nearby node another worker is still inserting, on
    /// top of what its own search found. Points on a line at x = 0..=20,
    /// all on layer 0; nodes 1 to 9 are inserted; node 10 is in flight
    /// (announced, not yet in the graph) when node 11's insertion starts.
    /// Node 11 must link to node 10 and keep its link to node 9 (dropping a
    /// visible link for a peer not yet in the graph cut ordered data in
    /// two), and node 10 must hold the back-link. Then node 10, which saw no
    /// peer, finds both neighbours by search. Through 0.21.0 node 11 linked
    /// to node 9 alone and the two concurrent inserts never linked.
    #[test]
    fn insertion_links_to_a_concurrent_peer() {
        let man = manifest(16, 2, HnswDistance::L2);
        let mut b = unbuilt(&man, line(21));
        b.prepare(vec![0; 21]);
        let mut bufs = SearchBuffers::default();
        for i in 1..=9 {
            b.insert(i, &[], &mut bufs);
        }
        let links = |b: &FlatHnswBuilder, i: usize| -> Vec<u32> {
            let mut l: Vec<u32> = b.towers[i].lock().unwrap()[0].iter().map(|e| e.0).collect();
            l.sort_unstable();
            l
        };
        b.insert(11, &[10], &mut bufs);
        assert_eq!(links(&b, 11), [9, 10], "node 11's links");
        assert_eq!(links(&b, 10), [11], "node 10's back-link");
        b.insert(10, &[], &mut bufs);
        assert_eq!(links(&b, 10), [9, 11], "node 10's links");
    }
}
