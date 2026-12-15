/*
 * Copyright 2022, The Cozo Project Authors.
 *
 * This Source Code Form is subject to the terms of the Mozilla Public License, v. 2.0.
 * If a copy of the MPL was not distributed with this file,
 * You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! This crate provides the core functionalities of [CozoDB](https://cozodb.org).
//! It may be used to embed CozoDB in your application.
//!
//! This doc describes the Rust API. To learn how to use CozoDB to query (CozoScript), see:
//!
//! * [The CozoDB documentation](https://docs.cozodb.org)
//!
//! Rust API usage:
//! ```
//! use cozo::*;
//!
//! let db = DbInstance::new("mem", "", Default::default()).unwrap();
//! let script = "?[a] := a in [1, 2, 3]";
//! let result = db.run_script(script, Default::default(), ScriptMutability::Immutable).unwrap();
//! println!("{:?}", result);
//! ```
//! We created an in-memory database above. There are other persistent options:
//! see [DbInstance::new]. It is perfectly fine to run multiple storage engines in the same process.
//!
#![doc = document_features::document_features!()]
#![warn(rust_2018_idioms, future_incompatible)]
// mnestic fork: the CI clippy gate runs `-D warnings`. The allows below are
// inherited from upstream CozoDB across the whole tree (or intrinsic to its
// design) and are tracked as a cleanup backlog rather than gated on, so the gate
// stays meaningful for *new* issues. Revisit behind a dedicated docs/cleanup pass.
#![allow(missing_docs)] // upstream public items are largely undocumented
#![allow(dead_code)] // upstream scaffolding kept for parity
#![allow(unused_assignments)] // inherited
#![allow(private_interfaces)] // internal IR structs are `pub` but expose pub(crate) types
#![allow(clippy::type_complexity)]
#![allow(clippy::too_many_arguments)]
#![allow(clippy::mutable_key_type)] // DataValue (interior-mutable) used as map keys throughout
#![allow(clippy::unnecessary_unwrap)] // inherited query-compile patterns
#![allow(clippy::missing_transmute_annotations)] // documented intentional lifetime casts (e.g. sqlite stmt)
#![allow(clippy::manual_is_multiple_of)] // `is_multiple_of` needs Rust 1.87; our MSRV is 1.85
// miette 5's `bail!` expands with a trailing `;`, which newer rustc reports under
// this future-incompat lint at every `=> bail!(..)` arm (~290 sites). The real fix
// is miette 7; `unknown_lints` keeps toolchains that predate the lint warning-free.
#![allow(unknown_lints, semicolon_in_expressions_from_non_local_macros)]

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;
#[allow(unused_imports)]
use std::time::Instant;

use crossbeam::channel::{bounded, Receiver, Sender};
use lazy_static::lazy_static;
pub use miette::Error;
use miette::Report;
#[allow(unused_imports)]
use miette::{
    bail, miette, GraphicalReportHandler, GraphicalTheme, IntoDiagnostic, JSONReportHandler,
    Result, ThemeCharacters, ThemeStyles,
};
use parse::CozoScript;
use serde_json::json;

#[cfg(feature = "cypher")]
pub use cypher::{CypherGraphSchema, EdgeMap, NodeMap};
pub use data::aggr::{
    CustomAggrRegistries, MeetAggrObj, NormalAggrObj, RegisteredAggr, RegisteredBoundedMeet,
};
pub use data::relation::{ColType, NullableColType, VecElementType};
pub use data::value::{DataValue, Num, RegexWrapper, UuidWrapper, Validity, ValidityTs};
pub use fixed_rule::{FixedRule, FixedRuleInputRelation, FixedRulePayload};
/// The adjacency types a graph projection hands out (mnestic fork).
///
/// These come from the [`graph`](https://docs.rs/graph) crate, so it is a
/// **public dependency** of mnestic: these are its types, not ours, and a
/// consumer that also depends on `graph` directly must resolve to the same
/// semver-compatible version or the types will not unify.
///
/// The `graph = "0.3"` requirement therefore constrains mnestic's own API.
/// Moving it to `0.4` is a **semver-major event for mnestic** and must be
/// released as one; within `0.3.x`, cargo may pick a newer patch, which semver
/// obliges to stay API-compatible (verified: the `0.3.1` and `0.3.2` preludes
/// are identical). Pinning `=0.3.1` is deliberately *not* done — it would make
/// mnestic unresolvable alongside any crate wanting a later `0.3.x`.
#[cfg(feature = "graph-algo")]
pub use graph::prelude::{DirectedCsrGraph, DirectedNeighbors, DirectedNeighborsWithValues, Graph};
#[cfg(feature = "columnar-io")]
pub use runtime::columnar::{ColumnarFileFormat, ColumnarImportOptions, ColumnarImportReport};
pub use runtime::conflict::{is_tx_conflict, TxConflict, TX_CONFLICT_CODE};
pub use runtime::db::Db;
pub use runtime::db::{
    HistoryImportReport, NamedRows, TxTimeColumnSchema, TxTimeExportBundle, TxTimeRelationSchema,
};
pub use runtime::diagnostics::QueryWarning;
#[cfg(feature = "graph-algo")]
pub use runtime::graph_projection::{
    GraphSource, GraphVariant, ProjectionVariant, VariantKey, VariantSpec,
};
pub use runtime::hybrid::{build_hybrid_query, GraphLeg, HybridList, HybridSearch, MmrParams};
pub use runtime::relation::{decode_tuple_from_kv, try_decode_tuple_from_kv};
pub use runtime::temp_store::RegularTempStore;
pub use storage::mem::{new_cozo_mem, MemStorage};
#[cfg(feature = "storage-new-rocksdb")]
pub use storage::newrocks::{new_cozo_newrocksdb, NewRocksDbStorage};
#[cfg(feature = "storage-rocksdb")]
pub use storage::rocks::{
    new_cozo_rocksdb, new_cozo_rocksdb_with_memory, new_cozo_rocksdb_without_fts_stats,
    process_default_rocks_memory, RocksDbStorage,
    RocksMemoryConfig, RocksMemoryConfigError, RocksMemoryResources, RocksMemoryStats,
    SharedMemoryConfigConflict,
};
#[cfg(feature = "storage-sled")]
pub use storage::sled::{new_cozo_sled, SledStorage};
#[cfg(feature = "storage-sqlite")]
pub use storage::sqlite::{
    new_cozo_sqlite, new_cozo_sqlite_with_options, SqliteOptions, SqliteStorage,
};
#[cfg(feature = "storage-tikv")]
pub use storage::tikv::{new_cozo_tikv, TiKvStorage};
pub use storage::{Storage, StoreTx};

pub use crate::data::expr::Expr;
use crate::data::json::JsonValue;
pub use crate::data::symb::Symbol;
pub use crate::data::value::{JsonData, Vector};
pub use crate::fixed_rule::SimpleFixedRule;
pub use crate::parse::SourceSpan;
pub use crate::runtime::callback::CallbackOp;
pub use crate::runtime::db::evaluate_expressions;
pub use crate::runtime::db::get_variables;
pub use crate::runtime::db::Payload;
pub use crate::runtime::db::Poison;
pub use crate::runtime::db::ScriptMutability;
pub use crate::runtime::db::ScriptRunOptions;
pub use crate::runtime::db::TransactionPayload;
#[cfg(not(target_arch = "wasm32"))]
pub use crate::runtime::governed_transaction::{
    GovernedTransaction, GovernedTransactionCancellation, GovernedTransactionOptions,
    GovernedTransactionWorker,
};

#[cfg(feature = "cypher")]
pub mod cypher;
pub mod data;
pub(crate) mod fixed_rule;
pub(crate) mod fts;
/// Test-support metric, not a public API: process-wide FTS posting-scan
/// counter, for scan-count regression tests (the NEAR double-scan class is
/// invisible in results). Hidden from docs; no stability guarantee.
#[doc(hidden)]
pub use fts::persist::{FtsStatsCheck, FtsStatsOpen};
pub use fts::{
    FTS_BASE_ROW_FETCHES, FTS_DOC_STATS_SCANS, FTS_FORCE_EXHAUSTIVE, FTS_LITERAL_SCANS,
    FTS_PREDICATES, FTS_TOPK_SEARCHES, FTS_WIDENINGS,
};

/// Full-text hits skipped since the process started because the row they
/// pointed to no longer exists (dangling postings). A healthy index never
/// moves this; a host can export it as a health metric. Each search that skips
/// a hit also records an `fts.dangling_posting` warning (`::warnings`), whose
/// hint names the `::reindex` that removes the postings.
pub fn fts_dangling_postings_skipped() -> u64 {
    fts::FTS_DANGLING_POSTINGS_SKIPPED.load(std::sync::atomic::Ordering::Relaxed)
}
/// Full-text hits with present base rows but absent requested lookup rows.
pub fn fts_missing_lookup_rows() -> u64 {
    fts::FTS_MISSING_LOOKUP_ROWS.load(std::sync::atomic::Ordering::Relaxed)
}
pub mod parse;
pub(crate) mod query;
pub(crate) mod runtime;
#[cfg(feature = "test-hooks")]
pub mod measurement;
pub(crate) mod counters;
pub(crate) mod storage;
#[cfg(feature = "storage-rocksdb")]
mod maintenance_count;
#[cfg(feature = "storage-rocksdb")]
pub use maintenance_count::QuiescentRowCount;
pub(crate) mod utils;

/// A dispatcher for concrete storage implementations, wrapping [Db]. This is done so that
/// client code does not have to deal with generic code constantly. You may prefer to use
/// [Db] directly, especially if you provide a custom storage engine.
///
/// Many methods are dispatching methods for the corresponding methods on [Db].
///
/// Other methods are wrappers simplifying signatures to deal with only strings.
/// These methods made code for interop with other languages much easier,
/// but are not desirable if you are using Rust.
#[derive(Clone)]
pub enum DbInstance {
    /// In memory storage (not persistent)
    Mem(Db<MemStorage>),
    #[cfg(feature = "storage-sqlite")]
    /// Sqlite storage
    Sqlite(Db<SqliteStorage>),
    #[cfg(feature = "storage-rocksdb")]
    /// RocksDB storage
    RocksDb(Db<RocksDbStorage>),
    #[cfg(feature = "storage-new-rocksdb")]
    /// New RocksDB storage
    NewRocksDb(Db<NewRocksDbStorage>),
    #[cfg(feature = "storage-sled")]
    /// Sled storage (experimental)
    Sled(Db<SledStorage>),
    #[cfg(feature = "storage-tikv")]
    /// TiKV storage (experimental)
    TiKv(Db<TiKvStorage>),
}

impl Default for DbInstance {
    fn default() -> Self {
        Self::new("mem", "", Default::default()).unwrap()
    }
}

impl DbInstance {
    /// Create a DbInstance, which is a dispatcher for various concrete implementations.
    /// The valid engines are:
    ///
    /// * `mem`
    /// * `sqlite`
    /// * `rocksdb`
    /// * `newrocksdb`
    /// * `sled`
    /// * `tikv`
    ///
    /// assuming all features are enabled during compilation. Otherwise only
    /// some of the engines are available. The `mem` engine is always available.
    ///
    /// `path` is ignored for `mem` and `tikv` engines.
    /// `options` is ignored for every engine except `sqlite`, `tikv` and `rocksdb`.
    ///
    /// For `sqlite`, `options` may set connection behaviour; see
    /// [`SqliteOptions`]. `{}` selects write-ahead logging with full sync.
    ///
    /// For `rocksdb`, `options` may carry a `shared_memory` key —
    /// `{"shared_memory": {"total_bytes": 268435456, "memtable_fraction": 0.25}}`
    /// (`memtable_fraction` optional, default 0.25) — which joins the instance
    /// to the PROCESS-DEFAULT shared memory envelope: one block cache plus one
    /// write-buffer manager shared by every instance opened with the same
    /// config (docs/specs/cross-instance-memory.md §4). The first use fixes
    /// the canonical config; an identical later config joins, a differing one
    /// is a typed conflict error naming both. Rust hosts wanting several
    /// distinct envelopes should use `new_cozo_rocksdb_with_memory` with
    /// explicit handles instead. Non-RocksDB engines ignore the key.
    #[allow(unused_variables)]
    pub fn new(engine: &str, path: impl AsRef<Path>, options: &str) -> Result<Self> {
        let options = if options.is_empty() { "{}" } else { options };
        Ok(match engine {
            "mem" => Self::Mem(new_cozo_mem()?),
            #[cfg(feature = "storage-sqlite")]
            "sqlite" => {
                let opts: SqliteOptions = serde_json::from_str(options).into_diagnostic()?;
                Self::Sqlite(new_cozo_sqlite_with_options(path, opts)?)
            }
            #[cfg(feature = "storage-rocksdb")]
            "rocksdb" => {
                fn default_memtable_fraction() -> f64 {
                    RocksMemoryConfig::DEFAULT_MEMTABLE_FRACTION
                }
                #[derive(serde_derive::Deserialize)]
                struct SharedMemoryOpts {
                    total_bytes: usize,
                    #[serde(default = "default_memtable_fraction")]
                    memtable_fraction: f64,
                }
                fn on() -> bool {
                    true
                }
                #[derive(serde_derive::Deserialize)]
                struct RocksDbOpts {
                    #[serde(default)]
                    shared_memory: Option<SharedMemoryOpts>,
                    /// Persisted BM25 corpus totals (mnestic fork); on unless
                    /// `false`. See `Db::enable_persisted_fts_stats`.
                    #[serde(default = "on")]
                    persisted_fts_stats: bool,
                }
                let opts: RocksDbOpts = serde_json::from_str(options).into_diagnostic()?;
                let db = match opts.shared_memory {
                    None => storage::rocks::new_cozo_rocksdb_without_fts_stats(path)?,
                    Some(shared) => {
                        let config = RocksMemoryConfig {
                            total_bytes: shared.total_bytes,
                            memtable_fraction: shared.memtable_fraction,
                        };
                        let handle = process_default_rocks_memory(config)?;
                        storage::rocks::open_with_memory(path, &handle)?
                    }
                };
                if opts.persisted_fts_stats {
                    db.enable_persisted_fts_stats()?;
                }
                Self::RocksDb(db)
            }
            #[cfg(feature = "storage-new-rocksdb")]
            "newrocksdb" => Self::NewRocksDb(new_cozo_newrocksdb(path)?),
            #[cfg(feature = "storage-sled")]
            "sled" => Self::Sled(new_cozo_sled(path)?),
            #[cfg(feature = "storage-tikv")]
            "tikv" => {
                #[derive(serde_derive::Deserialize)]
                struct TiKvOpts {
                    end_points: Vec<String>,
                    optimistic: bool,
                }
                let opts: TiKvOpts = serde_json::from_str(options).into_diagnostic()?;
                Self::TiKv(new_cozo_tikv(opts.end_points.clone(), opts.optimistic)?)
            }
            k => bail!(
                "database engine '{}' not supported (maybe not compiled in)",
                k
            ),
        })
    }
    /// Same as [Self::new], but inputs and error messages are all in strings
    pub fn new_with_str(
        engine: &str,
        path: &str,
        options: &str,
    ) -> std::result::Result<Self, String> {
        Self::new(engine, path, options).map_err(|err| err.to_string())
    }

    /// Per-instance RocksDB memory property reads (mnestic fork,
    /// docs/specs/cross-instance-memory.md §5). Returns a struct whose fields
    /// are all `None` for every non-RocksDB engine — never an error.
    #[cfg(feature = "storage-rocksdb")]
    pub fn rocksdb_memory_stats(&self) -> RocksMemoryStats {
        match self {
            DbInstance::RocksDb(db) => db.rocksdb_memory_stats(),
            _ => RocksMemoryStats::default(),
        }
    }

    /// Dispatcher method. See [crate::Db::enable_persisted_fts_stats]; other
    /// backends return [`FtsStatsOpen::Unsupported`].
    pub fn enable_persisted_fts_stats(&self) -> Result<FtsStatsOpen> {
        match self {
            #[cfg(feature = "storage-rocksdb")]
            DbInstance::RocksDb(db) => db.enable_persisted_fts_stats(),
            #[allow(unreachable_patterns)]
            _ => Ok(FtsStatsOpen::Unsupported),
        }
    }

    /// Dispatcher method. See [crate::Db::seed_fts_stats].
    pub fn seed_fts_stats(&self) -> Result<usize> {
        match self {
            #[cfg(feature = "storage-rocksdb")]
            DbInstance::RocksDb(db) => db.seed_fts_stats(),
            #[allow(unreachable_patterns)]
            _ => Ok(0),
        }
    }

    /// Dispatcher method. See [crate::Db::fold_fts_stats].
    pub fn fold_fts_stats(&self, min_deltas: usize) -> Result<usize> {
        match self {
            #[cfg(feature = "storage-rocksdb")]
            DbInstance::RocksDb(db) => db.fold_fts_stats(min_deltas),
            #[allow(unreachable_patterns)]
            _ => {
                let _ = min_deltas;
                Ok(0)
            }
        }
    }

    /// Dispatcher method. See [crate::Db::repair_fts_stats].
    pub fn repair_fts_stats(&self) -> Result<Vec<String>> {
        match self {
            #[cfg(feature = "storage-rocksdb")]
            DbInstance::RocksDb(db) => db.repair_fts_stats(),
            #[allow(unreachable_patterns)]
            _ => Ok(Vec::new()),
        }
    }

    /// Dispatcher method. See [crate::Db::verify_fts_stats].
    pub fn verify_fts_stats(&self) -> Result<Vec<FtsStatsCheck>> {
        match self {
            DbInstance::Mem(db) => db.verify_fts_stats(),
            #[cfg(feature = "storage-sqlite")]
            DbInstance::Sqlite(db) => db.verify_fts_stats(),
            #[cfg(feature = "storage-rocksdb")]
            DbInstance::RocksDb(db) => db.verify_fts_stats(),
            #[allow(unreachable_patterns)]
            _ => Ok(Vec::new()),
        }
    }

    /// Dispatcher method.  See [crate::Db::set_durable_writes].
    pub fn set_durable_writes(&self, durable: bool) -> bool {
        match self {
            DbInstance::Mem(db) => db.set_durable_writes(durable),
            #[cfg(feature = "storage-sqlite")]
            DbInstance::Sqlite(db) => db.set_durable_writes(durable),
            #[cfg(feature = "storage-rocksdb")]
            DbInstance::RocksDb(db) => db.set_durable_writes(durable),
            #[cfg(feature = "storage-new-rocksdb")]
            DbInstance::NewRocksDb(db) => db.set_durable_writes(durable),
            #[cfg(feature = "storage-sled")]
            DbInstance::Sled(db) => db.set_durable_writes(durable),
            #[cfg(feature = "storage-tikv")]
            DbInstance::TiKv(db) => db.set_durable_writes(durable),
        }
    }

    /// Dispatcher method. See [crate::Db::set_hnsw_deferred_upkeep].
    pub fn set_hnsw_deferred_upkeep(&self, on: bool) {
        match self {
            DbInstance::Mem(db) => db.set_hnsw_deferred_upkeep(on),
            #[cfg(feature = "storage-sqlite")]
            DbInstance::Sqlite(db) => db.set_hnsw_deferred_upkeep(on),
            #[cfg(feature = "storage-rocksdb")]
            DbInstance::RocksDb(db) => db.set_hnsw_deferred_upkeep(on),
            #[cfg(feature = "storage-new-rocksdb")]
            DbInstance::NewRocksDb(db) => db.set_hnsw_deferred_upkeep(on),
            #[cfg(feature = "storage-sled")]
            DbInstance::Sled(db) => db.set_hnsw_deferred_upkeep(on),
            #[cfg(feature = "storage-tikv")]
            DbInstance::TiKv(db) => db.set_hnsw_deferred_upkeep(on),
        }
    }

    /// Dispatcher method. See [crate::Db::drain_hnsw_pending].
    pub fn drain_hnsw_pending(&self, max_rows: Option<usize>) -> Result<usize> {
        match self {
            DbInstance::Mem(db) => db.drain_hnsw_pending(max_rows),
            #[cfg(feature = "storage-sqlite")]
            DbInstance::Sqlite(db) => db.drain_hnsw_pending(max_rows),
            #[cfg(feature = "storage-rocksdb")]
            DbInstance::RocksDb(db) => db.drain_hnsw_pending(max_rows),
            #[cfg(feature = "storage-new-rocksdb")]
            DbInstance::NewRocksDb(db) => db.drain_hnsw_pending(max_rows),
            #[cfg(feature = "storage-sled")]
            DbInstance::Sled(db) => db.drain_hnsw_pending(max_rows),
            #[cfg(feature = "storage-tikv")]
            DbInstance::TiKv(db) => db.drain_hnsw_pending(max_rows),
        }
    }

    /// Dispatcher method.  See [crate::Db::get_fixed_rules].
    pub fn get_fixed_rules(&self) -> BTreeMap<String, Arc<Box<dyn FixedRule>>> {
        match self {
            DbInstance::Mem(db) => db.get_fixed_rules(),
            #[cfg(feature = "storage-sqlite")]
            DbInstance::Sqlite(db) => db.get_fixed_rules(),
            #[cfg(feature = "storage-rocksdb")]
            DbInstance::RocksDb(db) => db.get_fixed_rules(),
            #[cfg(feature = "storage-new-rocksdb")]
            DbInstance::NewRocksDb(db) => db.get_fixed_rules(),
            #[cfg(feature = "storage-sled")]
            DbInstance::Sled(db) => db.get_fixed_rules(),
            #[cfg(feature = "storage-tikv")]
            DbInstance::TiKv(db) => db.get_fixed_rules(),
        }
    }
    /// Snapshot of the registered custom aggregates (mnestic fork, R0b).
    pub fn get_custom_aggrs(&self) -> BTreeMap<String, RegisteredAggr> {
        match self {
            DbInstance::Mem(db) => db.get_custom_aggrs(),
            #[cfg(feature = "storage-sqlite")]
            DbInstance::Sqlite(db) => db.get_custom_aggrs(),
            #[cfg(feature = "storage-rocksdb")]
            DbInstance::RocksDb(db) => db.get_custom_aggrs(),
            #[cfg(feature = "storage-new-rocksdb")]
            DbInstance::NewRocksDb(db) => db.get_custom_aggrs(),
            #[cfg(feature = "storage-sled")]
            DbInstance::Sled(db) => db.get_custom_aggrs(),
            #[cfg(feature = "storage-tikv")]
            DbInstance::TiKv(db) => db.get_custom_aggrs(),
        }
    }

    /// Dispatcher method. See [crate::Db::get_custom_bounded_meets].
    pub fn get_custom_bounded_meets(&self) -> BTreeMap<String, RegisteredBoundedMeet> {
        match self {
            DbInstance::Mem(db) => db.get_custom_bounded_meets(),
            #[cfg(feature = "storage-sqlite")]
            DbInstance::Sqlite(db) => db.get_custom_bounded_meets(),
            #[cfg(feature = "storage-rocksdb")]
            DbInstance::RocksDb(db) => db.get_custom_bounded_meets(),
            #[cfg(feature = "storage-new-rocksdb")]
            DbInstance::NewRocksDb(db) => db.get_custom_bounded_meets(),
            #[cfg(feature = "storage-sled")]
            DbInstance::Sled(db) => db.get_custom_bounded_meets(),
            #[cfg(feature = "storage-tikv")]
            DbInstance::TiKv(db) => db.get_custom_bounded_meets(),
        }
    }
    /// Dispatcher method. See [crate::Db::run_script].
    pub fn run_script(
        &self,
        payload: &str,
        params: BTreeMap<String, DataValue>,
        mutability: ScriptMutability,
    ) -> Result<NamedRows> {
        self.run_script_with_options(payload, params, mutability, ScriptRunOptions::default())
    }

    /// `run_script` with mutable script and no parameters
    pub fn run_default(&self, payload: &str) -> Result<NamedRows> {
        self.run_script(payload, BTreeMap::new(), ScriptMutability::Mutable)
    }
    /// Run the CozoScript with per-call [`ScriptRunOptions`] (mnestic fork,
    /// query budget) — currently a per-call wall-clock `timeout` in seconds.
    /// See [`crate::Db::run_script_with_options`] for the budget precedence.
    pub fn run_script_with_options(
        &self,
        payload: &str,
        params: BTreeMap<String, DataValue>,
        mutability: ScriptMutability,
        options: ScriptRunOptions,
    ) -> Result<NamedRows> {
        match self {
            DbInstance::Mem(db) => db.run_script_with_options(payload, params, mutability, options),
            #[cfg(feature = "storage-sqlite")]
            DbInstance::Sqlite(db) => {
                db.run_script_with_options(payload, params, mutability, options)
            }
            #[cfg(feature = "storage-rocksdb")]
            DbInstance::RocksDb(db) => {
                db.run_script_with_options(payload, params, mutability, options)
            }
            #[cfg(feature = "storage-new-rocksdb")]
            DbInstance::NewRocksDb(db) => {
                db.run_script_with_options(payload, params, mutability, options)
            }
            #[cfg(feature = "storage-sled")]
            DbInstance::Sled(db) => {
                db.run_script_with_options(payload, params, mutability, options)
            }
            #[cfg(feature = "storage-tikv")]
            DbInstance::TiKv(db) => {
                db.run_script_with_options(payload, params, mutability, options)
            }
        }
    }
    /// Toggle keyed-access optimizations for differential tests.
    /// Existing equality pushdown remains enabled in both modes.
    #[cfg(feature = "test-hooks")]
    pub fn set_keyed_access_for_tests(&self, enabled: bool) {
        match self {
            DbInstance::Mem(db) => db.set_keyed_access_for_tests(enabled),
            #[cfg(feature = "storage-sqlite")]
            DbInstance::Sqlite(db) => db.set_keyed_access_for_tests(enabled),
            #[cfg(feature = "storage-rocksdb")]
            DbInstance::RocksDb(db) => db.set_keyed_access_for_tests(enabled),
            #[cfg(feature = "storage-new-rocksdb")]
            DbInstance::NewRocksDb(db) => db.set_keyed_access_for_tests(enabled),
            #[cfg(feature = "storage-sled")]
            DbInstance::Sled(db) => db.set_keyed_access_for_tests(enabled),
            #[cfg(feature = "storage-tikv")]
            DbInstance::TiKv(db) => db.set_keyed_access_for_tests(enabled),
        }
    }

    /// Enable or disable the automatic factorized-count rewrite (mnestic fork,
    /// query factorization). Db-wide kill switch, default ON since 0.13.1. See
    /// [`crate::Db::set_query_factorization`].
    pub fn set_query_factorization(&self, enabled: bool) {
        match self {
            DbInstance::Mem(db) => db.set_query_factorization(enabled),
            #[cfg(feature = "storage-sqlite")]
            DbInstance::Sqlite(db) => db.set_query_factorization(enabled),
            #[cfg(feature = "storage-rocksdb")]
            DbInstance::RocksDb(db) => db.set_query_factorization(enabled),
            #[cfg(feature = "storage-new-rocksdb")]
            DbInstance::NewRocksDb(db) => db.set_query_factorization(enabled),
            #[cfg(feature = "storage-sled")]
            DbInstance::Sled(db) => db.set_query_factorization(enabled),
            #[cfg(feature = "storage-tikv")]
            DbInstance::TiKv(db) => db.set_query_factorization(enabled),
        }
    }

    /// Whether the automatic factorized-count rewrite is enabled (mnestic fork,
    /// query factorization). See [`crate::Db::query_factorization`].
    pub fn query_factorization(&self) -> bool {
        match self {
            DbInstance::Mem(db) => db.query_factorization(),
            #[cfg(feature = "storage-sqlite")]
            DbInstance::Sqlite(db) => db.query_factorization(),
            #[cfg(feature = "storage-rocksdb")]
            DbInstance::RocksDb(db) => db.query_factorization(),
            #[cfg(feature = "storage-new-rocksdb")]
            DbInstance::NewRocksDb(db) => db.query_factorization(),
            #[cfg(feature = "storage-sled")]
            DbInstance::Sled(db) => db.query_factorization(),
            #[cfg(feature = "storage-tikv")]
            DbInstance::TiKv(db) => db.query_factorization(),
        }
    }

    /// Set a Db-wide default per-query wall-clock budget in seconds (mnestic
    /// fork, query budget). `None` disables it. See
    /// [`crate::Db::set_default_query_timeout`].
    pub fn set_default_query_timeout(&self, secs: Option<f64>) {
        match self {
            DbInstance::Mem(db) => db.set_default_query_timeout(secs),
            #[cfg(feature = "storage-sqlite")]
            DbInstance::Sqlite(db) => db.set_default_query_timeout(secs),
            #[cfg(feature = "storage-rocksdb")]
            DbInstance::RocksDb(db) => db.set_default_query_timeout(secs),
            #[cfg(feature = "storage-new-rocksdb")]
            DbInstance::NewRocksDb(db) => db.set_default_query_timeout(secs),
            #[cfg(feature = "storage-sled")]
            DbInstance::Sled(db) => db.set_default_query_timeout(secs),
            #[cfg(feature = "storage-tikv")]
            DbInstance::TiKv(db) => db.set_default_query_timeout(secs),
        }
    }

    /// Set (or clear) the Db-wide default per-query memory budget in estimated
    /// bytes (mnestic fork, query memory budget; spec
    /// `docs/specs/memory-budget.md`). See
    /// [`crate::Db::set_default_query_mem_limit`].
    pub fn set_default_query_mem_limit(&self, bytes: Option<usize>) {
        match self {
            DbInstance::Mem(db) => db.set_default_query_mem_limit(bytes),
            #[cfg(feature = "storage-sqlite")]
            DbInstance::Sqlite(db) => db.set_default_query_mem_limit(bytes),
            #[cfg(feature = "storage-rocksdb")]
            DbInstance::RocksDb(db) => db.set_default_query_mem_limit(bytes),
            #[cfg(feature = "storage-new-rocksdb")]
            DbInstance::NewRocksDb(db) => db.set_default_query_mem_limit(bytes),
            #[cfg(feature = "storage-sled")]
            DbInstance::Sled(db) => db.set_default_query_mem_limit(bytes),
            #[cfg(feature = "storage-tikv")]
            DbInstance::TiKv(db) => db.set_default_query_mem_limit(bytes),
        }
    }
    /// Test-only dispatcher. See [`crate::Db::fail_next_commit_for_tests`].
    #[cfg(feature = "test-hooks")]
    #[doc(hidden)]
    pub fn fail_next_commit_for_tests(&self) {
        match self {
            DbInstance::Mem(db) => db.fail_next_commit_for_tests(),
            #[cfg(feature = "storage-sqlite")]
            DbInstance::Sqlite(db) => db.fail_next_commit_for_tests(),
            #[cfg(feature = "storage-rocksdb")]
            DbInstance::RocksDb(db) => db.fail_next_commit_for_tests(),
            #[cfg(feature = "storage-new-rocksdb")]
            DbInstance::NewRocksDb(db) => db.fail_next_commit_for_tests(),
            #[cfg(feature = "storage-sled")]
            DbInstance::Sled(db) => db.fail_next_commit_for_tests(),
            #[cfg(feature = "storage-tikv")]
            DbInstance::TiKv(db) => db.fail_next_commit_for_tests(),
        }
    }

    /// The current Db-wide default per-query budget in seconds, or `None`
    /// (mnestic fork, query budget). See [`crate::Db::default_query_timeout`].
    pub fn default_query_timeout(&self) -> Option<f64> {
        match self {
            DbInstance::Mem(db) => db.default_query_timeout(),
            #[cfg(feature = "storage-sqlite")]
            DbInstance::Sqlite(db) => db.default_query_timeout(),
            #[cfg(feature = "storage-rocksdb")]
            DbInstance::RocksDb(db) => db.default_query_timeout(),
            #[cfg(feature = "storage-new-rocksdb")]
            DbInstance::NewRocksDb(db) => db.default_query_timeout(),
            #[cfg(feature = "storage-sled")]
            DbInstance::Sled(db) => db.default_query_timeout(),
            #[cfg(feature = "storage-tikv")]
            DbInstance::TiKv(db) => db.default_query_timeout(),
        }
    }
    /// One-call hybrid retrieval (mnestic fork addition): runs an HNSW + FTS
    /// (+ optional traversal) recall, fuses with Reciprocal Rank Fusion, and
    /// optionally diversifies with Maximal Marginal Relevance. Read-only. See
    /// [`HybridSearch`].
    pub fn hybrid_search(&self, q: &HybridSearch) -> Result<NamedRows> {
        let (script, params) = build_hybrid_query(q)?;
        self.run_script(&script, params, ScriptMutability::Immutable)
    }
    /// Build the CozoScript that [`DbInstance::hybrid_search`] would run, without
    /// executing it — for inspection or hand-tuning. See [`HybridSearch`].
    pub fn hybrid_search_script(&self, q: &HybridSearch) -> Result<String> {
        Ok(build_hybrid_query(q)?.0)
    }
    /// Run a read-only Cypher query (mnestic fork; feature `cypher`). Translates an
    /// openCypher subset to CozoScript against the property-graph `schema`, runs it
    /// read-only, and returns rows whose columns are the `RETURN` items. Cypher
    /// literals are passed as params; user `$name` params are supplied via `params`.
    /// See [`CypherGraphSchema`] and `docs/specs/cypher-read.md`.
    #[cfg(feature = "cypher")]
    pub fn run_cypher(
        &self,
        query: &str,
        schema: &CypherGraphSchema,
        mut params: BTreeMap<String, DataValue>,
    ) -> Result<NamedRows> {
        if params.keys().any(|k| k.starts_with("cphr_")) {
            return Err(miette::miette!(
                "parameter names starting with `cphr_` are reserved by the Cypher translator"
            ));
        }
        let cs = crate::cypher::build_cypher_script(query, schema)?;
        for (k, v) in cs.params {
            params.insert(k, v);
        }
        let mut out = self.run_script(&cs.script, params, ScriptMutability::Immutable)?;
        // Bag mode appends hidden binding-key columns; keep only the RETURN columns.
        let n = cs.out_columns.len();
        for row in &mut out.rows {
            row.truncate(n);
        }
        out.headers = cs.out_columns;
        Ok(out)
    }
    /// Build the CozoScript that [`DbInstance::run_cypher`] would run, without
    /// executing it — for inspection or hand-tuning. Returns `(script, literal params)`.
    #[cfg(feature = "cypher")]
    pub fn cypher_to_script(
        &self,
        query: &str,
        schema: &CypherGraphSchema,
    ) -> Result<(String, BTreeMap<String, DataValue>)> {
        let cs = crate::cypher::build_cypher_script(query, schema)?;
        Ok((cs.script, cs.params))
    }
    /// Run a parsed (AST) program. If you have a string script, use `run_script` or `run_default`.
    pub fn run_script_ast(
        &self,
        payload: CozoScript,
        cur_vld: ValidityTs,
        mutability: ScriptMutability,
    ) -> Result<NamedRows> {
        match self {
            DbInstance::Mem(db) => db.run_script_ast(payload, cur_vld, mutability),
            #[cfg(feature = "storage-sqlite")]
            DbInstance::Sqlite(db) => db.run_script_ast(payload, cur_vld, mutability),
            #[cfg(feature = "storage-rocksdb")]
            DbInstance::RocksDb(db) => db.run_script_ast(payload, cur_vld, mutability),
            #[cfg(feature = "storage-new-rocksdb")]
            DbInstance::NewRocksDb(db) => db.run_script_ast(payload, cur_vld, mutability),
            #[cfg(feature = "storage-sled")]
            DbInstance::Sled(db) => db.run_script_ast(payload, cur_vld, mutability),
            #[cfg(feature = "storage-tikv")]
            DbInstance::TiKv(db) => db.run_script_ast(payload, cur_vld, mutability),
        }
    }
    /// Run the CozoScript passed in. The `params` argument is a map of parameters.
    /// Fold any error into the return JSON itself.
    /// See [crate::Db::run_script].
    pub fn run_script_fold_err(
        &self,
        payload: &str,
        params: BTreeMap<String, DataValue>,
        mutability: ScriptMutability,
    ) -> JsonValue {
        #[cfg(not(target_arch = "wasm32"))]
        let start = Instant::now();

        match self.run_script(payload, params, mutability) {
            Ok(named_rows) => {
                let mut j_val = named_rows.into_json();
                #[cfg(not(target_arch = "wasm32"))]
                let took = start.elapsed().as_secs_f64();
                let map = j_val.as_object_mut().unwrap();
                map.insert("ok".to_string(), json!(true));
                #[cfg(not(target_arch = "wasm32"))]
                map.insert("took".to_string(), json!(took));

                j_val
            }
            Err(err) => format_error_as_json(err, Some(payload)),
        }
    }
    /// [`DbInstance::run_script_fold_err`] with per-call [`ScriptRunOptions`]
    /// (mnestic fork, query budget). A budget expiry folds into the JSON with
    /// `code == "eval::timeout"`, distinct from a `::kill`'s `eval::killed`.
    pub fn run_script_fold_err_with_options(
        &self,
        payload: &str,
        params: BTreeMap<String, DataValue>,
        mutability: ScriptMutability,
        options: ScriptRunOptions,
    ) -> JsonValue {
        #[cfg(not(target_arch = "wasm32"))]
        let start = Instant::now();

        match self.run_script_with_options(payload, params, mutability, options) {
            Ok(named_rows) => {
                let mut j_val = named_rows.into_json();
                #[cfg(not(target_arch = "wasm32"))]
                let took = start.elapsed().as_secs_f64();
                let map = j_val.as_object_mut().unwrap();
                map.insert("ok".to_string(), json!(true));
                #[cfg(not(target_arch = "wasm32"))]
                map.insert("took".to_string(), json!(took));

                j_val
            }
            Err(err) => format_error_as_json(err, Some(payload)),
        }
    }
    /// Run the CozoScript passed in. The `params` argument is a map of parameters formatted as JSON.
    /// See [crate::Db::run_script].
    pub fn run_script_str(&self, payload: &str, params: &str, immutable: bool) -> String {
        let params_json = if params.is_empty() {
            BTreeMap::default()
        } else {
            match serde_json::from_str::<BTreeMap<String, JsonValue>>(params) {
                Ok(map) => map
                    .into_iter()
                    .map(|(k, v)| (k, DataValue::from(v)))
                    .collect(),
                Err(_) => {
                    return json!({"ok": false, "message": "params argument is not a JSON map"})
                        .to_string();
                }
            }
        };
        self.run_script_fold_err(
            payload,
            params_json,
            if immutable {
                ScriptMutability::Immutable
            } else {
                ScriptMutability::Mutable
            },
        )
        .to_string()
    }
    /// Dispatcher method. See [crate::Db::export_relations].
    pub fn export_relations<I, T>(&self, relations: I) -> Result<BTreeMap<String, NamedRows>>
    where
        T: AsRef<str>,
        I: Iterator<Item = T>,
    {
        match self {
            DbInstance::Mem(db) => db.export_relations(relations),
            #[cfg(feature = "storage-sqlite")]
            DbInstance::Sqlite(db) => db.export_relations(relations),
            #[cfg(feature = "storage-rocksdb")]
            DbInstance::RocksDb(db) => db.export_relations(relations),
            #[cfg(feature = "storage-new-rocksdb")]
            DbInstance::NewRocksDb(db) => db.export_relations(relations),
            #[cfg(feature = "storage-sled")]
            DbInstance::Sled(db) => db.export_relations(relations),
            #[cfg(feature = "storage-tikv")]
            DbInstance::TiKv(db) => db.export_relations(relations),
        }
    }
    /// Dispatcher method. See [crate::Db::export_relation_as_rdf].
    #[cfg(feature = "rdf-io")]
    pub fn export_relation_as_rdf(
        &self,
        relation: &str,
        format: &str,
        prefixes: &BTreeMap<String, String>,
    ) -> Result<String> {
        match self {
            DbInstance::Mem(db) => db.export_relation_as_rdf(relation, format, prefixes),
            #[cfg(feature = "storage-sqlite")]
            DbInstance::Sqlite(db) => db.export_relation_as_rdf(relation, format, prefixes),
            #[cfg(feature = "storage-rocksdb")]
            DbInstance::RocksDb(db) => db.export_relation_as_rdf(relation, format, prefixes),
            #[cfg(feature = "storage-new-rocksdb")]
            DbInstance::NewRocksDb(db) => db.export_relation_as_rdf(relation, format, prefixes),
            #[cfg(feature = "storage-sled")]
            DbInstance::Sled(db) => db.export_relation_as_rdf(relation, format, prefixes),
            #[cfg(feature = "storage-tikv")]
            DbInstance::TiKv(db) => db.export_relation_as_rdf(relation, format, prefixes),
        }
    }
    /// Export relations to JSON-encoded string.
    /// See [crate::Db::export_relations]
    pub fn export_relations_str(&self, data: &str) -> String {
        match self.export_relations_str_inner(data) {
            Ok(s) => {
                let ret = json!({"ok": true, "data": s});
                format!("{ret}")
            }
            Err(err) => {
                let ret = json!({"ok": false, "message": err.to_string()});
                format!("{ret}")
            }
        }
    }
    fn export_relations_str_inner(&self, data: &str) -> Result<JsonValue> {
        #[derive(serde_derive::Deserialize)]
        struct Payload {
            relations: Vec<String>,
        }
        let j_val: Payload = serde_json::from_str(data).into_diagnostic()?;
        let results = self.export_relations(j_val.relations.iter().map(|s| s as &str))?;
        Ok(results
            .into_iter()
            .map(|(k, v)| (k, v.into_json()))
            .collect())
    }
    /// Dispatcher method. See [crate::Db::verify_hnsw_index].
    pub fn verify_hnsw_index(
        &self,
        relation: &str,
        index: &str,
        limit: Option<usize>,
    ) -> Result<NamedRows> {
        match self {
            DbInstance::Mem(db) => db.verify_hnsw_index(relation, index, limit),
            #[cfg(feature = "storage-sqlite")]
            DbInstance::Sqlite(db) => db.verify_hnsw_index(relation, index, limit),
            #[cfg(feature = "storage-rocksdb")]
            DbInstance::RocksDb(db) => db.verify_hnsw_index(relation, index, limit),
            #[cfg(feature = "storage-new-rocksdb")]
            DbInstance::NewRocksDb(db) => db.verify_hnsw_index(relation, index, limit),
            #[cfg(feature = "storage-sled")]
            DbInstance::Sled(db) => db.verify_hnsw_index(relation, index, limit),
            #[cfg(feature = "storage-tikv")]
            DbInstance::TiKv(db) => db.verify_hnsw_index(relation, index, limit),
        }
    }
    /// Dispatcher method. See [crate::Db::import_relations].
    pub fn import_relations(&self, data: BTreeMap<String, NamedRows>) -> Result<()> {
        match self {
            DbInstance::Mem(db) => db.import_relations(data),
            #[cfg(feature = "storage-sqlite")]
            DbInstance::Sqlite(db) => db.import_relations(data),
            #[cfg(feature = "storage-rocksdb")]
            DbInstance::RocksDb(db) => db.import_relations(data),
            #[cfg(feature = "storage-new-rocksdb")]
            DbInstance::NewRocksDb(db) => db.import_relations(data),
            #[cfg(feature = "storage-sled")]
            DbInstance::Sled(db) => db.import_relations(data),
            #[cfg(feature = "storage-tikv")]
            DbInstance::TiKv(db) => db.import_relations(data),
        }
    }
    /// Dispatcher method. See [crate::Db::export_txtime_state].
    pub fn export_txtime_state<I, T>(&self, relations: I) -> Result<TxTimeExportBundle>
    where
        T: AsRef<str>,
        I: Iterator<Item = T>,
    {
        match self {
            DbInstance::Mem(db) => db.export_txtime_state(relations),
            #[cfg(feature = "storage-sqlite")]
            DbInstance::Sqlite(db) => db.export_txtime_state(relations),
            #[cfg(feature = "storage-rocksdb")]
            DbInstance::RocksDb(db) => db.export_txtime_state(relations),
            #[cfg(feature = "storage-new-rocksdb")]
            DbInstance::NewRocksDb(db) => db.export_txtime_state(relations),
            #[cfg(feature = "storage-sled")]
            DbInstance::Sled(db) => db.export_txtime_state(relations),
            #[cfg(feature = "storage-tikv")]
            DbInstance::TiKv(db) => db.export_txtime_state(relations),
        }
    }
    /// Dispatcher method. See [crate::Db::import_relations_with_history].
    pub fn import_relations_with_history(
        &self,
        bundle: TxTimeExportBundle,
    ) -> Result<HistoryImportReport> {
        match self {
            DbInstance::Mem(db) => db.import_relations_with_history(bundle),
            #[cfg(feature = "storage-sqlite")]
            DbInstance::Sqlite(db) => db.import_relations_with_history(bundle),
            #[cfg(feature = "storage-rocksdb")]
            DbInstance::RocksDb(db) => db.import_relations_with_history(bundle),
            #[cfg(feature = "storage-new-rocksdb")]
            DbInstance::NewRocksDb(db) => db.import_relations_with_history(bundle),
            #[cfg(feature = "storage-sled")]
            DbInstance::Sled(db) => db.import_relations_with_history(bundle),
            #[cfg(feature = "storage-tikv")]
            DbInstance::TiKv(db) => db.import_relations_with_history(bundle),
        }
    }
    /// Atomically import a Parquet or Arrow IPC file into an existing relation.
    #[cfg(feature = "columnar-io")]
    pub fn import_columnar_file(
        &self,
        relation: &str,
        path: impl AsRef<Path>,
        options: &ColumnarImportOptions,
    ) -> Result<ColumnarImportReport> {
        let path = path.as_ref();
        match self {
            DbInstance::Mem(db) => db.import_columnar_file(relation, path, options),
            #[cfg(feature = "storage-sqlite")]
            DbInstance::Sqlite(db) => db.import_columnar_file(relation, path, options),
            #[cfg(feature = "storage-rocksdb")]
            DbInstance::RocksDb(db) => db.import_columnar_file(relation, path, options),
            #[cfg(feature = "storage-new-rocksdb")]
            DbInstance::NewRocksDb(db) => db.import_columnar_file(relation, path, options),
            #[cfg(feature = "storage-sled")]
            DbInstance::Sled(db) => db.import_columnar_file(relation, path, options),
            #[cfg(feature = "storage-tikv")]
            DbInstance::TiKv(db) => db.import_columnar_file(relation, path, options),
        }
    }
    /// Import a relation, the data is given as a JSON string, and the returned result is converted into a string.
    /// See [crate::Db::import_relations].
    pub fn import_relations_str(&self, data: &str) -> String {
        match self.import_relations_str_with_err(data) {
            Ok(()) => {
                format!("{}", json!({"ok": true}))
            }
            Err(err) => {
                format!("{}", json!({"ok": false, "message": err.to_string()}))
            }
        }
    }
    /// Import a relation, the data is given as a JSON string.
    /// See [crate::Db::import_relations].
    pub fn import_relations_str_with_err(&self, data: &str) -> Result<()> {
        let json_data: JsonValue = serde_json::from_str(data).into_diagnostic()?;
        let json_object = json_data
            .as_object()
            .ok_or_else(|| miette!("A JSON object is requried"))?;
        let mapping = json_object
            .iter()
            .map(|(k, v)| -> Result<(String, NamedRows)> {
                Ok((k.to_string(), NamedRows::from_json(v)?))
            })
            .collect::<Result<_>>()?;
        self.import_relations(mapping)
    }
    /// Dispatcher method. See [crate::Db::backup_db].
    pub fn backup_db(&self, out_file: impl AsRef<Path>) -> Result<()> {
        match self {
            DbInstance::Mem(db) => db.backup_db(out_file),
            #[cfg(feature = "storage-sqlite")]
            DbInstance::Sqlite(db) => db.backup_db(out_file),
            #[cfg(feature = "storage-rocksdb")]
            DbInstance::RocksDb(db) => db.backup_db(out_file),
            #[cfg(feature = "storage-new-rocksdb")]
            DbInstance::NewRocksDb(db) => db.backup_db(out_file),
            #[cfg(feature = "storage-sled")]
            DbInstance::Sled(db) => db.backup_db(out_file),
            #[cfg(feature = "storage-tikv")]
            DbInstance::TiKv(db) => db.backup_db(out_file),
        }
    }
    /// Backup the running database into an Sqlite file, with JSON string return value.
    /// See [crate::Db::backup_db].
    pub fn backup_db_str(&self, out_file: impl AsRef<Path>) -> String {
        match self.backup_db(out_file) {
            Ok(_) => json!({"ok": true}).to_string(),
            Err(err) => json!({"ok": false, "message": err.to_string()}).to_string(),
        }
    }
    /// Dispatcher method. See [crate::Db::restore_backup].
    pub fn restore_backup(&self, in_file: impl AsRef<Path>) -> Result<()> {
        match self {
            DbInstance::Mem(db) => db.restore_backup(in_file),
            #[cfg(feature = "storage-sqlite")]
            DbInstance::Sqlite(db) => db.restore_backup(in_file),
            #[cfg(feature = "storage-rocksdb")]
            DbInstance::RocksDb(db) => db.restore_backup(in_file),
            #[cfg(feature = "storage-new-rocksdb")]
            DbInstance::NewRocksDb(db) => db.restore_backup(in_file),
            #[cfg(feature = "storage-sled")]
            DbInstance::Sled(db) => db.restore_backup(in_file),
            #[cfg(feature = "storage-tikv")]
            DbInstance::TiKv(db) => db.restore_backup(in_file),
        }
    }
    /// Restore from an Sqlite backup, with JSON string return value.
    /// See [crate::Db::restore_backup].
    pub fn restore_backup_str(&self, in_file: impl AsRef<Path>) -> String {
        match self.restore_backup(in_file) {
            Ok(_) => json!({"ok": true}).to_string(),
            Err(err) => json!({"ok": false, "message": err.to_string()}).to_string(),
        }
    }
    /// Dispatcher method. See [crate::Db::import_from_backup].
    pub fn import_from_backup(
        &self,
        in_file: impl AsRef<Path>,
        relations: &[String],
    ) -> Result<()> {
        match self {
            DbInstance::Mem(db) => db.import_from_backup(in_file, relations),
            #[cfg(feature = "storage-sqlite")]
            DbInstance::Sqlite(db) => db.import_from_backup(in_file, relations),
            #[cfg(feature = "storage-rocksdb")]
            DbInstance::RocksDb(db) => db.import_from_backup(in_file, relations),
            #[cfg(feature = "storage-new-rocksdb")]
            DbInstance::NewRocksDb(db) => db.import_from_backup(in_file, relations),
            #[cfg(feature = "storage-sled")]
            DbInstance::Sled(db) => db.import_from_backup(in_file, relations),
            #[cfg(feature = "storage-tikv")]
            DbInstance::TiKv(db) => db.import_from_backup(in_file, relations),
        }
    }
    /// Import relations from an Sqlite backup, with JSON string return value.
    /// See [crate::Db::import_from_backup].
    pub fn import_from_backup_str(&self, payload: &str) -> String {
        match self.import_from_backup_str_inner(payload) {
            Ok(_) => json!({"ok": true}).to_string(),
            Err(err) => json!({"ok": false, "message": err.to_string()}).to_string(),
        }
    }
    fn import_from_backup_str_inner(&self, payload: &str) -> Result<()> {
        #[derive(serde_derive::Deserialize)]
        struct Payload {
            path: String,
            relations: Vec<String>,
        }
        let json_payload: Payload = serde_json::from_str(payload).into_diagnostic()?;

        self.import_from_backup(&json_payload.path, &json_payload.relations)
    }

    /// Dispatcher method. See [crate::Db::register_callback].
    #[cfg(not(target_arch = "wasm32"))]
    pub fn register_callback(
        &self,
        relation: &str,
        capacity: Option<usize>,
    ) -> (u32, Receiver<(CallbackOp, NamedRows, NamedRows)>) {
        match self {
            DbInstance::Mem(db) => db.register_callback(relation, capacity),
            #[cfg(feature = "storage-sqlite")]
            DbInstance::Sqlite(db) => db.register_callback(relation, capacity),
            #[cfg(feature = "storage-rocksdb")]
            DbInstance::RocksDb(db) => db.register_callback(relation, capacity),
            #[cfg(feature = "storage-new-rocksdb")]
            DbInstance::NewRocksDb(db) => db.register_callback(relation, capacity),
            #[cfg(feature = "storage-sled")]
            DbInstance::Sled(db) => db.register_callback(relation, capacity),
            #[cfg(feature = "storage-tikv")]
            DbInstance::TiKv(db) => db.register_callback(relation, capacity),
        }
    }

    /// Dispatcher method. See [crate::Db::unregister_callback].
    #[cfg(not(target_arch = "wasm32"))]
    pub fn unregister_callback(&self, id: u32) -> bool {
        match self {
            DbInstance::Mem(db) => db.unregister_callback(id),
            #[cfg(feature = "storage-sqlite")]
            DbInstance::Sqlite(db) => db.unregister_callback(id),
            #[cfg(feature = "storage-rocksdb")]
            DbInstance::RocksDb(db) => db.unregister_callback(id),
            #[cfg(feature = "storage-new-rocksdb")]
            DbInstance::NewRocksDb(db) => db.unregister_callback(id),
            #[cfg(feature = "storage-sled")]
            DbInstance::Sled(db) => db.unregister_callback(id),
            #[cfg(feature = "storage-tikv")]
            DbInstance::TiKv(db) => db.unregister_callback(id),
        }
    }
    /// Dispatcher method. See [crate::Db::register_fixed_rule].
    pub fn register_fixed_rule<R>(&self, name: String, rule_impl: R) -> Result<()>
    where
        R: FixedRule + 'static,
    {
        match self {
            DbInstance::Mem(db) => db.register_fixed_rule(name, rule_impl),
            #[cfg(feature = "storage-sqlite")]
            DbInstance::Sqlite(db) => db.register_fixed_rule(name, rule_impl),
            #[cfg(feature = "storage-rocksdb")]
            DbInstance::RocksDb(db) => db.register_fixed_rule(name, rule_impl),
            #[cfg(feature = "storage-new-rocksdb")]
            DbInstance::NewRocksDb(db) => db.register_fixed_rule(name, rule_impl),
            #[cfg(feature = "storage-sled")]
            DbInstance::Sled(db) => db.register_fixed_rule(name, rule_impl),
            #[cfg(feature = "storage-tikv")]
            DbInstance::TiKv(db) => db.register_fixed_rule(name, rule_impl),
        }
    }
    /// Dispatcher method. See [crate::Db::register_custom_aggr].
    pub fn register_custom_aggr<F>(&self, name: String, is_meet: bool, factory: F) -> Result<()>
    where
        F: Fn() -> Box<dyn MeetAggrObj> + Send + Sync + 'static,
    {
        match self {
            DbInstance::Mem(db) => db.register_custom_aggr(name, is_meet, factory),
            #[cfg(feature = "storage-sqlite")]
            DbInstance::Sqlite(db) => db.register_custom_aggr(name, is_meet, factory),
            #[cfg(feature = "storage-rocksdb")]
            DbInstance::RocksDb(db) => db.register_custom_aggr(name, is_meet, factory),
            #[cfg(feature = "storage-new-rocksdb")]
            DbInstance::NewRocksDb(db) => db.register_custom_aggr(name, is_meet, factory),
            #[cfg(feature = "storage-sled")]
            DbInstance::Sled(db) => db.register_custom_aggr(name, is_meet, factory),
            #[cfg(feature = "storage-tikv")]
            DbInstance::TiKv(db) => db.register_custom_aggr(name, is_meet, factory),
        }
    }
    /// Dispatcher method. See [crate::Db::register_bounded_meet_aggr].
    pub fn register_bounded_meet_aggr<F>(
        &self,
        name: String,
        dominates: F,
        max_survivors: usize,
    ) -> Result<()>
    where
        F: Fn(&DataValue, &DataValue) -> bool + Send + Sync + 'static,
    {
        match self {
            DbInstance::Mem(db) => db.register_bounded_meet_aggr(name, dominates, max_survivors),
            #[cfg(feature = "storage-sqlite")]
            DbInstance::Sqlite(db) => db.register_bounded_meet_aggr(name, dominates, max_survivors),
            #[cfg(feature = "storage-rocksdb")]
            DbInstance::RocksDb(db) => {
                db.register_bounded_meet_aggr(name, dominates, max_survivors)
            }
            #[cfg(feature = "storage-new-rocksdb")]
            DbInstance::NewRocksDb(db) => {
                db.register_bounded_meet_aggr(name, dominates, max_survivors)
            }
            #[cfg(feature = "storage-sled")]
            DbInstance::Sled(db) => db.register_bounded_meet_aggr(name, dominates, max_survivors),
            #[cfg(feature = "storage-tikv")]
            DbInstance::TiKv(db) => db.register_bounded_meet_aggr(name, dominates, max_survivors),
        }
    }
    /// Dispatcher method. See [crate::Db::unregister_bounded_meet_aggr].
    pub fn unregister_bounded_meet_aggr(&self, name: &str) -> Result<bool> {
        match self {
            DbInstance::Mem(db) => db.unregister_bounded_meet_aggr(name),
            #[cfg(feature = "storage-sqlite")]
            DbInstance::Sqlite(db) => db.unregister_bounded_meet_aggr(name),
            #[cfg(feature = "storage-rocksdb")]
            DbInstance::RocksDb(db) => db.unregister_bounded_meet_aggr(name),
            #[cfg(feature = "storage-new-rocksdb")]
            DbInstance::NewRocksDb(db) => db.unregister_bounded_meet_aggr(name),
            #[cfg(feature = "storage-sled")]
            DbInstance::Sled(db) => db.unregister_bounded_meet_aggr(name),
            #[cfg(feature = "storage-tikv")]
            DbInstance::TiKv(db) => db.unregister_bounded_meet_aggr(name),
        }
    }
    /// Dispatcher method. See [crate::Db::unregister_custom_aggr].
    pub fn unregister_custom_aggr(&self, name: &str) -> Result<bool> {
        match self {
            DbInstance::Mem(db) => db.unregister_custom_aggr(name),
            #[cfg(feature = "storage-sqlite")]
            DbInstance::Sqlite(db) => db.unregister_custom_aggr(name),
            #[cfg(feature = "storage-rocksdb")]
            DbInstance::RocksDb(db) => db.unregister_custom_aggr(name),
            #[cfg(feature = "storage-new-rocksdb")]
            DbInstance::NewRocksDb(db) => db.unregister_custom_aggr(name),
            #[cfg(feature = "storage-sled")]
            DbInstance::Sled(db) => db.unregister_custom_aggr(name),
            #[cfg(feature = "storage-tikv")]
            DbInstance::TiKv(db) => db.unregister_custom_aggr(name),
        }
    }
    /// Dispatcher method. See [crate::Db::unregister_fixed_rule]
    pub fn unregister_fixed_rule(&self, name: &str) -> Result<bool> {
        match self {
            DbInstance::Mem(db) => db.unregister_fixed_rule(name),
            #[cfg(feature = "storage-sqlite")]
            DbInstance::Sqlite(db) => db.unregister_fixed_rule(name),
            #[cfg(feature = "storage-rocksdb")]
            DbInstance::RocksDb(db) => db.unregister_fixed_rule(name),
            #[cfg(feature = "storage-new-rocksdb")]
            DbInstance::NewRocksDb(db) => db.unregister_fixed_rule(name),
            #[cfg(feature = "storage-sled")]
            DbInstance::Sled(db) => db.unregister_fixed_rule(name),
            #[cfg(feature = "storage-tikv")]
            DbInstance::TiKv(db) => db.unregister_fixed_rule(name),
        }
    }

    /// Dispatcher method. See [crate::Db::run_multi_transaction]
    pub fn run_multi_transaction(
        &self,
        write: bool,
        payloads: Receiver<TransactionPayload>,
        results: Sender<Result<NamedRows>>,
    ) {
        match self {
            DbInstance::Mem(db) => db.run_multi_transaction(write, payloads, results),
            #[cfg(feature = "storage-sqlite")]
            DbInstance::Sqlite(db) => db.run_multi_transaction(write, payloads, results),
            #[cfg(feature = "storage-rocksdb")]
            DbInstance::RocksDb(db) => db.run_multi_transaction(write, payloads, results),
            #[cfg(feature = "storage-new-rocksdb")]
            DbInstance::NewRocksDb(db) => db.run_multi_transaction(write, payloads, results),
            #[cfg(feature = "storage-sled")]
            DbInstance::Sled(db) => db.run_multi_transaction(write, payloads, results),
            #[cfg(feature = "storage-tikv")]
            DbInstance::TiKv(db) => db.run_multi_transaction(write, payloads, results),
        }
    }
    /// Prepare a governed client and host-owned worker. The worker must be run
    /// on a dedicated blocking thread. Limits are captured now, before any
    /// scheduling delay; Db defaults only tighten the supplied limits.
    /// See [`GovernedTransactionWorker`] for admission and cancellation ownership.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn governed_transaction(
        &self,
        write: bool,
        options: GovernedTransactionOptions,
    ) -> Result<(GovernedTransaction, GovernedTransactionWorker)> {
        let options = self.governed_limits(options);
        GovernedTransactionWorker::pair(self.clone(), write, options)
    }

    /// Prepare a bounded write worker for a host-owned maintenance operation.
    ///
    /// The host supplies the maintenance deadline instead of the ordinary
    /// query timeout. This is only for trusted, fixed maintenance scripts.
    /// The worker still enforces the earlier of the supplied deadline and
    /// 30 minutes, the database memory limit, idle timeout and cancellation.
    /// The shared database defaults are never changed.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn governed_maintenance_transaction(
        &self,
        options: GovernedTransactionOptions,
    ) -> Result<(GovernedTransaction, GovernedTransactionWorker)> {
        let deadline = options.deadline.min(
            std::time::Instant::now() + std::time::Duration::from_secs(30 * 60),
        );
        let mut limits = self.governed_limits(options);
        limits.deadline = deadline;
        GovernedTransactionWorker::pair(self.clone(), true, limits)
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn governed_limits(&self, options: GovernedTransactionOptions) -> GovernedTransactionOptions {
        match self {
            DbInstance::Mem(db) => db.governed_limits(options),
            #[cfg(feature = "storage-sqlite")]
            DbInstance::Sqlite(db) => db.governed_limits(options),
            #[cfg(feature = "storage-rocksdb")]
            DbInstance::RocksDb(db) => db.governed_limits(options),
            #[cfg(feature = "storage-new-rocksdb")]
            DbInstance::NewRocksDb(db) => db.governed_limits(options),
            #[cfg(feature = "storage-sled")]
            DbInstance::Sled(db) => db.governed_limits(options),
            #[cfg(feature = "storage-tikv")]
            DbInstance::TiKv(db) => db.governed_limits(options),
        }
    }

    /// A higher-level, blocking wrapper for [crate::Db::run_multi_transaction]. Runs the transaction on a dedicated thread.
    /// Write transactions _may_ block other reads, but we guarantee that this does not happen for the RocksDB backend.
    /// This legacy API does not inherit script budgets, bound idle waiting or
    /// flush query warnings. Native hosts should use `governed_transaction`.
    pub fn multi_transaction(&self, write: bool) -> MultiTransaction {
        let (app2db_send, app2db_recv) = bounded(1);
        let (db2app_send, db2app_recv) = bounded(1);
        let db = self.clone();
        // A dedicated thread, as documented — NOT `rayon::spawn` (which this
        // used until 0.11.0): the transaction loop blocks in `recv` between
        // scripts for the transaction's whole life, and parking a global-pool
        // worker that long starves the pool. With `available_parallelism` open
        // transactions — or one open transaction racing any parallel query on
        // a single-core host — every rayon-using query in the process
        // deadlocks. (mnestic fork; found by the graph-projection interleaving
        // suite, where one open reader plus one par-sorted CSR build wedged a
        // one-worker run.)
        std::thread::spawn(move || db.run_multi_transaction(write, app2db_recv, db2app_send));
        MultiTransaction {
            sender: app2db_send,
            receiver: db2app_recv,
        }
    }
    /// Dispatcher method. See [crate::Db::set_graph_projection_capacity].
    /// (mnestic fork; without this the graph-projection memory ceiling was
    /// unreachable from every language binding and from `cozo-bin`, while the
    /// engine's oversize-variant warning named it as the remedy.)
    #[cfg(feature = "graph-algo")]
    pub fn set_graph_projection_capacity(&self, bytes: usize) {
        match self {
            DbInstance::Mem(db) => db.set_graph_projection_capacity(bytes),
            #[cfg(feature = "storage-sqlite")]
            DbInstance::Sqlite(db) => db.set_graph_projection_capacity(bytes),
            #[cfg(feature = "storage-rocksdb")]
            DbInstance::RocksDb(db) => db.set_graph_projection_capacity(bytes),
            #[cfg(feature = "storage-new-rocksdb")]
            DbInstance::NewRocksDb(db) => db.set_graph_projection_capacity(bytes),
            #[cfg(feature = "storage-sled")]
            DbInstance::Sled(db) => db.set_graph_projection_capacity(bytes),
            #[cfg(feature = "storage-tikv")]
            DbInstance::TiKv(db) => db.set_graph_projection_capacity(bytes),
        }
    }
}

/// A multi-transaction handle.
/// You should use either the fields directly, or the associated functions.
pub struct MultiTransaction {
    /// Commands can be sent into the transaction through this channel
    pub sender: Sender<TransactionPayload>,
    /// Results can be retrieved from the transaction from this channel
    pub receiver: Receiver<Result<NamedRows>>,
}

impl MultiTransaction {
    /// Runs a single script in the transaction.
    pub fn run_script(
        &self,
        payload: &str,
        params: BTreeMap<String, DataValue>,
    ) -> Result<NamedRows> {
        if let Err(err) = self
            .sender
            .send(TransactionPayload::Query((payload.to_string(), params)))
        {
            bail!(err);
        }
        match self.receiver.recv() {
            Ok(r) => r,
            Err(err) => bail!(err),
        }
    }
    /// Commits the multi-transaction.
    ///
    /// Returns the commit's own error if it failed — the caller must not treat a
    /// failed commit as durable. (mnestic fork, 0.12.1: this used to match
    /// `Ok(_) => Ok(())`, which discarded the `Result<NamedRows>` the
    /// transaction thread sends back and so reported **success for a failed
    /// commit**. `run_script` above has always propagated it correctly.)
    pub fn commit(&self) -> Result<()> {
        if let Err(err) = self.sender.send(TransactionPayload::Commit) {
            bail!(err);
        }
        match self.receiver.recv() {
            Ok(r) => r.map(|_| ()),
            Err(err) => bail!(err),
        }
    }
    /// Aborts the multi-transaction
    pub fn abort(&self) -> Result<()> {
        if let Err(err) = self.sender.send(TransactionPayload::Abort) {
            bail!(err);
        }
        match self.receiver.recv() {
            Ok(r) => r.map(|_| ()),
            Err(err) => bail!(err),
        }
    }
}

/// Convert error raised by the database into friendly JSON format
pub fn format_error_as_json(mut err: Report, source: Option<&str>) -> JsonValue {
    if err.source_code().is_none() {
        if let Some(src) = source {
            err = err.with_source_code(format!("{src} "));
        }
    }
    let mut text_err = String::new();
    let mut json_err = String::new();
    TEXT_ERR_HANDLER
        .render_report(&mut text_err, err.as_ref())
        .expect("render text error failed");
    JSON_ERR_HANDLER
        .render_report(&mut json_err, err.as_ref())
        .expect("render json error failed");
    let mut json: serde_json::Value =
        serde_json::from_str(&json_err).expect("parse rendered json error failed");
    let map = json.as_object_mut().unwrap();
    map.insert("ok".to_string(), json!(false));
    map.insert("display".to_string(), json!(text_err));
    json
}

lazy_static! {
    static ref TEXT_ERR_HANDLER: GraphicalReportHandler = miette::GraphicalReportHandler::new()
        .with_theme(GraphicalTheme {
            characters: ThemeCharacters::unicode(),
            styles: ThemeStyles::ansi()
        });
    static ref JSON_ERR_HANDLER: JSONReportHandler = miette::JSONReportHandler::new();
}
