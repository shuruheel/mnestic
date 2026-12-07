/*
 * Copyright 2023, The Cozo Project Authors.
 *
 * This Source Code Form is subject to the terms of the Mozilla Public License, v. 2.0.
 * If a copy of the MPL was not distributed with this file,
 * You can obtain one at https://mozilla.org/MPL/2.0/.
 */

use crate::counters::{add as count, timer, Counter};
use crate::data::expr::{eval_bytecode_pred, Bytecode};
use crate::data::program::HnswSearch;
use crate::data::relation::VecElementType;
use crate::data::tuple::Tuple;
use crate::data::value::Vector;
use crate::parse::expr::build_expr;
use crate::parse::sys::HnswDistance;
use crate::parse::{CozoScriptParser, Rule};
use crate::runtime::relation::{try_decode_val_only, RelationHandle};
use crate::runtime::transact::SessionTx;
use crate::storage::StoreTx;
use crate::{DataValue, SourceSpan};
use itertools::Itertools;
use miette::{bail, miette, IntoDiagnostic, Result};
use ordered_float::OrderedFloat;
use pest::Parser;
use priority_queue::PriorityQueue;
use rand::Rng;
use rustc_hash::{FxHashMap, FxHashSet};
use smartstring::{LazyCompact, SmartString};
use std::cmp::{max, Reverse};
use std::collections::BTreeMap;

pub(crate) const HNSW_LAYOUT_V1: u8 = 1;
pub(crate) const HNSW_LAYOUT_V2: u8 = 2;
/// On-disk layout number of a layout-v2 index with deferred maintenance.
/// Never seen in memory: see [`HnswIndexManifest`].
pub(crate) const HNSW_LAYOUT_V2_DEFERRED: u8 = 3;

fn default_hnsw_layout_v1() -> u8 {
    HNSW_LAYOUT_V1
}

#[cfg(test)]
std::thread_local! {
    static TEST_NEW_HNSW_LAYOUT_OVERRIDE: std::cell::Cell<Option<u8>> =
        const { std::cell::Cell::new(None) };
}

/// Test-only thread-local guard that overrides the layout version chosen by
/// `prepare_hnsw_index` without racing on process-wide environment variables.
#[cfg(test)]
pub(crate) struct TestHnswLayoutGuard {
    prev: Option<u8>,
}

#[cfg(test)]
impl TestHnswLayoutGuard {
    pub(crate) fn set(version: u8) -> Self {
        let prev = TEST_NEW_HNSW_LAYOUT_OVERRIDE.with(|c| c.replace(Some(version)));
        Self { prev }
    }
}

#[cfg(test)]
impl Drop for TestHnswLayoutGuard {
    fn drop(&mut self) {
        TEST_NEW_HNSW_LAYOUT_OVERRIDE.with(|c| c.set(self.prev));
    }
}

pub(crate) const HNSW_DEFAULT_PENDING_CAP: u32 = 512;
pub(crate) const HNSW_MAX_PENDING_CAP: u32 = 4096;

/// Returns `Some(version)` when an explicit layout version override is active
/// (test thread-local override or `MNESTIC_HNSW_LAYOUT_V2` / `MNESTIC_HNSW_LAYOUT_VERSION`),
/// or `None` when no explicit override is set.
pub(crate) fn explicit_new_hnsw_layout_version() -> Option<u8> {
    #[cfg(test)]
    if let Some(v) = TEST_NEW_HNSW_LAYOUT_OVERRIDE.with(|c| c.get()) {
        return Some(v);
    }
    if let Ok(val) = std::env::var("MNESTIC_HNSW_LAYOUT_V2") {
        let v = val.trim().to_ascii_lowercase();
        if matches!(v.as_str(), "1" | "true" | "yes" | "on" | "v2") {
            return Some(HNSW_LAYOUT_V2);
        }
        if matches!(v.as_str(), "0" | "false" | "no" | "off" | "v1") {
            return Some(HNSW_LAYOUT_V1);
        }
    }
    if let Ok(val) = std::env::var("MNESTIC_HNSW_LAYOUT_VERSION") {
        let v = val.trim().to_ascii_lowercase();
        if matches!(v.as_str(), "2" | "v2") {
            return Some(HNSW_LAYOUT_V2);
        }
        if matches!(v.as_str(), "1" | "v1") {
            return Some(HNSW_LAYOUT_V1);
        }
    }
    None
}

/// Default on-disk layout version for newly created HNSW indexes.
///
/// v2 (packed adjacency) since 0.21.0, when the W3 benchmark gate passed.
/// `MNESTIC_HNSW_LAYOUT_V2` (`0`/`false`/`v1` => v1) or
/// `MNESTIC_HNSW_LAYOUT_VERSION` (`1`/`v1` => v1) forces v1 for regression
/// testing and comparison (spec `hnsw-layout-v2.md` §7 ruling); existing
/// indexes keep the layout they were built with until `::reindex`.
pub(crate) fn default_new_hnsw_layout_version() -> u8 {
    explicit_new_hnsw_layout_version().unwrap_or(HNSW_LAYOUT_V2)
}

/// In memory a deferred index is a layout-v2 index (`layout_version == 2`,
/// `deferred_maintenance == true`). On disk it is written as layout
/// [`HNSW_LAYOUT_V2_DEFERRED`] so that an engine without deferred
/// maintenance (0.21.0 and earlier, which refuse any layout above 2) fails
/// loudly instead of reading the index without its PENDING records.
#[derive(Debug, Clone, PartialEq, serde_derive::Serialize, serde_derive::Deserialize)]
#[serde(into = "HnswIndexManifestRepr", from = "HnswIndexManifestRepr")]
pub(crate) struct HnswIndexManifest {
    pub(crate) base_relation: SmartString<LazyCompact>,
    pub(crate) index_name: SmartString<LazyCompact>,
    pub(crate) vec_dim: usize,
    pub(crate) dtype: VecElementType,
    pub(crate) vec_fields: Vec<usize>,
    pub(crate) distance: HnswDistance,
    pub(crate) ef_construction: usize,
    pub(crate) m_neighbours: usize,
    pub(crate) m_max: usize,
    pub(crate) m_max0: usize,
    pub(crate) level_multiplier: f64,
    pub(crate) index_filter: Option<String>,
    pub(crate) extend_candidates: bool,
    pub(crate) keep_pruned_connections: bool,
    /// On-disk graph layout version (1 = per-edge rows, 2 = packed vertex + exact REV rows).
    ///
    /// MUST stay the LAST field: legacy pre-`with_struct_map` catalogs serialize
    /// structs as positional MessagePack arrays, where `#[serde(default)]` only
    /// rescues a missing trailing element (see `RelationHandle::tt_gc_floor`).
    #[serde(default = "default_hnsw_layout_v1")]
    pub(crate) layout_version: u8,
    /// Opt-in deferred HNSW maintenance (W4 / D6). Off by default.
    /// MUST stay trailing after `layout_version` (persisted-struct rule).
    #[serde(default)]
    pub(crate) deferred_maintenance: bool,
    /// Maximum pending base-row records before writers fall back synchronously.
    /// Ignored (treated as 0) when `deferred_maintenance == false`.
    /// MUST stay trailing after `deferred_maintenance` (persisted-struct rule).
    #[serde(default)]
    pub(crate) pending_cap: u32,
}

/// The persisted form of [`HnswIndexManifest`]: the same fields in the same
/// order (so the encoding is unchanged for every non-deferred index), with a
/// deferred index's layout written as [`HNSW_LAYOUT_V2_DEFERRED`].
#[derive(serde_derive::Serialize, serde_derive::Deserialize)]
struct HnswIndexManifestRepr {
    pub(crate) base_relation: SmartString<LazyCompact>,
    pub(crate) index_name: SmartString<LazyCompact>,
    pub(crate) vec_dim: usize,
    pub(crate) dtype: VecElementType,
    pub(crate) vec_fields: Vec<usize>,
    pub(crate) distance: HnswDistance,
    pub(crate) ef_construction: usize,
    pub(crate) m_neighbours: usize,
    pub(crate) m_max: usize,
    pub(crate) m_max0: usize,
    pub(crate) level_multiplier: f64,
    pub(crate) index_filter: Option<String>,
    pub(crate) extend_candidates: bool,
    pub(crate) keep_pruned_connections: bool,
    /// On-disk graph layout version (1 = per-edge rows, 2 = packed vertex + exact REV rows).
    ///
    /// MUST stay the LAST field: legacy pre-`with_struct_map` catalogs serialize
    /// structs as positional MessagePack arrays, where `#[serde(default)]` only
    /// rescues a missing trailing element (see `RelationHandle::tt_gc_floor`).
    #[serde(default = "default_hnsw_layout_v1")]
    pub(crate) layout_version: u8,
    /// Opt-in deferred HNSW maintenance (W4 / D6). Off by default.
    /// MUST stay trailing after `layout_version` (persisted-struct rule).
    #[serde(default)]
    pub(crate) deferred_maintenance: bool,
    /// Maximum pending base-row records before writers fall back synchronously.
    /// Ignored (treated as 0) when `deferred_maintenance == false`.
    /// MUST stay trailing after `deferred_maintenance` (persisted-struct rule).
    #[serde(default)]
    pub(crate) pending_cap: u32,
}

impl From<HnswIndexManifest> for HnswIndexManifestRepr {
    fn from(m: HnswIndexManifest) -> Self {
        let layout_version = if m.deferred_maintenance && m.layout_version == HNSW_LAYOUT_V2 {
            HNSW_LAYOUT_V2_DEFERRED
        } else {
            m.layout_version
        };
        HnswIndexManifestRepr {
            base_relation: m.base_relation,
            index_name: m.index_name,
            vec_dim: m.vec_dim,
            dtype: m.dtype,
            vec_fields: m.vec_fields,
            distance: m.distance,
            ef_construction: m.ef_construction,
            m_neighbours: m.m_neighbours,
            m_max: m.m_max,
            m_max0: m.m_max0,
            level_multiplier: m.level_multiplier,
            index_filter: m.index_filter,
            extend_candidates: m.extend_candidates,
            keep_pruned_connections: m.keep_pruned_connections,
            layout_version,
            deferred_maintenance: m.deferred_maintenance,
            pending_cap: m.pending_cap,
        }
    }
}

impl From<HnswIndexManifestRepr> for HnswIndexManifest {
    fn from(r: HnswIndexManifestRepr) -> Self {
        let (layout_version, deferred_maintenance) =
            if r.layout_version == HNSW_LAYOUT_V2_DEFERRED {
                (HNSW_LAYOUT_V2, true)
            } else {
                (r.layout_version, r.deferred_maintenance)
            };
        HnswIndexManifest {
            base_relation: r.base_relation,
            index_name: r.index_name,
            vec_dim: r.vec_dim,
            dtype: r.dtype,
            vec_fields: r.vec_fields,
            distance: r.distance,
            ef_construction: r.ef_construction,
            m_neighbours: r.m_neighbours,
            m_max: r.m_max,
            m_max0: r.m_max0,
            level_multiplier: r.level_multiplier,
            index_filter: r.index_filter,
            extend_candidates: r.extend_candidates,
            keep_pruned_connections: r.keep_pruned_connections,
            layout_version,
            deferred_maintenance,
            pending_cap: r.pending_cap,
        }
    }
}

impl HnswIndexManifest {
    #[inline]
    pub(crate) fn normalized_layout_version(&self) -> u8 {
        if self.layout_version == 0 {
            HNSW_LAYOUT_V1
        } else {
            self.layout_version
        }
    }

    #[inline]
    pub(crate) fn validate_layout_version(&self) -> Result<()> {
        if self.layout_version > HNSW_LAYOUT_V2 {
            bail!(
                "unsupported HNSW layout version {}; upgrade mnestic",
                self.layout_version
            );
        }
        Ok(())
    }

    #[inline]
    pub(crate) fn validate_deferred_config(&self) -> Result<()> {
        self.validate_layout_version()?;
        if !self.deferred_maintenance {
            return Ok(());
        }
        if self.layout_version != HNSW_LAYOUT_V2 {
            bail!("deferred_maintenance requires HNSW layout v2");
        }
        if self.pending_cap == 0 || self.pending_cap > HNSW_MAX_PENDING_CAP {
            bail!(
                "invalid HNSW pending_cap {} (must be between 1 and {})",
                self.pending_cap,
                HNSW_MAX_PENDING_CAP
            );
        }
        Ok(())
    }

    #[inline]
    pub(crate) fn drain_trigger(&self) -> u32 {
        (self.pending_cap / 2).max(1)
    }

    #[inline]
    pub(crate) fn is_layout_v2(&self) -> Result<bool> {
        self.validate_deferred_config()?;
        Ok(self.layout_version == HNSW_LAYOUT_V2)
    }

    pub(crate) fn get_random_level(&self) -> i64 {
        let mut rng = rand::thread_rng();
        let uniform_num: f64 = rng.gen_range(0.0..1.0);
        let r = -uniform_num.ln() * self.level_multiplier;
        // the level is the largest integer smaller than r
        -(r.floor() as i64)
    }

    /// How many links a newly inserted vertex selects on a layer whose degree
    /// cap is `cap`: `m_neighbours` (M), never more than the cap. Layer 0 caps
    /// existing vertices at `m_max0 = 2M`; selecting only M there, as in
    /// Malkov & Yashunin (2018) Alg. 1 and hnswlib, leaves room for incoming
    /// links. Selecting the full 2M filled every new vertex to its cap, so
    /// nearly every later back-link forced a shrink (mnestic fork).
    #[inline]
    pub(crate) fn insert_degree(&self, cap: usize) -> usize {
        self.m_neighbours.min(cap)
    }
}

pub(crate) mod deferred;
#[cfg(test)]
mod deferred_tests;
pub(crate) mod kernels;
pub(crate) mod layout_v2;
mod repair;
mod v2_ops;
pub(crate) mod v1_view;
pub(crate) mod verify;
pub(crate) use repair::PrecomputedLayerRemoval;

pub(crate) type CompoundKey = (Tuple, usize, i32);

#[inline]
pub(crate) fn cosine_distance(a_norm_sq: f64, b_norm_sq: f64, dot: f64) -> f64 {
    // A vector holding an infinity or NaN yields a non-finite distance, which
    // callers rely on to refuse it rather than rank it (MindGraph's entity
    // matching does); do not clamp it here.
    let denominator = (a_norm_sq * b_norm_sq).sqrt();
    if denominator > 0.0 {
        1.0 - dot / denominator
    } else {
        // A zero/invalid embedding must be maximally distant, finite, and JSON-safe.
        2.0
    }
}

/// Cosine distance from sums in which every element is widened to `f64`,
/// one accumulator per sum: the arithmetic incremental inserts used before
/// the shared `f32` kernels. The kernels sum `f32` vectors in `f32`, which
/// overflows to infinity for finite components near 1e19; the HNSW paths
/// fall back to this when a kernel sum is not finite, so a finite vector
/// keeps a finite distance and a vector holding an infinity or NaN keeps the
/// non-finite one it always had.
#[cold]
#[inline(never)]
fn cosine_distance_widened(v1: &Vector, v2: &Vector) -> f64 {
    fn sums(pairs: impl Iterator<Item = (f64, f64)>) -> f64 {
        let (mut dot, mut a_norm_sq, mut b_norm_sq) = (0.0f64, 0.0f64, 0.0f64);
        for (x, y) in pairs {
            dot += x * y;
            a_norm_sq += x * x;
            b_norm_sq += y * y;
        }
        cosine_distance(a_norm_sq, b_norm_sq, dot)
    }
    match (v1, v2) {
        (Vector::F32(a), Vector::F32(b)) => {
            sums(a.iter().zip(b.iter()).map(|(&x, &y)| (x as f64, y as f64)))
        }
        (Vector::F64(a), Vector::F64(b)) => sums(a.iter().zip(b.iter()).map(|(&x, &y)| (x, y))),
        _ => panic!(
            "Cannot compute cosine distance between {:?} and {:?}",
            v1, v2
        ),
    }
}

/// Cosine distance from kernel sums, or from widened sums when any kernel sum
/// overflowed or met a non-finite element.
#[inline]
fn cosine_distance_checked(
    v1: &Vector,
    v2: &Vector,
    a_norm_sq: f64,
    b_norm_sq: f64,
    dot: f64,
) -> f64 {
    if a_norm_sq.is_finite() && b_norm_sq.is_finite() && dot.is_finite() {
        cosine_distance(a_norm_sq, b_norm_sq, dot)
    } else {
        cosine_distance_widened(v1, v2)
    }
}

#[inline]
pub(crate) fn distance_is_closer(candidate: f64, current_furthest: f64) -> bool {
    OrderedFloat(candidate) < OrderedFloat(current_furthest)
}

#[inline]
pub(crate) fn distance_is_farther(candidate: f64, current_furthest: f64) -> bool {
    OrderedFloat(candidate) > OrderedFloat(current_furthest)
}

#[cfg(test)]
mod distance_order_tests {
    use super::{cosine_distance, distance_is_closer, distance_is_farther};

    #[test]
    fn cosine_distance_keeps_non_finite_inputs_non_finite() {
        // The arithmetic before the shared kernels, unchanged: infinite sums
        // give NaN; a NaN norm fails the positive-denominator test and is
        // treated like a zero vector.
        assert!(cosine_distance(f64::INFINITY, f64::INFINITY, f64::INFINITY).is_nan());
        assert_eq!(cosine_distance(f64::NAN, 1.0, 1.0), 2.0);
        assert_eq!(cosine_distance(0.0, 1.0, 0.0), 2.0);
        assert_eq!(cosine_distance(4.0, 4.0, 4.0), 0.0);
    }

    /// A finite vector whose `f32` kernel sums overflow keeps a finite, correct
    /// distance (the widened fallback); a vector holding an infinity keeps a
    /// non-finite one, as before the shared kernels.
    #[test]
    fn cosine_fallback_separates_overflow_from_non_finite_vectors() {
        use crate::data::value::Vector;
        use ndarray::Array1;
        let checked = |a: Vec<f32>, b: Vec<f32>| {
            let (va, vb) = (
                Vector::F32(Array1::from(a.clone())),
                Vector::F32(Array1::from(b.clone())),
            );
            let a_norm = super::kernels::dot_f32(&a, &a) as f64;
            let (dot, b_norm) = super::kernels::dot_and_norm_f32(&a, &b);
            super::cosine_distance_checked(&va, &vb, a_norm, b_norm as f64, dot as f64)
        };
        // Components near 1e20 overflow an f32 sum of squares.
        let huge = vec![1e20f32; 8];
        assert!(super::kernels::dot_f32(&huge, &huge).is_infinite());
        let same_direction = checked(huge.clone(), vec![1.0f32; 8]);
        assert!(same_direction.abs() < 1e-9, "{same_direction}");
        let mut with_inf = vec![0.1f32; 8];
        with_inf[0] = f32::INFINITY;
        assert!(!checked(vec![0.1f32; 8], with_inf).is_finite());
        // Ordinary vectors take the kernel path unchanged.
        let plain = checked(vec![1.0, 0.0, 0.0], vec![0.0, 1.0, 0.0]);
        assert_eq!(plain, 1.0);
    }

    #[test]
    fn heap_comparisons_use_one_total_order_for_nan() {
        assert!(distance_is_closer(0.25, f64::NAN));
        assert!(distance_is_farther(f64::NAN, 0.25));
        assert!(!distance_is_closer(f64::NAN, 0.25));
        assert!(!distance_is_farther(0.25, f64::NAN));
    }
}

pub(crate) struct VectorCache<'r, 's> {
    pub(crate) cache: FxHashMap<CompoundKey, Vector>,
    pub(crate) raw_cache: FxHashMap<Vec<u8>, Vector>,
    pub(crate) distance: HnswDistance,
    pub(crate) base_tx: Option<&'r SessionTx<'s>>,
    pub(crate) shadow: Option<(crate::runtime::txtime_index::SharedBuildRegistry, u64)>,
    has_list_vectors: bool,
}

impl VectorCache<'static, 'static> {
    pub(crate) fn new(distance: HnswDistance) -> Self {
        Self {
            cache: FxHashMap::default(),
            raw_cache: FxHashMap::default(),
            distance,
            base_tx: None,
            shadow: None,
            has_list_vectors: false,
        }
    }
    pub(crate) fn with_shadow(
        distance: HnswDistance,
        shared: crate::runtime::txtime_index::SharedBuildRegistry,
        token: u64,
    ) -> Self {
        Self {
            cache: FxHashMap::default(),
            raw_cache: FxHashMap::default(),
            distance,
            base_tx: None,
            shadow: Some((shared, token)),
            has_list_vectors: false,
        }
    }
}

impl<'r, 's> VectorCache<'r, 's> {
    pub(crate) fn with_base_tx(distance: HnswDistance, base_tx: &'r SessionTx<'s>) -> Self {
        Self {
            cache: FxHashMap::default(),
            raw_cache: FxHashMap::default(),
            distance,
            base_tx: Some(base_tx),
            shadow: None,
            has_list_vectors: false,
        }
    }
    pub(crate) fn clear(&mut self) {
        self.cache.clear();
        self.raw_cache.clear();
        self.has_list_vectors = false;
    }
    pub(crate) fn seed_row(
        &mut self,
        manifest: &HnswIndexManifest,
        orig: &RelationHandle,
        row: &Tuple,
    ) {
        let key = row[..orig.index_key_len()].to_vec();
        let is_v2 = manifest.layout_version == HNSW_LAYOUT_V2;
        for &field in &manifest.vec_fields {
            match &row[field] {
                DataValue::Vec(v) => {
                    let ck = (key.clone(), field, -1);
                    if is_v2 {
                        if let Ok((raw, _)) = layout_v2::encode_compound_key(&ck) {
                            self.raw_cache.insert(raw, v.clone());
                        }
                    }
                    self.insert(ck, v.clone());
                }
                DataValue::List(values) => {
                    for (sub, value) in values.iter().enumerate() {
                        if let DataValue::Vec(v) = value {
                            let ck = (key.clone(), field, sub as i32);
                            if is_v2 {
                                if let Ok((raw, _)) = layout_v2::encode_compound_key(&ck) {
                                    self.raw_cache.insert(raw, v.clone());
                                }
                            }
                            self.insert(ck, v.clone());
                        }
                    }
                }
                _ => {}
            }
        }
    }
    pub(crate) fn evict_row(
        &mut self,
        manifest: &HnswIndexManifest,
        orig: &RelationHandle,
        row: &Tuple,
    ) {
        let key = row[..orig.index_key_len()].to_vec();
        let evict_raw = !self.raw_cache.is_empty();
        for &field in &manifest.vec_fields {
            match &row[field] {
                DataValue::Vec(_) => {
                    let ck = (key.clone(), field, -1);
                    if evict_raw {
                        if let Ok((raw, _)) = layout_v2::encode_compound_key(&ck) {
                            self.raw_cache.remove(&raw);
                        }
                    }
                    self.cache.remove(&ck);
                }
                DataValue::List(values) => {
                    for sub in 0..values.len() {
                        let ck = (key.clone(), field, sub as i32);
                        if evict_raw {
                            if let Ok((raw, _)) = layout_v2::encode_compound_key(&ck) {
                                self.raw_cache.remove(&raw);
                            }
                        }
                        self.cache.remove(&ck);
                    }
                }
                _ => {}
            }
        }
    }
    pub(crate) fn evict_logical_keys(
        &mut self,
        manifest: &HnswIndexManifest,
        keys: &FxHashSet<Tuple>,
    ) {
        if keys.is_empty() || (self.cache.is_empty() && self.raw_cache.is_empty()) {
            return;
        }
        if !self.has_list_vectors {
            let evict_raw = !self.raw_cache.is_empty();
            for logical_key in keys {
                for &field in &manifest.vec_fields {
                    let ck = (logical_key.clone(), field, -1);
                    if evict_raw {
                        if let Ok((raw, _)) = layout_v2::encode_compound_key(&ck) {
                            self.raw_cache.remove(&raw);
                        }
                    }
                    self.cache.remove(&ck);
                }
            }
        } else {
            self.cache.retain(|(k, _, _), _| !keys.contains(k));
            if !self.raw_cache.is_empty() {
                use crate::data::memcmp::MemCmpEncoder;
                let prefixes: Vec<Vec<u8>> = keys
                    .iter()
                    .map(|k| {
                        let mut buf = Vec::with_capacity(k.len() * 12);
                        for v in k {
                            buf.encode_datavalue(v);
                        }
                        buf
                    })
                    .collect();
                self.raw_cache
                    .retain(|raw_k, _| !prefixes.iter().any(|p| raw_k.starts_with(p)));
            }
        }
    }
    fn insert(&mut self, k: CompoundKey, v: Vector) -> Option<Vector> {
        if k.2 >= 0 {
            self.has_list_vectors = true;
        }
        self.cache.insert(k, v)
    }
    /// Squared norm for cosine distance (0 for other distances), with the
    /// same kernel as the dot products it is divided against.
    #[inline]
    pub(super) fn vec_norm_sq(&self, v: &Vector) -> f64 {
        match self.distance {
            HnswDistance::Cosine => match v {
                Vector::F32(a) => a
                    .as_slice()
                    .map(|s| kernels::dot_f32(s, s) as f64)
                    .unwrap_or_else(|| a.dot(a) as f64),
                Vector::F64(a) => a
                    .as_slice()
                    .map(|s| kernels::dot_f64(s, s))
                    .unwrap_or_else(|| a.dot(a)),
            },
            _ => 0.0,
        }
    }
    fn dist(&self, v1: &Vector, v2: &Vector) -> f64 {
        let q_norm_sq = self.vec_norm_sq(v1);
        self.dist_with_norm(v1, q_norm_sq, v2)
    }
    #[inline]
    pub(super) fn dist_with_both_norms(
        &self,
        v1: &Vector,
        v1_norm_sq: f64,
        v2: &Vector,
        v2_norm_sq: f64,
    ) -> f64 {
        if self.distance != HnswDistance::Cosine {
            return self.dist_with_norm(v1, v1_norm_sq, v2);
        }
        count(Counter::HnswDist, 1);
        let dot = match (v1, v2) {
            (Vector::F32(a), Vector::F32(b)) => match (a.as_slice(), b.as_slice()) {
                (Some(sa), Some(sb)) if sa.len() == sb.len() => kernels::dot_f32(sa, sb) as f64,
                _ => a.dot(b) as f64,
            },
            (Vector::F64(a), Vector::F64(b)) => match (a.as_slice(), b.as_slice()) {
                (Some(sa), Some(sb)) if sa.len() == sb.len() => kernels::dot_f64(sa, sb),
                _ => a.dot(b),
            },
            _ => panic!(
                "Cannot compute cosine distance between {:?} and {:?}",
                v1, v2
            ),
        };
        cosine_distance_checked(v1, v2, v1_norm_sq, v2_norm_sq, dot)
    }
    /// Distance from `v1`, whose squared norm the caller has computed with
    /// [`Self::vec_norm_sq`], to `v2`. Cosine computes `v2`'s norm in the same
    /// pass as the dot product.
    #[inline]
    fn dist_with_norm(&self, v1: &Vector, v1_norm_sq: f64, v2: &Vector) -> f64 {
        count(Counter::HnswDist, 1);
        match self.distance {
            HnswDistance::L2 => match (v1, v2) {
                (Vector::F32(a), Vector::F32(b)) => match (a.as_slice(), b.as_slice()) {
                    (Some(sa), Some(sb)) if sa.len() == sb.len() => {
                        kernels::l2_sq_f32(sa, sb) as f64
                    }
                    _ => {
                        let diff = a - b;
                        diff.dot(&diff) as f64
                    }
                },
                (Vector::F64(a), Vector::F64(b)) => match (a.as_slice(), b.as_slice()) {
                    (Some(sa), Some(sb)) if sa.len() == sb.len() => kernels::l2_sq_f64(sa, sb),
                    _ => {
                        let diff = a - b;
                        diff.dot(&diff)
                    }
                },
                _ => panic!("Cannot compute L2 distance between {:?} and {:?}", v1, v2),
            },
            HnswDistance::Cosine => match (v1, v2) {
                (Vector::F32(a), Vector::F32(b)) => match (a.as_slice(), b.as_slice()) {
                    (Some(sa), Some(sb)) if sa.len() == sb.len() => {
                        let (dot, b_norm) = kernels::dot_and_norm_f32(sa, sb);
                        cosine_distance_checked(v1, v2, v1_norm_sq, b_norm as f64, dot as f64)
                    }
                    _ => cosine_distance_checked(
                        v1,
                        v2,
                        v1_norm_sq,
                        b.dot(b) as f64,
                        a.dot(b) as f64,
                    ),
                },
                (Vector::F64(a), Vector::F64(b)) => match (a.as_slice(), b.as_slice()) {
                    (Some(sa), Some(sb)) if sa.len() == sb.len() => {
                        let (dot, b_norm) = kernels::dot_and_norm_f64(sa, sb);
                        cosine_distance_checked(v1, v2, v1_norm_sq, b_norm, dot)
                    }
                    _ => cosine_distance_checked(v1, v2, v1_norm_sq, b.dot(b), a.dot(b)),
                },
                _ => panic!(
                    "Cannot compute cosine distance between {:?} and {:?}",
                    v1, v2
                ),
            },
            HnswDistance::InnerProduct => match (v1, v2) {
                (Vector::F32(a), Vector::F32(b)) => {
                    let dot = match (a.as_slice(), b.as_slice()) {
                        (Some(sa), Some(sb)) if sa.len() == sb.len() => kernels::dot_f32(sa, sb),
                        _ => a.dot(b),
                    };
                    1. - dot as f64
                }
                (Vector::F64(a), Vector::F64(b)) => {
                    let dot = match (a.as_slice(), b.as_slice()) {
                        (Some(sa), Some(sb)) if sa.len() == sb.len() => kernels::dot_f64(sa, sb),
                        _ => a.dot(b),
                    };
                    1. - dot
                }
                _ => panic!("Cannot compute inner product between {:?} and {:?}", v1, v2),
            },
        }
    }

    /// Distance from query `f32` slice `q_slice` (with precomputed `q_norm_sq`)
    /// to an aligned `f32` slice `b_slice`, using W1's fused kernels with the
    /// same widened-`f64` overflow fallback as [`Self::dist_with_norm`].
    #[inline]
    fn dist_f32_slice_with_norm(&self, q_slice: &[f32], q_norm_sq: f64, b_slice: &[f32]) -> f64 {
        count(Counter::HnswDist, 1);
        match self.distance {
            HnswDistance::L2 => kernels::l2_sq_f32(q_slice, b_slice) as f64,
            HnswDistance::InnerProduct => 1.0 - kernels::dot_f32(q_slice, b_slice) as f64,
            HnswDistance::Cosine => {
                let (dot, b_norm) = kernels::dot_and_norm_f32(q_slice, b_slice);
                let dot_f64 = dot as f64;
                let b_norm_f64 = b_norm as f64;
                if q_norm_sq.is_finite() && b_norm_f64.is_finite() && dot_f64.is_finite() {
                    cosine_distance(q_norm_sq, b_norm_f64, dot_f64)
                } else {
                    let (mut dot_w, mut a_w, mut b_w) = (0.0f64, 0.0f64, 0.0f64);
                    for (&x, &y) in q_slice.iter().zip(b_slice.iter()) {
                        let xf = x as f64;
                        let yf = y as f64;
                        dot_w += xf * yf;
                        a_w += xf * xf;
                        b_w += yf * yf;
                    }
                    cosine_distance(a_w, b_w, dot_w)
                }
            }
        }
    }

    /// Distance from query `f64` slice `q_slice` (with precomputed `q_norm_sq`)
    /// to an aligned `f64` slice `b_slice`, using W1's fused kernels.
    #[inline]
    fn dist_f64_slice_with_norm(&self, q_slice: &[f64], q_norm_sq: f64, b_slice: &[f64]) -> f64 {
        count(Counter::HnswDist, 1);
        match self.distance {
            HnswDistance::L2 => kernels::l2_sq_f64(q_slice, b_slice),
            HnswDistance::InnerProduct => 1.0 - kernels::dot_f64(q_slice, b_slice),
            HnswDistance::Cosine => {
                let (dot, b_norm) = kernels::dot_and_norm_f64(q_slice, b_slice);
                if q_norm_sq.is_finite() && b_norm.is_finite() && dot.is_finite() {
                    cosine_distance(q_norm_sq, b_norm, dot)
                } else {
                    let (mut dot_w, mut a_w, mut b_w) = (0.0f64, 0.0f64, 0.0f64);
                    for (&x, &y) in q_slice.iter().zip(b_slice.iter()) {
                        dot_w += x * y;
                        a_w += x * x;
                        b_w += y * y;
                    }
                    cosine_distance(a_w, b_w, dot_w)
                }
            }
        }
    }

    fn v_dist(&self, v: &Vector, key: &CompoundKey) -> f64 {
        let v2 = self.cache.get(key).unwrap();
        self.dist(v, v2)
    }
    #[inline]
    fn v_dist_with_norm(&self, v: &Vector, v_norm_sq: f64, key: &CompoundKey) -> f64 {
        let v2 = self.cache.get(key).unwrap();
        self.dist_with_norm(v, v_norm_sq, v2)
    }
    fn k_dist(&self, k1: &CompoundKey, k2: &CompoundKey) -> f64 {
        let v1 = self.cache.get(k1).unwrap();
        let v2 = self.cache.get(k2).unwrap();
        self.dist(v1, v2)
    }
    fn get_key(&self, key: &CompoundKey) -> &Vector {
        self.cache.get(key).unwrap()
    }
    fn ensure_key(
        &mut self,
        key: &CompoundKey,
        handle: &RelationHandle,
        tx: &SessionTx<'_>,
    ) -> Result<()> {
        if !self.cache.contains_key(key) {
            let _fetch = timer(Counter::HnswVecFetch, Counter::HnswVecFetchNs);
            count(Counter::HnswVecFetchKeys, 1);
            let found = if let Some((ref shared, token)) = self.shadow {
                let encoded = crate::data::tuple::TupleT::encode_as_key(&key.0, handle.id);
                match crate::runtime::txtime_index::lookup_shadow_pending(shared, token, &encoded)?
                {
                    Some(opt_tuple) => opt_tuple,
                    None => handle.get_current(tx, &key.0)?,
                }
            } else {
                match self.base_tx {
                    Some(base_tx) => handle.get_current(base_tx, &key.0)?,
                    None => handle.get_current(tx, &key.0)?,
                }
            };
            match found {
                Some(tuple) => self.insert_from_tuple(key, &tuple)?,
                None => bail!("Cannot find compound key for HNSW: {:?}", key),
            }
        }
        Ok(())
    }

    /// Batch `ensure_key` (mnestic fork): one storage `multi_get` covers every
    /// not-yet-cached key. Used on the search hot path, where serial
    /// per-neighbour point gets were measured as a large share of
    /// disk-resident HNSW query cost.
    fn ensure_keys(
        &mut self,
        keys: &[CompoundKey],
        handle: &RelationHandle,
        tx: &SessionTx<'_>,
    ) -> Result<()> {
        let missing: Vec<&CompoundKey> = keys
            .iter()
            .filter(|k| !self.cache.contains_key(*k))
            .collect();
        if missing.is_empty() {
            return Ok(());
        }
        if missing.len() == 1 {
            return self.ensure_key(missing[0], handle, tx);
        }
        if let Some((ref shared, token)) = self.shadow {
            let encoded_keys: Vec<Vec<u8>> = missing
                .iter()
                .map(|k| crate::data::tuple::TupleT::encode_as_key(&k.0, handle.id))
                .collect();
            let overrides = crate::runtime::txtime_index::lookup_shadow_pending_batch(
                shared,
                token,
                &encoded_keys,
            )?;
            let mut from_db: Vec<&CompoundKey> = Vec::new();
            for (key, ov) in missing.into_iter().zip(overrides) {
                match ov {
                    Some(Some(tuple)) => self.insert_from_tuple(key, &tuple)?,
                    Some(None) => bail!("Cannot find compound key for HNSW: {:?}", key),
                    None => from_db.push(key),
                }
            }
            if from_db.is_empty() {
                return Ok(());
            }
            let key_slices: Vec<&[DataValue]> = from_db.iter().map(|k| k.0.as_slice()).collect();
            let tuples = handle.get_current_batch(tx, &key_slices)?;
            for (key, tuple) in from_db.into_iter().zip(tuples) {
                match tuple {
                    Some(tuple) => self.insert_from_tuple(key, &tuple)?,
                    None => bail!("Cannot find compound key for HNSW: {:?}", key),
                }
            }
            return Ok(());
        }
        let _fetch = timer(Counter::HnswVecFetch, Counter::HnswVecFetchNs);
        count(Counter::HnswVecFetchKeys, missing.len() as u64);
        let key_slices: Vec<&[DataValue]> = missing.iter().map(|k| k.0.as_slice()).collect();
        let tuples = match self.base_tx {
            Some(base_tx) => handle.get_current_batch(base_tx, &key_slices)?,
            None => handle.get_current_batch(tx, &key_slices)?,
        };
        for (key, tuple) in missing.iter().zip(tuples) {
            match tuple {
                Some(tuple) => self.insert_from_tuple(key, &tuple)?,
                None => bail!("Cannot find compound key for HNSW: {:?}", key),
            }
        }
        Ok(())
    }

    fn insert_from_tuple(&mut self, key: &CompoundKey, tuple: &[DataValue]) -> Result<()> {
        let mut field = tuple
            .get(key.1)
            .ok_or_else(|| miette!("corrupt HNSW vector field"))?;
        if key.2 >= 0 {
            match field {
                DataValue::List(l) => {
                    field = l
                        .get(key.2 as usize)
                        .ok_or_else(|| miette!("corrupt HNSW vector subindex"))?;
                }
                _ => bail!("Cannot interpret {} as list", field),
            }
        }
        match field {
            DataValue::Vec(v) => {
                self.insert(key.clone(), v.clone());
            }
            _ => bail!("Cannot interpret {} as vector", field),
        }
        Ok(())
    }

    #[inline]
    pub(super) fn get_raw_key(&self, raw_key: &[u8]) -> &Vector {
        self.raw_cache.get(raw_key).unwrap()
    }

    #[inline]
    pub(super) fn v_dist_raw_with_norm(&self, v: &Vector, v_norm_sq: f64, raw_key: &[u8]) -> f64 {
        let v2 = self.raw_cache.get(raw_key).unwrap();
        self.dist_with_norm(v, v_norm_sq, v2)
    }

    pub(super) fn insert_raw_from_tuple(
        &mut self,
        raw_key: Vec<u8>,
        tuple_key_len: u16,
        tuple: &[DataValue],
    ) -> Result<()> {
        let (field_idx, sub_idx) =
            layout_v2::decode_field_and_sub(&raw_key[tuple_key_len as usize..])?;
        if sub_idx >= 0 {
            self.has_list_vectors = true;
        }
        let mut field = tuple
            .get(field_idx)
            .ok_or_else(|| miette!("corrupt HNSW vector field"))?;
        if sub_idx >= 0 {
            match field {
                DataValue::List(l) => {
                    field = l
                        .get(sub_idx as usize)
                        .ok_or_else(|| miette!("corrupt HNSW vector subindex"))?;
                }
                _ => bail!("Cannot interpret {} as list", field),
            }
        }
        match field {
            DataValue::Vec(v) => {
                self.raw_cache.insert(raw_key, v.clone());
            }
            _ => bail!("Cannot interpret {} as vector", field),
        }
        Ok(())
    }

    /// Batch-fetch vectors for raw v2 compound keys `(key_bytes, tuple_key_len)`
    /// without decoding `DataValue` keys on the search hot path.
    pub(super) fn ensure_raw_keys(
        &mut self,
        keys: &[(Vec<u8>, u16)],
        handle: &RelationHandle,
        tx: &SessionTx<'_>,
    ) -> Result<()> {
        let missing: Vec<&(Vec<u8>, u16)> = keys
            .iter()
            .filter(|(k, _)| !self.raw_cache.contains_key(k.as_slice()))
            .collect();
        if missing.is_empty() {
            return Ok(());
        }
        if let Some((ref shared, token)) = self.shadow {
            let encoded_keys: Vec<Vec<u8>> = missing
                .iter()
                .map(|(k, tlen)| layout_v2::encode_base_key_from_slice(handle.id, &k[..*tlen as usize]))
                .collect();
            let overrides = crate::runtime::txtime_index::lookup_shadow_pending_batch(
                shared,
                token,
                &encoded_keys,
            )?;
            let mut from_db: Vec<&(Vec<u8>, u16)> = Vec::new();
            for (entry, ov) in missing.into_iter().zip(overrides) {
                match ov {
                    Some(Some(tuple)) => {
                        self.insert_raw_from_tuple(entry.0.clone(), entry.1, &tuple)?
                    }
                    Some(None) => bail!("Cannot find compound key for HNSW v2"),
                    None => from_db.push(entry),
                }
            }
            if from_db.is_empty() {
                return Ok(());
            }
            let raw_tuple_slices: Vec<&[u8]> = from_db
                .iter()
                .map(|(k, tlen)| &k[..*tlen as usize])
                .collect();
            let tuples = handle.get_current_batch_raw(tx, &raw_tuple_slices)?;
            for (entry, tuple) in from_db.into_iter().zip(tuples) {
                match tuple {
                    Some(tuple) => self.insert_raw_from_tuple(entry.0.clone(), entry.1, &tuple)?,
                    None => bail!("Cannot find compound key for HNSW v2"),
                }
            }
            return Ok(());
        }
        let _fetch = timer(Counter::HnswVecFetch, Counter::HnswVecFetchNs);
        count(Counter::HnswVecFetchKeys, missing.len() as u64);
        let raw_tuple_slices: Vec<&[u8]> = missing
            .iter()
            .map(|(k, tlen)| &k[..*tlen as usize])
            .collect();
        let tuples = match self.base_tx {
            Some(base_tx) => handle.get_current_batch_raw(base_tx, &raw_tuple_slices)?,
            None => handle.get_current_batch_raw(tx, &raw_tuple_slices)?,
        };
        for (entry, tuple) in missing.into_iter().zip(tuples) {
            match tuple {
                Some(tuple) => self.insert_raw_from_tuple(entry.0.clone(), entry.1, &tuple)?,
                None => bail!("Cannot find compound key for HNSW v2"),
            }
        }
        Ok(())
    }
}

#[cfg(feature = "test-hooks")]
impl VectorCache<'_, '_> {
    /// Benchmark access to the kernel (`measurement::hnsw_distance_kernel_ns`).
    pub(crate) fn bench_norm_sq(&self, v: &Vector) -> f64 {
        self.vec_norm_sq(v)
    }
    pub(crate) fn bench_dist_with_norm(&self, v1: &Vector, v1_norm_sq: f64, v2: &Vector) -> f64 {
        self.dist_with_norm(v1, v1_norm_sq, v2)
    }
}

impl<'a> SessionTx<'a> {
    // --- index-store routing (mnestic fork) -------------------------------
    // During `create_hnsw_index` the index handle is marked `is_temp` so the
    // whole graph is built in the in-RAM temp store (a plain BTreeMap), instead
    // of round-tripping every neighbour read/write through the pessimistic
    // transaction's RocksDB `WriteBatchWithIndex` overlay (which grows with the
    // index and makes the build superlinear). These helpers route raw index
    // KV ops to the same store the `RelationHandle` read methods already pick
    // via `is_temp`, so build and steady-state writes stay byte-identical.
    #[inline]
    fn idx_put(&mut self, idx_table: &RelationHandle, key: &[u8], val: &[u8]) -> Result<()> {
        if idx_table.is_temp {
            self.temp_store_tx.put(key, val)
        } else {
            self.store_tx.put(key, val)
        }
    }
    #[inline]
    fn idx_get(&self, idx_table: &RelationHandle, key: &[u8]) -> Result<Option<Vec<u8>>> {
        if idx_table.is_temp {
            self.temp_store_tx.get(key, false)
        } else {
            self.store_tx.get(key, false)
        }
    }
    #[inline]
    fn idx_del(&mut self, idx_table: &RelationHandle, key: &[u8]) -> Result<()> {
        if idx_table.is_temp {
            self.temp_store_tx.del(key)
        } else {
            self.store_tx.del(key)
        }
    }
    #[inline]
    fn idx_exists(&self, idx_table: &RelationHandle, key: &[u8]) -> Result<bool> {
        if idx_table.is_temp {
            self.temp_store_tx.exists(key, false)
        } else {
            self.store_tx.exists(key, false)
        }
    }
    #[inline]
    fn idx_multi_get(
        &self,
        idx_table: &RelationHandle,
        keys: &[Vec<u8>],
    ) -> Result<Vec<Option<Vec<u8>>>> {
        if idx_table.is_temp {
            self.temp_store_tx.multi_get(keys, false)
        } else {
            self.store_tx.multi_get(keys, false)
        }
    }
    #[inline]
    fn idx_range_visit(
        &self,
        idx_table: &RelationHandle,
        lower: &[u8],
        upper: &[u8],
        visit: &mut dyn FnMut(&[u8], &[u8]) -> Result<bool>,
    ) -> Result<()> {
        if idx_table.is_temp {
            self.temp_store_tx.range_visit(lower, upper, visit)
        } else {
            self.store_tx.range_visit(lower, upper, visit)
        }
    }
}

/// Pre-computed shrink heuristic + 2-hop witness for a full-degree neighbour,
/// computed on a read snapshot outside `tt_commit_lock` and verified for exact
/// candidate-set equality and witness liveness inside `tt_commit_lock`.
pub(crate) struct PrecomputedShrink {
    pub(crate) expected_existing: Vec<CompoundKey>,
    pub(crate) heuristic: Vec<(CompoundKey, f64)>,
    pub(crate) fast_drop: Option<(CompoundKey, CompoundKey)>,
}

/// Pre-computed HNSW candidate search and tentative heuristic selection for a
/// single layer `level` in `target_level..=0`.
pub(crate) struct PresearchedLevel {
    pub(crate) level: i64,
    pub(crate) candidates: PriorityQueue<CompoundKey, OrderedFloat<f64>>,
    pub(crate) tentative_neighbours:
        Option<PriorityQueue<CompoundKey, Reverse<OrderedFloat<f64>>>>,
}

/// Pre-computed multi-level HNSW candidate search, tentative neighbour
/// selections, and tentative neighbour shrink heuristics produced on a read
/// snapshot outside `tt_commit_lock` so concurrent writers run read-only ANN
/// descent, vector pre-warming, and heuristic distance loops in parallel.
pub(crate) struct HnswPresearch {
    pub(crate) target_level: i64,
    pub(crate) levels: Vec<PresearchedLevel>,
    pub(crate) shrinks: FxHashMap<(i64, CompoundKey), PrecomputedShrink>,
}

impl HnswPresearch {
    pub(crate) fn prune_keys(&mut self, mutated: &FxHashSet<Tuple>, self_key: &[DataValue]) {
        for lvl in &mut self.levels {
            let drop_keys: Vec<CompoundKey> = lvl
                .candidates
                .iter()
                .filter(|(k, _)| k.0.as_slice() == self_key || mutated.contains(&k.0))
                .map(|(k, _)| k.clone())
                .collect();
            if !drop_keys.is_empty() {
                for k in drop_keys {
                    lvl.candidates.remove(&k);
                }
                lvl.tentative_neighbours = None;
            } else if lvl.tentative_neighbours.as_ref().is_some_and(|tn| {
                tn.iter()
                    .any(|(k, _)| k.0.as_slice() == self_key || mutated.contains(&k.0))
            }) {
                lvl.tentative_neighbours = None;
            }
        }
        self.shrinks.retain(|(_, target), shrink| {
            target.0.as_slice() != self_key
                && !mutated.contains(&target.0)
                && shrink
                    .expected_existing
                    .iter()
                    .all(|k| k.0.as_slice() != self_key && !mutated.contains(&k.0))
        });
    }

    pub(crate) fn is_usable(&self, manifest: &HnswIndexManifest) -> bool {
        !self.levels.is_empty()
            && self.levels.iter().all(|lvl| {
                let cap = if lvl.level == 0 {
                    manifest.m_max0
                } else {
                    manifest.m_max
                };
                lvl.candidates.len() >= (cap / 2).max(1)
            })
    }
}

/// Speculative HNSW pre-warm result for a single logical key (both old-row
/// removal repair plans and new-row multi-level insertion pre-search/shrinks).
#[derive(Default)]
pub(crate) struct HnswPrewarmResult {
    pub(crate) inserts: BTreeMap<(usize, i32), HnswPresearch>,
    pub(crate) removals: BTreeMap<(usize, i32), Vec<PrecomputedLayerRemoval>>,
}

impl SessionTx<'_> {
    /// Speculatively pre-warm `vec_cache` (for `old_row`'s incident vertices,
    /// `new_row`'s multi-level `ef_construction` search, and any full-degree
    /// selected neighbours likely to shrink) and return pre-computed removal
    /// repair plans plus pre-searched candidates, tentative neighbour
    /// selections, and precomputed shrink heuristics for vectors whose random
    /// level does not become a new global entry point
    /// (`target_level >= bottom_level`). Purely read-only (`&self`).
    pub(crate) fn hnsw_presearch_and_warm(
        &self,
        old_row: Option<&Tuple>,
        new_row: Option<&Tuple>,
        manifest: &HnswIndexManifest,
        orig_table: &RelationHandle,
        idx_table: &RelationHandle,
        vec_cache: &mut VectorCache<'_, '_>,
    ) -> Result<HnswPrewarmResult> {
        if manifest.is_layout_v2()? {
            return self.hnsw_presearch_and_warm_v2(
                old_row, new_row, manifest, orig_table, idx_table, vec_cache,
            );
        }
        let mut res = HnswPrewarmResult::default();
        // 1. Warm incident neighbour vectors and pre-compute removal repair
        //    plans across all layers where `old_row` is indexed.
        if let Some(old) = old_row {
            let old_key = &old[..orig_table.index_key_len()];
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
                    let mut layer_plans = Vec::new();
                    for neg_layer in 0i64.. {
                        let layer = -neg_layer;
                        let mut self_key = Vec::with_capacity(old_key.len() * 2 + 5);
                        self_key.push(DataValue::from(layer));
                        for _ in 0..2 {
                            self_key.extend_from_slice(old_key);
                            self_key.push(DataValue::from(field as i64));
                            self_key.push(DataValue::from(sub as i64));
                        }
                        let self_key_bytes =
                            idx_table.encode_key_for_store(&self_key, Default::default())?;
                        if !self.idx_exists(idx_table, &self_key_bytes)? {
                            break;
                        }
                        if let Ok(plan) = self.hnsw_precompute_remove_layer(
                            &compound,
                            layer,
                            manifest,
                            orig_table,
                            idx_table,
                            vec_cache,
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
        // 2. Pre-search all levels `target_level..=0` for insertion
        //    (when `target_level >= bottom_level`, ~99.997% of ops) and
        //    pre-compute tentative neighbour selections + full-degree shrinks.
        let Some(new) = new_row else {
            return Ok(res);
        };
        let ep_res = idx_table
            .scan_bounded_prefix(
                self,
                &[],
                &[DataValue::from(i64::MIN)],
                &[DataValue::from(0)],
            )
            .next();
        let Some(ep_item) = ep_res else {
            return Ok(res);
        };
        let ep = ep_item?;
        let bottom_level = ep[0].get_int().unwrap();
        let ep_t_key = ep[1..orig_table.index_key_len() + 1].to_vec();
        let ep_idx = ep[orig_table.index_key_len() + 1].get_int().unwrap() as usize;
        let ep_subidx = ep[orig_table.index_key_len() + 2].get_int().unwrap() as i32;
        let ep_key = (ep_t_key, ep_idx, ep_subidx);
        vec_cache.ensure_key(&ep_key, orig_table, self)?;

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
        let tuple_key = &new[..orig_table.index_key_len()];
        for (q, idx, subidx) in extracted {
            let target_level = manifest.get_random_level();
            if target_level < bottom_level {
                continue;
            }
            let inserted_key = (tuple_key.to_vec(), idx, subidx);
            let ep_distance = vec_cache.v_dist(q, &ep_key);
            let mut found_nn = PriorityQueue::new();
            found_nn.push(ep_key.clone(), OrderedFloat(ep_distance));
            for current_level in bottom_level..target_level {
                self.hnsw_search_level(
                    q,
                    1,
                    current_level,
                    orig_table,
                    idx_table,
                    &mut found_nn,
                    vec_cache,
                )?;
            }
            let mut levels = Vec::with_capacity((1 - target_level) as usize);
            let mut shrinks: FxHashMap<(i64, CompoundKey), PrecomputedShrink> =
                FxHashMap::default();
            for current_level in target_level..=0 {
                let m_max = if current_level == 0 {
                    manifest.m_max0
                } else {
                    manifest.m_max
                };
                self.hnsw_search_level(
                    q,
                    manifest.ef_construction,
                    current_level,
                    orig_table,
                    idx_table,
                    &mut found_nn,
                    vec_cache,
                )?;
                // Exclude any prior version of `tuple_key` (which will be removed
                // before insert inside `tt_commit_lock`) so `tentative_neighbours`
                // stays valid without needing recomputation.
                let mut level_candidates = found_nn.clone();
                let self_entries: Vec<CompoundKey> = level_candidates
                    .iter()
                    .filter(|(k, _)| k.0.as_slice() == tuple_key)
                    .map(|(k, _)| k.clone())
                    .collect();
                for k in self_entries {
                    level_candidates.remove(&k);
                }
                // When `extend_candidates` is enabled, `hnsw_select_neighbours_heuristic`
                // pulls 1-hop neighbours from storage outside `level_candidates` (which
                // can re-introduce `tuple_key` or concurrently mutated 2-hop keys not
                // tracked by `expected_existing`). Keep `level_candidates` and `vec_cache`
                // warm, but recompute neighbour selection and shrinks inside `tt_commit_lock`.
                let tentative_opt = if manifest.extend_candidates {
                    None
                } else {
                    let tentative = self.hnsw_select_neighbours_heuristic(
                        q,
                        &level_candidates,
                        manifest.insert_degree(m_max),
                        current_level,
                        manifest,
                        idx_table,
                        orig_table,
                        vec_cache,
                    )?;
                    // Pre-warm and pre-compute shrink heuristics for neighbours already
                    // at or above `m_max`. Temporarily insert `q` under `inserted_key`
                    // only during the local heuristic computation, then restore.
                    let mut full_neighbours: Vec<(CompoundKey, f64, Vec<(CompoundKey, f64)>)> =
                        Vec::new();
                    let mut shrink_warm: Vec<CompoundKey> = Vec::new();
                    let mut target_self_key =
                        Vec::with_capacity(orig_table.index_key_len() * 2 + 5);
                    for (neighbour, Reverse(OrderedFloat(dist_to_q))) in tentative.iter() {
                        if neighbour.0.as_slice() == tuple_key {
                            continue;
                        }
                        target_self_key.clear();
                        target_self_key.push(DataValue::from(current_level));
                        for _ in 0..2 {
                            target_self_key.extend_from_slice(&neighbour.0);
                            target_self_key.push(DataValue::from(neighbour.1 as i64));
                            target_self_key.push(DataValue::from(neighbour.2 as i64));
                        }
                        let self_key_bytes = idx_table
                            .encode_key_for_store(&target_self_key, Default::default())?;
                        if let Some(val_bytes) = self.idx_get(idx_table, &self_key_bytes)? {
                            if let Ok(val) = try_decode_val_only(&self_key_bytes, &val_bytes) {
                                if let Some(deg) = val.first().and_then(DataValue::get_float) {
                                    if (deg as usize) + 1 > m_max {
                                        let existing: Vec<(CompoundKey, f64)> = self
                                            .hnsw_get_neighbours(
                                                neighbour,
                                                current_level,
                                                idx_table,
                                                false,
                                            )?
                                            .filter(|(k, _)| k.0.as_slice() != tuple_key)
                                            .collect();
                                        if existing.len() + 1 > m_max {
                                            for (nb_key, _) in &existing {
                                                if !vec_cache.cache.contains_key(nb_key) {
                                                    shrink_warm.push(nb_key.clone());
                                                }
                                            }
                                            full_neighbours.push((
                                                neighbour.clone(),
                                                *dist_to_q,
                                                existing,
                                            ));
                                        }
                                    }
                                }
                            }
                        }
                    }
                    if !shrink_warm.is_empty() {
                        shrink_warm.sort();
                        shrink_warm.dedup();
                        vec_cache.ensure_keys(&shrink_warm, orig_table, self)?;
                    }
                    if !full_neighbours.is_empty() {
                        let prev_self_vec =
                            vec_cache.insert(inserted_key.clone(), q.clone());
                        for (neighbour, dist_to_q, existing) in full_neighbours {
                            if vec_cache.ensure_key(&neighbour, orig_table, self).is_err() {
                                continue;
                            }
                            let nb_vec = vec_cache.get_key(&neighbour).clone();
                            let mut expected_existing: Vec<CompoundKey> =
                                existing.iter().map(|(k, _)| k.clone()).collect();
                            expected_existing.sort();
                            let mut shrink_cands =
                                PriorityQueue::with_capacity(existing.len() + 1);
                            for (k, d) in existing {
                                shrink_cands.push(k, OrderedFloat(d));
                            }
                            shrink_cands.push(inserted_key.clone(), OrderedFloat(dist_to_q));
                            let Ok(heuristic_pq) = self.hnsw_select_neighbours_heuristic(
                                &nb_vec,
                                &shrink_cands,
                                m_max,
                                current_level,
                                manifest,
                                idx_table,
                                orig_table,
                                vec_cache,
                            ) else {
                                continue;
                            };
                            let fast_drop = if expected_existing.len() == m_max {
                                self.hnsw_find_fast_drop(
                                    current_level,
                                    idx_table,
                                    &shrink_cands,
                                    &heuristic_pq,
                                    Some(&inserted_key),
                                    false,
                                )
                                .ok()
                                .flatten()
                            } else {
                                None
                            };
                            let heuristic: Vec<(CompoundKey, f64)> = heuristic_pq
                                .into_iter()
                                .map(|(k, Reverse(OrderedFloat(d)))| (k, d))
                                .collect();
                            shrinks.insert(
                                (current_level, neighbour),
                                PrecomputedShrink {
                                    expected_existing,
                                    heuristic,
                                    fast_drop,
                                },
                            );
                        }
                        match prev_self_vec {
                            Some(v) => {
                                vec_cache.insert(inserted_key.clone(), v);
                            }
                            None => {
                                vec_cache.cache.remove(&inserted_key);
                            }
                        }
                    }
                    Some(tentative)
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

    #[allow(clippy::too_many_arguments)]
    fn hnsw_put_vector(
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
        no_concurrent_mutations: bool,
        touched_by_remove: Option<&FxHashSet<CompoundKey>>,
    ) -> Result<()> {
        if manifest.is_layout_v2()? {
            return self.hnsw_put_vector_v2(
                tuple, q, idx, subidx, manifest, orig_table, idx_table, vec_cache, presearch, None,
            );
        }
        let tuple_key = &tuple[..orig_table.index_key_len()];
        let inserted_key = (tuple_key.to_vec(), idx, subidx);
        vec_cache.insert(inserted_key.clone(), q.clone());
        let hash = q.get_hash();
        let mut canary_tuple = vec![DataValue::from(0)];
        for _ in 0..2 {
            canary_tuple.extend_from_slice(tuple_key);
            canary_tuple.push(DataValue::from(idx as i64));
            canary_tuple.push(DataValue::from(subidx as i64));
        }
        let existing_self_row = {
            let _t = timer(Counter::HnswHashCheck, Counter::HnswHashCheckNs);
            idx_table.get(self, &canary_tuple)?
        };
        if let Some(v) = existing_self_row {
            if let DataValue::Bytes(b) = &v[tuple_key.len() * 2 + 6] {
                if b == hash.as_ref() {
                    count(Counter::HnswHashSkip, 1);
                    return Ok(());
                }
            }
            self.hnsw_remove_vec(
                tuple_key,
                idx,
                subidx,
                manifest,
                orig_table,
                idx_table,
                vec_cache,
                None,
                false,
                None,
            )?;
        }

        count(Counter::HnswInsert, 1);
        let ep_res = {
            let _t = timer(Counter::HnswEntryPoint, Counter::HnswEntryPointNs);
            idx_table
                .scan_bounded_prefix(
                    self,
                    &[],
                    &[DataValue::from(i64::MIN)],
                    &[DataValue::from(0)],
                )
                .next()
        };
        if let Some(ep) = ep_res {
            let ep = ep?;
            // bottom level since we are going up
            let bottom_level = ep[0].get_int().unwrap();
            let ep_t_key = ep[1..orig_table.index_key_len() + 1].to_vec();
            let ep_idx = ep[orig_table.index_key_len() + 1].get_int().unwrap() as usize;
            let ep_subidx = ep[orig_table.index_key_len() + 2].get_int().unwrap() as i32;
            let ep_key = (ep_t_key, ep_idx, ep_subidx);
            let presearch = presearch.filter(|pre| {
                pre.target_level >= bottom_level
                    && pre.levels.first().map(|l| l.level) == Some(pre.target_level)
                    && pre.levels.last().map(|l| l.level) == Some(0)
                    && pre.is_usable(manifest)
            });
            let (target_level, mut found_nn, mut pre_levels, pre_shrinks) = match presearch {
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
                    vec_cache.ensure_key(&ep_key, orig_table, self)?;
                    let ep_distance = vec_cache.v_dist(q, &ep_key);
                    let mut found_nn = PriorityQueue::new();
                    found_nn.push(ep_key, OrderedFloat(ep_distance));
                    let target_level = manifest.get_random_level();
                    if target_level < bottom_level {
                        // this becomes the entry point
                        self.hnsw_put_fresh_at_levels(
                            hash.as_ref(),
                            tuple_key,
                            idx,
                            subidx,
                            orig_table,
                            idx_table,
                            target_level,
                            bottom_level - 1,
                        )?;
                    }
                    for current_level in bottom_level..target_level {
                        self.hnsw_search_level(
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
            let mut self_tuple_key = Vec::with_capacity(orig_table.index_key_len() * 2 + 5);
            self_tuple_key.push(DataValue::from(0));
            for _ in 0..2 {
                self_tuple_key.extend_from_slice(tuple_key);
                self_tuple_key.push(DataValue::from(idx as i64));
                self_tuple_key.push(DataValue::from(subidx as i64));
            }
            let mut self_tuple_val = vec![
                DataValue::from(0.0),
                DataValue::Bytes(hash.as_ref().to_vec()),
                DataValue::from(false),
            ];
            for current_level in max(target_level, bottom_level)..=0 {
                let m_max = if current_level == 0 {
                    manifest.m_max0
                } else {
                    manifest.m_max
                };
                let neighbours = if let Some(pre_lvl) = pre_levels
                    .as_mut()
                    .and_then(|map| map.remove(&current_level))
                {
                    match pre_lvl.tentative_neighbours {
                        Some(tn) => tn,
                        None => self.hnsw_select_neighbours_heuristic(
                            q,
                            &pre_lvl.candidates,
                            manifest.insert_degree(m_max),
                            current_level,
                            manifest,
                            idx_table,
                            orig_table,
                            vec_cache,
                        )?,
                    }
                } else {
                    self.hnsw_search_level(
                        q,
                        manifest.ef_construction,
                        current_level,
                        orig_table,
                        idx_table,
                        &mut found_nn,
                        vec_cache,
                    )?;
                    self.hnsw_select_neighbours_heuristic(
                        q,
                        &found_nn,
                        manifest.insert_degree(m_max),
                        current_level,
                        manifest,
                        idx_table,
                        orig_table,
                        vec_cache,
                    )?
                };
                let _connect = timer(Counter::HnswConnect, Counter::HnswConnectNs);
                // add self-link
                self_tuple_key[0] = DataValue::from(current_level);
                self_tuple_val[0] = DataValue::from(neighbours.len() as f64);

                let self_tuple_key_bytes =
                    idx_table.encode_key_for_store(&self_tuple_key, Default::default())?;
                let self_tuple_val_bytes =
                    idx_table.encode_val_only_for_store(&self_tuple_val, Default::default())?;
                self.idx_put(idx_table, &self_tuple_key_bytes, &self_tuple_val_bytes)?;

                // add bidirectional links
                for (neighbour, Reverse(OrderedFloat(dist))) in neighbours.iter() {
                    let mut out_key = Vec::with_capacity(orig_table.index_key_len() * 2 + 5);
                    let out_val = vec![
                        DataValue::from(*dist),
                        DataValue::Null,
                        DataValue::from(false),
                    ];
                    out_key.push(DataValue::from(current_level));
                    out_key.extend_from_slice(tuple_key);
                    out_key.push(DataValue::from(idx as i64));
                    out_key.push(DataValue::from(subidx as i64));
                    out_key.extend_from_slice(&neighbour.0);
                    out_key.push(DataValue::from(neighbour.1 as i64));
                    out_key.push(DataValue::from(neighbour.2 as i64));
                    let out_key_bytes =
                        idx_table.encode_key_for_store(&out_key, Default::default())?;
                    let out_val_bytes =
                        idx_table.encode_val_only_for_store(&out_val, Default::default())?;
                    self.idx_put(idx_table, &out_key_bytes, &out_val_bytes)?;

                    let mut in_key = Vec::with_capacity(orig_table.index_key_len() * 2 + 5);
                    let in_val = vec![
                        DataValue::from(*dist),
                        DataValue::Null,
                        DataValue::from(false),
                    ];
                    in_key.push(DataValue::from(current_level));
                    in_key.extend_from_slice(&neighbour.0);
                    in_key.push(DataValue::from(neighbour.1 as i64));
                    in_key.push(DataValue::from(neighbour.2 as i64));
                    in_key.extend_from_slice(tuple_key);
                    in_key.push(DataValue::from(idx as i64));
                    in_key.push(DataValue::from(subidx as i64));

                    let in_key_bytes =
                        idx_table.encode_key_for_store(&in_key, Default::default())?;
                    let in_val_bytes =
                        idx_table.encode_val_only_for_store(&in_val, Default::default())?;
                    self.idx_put(idx_table, &in_key_bytes, &in_val_bytes)?;
                }

                // Pruning must see every selected link in this layer. Otherwise
                // paths through the new vertex's not-yet-written neighbours are
                // invisible and a feasible insertion can be rejected.
                let mut kept_links = 0usize;
                for (neighbour, _) in neighbours.iter() {
                    // shrink links if necessary
                    let mut target_self_key =
                        Vec::with_capacity(orig_table.index_key_len() * 2 + 5);
                    target_self_key.push(DataValue::from(current_level));
                    for _ in 0..2 {
                        target_self_key.extend_from_slice(&neighbour.0);
                        target_self_key.push(DataValue::from(neighbour.1 as i64));
                        target_self_key.push(DataValue::from(neighbour.2 as i64));
                    }
                    let target_self_key_bytes =
                        idx_table.encode_key_for_store(&target_self_key, Default::default())?;
                    let target_self_val_bytes = match self.idx_get(idx_table, &target_self_key_bytes)? {
                        Some(bytes) => bytes,
                        None => bail!("Indexed vector not found, this signifies a bug in the index implementation"),
                    };
                    let mut target_self_val =
                        try_decode_val_only(&target_self_key_bytes, &target_self_val_bytes)?;
                    let mut target_degree = target_self_val
                        .first()
                        .and_then(DataValue::get_float)
                        .ok_or_else(|| {
                        miette!("corrupt HNSW self-row: missing numeric degree")
                    })? as usize
                        + 1;
                    if target_degree > m_max {
                        // shrink links
                        let pre_shrink = pre_shrinks
                            .as_ref()
                            .and_then(|map| map.get(&(current_level, neighbour.clone())));
                        let skip_rescan = no_concurrent_mutations
                            && touched_by_remove.is_none_or(|s| !s.contains(neighbour));
                        let (degree, kept) = self.hnsw_shrink_neighbour(
                            neighbour,
                            &inserted_key,
                            m_max,
                            current_level,
                            manifest,
                            idx_table,
                            orig_table,
                            vec_cache,
                            pre_shrink,
                            skip_rescan,
                        )?;
                        target_degree = degree;
                        kept_links += usize::from(kept);
                    } else {
                        kept_links += 1;
                    }
                    // update degree
                    target_self_val[0] = DataValue::from(target_degree as f64);
                    let target_self_val_bytes_new = idx_table
                        .encode_val_only_for_store(&target_self_val, Default::default())?;
                    self.idx_put(
                        idx_table,
                        &target_self_key_bytes,
                        &target_self_val_bytes_new,
                    )?;
                }
                // Orphan guard (0.19.2): if every neighbour declined or pruned its
                // link back, nothing points at the new vertex on this layer and
                // no search can reach it. Give the nearest neighbour that can take
                // it the link back, keeping that neighbour's degree within m.
                if kept_links == 0 && !neighbours.is_empty() {
                    let mut by_distance: Vec<_> = neighbours
                        .iter()
                        .map(|(k, Reverse(OrderedFloat(d)))| (k.clone(), *d))
                        .collect();
                    by_distance.sort_by(|a, b| {
                        OrderedFloat(a.1)
                            .cmp(&OrderedFloat(b.1))
                            .then_with(|| a.0.cmp(&b.0))
                    });
                    self.hnsw_restore_in_link(
                        &inserted_key,
                        &by_distance,
                        current_level,
                        m_max,
                        idx_table,
                        false,
                    )?;
                }
            }
        } else {
            // This is the first vector in the index.
            let level = manifest.get_random_level();
            self.hnsw_put_fresh_at_levels(
                hash.as_ref(),
                tuple_key,
                idx,
                subidx,
                orig_table,
                idx_table,
                level,
                0,
            )?;
        }
        Ok(())
    }
    #[allow(clippy::too_many_arguments)]
    fn hnsw_shrink_neighbour(
        &mut self,
        target_key: &CompoundKey,
        inserted: &CompoundKey,
        m: usize,
        level: i64,
        manifest: &HnswIndexManifest,
        idx_table: &RelationHandle,
        orig_table: &RelationHandle,
        vec_cache: &mut VectorCache<'_, '_>,
        pre_shrink: Option<&PrecomputedShrink>,
        skip_rescan: bool,
    ) -> Result<(usize, bool)> {
        let _shrink = timer(Counter::HnswShrink, Counter::HnswShrinkNs);
        // Uncontended fast path: when zero concurrent commits touched this
        // relation since `pre_seq` and `target_key` was not touched by removal,
        // its active neighbour set is guaranteed identical to
        // `pre.expected_existing ∪ {inserted}`. Re-verify the 2-hop witness
        // edge live via a single point get (catching any earlier shrink in this
        // same insertion) and demote `dropped_v` directly without rescanning
        // `target_key`'s prefix.
        if skip_rescan {
            if let Some(pre) = pre_shrink {
                if pre.expected_existing.len() == m {
                    if let Some((dropped_v, witness_u)) = &pre.fast_drop {
                        if dropped_v != inserted
                            && self.repair_edge_is_live_fast(
                                idx_table, level, witness_u, dropped_v,
                            )?
                        {
                            let mut old_key =
                                Vec::with_capacity(orig_table.index_key_len() * 2 + 5);
                            old_key.push(DataValue::from(level));
                            old_key.extend_from_slice(&target_key.0);
                            old_key.push(DataValue::from(target_key.1 as i64));
                            old_key.push(DataValue::from(target_key.2 as i64));
                            old_key.extend_from_slice(&dropped_v.0);
                            old_key.push(DataValue::from(dropped_v.1 as i64));
                            old_key.push(DataValue::from(dropped_v.2 as i64));
                            let old_key_bytes =
                                idx_table.encode_key_for_store(&old_key, Default::default())?;
                            if let Some(old_existing_bytes) =
                                self.idx_get(idx_table, &old_key_bytes)?
                            {
                                let (old_dist, is_deleted) =
                                    match hnsw_edge_dist_and_deleted_fast(&old_existing_bytes) {
                                        Some(pair) => pair,
                                        None => {
                                            let decoded = try_decode_val_only(
                                                &old_key_bytes,
                                                &old_existing_bytes,
                                            )?;
                                            let d = decoded[0].get_float().ok_or_else(|| {
                                                miette!("corrupt HNSW edge row: missing distance")
                                            })?;
                                            let del = decoded
                                                .get(2)
                                                .and_then(DataValue::get_bool)
                                                .ok_or_else(|| {
                                                    miette!(
                                                        "corrupt HNSW edge row: missing deletion marker"
                                                    )
                                                })?;
                                            (d, del)
                                        }
                                    };
                                if is_deleted {
                                    self.idx_del(idx_table, &old_key_bytes)?;
                                } else {
                                    let old_val = vec![
                                        DataValue::from(old_dist),
                                        DataValue::Null,
                                        DataValue::from(true),
                                    ];
                                    let old_val_bytes = idx_table.encode_val_only_for_store(
                                        &old_val,
                                        Default::default(),
                                    )?;
                                    self.idx_put(idx_table, &old_key_bytes, &old_val_bytes)?;
                                }
                                count(Counter::HnswShrinkFast, 1);
                                return Ok((m, true));
                            }
                        }
                    }
                }
            }
        }
        let mut candidates = PriorityQueue::new();
        for (neighbour_key, neighbour_dist) in
            self.hnsw_get_neighbours(target_key, level, idx_table, false)?
        {
            candidates.push(neighbour_key, OrderedFloat(neighbour_dist));
        }
        // Check whether a precomputed shrink (computed outside `tt_commit_lock`)
        // matches `target_key`'s exact current active neighbour set.
        let matched_pre = pre_shrink.filter(|pre| {
            if candidates.get(inserted).is_none() || candidates.len() != pre.expected_existing.len() + 1 {
                return false;
            }
            let mut cur_existing: Vec<&CompoundKey> = candidates
                .iter()
                .map(|(k, _)| k)
                .filter(|k| *k != inserted)
                .collect();
            cur_existing.sort();
            cur_existing
                .iter()
                .zip(&pre.expected_existing)
                .all(|(a, b)| *a == b)
        });
        let fast_new_candidates = if let Some(pre) = matched_pre {
            if candidates.len() == m + 1 {
                if let Some((dropped_v, witness_u)) = &pre.fast_drop {
                    if dropped_v != inserted
                        && candidates.get(dropped_v).is_some()
                        && candidates.get(witness_u).is_some()
                        && self.repair_edge_is_live_fast(idx_table, level, witness_u, dropped_v)?
                    {
                        let mut kept = PriorityQueue::with_capacity(m);
                        for (k, d) in candidates.iter() {
                            if k != dropped_v {
                                kept.push(k.clone(), Reverse(*d));
                            }
                        }
                        Some(kept)
                    } else {
                        None
                    }
                } else {
                    None
                }
            } else {
                None
            }
        } else {
            None
        };
        let new_candidates = if let Some(fast) = fast_new_candidates {
            count(Counter::HnswShrinkFast, 1);
            fast
        } else {
            let heuristic = if let Some(pre) = matched_pre {
                let mut pq = PriorityQueue::with_capacity(pre.heuristic.len());
                for (k, d) in &pre.heuristic {
                    pq.push(k.clone(), Reverse(OrderedFloat(*d)));
                }
                pq
            } else {
                vec_cache.ensure_key(target_key, orig_table, self)?;
                let vec = vec_cache.get_key(target_key).clone();
                self.hnsw_select_neighbours_heuristic(
                    &vec,
                    &candidates,
                    m,
                    level,
                    manifest,
                    idx_table,
                    orig_table,
                    vec_cache,
                )?
            };
            let preserved = {
                let _t = timer(Counter::HnswPathProof, Counter::HnswPathProofNs);
                self.hnsw_preserve_pruned_paths(
                    target_key,
                    level,
                    idx_table,
                    &candidates,
                    &heuristic,
                    m,
                    Some(inserted),
                    false,
                )
            };
            match preserved {
                Ok(preserved) => preserved,
                // Path-preserving pruning is read-only and fails before any write,
                // so falling back to the heuristic selection (the pre-0.19 shrink)
                // starts from an untouched graph. Never fail the write for it.
                Err(err) => match repair::repair_limit_reason(&err) {
                    Some(reason) => {
                        repair::emit_repair_fallback(&orig_table.name, "insertion", level, reason);
                        let inserted_present = candidates.get(inserted).is_some();
                        if inserted_present && candidates.len() - 1 <= m {
                            // Keep every existing edge of the neighbour and decline only
                            // its new link to the inserted vertex: no existing row loses
                            // a path. The inserted vertex keeps its own outgoing links
                            // and any incoming links its other neighbours accepted.
                            let mut keep = PriorityQueue::new();
                            for (key, dist) in candidates.iter() {
                                if key != inserted {
                                    keep.push(key.clone(), Reverse(*dist));
                                }
                            }
                            keep
                        } else {
                            self.hnsw_protect_sole_in_edges(
                                target_key,
                                level,
                                idx_table,
                                &candidates,
                                heuristic,
                                false,
                            )?
                        }
                    }
                    None => return Err(err),
                },
            }
        };
        let mut old_candidate_set = FxHashSet::default();
        for (old, _) in &candidates {
            old_candidate_set.insert(old.clone());
        }
        let mut new_candidate_set = FxHashSet::default();
        for (new, _) in &new_candidates {
            new_candidate_set.insert(new.clone());
        }
        let new_degree = new_candidates.len();
        let kept_inserted = new_candidate_set.contains(inserted);
        for (new, Reverse(OrderedFloat(new_dist))) in new_candidates {
            if !old_candidate_set.contains(&new) {
                let mut new_key = Vec::with_capacity(orig_table.index_key_len() * 2 + 5);
                let new_val = vec![
                    DataValue::from(new_dist),
                    DataValue::Null,
                    DataValue::from(false),
                ];
                new_key.push(DataValue::from(level));
                new_key.extend_from_slice(&target_key.0);
                new_key.push(DataValue::from(target_key.1 as i64));
                new_key.push(DataValue::from(target_key.2 as i64));
                new_key.extend_from_slice(&new.0);
                new_key.push(DataValue::from(new.1 as i64));
                new_key.push(DataValue::from(new.2 as i64));
                let new_key_bytes = idx_table.encode_key_for_store(&new_key, Default::default())?;
                let new_val_bytes =
                    idx_table.encode_val_only_for_store(&new_val, Default::default())?;
                self.idx_put(idx_table, &new_key_bytes, &new_val_bytes)?;
            }
        }
        for (old, OrderedFloat(old_dist)) in candidates {
            if !new_candidate_set.contains(&old) {
                let mut old_key = Vec::with_capacity(orig_table.index_key_len() * 2 + 5);
                old_key.push(DataValue::from(level));
                old_key.extend_from_slice(&target_key.0);
                old_key.push(DataValue::from(target_key.1 as i64));
                old_key.push(DataValue::from(target_key.2 as i64));
                old_key.extend_from_slice(&old.0);
                old_key.push(DataValue::from(old.1 as i64));
                old_key.push(DataValue::from(old.2 as i64));
                let old_key_bytes = idx_table.encode_key_for_store(&old_key, Default::default())?;
                let old_existing_val = match self.idx_get(idx_table, &old_key_bytes)? {
                    Some(bytes) => bytes,
                    None => {
                        bail!("Indexed vector not found, this signifies a bug in the index implementation")
                    }
                };
                let old_existing_val = try_decode_val_only(&old_key_bytes, &old_existing_val)?;
                let is_deleted = old_existing_val
                    .get(2)
                    .and_then(DataValue::get_bool)
                    .ok_or_else(|| miette!("corrupt HNSW edge row: missing deletion marker"))?;
                if is_deleted {
                    self.idx_del(idx_table, &old_key_bytes)?;
                } else {
                    let old_val = vec![
                        DataValue::from(old_dist),
                        DataValue::Null,
                        DataValue::from(true),
                    ];
                    let old_val_bytes =
                        idx_table.encode_val_only_for_store(&old_val, Default::default())?;
                    self.idx_put(idx_table, &old_key_bytes, &old_val_bytes)?;
                }
            }
        }

        Ok((new_degree, kept_inserted))
    }
    fn hnsw_select_neighbours_heuristic(
        &self,
        q: &Vector,
        found: &PriorityQueue<CompoundKey, OrderedFloat<f64>>,
        m: usize,
        level: i64,
        manifest: &HnswIndexManifest,
        idx_table: &RelationHandle,
        orig_table: &RelationHandle,
        vec_cache: &mut VectorCache<'_, '_>,
    ) -> Result<PriorityQueue<CompoundKey, Reverse<OrderedFloat<f64>>>> {
        let _select = timer(Counter::HnswSelect, Counter::HnswSelectNs);
        let mut candidates = PriorityQueue::new();
        // Simple non-heuristic selection
        // let mut temp = found.clone();
        // while temp.len() > m {
        //     temp.pop();
        // }
        // for (item, dist) in temp.iter() {
        //     candidates.push(item.clone(), Reverse(*dist));
        // }
        // return Ok(candidates);
        // End of simple non-heuristic selection

        let mut ret: PriorityQueue<CompoundKey, Reverse<OrderedFloat<_>>> = PriorityQueue::new();
        let mut discarded: PriorityQueue<_, Reverse<OrderedFloat<_>>> = PriorityQueue::new();
        let found_keys: Vec<CompoundKey> = found.iter().map(|(item, _)| item.clone()).collect();
        vec_cache.ensure_keys(&found_keys, orig_table, self)?;
        for (item, dist) in found.iter() {
            // Add to candidates
            candidates.push(item.clone(), Reverse(*dist));
        }
        if manifest.extend_candidates {
            for (item, _) in found.iter() {
                // Extend by neighbours
                for (neighbour_key, _) in self.hnsw_get_neighbours(item, level, idx_table, false)? {
                    vec_cache.ensure_key(&neighbour_key, orig_table, self)?;
                    let dist = vec_cache.v_dist(q, &neighbour_key);
                    candidates.push(
                        (neighbour_key.0, neighbour_key.1, neighbour_key.2),
                        Reverse(OrderedFloat(dist)),
                    );
                }
            }
        }
        // Pre-resolve candidate vector references and cached squared norms once
        // outside the O(m^2) loop so pairwise comparisons do zero hash lookups
        // and zero redundant norm scans.
        let mut ordered: Vec<(CompoundKey, f64, &Vector, f64)> =
            Vec::with_capacity(candidates.len());
        while let Some((cand_key, Reverse(OrderedFloat(cand_dist_to_q)))) = candidates.pop() {
            let v = vec_cache.get_key(&cand_key);
            let norm_sq = vec_cache.vec_norm_sq(v);
            ordered.push((cand_key, cand_dist_to_q, v, norm_sq));
        }
        let mut selected: Vec<(&Vector, f64)> = Vec::with_capacity(m);
        for (cand_key, cand_dist_to_q, cand_v, cand_norm) in ordered {
            if ret.len() >= m {
                break;
            }
            let mut should_add = true;
            for &(existing_v, existing_norm) in &selected {
                let dist_to_existing =
                    vec_cache.dist_with_both_norms(existing_v, existing_norm, cand_v, cand_norm);
                if distance_is_closer(dist_to_existing, cand_dist_to_q) {
                    should_add = false;
                    break;
                }
            }
            if should_add {
                selected.push((cand_v, cand_norm));
                ret.push(cand_key, Reverse(OrderedFloat(cand_dist_to_q)));
            } else if manifest.keep_pruned_connections {
                discarded.push(cand_key, Reverse(OrderedFloat(cand_dist_to_q)));
            }
        }
        if manifest.keep_pruned_connections {
            while !discarded.is_empty() && ret.len() < m {
                let (nearest_triple, Reverse(OrderedFloat(nearest_dist))) =
                    discarded.pop().unwrap();
                ret.push(nearest_triple, Reverse(OrderedFloat(nearest_dist)));
            }
        }
        Ok(ret)
    }
    fn hnsw_search_level(
        &self,
        q: &Vector,
        ef: usize,
        cur_level: i64,
        orig_table: &RelationHandle,
        idx_table: &RelationHandle,
        found_nn: &mut PriorityQueue<CompoundKey, OrderedFloat<f64>>,
        vec_cache: &mut VectorCache<'_, '_>,
    ) -> Result<()> {
        let _search = timer(Counter::HnswSearch, Counter::HnswSearchNs);
        let q_norm_sq = vec_cache.vec_norm_sq(q);
        let mut visited: FxHashSet<CompoundKey> = FxHashSet::default();
        // min queue
        let mut candidates: PriorityQueue<CompoundKey, Reverse<OrderedFloat<f64>>> =
            PriorityQueue::new();

        for item in found_nn.iter() {
            visited.insert(item.0.clone());
            candidates.push(item.0.clone(), Reverse(*item.1));
        }

        while let Some((candidate, Reverse(OrderedFloat(candidate_dist)))) = candidates.pop() {
            let (_, OrderedFloat(furthest_dist)) = found_nn.peek().unwrap();
            if distance_is_farther(candidate_dist, *furthest_dist) {
                break;
            }
            // Fetch all unvisited neighbours' vectors in one batched read
            // (mnestic fork): on the snapshot read path this is one RocksDB
            // MultiGet instead of a serial point get per neighbour.
            let unvisited =
                self.hnsw_get_unvisited_neighbours(&candidate, cur_level, idx_table, &visited)?;
            vec_cache.ensure_keys(&unvisited, orig_table, self)?;
            for neighbour_key in unvisited {
                if visited.contains(&neighbour_key) {
                    continue;
                }
                let neighbour_dist = vec_cache.v_dist_with_norm(q, q_norm_sq, &neighbour_key);
                let (_, OrderedFloat(candidate_furthest_dist)) = found_nn.peek().unwrap();
                if found_nn.len() < ef
                    || distance_is_closer(neighbour_dist, *candidate_furthest_dist)
                {
                    candidates.push(neighbour_key.clone(), Reverse(OrderedFloat(neighbour_dist)));
                    found_nn.push(neighbour_key.clone(), OrderedFloat(neighbour_dist));
                    if found_nn.len() > ef {
                        found_nn.pop();
                    }
                }
                visited.insert(neighbour_key);
            }
        }

        Ok(())
    }

    /// Discover the topmost entry point in a layout v2 HNSW index using a single
    /// raw range scan over `[RelId, i64::MIN]..[RelId, 1)`.
    pub(super) fn hnsw_find_entry_point_v2(
        &self,
        orig_table: &RelationHandle,
        idx_table: &RelationHandle,
    ) -> Result<Option<(i64, Vec<u8>, u16, CompoundKey)>> {
        let (lower, upper) = layout_v2::encode_out_range_bounds(idx_table.id);
        let key_len = orig_table.index_key_len();
        let mut found: Option<(i64, Vec<u8>, u16, CompoundKey)> = None;
        self.idx_range_visit(idx_table, &lower, &upper, &mut |k, v| {
            let (layer, raw_ck) = layout_v2::split_out_key(k)?;
            let _ = layout_v2::V2VertexRecord::decode(v)?;
            let ck = layout_v2::decode_compound_key(raw_ck, key_len)?;
            let (reencoded, tuple_key_len) = layout_v2::encode_compound_key(&ck)?;
            found = Some((layer, reencoded, tuple_key_len, ck));
            Ok(false)
        })?;
        Ok(found)
    }

    /// Layout v2 beam search on `cur_level`: operates directly on raw encoded
    /// `CompoundKey` bytes (`visited: FxHashSet<Vec<u8>>`), reads each expanded
    /// vertex's packed `OUT` record in 1 point `idx_get`, and batch-fetches
    /// unvisited neighbour vectors via `VectorCache::ensure_raw_keys` without
    /// decoding `DataValue` keys on the hot path.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn hnsw_search_level_v2(
        &self,
        q: &Vector,
        ef: usize,
        cur_level: i64,
        orig_table: &RelationHandle,
        idx_table: &RelationHandle,
        found_nn: &mut PriorityQueue<(Vec<u8>, u16), OrderedFloat<f64>>,
        vec_cache: &mut VectorCache<'_, '_>,
        suppressed_base_keys: Option<&FxHashSet<Vec<u8>>>,
        seed_suppressed: Option<Vec<u8>>,
    ) -> Result<()> {
        let _search = timer(Counter::HnswSearch, Counter::HnswSearchNs);
        let q_norm_sq = vec_cache.vec_norm_sq(q);
        let mut visited: FxHashSet<Vec<u8>> = FxHashSet::default();
        let mut candidates: PriorityQueue<Vec<u8>, Reverse<OrderedFloat<f64>>> =
            PriorityQueue::new();
        let mut suppressed_expand: std::collections::VecDeque<Vec<u8>> =
            std::collections::VecDeque::new();

        for ((item, _tlen), dist) in found_nn.iter() {
            visited.insert(item.clone());
            candidates.push(item.clone(), Reverse(*dist));
        }
        if let Some(ep) = seed_suppressed {
            if visited.insert(ep.clone()) {
                suppressed_expand.push_back(ep);
            }
        }

        let mut unvisited: Vec<(Vec<u8>, u16)> = Vec::new();
        loop {
            let candidate = if let Some(supp) = suppressed_expand.pop_front() {
                supp
            } else if let Some((candidate, Reverse(OrderedFloat(candidate_dist)))) = candidates.pop()
            {
                if found_nn.len() >= ef {
                    if let Some((_, OrderedFloat(furthest_dist))) = found_nn.peek() {
                        if distance_is_farther(candidate_dist, *furthest_dist) {
                            break;
                        }
                    }
                }
                candidate
            } else {
                break;
            };

            count(Counter::HnswAdjScan, 1);
            let out_key = layout_v2::encode_out_key_raw(idx_table.id, cur_level, &candidate);
            let Some(val_bytes) = self.idx_get(idx_table, &out_key)? else {
                bail!(
                    "corrupt HNSW v2 index: missing OUT record on layer {}",
                    cur_level
                );
            };
            let record = layout_v2::V2VertexRecord::decode(&val_bytes)?;
            unvisited.clear();
            for entry in record.entries {
                if visited.contains(entry.key_bytes.as_slice()) {
                    continue;
                }
                let is_suppressed = suppressed_base_keys.is_some_and(|s| {
                    s.contains(&entry.key_bytes[..entry.tuple_key_len as usize])
                });
                if is_suppressed {
                    if visited.insert(entry.key_bytes.clone()) {
                        suppressed_expand.push_back(entry.key_bytes);
                    }
                } else {
                    unvisited.push((entry.key_bytes, entry.tuple_key_len));
                }
            }
            if unvisited.is_empty() {
                continue;
            }
            vec_cache.ensure_raw_keys(&unvisited, orig_table, self)?;
            for (nb_bytes, nb_tlen) in unvisited.drain(..) {
                if !visited.insert(nb_bytes.clone()) {
                    continue;
                }
                let neighbour_dist = vec_cache.v_dist_raw_with_norm(q, q_norm_sq, &nb_bytes);
                let should_insert = found_nn.len() < ef
                    || found_nn
                        .peek()
                        .is_none_or(|(_, OrderedFloat(f))| distance_is_closer(neighbour_dist, *f));
                if should_insert {
                    candidates.push(nb_bytes.clone(), Reverse(OrderedFloat(neighbour_dist)));
                    found_nn.push((nb_bytes, nb_tlen), OrderedFloat(neighbour_dist));
                    if found_nn.len() > ef {
                        found_nn.pop();
                    }
                }
            }
        }

        Ok(())
    }

    /// Fast neighbour-key scan for `hnsw_search_level` (E6): scans raw KV
    /// entries, validates the exact 42-byte MessagePack layout of standard HNSW
    /// edge values (`[Num(Float(_)), Null, Bool(is_deleted)]`) without
    /// allocating, and filters self-edges and already-visited neighbours inline.
    /// Any row that does not match the exact edge layout (self-rows carrying a
    /// vector hash, or any corrupt/truncated/colliding blob) falls back to
    /// `try_decode_val_only` so corruption errors remain unchanged.
    fn hnsw_get_unvisited_neighbours(
        &self,
        cand_key: &CompoundKey,
        level: i64,
        idx_handle: &RelationHandle,
        visited: &FxHashSet<CompoundKey>,
    ) -> Result<Vec<CompoundKey>> {
        let key_len = cand_key.0.len();
        let key_arity = 2 * key_len + 5;
        let mut start_tuple = Vec::with_capacity(key_len + 3);
        start_tuple.push(DataValue::from(level));
        start_tuple.extend_from_slice(&cand_key.0);
        start_tuple.push(DataValue::from(cand_key.1 as i64));
        start_tuple.push(DataValue::from(cand_key.2 as i64));

        count(Counter::HnswAdjScan, 1);
        let mut out = Vec::new();
        idx_handle.scan_prefix_raw_visit(self, &start_tuple, &mut |kvec, suffix, vvec| {
            let is_deleted = match hnsw_edge_is_deleted_fast(vvec) {
                Some(b) => b,
                None => {
                    let vals = try_decode_val_only(kvec, vvec)?;
                    if vals.len() < 3 {
                        bail!(
                            "corrupt HNSW edge row: expected at least {} fields, got {}",
                            2 * key_len + 8,
                            key_arity + vals.len()
                        );
                    }
                    vals[2].get_bool().ok_or_else(|| {
                        miette!("corrupt HNSW edge row: deletion marker is not boolean")
                    })?
                }
            };
            if is_deleted {
                count(Counter::HnswAdjIgnored, 1);
                return Ok(true);
            }
            let neighbour_key = decode_edge_destination(suffix, key_len)?;
            if neighbour_key == *cand_key {
                return Ok(true);
            }
            if !visited.contains(&neighbour_key) {
                out.push(neighbour_key);
            }
            Ok(true)
        })?;
        Ok(out)
    }
    fn hnsw_get_neighbours<'b>(
        &'b self,
        cand_key: &'b CompoundKey,
        level: i64,
        idx_handle: &RelationHandle,
        include_deleted: bool,
    ) -> Result<impl Iterator<Item = (CompoundKey, f64)> + 'b> {
        let key_len = cand_key.0.len();
        let key_arity = 2 * key_len + 5;
        let mut start_tuple = Vec::with_capacity(key_len + 3);
        start_tuple.push(DataValue::from(level));
        start_tuple.extend_from_slice(&cand_key.0);
        start_tuple.push(DataValue::from(cand_key.1 as i64));
        start_tuple.push(DataValue::from(cand_key.2 as i64));
        count(Counter::HnswAdjScan, 1);
        let mut neighbours = Vec::new();
        idx_handle.scan_prefix_raw_visit(self, &start_tuple, &mut |kvec, suffix, vvec| {
            let (distance, is_deleted) = match hnsw_edge_dist_and_deleted_fast(vvec) {
                Some(pair) => pair,
                None => {
                    let vals = try_decode_val_only(kvec, vvec)?;
                    if vals.len() < 3 {
                        bail!(
                            "corrupt HNSW edge row: expected at least {} fields, got {}",
                            2 * key_len + 8,
                            key_arity + vals.len()
                        );
                    }
                    let distance = vals[0]
                        .get_float()
                        .ok_or_else(|| miette!("corrupt HNSW edge row: distance is not numeric"))?;
                    let is_deleted = vals[2].get_bool().ok_or_else(|| {
                        miette!("corrupt HNSW edge row: deletion marker is not boolean")
                    })?;
                    (distance, is_deleted)
                }
            };
            if !include_deleted && is_deleted {
                count(Counter::HnswAdjIgnored, 1);
                return Ok(true);
            }
            let neighbour_key = decode_edge_destination(suffix, key_len)?;
            if neighbour_key != *cand_key {
                neighbours.push((neighbour_key, distance));
            }
            Ok(true)
        })?;
        Ok(neighbours.into_iter())
    }
    fn hnsw_put_fresh_at_levels(
        &mut self,
        hash: &[u8],
        tuple: &[DataValue],
        idx: usize,
        subidx: i32,
        orig_table: &RelationHandle,
        idx_table: &RelationHandle,
        bottom_level: i64,
        top_level: i64,
    ) -> Result<()> {
        let mut target_key = vec![DataValue::Null];
        let mut canary_key = vec![DataValue::from(1)];
        for _ in 0..2 {
            for i in 0..orig_table.index_key_len() {
                target_key.push(tuple.get(i).unwrap().clone());
                canary_key.push(DataValue::Null);
            }
            target_key.push(DataValue::from(idx as i64));
            target_key.push(DataValue::from(subidx as i64));
            canary_key.push(DataValue::Null);
            canary_key.push(DataValue::Null);
        }
        let target_value = [
            DataValue::from(0.0),
            DataValue::Bytes(hash.to_vec()),
            DataValue::from(false),
        ];
        let target_key_bytes = idx_table.encode_key_for_store(&target_key, Default::default())?;

        // canary value is for conflict detection: prevent the scenario of disconnected graphs at all levels
        let canary_value = [
            DataValue::from(bottom_level),
            DataValue::Bytes(target_key_bytes),
            DataValue::from(false),
        ];
        let canary_key_bytes = idx_table.encode_key_for_store(&canary_key, Default::default())?;
        let canary_value_bytes =
            idx_table.encode_val_only_for_store(&canary_value, Default::default())?;
        self.idx_put(idx_table, &canary_key_bytes, &canary_value_bytes)?;

        for cur_level in bottom_level..=top_level {
            target_key[0] = DataValue::from(cur_level);
            let key = idx_table.encode_key_for_store(&target_key, Default::default())?;
            let val = idx_table.encode_val_only_for_store(&target_value, Default::default())?;
            self.idx_put(idx_table, &key, &val)?;
        }
        Ok(())
    }
    pub(crate) fn hnsw_put(
        &mut self,
        manifest: &HnswIndexManifest,
        orig_table: &RelationHandle,
        idx_table: &RelationHandle,
        filter: Option<&Vec<Bytecode>>,
        stack: &mut Vec<DataValue>,
        tuple: &[DataValue],
    ) -> Result<bool> {
        // Steady-state path (single upsert): a fresh per-call cache, because a
        // batch can update a vector that is also some other row's neighbour, and
        // a cache shared across the batch could then serve a stale vector.
        let mut vec_cache = VectorCache::new(manifest.distance);
        self.hnsw_put_with_cache(
            manifest,
            orig_table,
            idx_table,
            filter,
            stack,
            tuple,
            &mut vec_cache,
        )
    }

    pub(crate) fn hnsw_put_with_cache(
        &mut self,
        manifest: &HnswIndexManifest,
        orig_table: &RelationHandle,
        idx_table: &RelationHandle,
        filter: Option<&Vec<Bytecode>>,
        stack: &mut Vec<DataValue>,
        tuple: &[DataValue],
        vec_cache: &mut VectorCache<'_, '_>,
    ) -> Result<bool> {
        self.hnsw_put_with_cache_and_presearch(
            manifest, orig_table, idx_table, filter, stack, tuple, vec_cache, None, false, None,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn hnsw_put_with_cache_and_presearch(
        &mut self,
        manifest: &HnswIndexManifest,
        orig_table: &RelationHandle,
        idx_table: &RelationHandle,
        filter: Option<&Vec<Bytecode>>,
        stack: &mut Vec<DataValue>,
        tuple: &[DataValue],
        vec_cache: &mut VectorCache<'_, '_>,
        presearch: Option<&mut BTreeMap<(usize, i32), HnswPresearch>>,
        no_concurrent_mutations: bool,
        touched_by_remove: Option<&FxHashSet<CompoundKey>>,
    ) -> Result<bool> {
        self.hnsw_mutations_incomplete += 1;
        let result = self.hnsw_put_inner(
            manifest,
            orig_table,
            idx_table,
            filter,
            stack,
            tuple,
            vec_cache,
            presearch,
            no_concurrent_mutations,
            touched_by_remove,
        );
        if result.is_ok() {
            self.hnsw_mutations_incomplete -= 1;
        }
        result
    }

    pub(crate) fn hnsw_remove_with_cache(
        &mut self,
        manifest: &HnswIndexManifest,
        orig_table: &RelationHandle,
        idx_table: &RelationHandle,
        tuple: &[DataValue],
        vec_cache: &mut VectorCache<'_, '_>,
    ) -> Result<()> {
        self.hnsw_remove_with_cache_and_pre(
            manifest, orig_table, idx_table, tuple, vec_cache, None, false, None,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn hnsw_remove_with_cache_and_pre(
        &mut self,
        manifest: &HnswIndexManifest,
        orig_table: &RelationHandle,
        idx_table: &RelationHandle,
        tuple: &[DataValue],
        vec_cache: &mut VectorCache<'_, '_>,
        pre_removals: Option<&BTreeMap<(usize, i32), Vec<PrecomputedLayerRemoval>>>,
        no_concurrent_mutations: bool,
        touched_neighbours: Option<&mut FxHashSet<CompoundKey>>,
    ) -> Result<()> {
        self.hnsw_mutations_incomplete += 1;
        let result = self.hnsw_remove_except(
            manifest,
            orig_table,
            idx_table,
            tuple,
            &FxHashSet::default(),
            vec_cache,
            pre_removals,
            no_concurrent_mutations,
            touched_neighbours,
        );
        if result.is_ok() {
            self.hnsw_mutations_incomplete -= 1;
        }
        result
    }

    /// Bulk-build an HNSW index over `tuples` (mnestic fork). The graph is
    /// constructed entirely in flat, integer-indexed memory (vector slab +
    /// per-node adjacency — see `hnsw_build.rs`), optionally with parallel
    /// insertion, then serialised into the index relation's tuple format in
    /// one pass. Produces the same row layout as the incremental path
    /// (`hnsw_put_vector`): per-level self rows carrying degree + vector hash,
    /// directed edge rows carrying distances, and the entry-point canary.
    pub(crate) fn hnsw_build_index(
        &mut self,
        manifest: &HnswIndexManifest,
        orig_table: &RelationHandle,
        idx_table: &RelationHandle,
        filter: Option<&Vec<Bytecode>>,
        tuples: &[Tuple],
    ) -> Result<()> {
        use crate::runtime::hnsw_build::{build_threads, FlatHnswBuilder, NodeMeta};

        let key_len = orig_table.index_key_len();
        let mut builder = FlatHnswBuilder::new(manifest);
        let mut stack = vec![];
        for tuple in tuples {
            if let Some(code) = filter {
                if !eval_bytecode_pred(code, tuple, &mut stack, Default::default())? {
                    continue;
                }
            }
            for idx in &manifest.vec_fields {
                let val = tuple.get(*idx).unwrap();
                if let DataValue::Vec(v) = val {
                    builder.add_node(
                        NodeMeta {
                            key: tuple[..key_len].to_vec(),
                            field_idx: *idx,
                            sub_idx: -1,
                            hash: v.get_hash().as_ref().to_vec(),
                        },
                        v,
                    )?;
                } else if let DataValue::List(l) = val {
                    for (sidx, v) in l.iter().enumerate() {
                        if let DataValue::Vec(v) = v {
                            builder.add_node(
                                NodeMeta {
                                    key: tuple[..key_len].to_vec(),
                                    field_idx: *idx,
                                    sub_idx: sidx as i32,
                                    hash: v.get_hash().as_ref().to_vec(),
                                },
                                v,
                            )?;
                        }
                    }
                }
            }
        }
        if builder.is_empty() {
            return Ok(());
        }
        let build_start = std::time::Instant::now();
        let graph = builder.build(manifest, build_threads());
        let insert_elapsed = build_start.elapsed();

        if manifest.is_layout_v2()? {
            let encoded: Vec<(Vec<u8>, u16)> = graph
                .metas
                .iter()
                .map(|m| layout_v2::encode_compound_key(&(m.key.clone(), m.field_idx, m.sub_idx)))
                .collect::<Result<Vec<_>>>()?;

            for (i, meta) in graph.metas.iter().enumerate() {
                let vec_hash: [u8; 32] = meta.hash.as_slice().try_into().map_err(|_| {
                    miette!("corrupt HNSW vector hash length {}", meta.hash.len())
                })?;
                let (ref src_bytes, _) = encoded[i];
                for (d, list) in graph.towers[i].iter().enumerate() {
                    let level = -(d as i64);
                    let mut entries = Vec::with_capacity(list.len());
                    for &(nb, dist) in list {
                        let (ref nb_bytes, nb_tlen) = encoded[nb as usize];
                        entries.push(layout_v2::V2NeighbourEntry {
                            dist,
                            tuple_key_len: nb_tlen,
                            key_bytes: nb_bytes.clone(),
                        });
                        let rev_key =
                            layout_v2::encode_rev_key_raw(idx_table.id, level, nb_bytes, src_bytes);
                        self.idx_put(idx_table, &rev_key, &[])?;
                    }
                    let mut rec = layout_v2::V2VertexRecord {
                        flags: 0,
                        diverse_prefix: 0,
                        vec_hash,
                        entries,
                    };
                    rec.sort_entries();
                    let out_key = layout_v2::encode_out_key_raw(idx_table.id, level, src_bytes);
                    let out_val = rec.encode()?;
                    self.idx_put(idx_table, &out_key, &out_val)?;
                }
            }
            if let Some((ep, ep_top)) = graph.entry {
                let canary = layout_v2::V2CanaryRecord {
                    top_level: ep_top,
                    ep_key_bytes: encoded[ep as usize].0.clone(),
                };
                let canary_key = layout_v2::encode_canary_key(idx_table.id);
                let canary_val = canary.encode()?;
                self.idx_put(idx_table, &canary_key, &canary_val)?;
            }
            if std::env::var_os("MNESTIC_BUILD_PROFILE").is_some() {
                eprintln!(
                    "hnsw v2 bulk build: {} nodes, graph {:?}, serialise {:?}",
                    graph.metas.len(),
                    insert_elapsed,
                    build_start.elapsed() - insert_elapsed
                );
            }
            return Ok(());
        }

        // Serialise: per node × level, one self row + one row per out-edge.
        let mut key_buf: Vec<DataValue> = Vec::with_capacity(2 * key_len + 5);
        for (i, meta) in graph.metas.iter().enumerate() {
            for (d, list) in graph.towers[i].iter().enumerate() {
                let level = -(d as i64);
                key_buf.clear();
                key_buf.push(DataValue::from(level));
                for _ in 0..2 {
                    key_buf.extend_from_slice(&meta.key);
                    key_buf.push(DataValue::from(meta.field_idx as i64));
                    key_buf.push(DataValue::from(meta.sub_idx as i64));
                }
                let self_val = [
                    DataValue::from(list.len() as f64),
                    DataValue::Bytes(meta.hash.clone()),
                    DataValue::from(false),
                ];
                let k = idx_table.encode_key_for_store(&key_buf, Default::default())?;
                let v = idx_table.encode_val_only_for_store(&self_val, Default::default())?;
                self.idx_put(idx_table, &k, &v)?;

                for (nb, dist, ignore_link) in list
                    .iter()
                    .map(|&(nb, dist)| (nb, dist, false))
                    .chain(graph.dead[i][d].iter().map(|&(nb, dist)| (nb, dist, true)))
                {
                    let nb_meta = &graph.metas[nb as usize];
                    key_buf.clear();
                    key_buf.push(DataValue::from(level));
                    key_buf.extend_from_slice(&meta.key);
                    key_buf.push(DataValue::from(meta.field_idx as i64));
                    key_buf.push(DataValue::from(meta.sub_idx as i64));
                    key_buf.extend_from_slice(&nb_meta.key);
                    key_buf.push(DataValue::from(nb_meta.field_idx as i64));
                    key_buf.push(DataValue::from(nb_meta.sub_idx as i64));
                    let edge_val = [
                        DataValue::from(dist),
                        DataValue::Null,
                        DataValue::from(ignore_link),
                    ];
                    let k = idx_table.encode_key_for_store(&key_buf, Default::default())?;
                    let v = idx_table.encode_val_only_for_store(&edge_val, Default::default())?;
                    self.idx_put(idx_table, &k, &v)?;
                }
            }
        }

        // Entry-point canary, as written by `hnsw_put_fresh_at_levels`.
        if let Some((ep, ep_top)) = graph.entry {
            let ep_meta = &graph.metas[ep as usize];
            let mut target_key = vec![DataValue::Null];
            let mut canary_key = vec![DataValue::from(1)];
            for _ in 0..2 {
                for k in ep_meta.key.iter() {
                    target_key.push(k.clone());
                    canary_key.push(DataValue::Null);
                }
                target_key.push(DataValue::from(ep_meta.field_idx as i64));
                target_key.push(DataValue::from(ep_meta.sub_idx as i64));
                canary_key.push(DataValue::Null);
                canary_key.push(DataValue::Null);
            }
            let target_key_bytes =
                idx_table.encode_key_for_store(&target_key, Default::default())?;
            let canary_value = [
                DataValue::from(ep_top),
                DataValue::Bytes(target_key_bytes),
                DataValue::from(false),
            ];
            let canary_key_bytes =
                idx_table.encode_key_for_store(&canary_key, Default::default())?;
            let canary_value_bytes =
                idx_table.encode_val_only_for_store(&canary_value, Default::default())?;
            self.idx_put(idx_table, &canary_key_bytes, &canary_value_bytes)?;
        }
        if std::env::var_os("MNESTIC_BUILD_PROFILE").is_some() {
            eprintln!(
                "hnsw bulk build: {} nodes, graph {:?}, serialise {:?}",
                graph.metas.len(),
                insert_elapsed,
                build_start.elapsed() - insert_elapsed
            );
        }
        Ok(())
    }

    /// Serialise a built `FlatHnswGraph` into a flat sorted byte arena (3 heap
    /// buffers total, avoiding millions of tiny `BTreeMap` node allocations and
    /// allocator consolidation pauses during SST ingest).
    pub(crate) fn hnsw_serialise_graph_sorted(
        manifest: &HnswIndexManifest,
        orig_table: &RelationHandle,
        idx_table: &RelationHandle,
        graph: crate::runtime::hnsw_build::FlatHnswGraph,
    ) -> Result<SortedKvArena> {
        if manifest.is_layout_v2()? {
            let encoded: Vec<(Vec<u8>, u16)> = graph
                .metas
                .iter()
                .map(|m| layout_v2::encode_compound_key(&(m.key.clone(), m.field_idx, m.sub_idx)))
                .collect::<Result<Vec<_>>>()?;
            let est_rows: usize = graph
                .towers
                .iter()
                .map(|t| t.iter().map(|live| 1 + live.len()).sum::<usize>())
                .sum::<usize>()
                + 1;
            let mut arena = SortedKvArena {
                keys: Vec::with_capacity(est_rows * 40),
                vals: Vec::with_capacity(est_rows * 64),
                entries: Vec::with_capacity(est_rows),
            };
            for (i, meta) in graph.metas.iter().enumerate() {
                let vec_hash: [u8; 32] = meta.hash.as_slice().try_into().map_err(|_| {
                    miette!("corrupt HNSW vector hash length {}", meta.hash.len())
                })?;
                let (ref src_bytes, _) = encoded[i];
                for (d, list) in graph.towers[i].iter().enumerate() {
                    let level = -(d as i64);
                    let mut entries = Vec::with_capacity(list.len());
                    for &(nb, dist) in list {
                        let (ref nb_bytes, nb_tlen) = encoded[nb as usize];
                        entries.push(layout_v2::V2NeighbourEntry {
                            dist,
                            tuple_key_len: nb_tlen,
                            key_bytes: nb_bytes.clone(),
                        });
                        let rev_key =
                            layout_v2::encode_rev_key_raw(idx_table.id, level, nb_bytes, src_bytes);
                        arena.push(&rev_key, &[]);
                    }
                    let mut rec = layout_v2::V2VertexRecord {
                        flags: 0,
                        diverse_prefix: 0,
                        vec_hash,
                        entries,
                    };
                    rec.sort_entries();
                    let out_key = layout_v2::encode_out_key_raw(idx_table.id, level, src_bytes);
                    let out_val = rec.encode()?;
                    arena.push(&out_key, &out_val);
                }
            }
            if let Some((ep, ep_top)) = graph.entry {
                let canary = layout_v2::V2CanaryRecord {
                    top_level: ep_top,
                    ep_key_bytes: encoded[ep as usize].0.clone(),
                };
                let canary_key = layout_v2::encode_canary_key(idx_table.id);
                let canary_val = canary.encode()?;
                arena.push(&canary_key, &canary_val);
            }
            arena.sort();
            return Ok(arena);
        }

        let key_len = orig_table.index_key_len();
        let est_rows: usize = graph
            .towers
            .iter()
            .zip(&graph.dead)
            .map(|(t, d)| {
                t.iter()
                    .zip(d.iter())
                    .map(|(live, dead)| 1 + live.len() + dead.len())
                    .sum::<usize>()
            })
            .sum::<usize>()
            + 1;
        let mut arena = SortedKvArena {
            keys: Vec::with_capacity(est_rows * 48),
            vals: Vec::with_capacity(est_rows * 44),
            entries: Vec::with_capacity(est_rows),
        };
        let mut key_buf: Vec<DataValue> = Vec::with_capacity(2 * key_len + 5);
        for (i, meta) in graph.metas.iter().enumerate() {
            for (d, list) in graph.towers[i].iter().enumerate() {
                let level = -(d as i64);
                key_buf.clear();
                key_buf.push(DataValue::from(level));
                for _ in 0..2 {
                    key_buf.extend_from_slice(&meta.key);
                    key_buf.push(DataValue::from(meta.field_idx as i64));
                    key_buf.push(DataValue::from(meta.sub_idx as i64));
                }
                let self_val = [
                    DataValue::from(list.len() as f64),
                    DataValue::Bytes(meta.hash.clone()),
                    DataValue::from(false),
                ];
                let k = idx_table.encode_key_for_store(&key_buf, Default::default())?;
                let v = idx_table.encode_val_only_for_store(&self_val, Default::default())?;
                arena.push(&k, &v);

                for (nb, dist, ignore_link) in list
                    .iter()
                    .map(|&(nb, dist)| (nb, dist, false))
                    .chain(graph.dead[i][d].iter().map(|&(nb, dist)| (nb, dist, true)))
                {
                    let nb_meta = &graph.metas[nb as usize];
                    key_buf.clear();
                    key_buf.push(DataValue::from(level));
                    key_buf.extend_from_slice(&meta.key);
                    key_buf.push(DataValue::from(meta.field_idx as i64));
                    key_buf.push(DataValue::from(meta.sub_idx as i64));
                    key_buf.extend_from_slice(&nb_meta.key);
                    key_buf.push(DataValue::from(nb_meta.field_idx as i64));
                    key_buf.push(DataValue::from(nb_meta.sub_idx as i64));
                    let edge_val = [
                        DataValue::from(dist),
                        DataValue::Null,
                        DataValue::from(ignore_link),
                    ];
                    let k = idx_table.encode_key_for_store(&key_buf, Default::default())?;
                    let v = idx_table.encode_val_only_for_store(&edge_val, Default::default())?;
                    arena.push(&k, &v);
                }
            }
        }
        if let Some((ep, ep_top)) = graph.entry {
            let ep_meta = &graph.metas[ep as usize];
            let mut target_key = vec![DataValue::Null];
            let mut canary_key = vec![DataValue::from(1)];
            for _ in 0..2 {
                for k in ep_meta.key.iter() {
                    target_key.push(k.clone());
                    canary_key.push(DataValue::Null);
                }
                target_key.push(DataValue::from(ep_meta.field_idx as i64));
                target_key.push(DataValue::from(ep_meta.sub_idx as i64));
                canary_key.push(DataValue::Null);
                canary_key.push(DataValue::Null);
            }
            let target_key_bytes =
                idx_table.encode_key_for_store(&target_key, Default::default())?;
            let canary_value = [
                DataValue::from(ep_top),
                DataValue::Bytes(target_key_bytes),
                DataValue::from(false),
            ];
            let canary_key_bytes =
                idx_table.encode_key_for_store(&canary_key, Default::default())?;
            let canary_value_bytes =
                idx_table.encode_val_only_for_store(&canary_value, Default::default())?;
            arena.push(&canary_key_bytes, &canary_value_bytes);
        }
        arena.sort();
        Ok(arena)
    }

    #[allow(clippy::too_many_arguments)]
    fn hnsw_put_inner(
        &mut self,
        manifest: &HnswIndexManifest,
        orig_table: &RelationHandle,
        idx_table: &RelationHandle,
        filter: Option<&Vec<Bytecode>>,
        stack: &mut Vec<DataValue>,
        tuple: &[DataValue],
        vec_cache: &mut VectorCache<'_, '_>,
        mut presearch: Option<&mut BTreeMap<(usize, i32), HnswPresearch>>,
        no_concurrent_mutations: bool,
        touched_by_remove: Option<&FxHashSet<CompoundKey>>,
    ) -> Result<bool> {
        let _put = timer(Counter::HnswPut, Counter::HnswPutNs);
        if let Some(code) = filter {
            if !eval_bytecode_pred(code, tuple, stack, Default::default())? {
                self.hnsw_remove(manifest, orig_table, idx_table, tuple)?;
                return Ok(false);
            }
        }
        let mut extracted_vectors = vec![];
        for idx in &manifest.vec_fields {
            let val = tuple.get(*idx).unwrap();
            if let DataValue::Vec(v) = val {
                extracted_vectors.push((v, *idx, -1));
            } else if let DataValue::List(l) = val {
                for (sidx, v) in l.iter().enumerate() {
                    if let DataValue::Vec(v) = v {
                        extracted_vectors.push((v, *idx, sidx as i32));
                    }
                }
            }
        }
        let keep: FxHashSet<(usize, i32)> = extracted_vectors
            .iter()
            .map(|(_, idx, sub)| (*idx, *sub))
            .collect();
        {
            let _t = timer(Counter::HnswStaleScan, Counter::HnswStaleScanNs);
            self.hnsw_remove_except(
                manifest,
                orig_table,
                idx_table,
                tuple,
                &keep,
                vec_cache,
                None,
                false,
                None,
            )?;
        }
        if extracted_vectors.is_empty() {
            return Ok(false);
        }
        let multi_vec = extracted_vectors.len() > 1;
        for (vec, idx, sub) in extracted_vectors {
            let pre = presearch.as_mut().and_then(|map| map.remove(&(idx, sub)));
            self.hnsw_put_vector(
                tuple,
                vec,
                idx,
                sub,
                manifest,
                orig_table,
                idx_table,
                vec_cache,
                pre,
                no_concurrent_mutations && !multi_vec,
                touched_by_remove,
            )?;
        }
        Ok(true)
    }
    pub(crate) fn hnsw_remove(
        &mut self,
        manifest: &HnswIndexManifest,
        orig_table: &RelationHandle,
        idx_table: &RelationHandle,
        tuple: &[DataValue],
    ) -> Result<()> {
        let mut cache = VectorCache::new(manifest.distance);
        self.hnsw_mutations_incomplete += 1;
        let result = self.hnsw_remove_except(
            manifest,
            orig_table,
            idx_table,
            tuple,
            &FxHashSet::default(),
            &mut cache,
            None,
            false,
            None,
        );
        if result.is_ok() {
            self.hnsw_mutations_incomplete -= 1;
        }
        result
    }

    #[allow(clippy::too_many_arguments)]
    fn hnsw_remove_except(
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
        if manifest.is_layout_v2()? {
            return self.hnsw_remove_except_v2(
                manifest,
                orig_table,
                idx_table,
                tuple,
                keep,
                vec_cache,
                pre_removals,
                no_concurrent_mutations,
                touched_neighbours,
                None,
            );
        }
        let mut prefix = vec![DataValue::from(0)];
        prefix.extend_from_slice(&tuple[0..orig_table.index_key_len()]);
        let candidates: FxHashSet<_> = idx_table
            .scan_prefix(self, &prefix)
            .map(|t| {
                let t = t?;
                count(Counter::HnswStaleScanRows, 1);
                let key_len = orig_table.index_key_len();
                if t.len() < key_len + 3 {
                    bail!(
                        "corrupt HNSW self-row: expected at least {} fields, got {}",
                        key_len + 3,
                        t.len()
                    );
                }
                let idx = t[key_len + 1].get_int().ok_or_else(|| {
                    miette!("corrupt HNSW self-row: vector index is not an integer")
                })? as usize;
                let subidx = t[key_len + 2].get_int().ok_or_else(|| {
                    miette!("corrupt HNSW self-row: vector sub-index is not an integer")
                })? as i32;
                Ok((t[1..key_len + 1].to_vec(), idx, subidx))
            })
            .collect::<Result<_>>()?;
        let multi = candidates.len() > 1;
        for (tuple_key, idx, subidx) in candidates {
            if !keep.contains(&(idx, subidx)) {
                let pre = pre_removals.and_then(|m| m.get(&(idx, subidx)).map(Vec::as_slice));
                self.hnsw_remove_vec(
                    &tuple_key,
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
    #[allow(clippy::too_many_arguments)]
    fn hnsw_remove_vec(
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
        if manifest.is_layout_v2()? {
            return self.hnsw_remove_vec_v2(
                tuple_key,
                idx,
                subidx,
                manifest,
                orig_table,
                idx_table,
                vec_cache,
                pre_removals,
                no_concurrent_mutations,
                touched_neighbours,
                None,
            );
        }
        let compound_key = (tuple_key.to_vec(), idx, subidx);
        // Go down the layers and remove all the links
        let mut encountered_singletons = false;
        for neg_layer in 0i64.. {
            let layer = -neg_layer;
            let mut self_key = vec![DataValue::from(layer)];
            for _ in 0..2 {
                self_key.extend_from_slice(tuple_key);
                self_key.push(DataValue::from(idx as i64));
                self_key.push(DataValue::from(subidx as i64));
            }
            let self_key_bytes = idx_table.encode_key_for_store(&self_key, Default::default())?;
            if self.idx_exists(idx_table, &self_key_bytes)? {
                let pre_layer = pre_removals.and_then(|s| s.iter().find(|p| p.layer == layer));
                // Every repair limit is checked before the repair writes, so on
                // a limit this layer is untouched and the unlink below proceeds
                // exactly as before 0.19. Never fail the write for it.
                if let Err(err) = self.hnsw_repair_before_remove_with_pre(
                    &compound_key,
                    layer,
                    manifest,
                    orig_table,
                    idx_table,
                    vec_cache,
                    pre_layer,
                    no_concurrent_mutations,
                ) {
                    match repair::repair_limit_reason(&err) {
                        Some(reason) => {
                            repair::emit_repair_fallback(
                                &orig_table.name,
                                "removal",
                                layer,
                                reason,
                            );
                            // Degree-preserving one-edge reconnection before the
                            // unlink, so in-neighbours are not cut off (0.19.1).
                            self.hnsw_reconnect_before_unlink(
                                &compound_key,
                                layer,
                                orig_table,
                                idx_table,
                                vec_cache,
                            )?;
                        }
                        None => return Err(err),
                    }
                }
                self.idx_del(idx_table, &self_key_bytes)?;
            } else {
                break;
            }

            let neigbours = self
                .hnsw_get_neighbours(&compound_key, layer, idx_table, true)?
                .collect_vec();
            encountered_singletons |= neigbours.is_empty();
            for (neighbour_key, _) in neigbours {
                if let Some(touched) = touched_neighbours.as_deref_mut() {
                    touched.insert(neighbour_key.clone());
                }
                let mut out_key = vec![DataValue::from(layer)];
                out_key.extend_from_slice(tuple_key);
                out_key.push(DataValue::from(idx as i64));
                out_key.push(DataValue::from(subidx as i64));
                out_key.extend_from_slice(&neighbour_key.0);
                out_key.push(DataValue::from(neighbour_key.1 as i64));
                out_key.push(DataValue::from(neighbour_key.2 as i64));
                let out_key_bytes = idx_table.encode_key_for_store(&out_key, Default::default())?;
                self.idx_del(idx_table, &out_key_bytes)?;
                let mut in_key = vec![DataValue::from(layer)];
                in_key.extend_from_slice(&neighbour_key.0);
                in_key.push(DataValue::from(neighbour_key.1 as i64));
                in_key.push(DataValue::from(neighbour_key.2 as i64));
                in_key.extend_from_slice(tuple_key);
                in_key.push(DataValue::from(idx as i64));
                in_key.push(DataValue::from(subidx as i64));
                let in_key_bytes = idx_table.encode_key_for_store(&in_key, Default::default())?;
                let incoming_bytes = self
                    .idx_get(idx_table, &in_key_bytes)?
                    .ok_or_else(|| miette!("corrupt HNSW index: missing reverse edge"))?;
                let incoming_active = match hnsw_edge_is_deleted_fast(&incoming_bytes) {
                    Some(del) => !del,
                    None => {
                        let incoming = try_decode_val_only(&in_key_bytes, &incoming_bytes)?;
                        !incoming[2]
                            .get_bool()
                            .ok_or_else(|| miette!("corrupt HNSW edge flag"))?
                    }
                };
                self.idx_del(idx_table, &in_key_bytes)?;
                if incoming_active {
                    let mut neighbour_self_key = vec![DataValue::from(layer)];
                    for _ in 0..2 {
                        neighbour_self_key.extend_from_slice(&neighbour_key.0);
                        neighbour_self_key.push(DataValue::from(neighbour_key.1 as i64));
                        neighbour_self_key.push(DataValue::from(neighbour_key.2 as i64));
                    }
                    let neighbour_self_key_bytes =
                        idx_table.encode_key_for_store(&neighbour_self_key, Default::default())?;
                    let neighbour_val_bytes = self
                        .idx_get(idx_table, &neighbour_self_key_bytes)?
                        .ok_or_else(|| {
                            miette!("corrupt HNSW index: neighbour self-row is missing")
                        })?;
                    let mut neighbour_val =
                        try_decode_val_only(&neighbour_self_key_bytes, &neighbour_val_bytes)?;
                    let degree = neighbour_val
                        .first()
                        .and_then(DataValue::get_float)
                        .ok_or_else(|| {
                            miette!("corrupt HNSW self-row: missing numeric degree")
                        })?;
                    neighbour_val[0] = DataValue::from(degree - 1.0);
                    let neighbour_val_bytes_new =
                        idx_table.encode_val_only_for_store(&neighbour_val, Default::default())?;
                    self.idx_put(
                        idx_table,
                        &neighbour_self_key_bytes,
                        &neighbour_val_bytes_new,
                    )?;
                }
            }
        }

        if encountered_singletons {
            // the entry point is removed, we need to do something
            let ep_res = idx_table
                .scan_bounded_prefix(
                    self,
                    &[],
                    &[DataValue::from(i64::MIN)],
                    &[DataValue::from(1)],
                )
                .next();
            let mut canary_key = vec![DataValue::from(1)];
            for _ in 0..2 {
                for _ in 0..orig_table.index_key_len() {
                    canary_key.push(DataValue::Null);
                }
                canary_key.push(DataValue::Null);
                canary_key.push(DataValue::Null);
            }
            let canary_key_bytes =
                idx_table.encode_key_for_store(&canary_key, Default::default())?;
            if let Some(ep) = ep_res {
                let ep = ep?;
                let target_key_bytes = idx_table.encode_key_for_store(&ep, Default::default())?;
                let bottom_level = ep[0].get_int().unwrap();
                // canary value is for conflict detection: prevent the scenario of disconnected graphs at all levels
                let canary_value = [
                    DataValue::from(bottom_level),
                    DataValue::Bytes(target_key_bytes),
                    DataValue::from(false),
                ];
                let canary_value_bytes =
                    idx_table.encode_val_only_for_store(&canary_value, Default::default())?;
                self.idx_put(idx_table, &canary_key_bytes, &canary_value_bytes)?;
            } else {
                // HA! we have removed the last item in the index
                self.idx_del(idx_table, &canary_key_bytes)?;
            }
        }

        Ok(())
    }
    pub(crate) fn hnsw_knn(
        &self,
        q: Vector,
        config: &HnswSearch,
        filter_bytecode: &Option<(Vec<Bytecode>, SourceSpan)>,
        stack: &mut Vec<DataValue>,
        poison: &crate::runtime::db::Poison,
    ) -> Result<Vec<Tuple>> {
        if q.len() != config.manifest.vec_dim {
            bail!("query vector dimension mismatch");
        }
        let is_v2 = config.manifest.is_layout_v2()?;
        let q = match (q, config.manifest.dtype) {
            (v @ Vector::F32(_), VecElementType::F32) => v,
            (v @ Vector::F64(_), VecElementType::F64) => v,
            (Vector::F32(v), VecElementType::F64) => Vector::F64(v.mapv(|x| x as f64)),
            (Vector::F64(v), VecElementType::F32) => Vector::F32(v.mapv(|x| x as f32)),
        };

        let mut vec_cache = VectorCache::new(config.manifest.distance);

        if let Some(as_of_tt) = config.tx_valid_at {
            config
                .base_handle
                .check_tt_gc_floor(Some(as_of_tt), config.span)?;
            let rows = config.base_handle.skip_scan_all(self, as_of_tt);
            return Ok(self
                .hnsw_exact_scan_rows(
                    &q,
                    config,
                    filter_bytecode,
                    stack,
                    &vec_cache,
                    rows,
                    true,
                    poison,
                )?
                .expect("as-of exact scan either succeeds or returns an error"));
        }

        let mut pending_selected: Vec<(CompoundKey, f64)> = Vec::new();
        let mut found_nn: PriorityQueue<CompoundKey, OrderedFloat<f64>> = if is_v2 {
            // Step 1 (W4): When deferred_maintenance is enabled, scan PENDING in
            // one sequential range visit, scoring inline vectors with W1's fused
            // kernels and collecting suppressed base keys.
            let mut suppressed_base_keys: FxHashSet<Vec<u8>> = FxHashSet::default();
            if config.manifest.deferred_maintenance {
                let (pend_lo, pend_hi) = layout_v2::encode_all_pending_bounds(config.idx_handle.id);
                let q_norm_sq = vec_cache.vec_norm_sq(&q);
                let q_f32 = match &q {
                    Vector::F32(a) => Some(a.as_slice().map(|s| s.to_vec()).unwrap_or_else(|| a.to_vec())),
                    Vector::F64(_) => None,
                };
                let q_f64 = match &q {
                    Vector::F64(a) => Some(a.as_slice().map(|s| s.to_vec()).unwrap_or_else(|| a.to_vec())),
                    Vector::F32(_) => None,
                };
                let mut scratch_f32: Vec<f32> = if q_f32.is_some() {
                    vec![0.0f32; config.manifest.vec_dim]
                } else {
                    Vec::new()
                };
                let mut scratch_f64: Vec<f64> = if q_f64.is_some() {
                    vec![0.0f64; config.manifest.vec_dim]
                } else {
                    Vec::new()
                };
                let unfiltered = filter_bytecode.is_none();
                let mut pending_heap: PriorityQueue<(Vec<u8>, usize, i32), OrderedFloat<f64>> =
                    PriorityQueue::new();
                let mut pending_all: Vec<(Vec<u8>, usize, i32, f64)> = Vec::new();

                self.idx_range_visit(&config.idx_handle, &pend_lo, &pend_hi, &mut |k, v| {
                    let raw_tk = layout_v2::split_pending_key(k)?;
                    suppressed_base_keys.insert(raw_tk.to_vec());
                    let borrowed = layout_v2::V2PendingBorrowed::decode(
                        v,
                        config.manifest.dtype,
                        config.manifest.vec_dim,
                    )?;
                    if matches!(borrowed, layout_v2::V2PendingBorrowed::Upsert { .. }) {
                        for (field, sub_idx, raw_vec) in borrowed.iter_upsert_entries() {
                            let dist = if let Some(ref qs) = q_f32 {
                                layout_v2::copy_le_bytes_to_f32(raw_vec, &mut scratch_f32);
                                vec_cache.dist_f32_slice_with_norm(qs, q_norm_sq, &scratch_f32)
                            } else {
                                let qs = q_f64.as_ref().unwrap();
                                layout_v2::copy_le_bytes_to_f64(raw_vec, &mut scratch_f64);
                                vec_cache.dist_f64_slice_with_norm(qs, q_norm_sq, &scratch_f64)
                            };
                            if let Some(r) = config.radius {
                                if dist > r {
                                    continue;
                                }
                            }
                            if unfiltered {
                                if pending_heap.len() < config.k
                                    || pending_heap.peek().is_none_or(|(_, OrderedFloat(f))| {
                                        distance_is_closer(dist, *f)
                                    })
                                {
                                    pending_heap.push(
                                        (raw_tk.to_vec(), field, sub_idx),
                                        OrderedFloat(dist),
                                    );
                                    if pending_heap.len() > config.k {
                                        pending_heap.pop();
                                    }
                                }
                            } else {
                                pending_all.push((raw_tk.to_vec(), field, sub_idx, dist));
                            }
                        }
                    }
                    Ok(true)
                })?;

                let key_len = config.base_handle.index_key_len();
                if unfiltered {
                    pending_selected.reserve(pending_heap.len());
                    for ((raw_tk, field, sub_idx), OrderedFloat(dist)) in pending_heap.into_iter() {
                        let tk = layout_v2::decode_tuple_key(&raw_tk, key_len)?;
                        pending_selected.push(((tk, field, sub_idx), dist));
                    }
                } else {
                    pending_selected.reserve(pending_all.len());
                    for (raw_tk, field, sub_idx, dist) in pending_all {
                        let tk = layout_v2::decode_tuple_key(&raw_tk, key_len)?;
                        pending_selected.push(((tk, field, sub_idx), dist));
                    }
                }
            }

            let suppressed_opt = if suppressed_base_keys.is_empty() {
                None
            } else {
                Some(&suppressed_base_keys)
            };

            // Step 2: Suppressed-aware HNSW v2 graph search.
            // Bypass all early-return sites whenever `!pending_selected.is_empty()`.
            if let Some((bottom_level, ep_bytes, ep_tlen, _ep_key)) =
                self.hnsw_find_entry_point_v2(&config.base_handle, &config.idx_handle)?
            {
                let ep_is_suppressed = suppressed_opt
                    .is_some_and(|s| s.contains(&ep_bytes[..ep_tlen as usize]));
                let mut raw_nn = PriorityQueue::new();
                let mut carry_seed_suppressed = if ep_is_suppressed {
                    Some(ep_bytes)
                } else {
                    vec_cache.ensure_raw_keys(
                        &[(ep_bytes.clone(), ep_tlen)],
                        &config.base_handle,
                        self,
                    )?;
                    let q_norm_sq = vec_cache.vec_norm_sq(&q);
                    let ep_distance = vec_cache.v_dist_raw_with_norm(&q, q_norm_sq, &ep_bytes);
                    raw_nn.push((ep_bytes, ep_tlen), OrderedFloat(ep_distance));
                    None
                };
                for current_level in bottom_level..0 {
                    self.hnsw_search_level_v2(
                        &q,
                        1,
                        current_level,
                        &config.base_handle,
                        &config.idx_handle,
                        &mut raw_nn,
                        &mut vec_cache,
                        suppressed_opt,
                        carry_seed_suppressed.clone(),
                    )?;
                    if !raw_nn.is_empty() {
                        carry_seed_suppressed = None;
                    }
                }
                self.hnsw_search_level_v2(
                    &q,
                    config.ef,
                    0,
                    &config.base_handle,
                    &config.idx_handle,
                    &mut raw_nn,
                    &mut vec_cache,
                    suppressed_opt,
                    carry_seed_suppressed,
                )?;
                if raw_nn.is_empty() && pending_selected.is_empty() {
                    return Ok(vec![]);
                }
                if config.filter.is_none() {
                    while raw_nn.len() > config.k {
                        raw_nn.pop();
                    }
                }
                let key_len = config.base_handle.index_key_len();
                let mut decoded_nn = PriorityQueue::with_capacity(raw_nn.len());
                for ((raw_ck, _), dist) in raw_nn.into_iter() {
                    let ck = layout_v2::decode_compound_key(&raw_ck, key_len)?;
                    decoded_nn.push(ck, dist);
                }
                decoded_nn
            } else if pending_selected.is_empty() {
                return Ok(vec![]);
            } else {
                PriorityQueue::new()
            }
        } else {
            let ep_res = config
                .idx_handle
                .scan_bounded_prefix(
                    self,
                    &[],
                    &[DataValue::from(i64::MIN)],
                    &[DataValue::from(1)],
                )
                .next();
            let Some(ep) = ep_res else {
                return Ok(vec![]);
            };
            let ep = ep?;
            let bottom_level = ep[0].get_int().unwrap();
            let ep_idx = match ep[config.base_handle.index_key_len() + 1].get_int() {
                Some(x) => x as usize,
                None => {
                    // this occurs if the index is empty
                    return Ok(vec![]);
                }
            };
            let ep_t_key = ep[1..config.base_handle.index_key_len() + 1].to_vec();
            let ep_subidx = ep[config.base_handle.index_key_len() + 2]
                .get_int()
                .unwrap() as i32;
            let ep_key = (ep_t_key, ep_idx, ep_subidx);
            vec_cache.ensure_key(&ep_key, &config.base_handle, self)?;
            let ep_distance = vec_cache.v_dist(&q, &ep_key);
            let mut v1_nn = PriorityQueue::new();
            v1_nn.push(ep_key, OrderedFloat(ep_distance));
            for current_level in bottom_level..0 {
                self.hnsw_search_level(
                    &q,
                    1,
                    current_level,
                    &config.base_handle,
                    &config.idx_handle,
                    &mut v1_nn,
                    &mut vec_cache,
                )?;
            }
            self.hnsw_search_level(
                &q,
                config.ef,
                0,
                &config.base_handle,
                &config.idx_handle,
                &mut v1_nn,
                &mut vec_cache,
            )?;
            v1_nn
        };

        if found_nn.is_empty() && pending_selected.is_empty() {
            return Ok(vec![]);
        }

        if config.filter.is_none() {
            while found_nn.len() > config.k {
                found_nn.pop();
            }
        }

        let mut selected: Vec<(CompoundKey, f64)> =
            Vec::with_capacity(found_nn.len() + pending_selected.len());
        while let Some((cand_key, OrderedFloat(distance))) = found_nn.pop() {
            if let Some(r) = config.radius {
                if distance > r {
                    continue;
                }
            }
            selected.push((cand_key, distance));
        }
        if pending_selected.is_empty() {
            // Ascending distance order before batch fetching base rows.
            selected.reverse();
        } else {
            selected.extend(pending_selected);
            selected.sort_by(|a, b| {
                OrderedFloat(a.1)
                    .cmp(&OrderedFloat(b.1))
                    .then_with(|| a.0.cmp(&b.0))
            });
            if filter_bytecode.is_none() {
                selected.truncate(config.k);
            }
        }

        let key_slices: Vec<&[DataValue]> =
            selected.iter().map(|(k, _)| k.0.as_slice()).collect();
        let base_rows = config.base_handle.get_current_batch(self, &key_slices)?;

        let mut ret = Vec::with_capacity(config.k.min(selected.len()));
        for ((cand_key, distance), base_row) in selected.into_iter().zip(base_rows) {
            let base_row = base_row.ok_or_else(|| miette!("corrupted index"))?;
            let cand_tuple = Self::hnsw_result_tuple(config, base_row, &cand_key, distance)?;

            if let Some((code, span)) = filter_bytecode {
                if !eval_bytecode_pred(code, &cand_tuple, stack, *span)? {
                    continue;
                }
            }

            ret.push(cand_tuple);
            if ret.len() >= config.k {
                break;
            }
        }

        // Filtered completeness (0.19.2). The graph search visits about `ef`
        // vertices nearest the query regardless of the filter. If at least k
        // of them pass, any eligible row nearer than the k-th would have been
        // among them too, so the result is as good as unfiltered ANN. Fewer
        // than k passing means the window held too few eligible rows, so
        // score every eligible row exactly instead (bounded; see
        // `hnsw_filtered_exact`).
        if filter_bytecode.is_some() && ret.len() < config.k {
            if let Some(exact) = self.hnsw_filtered_exact(
                &q,
                config,
                filter_bytecode,
                stack,
                &vec_cache,
                poison,
            )? {
                return Ok(exact);
            }
        }

        Ok(ret)
    }

    /// Exact top-k over every row that the index covers and the query filter
    /// accepts, in `(distance, key, field, subindex)` order. Returns `None`
    /// (keep the ANN result, warn `hnsw.filtered_incomplete`) past
    /// `FILTERED_EXACT_MAX_ROWS` base rows.
    fn hnsw_filtered_exact(
        &self,
        q: &Vector,
        config: &HnswSearch,
        filter_bytecode: &Option<(Vec<Bytecode>, SourceSpan)>,
        stack: &mut Vec<DataValue>,
        vec_cache: &VectorCache<'_, '_>,
        poison: &crate::runtime::db::Poison,
    ) -> Result<Option<Vec<Tuple>>> {
        let rows = config.base_handle.scan_current(self);
        self.hnsw_exact_scan_rows(
            q,
            config,
            filter_bytecode,
            stack,
            vec_cache,
            rows,
            false,
            poison,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn hnsw_exact_scan_rows<'b>(
        &self,
        q: &Vector,
        config: &HnswSearch,
        filter_bytecode: &Option<(Vec<Bytecode>, SourceSpan)>,
        stack: &mut Vec<DataValue>,
        vec_cache: &VectorCache<'_, '_>,
        rows: impl Iterator<Item = Result<Tuple>> + 'b,
        fail_on_limit: bool,
        poison: &crate::runtime::db::Poison,
    ) -> Result<Option<Vec<Tuple>>> {
        let index_filter = match &config.manifest.index_filter {
            Some(f_code) => {
                let parsed = CozoScriptParser::parse(Rule::expr, f_code)
                    .into_diagnostic()?
                    .next()
                    .unwrap();
                let mut code_expr = build_expr(parsed, &Default::default())?;
                code_expr.fill_binding_indices(&config.base_handle.raw_binding_map())?;
                Some(code_expr.compile()?)
            }
            None => None,
        };
        type Ranked = (OrderedFloat<f64>, Tuple, usize, i32);
        let mut best: std::collections::BinaryHeap<(Ranked, Tuple)> = Default::default();
        let n_keys = config.base_handle.index_key_len();
        let max_rows = if fail_on_limit {
            crate::runtime::txtime_index::as_of_scan_max_rows()
        } else {
            FILTERED_EXACT_MAX_ROWS
        };
        for (scanned, row) in rows.enumerate() {
            if scanned & 63 == 0 {
                poison.check()?;
            }
            if scanned >= max_rows {
                if fail_on_limit {
                    return Err(crate::runtime::txtime_index::as_of_scan_limit_error(
                        &config.base_handle.name,
                        max_rows,
                    ));
                }
                crate::runtime::diagnostics::emit(
                    "hnsw.filtered_incomplete",
                    format!(
                        "filtered vector search on '{}' found fewer than {} matches among its \
                         candidates, and the relation exceeds the {} rows an exact rescan may \
                         read; results may be incomplete",
                        config.base_handle.name, config.k, FILTERED_EXACT_MAX_ROWS
                    ),
                    "Create a partial index for the selective filter (`::hnsw create ... \
                     filter: <expr>`), or raise `ef`."
                        .to_string(),
                );
                return Ok(None);
            }
            let row = row?;
            if let Some(code) = &index_filter {
                if !eval_bytecode_pred(code, &row, stack, Default::default())? {
                    continue;
                }
            }
            let mut vectors = vec![];
            for &field in &config.manifest.vec_fields {
                match row.get(field) {
                    Some(DataValue::Vec(v)) => vectors.push((v.clone(), field, -1i32)),
                    Some(DataValue::List(l)) => {
                        for (sub, v) in l.iter().enumerate() {
                            if let DataValue::Vec(v) = v {
                                vectors.push((v.clone(), field, sub as i32));
                            }
                        }
                    }
                    _ => {}
                }
            }
            for (v, field, sub) in vectors {
                // The index only ever holds vectors of its own dtype and dimension.
                if v.len() != config.manifest.vec_dim
                    || std::mem::discriminant(&v) != std::mem::discriminant(q)
                {
                    continue;
                }
                let distance = vec_cache.dist(q, &v);
                if let Some(r) = config.radius {
                    if distance > r {
                        continue;
                    }
                }
                let rank: Ranked = (OrderedFloat(distance), row[..n_keys].to_vec(), field, sub);
                if best.len() >= config.k {
                    if let Some((worst, _)) = best.peek() {
                        if rank >= *worst {
                            continue;
                        }
                    }
                }
                let cand_key = (row[..n_keys].to_vec(), field, sub);
                let cand_tuple = Self::hnsw_result_tuple(config, row.clone(), &cand_key, distance)?;
                if let Some((code, span)) = filter_bytecode {
                    if !eval_bytecode_pred(code, &cand_tuple, stack, *span)? {
                        continue;
                    }
                }
                best.push((rank, cand_tuple));
                if best.len() > config.k {
                    best.pop();
                }
            }
        }
        Ok(Some(
            best.into_sorted_vec()
                .into_iter()
                .map(|(_, tuple)| tuple)
                .collect(),
        ))
    }

    /// A base row extended with the search's bound columns, in the order of
    /// `HnswSearch::all_bindings()`.
    fn hnsw_result_tuple(
        config: &HnswSearch,
        mut cand_tuple: Tuple,
        cand_key: &CompoundKey,
        distance: f64,
    ) -> Result<Tuple> {
        {
            {
                // make sure the order is the same as in all_bindings()!!!
                if config.bind_field.is_some() {
                    let field = if cand_key.1 < config.base_handle.metadata.keys.len() {
                        config.base_handle.metadata.keys[cand_key.1].name.clone()
                    } else {
                        config.base_handle.metadata.non_keys
                            [cand_key.1 - config.base_handle.metadata.keys.len()]
                        .name
                        .clone()
                    };
                    cand_tuple.push(DataValue::Str(field));
                }
                if config.bind_field_idx.is_some() {
                    cand_tuple.push(if cand_key.2 < 0 {
                        DataValue::Null
                    } else {
                        DataValue::from(cand_key.2 as i64)
                    });
                }
                if config.bind_distance.is_some() {
                    cand_tuple.push(DataValue::from(distance));
                }
                if config.bind_vector.is_some() {
                    let vec = if cand_key.2 < 0 {
                        cand_tuple[cand_key.1].clone()
                    } else {
                        match &cand_tuple[cand_key.1] {
                            DataValue::List(v) => v[cand_key.2 as usize].clone(),
                            v => bail!("corrupted index value {:?}", v),
                        }
                    };
                    cand_tuple.push(vec);
                }
            }
        }
        Ok(cand_tuple)
    }
}

/// Fast zero-allocation validator for standard 42-byte HNSW edge value blobs
/// (`[DataValue::Num(Num::Float(dist)), DataValue::Null, DataValue::Bool(is_deleted)]`
/// prefixed with the 8-byte `RelationId` header). Returns `Some(is_deleted)` only
/// when every structural byte matches; self-edges (which store a vector hash
/// instead of `Null`) and any corrupt/truncated/colliding blobs return `None` so
/// the caller falls back to `try_decode_val_only`.
/// Flat sorted key/value byte arena for streaming bulk HNSW graphs into
/// `Store::ingest_sorted` without allocating millions of `BTreeMap` nodes.
pub(crate) struct SortedKvArena {
    keys: Vec<u8>,
    vals: Vec<u8>,
    entries: Vec<(u64, u32, u64, u32)>,
}

impl SortedKvArena {
    pub(crate) fn new() -> Self {
        Self {
            keys: Vec::new(),
            vals: Vec::new(),
            entries: Vec::new(),
        }
    }

    #[inline]
    pub(crate) fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    #[inline]
    pub(crate) fn push(&mut self, k: &[u8], v: &[u8]) {
        let ks = self.keys.len() as u64;
        let kl = k.len() as u32;
        let vs = self.vals.len() as u64;
        let vl = v.len() as u32;
        self.keys.extend_from_slice(k);
        self.vals.extend_from_slice(v);
        self.entries.push((ks, kl, vs, vl));
    }

    pub(crate) fn sort(&mut self) {
        let keys = &self.keys;
        // Stable sort preserves insertion order for duplicate keys (e.g., if
        // duplicate columns appear in `fields`), and deduplicating in reverse
        // keeps the last written value (matching BTreeMap last-write-wins so
        // `SstFileWriter::put` always receives strictly ascending keys).
        self.entries.sort_by(|a, b| {
            let ka = &keys[a.0 as usize..a.0 as usize + a.1 as usize];
            let kb = &keys[b.0 as usize..b.0 as usize + b.1 as usize];
            ka.cmp(kb)
        });
        if self.entries.len() > 1 {
            let mut deduped: Vec<(u64, u32, u64, u32)> = Vec::with_capacity(self.entries.len());
            for entry in self.entries.iter().copied() {
                if let Some(prev) = deduped.last_mut() {
                    let kp = &keys[prev.0 as usize..prev.0 as usize + prev.1 as usize];
                    let ke = &keys[entry.0 as usize..entry.0 as usize + entry.1 as usize];
                    if kp == ke {
                        *prev = entry;
                        continue;
                    }
                }
                deduped.push(entry);
            }
            self.entries = deduped;
        }
    }

    pub(crate) fn iter_owned(
        &self,
    ) -> impl Iterator<Item = Result<(Vec<u8>, Vec<u8>)>> + '_ {
        self.entries.iter().map(|&(ks, kl, vs, vl)| {
            let k = self.keys[ks as usize..ks as usize + kl as usize].to_vec();
            let v = self.vals[vs as usize..vs as usize + vl as usize].to_vec();
            Ok((k, v))
        })
    }
}

#[inline]
pub(super) fn hnsw_edge_dist_and_deleted_fast(vvec: &[u8]) -> Option<(f64, bool)> {
    // Bytes 0..8: 8-byte RelationId header.
    // Bytes 8..22: fixarray(3) + fixmap(1) "Num" + fixmap(1) "Float" + f64(0xcb).
    const EDGE_PREFIX: [u8; 14] = [
        0x93, 0x81, 0xa3, b'N', b'u', b'm', 0x81, 0xa5, b'F', b'l', b'o', b'a', b't', 0xcb,
    ];
    // Bytes 22..30: 8-byte big-endian IEEE 754 f64 distance.
    // Bytes 30..35: fixstr(4) "Null" (DataValue::Null).
    const EDGE_NULL: [u8; 5] = [0xa4, b'N', b'u', b'l', b'l'];
    // Bytes 35..42: fixmap(1) "Bool" + false(0xc2)/true(0xc3).
    const BOOL_FALSE_TAIL: [u8; 7] = [0x81, 0xa4, b'B', b'o', b'o', b'l', 0xc2];
    const BOOL_TRUE_TAIL: [u8; 7] = [0x81, 0xa4, b'B', b'o', b'o', b'l', 0xc3];

    if vvec.len() != 42 || vvec[8..22] != EDGE_PREFIX || vvec[30..35] != EDGE_NULL {
        return None;
    }
    let is_deleted = if vvec[35..42] == BOOL_FALSE_TAIL {
        false
    } else if vvec[35..42] == BOOL_TRUE_TAIL {
        true
    } else {
        return None;
    };
    let dist = f64::from_be_bytes(vvec[22..30].try_into().ok()?);
    Some((dist, is_deleted))
}

/// The destination `(key, field, sub-vector)` of an edge row, decoded from the
/// part of its key after the scanned source prefix `[level, src..., field,
/// sub]` (write-path plan, D3: the source half is never decoded). `key_len` is
/// the base relation's key length. Errors as a corrupt edge row when the
/// suffix does not hold exactly `key_len + 2` values with integer field and
/// sub-vector positions.
pub(super) fn decode_edge_destination(suffix: &[u8], key_len: usize) -> Result<CompoundKey> {
    let mut vals = {
        let _t = timer(Counter::HnswAdjRows, Counter::HnswAdjDecodeNs);
        crate::data::tuple::decode_values_from_key_bytes(suffix, key_len + 2)
    };
    if vals.len() != key_len + 2 {
        bail!(
            "corrupt HNSW edge row: expected {} key fields, got {}",
            2 * key_len + 5,
            key_len + 3 + vals.len()
        );
    }
    let sub = vals[key_len + 1]
        .get_int()
        .ok_or_else(|| miette!("corrupt HNSW edge row: vector sub-index is not an integer"))?
        as i32;
    let idx = vals[key_len]
        .get_int()
        .ok_or_else(|| miette!("corrupt HNSW edge row: vector index is not an integer"))?
        as usize;
    vals.truncate(key_len);
    Ok((vals, idx, sub))
}

#[inline]
pub(super) fn hnsw_edge_is_deleted_fast(vvec: &[u8]) -> Option<bool> {
    hnsw_edge_dist_and_deleted_fast(vvec).map(|(_, del)| del)
}

/// Base rows an exact filtered rescan may read before giving up (0.19.2).
const FILTERED_EXACT_MAX_ROWS: usize = 200_000;

#[cfg(test)]
mod tests {
    use super::{
        hnsw_edge_dist_and_deleted_fast, hnsw_edge_is_deleted_fast, HnswDistance, VectorCache,
    };
    use crate::data::value::{DataValue, Vector};
    use ndarray::Array1;
    use rand::Rng;
    use std::collections::BTreeMap;

    #[test]
    fn test_random_level() {
        let m = 20;
        let mult = 1. / (m as f64).ln();
        let mut rng = rand::thread_rng();
        let mut collected = BTreeMap::new();
        for _ in 0..10000 {
            let uniform_num: f64 = rng.gen_range(0.0..1.0);
            let r = -uniform_num.ln() * mult;
            // the level is the largest integer smaller than r
            let level = -(r.floor() as i64);
            collected.entry(level).and_modify(|x| *x += 1).or_insert(1);
        }
        println!("{:?}", collected);
    }

    #[test]
    fn hnsw_edge_fast_path_matches_wire_format_and_rejects_corrupt_blobs() {
        let encode = |vals: &[DataValue]| -> Vec<u8> {
            let mut out = vec![0u8; 8];
            rmp_serde::encode::write(&mut out, vals).unwrap();
            out
        };
        let live = encode(&[DataValue::from(0.25f64), DataValue::Null, DataValue::from(false)]);
        assert_eq!(live.len(), 42);
        assert_eq!(hnsw_edge_is_deleted_fast(&live), Some(false));
        assert_eq!(hnsw_edge_dist_and_deleted_fast(&live), Some((0.25, false)));

        let deleted = encode(&[DataValue::from(1.75f64), DataValue::Null, DataValue::from(true)]);
        assert_eq!(deleted.len(), 42);
        assert_eq!(hnsw_edge_is_deleted_fast(&deleted), Some(true));
        assert_eq!(hnsw_edge_dist_and_deleted_fast(&deleted), Some((1.75, true)));

        // Self-edge carries Bytes(hash) instead of Null -> falls back.
        let self_edge = encode(&[
            DataValue::from(16.0f64),
            DataValue::Bytes(vec![1, 2, 3, 4]),
            DataValue::from(false),
        ]);
        assert_eq!(hnsw_edge_is_deleted_fast(&self_edge), None);

        // Truncated 7-byte blob ending in BOOL_FALSE_TAIL -> must fall back.
        assert_eq!(
            hnsw_edge_is_deleted_fast(&[0x81, 0xa4, b'B', b'o', b'o', b'l', 0xc2]),
            None
        );

        // Wrong arity ending in Bool(false) -> must fall back.
        let short_arity = encode(&[DataValue::from(false)]);
        assert_eq!(hnsw_edge_is_deleted_fast(&short_arity), None);

        // Bit-flipped distance header -> must fall back.
        let mut flipped = live.clone();
        flipped[8] ^= 0x01;
        assert_eq!(hnsw_edge_is_deleted_fast(&flipped), None);
    }

    #[test]
    fn cosine_f32_self_distance_is_zero_and_symmetric() {
        let vc = VectorCache::new(HnswDistance::Cosine);
        let v1 = Vector::F32(Array1::from_vec(
            (0..384).map(|i| ((i as f32) * 0.137).sin() + 0.01).collect(),
        ));
        let v2 = Vector::F32(Array1::from_vec(
            (0..384).map(|i| ((i as f32) * 0.293).cos() - 0.02).collect(),
        ));
        let self_d = vc.dist(&v1, &v1);
        assert_eq!(self_d, 0.0, "cosine self-distance must be exact 0.0");
        let d12 = vc.dist(&v1, &v2);
        let d21 = vc.dist(&v2, &v1);
        assert_eq!(d12, d21, "cosine distance must be symmetric");
        assert!((0.0..=2.0).contains(&d12));
    }
}
