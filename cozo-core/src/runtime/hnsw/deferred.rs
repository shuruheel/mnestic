/*
 * Copyright 2026, The Mnestic Authors.
 *
 * This Source Code Form is subject to the terms of the Mozilla Public License, v. 2.0.
 * If a copy of the MPL was not distributed with this file,
 * You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! Per-`Db` state for optional deferred HNSW maintenance (W4 / D6).
//!
//! Automatic upkeep runs on one background worker per `Db` (owner decision
//! 2026-12-07), started the first time a deferred index wants draining and
//! woken by [`HnswDeferredState::want`]. [`HnswUpkeepLink`] owns the worker:
//! every user handle of a `Db` shares one link, the worker's own `Db` clone
//! does not, so dropping the last user handle stops and joins the worker and
//! the storage closes. Without a worker (wasm32, or a `Db` built with
//! `Db::new` directly) upkeep runs on the caller's thread after scripts, as
//! D8's `FtsPersist` does. `Db::drain_hnsw_pending` is always synchronous.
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
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant};

use miette::Result;
use rustc_hash::FxHashMap;

use crate::runtime::relation::RelationId;

/// Most rows one drain sub-batch folds in on a plain relation.
pub(crate) const DRAIN_BATCH_SIZE: usize = 32;
/// Most rows one drain sub-batch folds in on a transaction-time relation
/// (held under `tt_commit_lock`, which every transaction-time committer
/// waits for, so kept smaller).
pub(crate) const DRAIN_BATCH_SIZE_TT: usize = 16;
/// A sub-batch stops early once it has run this long (it always folds in at
/// least one row). Writers to the relation wait for at most one sub-batch,
/// and a fixed row count alone is too long on a large graph (~13 ms per
/// insert at 400k rows).
pub(crate) const DRAIN_BATCH_TIME: Duration = Duration::from_millis(20);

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
        let skipped = self
            .state
            .draining
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(&self.id)
            .unwrap_or(false);
        // Automatic upkeep found the index busy while this drain ran and
        // dropped its mark; mark it again, so whatever this drain left
        // pending is drained without waiting for another write.
        if skipped {
            self.state.want(self.id);
        }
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
    /// Per-index in-process drain exclusion guard; the flag records that
    /// automatic upkeep skipped the index while it was held.
    draining: Mutex<FxHashMap<RelationId, bool>>,
    /// Per-index cap counters.
    counters: Mutex<FxHashMap<RelationId, Arc<PendingCounterEntry>>>,
    /// Backoff timestamps for indexes whose automatic drain failed unexpectedly.
    failed: Mutex<BTreeMap<RelationId, Instant>>,
    /// Wakes the background worker (`want`, shutdown).
    wake_lock: Mutex<()>,
    wake: Condvar,
    /// Set when the last user handle of the `Db` is dropped.
    stop: AtomicBool,
    /// A background worker can be started for this `Db`.
    background: AtomicBool,
    /// Test-only: the next drain of any index panics.
    #[cfg(test)]
    pub(crate) panic_next_drain: AtomicBool,
}

impl HnswDeferredState {
    /// Turn automatic after-script upkeep off (`manual = true`) or on (`manual = false`).
    pub(crate) fn set_manual(&self, manual: bool) {
        self.manual.store(manual, Ordering::Release);
        if !manual {
            // Resume a drain the off switch interrupted (see `requeue`).
            self.notify_worker();
        }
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
        self.notify_worker();
    }

    /// Mark an index again that a round of automatic upkeep did not finish
    /// (more pending, or the off switch stopped it). Unlike [`Self::want`]
    /// this keeps the mark while upkeep is off, so turning upkeep back on
    /// resumes the drain without another write.
    pub(crate) fn requeue(&self, id: RelationId) {
        self.wanted
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .insert(id);
        self.any_wanted.store(true, Ordering::Release);
        self.notify_worker();
    }

    fn notify_worker(&self) {
        // Taking the lock orders this notify after a worker's check of
        // `any_wanted`, so the wakeup cannot be lost.
        drop(self.wake_lock.lock().unwrap_or_else(|p| p.into_inner()));
        self.wake.notify_one();
    }

    /// Pending count at which a transaction marks an index for automatic
    /// upkeep: 1 with a background worker (it drains as soon as anything is
    /// pending; a sub-batch takes whatever has accumulated), half the cap
    /// when upkeep runs on the caller's thread.
    pub(crate) fn drain_trigger(&self, pending_cap: u32) -> u32 {
        if self.background.load(Ordering::Acquire) {
            1
        } else {
            (pending_cap / 2).max(1)
        }
    }

    /// Whether an index waits for automatic upkeep.
    pub(crate) fn has_wanted(&self) -> bool {
        !self.is_manual() && self.any_wanted.load(Ordering::Acquire)
    }

    /// Whether the worker has been told to stop.
    pub(crate) fn stopping(&self) -> bool {
        self.stop.load(Ordering::Acquire)
    }

    /// Park the background worker until an index wants draining (`true`) or
    /// the `Db` is going away (`false`).
    pub(crate) fn wait_for_work(&self) -> bool {
        let mut guard = self.wake_lock.lock().unwrap_or_else(|p| p.into_inner());
        loop {
            if self.stopping() {
                return false;
            }
            if self.has_wanted() {
                return true;
            }
            guard = self
                .wake
                .wait_timeout(guard, Duration::from_secs(1))
                .unwrap_or_else(|p| p.into_inner())
                .0;
        }
    }

    fn shutdown(&self) {
        self.stop.store(true, Ordering::Release);
        drop(self.wake_lock.lock().unwrap_or_else(|p| p.into_inner()));
        self.wake.notify_all();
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
        self.acquire_drain(id, false)
    }

    /// [`Self::try_acquire_drain`] for automatic upkeep, which gives up on a
    /// busy index: the holder's guard then marks the index again on release.
    pub(crate) fn try_acquire_drain_for_upkeep(&self, id: RelationId) -> Option<DrainGuard<'_>> {
        self.acquire_drain(id, true)
    }

    fn acquire_drain(&self, id: RelationId, note_skip: bool) -> Option<DrainGuard<'_>> {
        let mut map = self.draining.lock().unwrap_or_else(|p| p.into_inner());
        match map.entry(id) {
            std::collections::hash_map::Entry::Occupied(mut held) => {
                if note_skip {
                    *held.get_mut() = true;
                }
                None
            }
            std::collections::hash_map::Entry::Vacant(free) => {
                free.insert(false);
                Some(DrainGuard { state: self, id })
            }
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

type WorkerSpawner = Box<dyn Fn() -> std::io::Result<std::thread::JoinHandle<()>> + Send + Sync>;

/// Owner of the background drain worker. One link is shared by every user
/// handle (clone) of a `Db`; the worker's own `Db` clone carries a different,
/// inert link, so the worker never keeps the user's link alive. Dropping the
/// link (the last user handle) stops the worker between sub-batches, joins
/// it, then drops the worker's `Db` clone, so the storage closes.
pub(crate) struct HnswUpkeepLink {
    state: Arc<HnswDeferredState>,
    spawner: OnceLock<WorkerSpawner>,
    worker: Mutex<Option<std::thread::JoinHandle<()>>>,
}

impl HnswUpkeepLink {
    pub(crate) fn new(state: Arc<HnswDeferredState>) -> Self {
        Self {
            state,
            spawner: OnceLock::new(),
            worker: Mutex::new(None),
        }
    }

    /// Install the function that starts the worker (once per `Db`).
    pub(crate) fn install(&self, spawner: WorkerSpawner) {
        if self.spawner.set(spawner).is_ok() {
            self.state.background.store(true, Ordering::Release);
        }
    }

    /// Make sure the worker runs. `false` when this `Db` has no worker (no
    /// spawner installed, or the thread could not be started): the caller
    /// then drains on its own thread.
    pub(crate) fn ensure_worker(&self) -> bool {
        let Some(spawner) = self.spawner.get() else {
            return false;
        };
        let mut worker = self.worker.lock().unwrap_or_else(|p| p.into_inner());
        if worker.as_ref().is_some_and(|h| !h.is_finished()) {
            return true;
        }
        if self.state.stopping() {
            return false;
        }
        match spawner() {
            Ok(handle) => {
                *worker = Some(handle);
                true
            }
            Err(error) => {
                log::warn!("hnsw.deferred_upkeep: background worker not started: {error}");
                false
            }
        }
    }

    #[cfg(test)]
    pub(crate) fn worker_running(&self) -> bool {
        self.worker
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .as_ref()
            .is_some_and(|h| !h.is_finished())
    }
}

impl Drop for HnswUpkeepLink {
    fn drop(&mut self) {
        let handle = self
            .worker
            .get_mut()
            .unwrap_or_else(|p| p.into_inner())
            .take();
        if let Some(handle) = handle {
            self.state.shutdown();
            let _ = handle.join();
        }
    }
}
