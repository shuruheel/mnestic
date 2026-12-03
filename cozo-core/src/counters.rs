/*
 * Copyright 2026, Shan Rizvi (mnestic fork).
 * This Source Code Form is subject to the terms of the Mozilla Public License, v. 2.0.
 */

//! Write-path operation counters (mnestic fork; write-path plan, decision D0).
//!
//! Without the `test-hooks` feature every function here is an inlined no-op
//! and [`Timer`] is a zero-sized value with no `Drop`, so release builds pay
//! nothing. With it, each counter is a thread-local integer that moves only
//! while a [`crate::measurement::capture`] with recording enabled runs on the
//! same thread, and the capture's `Trace` carries the totals. Index
//! maintenance on the insert path runs on the calling thread (no worker
//! threads), so a thread-local total is complete for one script.
//!
//! Counting rules:
//! - `store.*` counts calls into a `StoreTx` of the RocksDB and in-memory
//!   backends. `get` includes `exists`. A backend without a batched read
//!   (in-memory) also counts each key of a `multi_get` as a `get`.
//!   `seek` is the creation of a range iterator, including its first seek;
//!   `step` is one `next()` on it, the final one that ends the range included.
//!   A skip-scan iterator seeks inside `next()`, so those seeks count as steps.
//! - `*_ns` is wall time inside the counted call, measured with `Instant`
//!   (about 20–40 ns of overhead per timed call). Timers nest: storage time
//!   is also inside the HNSW phase that issued it.
//! - `hnsw.*` phases are per graph operation; see the call sites in
//!   `runtime/hnsw.rs` for what each one covers.

macro_rules! counters {
    ($($(#[$doc:meta])* $name:ident => $label:literal,)*) => {
        /// One write-path counter. See the module documentation.
        #[derive(Clone, Copy, Debug, PartialEq, Eq)]
        #[repr(usize)]
        pub(crate) enum Counter {
            $($(#[$doc])* $name,)*
        }
        impl Counter {
            #[cfg_attr(not(feature = "test-hooks"), allow(dead_code))]
            pub(crate) const ALL: &'static [Counter] = &[$(Counter::$name,)*];
            #[cfg_attr(not(feature = "test-hooks"), allow(dead_code))]
            pub(crate) const fn label(self) -> &'static str {
                match self {
                    $(Counter::$name => $label,)*
                }
            }
        }
    };
}

counters! {
    StoreGet => "store.get",
    StoreGetNs => "store.get_ns",
    StoreMultiGet => "store.multi_get",
    StoreMultiGetKeys => "store.multi_get_keys",
    StoreMultiGetNs => "store.multi_get_ns",
    StorePut => "store.put",
    StorePutNs => "store.put_ns",
    StoreDel => "store.del",
    StoreDelNs => "store.del_ns",
    StoreSeek => "store.seek",
    StoreSeekNs => "store.seek_ns",
    StoreStep => "store.step",
    StoreStepNs => "store.step_ns",
    StoreReadMaxNs => "store.read_max_ns",
    FtsLookupResolution => "fts.lookup_resolution",

    /// `put_into_relation` (plain) or `buffer_tt_puts` (transaction-time):
    /// one per statement that writes rows.
    StmtPut => "stmt.put",
    StmtPutNs => "stmt.put_ns",

    /// One `hnsw_put_inner` call: a row offered to one HNSW index.
    HnswPut => "hnsw.put",
    HnswPutNs => "hnsw.put_ns",
    /// `hnsw_remove_except` called from the insert path: the level-0 prefix
    /// scan for a row's stale sub-vectors, plus removing any it finds.
    HnswStaleScan => "hnsw.stale_scan",
    HnswStaleScanNs => "hnsw.stale_scan_ns",
    /// Rows that level-0 prefix scan decoded (insert and removal paths).
    HnswStaleScanRows => "hnsw.stale_scan_rows",
    /// The self-row hash check at the start of `hnsw_put_vector`.
    HnswHashCheck => "hnsw.hash_check",
    HnswHashCheckNs => "hnsw.hash_check_ns",
    /// Vectors whose stored hash matched, so the insert was skipped.
    HnswHashSkip => "hnsw.hash_skip",
    /// Vectors inserted into the graph (one per field and sub-vector).
    HnswInsert => "hnsw.insert",
    /// Entry-point lookup (`scan_bounded_prefix` for the canary row).
    HnswEntryPoint => "hnsw.entry_point",
    HnswEntryPointNs => "hnsw.entry_point_ns",
    /// Candidate search: one `hnsw_search_level` call, descent or `ef` search.
    HnswSearch => "hnsw.search",
    HnswSearchNs => "hnsw.search_ns",
    /// Neighbour selection: one `hnsw_select_neighbours_heuristic` call,
    /// for the inserted vertex or inside a shrink.
    HnswSelect => "hnsw.select",
    HnswSelectNs => "hnsw.select_ns",
    /// Linking one level: the new vertex's self row, its edges, each
    /// neighbour's back-link, degree update and shrink, and the orphan guard.
    HnswConnect => "hnsw.connect",
    HnswConnectNs => "hnsw.connect_ns",
    /// One `hnsw_shrink_neighbour` call (a neighbour over its degree cap).
    HnswShrink => "hnsw.shrink",
    HnswShrinkNs => "hnsw.shrink_ns",
    /// Shrinks that took a precomputed fast drop instead of a re-selection.
    HnswShrinkFast => "hnsw.shrink_fast",
    /// Path-preservation proofs run by shrinks (`hnsw_preserve_pruned_paths`).
    HnswPathProof => "hnsw.path_proof",
    HnswPathProofNs => "hnsw.path_proof_ns",
    /// Adjacency reads: one prefix scan of a vertex's edges at one level.
    HnswAdjScan => "hnsw.adj_scan",
    /// Live edge rows those scans decoded into tuples, and the decode time.
    HnswAdjRows => "hnsw.adj_rows",
    HnswAdjDecodeNs => "hnsw.adj_decode_ns",
    /// Rows those scans stepped over because they were marked ignored.
    HnswAdjIgnored => "hnsw.adj_ignored",
    /// Distance evaluations.
    HnswDist => "hnsw.dist",
    /// Vector fetches from the base relation on a vector-cache miss: store
    /// calls, keys, and the time to read and decode them.
    HnswVecFetch => "hnsw.vec_fetch",
    HnswVecFetchKeys => "hnsw.vec_fetch_keys",
    HnswVecFetchNs => "hnsw.vec_fetch_ns",

    /// Transaction-time commits: candidate search before the commit lock
    /// (`prewarm_tt_hnsw_outside_lock`) and index maintenance under it.
    TtPrewarm => "tt.prewarm",
    TtPrewarmNs => "tt.prewarm_ns",
    TtMaintain => "tt.maintain",
    TtMaintainNs => "tt.maintain_ns",

    /// Full-text totals upkeep after a script (`Db::maintain_fts_stats`):
    /// seeding or folding the indexes that script marked. Runs after the
    /// script's transaction is gone; it is write-tail cost, not index-insert
    /// cost.
    FtsUpkeep => "fts.upkeep",
    FtsUpkeepNs => "fts.upkeep_ns",
}

/// Add `n` to `counter` when a recording capture is active on this thread.
#[inline(always)]
pub(crate) fn add(counter: Counter, n: u64) {
    #[cfg(feature = "test-hooks")]
    imp::add(counter, n);
    #[cfg(not(feature = "test-hooks"))]
    let _ = (counter, n);
}

/// Times a scope into a pair of counters: on drop, `count` gains one and
/// `ns` gains the elapsed nanoseconds. Inert unless a recording capture is
/// active on this thread when the timer starts.
#[must_use]
pub(crate) struct Timer {
    #[cfg(feature = "test-hooks")]
    inner: Option<(Counter, Counter, std::time::Instant)>,
}

#[inline(always)]
pub(crate) fn timer(count: Counter, ns: Counter) -> Timer {
    #[cfg(feature = "test-hooks")]
    {
        Timer {
            inner: imp::active().then(|| (count, ns, std::time::Instant::now())),
        }
    }
    #[cfg(not(feature = "test-hooks"))]
    {
        let _ = (count, ns);
        Timer {}
    }
}

#[cfg(feature = "test-hooks")]
impl Drop for Timer {
    #[inline]
    fn drop(&mut self) {
        if let Some((count, ns, start)) = self.inner.take() {
            imp::add(count, 1);
            let elapsed = start.elapsed().as_nanos() as u64;
            imp::add(ns, elapsed);
            if matches!(
                count,
                Counter::StoreGet
                    | Counter::StoreMultiGet
                    | Counter::StoreSeek
                    | Counter::StoreStep
            ) {
                imp::record_max(Counter::StoreReadMaxNs, elapsed);
            }
        }
    }
}

/// Counts and times each `next()` of a storage iterator as a `store.step`.
#[cfg(feature = "test-hooks")]
pub(crate) struct CountedIter<I>(I);

#[cfg(feature = "test-hooks")]
impl<I: Iterator> Iterator for CountedIter<I> {
    type Item = I::Item;
    #[inline]
    fn next(&mut self) -> Option<I::Item> {
        let _t = timer(Counter::StoreStep, Counter::StoreStepNs);
        self.0.next()
    }
}

#[cfg(feature = "test-hooks")]
#[inline(always)]
pub(crate) fn counted<I: Iterator>(iter: I) -> CountedIter<I> {
    CountedIter(iter)
}

#[cfg(not(feature = "test-hooks"))]
#[inline(always)]
pub(crate) fn counted<I: Iterator>(iter: I) -> I {
    iter
}

#[cfg(feature = "test-hooks")]
pub(crate) mod imp {
    use super::Counter;
    use std::cell::Cell;

    const N: usize = Counter::ALL.len();

    thread_local! {
        static ACTIVE: Cell<bool> = const { Cell::new(false) };
        static VALUES: [Cell<u64>; N] = const { [const { Cell::new(0) }; N] };
    }

    #[inline(always)]
    pub(crate) fn active() -> bool {
        ACTIVE.with(Cell::get)
    }

    #[inline(always)]
    pub(crate) fn add(counter: Counter, n: u64) {
        if active() {
            VALUES.with(|v| {
                let c = &v[counter as usize];
                c.set(c.get().wrapping_add(n));
            });
        }
    }

    pub(super) fn record_max(counter: Counter, sample: u64) {
        VALUES.with(|v| {
            let slot = &v[counter as usize];
            slot.set(slot.get().max(sample));
        });
    }

    /// Zero every counter and start or stop recording on this thread.
    pub(crate) fn reset(recording: bool) {
        VALUES.with(|v| v.iter().for_each(|c| c.set(0)));
        ACTIVE.with(|a| a.set(recording));
    }

    pub(crate) fn stop() {
        ACTIVE.with(|a| a.set(false));
    }

    /// The non-zero counters, by label.
    pub(crate) fn snapshot() -> std::collections::BTreeMap<&'static str, u64> {
        VALUES.with(|v| {
            Counter::ALL
                .iter()
                .filter_map(|&c| {
                    let n = v[c as usize].get();
                    (n != 0).then(|| (c.label(), n))
                })
                .collect()
        })
    }
}
