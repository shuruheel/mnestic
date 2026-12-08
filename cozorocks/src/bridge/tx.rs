/*
 * Copyright 2022, The Cozo Project Authors.
 *
 * This Source Code Form is subject to the terms of the Mozilla Public License, v. 2.0.
 * If a copy of the MPL was not distributed with this file,
 * You can obtain one at https://mozilla.org/MPL/2.0/.
 */

use std::fmt::{Debug, Formatter};
use std::ops::Deref;

use cxx::*;

use crate::bridge::ffi::*;
use crate::bridge::iter::IterBuilder;

pub struct TxBuilder {
    pub(crate) inner: UniquePtr<TxBridge>,
}

pub struct PinSlice {
    pub(crate) inner: UniquePtr<PinnableSlice>,
}

impl Deref for PinSlice {
    type Target = [u8];
    fn deref(&self) -> &Self::Target {
        convert_pinnable_slice_back(&self.inner)
    }
}

impl AsRef<[u8]> for PinSlice {
    fn as_ref(&self) -> &[u8] {
        self as &[u8]
    }
}

impl Debug for PinSlice {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        let to_d: &[u8] = self;
        write!(f, "{to_d:?}")
    }
}

impl TxBuilder {
    #[inline]
    pub fn start(mut self) -> Tx {
        self.inner.pin_mut().start();
        Tx {
            inner: self.inner,
            mg_lock: std::sync::Mutex::new(()),
        }
    }
    #[inline]
    pub fn set_snapshot(mut self, val: bool) -> Self {
        self.inner.pin_mut().set_snapshot(val);
        self
    }
    /// Bind every read of the transaction (point reads, `multi_get`,
    /// iterators) to its snapshot (mnestic fork). Reads then see the
    /// snapshot plus the transaction's own writes, never another
    /// transaction's later commit. Has no effect while no snapshot is set,
    /// and follows `clear_snapshot` (reads see the latest data afterwards).
    #[inline]
    pub fn snapshot_reads(mut self, val: bool) -> Self {
        self.inner.pin_mut().set_snapshot_reads(val);
        self
    }
    #[inline]
    pub fn sync(mut self, val: bool) -> Self {
        set_w_opts_sync(self.inner.pin_mut().get_w_opts(), val);
        self
    }

    #[inline]
    pub fn no_slowdown(mut self, val: bool) -> Self {
        set_w_opts_no_slowdown(self.inner.pin_mut().get_w_opts(), val);
        self
    }

    #[inline]
    pub fn disable_wal(mut self, val: bool) -> Self {
        set_w_opts_disable_wal(self.inner.pin_mut().get_w_opts(), val);
        self
    }

    #[inline]
    pub fn verify_checksums(mut self, val: bool) -> Self {
        self.inner.pin_mut().verify_checksums(val);
        self
    }

    #[inline]
    pub fn fill_cache(mut self, val: bool) -> Self {
        self.inner.pin_mut().fill_cache(val);
        self
    }
}

pub struct Tx {
    pub(crate) inner: UniquePtr<TxBridge>,
    /// Serialises `multi_get`: the bridge keeps per-call scratch (pinned
    /// values) inside the C++ object, so batch calls must not interleave.
    mg_lock: std::sync::Mutex<()>,
}

impl Tx {
    #[inline]
    pub fn set_snapshot(&mut self) {
        self.inner.pin_mut().set_snapshot(true)
    }
    #[inline]
    pub fn clear_snapshot(&mut self) {
        self.inner.pin_mut().clear_snapshot()
    }
    /// Turn snapshot-bound reads on or off for a started transaction
    /// (mnestic fork); see [`TxBuilder::snapshot_reads`]. Iterators already
    /// created keep the binding they started with.
    #[inline]
    pub fn set_snapshot_reads(&mut self, val: bool) {
        self.inner.pin_mut().set_snapshot_reads(val)
    }
    #[inline]
    pub fn put(&self, key: &[u8], val: &[u8]) -> Result<(), RocksDbStatus> {
        let mut status = RocksDbStatus::default();
        self.inner.put(key, val, &mut status);
        if status.is_ok() {
            Ok(())
        } else {
            Err(status)
        }
    }
    #[inline]
    pub fn del(&self, key: &[u8]) -> Result<(), RocksDbStatus> {
        let mut status = RocksDbStatus::default();
        self.inner.del(key, &mut status);
        if status.is_ok() {
            Ok(())
        } else {
            Err(status)
        }
    }
    #[inline]
    pub fn get(&self, key: &[u8], for_update: bool) -> Result<Option<PinSlice>, RocksDbStatus> {
        let mut status = RocksDbStatus::default();
        let ret = self.inner.get(key, for_update, &mut status);
        match status.code {
            StatusCode::kOk => Ok(Some(PinSlice { inner: ret })),
            StatusCode::kNotFound => Ok(None),
            _ => Err(status),
        }
    }
    #[inline]
    pub fn exists(&self, key: &[u8], for_update: bool) -> Result<bool, RocksDbStatus> {
        let mut status = RocksDbStatus::default();
        self.inner.exists(key, for_update, &mut status);
        match status.code {
            StatusCode::kOk => Ok(true),
            StatusCode::kNotFound => Ok(false),
            _ => Err(status),
        }
    }
    /// One non-locking batched read of `keys` through this transaction
    /// (mnestic fork): its own uncommitted writes first, then the database,
    /// exactly as a loop of `get(key, false)` would see them, with one RocksDB
    /// `MultiGet` for the keys the write batch does not settle. Returns one
    /// `Option<Vec<u8>>` per key, in order. A locking read has no batched
    /// form; use `get(key, true)` per key.
    pub fn multi_get(&self, keys: &[&[u8]]) -> Result<Vec<Option<Vec<u8>>>, RocksDbStatus> {
        if keys.is_empty() {
            return Ok(vec![]);
        }
        let mut concat = Vec::with_capacity(keys.iter().map(|k| k.len()).sum());
        let mut lens = Vec::with_capacity(keys.len());
        for k in keys {
            concat.extend_from_slice(k);
            lens.push(k.len() as u64);
        }
        let _guard = self.mg_lock.lock().unwrap_or_else(|e| e.into_inner());
        let mut status = RocksDbStatus::default();
        self.inner.multi_get(&concat, &lens, &mut status);
        if !status.is_ok() {
            return Err(status);
        }
        let mut out = Vec::with_capacity(keys.len());
        let mut failed = None;
        for i in 0..keys.len() {
            let mut val_status = RocksDbStatus::default();
            let val = self.inner.multi_get_val(i as u64, &mut val_status);
            match val_status.code {
                StatusCode::kOk => out.push(Some(val.to_vec())),
                StatusCode::kNotFound => out.push(None),
                _ => {
                    failed = Some(val_status);
                    break;
                }
            }
        }
        self.inner.multi_get_clear();
        match failed {
            Some(status) => Err(status),
            None => Ok(out),
        }
    }
    #[inline]
    pub fn commit(&mut self) -> Result<(), RocksDbStatus> {
        let mut status = RocksDbStatus::default();
        self.inner.pin_mut().commit(&mut status);
        if status.is_ok() {
            Ok(())
        } else {
            Err(status)
        }
    }
    #[inline]
    pub fn rollback(&mut self) -> Result<(), RocksDbStatus> {
        let mut status = RocksDbStatus::default();
        self.inner.pin_mut().rollback(&mut status);
        if status.is_ok() {
            Ok(())
        } else {
            Err(status)
        }
    }
    #[inline]
    pub fn rollback_to_save(&mut self) -> Result<(), RocksDbStatus> {
        let mut status = RocksDbStatus::default();
        self.inner.pin_mut().rollback_to_savepoint(&mut status);
        if status.is_ok() {
            Ok(())
        } else {
            Err(status)
        }
    }
    #[inline]
    pub fn save(&mut self) {
        self.inner.pin_mut().set_savepoint();
    }
    #[inline]
    pub fn pop_save(&mut self) -> Result<(), RocksDbStatus> {
        let mut status = RocksDbStatus::default();
        self.inner.pin_mut().pop_savepoint(&mut status);
        if status.is_ok() {
            Ok(())
        } else {
            Err(status)
        }
    }
    #[inline]
    pub fn iterator(&self) -> IterBuilder {
        IterBuilder {
            inner: self.inner.iterator(),
        }
        .auto_prefix_mode(true)
    }
}
