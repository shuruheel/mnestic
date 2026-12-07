/*
 * Copyright 2026, The Mnestic Authors.
 *
 * This Source Code Form is subject to the terms of the Mozilla Public License, v. 2.0.
 * If a copy of the MPL was not distributed with this file,
 * You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! Per-`Db` state for optional deferred HNSW maintenance (W4 / D6).
//!
//! Modeled after D8's `FtsPersist` (`fts/persist.rs`): no background threads by
//! default; upkeep runs after scripts finish or via explicit `Db::drain_hnsw_pending`.
//!
//! Cap tracking uses per-index serialized lazy initialization plus **strictly
//! relative-delta** updates (`+1` on reservation, `-reserved` on tx abort/Drop,
//! `-batch_drained` on drain commit, `-released` on the commit of a tx that
//! deleted PENDING records: a pending-only row deleted or leaving the index,
//! or `::reindex`) so concurrent plain-relation writers and drainers never
//! race via absolute `store`s. Every decrement happens after the commit that
//! removed the records, so the counter never falls below the on-disk count.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use miette::Result;
use rustc_hash::{FxHashMap, FxHashSet};

use crate::runtime::relation::RelationId;

/// Sub-batch size for draining pending HNSW rows on plain relations.
pub(crate) const DRAIN_BATCH_SIZE: usize = 64;
/// Sub-batch size for draining pending HNSW rows on transaction-time relations
/// (held under `tt_commit_lock`, so kept smaller).
pub(crate) const DRAIN_BATCH_SIZE_TT: usize = 32;

const RETRY_AFTER: Duration = Duration::from_secs(30);

/// Per-index pending count tracker with serialized lazy initialization and
/// strictly relative-delta atomic updates.
#[derive(Default)]
pub(crate) struct PendingCounterEntry {
    initialized: AtomicBool,
    init_lock: Mutex<bool>,
    approx_pending: AtomicU32,
}

impl PendingCounterEntry {
    /// Ensure `approx_pending` has been seeded from on-disk `PENDING` once
    /// after `Db::open`. Concurrent first-writers serialize on `init_lock`.
    pub(crate) fn ensure_initialized(&self, init_fn: impl FnOnce() -> Result<u32>) -> Result<()> {
        if self.initialized.load(Ordering::Acquire) {
            return Ok(());
        }
        let mut guard = self.init_lock.lock().unwrap_or_else(|p| p.into_inner());
        if !*guard {
            let count = init_fn()?;
            self.approx_pending.store(count, Ordering::Release);
            *guard = true;
            self.initialized.store(true, Ordering::Release);
        }
        Ok(())
    }

    /// Atomically reserve 1 slot if `approx_pending < cap`.
    /// Returns `Some(new_count)` on success or `None` if already at cap.
    pub(crate) fn try_reserve(&self, cap: u32) -> Option<u32> {
        let mut cur = self.approx_pending.load(Ordering::Acquire);
        loop {
            if cur >= cap {
                return None;
            }
            match self.approx_pending.compare_exchange_weak(
                cur,
                cur + 1,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => return Some(cur + 1),
                Err(actual) => cur = actual,
            }
        }
    }

    /// Subtract a relative delta (`reserved`, `batch_drained`, or `released`)
    /// without ever overwriting concurrent `+1`s.
    pub(crate) fn sub_delta(&self, delta: u32) {
        if delta == 0 {
            return;
        }
        let mut cur = self.approx_pending.load(Ordering::Acquire);
        loop {
            let next = cur.saturating_sub(delta);
            match self.approx_pending.compare_exchange_weak(
                cur,
                next,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => return,
                Err(actual) => cur = actual,
            }
        }
    }

    #[cfg(test)]
    pub(crate) fn approx_count(&self) -> u32 {
        self.approx_pending.load(Ordering::Acquire)
    }
}

/// RAII guard holding per-index drain exclusion in `HnswDeferredState::draining`.
pub(crate) struct DrainGuard<'a> {
    state: &'a HnswDeferredState,
    id: RelationId,
}

impl Drop for DrainGuard<'_> {
    fn drop(&mut self) {
        self.state
            .draining
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(&self.id);
    }
}

/// Shared per-`Db` deferred HNSW maintenance coordinator.
#[derive(Default)]
pub(crate) struct HnswDeferredState {
    /// Automatic after-script drain is on by default (`manual == false`).
    manual: AtomicBool,
    /// Indexes marked for automatic upkeep after a script commits.
    wanted: Mutex<BTreeSet<RelationId>>,
    any_wanted: AtomicBool,
    /// Per-index in-process drain exclusion guard.
    draining: Mutex<FxHashSet<RelationId>>,
    /// Per-index cap counters.
    counters: Mutex<FxHashMap<RelationId, Arc<PendingCounterEntry>>>,
    /// Backoff timestamps for indexes whose automatic drain failed unexpectedly.
    failed: Mutex<BTreeMap<RelationId, Instant>>,
}

impl HnswDeferredState {
    /// Turn automatic after-script upkeep off (`manual = true`) or on (`manual = false`).
    pub(crate) fn set_manual(&self, manual: bool) {
        self.manual.store(manual, Ordering::Release);
    }

    pub(crate) fn is_manual(&self) -> bool {
        self.manual.load(Ordering::Acquire)
    }

    /// Return (or create) the per-index `PendingCounterEntry`.
    pub(crate) fn counter(&self, id: RelationId) -> Arc<PendingCounterEntry> {
        let mut map = self.counters.lock().unwrap_or_else(|p| p.into_inner());
        map.entry(id)
            .or_insert_with(|| Arc::new(PendingCounterEntry::default()))
            .clone()
    }

    /// Subtract a relative delta from `id`'s counter if it has been initialized.
    pub(crate) fn sub_delta(&self, id: RelationId, delta: u32) {
        if delta == 0 {
            return;
        }
        let entry = {
            let map = self.counters.lock().unwrap_or_else(|p| p.into_inner());
            map.get(&id).cloned()
        };
        if let Some(entry) = entry {
            if entry.initialized.load(Ordering::Acquire) {
                entry.sub_delta(delta);
            }
        }
    }

    /// Mark an index for automatic drain after the current script/tx finishes.
    pub(crate) fn want(&self, id: RelationId) {
        if self.manual.load(Ordering::Acquire) {
            return;
        }
        {
            let mut failed = self.failed.lock().unwrap_or_else(|p| p.into_inner());
            if let Some(at) = failed.get(&id) {
                if at.elapsed() < RETRY_AFTER {
                    return;
                }
                failed.remove(&id);
            }
        }
        self.wanted
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .insert(id);
        self.any_wanted.store(true, Ordering::Release);
    }

    /// Record an automatic drain failure so the index backs off for [`RETRY_AFTER`].
    pub(crate) fn upkeep_failed(&self, id: RelationId) {
        self.failed
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .insert(id, Instant::now());
    }

    /// Take all indexes marked for automatic upkeep.
    pub(crate) fn take_wanted(&self) -> BTreeSet<RelationId> {
        if self.manual.load(Ordering::Acquire) || !self.any_wanted.swap(false, Ordering::AcqRel) {
            return BTreeSet::new();
        }
        std::mem::take(&mut *self.wanted.lock().unwrap_or_else(|p| p.into_inner()))
    }

    /// Acquire per-index drain exclusion, returning `None` if another thread is
    /// already draining `id`.
    pub(crate) fn try_acquire_drain(&self, id: RelationId) -> Option<DrainGuard<'_>> {
        let mut set = self.draining.lock().unwrap_or_else(|p| p.into_inner());
        if set.insert(id) {
            Some(DrainGuard { state: self, id })
        } else {
            None
        }
    }

    #[cfg(test)]
    pub(crate) fn approx_count(&self, id: RelationId) -> Option<u32> {
        let map = self.counters.lock().unwrap_or_else(|p| p.into_inner());
        map.get(&id)
            .filter(|e| e.initialized.load(Ordering::Acquire))
            .map(|e| e.approx_count())
    }
}
