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
use crate::fts::stats::TermStat;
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

#[derive(Default)]
pub(crate) struct FtsCache {
    // Deliberately stateless. Both BM25 corpus statistics — the document count `N` and the
    // average document length `avgdl` — come from the transaction's doc-stats view (see
    // `get_doc_stats_for_index`), so there is nothing left to memoize per query. It is
    // kept as a type so the `fts_search` signature and the `query/ra.rs` plumbing stay stable.
}

impl FtsCache {
    /// The BM25 corpus statistics for an index: `(total_tokens, n_docs)`.
    ///
    /// **O(1)** on the serialized warm path: reads transaction-local totals or
    /// a compatible committed entry from the process-level cache on the `Db`.
    /// Cold, invalidated or overlapping snapshots seed their own totals with a
    /// deduplicated full scan. Writes maintain local totals incrementally (see
    /// `SessionTx::finish_fts_change`) and publish them only after a safe commit.
    /// Nothing here writes a shared storage key: a durable counter written from
    /// every document transaction makes all concurrent writers conflict on one
    /// RocksDB lock (the 0.8.3 design, reverted).
    ///
    /// `n_docs` is the number of documents **carrying at least one posting** — the
    /// population that `df` and `avgdl` are also measured against, and therefore the
    /// `N` Okapi BM25's IDF term is defined over. It is *not* the base relation's row
    /// count: a row whose extracted text yields no tokens is in the relation but is not
    /// a document in the collection being searched, and rows loaded by `import_relations`
    /// (which maintains no FTS index) are not documents either. Sourcing `N` from the
    /// relation instead was both wrong (it mixes a relation-derived `N` into an IDF whose
    /// `df` is index-derived) and ruinously slow (a full relation scan on every query).
    /// Both counts come from the same posting snapshot as the ranked query.
    /// See `docs/specs/fts-corpus-stats.md`.
    fn get_doc_stats_for_index(
        &mut self,
        idx: &RelationHandle,
        tx: &SessionTx<'_>,
    ) -> Result<(u64, u64)> {
        tx.fts_doc_stats(idx)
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

/// [`Kept`] with an owned key, for MaxScore, whose documents come from
/// several scans and point lookups rather than one borrowed arena.
struct KeptOwned {
    score: OrderedFloat<f64>,
    key: Box<[u8]>,
}

impl PartialEq for KeptOwned {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other) == std::cmp::Ordering::Equal
    }
}
impl Eq for KeptOwned {}
impl PartialOrd for KeptOwned {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}
impl Ord for KeptOwned {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        other
            .score
            .cmp(&self.score)
            .then_with(|| self.key.cmp(&other.key))
    }
}

/// `(tf, doc_len)` of one posting, through the fast decoder or, for any other
/// encoding, the general one (which reports corruption precisely).
fn posting_tf_doc_len(kvec: &[u8], vvec: &[u8]) -> Result<(u32, u32)> {
    let (tf, doc_len) = match decode_fts_posting_tf_doc_len(vvec) {
        Some(pair) => pair,
        None => {
            let vals = try_decode_val_only(kvec, vvec)?;
            let froms = vals
                .first()
                .and_then(DataValue::get_slice)
                .ok_or_else(|| miette!("corrupt FTS posting value: missing start offsets"))?;
            let total_length = vals
                .get(3)
                .and_then(DataValue::get_int)
                .ok_or_else(|| miette!("corrupt FTS posting value: missing document length"))?;
            (froms.len(), total_length as u32)
        }
    };
    Ok((
        u32::try_from(tf).map_err(|_| miette!("FTS term frequency overflow"))?,
        doc_len,
    ))
}

/// Relative and absolute slack added to a MaxScore bound before it is
/// compared with the threshold, so float rounding in the bound's sum can
/// never prune a document whose exact score would have been kept.
const MAXSCORE_SLACK: f64 = 1e-9;

/// Rough cost of one point lookup into a posting list, in sequential
/// posting steps of a merge (see the phase 2 cost rule in MaxScore).
const MAXSCORE_PROBE_COST: u64 = 8;

/// Whether a document whose score is at most `bound` could still enter a
/// top-k heap whose worst kept score is `theta` (`None`: heap not full).
/// Equal scores can still enter on the document-key tie-break.
fn maxscore_can_reach(bound: f64, theta: Option<f64>) -> bool {
    theta.map_or(true, |th| {
        bound * (1.0 + MAXSCORE_SLACK) + MAXSCORE_SLACK >= th
    })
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
    fn fts_doc_stats(&self, idx: &RelationHandle) -> Result<(u64, u64)> {
        // Persisted totals, when enabled and seeded, are exact for this
        // snapshot and need no scan; see `fts/persist.rs`.
        if let Some(stats) = self.persisted_fts_doc_stats(idx)? {
            return Ok(stats);
        }
        if let Some(stats) = self.fts_stats.get(idx.id) {
            return Ok(stats);
        }
        let stats = self.scan_fts_doc_stats(idx)?;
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
        crate::fts::FTS_DOC_STATS_SCANS.with(|c| c.set(c.get() + 1));
        let start = idx.encode_partial_key_for_store(&[]);
        let end = idx.encode_partial_key_for_store(&[DataValue::Bot]);
        let mut seen: FxHashSet<Tuple> = FxHashSet::default();
        let mut total: u64 = 0;
        for item in self.store_tx.range_scan(&start, &end) {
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
    ) -> Result<FxHashMap<Tuple, DocHit>> {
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
                    )?;
                    res.reserve(found_docs.len());
                    for (key, tf, doc_len) in found_docs {
                        let score = Self::fts_compute_score(
                            tf,
                            global_doc_frequency,
                            n,
                            doc_len,
                            avgdl,
                            l.booster.0,
                            config,
                        );
                        res.insert(key, DocHit { score, spans: vec![] });
                    }
                    return Ok(res);
                }
                let (found_docs, global_doc_frequency) =
                    self.fts_search_literal(l, &config.idx_handle, config.candidates.as_deref())?;
                for el in found_docs {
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
                    res.insert(el.key, DocHit { score, spans });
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
                    .fts_search_literal(&as_literal(first_tok), &config.idx_handle, None)?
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
                        .fts_search_literal(&as_literal(tok), &config.idx_handle, None)?
                        .0;
                    let mut nxt_coll: FxHashMap<Tuple, Vec<(u32, u32, u32)>> = FxHashMap::default();
                    for x in el_res {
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
                        (k, DocHit { score, spans })
                    })
                    .collect()
            }
            FtsExpr::And(ls) => {
                let mut l_iter = ls.iter();
                let mut res = self.fts_search_impl(l_iter.next().unwrap(), config, n, avgdl)?;
                for nxt in l_iter {
                    let mut nxt_res = self.fts_search_impl(nxt, config, n, avgdl)?;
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
                let mut res: FxHashMap<Tuple, DocHit> = FxHashMap::default();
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
                                    )?;
                                res.reserve(found_docs.len());
                                for (key, tf, doc_len) in found_docs {
                                    let score = Self::fts_compute_score(
                                        tf,
                                        global_doc_frequency,
                                        n,
                                        doc_len,
                                        avgdl,
                                        l.booster.0,
                                        config,
                                    );
                                    match res.get_mut(&key) {
                                        Some(old_v) => {
                                            old_v.score = if sum_terms {
                                                old_v.score + score
                                            } else {
                                                old_v.score.max(score)
                                            };
                                        }
                                        None => {
                                            res.insert(key, DocHit { score, spans: vec![] });
                                        }
                                    }
                                }
                                continue;
                            }
                        }
                    }
                    let nxt_res = self.fts_search_impl(nxt, config, n, avgdl)?;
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
                    .fts_search_literal(l_it.next().unwrap(), &config.idx_handle, None)?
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
                        .fts_search_literal(lit_nxt, &config.idx_handle, None)?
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
                        (k, DocHit { score, spans })
                    })
                    .collect()
            }
            FtsExpr::Not(fst, snd) => {
                let mut res = self.fts_search_impl(fst, config, n, avgdl)?;
                for el in self.fts_search_impl(snd, config, n, avgdl)?.keys() {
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

    /// Top-k ranking for a query of plain terms (one term, or terms joined by
    /// OR), with no spans: the same scores and order as ranking every matching
    /// document, without building that list. Each term's postings arrive in
    /// document-key order, so a k-way merge visits each matching document
    /// once and sums (BM25) or maxes (TF, TF-IDF) its term scores in query
    /// order, exactly as the exhaustive path does; a k-sized heap keeps the
    /// best. Ties rank by ascending document key on both paths. Returns
    /// `None` for any other query shape, and otherwise the ranked hits plus
    /// whether documents beyond them were cut off.
    fn fts_search_topk(
        &self,
        ast: &FtsExpr,
        config: &FtsSearch,
        n: usize,
        avgdl: f64,
    ) -> Result<Option<(Vec<(Tuple, DocHit)>, bool)>> {
        if config.bind_spans.is_some() {
            return Ok(None);
        }
        let literals: Vec<&FtsLiteral> = match ast {
            FtsExpr::Literal(l) => vec![l],
            FtsExpr::Or(children) => {
                let mut ls = Vec::with_capacity(children.len());
                for child in children {
                    match child {
                        FtsExpr::Literal(l) => ls.push(l),
                        _ => return Ok(None),
                    }
                }
                ls
            }
            _ => return Ok(None),
        };
        if literals.iter().any(|l| l.is_prefix) {
            return Ok(None);
        }
        crate::fts::FTS_TOPK_SEARCHES.with(|c| c.set(c.get() + 1));
        if let Some(found) = self.fts_search_maxscore(&literals, config, n, avgdl)? {
            return Ok(Some(found));
        }
        let candidates = config.candidates.as_deref();
        let terms = literals
            .iter()
            .map(|l| self.fts_term_postings(l, &config.idx_handle, candidates))
            .collect::<Result<Vec<_>>>()?;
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

        let k = config.k;
        let mut kept: std::collections::BinaryHeap<Kept<'_>> =
            std::collections::BinaryHeap::with_capacity(k.saturating_add(1));
        let mut distinct = 0usize;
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
                        distinct += 1;
                        Self::fts_topk_offer(&mut kept, k, cur, acc);
                    }
                    current = Some((key, s));
                }
            }
        }
        if let Some((cur, acc)) = current.take() {
            distinct += 1;
            Self::fts_topk_offer(&mut kept, k, cur, acc);
        }
        let truncated = distinct > kept.len();
        // Ascending `Kept` order is best first.
        let doc_arity = config.idx_handle.metadata.keys.len().saturating_sub(1);
        let ranked = kept
            .into_sorted_vec()
            .into_iter()
            .map(|hit| {
                (
                    decode_key_suffix(hit.key, doc_arity),
                    DocHit {
                        score: hit.score.0,
                        spans: vec![],
                    },
                )
            })
            .collect();
        Ok(Some((ranked, truncated)))
    }

    /// A term's MaxScore statistics (B3 prototype): from the in-memory cache
    /// when this snapshot may read it, otherwise counted with one scan of the
    /// term's postings and remembered. The scan is the cost a persisted design
    /// (per-term count and bound records maintained by writers) would remove.
    fn fts_term_stat(&self, literal: &FtsLiteral, idx_handle: &RelationHandle) -> Result<TermStat> {
        if let Some(stat) = self.fts_stats.get_term(idx_handle.id, &literal.value) {
            return Ok(stat);
        }
        crate::fts::FTS_TERM_STAT_SCANS.with(|c| c.set(c.get() + 1));
        let prefix =
            idx_handle.encode_partial_key_for_store(&[DataValue::Str(literal.value.clone())]);
        let mut end_key_str = literal.value.clone();
        end_key_str.push(LARGEST_UTF_CHAR);
        let upper = idx_handle.encode_partial_key_for_store(&[DataValue::Str(end_key_str)]);
        let mut stat = TermStat {
            df: 0,
            max_tf: 0,
            min_doc_len: u32::MAX,
        };
        self.store_tx.range_visit(&prefix, &upper, &mut |kvec, vvec| {
            if !kvec.starts_with(prefix.as_slice()) {
                return Ok(false);
            }
            let (tf, doc_len) = posting_tf_doc_len(kvec, vvec)?;
            stat.df += 1;
            stat.max_tf = stat.max_tf.max(tf);
            stat.min_doc_len = stat.min_doc_len.min(doc_len);
            Ok(true)
        })?;
        self.fts_stats
            .remember_term(idx_handle.id, &literal.value, stat);
        Ok(stat)
    }

    /// MaxScore top-k for a BM25 OR of plain terms (B3 prototype). Returns
    /// the same ranking and bit-identical scores as the top-k merge, while
    /// skipping the postings of terms that cannot lift a document into the
    /// top k.
    ///
    /// Each term has an upper bound on its score: BM25 at the term's largest
    /// term frequency and smallest document length (BM25 rises with `tf` and
    /// falls with document length when `k1 ≥ 0`, `0 ≤ b ≤ 1`). With terms
    /// sorted by bound, a document found only in the lowest-bound terms whose
    /// bounds sum below the current k-th best score cannot enter: those terms
    /// are non-essential and their postings are only probed by point lookup
    /// for documents some essential term already found.
    ///
    /// Phase 1 reads every short list whole (rare terms, which carry the
    /// high bounds) and completes each document found by point lookups into
    /// the long lists, highest bound first, pruning against the k-th best
    /// partial sum, a lower bound on the final threshold. Phase 2 merges the
    /// long lists that the true threshold still leaves essential, probing the
    /// others per document; for a query of common words only, it is the
    /// plain merge. A document's exact score
    /// is always summed over every term in query order, as the merge does.
    fn fts_search_maxscore(
        &self,
        literals: &[&FtsLiteral],
        config: &FtsSearch,
        n: usize,
        avgdl: f64,
    ) -> Result<Option<(Vec<(Tuple, DocHit)>, bool)>> {
        let k = config.k;
        if crate::fts::FTS_DISABLE_MAXSCORE.with(|d| d.get())
            || config.score_kind != FtsScoreKind::Bm25
            || literals.len() < 2
            || k == 0
            || !(config.k1.is_finite() && config.k1 >= 0.0)
            || !(0.0..=1.0).contains(&config.b)
            || literals
                .iter()
                .any(|l| !(l.booster.0.is_finite() && l.booster.0 >= 0.0))
        {
            return Ok(None);
        }
        let idx = &config.idx_handle;
        let m = literals.len();
        let stats = literals
            .iter()
            .map(|l| self.fts_term_stat(l, idx))
            .collect::<Result<Vec<_>>>()?;
        let idfs: Vec<f64> = stats
            .iter()
            .map(|s| Self::fts_idf(config.score_kind, s.df as usize, n))
            .collect();
        let ubs: Vec<f64> = (0..m)
            .map(|t| {
                if stats[t].df == 0 {
                    0.0
                } else {
                    Self::fts_term_score(
                        stats[t].max_tf as usize,
                        stats[t].min_doc_len,
                        avgdl,
                        idfs[t],
                        literals[t].booster.0,
                        config,
                    )
                }
            })
            .collect();
        // Bounds are only sound for finite, non-negative term scores.
        if idfs.iter().chain(ubs.iter()).any(|v| !(v.is_finite() && *v >= 0.0)) {
            return Ok(None);
        }
        crate::fts::FTS_MAXSCORE_SEARCHES.with(|c| c.set(c.get() + 1));
        let score_of = |t: usize, tf: u32, doc_len: u32| {
            Self::fts_term_score(
                tf as usize,
                doc_len,
                avgdl,
                idfs[t],
                literals[t].booster.0,
                config,
            )
        };
        // Short lists are read whole in phase 1; long ones, highest bound
        // first, are probed for phase 1's documents and merged in phase 2
        // only while they can still lift a document into the top k.
        // A list up to this long is read whole in phase 1; a longer one is
        // probed, or merged in phase 2.
        let short_list = crate::fts::FTS_MAXSCORE_SHORT_LIST.with(|c| c.get());
        let short: Vec<usize> = (0..m)
            .filter(|&t| stats[t].df > 0 && stats[t].df <= short_list)
            .collect();
        let mut long: Vec<usize> = (0..m)
            .filter(|&t| stats[t].df > short_list)
            .collect();
        long.sort_by(|&a, &b| {
            ubs[b]
                .total_cmp(&ubs[a])
                .then(stats[a].df.cmp(&stats[b].df))
                .then(a.cmp(&b))
        });
        let nl = long.len();
        // suffix[j]: the most the long terms long[j..] can add to a document.
        let mut suffix = vec![0.0f64; nl + 1];
        for j in (0..nl).rev() {
            suffix[j] = suffix[j + 1] + ubs[long[j]];
        }
        let prefixes: Vec<Vec<u8>> = literals
            .iter()
            .map(|l| idx.encode_partial_key_for_store(&[DataValue::Str(l.value.clone())]))
            .collect();
        let candidates = config.candidates.as_deref();
        let doc_arity = idx.metadata.keys.len().saturating_sub(1);

        let mut kept: std::collections::BinaryHeap<KeptOwned> =
            std::collections::BinaryHeap::with_capacity(k.saturating_add(1));
        let theta = |kept: &std::collections::BinaryHeap<KeptOwned>| {
            if kept.len() < k {
                None
            } else {
                kept.peek().map(|w| w.score.0)
            }
        };
        let offer = |kept: &mut std::collections::BinaryHeap<KeptOwned>,
                     key: Box<[u8]>,
                     score: f64| {
            let cand = KeptOwned {
                score: OrderedFloat(score),
                key,
            };
            if kept.len() < k {
                kept.push(cand);
            } else if let Some(mut worst) = kept.peek_mut() {
                if cand < *worst {
                    *worst = cand;
                }
            }
        };
        // Exact score: every term's contribution (0 where absent) summed in
        // query order. `0.0 + x == x` and `x + 0.0 == x` for x ≥ 0, so this
        // is bit-identical to the merge, which sums only matching terms.
        let exact = |slots: &[f64]| slots.iter().fold(0.0f64, |acc, s| acc + s);
        // A lower bound on the final k-th best score: k documents score at
        // least their partial sums. `None` below k documents.
        let kth_partial = |partials: &mut Vec<f64>| {
            if k > partials.len() {
                return None;
            }
            let (_, kth, _) = partials.select_nth_unstable_by(k - 1, |a, b| b.total_cmp(a));
            Some(*kth)
        };

        let mut offered = 0usize;
        let mut pruned = false;

        // Phase 1: read every short list whole; complete each document by
        // point lookups into the long terms, pruning against the k-th best
        // partial sum.
        let mut docs: FxHashMap<Box<[u8]>, (Vec<f64>, f64)> = FxHashMap::default();
        for &t in &short {
            crate::fts::FTS_LITERAL_SCANS.with(|c| c.set(c.get() + 1));
            let prefix = &prefixes[t];
            let mut end_key_str = literals[t].value.clone();
            end_key_str.push(LARGEST_UTF_CHAR);
            let upper = idx.encode_partial_key_for_store(&[DataValue::Str(end_key_str)]);
            self.store_tx.range_visit(prefix, &upper, &mut |kvec, vvec| {
                let Some(suffix_bytes) = kvec.strip_prefix(prefix.as_slice()) else {
                    return Ok(false);
                };
                if let Some(allowed) = candidates {
                    if !allowed.contains(&decode_key_suffix(suffix_bytes, doc_arity)) {
                        return Ok(true);
                    }
                }
                let (tf, doc_len) = posting_tf_doc_len(kvec, vvec)?;
                let s = score_of(t, tf, doc_len);
                if let Some((slots, partial)) = docs.get_mut(suffix_bytes) {
                    // A repeated query term reads the same list twice.
                    slots[t] = s;
                    *partial += s;
                } else {
                    let mut slots = vec![0.0f64; m];
                    slots[t] = s;
                    docs.insert(suffix_bytes.into(), (slots, s));
                }
                Ok(true)
            })?;
        }
        let mut seen: FxHashSet<Box<[u8]>> = FxHashSet::default();
        let mut alive: Vec<(Box<[u8]>, Vec<f64>, f64)> = docs
            .into_iter()
            .map(|(key, (slots, partial))| (key, slots, partial))
            .collect();
        // Key order, so each batch of lookups walks the store in order.
        alive.sort_unstable_by(|a, b| a.0.cmp(&b.0));
        seen.extend(alive.iter().map(|(key, _, _)| key.clone()));
        let mut partials: Vec<f64> = alive.iter().map(|(_, _, p)| *p).collect();
        let mut th = kth_partial(&mut partials);
        for j in 0..nl {
            alive.retain(|(_, _, partial)| {
                let keep = maxscore_can_reach(partial + suffix[j], th);
                pruned |= !keep;
                keep
            });
            if alive.is_empty() {
                break;
            }
            let u = long[j];
            let keys: Vec<Vec<u8>> = alive
                .iter()
                .map(|(key, _, _)| {
                    let mut full = prefixes[u].clone();
                    full.extend_from_slice(key);
                    full
                })
                .collect();
            crate::fts::FTS_MAXSCORE_PROBES.with(|c| c.set(c.get() + keys.len() as u64));
            let vals = self.store_tx.multi_get(&keys, false)?;
            for ((full, val), (_, slots, partial)) in keys.iter().zip(vals).zip(alive.iter_mut()) {
                if let Some(val) = val {
                    let (tf, doc_len) = posting_tf_doc_len(full, &val)?;
                    let s = score_of(u, tf, doc_len);
                    slots[u] = s;
                    *partial += s;
                }
            }
            partials.clear();
            partials.extend(alive.iter().map(|(_, _, p)| *p));
            if let Some(better) = kth_partial(&mut partials) {
                th = Some(th.map_or(better, |old| old.max(better)));
            }
        }
        for (key, slots, partial) in alive {
            if !maxscore_can_reach(partial, th) {
                pruned = true;
                continue;
            }
            offered += 1;
            offer(&mut kept, key, exact(&slots));
        }

        // Phase 2: merge the long lists that are still essential against the
        // true threshold; probe the rest per document.
        let mut essential = (0..=nl)
            .find(|&e| !maxscore_can_reach(suffix[e], theta(&kept)))
            .unwrap_or(nl);
        // Cost rule: a point lookup costs several sequential posting steps,
        // and every merged document may probe each non-essential term. Merge
        // a non-essential list too (exact, no probes) unless it is much
        // longer than the essential lists together; then MaxScore degrades
        // to the plain merge instead of to per-document lookups.
        if essential > 0 {
            let mut merged_df: u64 = long[..essential].iter().map(|&t| stats[t].df).sum();
            while essential < nl
                && stats[long[essential]].df < MAXSCORE_PROBE_COST.saturating_mul(merged_df)
            {
                merged_df += stats[long[essential]].df;
                essential += 1;
            }
        }
        if essential > 0 {
            let lists = long[..essential]
                .iter()
                .map(|&t| {
                    self.fts_term_postings(literals[t], idx, candidates)
                        .map(|p| (t, p))
                })
                .collect::<Result<Vec<_>>>()?;
            let non_essential = &long[essential..];
            let mut front: std::collections::BinaryHeap<Reverse<(&[u8], usize, usize)>> = lists
                .iter()
                .enumerate()
                .filter(|(_, (_, p))| !p.ends.is_empty())
                .map(|(li, (_, p))| Reverse((p.key(0), li, 0)))
                .collect();
            let mut slots = vec![0.0f64; m];
            let mut current: Option<&[u8]> = None;
            let mut partial = 0.0f64;
            let mut probe_key: Vec<u8> = Vec::new();
            // Decide the document whose postings were just merged. Documents
            // phase 1 decided are skipped: they are complete or pruned.
            let mut finish = |key: &[u8],
                              slots: &mut Vec<f64>,
                              partial: f64,
                              kept: &mut std::collections::BinaryHeap<KeptOwned>,
                              offered: &mut usize,
                              pruned: &mut bool|
             -> Result<()> {
                if seen.contains(key) {
                    slots.iter_mut().for_each(|s| *s = 0.0);
                    return Ok(());
                }
                let th = theta(kept);
                let mut partial = partial;
                let mut alive = true;
                for (pos, &u) in non_essential.iter().enumerate() {
                    if !maxscore_can_reach(partial + suffix[essential + pos], th) {
                        alive = false;
                        break;
                    }
                    probe_key.clear();
                    probe_key.extend_from_slice(&prefixes[u]);
                    probe_key.extend_from_slice(key);
                    crate::fts::FTS_MAXSCORE_PROBES.with(|c| c.set(c.get() + 1));
                    if let Some(val) = self.store_tx.get(&probe_key, false)? {
                        let (tf, doc_len) = posting_tf_doc_len(&probe_key, &val)?;
                        let s = score_of(u, tf, doc_len);
                        slots[u] = s;
                        partial += s;
                    }
                }
                if alive && maxscore_can_reach(partial, th) {
                    *offered += 1;
                    offer(kept, key.into(), exact(slots));
                } else {
                    *pruned = true;
                }
                slots.iter_mut().for_each(|s| *s = 0.0);
                Ok(())
            };
            while let Some(mut top) = front.peek_mut() {
                let Reverse((key, li, i)) = *top;
                let p = &lists[li].1;
                if i + 1 < p.ends.len() {
                    *top = Reverse((p.key(i + 1), li, i + 1));
                } else {
                    std::collections::binary_heap::PeekMut::pop(top);
                }
                if current.is_some_and(|cur| cur != key) {
                    finish(
                        current.take().unwrap(),
                        &mut slots,
                        partial,
                        &mut kept,
                        &mut offered,
                        &mut pruned,
                    )?;
                    partial = 0.0;
                }
                current = Some(key);
                let t = lists[li].0;
                let (tf, doc_len) = p.stats[i];
                let s = score_of(t, tf, doc_len);
                slots[t] = s;
                partial += s;
            }
            if let Some(cur) = current.take() {
                finish(cur, &mut slots, partial, &mut kept, &mut offered, &mut pruned)?;
            }
        }
        let skipped_lists = essential < nl;
        let truncated = pruned || skipped_lists || offered > kept.len();
        let ranked = kept
            .into_sorted_vec()
            .into_iter()
            .map(|hit| {
                (
                    decode_key_suffix(&hit.key, doc_arity),
                    DocHit {
                        score: hit.score.0,
                        spans: vec![],
                    },
                )
            })
            .collect();
        Ok(Some((ranked, truncated)))
    }

    fn fts_topk_offer<'k>(
        kept: &mut std::collections::BinaryHeap<Kept<'k>>,
        k: usize,
        key: &'k [u8],
        score: f64,
    ) {
        let cand = Kept {
            score: OrderedFloat(score),
            key,
        };
        if kept.len() < k {
            kept.push(cand);
        } else if let Some(mut worst) = kept.peek_mut() {
            if cand < *worst {
                *worst = cand;
            }
        }
    }

    /// Every matching document, best first: score descending, then document
    /// key ascending.
    fn fts_ranked_exhaustive(
        &self,
        ast: &FtsExpr,
        config: &FtsSearch,
        n: usize,
        avgdl: f64,
    ) -> Result<Vec<(Tuple, DocHit)>> {
        let mut result: Vec<_> = self
            .fts_search_impl(ast, config, n, avgdl)?
            .into_iter()
            .collect();
        result.sort_by(|(ka, a), (kb, b)| {
            OrderedFloat(b.score)
                .cmp(&OrderedFloat(a.score))
                .then_with(|| ka.cmp(kb))
        });
        Ok(result)
    }

    /// Read base rows for ranked hits, best first, until `k` rows survive
    /// (dangling postings and the filter drop hits). Returns the rows and the
    /// number of dangling hits seen.
    fn fts_fetch_ranked(
        &self,
        result: &[(Tuple, DocHit)],
        config: &FtsSearch,
        filter_code: &Option<(Vec<Bytecode>, SourceSpan)>,
        stack: &mut Vec<DataValue>,
    ) -> Result<(Vec<Tuple>, u64)> {
        // Fetch in batches of the remaining needed rows so a healthy index
        // still reads exactly `k` base rows, using one `multi_get` instead of
        // `k` serial point gets (E7).
        let mut ret = Vec::with_capacity(config.k.min(result.len()));
        let mut dangling = 0u64;
        let mut idx = 0usize;
        while ret.len() < config.k && idx < result.len() {
            let need = (config.k - ret.len()).min(result.len() - idx);
            let slice = &result[idx..idx + need];
            let key_slices: Vec<&[DataValue]> = slice.iter().map(|(k, _)| k.as_slice()).collect();
            crate::fts::FTS_BASE_ROW_FETCHES.with(|count| count.set(count.get() + need as u64));
            let base_rows = config.base_handle.get_current_batch(self, &key_slices)?;
            for ((_, hit), row_opt) in slice.iter().zip(base_rows) {
                let Some(mut cand_tuple) = row_opt else {
                    dangling += 1;
                    continue;
                };

                if config.bind_score.is_some() {
                    cand_tuple.push(DataValue::from(hit.score));
                }
                if config.bind_spans.is_some() {
                    let mut spans = hit.spans.clone();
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

                if let Some((code, span)) = filter_code {
                    if !eval_bytecode_pred(code, &cand_tuple, stack, *span)? {
                        continue;
                    }
                }

                ret.push(cand_tuple);
            }
            idx += need;
        }
        Ok((ret, dangling))
    }

    pub(crate) fn fts_search(
        &self,
        q: &str,
        config: &FtsSearch,
        filter_code: &Option<(Vec<Bytecode>, SourceSpan)>,
        tokenizer: &TextAnalyzer,
        stack: &mut Vec<DataValue>,
        cache: &mut FtsCache,
    ) -> Result<Vec<Tuple>> {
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
                let (_, n_docs) = cache.get_doc_stats_for_index(&config.idx_handle, self)?;
                (n_docs as usize, 0.0)
            }
            FtsScoreKind::Bm25 => {
                let (total_tokens, n_docs) =
                    cache.get_doc_stats_for_index(&config.idx_handle, self)?;
                let avgdl = if n_docs > 0 {
                    total_tokens as f64 / n_docs as f64
                } else {
                    0.0
                };
                (n_docs as usize, avgdl)
            }
        };
        // The ranked list is not cut to `k` before the base rows are read: a
        // hit can be dropped (dangling posting, or the filter), and the
        // next-best hit must then take its place. Plain-term queries without a
        // filter rank only the top `k`; if dangling postings then leave fewer
        // than `k` rows, the full ranking supplies the rest.
        let fast = if filter_code.is_none()
            && !crate::fts::FTS_FORCE_EXHAUSTIVE.with(|force| force.get())
        {
            self.fts_search_topk(&ast, config, n, avgdl)?
        } else {
            None
        };
        let (ret, dangling) = match fast {
            Some((top, truncated)) => {
                let (ret, dangling) = self.fts_fetch_ranked(&top, config, filter_code, stack)?;
                if truncated && ret.len() < config.k {
                    let full = self.fts_ranked_exhaustive(&ast, config, n, avgdl)?;
                    self.fts_fetch_ranked(&full, config, filter_code, stack)?
                } else {
                    (ret, dangling)
                }
            }
            None => {
                let full = self.fts_ranked_exhaustive(&ast, config, n, avgdl)?;
                self.fts_fetch_ranked(&full, config, filter_code, stack)?
            }
        };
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
