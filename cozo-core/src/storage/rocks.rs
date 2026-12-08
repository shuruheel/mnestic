/*
 * Copyright 2022, The Cozo Project Authors.
 *
 * This Source Code Form is subject to the terms of the Mozilla Public License, v. 2.0.
 * If a copy of the MPL was not distributed with this file,
 * You can obtain one at https://mozilla.org/MPL/2.0/.
 */

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use log::{info, warn};
use miette::{miette, IntoDiagnostic, Result, WrapErr};

use cozorocks::{DbBuilder, DbIter, RocksDb, SnapReader, Tx};
pub use cozorocks::{RocksMemoryConfig, RocksMemoryConfigError, RocksMemoryResources};

use crate::counters::{add as count, counted, timer, Counter};
use crate::data::tuple::{check_key_for_validity, Tuple};
use crate::data::value::ValidityTs;
use crate::runtime::db::{BadDbInit, DbManifest};
use crate::runtime::relation::{try_decode_tuple_from_kv, try_extend_tuple_from_v};
use crate::storage::{Storage, StoreTx};
use crate::utils::swap_option_result;
use crate::Db;

const KEY_PREFIX_LEN: usize = 9;
const CURRENT_STORAGE_VERSION: u64 = 3;

/// Creates a RocksDB database object.
/// This is currently the fastest persistent storage and it can
/// sustain huge concurrency.
/// Supports concurrent readers and writers.
///
/// Persisted BM25 corpus totals are on (see
/// [`Db::enable_persisted_fts_stats`]); [`new_cozo_rocksdb_without_fts_stats`]
/// opens without them.
pub fn new_cozo_rocksdb(path: impl AsRef<Path>) -> Result<Db<RocksDbStorage>> {
    let ret = new_cozo_rocksdb_without_fts_stats(path)?;
    ret.enable_persisted_fts_stats()?;
    Ok(ret)
}

/// [`new_cozo_rocksdb`] without persisted BM25 corpus totals: a full-text
/// search that cannot reuse in-memory totals (the first after open, or one
/// overlapping a write) scans the index's postings for them. Records an
/// earlier run left on disk are distrusted by the next open that enables them.
pub fn new_cozo_rocksdb_without_fts_stats(path: impl AsRef<Path>) -> Result<Db<RocksDbStorage>> {
    let db_builder = prepare_db_builder(path.as_ref())?;
    let db = db_builder.build()?;

    let ret = Db::new(RocksDbStorage::new(db))?;
    ret.initialize()?;
    ret.enable_background_hnsw_upkeep();
    Ok(ret)
}

/// Creates a RocksDB database object participating in a shared cross-instance
/// memory envelope (mnestic fork, docs/specs/cross-instance-memory.md §4).
/// Build ONE [`RocksMemoryResources`] handle from a [`RocksMemoryConfig`] and
/// open every participating instance with a clone of it: they then share one
/// block cache (the envelope) and one WriteBufferManager charged into it.
///
/// The handle OVERRIDES any `block_cache` a `<path>/options` file declares (a
/// live shared object cannot be expressed in an INI file); the override is
/// logged loudly with both capacities, never applied silently. Everything
/// else in the options file is honored as usual.
///
/// Persisted BM25 corpus totals are on, as with [`new_cozo_rocksdb`]; a host
/// that wants them off calls [`Db::disable_persisted_fts_stats`] before any
/// write.
pub fn new_cozo_rocksdb_with_memory(
    path: impl AsRef<Path>,
    memory: &RocksMemoryResources,
) -> Result<Db<RocksDbStorage>> {
    let ret = open_with_memory(path, memory)?;
    ret.enable_persisted_fts_stats()?;
    Ok(ret)
}

pub(crate) fn open_with_memory(
    path: impl AsRef<Path>,
    memory: &RocksMemoryResources,
) -> Result<Db<RocksDbStorage>> {
    let db_builder = prepare_db_builder(path.as_ref())?;
    let (db, report) = db_builder.build_with_memory(memory)?;
    if report.overrode_options_file_cache {
        warn!(
            "shared memory envelope overrides the options-file block_cache for {}: \
             options file declared a {}-byte cache, shared cache capacity is {} bytes",
            path.as_ref().to_string_lossy(),
            report.options_file_cache_capacity,
            report.shared_cache_capacity
        );
    }

    let ret = Db::new(RocksDbStorage::new(db))?;
    ret.initialize()?;
    ret.enable_background_hnsw_upkeep();
    Ok(ret)
}

/// Shared open-path setup for [`new_cozo_rocksdb`] and
/// [`new_cozo_rocksdb_with_memory`]: directory + manifest handling, options
/// file discovery, and the `DbBuilder` knobs. Extracted verbatim so the
/// no-handle path stays bit-identical.
fn prepare_db_builder(path: &Path) -> Result<DbBuilder> {
    let builder = DbBuilder::default().path(path);
    fs::create_dir_all(path).map_err(|err| {
        BadDbInit(format!(
            "cannot create directory {}: {}",
            path.to_string_lossy(),
            err
        ))
    })?;
    let path_buf = PathBuf::from(path);

    let is_new = {
        let mut manifest_path = path_buf.clone();
        manifest_path.push("manifest");

        if manifest_path.exists() {
            let existing: DbManifest = rmp_serde::from_slice(
                &fs::read(manifest_path)
                    .into_diagnostic()
                    .wrap_err_with(|| "when reading manifest")?,
            )
            .into_diagnostic()
            .wrap_err_with(|| "when reading manifest")?;
            assert_eq!(
                existing.storage_version, CURRENT_STORAGE_VERSION,
                "Unknown storage version {}",
                existing.storage_version
            );

            false
        } else {
            fs::write(
                manifest_path,
                rmp_serde::to_vec_named(&DbManifest {
                    storage_version: CURRENT_STORAGE_VERSION,
                })
                .into_diagnostic()
                .wrap_err_with(|| "when serializing manifest")?,
            )
            .into_diagnostic()
            .wrap_err_with(|| "when serializing manifest")?;
            true
        }
    };

    let mut store_path = path_buf.clone();
    store_path.push("data");

    let store_path = store_path
        .to_str()
        .ok_or_else(|| miette!("bad path name"))?;

    let mut options_path = path_buf.clone();
    options_path.push("options");

    let options_path = if Path::exists(&options_path) {
        info!(
            "RockDB storage engine will use options file {}",
            options_path.to_string_lossy()
        );
        options_path
            .to_str()
            .ok_or_else(|| miette!("bad path name"))?
    } else {
        ""
    };

    let mut builder = builder
        .create_if_missing(is_new)
        .use_capped_prefix_extractor(true, KEY_PREFIX_LEN)
        .use_bloom_filter(true, 9.9, true)
        .path(store_path)
        .options_path(options_path);
    // Default lazy 128 MiB block cache cap when the caller supplies no options
    // file (overridden automatically when opening under a shared memory
    // envelope). RocksDB's tiny built-in default cache caused SST Bloom filter
    // blocks to evict and re-checksum on every HNSW prefix seek (E6).
    if options_path.is_empty() {
        builder.opts.block_cache_size = 128 << 20;
    }
    Ok(builder)
}

/// Typed conflict error for the process-default shared memory envelope
/// (mnestic fork, docs/specs/cross-instance-memory.md §4): the process
/// default is constructed once from the first config seen; a later differing
/// request is refused, naming both configs — never first-writer-wins
/// silently. An identical config joins the existing handle.
#[derive(Debug, thiserror::Error, miette::Diagnostic)]
#[error(
    "conflicting `shared_memory` config for the process-default RocksDB memory envelope: \
     already initialized with {existing:?}; this open requested {requested:?}"
)]
#[diagnostic(code(mnestic::rocks::shared_memory_config_conflict))]
pub struct SharedMemoryConfigConflict {
    /// The canonical config the process default was constructed from.
    pub existing: RocksMemoryConfig,
    /// The differing config this open requested.
    pub requested: RocksMemoryConfig,
}

/// The process-default shared memory envelope: the canonical config plus the
/// live handle, fixed by the first use. Deliberately not a naked `once_flag`:
/// config equality is checked on every later request.
static PROCESS_DEFAULT_MEMORY: Mutex<Option<(RocksMemoryConfig, RocksMemoryResources)>> =
    Mutex::new(None);

/// Resolves the process-default shared memory handle for `config` (mnestic
/// fork, docs/specs/cross-instance-memory.md §4 — the entry point reachable
/// from string-configured hosts via `DbInstance::new`'s options JSON). First
/// use constructs and stores the canonical (config, handle) pair; an
/// identical later config joins; a differing one is a typed
/// [`SharedMemoryConfigConflict`]. The explicit-handle path
/// ([`new_cozo_rocksdb_with_memory`]) never consults this.
pub fn process_default_rocks_memory(config: RocksMemoryConfig) -> Result<RocksMemoryResources> {
    let mut guard = PROCESS_DEFAULT_MEMORY
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    match &*guard {
        Some((existing, handle)) => {
            if *existing == config {
                Ok(handle.clone())
            } else {
                Err(SharedMemoryConfigConflict {
                    existing: existing.clone(),
                    requested: config,
                }
                .into())
            }
        }
        None => {
            let handle = RocksMemoryResources::new(config.clone()).into_diagnostic()?;
            *guard = Some((config, handle.clone()));
            Ok(handle)
        }
    }
}

/// Per-instance RocksDB memory property reads (mnestic fork,
/// docs/specs/cross-instance-memory.md §5). Each field mirrors the RocksDB
/// int property of the same name; `None` when the property is unavailable
/// (and, via the `DbInstance`-level accessor, on non-RocksDB engines).
///
/// These measure RocksDB's storage-side memory only. They are disjoint from
/// the query memory budget's evaluation-time estimate; neither counts the
/// other's bytes.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RocksMemoryStats {
    /// `rocksdb.block-cache-usage` — with a shared envelope this is the
    /// SHARED cache's usage (real blocks + WriteBufferManager dummy entries),
    /// so every participating instance reports the same value.
    pub block_cache_usage: Option<u64>,
    /// `rocksdb.cur-size-all-mem-tables` — this instance's active and
    /// unflushed immutable memtables (bytes).
    pub cur_size_all_mem_tables: Option<u64>,
    /// `rocksdb.estimate-table-readers-mem` — table-reader memory outside the
    /// block cache; NOT charged into the shared envelope.
    pub estimate_table_readers_mem: Option<u64>,
}

/// RocksDB storage engine
#[derive(Clone)]
pub struct RocksDbStorage {
    db: RocksDb,
    /// When set, every write transaction's commit fsyncs the WAL first
    /// (`WriteOptions.sync = true`). See `Storage::set_durable_writes` for the
    /// contract; `Arc` because clones of the storage must share the knob.
    sync_writes: Arc<AtomicBool>,
}

impl RocksDbStorage {
    pub(crate) fn new(db: RocksDb) -> Self {
        Self {
            db,
            sync_writes: Arc::new(AtomicBool::new(false)),
        }
    }

    /// Per-instance memory property reads (mnestic fork,
    /// docs/specs/cross-instance-memory.md §5). Fields are `None` when
    /// RocksDB cannot answer for this instance.
    pub fn memory_stats(&self) -> RocksMemoryStats {
        RocksMemoryStats {
            block_cache_usage: self.db.block_cache_usage().ok(),
            cur_size_all_mem_tables: self.db.cur_size_all_mem_tables().ok(),
            estimate_table_readers_mem: self.db.estimate_table_readers_mem().ok(),
        }
    }
}

impl Db<RocksDbStorage> {
    /// Turn on persisted BM25 corpus totals (mnestic fork; see
    /// `fts/persist.rs`). [`new_cozo_rocksdb`] and
    /// [`new_cozo_rocksdb_with_memory`] already call this, and a second call
    /// returns the first call's outcome, so hosts need it only after
    /// [`new_cozo_rocksdb_without_fts_stats`].
    ///
    /// The records written by an earlier run are trusted only if nothing has
    /// written to the store since that run's clean close: the marker written
    /// at close must equal RocksDB's latest sequence number now. Otherwise a
    /// new epoch makes every existing record invisible, and indexes stay
    /// unseeded (searches behave as without this feature) until
    /// [`Db::seed_fts_stats`] runs.
    pub fn enable_persisted_fts_stats(&self) -> Result<crate::fts::persist::FtsStatsOpen> {
        use crate::fts::persist::{decode_marker, encode_marker, marker_key, FtsStatsOpen};
        // Already on (the open path enables it by default): report what the
        // first enable found instead of starting a new epoch.
        if let Some(outcome) = self.fts_persist.opened() {
            return Ok(outcome);
        }
        let current = self.db.db.latest_sequence_number();
        let marker = {
            let tx = self.db.transact(false)?;
            tx.get(&marker_key(), false)?.and_then(|v| decode_marker(&v))
        };
        let (epoch, outcome) = match marker {
            Some((seq, epoch)) if seq == current => (epoch, FtsStatsOpen::Trusted),
            _ => (rand::random::<u64>(), FtsStatsOpen::Reset),
        };
        let storage = self.db.clone();
        self.fts_persist.enable(
            epoch,
            outcome,
            Box::new(move |epoch| {
                // The marker records the sequence number its own write will
                // produce. If that prediction is wrong, the next open sees a
                // mismatch and resets, which is safe.
                let predicted = storage.db.latest_sequence_number().wrapping_add(1);
                let write = || -> Result<()> {
                    let mut tx = storage.transact(true)?;
                    tx.put(&marker_key(), &encode_marker(predicted, epoch))?;
                    tx.commit()
                };
                if let Err(error) = write() {
                    log::warn!("fts.persisted_stats_marker: could not write the close marker: {error}");
                }
            }),
        );
        Ok(outcome)
    }

    /// Per-instance RocksDB memory property reads (mnestic fork,
    /// docs/specs/cross-instance-memory.md §5). See [`RocksMemoryStats`].
    pub fn rocksdb_memory_stats(&self) -> RocksMemoryStats {
        self.db.memory_stats()
    }
}

impl Storage<'_> for RocksDbStorage {
    type Tx = RocksDbTx;

    fn storage_kind(&self) -> &'static str {
        "rocksdb"
    }

    fn transact(&self, write: bool) -> Result<Self::Tx> {
        // Read-only scripts read the base DB through a plain snapshot instead
        // of a pessimistic transaction (mnestic fork): same consistent view as
        // before — the old read path also pinned one snapshot — but with no
        // lock-manager bookkeeping and no write-batch overlay consulted on
        // every read. Writes keep the pessimistic transaction unchanged.
        let inner = if write {
            let mut builder = self.db.transact().set_snapshot(true);
            if self.sync_writes.load(Ordering::Relaxed) {
                // Durable-writes knob (mnestic fork): fsync the WAL on commit.
                builder = builder.sync(true);
            }
            // Taken before the snapshot, so a commit racing the begin counts
            // as concurrent (the safe direction for `read_skew_possible`).
            let begin_seq = self.db.latest_sequence_number();
            RocksTxInner::Txn(builder.start(), self.db.clone(), begin_seq)
        } else {
            RocksTxInner::Snap(self.db.snapshot_read())
        };
        Ok(RocksDbTx {
            inner,
            reads_pinned: false,
        })
    }

    fn set_durable_writes(&self, durable: bool) -> bool {
        self.sync_writes.store(durable, Ordering::Relaxed);
        true
    }

    fn range_compact(&self, lower: &[u8], upper: &[u8]) -> Result<()> {
        self.db.range_compact(lower, upper).into_diagnostic()
    }

    fn batch_put<'a>(
        &'a self,
        data: Box<dyn Iterator<Item = Result<(Vec<u8>, Vec<u8>)>> + 'a>,
    ) -> Result<()> {
        for result in data {
            let (key, val) = result?;
            self.db.raw_put(&key, &val)?;
        }
        Ok(())
    }

    fn supports_sst_ingest(&self) -> bool {
        true
    }

    fn supports_concurrent_writers(&self) -> bool {
        true
    }

    fn ingest_sorted<'a>(
        &'a self,
        entries: Box<dyn Iterator<Item = Result<(Vec<u8>, Vec<u8>)>> + 'a>,
    ) -> Result<()> {
        // Build the SST in a sibling of the RocksDB data directory (same
        // filesystem → cheap ingest copy, and a cozo-managed dir RocksDB won't
        // scan). A process-unique, monotonic name avoids collisions; index
        // builds are also serialised by the per-relation write lock. (mnestic fork)
        static SST_SEQ: AtomicU64 = AtomicU64::new(0);
        let data_dir = self.db.db_path();
        let staging_dir = Path::new(&data_dir)
            .parent()
            .map(|p| p.to_path_buf())
            .unwrap_or_else(|| PathBuf::from(&data_dir));
        let seq = SST_SEQ.fetch_add(1, Ordering::Relaxed);
        let sst_path = staging_dir.join(format!("idx_build_{}_{}.sst", std::process::id(), seq));
        let sst_path_str = sst_path
            .to_str()
            .ok_or_else(|| miette!("bad SST staging path"))?;
        // Opening the writer creates the file, so remove it on every exit path:
        // nothing to publish, an entry or writer error, a failed ingest, and
        // success (ingest copies it). Declared before the writer, so the writer
        // is closed first. (mnestic fork)
        let _staging = StagingSst(sst_path.clone());

        let mut writer = self
            .db
            .get_sst_writer(sst_path_str)
            .into_diagnostic()
            .wrap_err("creating SST writer for index build")?;
        let mut wrote_any = false;
        for result in entries {
            let (key, val) = result?;
            writer.put(&key, &val).into_diagnostic()?;
            wrote_any = true;
        }
        if !wrote_any {
            // An empty SST cannot be finished/ingested; nothing to publish.
            return Ok(());
        }
        writer
            .finish()
            .into_diagnostic()
            .wrap_err("finalising SST for index build")?;
        self.db
            .ingest_sst_file(sst_path_str)
            .into_diagnostic()
            .wrap_err("ingesting SST for index build")
    }
}

/// A staging SST written by `ingest_sorted`, deleted (best effort) when dropped.
/// (mnestic fork)
struct StagingSst(PathBuf);

impl Drop for StagingSst {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

pub struct RocksDbTx {
    inner: RocksTxInner,
    /// Reads are bound to the transaction's snapshot (mnestic fork,
    /// `pin_reads_to_snapshot`).
    reads_pinned: bool,
}

enum RocksTxInner {
    /// Pessimistic transaction — all writing scripts. Also holds the
    /// database and its latest sequence number when the transaction began,
    /// for `read_skew_possible` (mnestic fork).
    Txn(Tx, RocksDb, u64),
    /// Plain snapshot reads — read-only scripts (mnestic fork).
    Snap(SnapReader),
}

unsafe impl Sync for RocksDbTx {}

impl RocksDbTx {
    #[inline]
    fn read_only_write_err() -> miette::Report {
        miette!("write operation attempted in a read-only transaction")
    }

    #[inline]
    fn iter_builder(&self) -> cozorocks::IterBuilder {
        match &self.inner {
            RocksTxInner::Txn(tx, ..) => tx.iterator(),
            RocksTxInner::Snap(snap) => snap.iterator(),
        }
    }
}

impl<'s> StoreTx<'s> for RocksDbTx {
    #[inline]
    fn get(&self, key: &[u8], for_update: bool) -> Result<Option<Vec<u8>>> {
        let _t = timer(Counter::StoreGet, Counter::StoreGetNs);
        match &self.inner {
            RocksTxInner::Txn(tx, ..) => Ok(tx.get(key, for_update)?.map(|v| v.to_vec())),
            RocksTxInner::Snap(snap) => {
                if for_update {
                    return Err(Self::read_only_write_err());
                }
                Ok(snap.get(key)?.map(|v| v.to_vec()))
            }
        }
    }

    fn multi_get(&self, keys: &[Vec<u8>], for_update: bool) -> Result<Vec<Option<Vec<u8>>>> {
        let _t = timer(Counter::StoreMultiGet, Counter::StoreMultiGetNs);
        count(Counter::StoreMultiGetKeys, keys.len() as u64);
        match &self.inner {
            // A locking read has no batched form (RocksDB's MultiGetForUpdate
            // is a loop of locking gets): keep the per-key loop so every key
            // is still locked (write-path plan, D2).
            RocksTxInner::Txn(tx, ..) if for_update => keys
                .iter()
                .map(|k| Ok(tx.get(k, true)?.map(|v| v.to_vec())))
                .collect(),
            RocksTxInner::Txn(tx, ..) => {
                let refs: Vec<&[u8]> = keys.iter().map(|k| k.as_slice()).collect();
                Ok(tx.multi_get(&refs)?)
            }
            RocksTxInner::Snap(snap) => {
                if for_update {
                    return Err(Self::read_only_write_err());
                }
                let refs: Vec<&[u8]> = keys.iter().map(|k| k.as_slice()).collect();
                Ok(snap.multi_get(&refs)?)
            }
        }
    }

    #[inline]
    fn put(&mut self, key: &[u8], val: &[u8]) -> Result<()> {
        let _t = timer(Counter::StorePut, Counter::StorePutNs);
        match &self.inner {
            RocksTxInner::Txn(tx, ..) => Ok(tx.put(key, val)?),
            RocksTxInner::Snap(_) => Err(Self::read_only_write_err()),
        }
    }

    fn put_externally_serialized(&mut self, key: &[u8], val: &[u8]) -> Result<()> {
        let _t = timer(Counter::StorePut, Counter::StorePutNs);
        match &mut self.inner {
            RocksTxInner::Txn(tx, ..) => {
                // Drop the begin-snapshot so this put validates against the
                // latest state instead of conflicting with a concurrent
                // committer of the same key (see StoreTx doc). Safe: this is
                // all ordinary user keys were locked (and validated) earlier.
                // The caller owns the transaction-time commit section across
                // subsequent TxTime base/index maintenance and storage commit;
                // later writes stay within that serialized domain.
                tx.clear_snapshot();
                Ok(tx.put(key, val)?)
            }
            RocksTxInner::Snap(_) => Err(Self::read_only_write_err()),
        }
    }

    fn read_skew_possible(&self) -> bool {
        match &self.inner {
            // Unpinned write-transaction reads see the latest commit (only
            // writes are validated against the snapshot), so any commit
            // since the begin may have been seen halfway. Pinned reads see
            // the snapshot; after a transaction-time `clear_snapshot` they
            // read the latest state inside the serialized commit section.
            RocksTxInner::Txn(_, db, begin_seq) => {
                !self.reads_pinned && db.latest_sequence_number() != *begin_seq
            }
            RocksTxInner::Snap(_) => false,
        }
    }

    fn pin_reads_to_snapshot(&mut self) -> bool {
        match &mut self.inner {
            RocksTxInner::Txn(tx, ..) => {
                tx.set_snapshot_reads(true);
                self.reads_pinned = true;
                true
            }
            // Already a snapshot reader.
            RocksTxInner::Snap(_) => false,
        }
    }

    fn supports_par_put(&self) -> bool {
        matches!(self.inner, RocksTxInner::Txn(..))
    }

    #[inline]
    fn par_put(&self, key: &[u8], val: &[u8]) -> Result<()> {
        let _t = timer(Counter::StorePut, Counter::StorePutNs);
        match &self.inner {
            RocksTxInner::Txn(tx, ..) => Ok(tx.put(key, val)?),
            RocksTxInner::Snap(_) => Err(Self::read_only_write_err()),
        }
    }

    #[inline]
    fn del(&mut self, key: &[u8]) -> Result<()> {
        let _t = timer(Counter::StoreDel, Counter::StoreDelNs);
        match &self.inner {
            RocksTxInner::Txn(tx, ..) => Ok(tx.del(key)?),
            RocksTxInner::Snap(_) => Err(Self::read_only_write_err()),
        }
    }

    #[inline]
    fn par_del(&self, key: &[u8]) -> Result<()> {
        let _t = timer(Counter::StoreDel, Counter::StoreDelNs);
        match &self.inner {
            RocksTxInner::Txn(tx, ..) => Ok(tx.del(key)?),
            RocksTxInner::Snap(_) => Err(Self::read_only_write_err()),
        }
    }

    fn del_range_from_persisted(&mut self, lower: &[u8], upper: &[u8]) -> Result<()> {
        let RocksTxInner::Txn(tx, ..) = &self.inner else {
            return Err(Self::read_only_write_err());
        };
        let mut inner = tx.iterator().upper_bound(upper).start();
        inner.seek(lower);
        while let Some(key) = inner.key()? {
            if key >= upper {
                break;
            }
            tx.del(key)?;
            inner.next();
        }
        Ok(())
    }

    #[inline]
    fn exists(&self, key: &[u8], for_update: bool) -> Result<bool> {
        let _t = timer(Counter::StoreGet, Counter::StoreGetNs);
        match &self.inner {
            RocksTxInner::Txn(tx, ..) => Ok(tx.exists(key, for_update)?),
            RocksTxInner::Snap(snap) => {
                if for_update {
                    return Err(Self::read_only_write_err());
                }
                Ok(snap.exists(key)?)
            }
        }
    }

    fn commit(&mut self) -> Result<()> {
        match &mut self.inner {
            RocksTxInner::Txn(tx, ..) => Ok(tx.commit()?),
            // Nothing to commit: the snapshot read view simply ends.
            RocksTxInner::Snap(_) => Ok(()),
        }
    }

    fn range_scan_tuple<'a>(
        &'a self,
        lower: &[u8],
        upper: &[u8],
    ) -> Box<dyn Iterator<Item = Result<Tuple>>>
    where
        's: 'a,
    {
        let seek = timer(Counter::StoreSeek, Counter::StoreSeekNs);
        let mut inner = self.iter_builder().upper_bound(upper).start();
        inner.seek(lower);
        drop(seek);
        Box::new(counted(RocksDbIterator {
            inner,
            started: false,
            upper_bound: upper.to_vec(),
        }))
    }

    fn range_skip_scan_tuple<'a>(
        &'a self,
        lower: &[u8],
        upper: &[u8],
        valid_at: ValidityTs,
    ) -> Box<dyn Iterator<Item = Result<Tuple>> + 'a> {
        let seek = timer(Counter::StoreSeek, Counter::StoreSeekNs);
        let inner = self.iter_builder().upper_bound(upper).start();
        drop(seek);
        Box::new(counted(RocksDbSkipIterator {
            inner,
            upper_bound: upper.to_vec(),
            next_bound: lower.to_owned(),
            valid_at,
        }))
    }

    fn range_scan_tuple_uncached<'a>(
        &'a self,
        lower: &[u8],
        upper: &[u8],
    ) -> Box<dyn Iterator<Item = Result<Tuple>>>
    where
        's: 'a,
    {
        let seek = timer(Counter::StoreSeek, Counter::StoreSeekNs);
        let mut inner = self
            .iter_builder()
            .fill_cache(false)
            .upper_bound(upper)
            .start();
        inner.seek(lower);
        drop(seek);
        Box::new(counted(RocksDbIterator {
            inner,
            started: false,
            upper_bound: upper.to_vec(),
        }))
    }

    fn range_skip_scan_tuple_uncached<'a>(
        &'a self,
        lower: &[u8],
        upper: &[u8],
        valid_at: ValidityTs,
    ) -> Box<dyn Iterator<Item = Result<Tuple>> + 'a> {
        let seek = timer(Counter::StoreSeek, Counter::StoreSeekNs);
        let inner = self
            .iter_builder()
            .fill_cache(false)
            .upper_bound(upper)
            .start();
        drop(seek);
        Box::new(counted(RocksDbSkipIterator {
            inner,
            upper_bound: upper.to_vec(),
            next_bound: lower.to_owned(),
            valid_at,
        }))
    }

    fn multi_skip_first(
        &self,
        rel_upper: &[u8],
        bounds: &[(Vec<u8>, Vec<u8>)],
        valid_at: ValidityTs,
    ) -> Result<Vec<Option<Tuple>>> {
        if bounds.is_empty() {
            return Ok(Vec::new());
        }
        let _t = timer(Counter::StoreMultiGet, Counter::StoreMultiGetNs);
        count(Counter::StoreMultiGetKeys, bounds.len() as u64);
        if bounds.len() == 1 {
            let first = self
                .range_skip_scan_tuple(&bounds[0].0, &bounds[0].1, valid_at)
                .next()
                .transpose()?;
            return Ok(vec![first]);
        }
        let mut order: Vec<usize> = (0..bounds.len()).collect();
        order.sort_unstable_by(|&a, &b| bounds[a].0.cmp(&bounds[b].0));
        let mut inner = self
            .iter_builder()
            .total_order_seek(true)
            .upper_bound(rel_upper)
            .start();
        let mut out: Vec<Option<Tuple>> = vec![None; bounds.len()];
        let mut next_buf = Vec::new();
        for idx in order {
            let (lower, upper) = &bounds[idx];
            let mut use_lower = true;
            loop {
                let target = if use_lower {
                    lower.as_slice()
                } else {
                    next_buf.as_slice()
                };
                inner.seek(target);
                match inner.pair()? {
                    None => break,
                    Some((k_slice, v_slice)) => {
                        if upper.as_slice() <= k_slice {
                            break;
                        }
                        let (ret, nxt_bound) = check_key_for_validity(k_slice, valid_at, None);
                        if let Some(mut tup) = ret {
                            try_extend_tuple_from_v(&mut tup, v_slice)?;
                            out[idx] = Some(tup);
                            break;
                        }
                        next_buf = nxt_bound;
                        use_lower = false;
                    }
                }
            }
        }
        Ok(out)
    }

    fn range_bitemporal_scan_tuple<'a>(
        &'a self,
        lower: &[u8],
        upper: &[u8],
        vt_at: Option<ValidityTs>,
        tt_at: ValidityTs,
    ) -> Box<dyn Iterator<Item = Result<Tuple>> + 'a> {
        // Step-6 seek override: ONE pinned iterator for the whole walk
        // (`HybridProbe` turns most probes into sequential `next()`s); the
        // generic default constructs a fresh iterator per probe.
        let inner = self.iter_builder().upper_bound(upper).start();
        let mut probe = crate::data::bitemporal::HybridProbe::new(RocksSeekCursor {
            inner,
            upper_bound: upper.to_vec(),
        });
        Box::new(crate::data::bitemporal::BitemporalIter::new(
            move |bound: &[u8], far: bool| probe.probe(bound, far),
            lower.to_vec(),
            vt_at,
            tt_at,
        ))
    }

    fn range_scan<'a>(
        &'a self,
        lower: &[u8],
        upper: &[u8],
    ) -> Box<dyn Iterator<Item = Result<(Vec<u8>, Vec<u8>)>>>
    where
        's: 'a,
    {
        let seek = timer(Counter::StoreSeek, Counter::StoreSeekNs);
        let mut inner = self.iter_builder().upper_bound(upper).start();
        inner.seek(lower);
        drop(seek);
        Box::new(counted(RocksDbIteratorRaw {
            inner,
            started: false,
            upper_bound: upper.to_vec(),
        }))
    }

    fn range_visit<'a>(
        &'a self,
        lower: &[u8],
        upper: &[u8],
        visit: &mut dyn FnMut(&[u8], &[u8]) -> Result<bool>,
    ) -> Result<()>
    where
        's: 'a,
    {
        // Lends the iterator's pinned key and value to `visit` instead of
        // copying each row into two fresh vectors (`RocksDbIteratorRaw`).
        let seek = timer(Counter::StoreSeek, Counter::StoreSeekNs);
        let mut inner = self.iter_builder().upper_bound(upper).start();
        inner.seek(lower);
        drop(seek);
        let mut started = false;
        loop {
            let row = {
                let _step = timer(Counter::StoreStep, Counter::StoreStepNs);
                if started {
                    inner.next();
                }
                started = true;
                inner.pair()?
            };
            match row {
                // upper bound is exclusive
                Some((k, v)) if k < upper => {
                    if !visit(k, v)? {
                        break;
                    }
                }
                _ => break,
            }
        }
        Ok(())
    }

    fn range_count<'a>(&'a self, lower: &[u8], upper: &[u8]) -> Result<usize>
    where
        's: 'a,
    {
        let mut inner = self.iter_builder().upper_bound(upper).start();
        inner.seek(lower);
        let mut count = 0;
        while let Some(k) = inner.key()? {
            if k >= upper {
                break;
            }
            count += 1;
            inner.next();
        }
        Ok(count)
    }

    fn total_scan<'a>(&'a self) -> Box<dyn Iterator<Item = Result<(Vec<u8>, Vec<u8>)>> + 'a>
    where
        's: 'a,
    {
        self.range_scan(&[], &[u8::MAX])
    }
}

pub(crate) struct RocksDbIterator {
    inner: DbIter,
    started: bool,
    upper_bound: Vec<u8>,
}

impl RocksDbIterator {
    #[inline]
    fn next_inner(&mut self) -> Result<Option<Tuple>> {
        if self.started {
            self.inner.next()
        } else {
            self.started = true;
        }
        Ok(match self.inner.pair()? {
            None => None,
            Some((k_slice, v_slice)) => {
                if self.upper_bound.as_slice() <= k_slice {
                    None
                } else {
                    // upper bound is exclusive
                    Some(try_decode_tuple_from_kv(k_slice, v_slice, None)?)
                }
            }
        })
    }
}

impl Iterator for RocksDbIterator {
    type Item = Result<Tuple>;
    #[inline]
    fn next(&mut self) -> Option<Self::Item> {
        swap_option_result(self.next_inner())
    }
}

/// Pinned-iterator cursor for the bitemporal walk (bitemporality step 6).
struct RocksSeekCursor {
    inner: DbIter,
    upper_bound: Vec<u8>,
}

impl RocksSeekCursor {
    fn current(&self) -> Result<Option<(Vec<u8>, Vec<u8>)>> {
        Ok(match self.inner.pair()? {
            None => None,
            Some((k, v)) => {
                if self.upper_bound.as_slice() <= k {
                    None
                } else {
                    Some((k.to_vec(), v.to_vec()))
                }
            }
        })
    }
}

impl crate::data::bitemporal::SeekCursor for RocksSeekCursor {
    fn seek(&mut self, bound: &[u8]) -> Result<Option<(Vec<u8>, Vec<u8>)>> {
        if bound >= self.upper_bound.as_slice() {
            return Ok(None);
        }
        self.inner.seek(bound);
        self.current()
    }

    fn step(&mut self) -> Result<Option<(Vec<u8>, Vec<u8>)>> {
        self.inner.next();
        self.current()
    }
}

pub(crate) struct RocksDbSkipIterator {
    inner: DbIter,
    upper_bound: Vec<u8>,
    next_bound: Vec<u8>,
    valid_at: ValidityTs,
}

impl RocksDbSkipIterator {
    #[inline]
    fn next_inner(&mut self) -> Result<Option<Tuple>> {
        loop {
            self.inner.seek(&self.next_bound);
            match self.inner.pair()? {
                None => return Ok(None),
                Some((k_slice, v_slice)) => {
                    if self.upper_bound.as_slice() <= k_slice {
                        return Ok(None);
                    }

                    let (ret, nxt_bound) = check_key_for_validity(k_slice, self.valid_at, None);
                    self.next_bound = nxt_bound;
                    if let Some(mut tup) = ret {
                        try_extend_tuple_from_v(&mut tup, v_slice)?;
                        return Ok(Some(tup));
                    }
                }
            }
        }
    }
}

impl Iterator for RocksDbSkipIterator {
    type Item = Result<Tuple>;
    #[inline]
    fn next(&mut self) -> Option<Self::Item> {
        swap_option_result(self.next_inner())
    }
}

pub(crate) struct RocksDbIteratorRaw {
    inner: DbIter,
    started: bool,
    upper_bound: Vec<u8>,
}

impl RocksDbIteratorRaw {
    #[inline]
    fn next_inner(&mut self) -> Result<Option<(Vec<u8>, Vec<u8>)>> {
        if self.started {
            self.inner.next()
        } else {
            self.started = true;
        }
        Ok(match self.inner.pair()? {
            None => None,
            Some((k_slice, v_slice)) => {
                if self.upper_bound.as_slice() <= k_slice {
                    // upper bound is exclusive
                    None
                } else {
                    Some((k_slice.to_vec(), v_slice.to_vec()))
                }
            }
        })
    }
}

impl Iterator for RocksDbIteratorRaw {
    type Item = Result<(Vec<u8>, Vec<u8>)>;
    #[inline]
    fn next(&mut self) -> Option<Self::Item> {
        swap_option_result(self.next_inner())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::data::value::{DataValue, Validity};
    use crate::runtime::db::ScriptMutability;
    use std::collections::BTreeMap;
    use tempfile::TempDir;

    fn setup_test_db() -> Result<(TempDir, Db<RocksDbStorage>)> {
        let temp_dir = TempDir::new().into_diagnostic()?;
        let db = new_cozo_rocksdb(temp_dir.path())?;

        // Create test tables with proper ScriptMutability parameter
        db.run_script(
            r#"
            {:create plain {k: Int => v}}
            {:create tt_test {k: Int, vld: Validity => v}}
            "#,
            Default::default(),
            ScriptMutability::Mutable,
        )?;

        Ok((temp_dir, db))
    }

    /// Leftover `idx_build_*.sst` staging files beside the data directory.
    fn staging_files(dir: &Path) -> Vec<String> {
        fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .filter(|n| n.starts_with("idx_build_"))
            .collect()
    }

    fn mg_key(i: u32) -> Vec<u8> {
        let mut k = b"\xfemg-test-key-".to_vec();
        k.extend_from_slice(&i.to_be_bytes());
        k
    }

    /// Write-path plan D2: a non-locking `multi_get` inside a write
    /// transaction is one batched RocksDB read, and must return exactly what
    /// a loop of `get(key, false)` returns: the transaction's own puts and
    /// deletes, committed data, and a key another transaction committed after
    /// this one began (write transactions do not pin their begin snapshot
    /// for reads).
    #[test]
    fn write_tx_multi_get_matches_serial_gets() -> Result<()> {
        let (_dir, db) = setup_test_db()?;
        let mut seed = db.db.transact(true)?;
        for i in 0..200u32 {
            seed.put(&mg_key(i), format!("committed-{i}").as_bytes())?;
        }
        seed.commit()?;

        let mut tx = db.db.transact(true)?;
        for i in (0..200u32).step_by(3) {
            tx.put(&mg_key(i), format!("own-{i}").as_bytes())?;
        }
        for i in (1..200u32).step_by(7) {
            tx.del(&mg_key(i))?;
        }
        for i in 300..320u32 {
            tx.put(&mg_key(i), b"own-new")?;
        }
        let mut late = db.db.transact(true)?;
        late.put(&mg_key(500), b"committed-later")?;
        late.put(&mg_key(2), b"overwritten-later")?;
        late.commit()?;

        let mut x = 0x2545_f491_4f6c_dd1du64;
        let mut keys: Vec<Vec<u8>> = (0..600)
            .map(|_| {
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                mg_key((x % 520) as u32)
            })
            .collect();
        keys.push(mg_key(500));
        keys.push(mg_key(2));
        keys.push(mg_key(3));
        let batched = tx.multi_get(&keys, false)?;
        let serial: Vec<Option<Vec<u8>>> = keys
            .iter()
            .map(|k| tx.get(k, false))
            .collect::<Result<_>>()?;
        assert_eq!(batched, serial);
        let n = keys.len();
        assert_eq!(batched[n - 3].as_deref(), Some(&b"committed-later"[..]));
        assert_eq!(batched[n - 2].as_deref(), Some(&b"overwritten-later"[..]));
        assert_eq!(batched[n - 1].as_deref(), Some(&b"own-3"[..]));
        assert!(batched.iter().any(Option::is_none));
        assert!(tx.multi_get(&[], false)?.is_empty());
        Ok(())
    }

    /// Write-path plan D2: only the non-locking read is batched. A
    /// `for_update` multi_get still locks every key, so a second writer of a
    /// locked key times out, while a key read without `for_update` stays
    /// writable.
    #[test]
    fn write_tx_multi_get_for_update_still_locks() -> Result<()> {
        let (_dir, db) = setup_test_db()?;
        let mut seed = db.db.transact(true)?;
        seed.put(&mg_key(1), b"a")?;
        seed.put(&mg_key(2), b"b")?;
        seed.commit()?;

        let reader = db.db.transact(true)?;
        assert_eq!(
            reader.multi_get(&[mg_key(1)], true)?,
            vec![Some(b"a".to_vec())]
        );
        assert_eq!(
            reader.multi_get(&[mg_key(2)], false)?,
            vec![Some(b"b".to_vec())]
        );
        let mut writer = db.db.transact(true)?;
        writer.put(&mg_key(2), b"b2")?;
        assert!(
            writer.put(&mg_key(1), b"a2").is_err(),
            "a key read with for_update must stay locked"
        );
        drop(reader);
        Ok(())
    }

    /// `read_skew_possible` turns on exactly when another transaction commits
    /// while a write transaction is open, and never for snapshot readers.
    #[test]
    fn read_skew_possible_tracks_concurrent_commits() -> Result<()> {
        let (_dir, db) = setup_test_db()?;
        let open = db.db.transact(true)?;
        let reader = db.db.transact(false)?;
        assert!(!open.read_skew_possible());
        let mut other = db.db.transact(true)?;
        other.put(&mg_key(1), b"a")?;
        assert!(!open.read_skew_possible(), "uncommitted writes are invisible");
        other.commit()?;
        assert!(open.read_skew_possible());
        assert!(!reader.read_skew_possible());
        assert!(!db.db.transact(true)?.read_skew_possible());
        Ok(())
    }

    /// A write transaction with pinned reads sees its snapshot plus its own
    /// writes, through point reads, `multi_get` and iterators alike, and the
    /// latest state once `put_externally_serialized` clears the snapshot.
    /// An unpinned one sees another transaction's later commit.
    #[test]
    fn pinned_write_transaction_reads_its_snapshot() -> Result<()> {
        let (_dir, db) = setup_test_db()?;
        let mut seed = db.db.transact(true)?;
        seed.put(&mg_key(1), b"old")?;
        seed.put(&mg_key(2), b"old")?;
        seed.commit()?;

        let mut pinned = db.db.transact(true)?;
        assert!(pinned.pin_reads_to_snapshot());
        let unpinned = db.db.transact(true)?;
        pinned.put(&mg_key(3), b"mine")?;

        let mut other = db.db.transact(true)?;
        other.put(&mg_key(1), b"new")?;
        other.del(&mg_key(2))?;
        other.commit()?;

        assert_eq!(pinned.get(&mg_key(1), false)?, Some(b"old".to_vec()));
        assert_eq!(
            pinned.multi_get(&[mg_key(1), mg_key(2), mg_key(3)], false)?,
            vec![Some(b"old".to_vec()), Some(b"old".to_vec()), Some(b"mine".to_vec())]
        );
        let scanned: Vec<_> = pinned
            .range_scan(&mg_key(0), &mg_key(10))
            .map(|kv| kv.map(|(_, v)| v))
            .collect::<Result<_>>()?;
        assert_eq!(scanned, vec![b"old".to_vec(), b"old".to_vec(), b"mine".to_vec()]);
        assert!(!pinned.read_skew_possible(), "pinned reads cannot mix states");
        assert_eq!(unpinned.get(&mg_key(1), false)?, Some(b"new".to_vec()));
        assert!(unpinned.read_skew_possible());

        // The transaction-time commit section clears the snapshot; reads
        // follow it to the latest state.
        pinned.put_externally_serialized(&mg_key(4), b"hwm")?;
        assert_eq!(pinned.get(&mg_key(1), false)?, Some(b"new".to_vec()));
        assert_eq!(pinned.get(&mg_key(2), false)?, None);
        assert_eq!(pinned.get(&mg_key(3), false)?, Some(b"mine".to_vec()));
        pinned.commit()?;
        Ok(())
    }

    /// `ingest_sorted` must not leave its staging SST behind on any exit path.
    /// The empty and error cases each leaked one zero-byte file before the fix;
    /// a production restore drill (2026-11-24) found 60 next to tenant databases.
    #[test]
    fn ingest_sorted_never_leaves_staging_file() -> Result<()> {
        let (temp_dir, db) = setup_test_db()?;
        let none: Vec<Result<(Vec<u8>, Vec<u8>)>> = vec![];
        db.db.ingest_sorted(Box::new(none.into_iter()))?;
        assert_eq!(
            staging_files(temp_dir.path()),
            Vec::<String>::new(),
            "empty ingest"
        );

        let failing: Vec<Result<(Vec<u8>, Vec<u8>)>> = vec![
            Ok((b"\xffstaging-test-a".to_vec(), b"1".to_vec())),
            Err(miette!("entry source failed")),
        ];
        assert!(db.db.ingest_sorted(Box::new(failing.into_iter())).is_err());
        assert_eq!(
            staging_files(temp_dir.path()),
            Vec::<String>::new(),
            "failed ingest"
        );

        let out_of_order: Vec<Result<(Vec<u8>, Vec<u8>)>> = vec![
            Ok((b"\xffstaging-test-c".to_vec(), b"1".to_vec())),
            Ok((b"\xffstaging-test-b".to_vec(), b"2".to_vec())),
        ];
        assert!(db
            .db
            .ingest_sorted(Box::new(out_of_order.into_iter()))
            .is_err());
        assert_eq!(
            staging_files(temp_dir.path()),
            Vec::<String>::new(),
            "writer error"
        );

        let ok: Vec<Result<(Vec<u8>, Vec<u8>)>> =
            vec![Ok((b"\xffstaging-test-d".to_vec(), b"1".to_vec()))];
        db.db.ingest_sorted(Box::new(ok.into_iter()))?;
        assert_eq!(
            staging_files(temp_dir.path()),
            Vec::<String>::new(),
            "successful ingest"
        );
        Ok(())
    }

    #[test]
    fn durable_writes_knob() -> Result<()> {
        let (_temp_dir, db) = setup_test_db()?;
        // RocksDB honors the knob; writes succeed in both modes and the data
        // reads back. (The fsync itself is not observable from a test — this
        // pins the plumbing: the flag reaches the write path without breaking
        // commits, in both directions.)
        assert!(db.set_durable_writes(true));
        db.run_script(
            "?[k, v] <- [[1, 1]] :put plain {k => v}",
            Default::default(),
            ScriptMutability::Mutable,
        )?;
        assert!(db.set_durable_writes(false));
        db.run_script(
            "?[k, v] <- [[2, 2]] :put plain {k => v}",
            Default::default(),
            ScriptMutability::Mutable,
        )?;
        let res = db.run_script(
            "?[k] := *plain[k, _]",
            Default::default(),
            ScriptMutability::Immutable,
        )?;
        assert_eq!(res.rows.len(), 2);
        Ok(())
    }

    #[test]
    fn test_basic_operations() -> Result<()> {
        let (_temp_dir, db) = setup_test_db()?;

        // Test data insertion
        let mut to_import = BTreeMap::new();
        to_import.insert(
            "plain".to_string(),
            crate::NamedRows {
                headers: vec!["k".to_string(), "v".to_string()],
                rows: (0..100)
                    .map(|i| vec![DataValue::from(i), DataValue::from(i * 2)])
                    .collect(),
                next: None,
            },
        );
        db.import_relations(to_import)?;

        // Test simple query with ScriptMutability parameter
        let result = db.run_script(
            "?[v] := *plain{k: 5, v}",
            Default::default(),
            ScriptMutability::Immutable,
        )?;

        assert_eq!(result.rows.len(), 1);
        assert_eq!(result.rows[0][0], DataValue::from(10));

        Ok(())
    }
    #[test]
    fn test_time_travel() -> Result<()> {
        let (_temp_dir, db) = setup_test_db()?;

        // Insert time travel data
        let mut to_import = BTreeMap::new();
        to_import.insert(
            "tt_test".to_string(),
            crate::NamedRows {
                headers: vec!["k".to_string(), "vld".to_string(), "v".to_string()],
                rows: vec![
                    vec![
                        DataValue::from(1),
                        DataValue::Validity(Validity::from((0, true))),
                        DataValue::from(100),
                    ],
                    vec![
                        DataValue::from(1),
                        DataValue::Validity(Validity::from((1, true))),
                        DataValue::from(200),
                    ],
                ],
                next: None,
            },
        );
        db.import_relations(to_import)?;

        // Query at different timestamps
        let result = db.run_script(
            "?[v] := *tt_test{k: 1, v @ 0}",
            Default::default(),
            ScriptMutability::Immutable,
        )?;
        assert_eq!(result.rows[0][0], DataValue::from(100));

        let result = db.run_script(
            "?[v] := *tt_test{k: 1, v @ 1}",
            Default::default(),
            ScriptMutability::Immutable,
        )?;
        assert_eq!(result.rows[0][0], DataValue::from(200));

        Ok(())
    }

    #[test]
    fn test_range_operations() -> Result<()> {
        let (_temp_dir, db) = setup_test_db()?;

        // Insert test data
        let mut to_import = BTreeMap::new();
        to_import.insert(
            "plain".to_string(),
            crate::NamedRows {
                headers: vec!["k".to_string(), "v".to_string()],
                rows: (0..10)
                    .map(|i| vec![DataValue::from(i), DataValue::from(i)])
                    .collect(),
                next: None,
            },
        );
        db.import_relations(to_import)?;

        // Test range query
        let result = db.run_script(
            "?[k, v] := *plain{k, v}, k >= 3, k < 7",
            Default::default(),
            ScriptMutability::Immutable,
        )?;

        assert_eq!(result.rows.len(), 4);
        assert_eq!(result.rows[0][0], DataValue::from(3));
        assert_eq!(result.rows[3][0], DataValue::from(6));

        Ok(())
    }

    #[test]
    fn multi_skip_first_and_uncached_scan_match_reference() -> Result<()> {
        let temp_dir = TempDir::new().into_diagnostic()?;
        let db = new_cozo_rocksdb(temp_dir.path())?;
        db.run_script(
            ":create items {k: String, tt: TxTime => v: Int}",
            Default::default(),
            ScriptMutability::Mutable,
        )?;
        // Assert k1..k4, update k2, retract k3, leave k9 missing.
        db.run_script(
            "?[k, v] <- [['k1', 10], ['k2', 20], ['k3', 30], ['k4', 40]] :put items {k => v}",
            Default::default(),
            ScriptMutability::Mutable,
        )?;
        db.run_script(
            "?[k, v] <- [['k2', 200]] :put items {k => v}",
            Default::default(),
            ScriptMutability::Mutable,
        )?;
        db.run_script(
            "?[k] <- [['k3']] :rm items {k}",
            Default::default(),
            ScriptMutability::Mutable,
        )?;

        {
            let tx = db.transact()?;
            let handle = tx.get_relation("items", false)?;
            // Unsorted keys with duplicate + retracted + missing + updated.
            let probes: Vec<Vec<DataValue>> = vec![
                vec![DataValue::from("k4")],
                vec![DataValue::from("k9")],
                vec![DataValue::from("k2")],
                vec![DataValue::from("k3")],
                vec![DataValue::from("k1")],
                vec![DataValue::from("k2")],
            ];
            let slices: Vec<&[DataValue]> = probes.iter().map(|p| p.as_slice()).collect();
            let batched = handle.get_current_batch(&tx, &slices)?;
            for (probe, got) in probes.iter().zip(batched.iter()) {
                let single = handle.get_current(&tx, probe)?;
                assert_eq!(got, &single, "mismatch for probe {probe:?}");
            }
            assert_eq!(batched[0].as_ref().unwrap()[2], DataValue::from(40));
            assert!(batched[1].is_none());
            assert_eq!(batched[2].as_ref().unwrap()[2], DataValue::from(200));
            assert!(batched[3].is_none());
            assert_eq!(batched[4].as_ref().unwrap()[2], DataValue::from(10));
            assert_eq!(batched[5].as_ref().unwrap()[2], DataValue::from(200));

            let cached: Vec<_> = handle.scan_current(&tx).collect::<Result<_>>()?;
            let uncached: Vec<_> = handle.scan_current_uncached(&tx).collect::<Result<_>>()?;
            assert_eq!(cached, uncached);
            assert_eq!(cached.len(), 3);
        }

        // Verify reopen + compaction preserves all rows under adaptive LRU shard sizing.
        db.db.range_compact(&[], &[0xff])?;
        drop(db);
        let db2 = new_cozo_rocksdb(temp_dir.path())?;
        let res = db2.run_script(
            "?[k, v] := *items{k, v} :order k",
            Default::default(),
            ScriptMutability::Immutable,
        )?;
        assert_eq!(
            res.rows,
            vec![
                vec![DataValue::from("k1"), DataValue::from(10)],
                vec![DataValue::from("k2"), DataValue::from(200)],
                vec![DataValue::from("k4"), DataValue::from(40)],
            ]
        );
        Ok(())
    }
}
