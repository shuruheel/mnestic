/*
 * Copyright 2023, The Cozo Project Authors.
 *
 * This Source Code Form is subject to the terms of the Mozilla Public License, v. 2.0.
 * If a copy of the MPL was not distributed with this file,
 * You can obtain one at https://mozilla.org/MPL/2.0/.
 */

use crate::data::expr::{eval_bytecode, eval_bytecode_pred, Bytecode};
use crate::data::program::{FtsScoreKind, FtsSearch};
use crate::data::tuple::{decode_tuple_from_key, Tuple};
use crate::data::value::LARGEST_UTF_CHAR;
use crate::fts::ast::{FtsExpr, FtsLiteral, FtsNear, FtsPhrase, FtsPhraseToken};
use crate::fts::tokenizer::TextAnalyzer;
use crate::parse::fts::parse_fts_query;
use crate::runtime::relation::{try_decode_val_only, RelationHandle};
use crate::runtime::transact::SessionTx;
use crate::{DataValue, SourceSpan};
use itertools::Itertools;
use miette::{bail, miette, Diagnostic, Result};
use ordered_float::OrderedFloat;
use rustc_hash::{FxHashMap, FxHashSet};
use smartstring::{LazyCompact, SmartString};
use std::cmp::Reverse;
use std::collections::HashMap;
use thiserror::Error;

use crate::data::relation::ColType;
use crate::runtime::db::{MemBudget, Poison};
use std::collections::BinaryHeap;

/// A single cadence across scans, merges and heap operations. Check often
/// enough that a cold posting scan can still observe a short deadline.
struct SearchProgress<'a> {
    poison: &'a Poison,
    count: std::cell::Cell<u16>,
}

impl SearchProgress<'_> {
    #[inline]
    fn step(&self, phase: &'static str) -> Result<()> {
        let n = self.count.get().wrapping_add(1);
        self.count.set(n);
        if n & 1023 == 0 {
            self.check(phase)?;
        }
        Ok(())
    }

    #[inline]
    fn check(&self, _phase: &'static str) -> Result<()> {
        #[cfg(feature = "test-hooks")]
        {
            crate::measurement::fts_checkpoint(_phase, self.poison)
        }
        #[cfg(not(feature = "test-hooks"))]
        {
            self.poison.check()
        }
    }
}

// Null sorts before every member of each of these types. Lists and tuples
// compare lexicographically, so the property recurses through their schema.
fn byte_ordered_key(ty: &ColType) -> bool {
    match ty {
        ColType::Any | ColType::Vec { .. } => false,
        ColType::List { eltype, .. } => byte_ordered_key(&eltype.coltype),
        ColType::Tuple(fields) => fields.iter().all(|f| byte_ordered_key(&f.coltype)),
        ColType::Bool
        | ColType::Int
        | ColType::Float
        | ColType::String
        | ColType::Bytes
        | ColType::Uuid
        | ColType::Validity
        | ColType::TxTime
        | ColType::Json => true,
    }
}

#[derive(Default)]
struct Fetched {
    rows: Vec<Tuple>,
    dangling: u64,
    missing_lookup: u64,
}

/// Capacities are grown from actual matches. Debit on every exit, including
/// a failed charge or reservation.
struct HeapCharge<'a> {
    budget: Option<&'a MemBudget>,
    bytes: usize,
}

impl HeapCharge<'_> {
    fn growth(&mut self, capacity: usize) -> Result<usize> {
        let additional = capacity.max(1);
        let next = capacity
            .checked_add(additional)
            .and_then(|n| n.checked_mul(std::mem::size_of::<Kept<'_>>()))
            .ok_or_else(|| miette!("FTS heap capacity overflow"))?;
        let delta = next - self.bytes;
        self.bytes = next;
        if let Some(budget) = self.budget {
            budget.charge_checked(delta)?;
        }
        Ok(additional)
    }
}

impl Drop for HeapCharge<'_> {
    fn drop(&mut self) {
        if let Some(budget) = self.budget {
            budget.debit(self.bytes);
        }
    }
}

struct PositionInfo {
    /// Byte offsets of the occurrence in the original indexed text, recorded
    /// by the index-side analyzer (so they point at the source word even when
    /// the posting key is its stem). Written since the fork point; decoded
    /// and discarded until 0.14.0's `bind_spans`.
    from: u32,
    to: u32,
    position: u32,
}

// A single-column document key is common. Keep it inline so cancelling an
// exhaustive search does not have to free a separate tuple for every match.
type RankedKey = smallvec::SmallVec<[DataValue; 1]>;

/// Per-document result of an FTS sub-expression: the score plus, when the
/// query binds `bind_spans`, the byte spans of the occurrences that evidence
/// the match (left empty otherwise — spans are collected only on demand).
struct DocHit {
    score: f64,
    spans: Vec<(u32, u32)>,
}

struct LiteralStats {
    key: Tuple,
    position_info: Vec<PositionInfo>,
    /// Total token count of the document this posting belongs to (stored per posting
    /// at index time as `vals[3]`); used for BM25 length normalization.
    doc_len: u32,
}

/// One plain term's postings, for the top-k path: the document-key bytes
/// that follow the term in each posting key, packed in scan order (ascending
/// key order), with each posting's `(tf, doc_len)`.
struct TermPostings {
    keys: Vec<u8>,
    ends: Vec<u32>,
    stats: Vec<(u32, u32)>,
    /// Postings of the term in the whole index, candidates or not (IDF's df).
    df: usize,
    booster: f64,
}

impl TermPostings {
    fn key(&self, i: usize) -> &[u8] {
        let start = if i == 0 { 0 } else { self.ends[i - 1] as usize };
        &self.keys[start..self.ends[i] as usize]
    }
}

/// A document kept by the top-k selection. Orders worse documents greater
/// (lower score, then larger key), so a max-heap's top is the one to evict.
#[derive(Clone, Copy)]
struct Kept<'a> {
    score: OrderedFloat<f64>,
    key: &'a [u8],
}

impl PartialEq for Kept<'_> {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other) == std::cmp::Ordering::Equal
    }
}
impl Eq for Kept<'_> {}
impl PartialOrd for Kept<'_> {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}
impl Ord for Kept<'_> {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        other
            .score
            .cmp(&self.score)
            .then_with(|| self.key.cmp(other.key))
    }
}

/// In-place bottom-up heap construction permits cancellation and leaves the
/// least (best) hit at the root. Only hits needed by the reader are popped.
struct RankedHeap<T, F> {
    items: Vec<T>,
    compare: F,
}

impl<T, F: Fn(&T, &T) -> std::cmp::Ordering> RankedHeap<T, F> {
    fn new(
        items: Vec<T>,
        compare: F,
        progress: &SearchProgress<'_>,
        phase: &'static str,
    ) -> Result<Self> {
        let mut heap = Self { items, compare };
        for i in (0..heap.items.len() / 2).rev() {
            progress.step(phase)?;
            heap.sift(i);
        }
        Ok(heap)
    }

    fn sift(&mut self, mut i: usize) {
        let len = self.items.len();
        while i < len / 2 {
            let mut child = 2 * i + 1;
            if child + 1 < len && (self.compare)(&self.items[child + 1], &self.items[child]).is_lt()
            {
                child += 1;
            }
            if !(self.compare)(&self.items[child], &self.items[i]).is_lt() {
                break;
            }
            self.items.swap(i, child);
            i = child;
        }
    }
}

impl<T, F: Fn(&T, &T) -> std::cmp::Ordering> Iterator for RankedHeap<T, F> {
    type Item = T;
    fn next(&mut self) -> Option<T> {
        if self.items.is_empty() {
            return None;
        }
        let best = self.items.swap_remove(0);
        if !self.items.is_empty() {
            self.sift(0);
        }
        Some(best)
    }
}

/// Decode the document-key part of a posting key (everything after the term).
fn decode_key_suffix(mut bytes: &[u8], size_hint: usize) -> Tuple {
    let mut ret = Vec::with_capacity(size_hint);
    while !bytes.is_empty() {
        let (val, next) = DataValue::decode_from_key(bytes);
        ret.push(val);
        bytes = next;
    }
    ret
}

/// Exact MessagePack prefix for `DataValue::Num(Num::Int(_))`:
/// `fixmap(1) "Num" fixmap(1) "Int"`.
const MSGPACK_NUM_INT_PREFIX: &[u8; 10] = b"\x81\xa3Num\x81\xa3Int";
/// Exact MessagePack prefix for `DataValue::List(_)`: `fixmap(1) "List"`.
const MSGPACK_LIST_PREFIX: &[u8; 6] = b"\x81\xa4List";

/// Iteratively validate and skip a `DataValue::List` of `DataValue::Num(Num::Int(_))`
/// values without allocating or recursing, returning its element count.
/// Returns `None` on any unexpected encoding so the caller falls back to
/// `try_decode_val_only` and preserves exact corruption diagnostics.
fn skip_fts_int_list(rd: &mut &[u8]) -> Option<usize> {
    if rd.len() < MSGPACK_LIST_PREFIX.len() || &rd[..MSGPACK_LIST_PREFIX.len()] != MSGPACK_LIST_PREFIX
    {
        return None;
    }
    *rd = &rd[MSGPACK_LIST_PREFIX.len()..];
    let len = rmp::decode::read_array_len(rd).ok()? as usize;
    for _ in 0..len {
        if rd.len() < MSGPACK_NUM_INT_PREFIX.len()
            || &rd[..MSGPACK_NUM_INT_PREFIX.len()] != MSGPACK_NUM_INT_PREFIX
        {
            return None;
        }
        *rd = &rd[MSGPACK_NUM_INT_PREFIX.len()..];
        let _: i64 = rmp::decode::read_int(rd).ok()?;
    }
    Some(len)
}

/// Fast zero-allocation, non-recursive decoder for `(tf, doc_len)` from an FTS
/// posting value blob (`[List(froms), List(tos), List(positions), Num(Int(total_length))]`)
/// used when the query needs neither token positions nor `bind_spans` (E7).
/// Validates the exact `DataValue` schema of all four elements and returns `None`
/// on any unexpected encoding so the caller falls back to `try_decode_val_only`
/// and preserves exact corruption diagnostics.
fn decode_fts_posting_tf_doc_len(vvec: &[u8]) -> Option<(usize, u32)> {
    const ENCODED_KEY_MIN_LEN: usize = 8;
    let mut rd = vvec.get(ENCODED_KEY_MIN_LEN..)?;
    if rmp::decode::read_array_len(&mut rd).ok()? != 4 {
        return None;
    }
    let tf = skip_fts_int_list(&mut rd)?;
    let tos_len = skip_fts_int_list(&mut rd)?;
    let pos_len = skip_fts_int_list(&mut rd)?;
    if tos_len != tf || pos_len != tf {
        return None;
    }
    if rd.len() < MSGPACK_NUM_INT_PREFIX.len()
        || &rd[..MSGPACK_NUM_INT_PREFIX.len()] != MSGPACK_NUM_INT_PREFIX
    {
        return None;
    }
    rd = &rd[MSGPACK_NUM_INT_PREFIX.len()..];
    let total_length: i64 = rmp::decode::read_int(&mut rd).ok()?;
    if !rd.is_empty() {
        return None;
    }
    let doc_len = u32::try_from(total_length).ok()?;
    Some((tf, doc_len))
}

impl<'a> SessionTx<'a> {
    /// Reserved key under which the 0.8.3 design stored a durable corpus
    /// doc-stats counter. `DataValue::Bot` is the top key sentinel, so it sits
    /// *above* every `[term, …doc_key]` posting — never returned by a term range
    /// scan nor by the full-index doc scan (whose exclusive upper bound is
    /// exactly this key). Kept only so rebuilds can delete legacy counters;
    /// nothing reads or writes it anymore (every document transaction writing
    /// one shared key made all concurrent writers conflict on a single RocksDB
    /// lock, and the unlocked read-modify-write also lost updates).
    fn fts_stats_key(idx: &RelationHandle) -> Vec<u8> {
        idx.encode_partial_key_for_store(&[DataValue::Bot])
    }

    /// Read corpus totals in this transaction's snapshot, seeding from the
    /// existing postings when no compatible local or committed entry exists.
    /// This read happens BEFORE a posting mutation so its delta is applied
    /// exactly once to the pre-mutation population. Cache locks are released
    /// before the scan; generation checks prevent stale scans from being
    /// published into a newer committed cache.
    fn fts_doc_stats(
        &self,
        idx: &RelationHandle,
        progress: &SearchProgress<'_>,
    ) -> Result<(u64, u64)> {
        // Persisted totals, when enabled and seeded, are exact for this
        // snapshot and need no scan; see `fts/persist.rs`.
        if let Some(stats) = self.persisted_fts_doc_stats(idx)? {
            return Ok(stats);
        }
        if let Some(stats) = self.fts_stats.get(idx.id) {
            return Ok(stats);
        }
        let stats = self.scan_fts_doc_stats_with(idx, || progress.step("cold statistics"))?;
        self.fts_stats.remember(idx.id, stats);
        Ok(stats)
    }

    /// Apply a document's delta to transaction-local totals AFTER every
    /// posting write succeeds. Invalidating before the write loop leaves no
    /// reusable local entry after partial failure; uncertain transactions use
    /// an exact scan instead of another single-posting delta probe.
    ///
    /// Both `N` and `avgdl` affect ranking, so rolled-back deltas must not
    /// escape into the process-level cache. The transaction lifecycle promotes
    /// these exact totals only after a successful, compatible storage commit.
    fn finish_fts_change(
        &self,
        idx: &RelationHandle,
        previous: (u64, u64),
        token_delta: i64,
        doc_delta: i64,
        scan_only: bool,
    ) -> Result<()> {
        let stats = if scan_only {
            self.scan_fts_doc_stats(idx)?
        } else {
            match (
                previous.0.checked_add_signed(token_delta),
                previous.1.checked_add_signed(doc_delta),
            ) {
                (Some(tokens), Some(docs)) => (tokens, docs),
                _ => self.scan_fts_doc_stats(idx)?,
            }
        };
        self.fts_stats.complete_write(idx.id, stats, scan_only);
        Ok(())
    }

    /// Deduplicated full scan of the FTS index → `(total_tokens, n_docs)` over
    /// the documents that have at least one posting. Each document's length is
    /// stored redundantly on every posting (`vals[3]`), so we count each document
    /// key once. This is the legacy/seed path; the steady state reads cached totals.
    pub(crate) fn scan_fts_doc_stats(&self, idx: &RelationHandle) -> Result<(u64, u64)> {
        self.scan_fts_doc_stats_with(idx, || Ok(()))
    }

    fn scan_fts_doc_stats_with(
        &self,
        idx: &RelationHandle,
        mut checkpoint: impl FnMut() -> Result<()>,
    ) -> Result<(u64, u64)> {
        crate::fts::FTS_DOC_STATS_SCANS.with(|c| c.set(c.get() + 1));
        let start = idx.encode_partial_key_for_store(&[]);
        let end = idx.encode_partial_key_for_store(&[DataValue::Bot]);
        let mut seen: FxHashSet<Tuple> = FxHashSet::default();
        let mut total: u64 = 0;
        for item in self.store_tx.range_scan(&start, &end) {
            checkpoint()?;
            let (kvec, vvec) = item?;
            let key_tuple = decode_tuple_from_key(&kvec, idx.metadata.keys.len());
            if seen.insert(key_tuple[1..].to_vec()) {
                let vals = try_decode_val_only(&kvec, &vvec)?;
                let doc_len = vals
                    .get(3)
                    .and_then(DataValue::get_int)
                    .ok_or_else(|| miette!("corrupt FTS posting value: missing document length"))?;
                let doc_len = u64::try_from(doc_len)
                    .map_err(|_| miette!("corrupt FTS posting: negative document length"))?;
                total = total
                    .checked_add(doc_len)
                    .ok_or_else(|| miette!("FTS corpus token count overflow"))?;
            }
        }
        Ok((total, seen.len() as u64))
    }

    /// Recompute the local doc-stats cache entry from a full scan. Called at
    /// the end of an index (re)build to install authoritative corpus stats for
    /// this transaction. Also deletes the legacy durable counter a 0.8.3 build
    /// may have left behind. Shared publication waits for a successful commit.
    pub(crate) fn rebuild_fts_doc_stats(&mut self, idx: &RelationHandle) -> Result<()> {
        let stats = self.scan_fts_doc_stats(idx)?;
        self.seed_fts_doc_stats(idx, stats.0, stats.1)
    }

    /// Install corpus stats already known exactly (e.g. counted during a bulk
    /// build), skipping the full index scan `rebuild_fts_doc_stats` pays. Also
    /// deletes the legacy durable counter a 0.8.3 build may have left behind.
    /// Totals become locally reusable only after that fallible cleanup succeeds;
    /// shared publication is handled by the transaction's commit protocol.
    pub(crate) fn seed_fts_doc_stats(
        &mut self,
        idx: &RelationHandle,
        total_tokens: u64,
        n_docs: u64,
    ) -> Result<()> {
        self.fts_stats.before_write(idx.id);
        // Build and reindex leave persisted totals unseeded.
        self.drop_fts_base(idx)?;
        let legacy_key = Self::fts_stats_key(idx);
        if self.store_tx.exists(&legacy_key, false)? {
            self.store_tx.del(&legacy_key)?;
        }
        self.fts_stats
            .complete_write(idx.id, (total_tokens, n_docs), false);
        Ok(())
    }

    /// Fast literal posting scan for non-position / non-span queries (E7):
    /// reads only `(doc_key, tf, doc_len)` without decoding or allocating
    /// `PositionInfo` arrays.
    fn fts_search_literal_counts(
        &self,
        literal: &FtsLiteral,
        idx_handle: &RelationHandle,
        candidates: Option<&FxHashSet<Tuple>>,
        progress: &SearchProgress<'_>,
    ) -> Result<(Vec<(Tuple, usize, u32)>, usize)> {
        crate::fts::FTS_LITERAL_SCANS.with(|c| c.set(c.get() + 1));
        let start_key_str = &literal.value as &str;
        let start_key = vec![DataValue::Str(SmartString::from(start_key_str))];
        let mut end_key_str = literal.value.clone();
        end_key_str.push(LARGEST_UTF_CHAR);
        let end_key = vec![DataValue::Str(end_key_str)];
        let start_key_bytes = idx_handle.encode_partial_key_for_store(&start_key);
        let end_key_bytes = idx_handle.encode_partial_key_for_store(&end_key);
        let mut results = vec![];
        let mut global_doc_frequency = 0;
        let key_arity = idx_handle.metadata.keys.len();
        for item in self.store_tx.range_scan(&start_key_bytes, &end_key_bytes) {
            progress.step("exhaustive term scan")?;
            let (kvec, vvec) = item?;
            let mut key_tuple = decode_tuple_from_key(&kvec, key_arity);
            let found_str_key = key_tuple[0].get_str().unwrap();
            if literal.is_prefix {
                if !found_str_key.starts_with(start_key_str) {
                    break;
                }
            } else if found_str_key != start_key_str {
                break;
            }

            global_doc_frequency += 1;
            let found_key = key_tuple.split_off(1);
            if candidates.is_some_and(|allowed| !allowed.contains(&found_key)) {
                continue;
            }

            let (tf, doc_len) = match decode_fts_posting_tf_doc_len(&vvec) {
                Some(pair) => pair,
                None => {
                    let vals = try_decode_val_only(&kvec, &vvec)?;
                    let froms = vals
                        .first()
                        .and_then(DataValue::get_slice)
                        .ok_or_else(|| {
                            miette!("corrupt FTS posting value: missing start offsets")
                        })?;
                    let total_length = vals
                        .get(3)
                        .and_then(DataValue::get_int)
                        .ok_or_else(|| {
                            miette!("corrupt FTS posting value: missing document length")
                        })?;
                    (froms.len(), total_length as u32)
                }
            };
            results.push((found_key, tf, doc_len));
        }
        Ok((results, global_doc_frequency))
    }

    fn fts_search_literal(
        &self,
        literal: &FtsLiteral,
        idx_handle: &RelationHandle,
        candidates: Option<&FxHashSet<Tuple>>,
        progress: &SearchProgress<'_>,
    ) -> Result<(Vec<LiteralStats>, usize)> {
        crate::fts::FTS_LITERAL_SCANS.with(|c| c.set(c.get() + 1));
        let start_key_str = &literal.value as &str;
        let start_key = vec![DataValue::Str(SmartString::from(start_key_str))];
        let mut end_key_str = literal.value.clone();
        end_key_str.push(LARGEST_UTF_CHAR);
        let end_key = vec![DataValue::Str(end_key_str)];
        let start_key_bytes = idx_handle.encode_partial_key_for_store(&start_key);
        let end_key_bytes = idx_handle.encode_partial_key_for_store(&end_key);
        let mut results = vec![];
        let mut global_doc_frequency = 0;
        for item in self.store_tx.range_scan(&start_key_bytes, &end_key_bytes) {
            progress.step("exhaustive term scan")?;
            let (kvec, vvec) = item?;
            let key_tuple = decode_tuple_from_key(&kvec, idx_handle.metadata.keys.len());
            let found_str_key = key_tuple[0].get_str().unwrap();
            if literal.is_prefix {
                if !found_str_key.starts_with(start_key_str) {
                    break;
                }
            } else if found_str_key != start_key_str {
                break;
            }

            global_doc_frequency += 1;
            let found_key = key_tuple[1..].to_vec();
            if candidates.is_some_and(|allowed| !allowed.contains(&found_key)) {
                continue;
            }

            let vals = try_decode_val_only(&kvec, &vvec)?;
            let froms = vals
                .first()
                .and_then(DataValue::get_slice)
                .ok_or_else(|| miette!("corrupt FTS posting value: missing start offsets"))?;
            let tos = vals
                .get(1)
                .and_then(DataValue::get_slice)
                .ok_or_else(|| miette!("corrupt FTS posting value: missing end offsets"))?;
            let positions = vals
                .get(2)
                .and_then(DataValue::get_slice)
                .ok_or_else(|| miette!("corrupt FTS posting value: missing positions"))?;
            let total_length = vals
                .get(3)
                .and_then(DataValue::get_int)
                .ok_or_else(|| miette!("corrupt FTS posting value: missing document length"))?;
            let position_info = froms
                .iter()
                .zip(tos.iter())
                .zip(positions.iter())
                .map(|((f, t), p)| {
                    Ok(PositionInfo {
                        from: f.get_int().ok_or_else(|| {
                            miette!("corrupt FTS posting value: start offset is not an integer")
                        })? as u32,
                        to: t.get_int().ok_or_else(|| {
                            miette!("corrupt FTS posting value: end offset is not an integer")
                        })? as u32,
                        position: p.get_int().ok_or_else(|| {
                            miette!("corrupt FTS posting value: position is not an integer")
                        })? as u32,
                    })
                })
                .collect::<Result<Vec<_>>>()?;
            results.push(LiteralStats {
                key: found_key,
                position_info,
                doc_len: total_length as u32,
            });
        }
        Ok((results, global_doc_frequency))
    }
    fn fts_search_impl(
        &self,
        ast: &FtsExpr,
        config: &FtsSearch,
        n: usize,
        avgdl: f64,
        progress: &SearchProgress<'_>,
    ) -> Result<FxHashMap<RankedKey, DocHit>> {
        // Spans are collected only when the query binds them (`bind_spans`);
        // otherwise every arm leaves them empty and pays nothing.
        let want_spans = config.bind_spans.is_some();
        Ok(match ast {
            FtsExpr::Literal(l) => {
                let mut res = FxHashMap::default();
                if !want_spans {
                    let (found_docs, global_doc_frequency) = self.fts_search_literal_counts(
                        l,
                        &config.idx_handle,
                        config.candidates.as_deref(),
                        progress,
                    )?;
                    res.reserve(found_docs.len());
                    for (key, tf, doc_len) in found_docs {
                        progress.step("exhaustive scoring")?;
                        let score = Self::fts_compute_score(
                            tf,
                            global_doc_frequency,
                            n,
                            doc_len,
                            avgdl,
                            l.booster.0,
                            config,
                        );
                        res.insert(RankedKey::from_vec(key), DocHit { score, spans: vec![] });
                    }
                    return Ok(res);
                }
                let (found_docs, global_doc_frequency) = self.fts_search_literal(
                    l,
                    &config.idx_handle,
                    config.candidates.as_deref(),
                    progress,
                )?;
                for el in found_docs {
                    progress.step("exhaustive scoring")?;
                    let score = Self::fts_compute_score(
                        el.position_info.len(),
                        global_doc_frequency,
                        n,
                        el.doc_len,
                        avgdl,
                        l.booster.0,
                        config,
                    );
                    let spans = el.position_info.iter().map(|p| (p.from, p.to)).collect();
                    res.insert(RankedKey::from_vec(el.key), DocHit { score, spans });
                }
                res
            }
            FtsExpr::Phrase(FtsPhrase { tokens, booster }) => {
                // Exact phrase: the NEAR intersection below restricted to
                // ordered, exact-offset adjacency. Anchors (candidate phrase
                // start positions) seed from the first token's postings; each
                // later token keeps only anchors whose document contains it at
                // anchor + (its query position − the first token's). Deltas
                // come from the query-side analyzer's own positions, so a
                // removed stopword constrains nothing — a one-token wildcard
                // slot, symmetric with the document side (spec §4.1).
                let mut tok_it = tokens.iter();
                let first_tok = tok_it.next().unwrap();
                let q0 = first_tok.position;
                let as_literal = |tok: &FtsPhraseToken| FtsLiteral {
                    value: tok.value.clone(),
                    is_prefix: false,
                    booster: *booster,
                    is_phrase: false,
                };
                let mut doc_lens: FxHashMap<Tuple, u32> = FxHashMap::default();
                // Anchors per doc as (position, span_from, span_to): the span
                // starts at the first token's occurrence and its `to` advances
                // to each later matched token's end, so a surviving anchor's
                // span covers the whole phrase occurrence (spec §6.1).
                let mut coll: FxHashMap<Tuple, Vec<(u32, u32, u32)>> = FxHashMap::default();
                for first_el in self
                    .fts_search_literal(&as_literal(first_tok), &config.idx_handle, None, progress)?
                    .0
                {
                    doc_lens.insert(first_el.key.clone(), first_el.doc_len);
                    coll.insert(
                        first_el.key,
                        first_el
                            .position_info
                            .into_iter()
                            .map(|el| (el.position, el.from, el.to))
                            .collect_vec(),
                    );
                }
                for tok in tok_it {
                    if coll.is_empty() {
                        break;
                    }
                    let delta = tok.position - q0;
                    let el_res = self
                        .fts_search_literal(&as_literal(tok), &config.idx_handle, None, progress)?
                        .0;
                    let mut nxt_coll: FxHashMap<Tuple, Vec<(u32, u32, u32)>> = FxHashMap::default();
                    for x in el_res {
                        progress.step("exhaustive scoring")?;
                        if let Some(anchors) = coll.remove(&x.key) {
                            let at: FxHashMap<u32, u32> = x
                                .position_info
                                .iter()
                                .map(|el| (el.position, el.to))
                                .collect();
                            let kept = anchors
                                .into_iter()
                                .filter_map(|(p, from, _)| {
                                    at.get(&(p + delta)).map(|to| (p, from, *to))
                                })
                                .collect_vec();
                            if !kept.is_empty() {
                                nxt_coll.insert(x.key, kept);
                            }
                        }
                    }
                    coll = nxt_coll;
                }
                let coll_len = coll.len();
                if let Some(candidates) = config.candidates.as_deref() {
                    coll.retain(|key, _| candidates.contains(key));
                }
                coll.into_iter()
                    .map(|(k, anchors)| {
                        let doc_len = doc_lens.get(&k).copied().unwrap_or(0);
                        // tf = number of anchors = phrase occurrences; df = the
                        // phrase's own matching-doc count (spec §5).
                        let score = Self::fts_compute_score(
                            anchors.len(),
                            coll_len,
                            n,
                            doc_len,
                            avgdl,
                            booster.0,
                            config,
                        );
                        let spans = if want_spans {
                            anchors.into_iter().map(|(_, f, t)| (f, t)).collect()
                        } else {
                            vec![]
                        };
                        (RankedKey::from_vec(k), DocHit { score, spans })
                    })
                    .collect()
            }
            FtsExpr::And(ls) => {
                let mut l_iter = ls.iter();
                let mut res =
                    self.fts_search_impl(l_iter.next().unwrap(), config, n, avgdl, progress)?;
                for nxt in l_iter {
                    let mut nxt_res = self.fts_search_impl(nxt, config, n, avgdl, progress)?;
                    res = res
                        .into_iter()
                        .filter_map(|(k, mut v)| {
                            nxt_res.remove(&k).map(|nxt_v| {
                                v.score += nxt_v.score;
                                v.spans.extend(nxt_v.spans);
                                (k, v)
                            })
                        })
                        .collect();
                }
                res
            }
            FtsExpr::Or(ls) => {
                // BM25 sums each query term's contribution (a doc matching more terms
                // ranks higher); tf/tf_idf keep upstream's max-combine for compatibility.
                let sum_terms = config.score_kind == FtsScoreKind::Bm25;
                let mut res: FxHashMap<RankedKey, DocHit> = FxHashMap::default();
                for nxt in ls {
                    // Direct accumulation for plain non-prefix literals when spans are not
                    // requested: avoids building and merging a per-term intermediate FxHashMap
                    // (E7). Prefix literals can emit multiple postings for the same document and
                    // must keep per-literal overwrite semantics via `fts_search_impl`.
                    if !want_spans {
                        if let FtsExpr::Literal(l) = nxt {
                            if !l.is_prefix {
                                let (found_docs, global_doc_frequency) = self
                                    .fts_search_literal_counts(
                                        l,
                                        &config.idx_handle,
                                        config.candidates.as_deref(),
                                        progress,
                                    )?;
                                // The accumulator already contains earlier terms. Reserve
                                // for the largest known list; grow on genuinely new keys.
                                res.reserve(found_docs.len().saturating_sub(res.len()));
                                for (key, tf, doc_len) in found_docs {
                                    progress.step("exhaustive scoring")?;
                                    let score = Self::fts_compute_score(
                                        tf,
                                        global_doc_frequency,
                                        n,
                                        doc_len,
                                        avgdl,
                                        l.booster.0,
                                        config,
                                    );
                                    match res.get_mut(key.as_slice()) {
                                        Some(old_v) => {
                                            old_v.score = if sum_terms {
                                                old_v.score + score
                                            } else {
                                                old_v.score.max(score)
                                            };
                                        }
                                        None => {
                                            res.insert(RankedKey::from_vec(key), DocHit { score, spans: vec![] });
                                        }
                                    }
                                }
                                continue;
                            }
                        }
                    }
                    let nxt_res = self.fts_search_impl(nxt, config, n, avgdl, progress)?;
                    for (k, v) in nxt_res {
                        if let Some(old_v) = res.get_mut(&k) {
                            old_v.score = if sum_terms {
                                old_v.score + v.score
                            } else {
                                old_v.score.max(v.score)
                            };
                            old_v.spans.extend(v.spans);
                        } else {
                            res.insert(k, v);
                        }
                    }
                }
                res
            }
            FtsExpr::Near(FtsNear { literals, distance }) => {
                let mut l_it = literals.iter();
                let mut coll: FxHashMap<_, _> = FxHashMap::default();
                // The document length is identical across a doc's postings, so capture
                // it from the first literal's scan for BM25 length normalization.
                let mut doc_lens: FxHashMap<Tuple, u32> = FxHashMap::default();
                // `coll`'s surviving positions are mixed-origin (a kept
                // position may belong to any literal), so spans are resolved
                // at the end through a per-doc position → byte-span side map
                // accumulated from every literal's scan.
                let mut occ_spans: FxHashMap<Tuple, FxHashMap<u32, (u32, u32)>> =
                    FxHashMap::default();
                for first_el in self
                    .fts_search_literal(l_it.next().unwrap(), &config.idx_handle, None, progress)?
                    .0
                {
                    doc_lens.insert(first_el.key.clone(), first_el.doc_len);
                    if want_spans {
                        occ_spans.entry(first_el.key.clone()).or_default().extend(
                            first_el
                                .position_info
                                .iter()
                                .map(|el| (el.position, (el.from, el.to))),
                        );
                    }
                    coll.insert(
                        first_el.key,
                        first_el
                            .position_info
                            .into_iter()
                            .map(|el| el.position)
                            .collect_vec(),
                    );
                }
                // NB: iterate the REMAINDER (`l_it`), not `literals` from the
                // top — the first literal seeded `coll` above, and re-scanning
                // it here cost a redundant full posting fetch per NEAR query
                // (results were unchanged: self-distance 0 always survived).
                for lit_nxt in l_it {
                    let el_res = self
                        .fts_search_literal(lit_nxt, &config.idx_handle, None, progress)?
                        .0;
                    coll = el_res
                        .into_iter()
                        .filter_map(|x| match coll.remove(&x.key) {
                            None => None,
                            Some(prev_pos) => {
                                if want_spans {
                                    occ_spans.entry(x.key.clone()).or_default().extend(
                                        x.position_info
                                            .iter()
                                            .map(|el| (el.position, (el.from, el.to))),
                                    );
                                }
                                let mut inner_coll = FxHashSet::default();
                                for p in prev_pos {
                                    for pi in x.position_info.iter() {
                                        let cur = pi.position;
                                        if cur > p {
                                            if cur - p <= *distance {
                                                inner_coll.insert(p);
                                            }
                                        } else if p - cur <= *distance {
                                            inner_coll.insert(cur);
                                        }
                                    }
                                }
                                if inner_coll.is_empty() {
                                    None
                                } else {
                                    Some((x.key, inner_coll.into_iter().collect_vec()))
                                }
                            }
                        })
                        .collect();
                }
                let mut booster = 0.0;
                for lit in literals {
                    booster += lit.booster.0;
                }
                let coll_len = coll.len();
                if let Some(candidates) = config.candidates.as_deref() {
                    coll.retain(|key, _| candidates.contains(key));
                }
                coll.into_iter()
                    .map(|(k, cands)| {
                        let doc_len = doc_lens.get(&k).copied().unwrap_or(0);
                        let score = Self::fts_compute_score(
                            cands.len(),
                            coll_len,
                            n,
                            doc_len,
                            avgdl,
                            booster,
                            config,
                        );
                        let spans = if want_spans {
                            let doc_occ = occ_spans.get(&k);
                            cands
                                .iter()
                                .filter_map(|p| doc_occ.and_then(|m| m.get(p)).copied())
                                .collect()
                        } else {
                            vec![]
                        };
                        (RankedKey::from_vec(k), DocHit { score, spans })
                    })
                    .collect()
            }
            FtsExpr::Not(fst, snd) => {
                let mut res = self.fts_search_impl(fst, config, n, avgdl, progress)?;
                for el in self
                    .fts_search_impl(snd, config, n, avgdl, progress)?
                    .keys()
                {
                    res.remove(el);
                }
                res
            }
        })
    }
    fn fts_compute_score(
        tf: usize,
        n_found_docs: usize,
        n_total: usize,
        doc_len: u32,
        avgdl: f64,
        booster: f64,
        config: &FtsSearch,
    ) -> f64 {
        let idf = Self::fts_idf(config.score_kind, n_found_docs, n_total);
        Self::fts_term_score(tf, doc_len, avgdl, idf, booster, config)
    }

    /// The IDF factor of [`Self::fts_compute_score`]; unused by `Tf`.
    fn fts_idf(kind: FtsScoreKind, n_found_docs: usize, n_total: usize) -> f64 {
        match kind {
            FtsScoreKind::Tf => 0.0,
            FtsScoreKind::TfIdf | FtsScoreKind::Bm25 => {
                let df = n_found_docs as f64;
                (1.0 + (n_total as f64 - df + 0.5) / (df + 0.5)).ln()
            }
        }
    }

    /// [`Self::fts_compute_score`] with the IDF factor computed once per term.
    fn fts_term_score(
        tf: usize,
        doc_len: u32,
        avgdl: f64,
        idf: f64,
        booster: f64,
        config: &FtsSearch,
    ) -> f64 {
        let tf = tf as f64;
        match config.score_kind {
            FtsScoreKind::Tf => tf * booster,
            FtsScoreKind::TfIdf => tf * idf * booster,
            FtsScoreKind::Bm25 => {
                // Okapi BM25: idf · tf·(k1+1) / (tf + k1·(1 − b + b·|D|/avgdl)) · booster
                let avgdl = if avgdl > 0.0 { avgdl } else { 1.0 };
                let norm = 1.0 - config.b + config.b * (doc_len as f64) / avgdl;
                let denom = tf + config.k1 * norm;
                let saturated = if denom > 0.0 {
                    tf * (config.k1 + 1.0) / denom
                } else {
                    0.0
                };
                idf * saturated * booster
            }
        }
    }
    /// Scan one plain (non-prefix) term's postings for the top-k path,
    /// copying only each posting's document-key bytes and `(tf, doc_len)`.
    fn fts_term_postings(
        &self,
        literal: &FtsLiteral,
        idx_handle: &RelationHandle,
        candidates: Option<&FxHashSet<Tuple>>,
        progress: &SearchProgress<'_>,
    ) -> Result<TermPostings> {
        crate::fts::FTS_LITERAL_SCANS.with(|c| c.set(c.get() + 1));
        // The key encoding is self-delimiting, so a key belongs to this term
        // exactly when it starts with the term's encoded prefix.
        let prefix =
            idx_handle.encode_partial_key_for_store(&[DataValue::Str(literal.value.clone())]);
        let mut end_key_str = literal.value.clone();
        end_key_str.push(LARGEST_UTF_CHAR);
        let upper = idx_handle.encode_partial_key_for_store(&[DataValue::Str(end_key_str)]);
        let doc_arity = idx_handle.metadata.keys.len().saturating_sub(1);
        let mut out = TermPostings {
            keys: Vec::new(),
            ends: Vec::new(),
            stats: Vec::new(),
            df: 0,
            booster: literal.booster.0,
        };
        self.store_tx.range_visit(&prefix, &upper, &mut |kvec, vvec| {
            progress.step("term scan")?;
            let Some(suffix) = kvec.strip_prefix(prefix.as_slice()) else {
                return Ok(false);
            };
            out.df += 1;
            if let Some(allowed) = candidates {
                if !allowed.contains(&decode_key_suffix(suffix, doc_arity)) {
                    return Ok(true);
                }
            }
            let (tf, doc_len) = match decode_fts_posting_tf_doc_len(vvec) {
                Some((tf, doc_len)) => (tf, doc_len),
                None => {
                    let vals = try_decode_val_only(kvec, vvec)?;
                    let froms = vals.first().and_then(DataValue::get_slice).ok_or_else(|| {
                        miette!("corrupt FTS posting value: missing start offsets")
                    })?;
                    let total_length =
                        vals.get(3).and_then(DataValue::get_int).ok_or_else(|| {
                            miette!("corrupt FTS posting value: missing document length")
                        })?;
                    (froms.len(), total_length as u32)
                }
            };
            out.keys.extend_from_slice(suffix);
            out.ends.push(
                u32::try_from(out.keys.len())
                    .map_err(|_| miette!("FTS term postings exceed 4 GiB of keys"))?,
            );
            out.stats.push((
                u32::try_from(tf).map_err(|_| miette!("FTS term frequency overflow"))?,
                doc_len,
            ));
            Ok(true)
        })?;
        Ok(out)
    }

    fn plain_literals<'input>(
        ast: &'input FtsExpr,
        config: &FtsSearch,
    ) -> Option<Vec<&'input FtsLiteral>> {
        if config.bind_spans.is_some()
            || !config.base_handle.metadata.keys[..config.base_handle.index_key_len()]
                .iter()
                .all(|col| byte_ordered_key(&col.typing.coltype))
        {
            return None;
        }
        let literals = match ast {
            FtsExpr::Literal(l) => vec![l],
            FtsExpr::Or(children) => children
                .iter()
                .map(|child| match child {
                    FtsExpr::Literal(l) => Some(l),
                    _ => None,
                })
                .collect::<Option<Vec<_>>>()?,
            _ => return None,
        };
        literals.iter().all(|l| !l.is_prefix).then_some(literals)
    }

    /// The same merge visits both passes in term order, including repeated
    /// literals. The callback decides which side of the rank boundary to keep.
    fn merge_postings<'input>(
        terms: &'input [TermPostings],
        config: &FtsSearch,
        n: usize,
        avgdl: f64,
        progress: &SearchProgress<'_>,
        phase: &'static str,
        mut offer: impl FnMut(Kept<'input>) -> Result<()>,
    ) -> Result<()> {
        let idfs: Vec<f64> = terms
            .iter()
            .map(|t| Self::fts_idf(config.score_kind, t.df, n))
            .collect();
        let sum_terms = config.score_kind == FtsScoreKind::Bm25;
        let score_of = |t: usize, i: usize| {
            let (tf, doc_len) = terms[t].stats[i];
            Self::fts_term_score(
                tf as usize,
                doc_len,
                avgdl,
                idfs[t],
                terms[t].booster,
                config,
            )
        };

        // Merge front: (key, term, posting index), smallest key first and,
        // among equal keys, terms in query order.
        let mut front: std::collections::BinaryHeap<Reverse<(&[u8], usize, usize)>> = terms
            .iter()
            .enumerate()
            .filter(|(_, t)| !t.ends.is_empty())
            .map(|(ti, t)| Reverse((t.key(0), ti, 0)))
            .collect();
        let mut current: Option<(&[u8], f64)> = None;
        while let Some(mut top) = front.peek_mut() {
            progress.step(phase)?;
            let Reverse((key, ti, i)) = *top;
            // Advance this term in place: one sift instead of a pop and a push.
            if i + 1 < terms[ti].ends.len() {
                *top = Reverse((terms[ti].key(i + 1), ti, i + 1));
            } else {
                std::collections::binary_heap::PeekMut::pop(top);
            }
            let s = score_of(ti, i);
            match current.as_mut() {
                Some((cur, acc)) if *cur == key => {
                    *acc = if sum_terms { *acc + s } else { acc.max(s) };
                }
                _ => {
                    if let Some((cur, acc)) = current.take() {
                        offer(Kept {
                            key: cur,
                            score: OrderedFloat(acc),
                        })?;
                    }
                    current = Some((key, s));
                }
            }
        }
        if let Some((cur, acc)) = current.take() {
            offer(Kept {
                key: cur,
                score: OrderedFloat(acc),
            })?;
        }
        Ok(())
    }

    /// Every matching document, best first: score descending, then document
    /// key ascending.
    fn fts_ranked_exhaustive(
        &self,
        ast: &FtsExpr,
        config: &FtsSearch,
        n: usize,
        avgdl: f64,
        progress: &SearchProgress<'_>,
    ) -> Result<impl Iterator<Item = (RankedKey, DocHit)>> {
        let matches = self.fts_search_impl(ast, config, n, avgdl, progress)?;
        let mut ranked = Vec::with_capacity(matches.len());
        for entry in matches {
            progress.step("exhaustive ordering")?;
            ranked.push(entry);
        }
        RankedHeap::new(
            ranked,
            |(ka, a), (kb, b)| {
                OrderedFloat(b.score)
                    .cmp(&OrderedFloat(a.score))
                    .then_with(|| ka.cmp(kb))
            },
            progress,
            "exhaustive ordering",
        )
    }

    /// One admission loop for both rankings and both sides of the boundary.
    /// No batch can include a key past the kth surviving row.
    fn fts_fetch_ranked<K: AsRef<[DataValue]>>(
        &self,
        mut ranked: impl Iterator<Item = (K, DocHit)>,
        config: &FtsSearch,
        filter_code: &Option<(Vec<Bytecode>, SourceSpan)>,
        stack: &mut Vec<DataValue>,
        progress: &SearchProgress<'_>,
        phase: &'static str,
        fetched: &mut Fetched,
    ) -> Result<()> {
        while fetched.rows.len() < config.k {
            progress.check(phase)?;
            let need = (config.k - fetched.rows.len()).min(1024);
            let batch: Vec<_> = ranked.by_ref().take(need).collect();
            if batch.is_empty() {
                break;
            }
            let keys: Vec<_> = batch.iter().map(|(key, _)| key.as_ref()).collect();
            progress.check("read")?;
            crate::fts::FTS_BASE_ROW_FETCHES.with(|c| c.set(c.get() + keys.len() as u64));
            let base_rows = config.base_handle.get_current_batch(self, &keys)?;
            let mut lookup_rows = if let Some(lookup) = &config.lookup {
                progress.check("read")?;
                let present: Vec<_> = keys
                    .iter()
                    .zip(&base_rows)
                    .filter_map(|(&k, row)| row.as_ref().map(|_| k))
                    .collect();
                Some(lookup.handle.get_current_batch(self, &present)?.into_iter())
            } else {
                None
            };
            for ((_, hit), row) in batch.into_iter().zip(base_rows) {
                let Some(mut cand_tuple) = row else {
                    fetched.dangling += 1;
                    continue;
                };
                if config.bind_score.is_some() {
                    cand_tuple.push(DataValue::from(hit.score));
                }
                if config.bind_spans.is_some() {
                    let mut spans = hit.spans;
                    spans.sort_unstable();
                    spans.dedup();
                    cand_tuple.push(DataValue::List(
                        spans
                            .into_iter()
                            .map(|(f, t)| {
                                DataValue::List(vec![
                                    DataValue::from(f as i64),
                                    DataValue::from(t as i64),
                                ])
                            })
                            .collect(),
                    ));
                }

                let output_len = cand_tuple.len();
                if let (Some(lookup), Some(rows)) = (&config.lookup, &mut lookup_rows) {
                    let Some(row) = rows.next().expect("one lookup result per present base row")
                    else {
                        fetched.missing_lookup += 1;
                        continue;
                    };
                    for (name, i) in &lookup.columns {
                        let value = row.get(*i).ok_or_else(|| {
                            miette!(
                                "FTS lookup row in '{}' is missing column '{}'",
                                lookup.handle.name,
                                name
                            )
                        })?;
                        cand_tuple.push(value.clone());
                    }
                }
                if let Some((code, span)) = filter_code {
                    crate::fts::FTS_PREDICATES.with(|c| c.set(c.get() + 1));
                    if !eval_bytecode_pred(code, &cand_tuple, stack, *span)? {
                        continue;
                    }
                }
                cand_tuple.truncate(output_len);
                fetched.rows.push(cand_tuple);
            }
        }
        progress.check("read complete")
    }

    pub(crate) fn fts_search(
        &self,
        q: &str,
        config: &FtsSearch,
        filter_code: &Option<(Vec<Bytecode>, SourceSpan)>,
        tokenizer: &TextAnalyzer,
        stack: &mut Vec<DataValue>,
        poison: &Poison,
    ) -> Result<Vec<Tuple>> {
        let progress = SearchProgress {
            poison,
            count: Default::default(),
        };
        poison.check()?;
        let ast = parse_fts_query(q)?.tokenize(tokenizer)?;
        if ast.is_empty() {
            return Ok(vec![]);
        }
        if ast.contains_phrase() && config.manifest.tokenizer.name == "NGram" {
            #[derive(Debug, Diagnostic, Error)]
            #[error("cannot run a phrase query against index '{0}': its NGram tokenizer stores no usable token positions")]
            #[diagnostic(
                code(eval::fts::phrase_without_positions),
                help(
                    "NGram assigns every gram position 0, so adjacency cannot be \
                      checked — a phrase would match every document containing the \
                      grams. Term search on this index still works; for phrase \
                      queries, index with a position-preserving tokenizer \
                      (Simple, Whitespace)."
                )
            )]
            struct FtsPhraseWithoutPositions(String);

            bail!(FtsPhraseWithoutPositions(
                config.manifest.index_name.to_string()
            ))
        }
        // One cache read serves both IDF's `N` and BM25's `avgdl`; neither touches storage on a
        // warm index. `Tf` scoring uses neither, so it does not seed the cache at all.
        let (n, avgdl) = match config.score_kind {
            FtsScoreKind::Tf => (0, 0.0),
            FtsScoreKind::TfIdf => {
                let (_, n_docs) = self.fts_doc_stats(&config.idx_handle, &progress)?;
                (n_docs as usize, 0.0)
            }
            FtsScoreKind::Bm25 => {
                let (total_tokens, n_docs) = self.fts_doc_stats(&config.idx_handle, &progress)?;
                let avgdl = if n_docs > 0 {
                    total_tokens as f64 / n_docs as f64
                } else {
                    0.0
                };
                (n_docs as usize, avgdl)
            }
        };
        let mut fetched = Fetched::default();
        let fast = !crate::fts::FTS_FORCE_EXHAUSTIVE.with(|f| f.get());
        if let Some(literals) = fast.then(|| Self::plain_literals(&ast, config)).flatten() {
            crate::fts::FTS_TOPK_SEARCHES.with(|c| c.set(c.get() + 1));
            let terms = literals
                .into_iter()
                .map(|l| {
                    self.fts_term_postings(
                        l,
                        &config.idx_handle,
                        config.candidates.as_deref(),
                        &progress,
                    )
                })
                .collect::<Result<Vec<_>>>()?;
            let h = if filter_code.is_some() {
                config.k.saturating_mul(2).saturating_add(16)
            } else {
                config.k
            };
            let mut truncated = false;
            let mut charge = HeapCharge {
                budget: poison.mem.as_ref(),
                bytes: 0,
            };
            let mut kept = BinaryHeap::new();
            Self::merge_postings(&terms, config, n, avgdl, &progress, "first merge", |hit| {
                if kept.len() < h {
                    if kept.len() == kept.capacity() {
                        kept.try_reserve_exact(charge.growth(kept.capacity())?)
                            .map_err(|e| miette!("FTS heap reservation: {e}"))?;
                    }
                    kept.push(hit);
                } else {
                    truncated = true;
                    if let Some(mut worst) = kept.peek_mut() {
                        if hit < *worst {
                            *worst = hit;
                        }
                    }
                }
                Ok(())
            })?;
            let boundary = kept.peek().copied();
            let decode = |hit: Kept<'_>| {
                (
                    decode_key_suffix(hit.key, config.base_handle.index_key_len()),
                    DocHit {
                        score: hit.score.0,
                        spans: Vec::new(),
                    },
                )
            };
            let prefix = RankedHeap::new(kept.into_vec(), Ord::cmp, &progress, "heap build")?;
            self.fts_fetch_ranked(
                prefix.map(decode),
                config,
                filter_code,
                stack,
                &progress,
                "list extraction",
                &mut fetched,
            )?;
            drop(charge);
            if truncated && fetched.rows.len() < config.k {
                crate::fts::FTS_WIDENINGS.with(|c| c.set(c.get() + 1));
                let boundary = boundary.expect("positive prefix size");
                let mut tail = Vec::new();
                let mut charge = HeapCharge {
                    budget: poison.mem.as_ref(),
                    bytes: 0,
                };
                Self::merge_postings(&terms, config, n, avgdl, &progress, "second merge", |hit| {
                    if hit > boundary {
                        if tail.len() == tail.capacity() {
                            tail.try_reserve_exact(charge.growth(tail.capacity())?)
                                .map_err(|e| miette!("FTS heap reservation: {e}"))?;
                        }
                        tail.push(hit);
                    }
                    Ok(())
                })?;
                let tail = RankedHeap::new(tail, Ord::cmp, &progress, "heap build")?;
                self.fts_fetch_ranked(
                    tail.map(decode),
                    config,
                    filter_code,
                    stack,
                    &progress,
                    "heap extraction",
                    &mut fetched,
                )?;
            }
        } else {
            let full = self.fts_ranked_exhaustive(&ast, config, n, avgdl, &progress)?;
            self.fts_fetch_ranked(
                full,
                config,
                filter_code,
                stack,
                &progress,
                "list extraction",
                &mut fetched,
            )?;
        }
        let Fetched {
            rows: ret,
            dangling,
            missing_lookup,
        } = fetched;
        if missing_lookup > 0 {
            let name = &config
                .lookup
                .as_ref()
                .expect("configured lookup")
                .handle
                .name;
            crate::fts::FTS_MISSING_LOOKUP_ROWS
                .fetch_add(missing_lookup, std::sync::atomic::Ordering::Relaxed);
            crate::runtime::diagnostics::emit(
                "fts.missing_lookup_row",
                format!("{missing_lookup} ranked document(s) have no lookup row in '{name}'"),
                format!("check the logical keys present in '{name}'"),
            );
        }
        if dangling > 0 {
            crate::fts::FTS_DANGLING_POSTINGS_SKIPPED
                .fetch_add(dangling, std::sync::atomic::Ordering::Relaxed);
            crate::runtime::diagnostics::emit(
                "fts.dangling_posting",
                format!(
                    "full-text index '{}:{}' ranked {} document(s) that have no row in '{}'; \
                     they were skipped",
                    config.base_handle.name,
                    config.manifest.index_name,
                    dangling,
                    config.base_handle.name
                ),
                format!(
                    "the index holds postings for rows that no longer exist; rebuild it \
                     with `::reindex {}`",
                    config.base_handle.name
                ),
            );
        }
        Ok(ret)
    }
    pub(crate) fn put_fts_index_item(
        &mut self,
        tuple: &[DataValue],
        extractor: &[Bytecode],
        stack: &mut Vec<DataValue>,
        tokenizer: &TextAnalyzer,
        rel_handle: &RelationHandle,
        idx_handle: &RelationHandle,
    ) -> Result<()> {
        let (rows, count) =
            encode_fts_rows_for_tuple(tuple, extractor, stack, tokenizer, rel_handle, idx_handle)?;
        // Maintain transaction-local doc stats so `avgdl` and BM25's `N` stay
        // O(1) on the warm path. A seed-on-absent scan must see the pre-insert
        // corpus; the local delta is installed only after all postings are written.
        // No tokens means no postings and therefore no document in the indexed
        // population, matching the full doc-stats scan.
        if rows.is_empty() {
            return Ok(());
        }
        // 0.19.2: the write path never seeds totals it does not already hold.
        // Seeding meant a full posting scan inside the first write after every
        // open (seconds at 10k documents). Without cached totals the write just
        // invalidates them; the next search seeds them.
        let previous = self.fts_stats.get(idx_handle.id);
        // Count the document only if it is not *already* in the index. Most update paths
        // are del-then-put, so the old document has been subtracted by the time we get
        // here — but a **value-unchanged `:put` is not**: `query/stored.rs` skips the
        // delete when `extracted == tup` (an identical tuple derives identical postings,
        // so there is nothing to rewrite). Without this probe that path bumps `+1`
        // with no matching `-1`, and the document count drifts up on every no-op write.
        // That drift was invisible while `avgdl = total / n` was the counter's only
        // consumer — both terms inflate together and the ratio barely moves — but BM25's
        // `N` reads `n` directly, so it must be exact. `del_fts_index_item` makes the
        // mirror-image probe for the same reason.
        let already_indexed = self.store_tx.exists(&rows[0].0, false)?;
        let scan_only = self.fts_stats.before_write(idx_handle.id);
        for (key_bytes, val_bytes) in rows {
            self.store_tx.put(&key_bytes, &val_bytes)?;
        }
        if !already_indexed {
            self.record_fts_delta(idx_handle, count, 1);
        }
        match previous {
            Some(previous) => self.finish_fts_change(
                idx_handle,
                previous,
                if already_indexed { 0 } else { count },
                if already_indexed { 0 } else { 1 },
                scan_only,
            ),
            None => {
                self.fts_stats
                    .complete_write_unseeded(idx_handle.id, scan_only);
                Ok(())
            }
        }
    }
    pub(crate) fn del_fts_index_item(
        &mut self,
        tuple: &[DataValue],
        extractor: &[Bytecode],
        stack: &mut Vec<DataValue>,
        tokenizer: &TextAnalyzer,
        rel_handle: &RelationHandle,
        idx_handle: &RelationHandle,
    ) -> Result<()> {
        let to_index = match eval_bytecode(extractor, tuple, stack)? {
            DataValue::Null => return Ok(()),
            DataValue::Str(s) => s,
            val => {
                #[derive(Debug, Diagnostic, Error)]
                #[error("FTS index extractor must return a string, got {0}")]
                #[diagnostic(code(eval::fts::extractor::invalid_return_type))]
                struct FtsExtractError(String);

                bail!(FtsExtractError(format!("{}", val)))
            }
        };
        let mut token_stream = tokenizer.token_stream(&to_index);
        let mut collector = FxHashSet::default();
        let mut count = 0i64;
        while let Some(token) = token_stream.next() {
            let text = SmartString::<LazyCompact>::from(&token.text);
            collector.insert(text);
            count += 1;
        }
        let mut key = Vec::with_capacity(1 + rel_handle.index_key_len());
        key.push(DataValue::Bot);
        for k in &tuple[..rel_handle.index_key_len()] {
            key.push(k.clone());
        }
        // Maintain doc stats only if this document is actually indexed (probe
        // one of its postings). That guards against a delete of an unindexed row
        // and refresh paths where `del` runs over a not-yet-indexed row.
        // Read the prior totals before removing postings so a seed scan still
        // sees them; install the local delta only after the full delete succeeds.
        if collector.is_empty() {
            return Ok(());
        }
        // See `put_fts_index_item`: never seed totals on the write path.
        let previous = self.fts_stats.get(idx_handle.id);
        let term = collector.iter().next().expect("nonempty token set");
        let mut probe = key.clone();
        probe[0] = DataValue::Str(term.clone());
        let probe_bytes = idx_handle.encode_key_for_store(&probe, Default::default())?;
        let indexed = self.store_tx.exists(&probe_bytes, false)?;
        let scan_only = self.fts_stats.before_write(idx_handle.id);
        for text in collector {
            key[0] = DataValue::Str(text);
            let key_bytes = idx_handle.encode_key_for_store(&key, Default::default())?;
            self.store_tx.del(&key_bytes)?;
        }
        if indexed {
            self.record_fts_delta(idx_handle, -count, -1);
        }
        match previous {
            Some(previous) => self.finish_fts_change(
                idx_handle,
                previous,
                if indexed { -count } else { 0 },
                if indexed { -1 } else { 0 },
                scan_only,
            ),
            None => {
                self.fts_stats
                    .complete_write_unseeded(idx_handle.id, scan_only);
                Ok(())
            }
        }
    }
}

/// Tokenise one document and encode its posting rows — the pure half of
/// `put_fts_index_item` (mnestic fork). Needs no transaction access, so bulk
/// index builds can run it on worker threads; the caller writes the returned
/// rows and applies the token `count` to the doc-stats cache.
pub(crate) fn encode_fts_rows_for_tuple(
    tuple: &[DataValue],
    extractor: &[Bytecode],
    stack: &mut Vec<DataValue>,
    tokenizer: &TextAnalyzer,
    rel_handle: &RelationHandle,
    idx_handle: &RelationHandle,
) -> Result<(Vec<(Vec<u8>, Vec<u8>)>, i64)> {
    let to_index = match eval_bytecode(extractor, tuple, stack)? {
        DataValue::Null => return Ok((vec![], 0)),
        DataValue::Str(s) => s,
        val => {
            #[derive(Debug, Diagnostic, Error)]
            #[error("FTS index extractor must return a string, got {0}")]
            #[diagnostic(code(eval::fts::extractor::invalid_return_type))]
            struct FtsExtractError(String);

            bail!(FtsExtractError(format!("{}", val)))
        }
    };
    let mut token_stream = tokenizer.token_stream(&to_index);
    let mut collector: HashMap<_, (Vec<_>, Vec<_>, Vec<_>), _> = FxHashMap::default();
    let mut count = 0i64;
    while let Some(token) = token_stream.next() {
        let text = SmartString::<LazyCompact>::from(&token.text);
        let (fr, to, position) = collector.entry(text).or_default();
        fr.push(DataValue::from(token.offset_from as i64));
        to.push(DataValue::from(token.offset_to as i64));
        position.push(DataValue::from(token.position as i64));
        count += 1;
    }
    let mut key = Vec::with_capacity(1 + rel_handle.index_key_len());
    key.push(DataValue::Bot);
    for k in &tuple[..rel_handle.index_key_len()] {
        key.push(k.clone());
    }
    let mut val = vec![
        DataValue::Bot,
        DataValue::Bot,
        DataValue::Bot,
        DataValue::from(count),
    ];
    let mut rows = Vec::with_capacity(collector.len());
    for (text, (from, to, position)) in collector {
        key[0] = DataValue::Str(text);
        val[0] = DataValue::List(from);
        val[1] = DataValue::List(to);
        val[2] = DataValue::List(position);
        let key_bytes = idx_handle.encode_key_for_store(&key, Default::default())?;
        let val_bytes = idx_handle.encode_val_only_for_store(&val, Default::default())?;
        rows.push((key_bytes, val_bytes));
    }
    Ok((rows, count))
}

#[cfg(test)]
mod tests {
    use super::decode_fts_posting_tf_doc_len;
    use crate::data::value::DataValue;

    #[test]
    fn encoded_key_order_matches_the_eligible_column_types() {
        use super::{byte_ordered_key, ColType};
        use crate::data::memcmp::MemCmpEncoder;
        use crate::data::relation::{NullableColType, VecElementType};
        use crate::data::value::{JsonData, UuidWrapper};
        use rand::{Rng, SeedableRng};
        let mut rng = rand::rngs::StdRng::seed_from_u64(42);
        let mut ints = vec![
            i64::MIN,
            i64::MAX,
            -(1i64 << 53),
            -(1i64 << 53) - 1,
            0,
            1i64 << 53,
            (1i64 << 53) + 1,
        ];
        ints.extend((0..40).map(|_| rng.gen::<i64>()));
        let mut floats: Vec<_> = (0..40).map(|_| f64::from_bits(rng.gen())).collect();
        floats.extend([
            0.0,
            -0.0,
            f64::INFINITY,
            f64::NEG_INFINITY,
            f64::NAN,
            -f64::NAN,
        ]);
        let validities: Vec<_> = ints
            .iter()
            .flat_map(|&i| [false, true].map(|b| DataValue::Validity((i, b).into())))
            .collect();
        let bytes: Vec<Vec<u8>> = (0..45)
            .map(|i| (0..(i % 18)).map(|_| rng.gen()).collect())
            .collect();
        let cases = [
            (ColType::Bool, vec![false.into(), true.into()]),
            (
                ColType::Int,
                ints.iter().copied().map(DataValue::from).collect(),
            ),
            (
                ColType::Float,
                floats.into_iter().map(DataValue::from).collect(),
            ),
            (
                ColType::String,
                bytes.iter().map(|b| format!("ü{b:?}").into()).collect(),
            ),
            (
                ColType::Bytes,
                bytes.into_iter().map(DataValue::Bytes).collect(),
            ),
            (
                ColType::Uuid,
                (0..40)
                    .map(|_| DataValue::Uuid(UuidWrapper(uuid::Uuid::from_u128(rng.gen()))))
                    .collect(),
            ),
            (ColType::Validity, validities.clone()),
            (ColType::TxTime, validities),
            (
                ColType::Json,
                ints.iter()
                    .map(|i| DataValue::Json(JsonData(serde_json::json!({"n":i}))))
                    .collect(),
            ),
        ];
        let check = |ty, values: Vec<DataValue>| {
            assert!(byte_ordered_key(&ty));
            let keys: Vec<_> = std::iter::once(DataValue::Null)
                .chain(values)
                .map(|v| {
                    let mut key = Vec::new();
                    key.encode_datavalue(&v);
                    (v, key)
                })
                .collect();
            for (a, ka) in &keys {
                for (b, kb) in &keys {
                    assert_eq!(a.cmp(b), ka.cmp(kb), "{ty:?} {a:?} {b:?}");
                }
            }
        };
        let nullable = |coltype| NullableColType {
            coltype,
            nullable: true,
        };
        for (ty, values) in cases {
            check(ty.clone(), values.clone());
            let mut lists = vec![DataValue::List(vec![])];
            lists.extend(values.iter().map(|v| DataValue::List(vec![v.clone()])));
            lists.extend(
                values
                    .iter()
                    .rev()
                    .map(|v| DataValue::List(vec![v.clone(), DataValue::Null])),
            );
            check(
                ColType::List {
                    eltype: Box::new(nullable(ty.clone())),
                    len: None,
                },
                lists,
            );
            check(
                ColType::Tuple(vec![nullable(ColType::Int), nullable(ty)]),
                values
                    .into_iter()
                    .enumerate()
                    .map(|(i, v)| DataValue::List(vec![((i % 3) as i64).into(), v]))
                    .collect(),
            );
        }
        for ty in [
            ColType::Any,
            ColType::Vec {
                eltype: VecElementType::F32,
                len: 1,
            },
            ColType::Vec {
                eltype: VecElementType::F64,
                len: 2,
            },
        ] {
            assert!(!byte_ordered_key(&ty));
            assert!(!byte_ordered_key(&ColType::List {
                eltype: Box::new(nullable(ty.clone())),
                len: None
            }));
            assert!(!byte_ordered_key(&ColType::Tuple(vec![nullable(ty)])));
        }
    }

    fn encode_blob(vals: &[DataValue]) -> Vec<u8> {
        let mut out = vec![0u8; 8];
        rmp_serde::encode::write(&mut out, vals).unwrap();
        out
    }

    #[test]
    fn decode_fts_posting_fast_path_accepts_valid_and_rejects_corrupt() {
        let valid = encode_blob(&[
            DataValue::List(vec![DataValue::from(0), DataValue::from(12)]),
            DataValue::List(vec![DataValue::from(5), DataValue::from(17)]),
            DataValue::List(vec![DataValue::from(0), DataValue::from(3)]),
            DataValue::from(42),
        ]);
        assert_eq!(decode_fts_posting_tf_doc_len(&valid), Some((2, 42)));

        // Deeply nested corrupt MessagePack must not stack overflow.
        let mut nested = vec![0u8; 8];
        nested.extend(std::iter::repeat_n(0x91u8, 10_000));
        assert_eq!(decode_fts_posting_tf_doc_len(&nested), None);

        // Non-integer element inside `froms` list must fall back.
        let bad_elem = encode_blob(&[
            DataValue::List(vec![DataValue::from("not_an_int")]),
            DataValue::List(vec![DataValue::from(5)]),
            DataValue::List(vec![DataValue::from(0)]),
            DataValue::from(10),
        ]);
        assert_eq!(decode_fts_posting_tf_doc_len(&bad_elem), None);

        // Mismatched `froms`/`tos`/`positions` lengths must fall back.
        let mismatched = encode_blob(&[
            DataValue::List(vec![DataValue::from(0), DataValue::from(5)]),
            DataValue::List(vec![DataValue::from(4)]),
            DataValue::List(vec![DataValue::from(0), DataValue::from(1)]),
            DataValue::from(10),
        ]);
        assert_eq!(decode_fts_posting_tf_doc_len(&mismatched), None);

        // Negative doc length or trailing bytes must fall back.
        let neg_len = encode_blob(&[
            DataValue::List(vec![DataValue::from(0)]),
            DataValue::List(vec![DataValue::from(4)]),
            DataValue::List(vec![DataValue::from(0)]),
            DataValue::from(-1),
        ]);
        assert_eq!(decode_fts_posting_tf_doc_len(&neg_len), None);

        let mut trailing = valid.clone();
        trailing.push(0x00);
        assert_eq!(decode_fts_posting_tf_doc_len(&trailing), None);
    }
}
