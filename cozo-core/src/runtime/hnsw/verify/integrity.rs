/*
 * Copyright 2026, The Mnestic Authors.
 *
 * This Source Code Form is subject to the terms of the Mozilla Public License, v. 2.0.
 * If a copy of the MPL was not distributed with this file,
 * You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! Read-only HNSW integrity check behind `::hnsw verify <relation>:<index>`
//! (issue #56; design `docs/specs/hnsw-integrity-verification.md`).
//!
//! Unlike the first-error verifier it replaces, every violation becomes a
//! structured [`HnswFinding`] and the scan continues past it. The check runs
//! on whatever transaction it is given and never writes; the sysop gives it a
//! read transaction (a pinned snapshot on RocksDB).
//!
//! Layout v2 is checked in one ordered scan of the index's key range (`OUT`
//! records sort before the canary, the canary before `REV` rows, `REV` rows
//! before deferred-maintenance `PENDING` records, those before any undefined
//! tag), followed by one scan of the base relation. `PENDING` records are
//! read first in a short scan of their own, because the graph checks need to
//! know which rows are pending.
//! Memory is one map entry per `OUT` record plus its neighbour keys, charged to
//! the query memory budget when one is set. Layout v1 gets a reduced check
//! (one finding says so); `::reindex` upgrades it to v2.

use super::*;
use crate::data::json::JsonValue;
use crate::data::memcmp::checked_key_value_len;
use crate::data::tuple::{decode_values_from_key_bytes, ENCODED_KEY_MIN_LEN};
use crate::data::value::DataValue;
use crate::runtime::db::{MemBudget, Poison};
use crate::NamedRows;
use serde_json::json;
use std::time::{Duration, Instant};

/// Column names of `::hnsw verify` output, in order.
pub(crate) const HNSW_VERIFY_COLUMNS: [&str; 9] = [
    "index", "severity", "code", "layer", "vertex", "other", "detail", "action", "stats",
];

/// Severity of a finding. The order is the output order (errors first).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Severity {
    /// Structure broken: some reads or writes fail or return wrong results.
    Error,
    /// Recall or maintenance degraded; reads are correct.
    Warning,
    /// Informational.
    Info,
}

impl Severity {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Severity::Error => "error",
            Severity::Warning => "warning",
            Severity::Info => "info",
        }
    }
}

/// Recommended action for a finding. Ordered by strength: when findings
/// disagree, the summary recommends the strongest (`inspect` wins, because
/// `::reindex` would discard data it may not understand).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Action {
    /// Nothing to do.
    None,
    /// `::reindex <relation>` rebuilds the index and clears the damage.
    Reindex,
    /// Needs a human decision (e.g. data possibly written by a newer engine).
    Inspect,
}

impl Action {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Action::Reindex => "reindex",
            Action::Inspect => "inspect",
            Action::None => "none",
        }
    }
}

/// Stable finding codes. Documented in the design doc, §6.
pub(crate) mod code {
    pub(crate) const SUMMARY: &str = "hnsw.summary";
    pub(crate) const MISSING_VERTEX: &str = "hnsw.missing_vertex";
    pub(crate) const STALE_VECTOR: &str = "hnsw.stale_vector";
    pub(crate) const VERTEX_WITHOUT_ROW: &str = "hnsw.vertex_without_row";
    pub(crate) const DANGLING_NEIGHBOUR: &str = "hnsw.dangling_neighbour";
    pub(crate) const LAYER_GAP: &str = "hnsw.layer_gap";
    pub(crate) const REV_MISSING: &str = "hnsw.rev_missing";
    pub(crate) const REV_EXTRA: &str = "hnsw.rev_extra";
    pub(crate) const UNDECODABLE: &str = "hnsw.undecodable";
    pub(crate) const LAYOUT_MISMATCH: &str = "hnsw.layout_mismatch";
    pub(crate) const UNKNOWN_SUBSPACE: &str = "hnsw.unknown_subspace";
    pub(crate) const CANARY_INVALID: &str = "hnsw.canary_invalid";
    pub(crate) const DEGREE_OVER_CAP: &str = "hnsw.degree_over_cap";
    pub(crate) const MALFORMED_ADJACENCY: &str = "hnsw.malformed_adjacency";
    pub(crate) const DIVERSE_PREFIX_INVALID: &str = "hnsw.diverse_prefix_invalid";
    pub(crate) const ORPHAN: &str = "hnsw.orphan";
    pub(crate) const UNREACHABLE: &str = "hnsw.unreachable";
    pub(crate) const LIMITED_VERIFICATION: &str = "hnsw.limited_verification";
    pub(crate) const PENDING_IN_GRAPH: &str = "hnsw.pending_in_graph";
    pub(crate) const PENDING_STALE: &str = "hnsw.pending_stale";
    pub(crate) const PENDING_WITHOUT_ROW: &str = "hnsw.pending_without_row";
    pub(crate) const PENDING_UNEXPECTED: &str = "hnsw.pending_unexpected";
    pub(crate) const PENDING_OVER_CAP: &str = "hnsw.pending_over_cap";
}

// Finding details shared by both layouts.
const MSG_MISSING_VERTEX: &str =
    "base row holds a vector the index does not contain; search never returns it";
const MSG_VERTEX_WITHOUT_ROW: &str =
    "no current base row (passing the index filter) holds this vector; search fails when it reaches the vertex";
const MSG_DANGLING: &str =
    "neighbour has no record on this layer; search fails when it reaches the edge";
const MSG_REV_MISSING: &str =
    "edge has no REV row; removing the destination would leave a dangling edge";
const MSG_REV_EXTRA: &str =
    "REV row has no matching forward edge (removing the destination will fail)";
const MSG_LIMITED_V1: &str =
    "layout v1: checks vertex presence and vectors, degree caps, dangling edges, layer contiguity and reachability only; `::reindex` upgrades the index to layout v2";

fn classify(c: &'static str) -> (Severity, Action) {
    use code::*;
    match c {
        MISSING_VERTEX | STALE_VECTOR | VERTEX_WITHOUT_ROW | DANGLING_NEIGHBOUR | LAYER_GAP
        | REV_MISSING | REV_EXTRA | UNDECODABLE | LAYOUT_MISMATCH | PENDING_IN_GRAPH
        | PENDING_STALE | PENDING_WITHOUT_ROW | PENDING_UNEXPECTED => {
            (Severity::Error, Action::Reindex)
        }
        UNKNOWN_SUBSPACE => (Severity::Error, Action::Inspect),
        CANARY_INVALID
        | DEGREE_OVER_CAP
        | MALFORMED_ADJACENCY
        | DIVERSE_PREFIX_INVALID
        | ORPHAN
        | UNREACHABLE
        | PENDING_OVER_CAP => (Severity::Warning, Action::Reindex),
        LIMITED_VERIFICATION => (Severity::Info, Action::Reindex),
        _ => (Severity::Info, Action::None),
    }
}

/// One violation found by [`SessionTx::hnsw_integrity_check`].
#[derive(Debug, Clone)]
pub(crate) struct HnswFinding {
    pub(crate) severity: Severity,
    pub(crate) code: &'static str,
    pub(crate) action: Action,
    pub(crate) layer: Option<i64>,
    /// `[key, field, sub_index]` of the vertex concerned, or its raw key bytes
    /// when they do not decode.
    pub(crate) vertex: Option<DataValue>,
    /// Second vertex (the destination of an edge finding).
    pub(crate) other: Option<DataValue>,
    pub(crate) detail: String,
    /// Raw key bytes of `vertex` and `other`: a total order for the output.
    order: Vec<u8>,
}

/// Result of [`SessionTx::hnsw_integrity_check`].
#[derive(Debug, Clone)]
pub(crate) struct HnswIntegrityReport {
    pub(crate) layout_version: u8,
    /// Layer-0 vertices (one per indexed vector).
    pub(crate) layer0_vertices: usize,
    /// Vertex records over all layers (`OUT` records in v2, self rows in v1).
    pub(crate) vertex_records: usize,
    /// Neighbour entries over all layers.
    pub(crate) edges: usize,
    /// `REV` rows (v2 only).
    pub(crate) rev_rows: usize,
    /// Topmost layer (search starts there), `None` for an empty index.
    pub(crate) top_layer: Option<i64>,
    /// The vertex search starts from.
    pub(crate) entry_point: Option<DataValue>,
    /// Layer-0 vertices no path from the entry point reaches (any layer).
    pub(crate) unreachable: usize,
    /// Layer-0 vertices with no layer-0 in-edge.
    pub(crate) orphans: usize,
    pub(crate) base_rows_checked: usize,
    pub(crate) index_records_checked: usize,
    /// Deferred-maintenance `PENDING` records (rows not in the graph yet).
    pub(crate) pending_records: usize,
    pub(crate) diverse_prefix_checked: usize,
    /// The findings returned: the most severe first, at most `limit`.
    pub(crate) findings: Vec<HnswFinding>,
    /// All findings, including those not returned.
    pub(crate) findings_total: usize,
    pub(crate) errors: usize,
    pub(crate) warnings: usize,
    pub(crate) infos: usize,
    pub(crate) limit: usize,
    /// Strongest action over all error and warning findings, returned or
    /// not: `inspect` over `reindex` over `none`.
    pub(crate) action: Action,
    pub(crate) elapsed: Duration,
}

impl HnswIntegrityReport {
    pub(crate) fn truncated(&self) -> bool {
        self.findings_total > self.findings.len()
    }

    /// `::hnsw verify` output: the summary row, then one row per finding.
    pub(crate) fn into_named_rows(self, index: &str) -> NamedRows {
        let status = if self.errors > 0 {
            "errors"
        } else if self.warnings > 0 {
            "warnings"
        } else {
            "clean"
        };
        let mut detail = if status == "clean" {
            "clean".to_string()
        } else {
            format!("{} error(s), {} warning(s)", self.errors, self.warnings)
        };
        if self.truncated() {
            detail.push_str(&format!(
                "; showing {} of {} findings (raise `limit` to see more)",
                self.findings.len(),
                self.findings_total
            ));
        }
        let action = self.action;
        let stats = json!({
            "status": status,
            "layout_version": self.layout_version,
            "layer0_vertices": self.layer0_vertices,
            "vertex_records": self.vertex_records,
            "edges": self.edges,
            "rev_rows": self.rev_rows,
            "top_layer": self.top_layer,
            "entry_point": self.entry_point.clone().map(JsonValue::from),
            "unreachable": self.unreachable,
            "orphans": self.orphans,
            "base_rows_checked": self.base_rows_checked,
            "index_records_checked": self.index_records_checked,
            "pending_records": self.pending_records,
            "diverse_prefix_checked": self.diverse_prefix_checked,
            "errors": self.errors,
            "warnings": self.warnings,
            "infos": self.infos,
            "findings_total": self.findings_total,
            "findings_returned": self.findings.len(),
            "limit": self.limit,
            "truncated": self.truncated(),
            "elapsed_ms": self.elapsed.as_secs_f64() * 1000.0,
        });
        let mut rows = Vec::with_capacity(self.findings.len() + 1);
        rows.push(vec![
            DataValue::from(index),
            DataValue::from(Severity::Info.as_str()),
            DataValue::from(code::SUMMARY),
            DataValue::Null,
            DataValue::Null,
            DataValue::Null,
            DataValue::from(detail),
            DataValue::from(action.as_str()),
            DataValue::from(stats),
        ]);
        for f in self.findings {
            rows.push(vec![
                DataValue::from(index),
                DataValue::from(f.severity.as_str()),
                DataValue::from(f.code),
                f.layer.map(DataValue::from).unwrap_or(DataValue::Null),
                f.vertex.unwrap_or(DataValue::Null),
                f.other.unwrap_or(DataValue::Null),
                DataValue::from(f.detail),
                DataValue::from(f.action.as_str()),
                DataValue::Null,
            ]);
        }
        NamedRows::new(
            HNSW_VERIFY_COLUMNS.iter().map(|s| s.to_string()).collect(),
            rows,
        )
    }
}

/// A vertex reference for a finding, decoded only when the finding is made.
enum VRef<'a> {
    Raw(&'a [u8]),
    Ck(&'a CompoundKey),
    /// Raw tuple-key bytes of a base row (`PENDING` findings): reported as
    /// `[key, null, null]`.
    Row(&'a [u8]),
}

/// Bounded finding collector: keeps the `limit` first findings in output
/// order, counts all of them.
struct Collector<'p> {
    key_len: usize,
    col_names: Vec<String>,
    limit: usize,
    kept: Vec<HnswFinding>,
    total: usize,
    by_severity: [usize; 3],
    poison: &'p Poison,
    ticks: usize,
    action: Action,
    /// Estimated bytes of `kept`, charged to the memory budget.
    kept_bytes: usize,
}

const POISON_CHECK_EVERY: usize = 1024;

impl<'p> Collector<'p> {
    fn new(orig: &RelationHandle, limit: usize, poison: &'p Poison) -> Self {
        Self {
            key_len: orig.index_key_len(),
            col_names: orig
                .metadata
                .keys
                .iter()
                .chain(orig.metadata.non_keys.iter())
                .map(|c| c.name.to_string())
                .collect(),
            limit,
            kept: Vec::new(),
            total: 0,
            by_severity: [0; 3],
            poison,
            ticks: 0,
            action: Action::None,
            kept_bytes: 0,
        }
    }

    /// Estimated heap bytes of a kept finding (memory budget).
    fn finding_bytes(f: &HnswFinding) -> usize {
        std::mem::size_of::<HnswFinding>() + f.detail.len() + 3 * f.order.len() + 64
    }

    /// Kill, timeout and memory-budget check, every `POISON_CHECK_EVERY` calls.
    #[inline]
    fn tick(&mut self) -> Result<()> {
        self.ticks += 1;
        if self.ticks % POISON_CHECK_EVERY == 0 {
            self.poison.check()?;
        }
        Ok(())
    }

    #[inline]
    fn charge(&self, bytes: usize) {
        if let Some(mem) = &self.poison.mem {
            mem.charge(bytes);
        }
    }

    fn ck_value(&self, ck: &CompoundKey) -> DataValue {
        let field = self
            .col_names
            .get(ck.1)
            .map(|n| DataValue::from(n.as_str()))
            .unwrap_or_else(|| DataValue::from(ck.1 as i64));
        DataValue::List(vec![
            DataValue::List(ck.0.clone()),
            field,
            DataValue::from(ck.2 as i64),
        ])
    }

    fn vref(&self, r: &VRef<'_>) -> (DataValue, Vec<u8>) {
        match r {
            VRef::Raw(raw) => match strict_ck(raw, self.key_len) {
                Some(ck) => (self.ck_value(&ck), raw.to_vec()),
                None => (DataValue::Bytes(raw.to_vec()), raw.to_vec()),
            },
            VRef::Ck(ck) => (
                self.ck_value(ck),
                layout_v2::encode_compound_key(ck)
                    .map(|(b, _)| b)
                    .unwrap_or_default(),
            ),
            VRef::Row(raw) => match checked_values_len(raw, self.key_len) {
                Some(n) if n == raw.len() => (
                    DataValue::List(vec![
                        DataValue::List(decode_values_from_key_bytes(raw, self.key_len)),
                        DataValue::Null,
                        DataValue::Null,
                    ]),
                    raw.to_vec(),
                ),
                _ => (DataValue::Bytes(raw.to_vec()), raw.to_vec()),
            },
        }
    }

    fn add(
        &mut self,
        c: &'static str,
        layer: Option<i64>,
        vertex: Option<VRef<'_>>,
        other: Option<VRef<'_>>,
        detail: String,
    ) {
        let (severity, action) = classify(c);
        let mut order = Vec::new();
        let vertex = vertex.map(|r| {
            let (v, b) = self.vref(&r);
            order.extend_from_slice(&b);
            v
        });
        let other = other.map(|r| {
            let (v, b) = self.vref(&r);
            order.push(0);
            order.extend_from_slice(&b);
            v
        });
        self.total += 1;
        self.by_severity[severity as usize] += 1;
        if severity != Severity::Info {
            self.action = self.action.max(action);
        }
        let finding = HnswFinding {
            severity,
            code: c,
            action,
            layer,
            vertex,
            other,
            detail,
            order,
        };
        let bytes = Self::finding_bytes(&finding);
        self.kept_bytes += bytes;
        self.charge(bytes);
        self.kept.push(finding);
        if self.kept.len() > self.limit.saturating_mul(2).max(1024) {
            self.compact();
        }
    }

    fn compact(&mut self) {
        self.kept.sort_by(|a, b| {
            (a.severity, a.code, a.layer, &a.order, &a.detail)
                .cmp(&(b.severity, b.code, b.layer, &b.order, &b.detail))
        });
        if self.kept.len() > self.limit {
            let freed: usize = self.kept[self.limit..]
                .iter()
                .map(Self::finding_bytes)
                .sum();
            self.kept.truncate(self.limit);
            self.release(freed);
        }
    }

    fn release(&mut self, bytes: usize) {
        self.kept_bytes -= bytes;
        if let Some(mem) = &self.poison.mem {
            mem.debit(bytes);
        }
    }

    /// Drop every finding so far (a layout mismatch makes them meaningless).
    fn clear(&mut self) {
        self.kept.clear();
        self.release(self.kept_bytes);
        self.total = 0;
        self.by_severity = [0; 3];
        self.action = Action::None;
    }

    fn finish(mut self, mut report: HnswIntegrityReport, started: Instant) -> HnswIntegrityReport {
        self.compact();
        report.findings = self.kept;
        report.findings_total = self.total;
        report.errors = self.by_severity[0];
        report.warnings = self.by_severity[1];
        report.infos = self.by_severity[2];
        report.limit = self.limit;
        report.action = self.action;
        report.elapsed = started.elapsed();
        report
    }
}

/// Byte length of `n` well-formed memcmp values at the start of `bs`.
fn checked_values_len(bs: &[u8], n: usize) -> Option<usize> {
    let mut off = 0;
    for _ in 0..n {
        off += checked_key_value_len(bs.get(off..)?)?;
    }
    Some(off)
}

/// Decode raw compound-key bytes, or `None` when they are not exactly
/// `key_len + 2` well-formed values. Never panics on damaged bytes.
fn strict_ck(raw: &[u8], key_len: usize) -> Option<CompoundKey> {
    if checked_values_len(raw, key_len + 2)? != raw.len() {
        return None;
    }
    layout_v2::decode_compound_key(raw, key_len).ok()
}

/// A neighbour entry's key bytes are a well-formed vertex key: `key_len`
/// values ending at `tuple_key_len`, then integer field and sub-index values,
/// nothing after. Cheap (no allocation); never panics.
fn entry_ok(e: &layout_v2::V2NeighbourEntry, key_len: usize) -> bool {
    let kb = e.key_bytes.as_slice();
    let tlen = e.tuple_key_len as usize;
    checked_values_len(kb, key_len) == Some(tlen)
        && checked_values_len(&kb[tlen..], 2) == Some(kb.len() - tlen)
        && layout_v2::decode_field_and_sub(&kb[tlen..]).is_ok()
}

/// Split the part of a `REV` key after its tag into `(layer, dst, src)`.
fn split_rev(bytes: &[u8], key_len: usize) -> Option<(i64, &[u8], &[u8])> {
    let n = checked_key_value_len(bytes)?;
    let layer = DataValue::decode_from_key(&bytes[..n]).0.get_int()?;
    if layer > 0 {
        return None;
    }
    let rest = &bytes[n..];
    let dst_len = checked_values_len(rest, key_len + 2)?;
    let (dst, src) = rest.split_at(dst_len);
    if src.is_empty() {
        return None;
    }
    Some((layer, dst, src))
}

/// `diverse_prefix` (V9) of one `OUT` record at `(layer, raw)`: each prefix
/// neighbour must be no closer to an earlier one than to the vertex. Returns
/// whether the check ran (it is skipped when a prefix vector cannot be read).
fn check_diverse_prefix(
    tx: &SessionTx<'_>,
    orig: &RelationHandle,
    vec_cache: &mut VectorCache<'_, '_>,
    prefix: &[layout_v2::V2NeighbourEntry],
    (layer, raw): (i64, &[u8]),
    col: &mut Collector<'_>,
) -> bool {
    // The vector fetch decodes the entries' keys (and panics on damaged
    // bytes); damaged entries are reported by the adjacency pass instead.
    if !prefix.iter().all(|e| entry_ok(e, col.key_len)) {
        return false;
    }
    let keys: Vec<(Vec<u8>, u16)> = prefix
        .iter()
        .map(|e| (e.key_bytes.clone(), e.tuple_key_len))
        .collect();
    if vec_cache.ensure_raw_keys(&keys, orig, tx).is_err() {
        return false;
    }
    let mut prev: Vec<(&Vector, f64)> = Vec::with_capacity(prefix.len());
    for e in prefix {
        let v = vec_cache.get_raw_key(&e.key_bytes);
        let vn = vec_cache.vec_norm_sq(v);
        for &(pv, pn) in &prev {
            let d_prev = vec_cache.dist_with_both_norms(pv, pn, v, vn);
            if distance_is_closer(d_prev, e.dist) {
                col.add(
                    code::DIVERSE_PREFIX_INVALID,
                    Some(layer),
                    Some(VRef::Raw(raw)),
                    Some(VRef::Raw(&e.key_bytes)),
                    format!(
                        "diverse_prefix is flagged valid, but an earlier prefix neighbour is \
                         closer ({d_prev}) than the stored distance ({})",
                        e.dist
                    ),
                );
                return true;
            }
        }
        prev.push((v, vn));
    }
    true
}

/// Per-vertex state of the v2 scan.
struct V2Vertex {
    /// `None` when the record (key or value) does not decode: the vertex is
    /// known to exist but nothing else about it is checked.
    hash: Option<[u8; 32]>,
    /// Neighbour keys and whether a `REV` row matched each edge.
    out: Option<Vec<(Vec<u8>, bool)>>,
    /// A current base row holds this (layer-0) vector.
    base_seen: bool,
}

impl V2Vertex {
    /// A vertex whose record does not decode.
    const DAMAGED: V2Vertex = V2Vertex {
        hash: None,
        out: None,
        base_seen: false,
    };
}

enum Canary {
    Absent,
    Undecodable,
    Present(V2CanaryRecord),
}

fn empty_report(layout_version: u8) -> HnswIntegrityReport {
    HnswIntegrityReport {
        layout_version,
        layer0_vertices: 0,
        vertex_records: 0,
        edges: 0,
        rev_rows: 0,
        top_layer: None,
        entry_point: None,
        unreachable: 0,
        orphans: 0,
        base_rows_checked: 0,
        index_records_checked: 0,
        pending_records: 0,
        diverse_prefix_checked: 0,
        findings: vec![],
        findings_total: 0,
        errors: 0,
        warnings: 0,
        infos: 0,
        limit: 0,
        action: Action::None,
        elapsed: Duration::ZERO,
    }
}

/// Every vector the base relation holds now that the index should contain:
/// `(row tuple key, compound key, vector)`, passed to `f` row by row.
fn for_each_base_vector(
    tx: &SessionTx<'_>,
    orig: &RelationHandle,
    manifest: &HnswIndexManifest,
    filter: Option<&Vec<Bytecode>>,
    col: &mut Collector<'_>,
    mut f: impl FnMut(&mut Collector<'_>, CompoundKey, &Vector) -> Result<()>,
) -> Result<usize> {
    let key_len = orig.index_key_len();
    let mut rows = 0usize;
    let mut stack = Vec::new();
    for row in orig.scan_current(tx) {
        let tuple = row?;
        rows += 1;
        col.tick()?;
        if let Some(code) = filter {
            if !eval_bytecode_pred(code, &tuple, &mut stack, Default::default())? {
                continue;
            }
        }
        for &field in &manifest.vec_fields {
            match tuple.get(field) {
                Some(DataValue::Vec(v)) => f(col, (tuple[..key_len].to_vec(), field, -1), v)?,
                Some(DataValue::List(l)) => {
                    for (sidx, el) in l.iter().enumerate() {
                        if let DataValue::Vec(v) = el {
                            f(col, (tuple[..key_len].to_vec(), field, sidx as i32), v)?;
                        }
                    }
                }
                _ => {}
            }
        }
    }
    Ok(rows)
}

/// Layer-0 vertices reachable from `start` over layer-0 edges. Search
/// descends the upper layers greedily to one layer-0 vertex and explores
/// only layer-0 edges from there, so an upper-layer edge proves nothing about
/// what an exhaustive search returns. (Through 0.21.0 this walked the union
/// of all layers and missed vertices only an upper-layer edge led to.)
fn reachable<'a, V>(
    layers: &'a BTreeMap<i64, FxHashMap<Vec<u8>, V>>,
    start: &'a [u8],
    out_of: impl Fn(&'a V) -> Option<&'a [(Vec<u8>, bool)]>,
) -> FxHashSet<&'a [u8]> {
    let mut seen: FxHashSet<&[u8]> = FxHashSet::default();
    let Some(adj) = layers.get(&0) else {
        return seen;
    };
    let mut q = VecDeque::new();
    seen.insert(start);
    q.push_back(start);
    while let Some(u) = q.pop_front() {
        let Some(list) = adj.get(u).and_then(&out_of) else {
            continue;
        };
        for (dst, _) in list {
            if adj.contains_key(dst.as_slice()) && seen.insert(dst.as_slice()) {
                q.push_back(dst.as_slice());
            }
        }
    }
    seen
}

/// Orphan and unreachable findings over layer 0; returns `(orphans, unreachable)`.
fn reachability_findings<V>(
    col: &mut Collector<'_>,
    layers: &BTreeMap<i64, FxHashMap<Vec<u8>, V>>,
    entry: Option<&[u8]>,
    out_of: impl Fn(&V) -> Option<&[(Vec<u8>, bool)]> + Copy,
) -> Result<(usize, usize)> {
    let Some(l0) = layers.get(&0) else {
        return Ok((0, 0));
    };
    // The in-degree, orphan and BFS sets below hold one slice per vertex.
    let set_bytes = 32 * (2 * l0.len() + layers.values().map(|m| m.len()).sum::<usize>());
    col.charge(set_bytes);
    col.poison.check()?;
    let mut orphan_keys: FxHashSet<&[u8]> = FxHashSet::default();
    if l0.len() > 1 {
        let mut in_deg: FxHashSet<&[u8]> = FxHashSet::default();
        for v in l0.values() {
            if let Some(list) = out_of(v) {
                for (dst, _) in list {
                    in_deg.insert(dst.as_slice());
                }
            }
        }
        for k in l0.keys() {
            if !in_deg.contains(k.as_slice()) {
                orphan_keys.insert(k.as_slice());
            }
        }
    }
    let seen = match entry {
        Some(ep) => reachable(layers, ep, out_of),
        None => FxHashSet::default(),
    };
    let mut unreachable = 0usize;
    for k in l0.keys() {
        col.tick()?;
        let orphan = orphan_keys.contains(k.as_slice());
        if orphan {
            col.add(
                code::ORPHAN,
                Some(0),
                Some(VRef::Raw(k)),
                None,
                "no layer-0 vertex links to this one, so search cannot reach it on layer 0"
                    .to_string(),
            );
        }
        if !seen.contains(k.as_slice()) {
            unreachable += 1;
            if !orphan {
                col.add(
                    code::UNREACHABLE,
                    Some(0),
                    Some(VRef::Raw(k)),
                    None,
                    "no path from the entry point reaches this vertex; search cannot return it"
                        .to_string(),
                );
            }
        }
    }
    if let Some(mem) = &col.poison.mem {
        mem.debit(set_bytes);
    }
    Ok((orphan_keys.len(), unreachable))
}

impl SessionTx<'_> {
    /// Read-only integrity check of one HNSW index on `orig` (both layouts):
    /// structured findings instead of the first error. Engine errors (a
    /// failing base-row read, `::kill`, the time or memory budget in `poison`)
    /// still abort with `Err`.
    ///
    /// `exempt_tuple_keys` (raw memcmp tuple-key bytes) exempts rows from the
    /// base-parity checks only (vertex presence, base-row `vec_hash`,
    /// `diverse_prefix` vectors): the hook for deferred-maintenance `PENDING`
    /// rows, whose graph state may lag the base relation. Structural checks
    /// apply to every vertex.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn hnsw_integrity_check(
        &self,
        orig: &RelationHandle,
        idx: &RelationHandle,
        manifest: &HnswIndexManifest,
        filter: Option<&Vec<Bytecode>>,
        exempt_tuple_keys: &FxHashSet<Vec<u8>>,
        limit: usize,
        poison: &Poison,
    ) -> Result<HnswIntegrityReport> {
        let started = Instant::now();
        poison.check()?;
        let mut col = Collector::new(orig, limit, poison);
        let report = if manifest.is_layout_v2()? {
            self.hnsw_integrity_v2(orig, idx, manifest, filter, exempt_tuple_keys, &mut col)?
        } else {
            self.hnsw_integrity_v1(orig, idx, manifest, filter, &mut col)?
        };
        poison.check()?;
        Ok(col.finish(report, started))
    }

    fn hnsw_integrity_v2(
        &self,
        orig: &RelationHandle,
        idx: &RelationHandle,
        manifest: &HnswIndexManifest,
        filter: Option<&Vec<Bytecode>>,
        exempt: &FxHashSet<Vec<u8>>,
        col: &mut Collector<'_>,
    ) -> Result<HnswIntegrityReport> {
        let key_len = orig.index_key_len();
        let mut rep = empty_report(HNSW_LAYOUT_V2);
        // Deferred maintenance (spec `hnsw-deferred-maintenance.md` §2): a row
        // is in the graph, in PENDING, or neither. Pending rows are exempt from
        // the base-parity checks; their records are checked against the base
        // relation below.
        let pending = self.hnsw_integrity_pending(orig, idx, col)?;
        rep.pending_records = pending.len();
        let merged_exempt;
        let exempt = if manifest.deferred_maintenance && !pending.is_empty() {
            merged_exempt = exempt
                .iter()
                .cloned()
                .chain(pending.keys().cloned())
                .collect::<FxHashSet<Vec<u8>>>();
            &merged_exempt
        } else {
            exempt
        };
        let mut layers: BTreeMap<i64, FxHashMap<Vec<u8>, V2Vertex>> = BTreeMap::new();
        let mut first_out: Option<(i64, Vec<u8>)> = None;
        let mut canary = Canary::Absent;
        let (mut undecodable_out, mut v1_shaped) = (0usize, 0usize);
        let mut vec_cache = VectorCache::new(manifest.distance);
        let tuple_exempt = |raw: &[u8]| -> bool {
            !exempt.is_empty()
                && checked_values_len(raw, key_len)
                    .is_some_and(|tlen| exempt.contains(&raw[..tlen]))
        };

        // One ordered pass over the whole index key range.
        let lo = idx.id.0.to_be_bytes().to_vec();
        let hi = idx.id.next().0.to_be_bytes().to_vec();
        self.idx_range_visit(idx, &lo, &hi, &mut |k, v| {
            col.tick()?;
            rep.index_records_checked += 1;
            let tail = &k[ENCODED_KEY_MIN_LEN.min(k.len())..];
            // Key bytes may be damaged: check the encoding before decoding.
            let decoded = checked_key_value_len(tail)
                .map(|n| (DataValue::decode_from_key(&tail[..n]).0, &tail[n..]));
            let tag = decoded
                .as_ref()
                .and_then(|(t, rest)| t.get_int().map(|t| (t, *rest)));
            match tag {
                // ---- OUT(layer, vertex)
                Some((layer, raw)) if layer <= 0 && !raw.is_empty() => {
                    rep.vertex_records += 1;
                    if first_out.is_none() {
                        first_out = Some((layer, raw.to_vec()));
                    }
                    col.charge(raw.len() + 96);
                    let adj = layers.entry(layer).or_default();
                    let undecodable = |v1_shaped: &mut usize| {
                        // Layout-1 edge rows decode as a short value tuple.
                        if try_decode_val_only(k, v).is_ok_and(|t| t.len() >= 3) {
                            *v1_shaped += 1;
                        }
                    };
                    if strict_ck(raw, key_len).is_none() {
                        undecodable(&mut v1_shaped);
                        col.add(
                            code::UNDECODABLE,
                            Some(layer),
                            Some(VRef::Raw(raw)),
                            None,
                            "OUT record key does not decode to a vertex key".to_string(),
                        );
                        undecodable_out += 1;
                        adj.insert(raw.to_vec(), V2Vertex::DAMAGED);
                        return Ok(true);
                    }
                    let rec = match V2VertexRecord::decode(v) {
                        Ok(rec) => rec,
                        Err(e) => {
                            undecodable_out += 1;
                            undecodable(&mut v1_shaped);
                            col.add(
                                code::UNDECODABLE,
                                Some(layer),
                                Some(VRef::Raw(raw)),
                                None,
                                format!("OUT record value does not decode: {e}"),
                            );
                            adj.insert(raw.to_vec(), V2Vertex::DAMAGED);
                            return Ok(true);
                        }
                    };
                    let cap = if layer == 0 {
                        manifest.m_max0
                    } else {
                        manifest.m_max
                    };
                    if rec.entries.len() > cap {
                        col.add(
                            code::DEGREE_OVER_CAP,
                            Some(layer),
                            Some(VRef::Raw(raw)),
                            None,
                            format!("degree {} exceeds the layer cap {}", rec.entries.len(), cap),
                        );
                    }
                    if rec
                        .entries
                        .windows(2)
                        .any(|w| w[0].sort_key() > w[1].sort_key())
                    {
                        col.add(
                            code::MALFORMED_ADJACENCY,
                            Some(layer),
                            Some(VRef::Raw(raw)),
                            None,
                            "neighbour entries are not sorted by (distance, key)".to_string(),
                        );
                    }
                    let mut out = Vec::with_capacity(rec.entries.len());
                    let mut seen_nbs: FxHashSet<&[u8]> = FxHashSet::default();
                    let mut edge_bytes = 0usize;
                    for e in &rec.entries {
                        if !entry_ok(e, key_len) {
                            col.add(
                                code::UNDECODABLE,
                                Some(layer),
                                Some(VRef::Raw(raw)),
                                Some(VRef::Raw(&e.key_bytes)),
                                "neighbour entry key does not decode to a vertex key".to_string(),
                            );
                            continue;
                        }
                        if e.key_bytes.as_slice() == raw {
                            col.add(
                                code::MALFORMED_ADJACENCY,
                                Some(layer),
                                Some(VRef::Raw(raw)),
                                None,
                                "the vertex lists itself as a neighbour".to_string(),
                            );
                            continue;
                        }
                        if !seen_nbs.insert(e.key_bytes.as_slice()) {
                            col.add(
                                code::MALFORMED_ADJACENCY,
                                Some(layer),
                                Some(VRef::Raw(raw)),
                                Some(VRef::Raw(&e.key_bytes)),
                                "duplicate neighbour entry".to_string(),
                            );
                            continue;
                        }
                        edge_bytes += e.key_bytes.len() + 32;
                        out.push((e.key_bytes.clone(), false));
                    }
                    col.charge(edge_bytes);
                    rep.edges += rec.entries.len();

                    // diverse_prefix soundness (V9), skipped when it touches an
                    // exempt row or a vector that cannot be read (reported by
                    // the presence checks instead).
                    if rec.diverse_prefix_valid() && rec.diverse_prefix > 0 {
                        let n = (rec.diverse_prefix as usize).min(rec.entries.len());
                        let prefix = &rec.entries[..n];
                        let touches_exempt = !exempt.is_empty()
                            && (tuple_exempt(raw)
                                || prefix.iter().any(|e| exempt.contains(e.tuple_key_bytes())));
                        if !touches_exempt {
                            if vec_cache.raw_cache.len() > 8192 {
                                vec_cache = VectorCache::new(manifest.distance);
                            }
                            let pos = (layer, raw);
                            if check_diverse_prefix(self, orig, &mut vec_cache, prefix, pos, col) {
                                rep.diverse_prefix_checked += 1;
                            }
                        }
                    }
                    adj.insert(
                        raw.to_vec(),
                        V2Vertex {
                            hash: Some(rec.vec_hash),
                            out: Some(out),
                            base_seen: false,
                        },
                    );
                }
                // ---- canary
                Some((t, rest)) if t == layout_v2::V2_CANARY_TAG && rest.is_empty() => {
                    match V2CanaryRecord::decode(v) {
                        Ok(c) => canary = Canary::Present(c),
                        Err(e) => {
                            canary = Canary::Undecodable;
                            col.add(
                                code::UNDECODABLE,
                                None,
                                None,
                                None,
                                format!("canary record does not decode: {e}"),
                            );
                        }
                    }
                }
                // ---- REV(layer, dst, src)
                Some((t, rest)) if t == layout_v2::V2_REV_TAG => {
                    rep.rev_rows += 1;
                    if !v.is_empty() {
                        col.add(
                            code::UNDECODABLE,
                            None,
                            None,
                            None,
                            format!("REV row has a {}-byte value (expected empty)", v.len()),
                        );
                    }
                    let Some((layer, dst, src)) = split_rev(rest, key_len) else {
                        col.add(
                            code::UNDECODABLE,
                            None,
                            None,
                            None,
                            "REV key does not decode to (layer, destination, source)".to_string(),
                        );
                        return Ok(true);
                    };
                    match layers.get_mut(&layer).and_then(|adj| adj.get_mut(src)) {
                        // The source record is undecodable: its edges are unknown.
                        Some(V2Vertex { out: None, .. }) => return Ok(true),
                        Some(V2Vertex {
                            out: Some(list), ..
                        }) => {
                            if let Some(slot) = list.iter_mut().find(|(d, _)| d.as_slice() == dst) {
                                slot.1 = true;
                                return Ok(true);
                            }
                        }
                        None => {}
                    }
                    // Unmatched: a malformed key, or a reverse edge with no forward edge.
                    let strict = |b: &[u8]| {
                        strict_ck(b, key_len)
                            .and_then(|ck| layout_v2::encode_compound_key(&ck).ok())
                            .is_some_and(|(re, _)| re == b)
                    };
                    if strict(dst) && strict(src) {
                        col.add(
                            code::REV_EXTRA,
                            Some(layer),
                            Some(VRef::Raw(src)),
                            Some(VRef::Raw(dst)),
                            MSG_REV_EXTRA.to_string(),
                        );
                    } else {
                        col.add(
                            code::UNDECODABLE,
                            Some(layer),
                            None,
                            None,
                            "REV key does not decode to two vertex keys".to_string(),
                        );
                    }
                }
                // ---- PENDING(tuple key): read by `hnsw_integrity_pending`.
                Some((t, _)) if t == layout_v2::V2_PENDING_TAG => {}
                // ---- a defined tag with a malformed key: an OUT key with no
                // vertex part, or a canary-tag key with trailing bytes.
                Some((t, _)) if t <= layout_v2::V2_CANARY_TAG => {
                    col.add(
                        code::UNDECODABLE,
                        (t <= 0).then_some(t),
                        None,
                        None,
                        if t <= 0 {
                            "OUT key has no vertex part".to_string()
                        } else {
                            "canary-tag key has trailing bytes".to_string()
                        },
                    );
                }
                // ---- the key's leading value does not decode at all
                None if decoded.is_none() => {
                    col.add(
                        code::UNDECODABLE,
                        None,
                        None,
                        None,
                        format!("index key does not decode ({} bytes)", k.len()),
                    );
                }
                // ---- a genuinely undefined tag
                other => {
                    col.add(
                        code::UNKNOWN_SUBSPACE,
                        None,
                        None,
                        None,
                        format!(
                            "record under an undefined key tag {} ({} key bytes, {} value \
                             bytes); possibly written by a newer engine; reads of the index \
                             relation fail on it",
                            match (other, &decoded) {
                                (Some((t, _)), _) => t.to_string(),
                                (None, Some((t, _))) => format!("{t:?}"),
                                (None, None) => "(none)".to_string(),
                            },
                            k.len(),
                            v.len()
                        ),
                    );
                }
            }
            Ok(true)
        })?;
        drop(vec_cache);
        col.poison.check()?;

        rep.layer0_vertices = layers.get(&0).map_or(0, |m| m.len());
        rep.top_layer = first_out.as_ref().map(|(l, _)| *l);
        rep.entry_point = first_out
            .as_ref()
            .map(|(_, raw)| col.vref(&VRef::Raw(raw)).0);

        // Manifest says v2, the records are v1 edge rows (D15): nothing else is meaningful.
        if rep.vertex_records > 0 && undecodable_out == rep.vertex_records && v1_shaped > 0 {
            col.clear();
            col.add(
                code::LAYOUT_MISMATCH,
                None,
                None,
                None,
                "the manifest says layout 2 but the stored records are layout-1 edge rows"
                    .to_string(),
            );
            return Ok(rep);
        }

        // Canary (V4).
        match (&rep.top_layer, &canary) {
            (_, Canary::Undecodable) | (None, Canary::Absent) => {}
            (None, Canary::Present(_)) => col.add(
                code::CANARY_INVALID,
                None,
                None,
                None,
                "canary present in an empty index".to_string(),
            ),
            (Some(top), Canary::Absent) => col.add(
                code::CANARY_INVALID,
                Some(*top),
                None,
                None,
                "canary missing from a non-empty index".to_string(),
            ),
            (Some(top), Canary::Present(c)) => {
                if c.top_level != *top {
                    col.add(
                        code::CANARY_INVALID,
                        Some(c.top_level),
                        None,
                        None,
                        format!(
                            "canary names top layer {} but the top layer is {}",
                            c.top_level, top
                        ),
                    );
                } else if !layers
                    .get(top)
                    .is_some_and(|m| m.contains_key(&c.ep_key_bytes))
                {
                    col.add(
                        code::CANARY_INVALID,
                        Some(*top),
                        Some(VRef::Raw(&c.ep_key_bytes)),
                        None,
                        "canary names an entry point with no record on the top layer".to_string(),
                    );
                }
            }
        }

        // Edges (V3 missing half, V6), layer contiguity (V7), cross-layer hash (V8).
        let l0 = layers.get(&0);
        for (&layer, adj) in &layers {
            for (raw, vx) in adj {
                col.tick()?;
                let Some(list) = &vx.out else { continue };
                for (dst, matched) in list {
                    if !adj.contains_key(dst.as_slice()) {
                        col.add(
                            code::DANGLING_NEIGHBOUR,
                            Some(layer),
                            Some(VRef::Raw(raw)),
                            Some(VRef::Raw(dst)),
                            MSG_DANGLING.to_string(),
                        );
                    } else if !matched {
                        col.add(
                            code::REV_MISSING,
                            Some(layer),
                            Some(VRef::Raw(raw)),
                            Some(VRef::Raw(dst)),
                            MSG_REV_MISSING.to_string(),
                        );
                    }
                }
                if layer < 0 {
                    if !layers
                        .get(&(layer + 1))
                        .is_some_and(|m| m.contains_key(raw))
                    {
                        col.add(
                            code::LAYER_GAP,
                            Some(layer),
                            Some(VRef::Raw(raw)),
                            None,
                            format!("vertex has no record on layer {}", layer + 1),
                        );
                    }
                    let l0_hash = l0.and_then(|m| m.get(raw)).and_then(|v| v.hash);
                    if let (Some(h0), Some(h)) = (l0_hash, vx.hash) {
                        if h0 != h {
                            col.add(
                                code::STALE_VECTOR,
                                Some(layer),
                                Some(VRef::Raw(raw)),
                                None,
                                "vec_hash on this layer differs from layer 0".to_string(),
                            );
                        }
                    }
                }
            }
        }

        // Base parity (V5, V8 base half).
        let l0_mut = layers.entry(0).or_default();
        rep.base_rows_checked =
            for_each_base_vector(self, orig, manifest, filter, col, |col, ck, vec| {
                let (raw, tlen) = layout_v2::encode_compound_key(&ck)?;
                let is_exempt = !exempt.is_empty() && exempt.contains(&raw[..tlen as usize]);
                match l0_mut.get_mut(&raw) {
                    None => {
                        if !is_exempt {
                            col.add(
                                code::MISSING_VERTEX,
                                Some(0),
                                Some(VRef::Ck(&ck)),
                                None,
                                MSG_MISSING_VERTEX.to_string(),
                            );
                        }
                    }
                    Some(vx) => {
                        vx.base_seen = true;
                        if let Some(h) = vx.hash {
                            if !is_exempt && h.as_slice() != vec.get_hash().as_ref() {
                                col.add(
                                    code::STALE_VECTOR,
                                    Some(0),
                                    Some(VRef::Ck(&ck)),
                                    None,
                                    "the base row's vector changed after the vertex was linked"
                                        .to_string(),
                                );
                            }
                        }
                    }
                }
                Ok(())
            })?;
        for (raw, vx) in l0_mut.iter() {
            if vx.out.is_some() && !vx.base_seen && !tuple_exempt(raw) {
                col.add(
                    code::VERTEX_WITHOUT_ROW,
                    Some(0),
                    Some(VRef::Raw(raw)),
                    None,
                    MSG_VERTEX_WITHOUT_ROW.to_string(),
                );
            }
        }
        if l0_mut.is_empty() {
            layers.remove(&0);
        }

        self.hnsw_integrity_pending_checks(orig, manifest, &pending, &layers, col)?;

        // Reachability (W1).
        let (orphans, unreachable) = reachability_findings(
            col,
            &layers,
            first_out.as_ref().map(|(_, raw)| raw.as_slice()),
            |v: &V2Vertex| v.out.as_deref(),
        )?;
        rep.orphans = orphans;
        rep.unreachable = unreachable;
        Ok(rep)
    }

    /// Read every `PENDING` record of the index: raw tuple key to record, or
    /// to `None` when the value does not decode. Undecodable keys and values
    /// are reported here.
    #[allow(clippy::type_complexity)]
    fn hnsw_integrity_pending(
        &self,
        orig: &RelationHandle,
        idx: &RelationHandle,
        col: &mut Collector<'_>,
    ) -> Result<BTreeMap<Vec<u8>, Option<layout_v2::V2PendingRecord>>> {
        let key_len = orig.index_key_len();
        let manifest = orig
            .hnsw_indices
            .values()
            .find(|(h, _)| h.id == idx.id)
            .map(|(_, m)| (m.dtype, m.vec_dim));
        let mut out = BTreeMap::new();
        let (lo, hi) = layout_v2::encode_all_pending_bounds(idx.id);
        self.idx_range_visit(idx, &lo, &hi, &mut |k, v| {
            col.tick()?;
            let raw = match layout_v2::split_pending_key(k) {
                Ok(raw) if checked_values_len(raw, key_len) == Some(raw.len()) => raw,
                _ => {
                    col.add(
                        code::UNDECODABLE,
                        None,
                        None,
                        None,
                        "PENDING key does not decode to a base-row key".to_string(),
                    );
                    return Ok(true);
                }
            };
            let rec = match manifest
                .ok_or_else(|| miette!("index manifest not found"))
                .and_then(|(dtype, dim)| layout_v2::V2PendingRecord::decode(v, dtype, dim))
            {
                Ok(rec) => Some(rec),
                Err(e) => {
                    col.add(
                        code::UNDECODABLE,
                        None,
                        Some(VRef::Row(raw)),
                        None,
                        format!("PENDING record does not decode: {e}"),
                    );
                    None
                }
            };
            col.charge(raw.len() + v.len() + 64);
            out.insert(raw.to_vec(), rec);
            Ok(true)
        })?;
        Ok(out)
    }

    /// `PENDING` findings: records on an index without deferred maintenance,
    /// more records than `pending_cap`, a row both in the graph and pending,
    /// and records that disagree with their base row. Only what the stored
    /// state decides is checked: the index filter is not re-evaluated (it may
    /// depend on the time), so a pending row whose filter fails now is not a
    /// finding.
    fn hnsw_integrity_pending_checks(
        &self,
        orig: &RelationHandle,
        manifest: &HnswIndexManifest,
        pending: &BTreeMap<Vec<u8>, Option<layout_v2::V2PendingRecord>>,
        layers: &BTreeMap<i64, FxHashMap<Vec<u8>, V2Vertex>>,
        col: &mut Collector<'_>,
    ) -> Result<()> {
        if pending.is_empty() {
            return Ok(());
        }
        if !manifest.deferred_maintenance {
            for raw in pending.keys() {
                col.add(
                    code::PENDING_UNEXPECTED,
                    None,
                    Some(VRef::Row(raw)),
                    None,
                    "PENDING record on an index without deferred maintenance; searches ignore it"
                        .to_string(),
                );
            }
            return Ok(());
        }
        if pending.len() > manifest.pending_cap as usize {
            col.add(
                code::PENDING_OVER_CAP,
                None,
                None,
                None,
                format!(
                    "{} PENDING records exceed pending_cap {}; searches scan them all",
                    pending.len(),
                    manifest.pending_cap
                ),
            );
        }
        let key_len = orig.index_key_len();
        let mut reported: FxHashSet<&[u8]> = FxHashSet::default();
        for (&layer, adj) in layers {
            for raw in adj.keys() {
                col.tick()?;
                let Some(tlen) = checked_values_len(raw, key_len) else {
                    continue;
                };
                if pending.contains_key(&raw[..tlen]) && reported.insert(raw.as_slice()) {
                    col.add(
                        code::PENDING_IN_GRAPH,
                        Some(layer),
                        Some(VRef::Raw(raw)),
                        None,
                        "row has a graph vertex and a PENDING record; search can return it \
                         twice or with an old vector"
                            .to_string(),
                    );
                }
            }
        }
        for (raw, rec) in pending {
            col.tick()?;
            let Some(rec) = rec else { continue };
            let tuple_key = decode_values_from_key_bytes(raw, key_len);
            let Some(row) = orig.get_current(self, &tuple_key)? else {
                col.add(
                    code::PENDING_WITHOUT_ROW,
                    None,
                    Some(VRef::Row(raw)),
                    None,
                    "PENDING record for a row that no longer exists; search returns a row it \
                     cannot read"
                        .to_string(),
                );
                continue;
            };
            let key = |e: &layout_v2::V2PendingEntry| (e.field, e.sub_idx);
            let mut stored: Vec<&layout_v2::V2PendingEntry> = rec.entries.iter().collect();
            stored.sort_by_key(|e| key(e));
            let mut actual = Self::extract_hnsw_pending_entries(manifest, &row);
            actual.sort_by_key(key);
            if stored.len() != actual.len() || stored.iter().zip(&actual).any(|(a, b)| *a != b) {
                col.add(
                    code::PENDING_STALE,
                    None,
                    Some(VRef::Row(raw)),
                    None,
                    format!(
                        "PENDING record holds {} vector(s) that differ from the base row's {}; \
                         search scores the record's",
                        stored.len(),
                        actual.len()
                    ),
                );
            }
        }
        Ok(())
    }

    fn hnsw_integrity_v1(
        &self,
        orig: &RelationHandle,
        idx: &RelationHandle,
        manifest: &HnswIndexManifest,
        filter: Option<&Vec<Bytecode>>,
        col: &mut Collector<'_>,
    ) -> Result<HnswIntegrityReport> {
        let key_len = orig.index_key_len();
        let mut rep = empty_report(HNSW_LAYOUT_V1);

        // Layout-2 records under a layout-1 manifest (D15): the v2 canary key
        // or any REV row.
        let mut v2_records = self
            .idx_get(idx, &layout_v2::encode_canary_key(idx.id))?
            .is_some();
        if !v2_records {
            let (lo, hi) = layout_v2::encode_all_rev_bounds(idx.id);
            self.idx_range_visit(idx, &lo, &hi, &mut |_, _| {
                v2_records = true;
                Ok(false)
            })?;
        }
        if v2_records {
            col.add(
                code::LAYOUT_MISMATCH,
                None,
                None,
                None,
                "the manifest says layout 1 but the index holds layout-2 records".to_string(),
            );
            return Ok(rep);
        }
        col.add(
            code::LIMITED_VERIFICATION,
            None,
            None,
            None,
            MSG_LIMITED_V1.to_string(),
        );

        // Vertices are self rows (from == to); other rows are edges.
        struct V1Vertex {
            hash: Option<Vec<u8>>,
            out: Vec<(Vec<u8>, bool)>,
            base_seen: bool,
        }
        let mut layers: BTreeMap<i64, FxHashMap<Vec<u8>, V1Vertex>> = BTreeMap::new();
        let mut first: Option<Vec<u8>> = None;
        let arity = 2 * key_len + 8;
        let ck_of = |vals: &[DataValue]| -> Option<CompoundKey> {
            Some((
                vals[..key_len].to_vec(),
                vals[key_len].get_int()? as usize,
                vals[key_len + 1].get_int()? as i32,
            ))
        };
        // A raw visit, not `scan_bounded_prefix`: the relation decoder panics
        // on damaged key bytes, so every key is checked before decoding and a
        // bad row does not end the scan.
        let key_arity = 2 * key_len + 5;
        let lo = idx.id.0.to_be_bytes().to_vec();
        let hi = idx.id.next().0.to_be_bytes().to_vec();
        self.idx_range_visit(idx, &lo, &hi, &mut |k, v| {
            col.tick()?;
            rep.index_records_checked += 1;
            let tail = &k[ENCODED_KEY_MIN_LEN.min(k.len())..];
            if checked_values_len(tail, key_arity) != Some(tail.len()) {
                col.add(
                    code::UNDECODABLE,
                    None,
                    None,
                    None,
                    format!("index row key does not decode ({} bytes)", k.len()),
                );
                return Ok(true);
            }
            let mut row = decode_values_from_key_bytes(tail, arity);
            match try_decode_val_only(k, v) {
                Ok(vals) => row.extend(vals),
                Err(e) => {
                    col.add(
                        code::UNDECODABLE,
                        row[0].get_int(),
                        None,
                        None,
                        format!("index row value does not decode: {e}"),
                    );
                    return Ok(true);
                }
            }
            // The layer-1 row is the v1 canary (null keys), not a vertex.
            if row[0].get_int() == Some(1) {
                return Ok(true);
            }
            let parsed = (row.len() >= arity)
                .then(|| {
                    let layer = row[0].get_int().filter(|l| *l <= 0)?;
                    let fr = ck_of(&row[1..key_len + 3])?;
                    let to = ck_of(&row[key_len + 3..2 * key_len + 5])?;
                    let ignore = row[2 * key_len + 7].get_bool()?;
                    Some((layer, fr, to, ignore))
                })
                .flatten();
            let Some((layer, fr, to, ignore)) = parsed else {
                col.add(
                    code::UNDECODABLE,
                    row.first().and_then(|l| l.get_int()),
                    None,
                    None,
                    format!("index row has an unexpected shape ({} fields)", row.len()),
                );
                return Ok(true);
            };
            let (fr_raw, _) = layout_v2::encode_compound_key(&fr)?;
            if first.is_none() {
                first = Some(fr_raw.clone());
                rep.top_layer = Some(layer);
            }
            col.charge(fr_raw.len() + 96);
            let vx = layers
                .entry(layer)
                .or_default()
                .entry(fr_raw)
                .or_insert_with(|| V1Vertex {
                    hash: None,
                    out: vec![],
                    base_seen: false,
                });
            if fr == to {
                rep.vertex_records += 1;
                vx.hash = match &row[2 * key_len + 6] {
                    DataValue::Bytes(b) => Some(b.clone()),
                    _ => None,
                };
            } else if !ignore {
                let (to_raw, _) = layout_v2::encode_compound_key(&to)?;
                col.charge(to_raw.len() + 32);
                vx.out.push((to_raw, false));
                rep.edges += 1;
            }
            Ok(true)
        })?;
        col.poison.check()?;

        for (&layer, adj) in &layers {
            let cap = if layer == 0 {
                manifest.m_max0
            } else {
                manifest.m_max
            };
            for (raw, vx) in adj {
                col.tick()?;
                if vx.hash.is_none() {
                    // Edges from a vertex with no self row.
                    col.add(
                        code::DANGLING_NEIGHBOUR,
                        Some(layer),
                        Some(VRef::Raw(raw)),
                        None,
                        "edge rows from a vertex with no vertex row on this layer".to_string(),
                    );
                    continue;
                }
                if vx.out.len() > cap {
                    col.add(
                        code::DEGREE_OVER_CAP,
                        Some(layer),
                        Some(VRef::Raw(raw)),
                        None,
                        format!("degree {} exceeds the layer cap {}", vx.out.len(), cap),
                    );
                }
                for (dst, _) in &vx.out {
                    if !adj.get(dst.as_slice()).is_some_and(|d| d.hash.is_some()) {
                        col.add(
                            code::DANGLING_NEIGHBOUR,
                            Some(layer),
                            Some(VRef::Raw(raw)),
                            Some(VRef::Raw(dst)),
                            "neighbour has no vertex row on this layer".to_string(),
                        );
                    }
                }
                if layer < 0
                    && !layers
                        .get(&(layer + 1))
                        .is_some_and(|m| m.contains_key(raw))
                {
                    col.add(
                        code::LAYER_GAP,
                        Some(layer),
                        Some(VRef::Raw(raw)),
                        None,
                        format!("vertex has no record on layer {}", layer + 1),
                    );
                }
            }
        }

        let l0_mut = layers.entry(0).or_default();
        rep.base_rows_checked =
            for_each_base_vector(self, orig, manifest, filter, col, |col, ck, vec| {
                let (raw, _) = layout_v2::encode_compound_key(&ck)?;
                match l0_mut.get_mut(&raw).filter(|vx| vx.hash.is_some()) {
                    None => col.add(
                        code::MISSING_VERTEX,
                        Some(0),
                        Some(VRef::Ck(&ck)),
                        None,
                        MSG_MISSING_VERTEX.to_string(),
                    ),
                    Some(vx) => {
                        vx.base_seen = true;
                        if vx.hash.as_deref() != Some(vec.get_hash().as_ref()) {
                            col.add(
                                code::STALE_VECTOR,
                                Some(0),
                                Some(VRef::Ck(&ck)),
                                None,
                                "the base row's vector changed after the vertex was linked"
                                    .to_string(),
                            );
                        }
                    }
                }
                Ok(())
            })?;
        for (raw, vx) in l0_mut.iter() {
            if vx.hash.is_some() && !vx.base_seen {
                col.add(
                    code::VERTEX_WITHOUT_ROW,
                    Some(0),
                    Some(VRef::Raw(raw)),
                    None,
                    MSG_VERTEX_WITHOUT_ROW.to_string(),
                );
            }
        }
        // Vertices without a self row are not vertices.
        for adj in layers.values_mut() {
            adj.retain(|_, vx| vx.hash.is_some());
        }
        layers.retain(|_, adj| !adj.is_empty());
        rep.layer0_vertices = layers.get(&0).map_or(0, |m| m.len());
        rep.entry_point = first.as_ref().map(|raw| col.vref(&VRef::Raw(raw)).0);

        let (orphans, unreachable) =
            reachability_findings(col, &layers, first.as_deref(), |v: &V1Vertex| {
                Some(v.out.as_slice())
            })?;
        rep.orphans = orphans;
        rep.unreachable = unreachable;
        Ok(rep)
    }
}

/// The memory budget a sysop transaction carries, as a [`Poison`] for the
/// check (deadline, `::kill`-style cancellation and memory limit).
pub(crate) fn sysop_poison(tx: &SessionTx<'_>) -> Poison {
    let mut poison = Poison::with_limits(
        tx.script_deadline,
        tx.script_mem_limit
            .map(|limit| MemBudget::new(limit, "the per-call run option or Db default")),
    );
    poison.parent_cancellation = tx.script_cancellation.clone();
    poison
}
