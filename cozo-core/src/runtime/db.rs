/*
 * Copyright 2022, The Cozo Project Authors.
 *
 * This Source Code Form is subject to the terms of the Mozilla Public License, v. 2.0.
 * If a copy of the MPL was not distributed with this file,
 * You can obtain one at https://mozilla.org/MPL/2.0/.
 */

use std::collections::btree_map::Entry;
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::default::Default;
use std::fmt::{Debug, Formatter};
use std::iter;
use std::path::Path;
#[allow(unused_imports)]
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
#[allow(unused_imports)]
use std::thread;
#[allow(unused_imports)]
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

#[allow(unused_imports)]
use crossbeam::channel::{bounded, unbounded, Receiver, Sender};
use crossbeam::sync::ShardedLock;
use crate::runtime::relation_lock::RelationLock;
use either::{Left, Right};
use itertools::Itertools;
use miette::Report;
#[allow(unused_imports)]
use miette::{bail, ensure, miette, Diagnostic, IntoDiagnostic, Result, WrapErr};
use serde_json::json;
use smartstring::{LazyCompact, SmartString};
use thiserror::Error;

use crate::data::functions::{current_validity, MAX_VALIDITY_TS};
use crate::data::json::JsonValue;
use crate::data::memsize::est_tuple_bytes;
use crate::data::program::{InputProgram, QueryAssertion, RelationOp, ReturnMutation};
use crate::data::relation::ColumnDef;
use crate::data::tuple::{Tuple, TupleT};
use crate::data::value::{DataValue, Validity, ValidityTs, LARGEST_UTF_CHAR};
use crate::fixed_rule::DEFAULT_FIXED_RULES;
use crate::fts::stats::FtsStatsCache;
use crate::fts::TokenizerCache;
use crate::parse::sys::{HnswIndexConfig, SysOp};
use crate::parse::{parse_expressions, parse_script, CozoScript, SourceSpan};
use crate::query::compile::{CompiledProgram, CompiledRule, CompiledRuleSet};
use crate::query::ra::{
    FilteredRA, FtsSearchRA, HnswSearchRA, InnerJoin, LshSearchRA, NegJoin, RelAlgebra, ReorderRA,
    StoredRA, StoredWithValidityRA, TempStoreRA, UnificationRA,
};
#[allow(unused_imports)]
use crate::runtime::callback::{
    CallbackCollector, CallbackDeclaration, CallbackOp, EventCallbackRegistry,
};
use crate::runtime::diagnostics::QueryWarning;
use crate::runtime::graph_projection;
use crate::runtime::graph_projection::ProjectionCache;
use crate::runtime::relation::{
    try_extend_tuple_from_v, AccessLevel, InsufficientAccessLevel, RelationHandle, RelationId,
};
use crate::runtime::stored_queries;
use crate::runtime::transact::SessionTx;
use crate::runtime::tt_clock::{tt_hwm_key, wall_clock_micros, TtClock};
use crate::storage::temp::TempStorage;
use crate::storage::{Storage, StoreTx};
use crate::{try_decode_tuple_from_kv, FixedRule, Symbol};

pub(crate) struct RunningQueryHandle {
    pub(crate) started_at: f64,
    pub(crate) poison: Poison,
}

pub(crate) struct RunningQueryCleanup {
    pub(crate) id: u64,
    pub(crate) running_queries: Arc<Mutex<BTreeMap<u64, RunningQueryHandle>>>,
}

impl Drop for RunningQueryCleanup {
    fn drop(&mut self) {
        let mut map = self.running_queries.lock().unwrap();
        if let Some(handle) = map.remove(&self.id) {
            handle.poison.kill();
        }
    }
}

#[derive(serde_derive::Serialize, serde_derive::Deserialize)]
pub struct DbManifest {
    pub storage_version: u64,
}

/// Whether a script is mutable or immutable.
#[derive(Debug, Copy, Clone, PartialEq, Eq, Hash)]
pub enum ScriptMutability {
    /// The script is mutable.
    Mutable,
    /// The script is immutable.
    Immutable,
}

/// Per-call options for [`Db::run_script_with_options`] (mnestic fork, query
/// budget). Deliberately future-proof: construct with [`ScriptRunOptions::new`]
/// / the `with_*` builders or `..Default::default()` so new options can be
/// added without breaking callers.
#[derive(Debug, Clone, Default)]
pub struct ScriptRunOptions {
    /// Per-call wall-clock budget in seconds. `None` (the default) imposes no
    /// per-call budget. The effective deadline for each statement is the
    /// minimum of this, any per-block `:timeout`, and the Db default
    /// ([`Db::set_default_query_timeout`]) — a `:timeout` can only tighten the
    /// budget, never extend past this guard. It is a single whole-script
    /// deadline: a multi-statement script does not get it afresh per statement.
    pub timeout: Option<f64>,
    /// Per-call memory budget in estimated bytes (mnestic fork; spec
    /// `docs/specs/memory-budget.md`). `None` (the default) imposes no
    /// per-call budget. The effective limit for each block is the minimum of
    /// this, any per-block `:mem_limit`, and the Db default
    /// ([`Db::set_default_query_mem_limit`]) — a block can only tighten the
    /// budget, never extend past this guard.
    pub mem_limit: Option<usize>,
}

impl ScriptRunOptions {
    /// A fresh options set with no overrides.
    pub fn new() -> Self {
        Self::default()
    }

    /// Set the per-call wall-clock budget in seconds (builder style).
    pub fn with_timeout(mut self, secs: f64) -> Self {
        self.timeout = Some(secs);
        self
    }

    /// Set the per-call memory budget in estimated bytes (builder style;
    /// mnestic fork, query memory budget).
    pub fn with_mem_limit(mut self, bytes: usize) -> Self {
        self.mem_limit = Some(bytes);
        self
    }
}

/// The database object of Cozo.
#[derive(Clone)]
pub struct Db<S> {
    pub(crate) db: S,
    temp_db: TempStorage,
    relation_store_id: Arc<AtomicU64>,
    /// Transaction-time commit clock high-water mark (mnestic fork,
    /// bitemporality step 2; `runtime/tt_clock.rs`). Seeded at open from
    /// `max(persisted TT_HWM system key, wall clock)`.
    tt_clock: Arc<TtClock>,
    /// Critical section for tt allocation + persist + commit (spec §13.10).
    pub(crate) tt_commit_lock: Arc<Mutex<()>>,
    /// Strict FIFO ticket queue guarding entry to `tt_commit_lock`, preventing
    /// mutual starvation between concurrent writers and shadow index drain.
    pub(crate) tt_commit_queue: Arc<crate::runtime::relation_lock::RelationLock>,
    /// Ring buffer of recently committed TxTime logical keys so speculative
    /// pre-search/VectorCache warming done outside `tt_commit_lock` can
    /// accurately evict concurrently mutated keys before applying updates.
    pub(crate) tt_recent_mutations: Arc<crate::runtime::txtime_index::TtRecentMutations>,
    /// User-registered aggregates (mnestic fork, provenance semirings R0b) —
    /// mirrors `fixed_rules`. In-memory, `Db`-scoped; consulted by the parser
    /// when a head aggregate is not a builtin. NOT consulted when parsing
    /// trigger scripts (custom aggregates in triggers are unsupported: a
    /// trigger is persisted CozoScript re-parsed on every write, while a
    /// factory is a process-scoped Rust closure that cannot persist — a
    /// fresh `Db` open would break every write to the relation. Permanent
    /// policy, recorded in R2: materialized OUTPUTS of custom aggregates
    /// persist fine; the operators themselves are registration-scoped).
    custom_aggrs: Arc<ShardedLock<BTreeMap<String, crate::data::aggr::RegisteredAggr>>>,
    custom_bounded_meets:
        Arc<ShardedLock<BTreeMap<String, crate::data::aggr::RegisteredBoundedMeet>>>,
    pub(crate) queries_count: Arc<AtomicU64>,
    pub(crate) running_queries: Arc<Mutex<BTreeMap<u64, RunningQueryHandle>>>,
    pub(crate) fixed_rules: Arc<ShardedLock<BTreeMap<String, Arc<Box<dyn FixedRule>>>>>,
    pub(crate) tokenizers: Arc<TokenizerCache>,
    #[cfg(not(target_arch = "wasm32"))]
    callback_count: Arc<AtomicU32>,
    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) event_callbacks: Arc<ShardedLock<EventCallbackRegistry>>,
    relation_locks: Arc<ShardedLock<BTreeMap<SmartString<LazyCompact>, Arc<RelationLock>>>>,
    // Writer transactions enter before relation/storage locks. Exclusive
    // relation operations drain this gate before acquiring relation guards,
    // so a dynamic transaction can finish without queuing behind its waiter.
    writer_admission: Arc<RelationLock>,
    /// Index relations currently being built off-lock (mnestic fork). The
    /// non-blocking HNSW build releases the relation write lock during the heavy
    /// build phase, so this set serialises concurrent builds of the *same* index
    /// (whose publication only becomes visible at the end) without re-blocking
    /// readers. Keyed by the index relation's full `base:idx` name.
    index_builds_in_progress: Arc<Mutex<BTreeSet<SmartString<LazyCompact>>>>,
    /// Cross-query cache of FTS corpus stats `(total_tokens, n_docs)` (mnestic
    /// fork, DEVELOPMENT.md Bet 1b avgdl), shared by `Arc` with each SessionTx.
    /// Entries describe committed postings and are keyed by index relation ID
    /// so same-name recreation cannot reuse old totals. Transactions retain
    /// local statistics and validate shared reuse against their snapshot's
    /// generation and active-writer fences. Cold or incompatible snapshots
    /// seed from their own posting scan; warm serialized work stays O(1).
    /// See `fts/stats.rs` and `docs/specs/fts-transaction-stats.md`.
    fts_doc_stats_cache: Arc<FtsStatsCache>,
    /// Persisted corpus totals, off unless enabled; see `fts/persist.rs`.
    pub(crate) fts_persist: Arc<crate::fts::persist::FtsPersist>,
    /// Per-Db coordinator for optional deferred HNSW maintenance (W4 / D6).
    pub(crate) hnsw_deferred: Arc<crate::runtime::hnsw::deferred::HnswDeferredState>,
    /// Owner of the background drain worker, shared by the user's handles
    /// only (see `HnswUpkeepLink`).
    pub(crate) hnsw_upkeep: Arc<crate::runtime::hnsw::deferred::HnswUpkeepLink>,
    /// Db-wide default per-query wall-clock budget in milliseconds (mnestic
    /// fork, query budget). `0` = unset. Set via
    /// [`Db::set_default_query_timeout`]; folded (via `min`) into every
    /// script's effective deadline alongside any per-call timeout and per-block
    /// `:timeout`. Anchored at script start, so it bounds the whole
    /// `run_script` call rather than each statement.
    default_query_timeout_ms: Arc<AtomicU64>,
    /// Db-wide default per-query memory budget in estimated bytes (mnestic
    /// fork, query memory budget; spec `docs/specs/memory-budget.md`). `0` =
    /// unset. Set via [`Db::set_default_query_mem_limit`]; folded (via `min`)
    /// into every block's effective limit alongside any per-call limit and
    /// per-block `:mem_limit`.
    default_query_mem_limit: Arc<AtomicU64>,
    /// Kill switch for the automatic factorized-count rewrite (mnestic fork,
    /// query factorization; `query/factorize.rs`). When `true`, an eligible
    /// single-clause `count()`-over-a-positive-join query is rewritten to
    /// Yannakakis-style counting sub-rules with a bit-identical answer. DEFAULT:
    /// `false` (opt-in) for this first release — a silently-wrong-count risk is
    /// not worth a default-on rewrite until it has soaked. To flip the default,
    /// change the `AtomicBool::new(false)` in [`Db::new`] to `true`.
    enable_factorize: Arc<AtomicBool>,
    enable_keyed_access: Arc<AtomicBool>,
    pub(crate) tt_index_builds: crate::runtime::txtime_index::SharedBuildRegistry,
    #[cfg(feature = "test-hooks")]
    tt_index_build_fence: Arc<Mutex<Option<Arc<dyn Fn(&str) + Send + Sync>>>>,
    /// Freshness substrate for cached graph projections (mnestic fork;
    /// `runtime/graph_projection.rs`, spec §3.3). Cloned into every
    /// `SessionTx`, which captures a watermark off it before its storage
    /// transaction pins and reports its dirty relations back at commit.
    pub(crate) graph_projections: Arc<ProjectionCache>,
    /// Bounded ring of recent structured query warnings (mnestic fork,
    /// `runtime/diagnostics.rs`): `(seq, warning)`, oldest dropped past
    /// [`WARNING_RING_CAP`]. Filled by `flush_warnings`, read by `::warnings`
    /// and [`Db::recent_warnings`].
    pub(crate) warnings: Arc<Mutex<VecDeque<(u64, QueryWarning)>>>,
    /// Monotone id for warnings, so consumers can track what they've seen.
    pub(crate) warning_seq: Arc<AtomicU64>,
    /// Test-only: make the next multi-transaction commit fail without attempting
    /// it (mnestic fork, 0.12.1). Commit failures are real but rare in
    /// production — an I/O error, a backend conflict — and there is no portable
    /// way to provoke one across `mem`/`sqlite`/`rocksdb`. The change-feed
    /// contract ("callbacks fire only for rows that committed") needs one, so
    /// this switch injects it. Set via [`Db::fail_next_commit_for_tests`].
    #[cfg(any(test, feature = "test-hooks"))]
    fail_next_commit: Arc<AtomicBool>,
}

impl<S> Debug for Db<S> {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        write!(f, "Db")
    }
}

/// RAII marker for an in-progress off-lock index build (mnestic fork): removes
/// the index name from the in-progress set on drop, covering every exit path
/// (success, error, or panic) so a failed build never wedges future ones.
struct IndexBuildGuard {
    set: Arc<Mutex<BTreeSet<SmartString<LazyCompact>>>>,
    name: SmartString<LazyCompact>,
}

impl Drop for IndexBuildGuard {
    fn drop(&mut self) {
        self.set.lock().unwrap().remove(&self.name);
    }
}

#[derive(Debug, Diagnostic, Error)]
#[error("Initialization of database failed")]
#[diagnostic(code(db::init))]
pub(crate) struct BadDbInit(#[help] pub(crate) String);

#[derive(Debug, Error, Diagnostic)]
#[error("Cannot import data into relation {0} as it is an index")]
#[diagnostic(code(tx::import_into_index))]
pub(crate) struct ImportIntoIndex(pub(crate) String);

#[derive(serde_derive::Serialize, serde_derive::Deserialize, Debug, Clone, Default)]
/// Rows in a relation, together with headers for the fields.
pub struct NamedRows {
    /// The headers
    pub headers: Vec<String>,
    /// The rows
    pub rows: Vec<Tuple>,
    /// Contains the next named rows, if exists
    pub next: Option<Box<NamedRows>>,
}

impl IntoIterator for NamedRows {
    type Item = Tuple;
    type IntoIter = std::vec::IntoIter<Self::Item>;

    fn into_iter(self) -> Self::IntoIter {
        self.rows.into_iter()
    }
}

impl NamedRows {
    /// create a named rows with the given headers and rows
    pub fn new(headers: Vec<String>, rows: Vec<Tuple>) -> Self {
        Self {
            headers,
            rows,
            next: None,
        }
    }

    /// If there are more named rows after the current one
    pub fn has_more(&self) -> bool {
        self.next.is_some()
    }

    /// convert a chain of named rows to individual named rows
    pub fn flatten(self) -> Vec<Self> {
        let mut collected = vec![];
        let mut current = self;
        loop {
            let nxt = current.next.take();
            collected.push(current);
            if let Some(n) = nxt {
                current = *n;
            } else {
                break;
            }
        }
        collected
    }

    /// Convert to a JSON object
    pub fn into_json(self) -> JsonValue {
        let nxt = match self.next {
            None => json!(null),
            Some(more) => more.into_json(),
        };
        let rows = self
            .rows
            .into_iter()
            .map(|row| row.into_iter().map(JsonValue::from).collect::<JsonValue>())
            .collect::<JsonValue>();
        json!({
            "headers": self.headers,
            "rows": rows,
            "next": nxt,
        })
    }
    /// Make named rows from JSON
    pub fn from_json(value: &JsonValue) -> Result<Self> {
        let headers = value
            .get("headers")
            .ok_or_else(|| miette!("NamedRows requires 'headers' field"))?;
        let headers = headers
            .as_array()
            .ok_or_else(|| miette!("'headers' field must be an array"))?;
        let headers = headers
            .iter()
            .map(|h| -> Result<String> {
                let h = h
                    .as_str()
                    .ok_or_else(|| miette!("'headers' field must be an array of strings"))?;
                Ok(h.to_string())
            })
            .try_collect()?;
        let rows = value
            .get("rows")
            .ok_or_else(|| miette!("NamedRows requires 'rows' field"))?;
        let rows = rows
            .as_array()
            .ok_or_else(|| miette!("'rows' field must be an array"))?;
        let rows = rows
            .iter()
            .map(|row| -> Result<Vec<DataValue>> {
                let row = row
                    .as_array()
                    .ok_or_else(|| miette!("'rows' field must be an array of arrays"))?;
                Ok(row.iter().map(DataValue::from).collect_vec())
            })
            .try_collect()?;
        Ok(Self {
            headers,
            rows,
            next: None,
        })
    }

    /// Create a query and parameters to apply an operation (insert, put, delete, rm) to a stored
    /// relation with the named rows.
    pub fn into_payload(self, relation: &str, op: &str) -> Payload {
        let cols_str = self.headers.join(", ");
        let query = format!("?[{cols_str}] <- $data :{op} {relation} {{ {cols_str} }}");
        let data = DataValue::List(self.rows.into_iter().map(DataValue::List).collect());
        (query, [("data".to_string(), data)].into())
    }
}

const STATUS_STR: &str = "status";
const OK_STR: &str = "OK";
/// Bound on the structured-warnings ring (mnestic fork, diagnostics); oldest
/// entries drop first. `seq` stays monotone, so consumers can detect loss.
const WARNING_RING_CAP: usize = 256;

/// The query and parameters.
pub type Payload = (String, BTreeMap<String, DataValue>);

/// Commands to be sent to a multi-transaction
#[derive(Eq, PartialEq, Debug)]
pub enum TransactionPayload {
    /// Commit the current transaction
    Commit,
    /// Abort the current transaction
    Abort,
    /// Run a query inside the transaction
    Query(Payload),
}

fn check_tt_trigger_target(
    tx: &SessionTx<'_>,
    source_relation: &str,
    program: &InputProgram,
) -> Result<()> {
    if let Some((target_meta, op, _)) = &program.out_opts.store_relation {
        let target_name = target_meta.name.name.as_str();
        let creates_txtime = matches!(op, RelationOp::Create)
            && target_meta
                .metadata
                .keys
                .iter()
                .any(|c| matches!(c.typing.coltype, crate::data::relation::ColType::TxTime));
        let writes_existing_txtime = target_name == source_relation
            || tx
                .get_relation(target_name, false)
                .is_ok_and(|h| h.has_txtime());
        if creates_txtime || writes_existing_txtime {
            bail!(crate::runtime::txtime_index::TxTimeTriggerNestedWrite(
                source_relation.to_string()
            ));
        }
    }
    Ok(())
}

impl<'s, S: Storage<'s>> crate::runtime::transact::TtTriggerExecutor<'s> for Db<S> {
    fn run_tt_trigger(
        &'s self,
        tx: &mut SessionTx<'_>,
        source_relation: &str,
        trigger: &str,
        kv_bindings: Vec<Symbol>,
        k_bindings: Option<Vec<Symbol>>,
        new_tuples: Vec<DataValue>,
        old_tuples: Vec<DataValue>,
    ) -> Result<Vec<(Vec<u8>, Vec<u8>)>> {
        let cur_vld = current_validity();
        let mut program = parse_script(
            trigger,
            &Default::default(),
            &self.fixed_rules.read().unwrap(),
            crate::data::aggr::CustomAggrRegistries {
                meet: &Default::default(),
                bounded: &Default::default(),
            },
            cur_vld,
        )?
        .get_single_program()?;
        // Fail closed before execution so 0-row :put/:rm, no-diff :reconcile,
        // and :create of a TxTime relation are rejected even when pending_tt_writes
        // stays empty.
        check_tt_trigger_target(tx, source_relation, &program)?;
        let new_bindings = k_bindings.unwrap_or_else(|| kv_bindings.clone());
        crate::query::stored::make_const_rule(&mut program, "_new", new_bindings, new_tuples);
        crate::query::stored::make_const_rule(&mut program, "_old", kv_bindings, old_tuples);
        // TxTime triggers run inside `tt_commit_lock` and do not dispatch
        // event callbacks on derived target relations.
        let callback_targets = BTreeSet::new();
        let mut callback_collector = CallbackCollector::default();
        let (_, cleanups) = self
            .run_query(
                tx,
                program,
                cur_vld,
                &callback_targets,
                &mut callback_collector,
                false,
            )
            .map_err(|err| {
                if err.source_code().is_some() {
                    err
                } else {
                    err.with_source_code(format!("{trigger} "))
                }
            })?;
        Ok(cleanups)
    }
}

#[cfg(not(target_arch = "wasm32"))]
impl<S> Db<S>
where
    S: for<'a> Storage<'a> + 'static,
{
    /// Let automatic deferred-HNSW upkeep run on a background worker (one
    /// per `Db`, started the first time an index wants draining). Called by
    /// the `new_cozo_*` constructors. The worker gets its own `Db` clone with
    /// an inert upkeep link, so it never keeps the user's handles alive; the
    /// last user handle's drop stops and joins it.
    pub(crate) fn enable_background_hnsw_upkeep(&self) {
        let mut worker_db = self.clone();
        worker_db.hnsw_upkeep = Arc::new(crate::runtime::hnsw::deferred::HnswUpkeepLink::new(
            self.hnsw_deferred.clone(),
        ));
        self.hnsw_upkeep.install(Box::new(move || {
            let db = worker_db.clone();
            std::thread::Builder::new()
                .name("mnestic-hnsw-drain".to_string())
                .spawn(move || db.run_hnsw_upkeep_worker())
        }));
    }

    fn run_hnsw_upkeep_worker(&self) {
        let state = self.hnsw_deferred.clone();
        while state.wait_for_work() {
            let wanted = state.take_wanted();
            if !wanted.is_empty() {
                self.drain_wanted_hnsw_indexes(&wanted, &|| state.stopping() || state.is_manual());
            }
        }
    }
}

impl<'s, S: Storage<'s>> Db<S> {
    /// Create a new database object with the given storage.
    /// You must call [`initialize`](Self::initialize) immediately after creation.
    /// Due to lifetime restrictions we are not able to call that for you automatically.
    pub fn new(storage: S) -> Result<Self> {
        let hnsw_deferred: Arc<crate::runtime::hnsw::deferred::HnswDeferredState> =
            Default::default();
        let ret = Self {
            db: storage,
            temp_db: Default::default(),
            relation_store_id: Default::default(),
            tt_clock: Default::default(),
            tt_commit_lock: Default::default(),
            tt_commit_queue: Default::default(),
            tt_recent_mutations: Default::default(),
            custom_aggrs: Default::default(),
            custom_bounded_meets: Default::default(),
            queries_count: Default::default(),
            running_queries: Default::default(),
            fixed_rules: Arc::new(ShardedLock::new(DEFAULT_FIXED_RULES.clone())),
            tokenizers: Arc::new(Default::default()),
            #[cfg(not(target_arch = "wasm32"))]
            callback_count: Default::default(),
            // callback_receiver: Arc::new(receiver),
            #[cfg(not(target_arch = "wasm32"))]
            event_callbacks: Default::default(),
            relation_locks: Default::default(),
            writer_admission: Default::default(),
            index_builds_in_progress: Default::default(),
            fts_doc_stats_cache: Default::default(),
            fts_persist: Default::default(),
            hnsw_upkeep: Arc::new(crate::runtime::hnsw::deferred::HnswUpkeepLink::new(
                hnsw_deferred.clone(),
            )),
            hnsw_deferred,
            default_query_timeout_ms: Default::default(),
            default_query_mem_limit: Default::default(),
            // DEFAULT for the automatic factorized-count rewrite: ON as of
            // 0.13.1, after the nightly planner-guard soak. Flip this one line
            // to `AtomicBool::new(false)` to make the rewrite opt-in again.
            enable_factorize: Arc::new(AtomicBool::new(true)),
            enable_keyed_access: Arc::new(AtomicBool::new(true)),
            tt_index_builds: Default::default(),
            #[cfg(feature = "test-hooks")]
            tt_index_build_fence: Default::default(),
            graph_projections: Default::default(),
            warnings: Default::default(),
            warning_seq: Default::default(),
            #[cfg(any(test, feature = "test-hooks"))]
            fail_next_commit: Arc::new(AtomicBool::new(false)),
        };
        Ok(ret)
    }

    /// Must be called after creation of the database to initialize the runtime state.
    pub fn initialize(&'s self) -> Result<()> {
        self.load_last_ids()?;
        Ok(())
    }

    /// Run a multi-transaction. A command should be sent to `payloads`, and the result should be
    /// retrieved from `results`. A transaction ends when it receives a `Commit` or `Abort`,
    /// or when a query is not successful. After a transaction ends, sending / receiving from
    /// the channels will fail.
    ///
    /// Write transactions _may_ block other reads, but we guarantee that this does not happen
    /// for the RocksDB backend.
    pub fn run_multi_transaction(
        &'s self,
        is_write: bool,
        payloads: Receiver<TransactionPayload>,
        results: Sender<Result<NamedRows>>,
    ) {
        let mut admission_pinned = !self.db.supports_concurrent_writers();
        let mut writer_admission = match self.admit_writer(is_write && admission_pinned, &Poison::default()) {
            Ok(guard) => guard,
            Err(error) => { let _ = results.send(Err(error)); return; }
        };
        let tx = if is_write {
            self.transact_write()
        } else {
            self.transact()
        };
        let mut cleanups: Vec<(Vec<u8>, Vec<u8>)> = vec![];
        let mut tx = match tx {
            Ok(tx) => tx,
            Err(err) => {
                let _ = results.send(Err(err));
                return;
            }
        };

        let ts = current_validity();
        let callback_targets = self.current_callback_targets();
        let mut callback_collector = BTreeMap::new();
        let mut write_locks = BTreeMap::new();

        for payload in payloads {
            match payload {
                TransactionPayload::Commit => {
                    if is_write && writer_admission.is_none() {
                        match self.admit_writer(true, &Poison::default()) {
                            Ok(guard) => writer_admission = guard,
                            Err(error) => { let _ = results.send(Err(error)); break; }
                        }
                    }
                    for (lower, upper) in cleanups {
                        if let Err(err) = tx.store_tx.del_range_from_persisted(&lower, &upper) {
                            eprintln!("{err:?}")
                        }
                    }

                    // mnestic fork (0.12.1): dispatch the change feed only when
                    // the commit actually succeeded. This used to call
                    // `send_callbacks` unconditionally after the commit, so a
                    // failed commit still published `Put`/`Rm` events for rows
                    // that were never durable — and anything syncing off the feed
                    // (a search mirror, an audit log, a cache) would silently
                    // diverge from the database. `register_callback`'s own
                    // contract says "when the requested relation are
                    // *successfully committed*", and the single-statement path
                    // (`execute_single`) has always got this right by committing
                    // with `?` before it dispatches. The `Abort` arm below is
                    // likewise correct — it breaks without dispatching.
                    let commit_result = self
                        .commit_tx_with_test_hook(&mut tx)
                        .map_err(|e| tx.classify_failure(e));
                    let committed = commit_result.is_ok();
                    drop(tx);
                    drop(writer_admission);
                    let _ = results.send(commit_result.map(|_| NamedRows::default()));
                    #[cfg(not(target_arch = "wasm32"))]
                    if committed && !callback_collector.is_empty() {
                        self.send_callbacks(callback_collector)
                    }
                    if committed {
                        self.maintain_hnsw_pending();
                    }

                    break;
                }
                TransactionPayload::Abort => {
                    // Release PENDING slot reservations before replying, so
                    // the caller sees the counter as of the abort.
                    tx.rollback_hnsw_deferred_state();
                    let _ = results.send(Ok(NamedRows::default()));
                    break;
                }
                TransactionPayload::Query((script, params)) => {
                    let p = match parse_script(
                        &script,
                        &params,
                        &self.fixed_rules.read().unwrap(),
                        crate::data::aggr::CustomAggrRegistries {
                            meet: &self.custom_aggrs.read().unwrap(),
                            bounded: &self.custom_bounded_meets.read().unwrap(),
                        },
                        ts,
                    ) {
                        Ok(p) => p,
                        Err(err) => {
                            if results.send(Err(err)).is_err() {
                                break;
                            } else {
                                continue;
                            }
                        }
                    };

                    let p = match p.get_single_program() {
                        Ok(p) => p,
                        Err(err) => {
                            if results.send(Err(err)).is_err() {
                                break;
                            } else {
                                continue;
                            }
                        }
                    };
                    let write_lock_name = p.needs_write_lock();
                    if !is_write && write_lock_name.is_some() {
                        if results
                            .send(Err(miette!(
                                "write lock required for read-only transaction"
                            )))
                            .is_err()
                        {
                            break;
                        } else {
                            continue;
                        }
                    }
                    if is_write && writer_admission.is_none() {
                        match self.admit_writer(true, &Poison::default()) {
                            Ok(guard) => writer_admission = guard,
                            Err(error) => { let _ = results.send(Err(error)); break; }
                        }
                    }
                    admission_pinned |= !Self::statement_has_no_native_locks(&tx, &p);
                    if let Some(write_lock_name) = write_lock_name {
                        match write_locks.entry(write_lock_name) {
                            Entry::Vacant(e) => {
                                let lock = self
                                    .obtain_relation_locks(iter::once(e.key()))
                                    .pop()
                                    .unwrap();
                                e.insert(lock);
                            }
                            Entry::Occupied(_) => {}
                        }
                    }

                    let res = self.execute_single_program(
                        p,
                        &mut tx,
                        &mut cleanups,
                        ts,
                        &callback_targets,
                        &mut callback_collector,
                    );
                    if !admission_pinned { drop(writer_admission.take()); }
                    let res = res.map_err(|e| tx.classify_failure(e));
                    if results.send(res).is_err() {
                        break;
                    }
                }
            }
        }
    }

    /// This returns the set of fixed rule implementations for this specific backend.
    pub fn get_fixed_rules(&'s self) -> BTreeMap<String, Arc<Box<dyn FixedRule>>> {
        return self.fixed_rules.read().unwrap().clone();
    }

    /// Snapshot of the registered custom aggregates (mnestic fork, R0b).
    pub fn get_custom_aggrs(&'s self) -> BTreeMap<String, crate::data::aggr::RegisteredAggr> {
        self.custom_aggrs.read().unwrap().clone()
    }

    /// Snapshot of the registered dominance bounded-meet aggregates
    /// (mnestic fork, spec `docs/specs/antichain-bounded-meet.md`).
    pub fn get_custom_bounded_meets(
        &'s self,
    ) -> BTreeMap<String, crate::data::aggr::RegisteredBoundedMeet> {
        self.custom_bounded_meets.read().unwrap().clone()
    }

    /// Run the CozoScript passed in. The `params` argument is a map of parameters.
    pub fn run_script(
        &'s self,
        payload: &str,
        params: BTreeMap<String, DataValue>,
        mutability: ScriptMutability,
    ) -> Result<NamedRows> {
        self.run_script_with_options(payload, params, mutability, ScriptRunOptions::default())
    }

    /// Run the CozoScript passed in with per-call [`ScriptRunOptions`] (mnestic
    /// fork, query budget). Currently the only option is a per-call wall-clock
    /// `timeout` (seconds). The effective budget for each statement is the
    /// minimum of that timeout, any per-block `:timeout` option, and the Db
    /// default ([`Db::set_default_query_timeout`]) — a `:timeout` can only
    /// tighten the budget, never extend past the per-call or Db-default guard.
    /// The per-call timeout is a single whole-script deadline (a multi-statement
    /// script does not get the budget afresh per statement); triggers fired by
    /// the script inherit it. A budget expiry aborts before any commit, so a
    /// killed mutable script leaves no partial writes.
    pub fn run_script_with_options(
        &'s self,
        payload: &str,
        params: BTreeMap<String, DataValue>,
        mutability: ScriptMutability,
        options: ScriptRunOptions,
    ) -> Result<NamedRows> {
        let cur_vld = current_validity();
        let parsed = parse_script(
            payload,
            &params,
            &self.get_fixed_rules(),
            crate::data::aggr::CustomAggrRegistries {
                meet: &self.get_custom_aggrs(),
                bounded: &self.get_custom_bounded_meets(),
            },
            cur_vld,
        );
        let script = match parsed {
            Ok(script) => script,
            Err(error) => {
                // Keep diagnostics emitted before a parse/AST error with
                // this Db, not the next caller on the same thread.
                self.flush_warnings();
                return Err(error);
            }
        };
        self.run_script_ast_inner(
            script,
            cur_vld,
            mutability,
            options.timeout,
            options.mem_limit,
        )
    }

    /// One-call hybrid retrieval (mnestic fork addition): HNSW + FTS (+ optional
    /// traversal) recall fused with Reciprocal Rank Fusion, optionally
    /// diversified with Maximal Marginal Relevance. Read-only. See
    /// [`crate::HybridSearch`].
    pub fn hybrid_search(&'s self, q: &crate::runtime::hybrid::HybridSearch) -> Result<NamedRows> {
        let native = crate::runtime::hybrid::execute_hybrid_native(self, q);
        self.maintain_fts_stats();
        self.maintain_hnsw_pending();
        if let Some(rows) = native? {
            return Ok(rows);
        }
        let (script, params) = crate::runtime::hybrid::build_hybrid_query(q)?;
        self.run_script(&script, params, ScriptMutability::Immutable)
    }

    /// Build the CozoScript that [`Db::hybrid_search`] would run, without
    /// executing it. See [`crate::HybridSearch`].
    pub fn hybrid_search_script(
        &'s self,
        q: &crate::runtime::hybrid::HybridSearch,
    ) -> Result<String> {
        Ok(crate::runtime::hybrid::build_hybrid_query(q)?.0)
    }

    /// Run the CozoScript passed in. The `params` argument is a map of parameters.
    pub fn run_script_read_only(
        &'s self,
        payload: &str,
        params: BTreeMap<String, DataValue>,
    ) -> Result<NamedRows> {
        self.run_script(payload, params, ScriptMutability::Immutable)
    }

    /// Run the AST CozoScript passed in.
    pub fn run_script_ast(
        &'s self,
        payload: CozoScript,
        cur_vld: ValidityTs,
        mutability: ScriptMutability,
    ) -> Result<NamedRows> {
        self.run_script_ast_inner(payload, cur_vld, mutability, None, None)
    }

    /// Dispatch a parsed script, computing the whole-script wall-clock deadline
    /// (mnestic fork, query budget) from the optional per-call timeout and the
    /// Db default, anchored at this call's start, and threading it onto the
    /// script's transaction. Sys ops (`::…`) carry no budget.
    fn run_script_ast_inner(
        &'s self,
        payload: CozoScript,
        cur_vld: ValidityTs,
        mutability: ScriptMutability,
        call_timeout: Option<f64>,
        call_mem_limit: Option<usize>,
    ) -> Result<NamedRows> {
        let read_only = mutability == ScriptMutability::Immutable;
        let outer_deadline = self.effective_outer_deadline(call_timeout);
        let outer_mem_limit = self.effective_outer_mem_limit(call_mem_limit);
        let res = match payload {
            CozoScript::Single(p) => {
                self.execute_single(cur_vld, p, read_only, outer_deadline, outer_mem_limit)
            }
            CozoScript::Imperative(ps) => {
                self.execute_imperative(cur_vld, &ps, read_only, outer_deadline, outer_mem_limit)
            }
            // System ops pin no shared reads across writers; only storage
            // conflict statuses are retryable there (mnestic fork).
            CozoScript::Sys(op) => self
                .run_sys_op(op, read_only, outer_deadline, outer_mem_limit)
                .map_err(|e| crate::runtime::conflict::classify(e, false)),
        };
        // Structured diagnostics (mnestic fork): move whatever this script
        // emitted into the Db ring, on success AND on error — a failed query's
        // warnings are still evidence.
        self.flush_warnings();
        // The script's transaction has ended; do any persisted-totals upkeep
        // it asked for.
        self.maintain_fts_stats();
        self.maintain_hnsw_pending();
        res
    }

    /// Drain the current thread's emitted [`QueryWarning`]s into the bounded
    /// per-`Db` ring (mnestic fork, `runtime/diagnostics.rs`). Called at the
    /// end of every script run and after the import paths' stranded-index
    /// checks; anything left in the thread-local sink between those points is
    /// simply carried to the next flush on that thread.
    pub(crate) fn flush_warnings(&self) {
        let drained = crate::runtime::diagnostics::drain();
        if drained.is_empty() {
            return;
        }
        let mut ring = self.warnings.lock().unwrap();
        for w in drained {
            let seq = self.warning_seq.fetch_add(1, Ordering::Relaxed);
            ring.push_back((seq, w));
            while ring.len() > WARNING_RING_CAP {
                ring.pop_front();
            }
        }
    }

    /// Record one warning straight into the ring. For checks that run outside
    /// a script (at open), where no later flush on the same thread is certain.
    pub(crate) fn record_warning(&self, warning: QueryWarning) {
        let mut ring = self.warnings.lock().unwrap();
        let seq = self.warning_seq.fetch_add(1, Ordering::Relaxed);
        ring.push_back((seq, warning));
        while ring.len() > WARNING_RING_CAP {
            ring.pop_front();
        }
    }

    /// Snapshot of the recent structured warnings ring, oldest first, as
    /// `(seq, warning)` — the Rust-side twin of the `::warnings` sysop
    /// (mnestic fork). `seq` is monotone per `Db`, so callers can remember the
    /// last seen id and act only on what's new.
    pub fn recent_warnings(&self) -> Vec<(u64, QueryWarning)> {
        self.warnings.lock().unwrap().iter().cloned().collect()
    }

    /// Diagnostics do not need a storage transaction. In particular, a
    /// warning read must not wait for the transaction being inspected to end.
    fn list_warnings(&self, clear: bool) -> Result<NamedRows> {
        // Structured diagnostics (mnestic fork): list — or with
        // `clear`, empty — the Db's recent-warnings ring. Read-only
        // safe in both forms: the ring is diagnostics state, not data.
        if clear {
            self.warnings.lock().unwrap().clear();
            return Ok(NamedRows::new(
                vec![STATUS_STR.to_string()],
                vec![vec![DataValue::from(OK_STR)]],
            ));
        }
        let rows = self
            .recent_warnings()
            .into_iter()
            .map(|(seq, w)| {
                vec![
                    DataValue::from(seq as i64),
                    DataValue::from(w.code),
                    DataValue::from(w.message.as_str()),
                    DataValue::from(w.hint.as_str()),
                ]
            })
            .collect_vec();
        Ok(NamedRows::new(
            vec![
                "seq".to_string(),
                "code".to_string(),
                "message".to_string(),
                "hint".to_string(),
            ],
            rows,
        ))
    }

    /// Compute the whole-script deadline from the per-call timeout and the Db
    /// default (mnestic fork, query budget), both anchored at one clock reading.
    /// Returns the earliest (`min`) of whichever are set; `None` if neither is
    /// set, if the budget overflows `Instant`, or if the target has no monotonic
    /// clock (wasm).
    pub(crate) fn effective_outer_deadline(&self, call_timeout: Option<f64>) -> Option<Instant> {
        let start = budget_now()?;
        let mut deadline = call_timeout.and_then(|secs| deadline_from_secs(start, secs));
        let default_ms = self.default_query_timeout_ms.load(Ordering::Relaxed);
        if default_ms > 0 {
            if let Some(d) = start.checked_add(Duration::from_millis(default_ms)) {
                deadline = Some(deadline.map_or(d, |existing| existing.min(d)));
            }
        }
        deadline
    }

    /// The whole-script memory budget from the per-call option and the Db
    /// default (mnestic fork, query memory budget): the minimum of whichever
    /// are set, `None` if neither is.
    fn effective_outer_mem_limit(&self, call_limit: Option<usize>) -> Option<usize> {
        let default = {
            let v = self.default_query_mem_limit.load(Ordering::Relaxed);
            if v == 0 {
                None
            } else {
                Some(v as usize)
            }
        };
        match (call_limit, default) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) fn governed_limits(
        &self,
        mut options: crate::GovernedTransactionOptions,
    ) -> crate::GovernedTransactionOptions {
        if let Some(default) = self.effective_outer_deadline(None) {
            options.deadline = options.deadline.min(default);
        }
        options.mem_limit = self.effective_outer_mem_limit(options.mem_limit);
        options
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) fn run_governed_transaction(
        &'s self,
        worker: &crate::GovernedTransactionWorker,
    ) -> Result<()> {
        worker.poison.check()?;
        let mut admission_pinned = !self.db.supports_concurrent_writers();
        let mut writer_admission = self.admit_writer(worker.write && admission_pinned, &worker.poison)?;
        let mut tx = if worker.write {
            self.transact_write()?
        } else {
            self.transact()?
        };
        tx.script_deadline = Some(worker.options.deadline);
        tx.script_mem_limit = worker.options.mem_limit;
        tx.script_cancellation = Some(worker.poison.flag.clone());
        let ts = current_validity();
        let callback_targets = self.current_callback_targets();
        let mut callback_collector = BTreeMap::new();
        let mut cleanups: Vec<(Vec<u8>, Vec<u8>)> = vec![];

        loop {
            match worker.next()? {
                TransactionPayload::Abort => {
                    drop(tx);
                    return worker.reply(NamedRows::default());
                }
                TransactionPayload::Commit => {
                    if worker.write && writer_admission.is_none() {
                        writer_admission = self.admit_writer(true, &worker.poison)?;
                    }
                    for (lower, upper) in cleanups {
                        worker.poison.check()?;
                        tx.store_tx.del_range_from_persisted(&lower, &upper)?;
                    }
                    worker.poison.check()?;
                    self.commit_tx_with_test_hook(&mut tx)
                        .map_err(|e| tx.classify_failure(e))?;
                    drop(tx);
                    drop(writer_admission);
                    // The commit already succeeded. Its success is independent
                    // of caller disconnect or change-feed backpressure.
                    let reply = worker.reply(NamedRows::default());
                    self.send_callbacks_until(callback_collector, worker.options.deadline);
                    self.flush_warnings();
                    self.maintain_hnsw_pending();
                    return reply;
                }
                TransactionPayload::Query((script, params)) => {
                    let result = (|| {
                        let mut p = parse_script(
                            &script,
                            &params,
                            &self.fixed_rules.read().unwrap(),
                            crate::data::aggr::CustomAggrRegistries {
                                meet: &self.custom_aggrs.read().unwrap(),
                                bounded: &self.custom_bounded_meets.read().unwrap(),
                            },
                            ts,
                        )?
                        .get_single_program()?;
                        let lock_name = p.needs_write_lock();
                        ensure!(
                            worker.write || lock_name.is_none(),
                            "write lock required for read-only transaction"
                        );
                        if worker.write && writer_admission.is_none() {
                            writer_admission = self.admit_writer(true, &worker.poison)?;
                        }
                        admission_pinned |= !Self::statement_has_no_native_locks(&tx, &p);
                        let locks = self.obtain_relation_locks(lock_name.iter());
                        let _guard = if let Some(lock) = locks.first() {
                            Some(lock.read_with_poison(&worker.poison)?)
                        } else {
                            None
                        };
                        worker.poison.check()?;
                        let sleep = p.out_opts.sleep.take();
                        let block_deadline = p
                            .out_opts
                            .timeout
                            .and_then(|seconds| deadline_from_secs(Instant::now(), seconds));
                        let rows = self.execute_single_program(
                            p,
                            &mut tx,
                            &mut cleanups,
                            ts,
                            &callback_targets,
                            &mut callback_collector,
                        )?;
                        if let Some(seconds) = sleep {
                            worker.sleep(
                                Duration::from_micros((seconds * 1_000_000.) as u64),
                                block_deadline,
                            )?;
                        }
                        worker.poison.check()?;
                        Ok(rows)
                    })();
                    if !admission_pinned { drop(writer_admission.take()); }
                    let result = result.map_err(|e| tx.classify_failure(e));
                    // Includes parse/compile/evaluation failures. Any error
                    // exits this worker and drops all uncommitted writes.
                    self.flush_warnings();
                    worker.reply(result?)?;
                }
            }
        }
    }

    /// Commit a write transaction through the shared `test-hooks` failure seam
    /// (mnestic fork). The injected failure returns before the storage commit
    /// is attempted, leaving the same rolled-back state as a genuine commit
    /// failure. Multi-transactions and feature-gated bulk import both use this
    /// boundary so their atomicity contracts can be tested directly.
    pub(crate) fn commit_tx_with_test_hook(&'s self, tx: &mut SessionTx<'_>) -> Result<()> {
        #[cfg(any(test, feature = "test-hooks"))]
        if self.fail_next_commit.swap(false, Ordering::SeqCst) {
            miette::bail!("injected commit failure (test-hooks)");
        }
        tx.commit_tx()
    }

    /// Test-only: make the next multi-transaction commit fail (mnestic fork,
    /// 0.12.1). One-shot — it clears itself when it fires.
    ///
    /// This is **not** a supported API: it is compiled only under the internal
    /// `test-hooks` feature. It exists because the change-feed contract
    /// ("subscribers receive events only for rows that actually committed")
    /// cannot otherwise be tested — a real commit failure needs an I/O error or
    /// a backend-specific conflict, and there is no portable way to provoke one
    /// across `mem` / `sqlite` / `rocksdb`.
    #[cfg(feature = "test-hooks")]
    #[doc(hidden)]
    pub fn fail_next_commit_for_tests(&self) {
        self.fail_next_commit.store(true, Ordering::SeqCst);
    }

    /// Set a Db-wide default per-query wall-clock budget in seconds (mnestic
    /// fork, query budget). `None` (or a non-positive value) disables it. The
    /// default is folded (via `min`) into every subsequent script's effective
    /// deadline, so a per-block `:timeout` or a per-call timeout can only
    /// tighten it, never extend past it. Anchored at each `run_script` call's
    /// start, so it bounds the whole call rather than each statement.
    pub fn set_default_query_timeout(&self, secs: Option<f64>) {
        let ms = match secs {
            Some(s) if s > 0.0 => (s * 1000.0) as u64,
            _ => 0,
        };
        self.default_query_timeout_ms.store(ms, Ordering::Relaxed);
    }

    /// Set (or clear, with `None`/`Some(0)`) the Db-wide default per-query
    /// memory budget in estimated bytes (mnestic fork, query memory budget;
    /// spec `docs/specs/memory-budget.md`). Folded via `min` into every
    /// block's effective limit; a block's `:mem_limit` or a per-call option
    /// can only tighten it further.
    pub fn set_default_query_mem_limit(&self, bytes: Option<usize>) {
        let v = bytes.unwrap_or(0) as u64;
        self.default_query_mem_limit.store(v, Ordering::Relaxed);
    }

    /// Install a test fence after snapshot registration or detached backfill.
    /// The non-blocking HNSW build also calls it, with no lock held, at
    /// `hnsw_before_snapshot` (before the bulk-build snapshot) and
    /// `hnsw_before_reconcile` (after the bulk graph is ingested, before the
    /// Phase-D reconcile and publication).
    #[cfg(feature = "test-hooks")]
    pub fn set_tt_index_build_fence_for_tests(&self, fence: Option<Arc<dyn Fn(&str) + Send + Sync>>) {
        *self.tt_index_build_fence.lock().unwrap() = fence;
    }

    #[cfg(feature = "test-hooks")]
    pub(crate) fn run_tt_index_build_fence(&self, stage: &str) {
        let fence = self.tt_index_build_fence.lock().unwrap().clone();
        if let Some(fence) = fence { fence(stage); }
    }

    /// Bound the touched-key log in overflow tests.
    #[cfg(feature = "test-hooks")]
    pub fn set_tt_index_build_key_limit_for_tests(&self, limit: usize) {
        self.tt_index_builds.lock().unwrap().key_limit = limit;
    }

    /// Toggle keyed-access optimizations for differential tests.
    /// Existing equality pushdown remains enabled in both modes.
    #[cfg(feature = "test-hooks")]
    pub fn set_keyed_access_for_tests(&self, enabled: bool) {
        self.enable_keyed_access.store(enabled, Ordering::Relaxed);
    }

    /// Enable or disable the automatic factorized-count rewrite (mnestic fork,
    /// query factorization; `query/factorize.rs`). The kill switch is a Db-wide
    /// toggle, **default ON since 0.13.1**. When on, an eligible single-clause
    /// `count()`-over-a-positive-join is rewritten to Yannakakis-style counting
    /// sub-rules whose answer is bit-identical to the naive enumeration; every
    /// query the conservative trigger declines is evaluated exactly as before.
    pub fn set_query_factorization(&self, enabled: bool) {
        self.enable_factorize.store(enabled, Ordering::Relaxed);
    }

    /// Whether the automatic factorized-count rewrite is currently enabled
    /// (mnestic fork, query factorization).
    pub fn query_factorization(&self) -> bool {
        self.enable_factorize.load(Ordering::Relaxed)
    }

    /// Seed persisted BM25 totals for every full-text index whose records are
    /// missing or invalid (mnestic fork; see `fts/persist.rs`). Each index is
    /// scanned once in a read-only transaction; a short write transaction
    /// then installs the base and deletes the delta records the scan already
    /// includes. Writers are not paused. Returns the number of indexes seeded.
    /// A no-op returning 0 when persisted totals are not enabled.
    pub fn seed_fts_stats(&'s self) -> Result<usize> {
        let Some(epoch) = self.fts_persist.epoch() else {
            return Ok(0);
        };
        let mut seeded = 0;
        for idx in self.fts_indexes()? {
            if self.seed_fts_index(&idx, epoch, false)? {
                seeded += 1;
            }
        }
        Ok(seeded)
    }

    fn fts_indexes(&'s self) -> Result<Vec<crate::runtime::relation::RelationHandle>> {
        let tx = self.transact()?;
        crate::fts::persist::list_fts_indexes(&tx)
    }

    /// Seed one index: a scan in a read-only snapshot, then a write
    /// transaction that installs the base if no other seed or fold changed it.
    /// Without `force`, an index whose records are already usable is skipped.
    fn seed_fts_index(
        &'s self,
        idx: &crate::runtime::relation::RelationHandle,
        epoch: u64,
        force: bool,
    ) -> Result<bool> {
        for _attempt in 0..3 {
            let plan = {
                let tx = self.transact()?;
                if !force && tx.persisted_fts_doc_stats(idx)?.is_some() {
                    return Ok(false);
                }
                crate::fts::persist::plan_seed(&tx, idx, epoch)?
            };
            // A conflict on the base record means another seed or fold won
            // the race; take a fresh plan.
            let mut tx = self.transact_write()?;
            if matches!(
                crate::fts::persist::apply_seed(&mut tx, idx, epoch, plan),
                Ok(true)
            ) && tx.commit_tx().is_ok()
            {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Fold delta records into the base for every seeded full-text index that
    /// holds at least `min_deltas` of them (mnestic fork; see
    /// `fts/persist.rs`). Reading the totals costs one range read over the
    /// base and the unfolded deltas, so folding keeps that read short. The
    /// sum is taken in a read-only snapshot; a short write transaction then
    /// rewrites the base and deletes exactly the deltas it summed. Deltas
    /// committed in between stay and still count. Writers are not paused.
    ///
    /// The engine also folds by itself after scripts (see
    /// [`Db::set_fts_stats_upkeep`]); calling this periodically moves that
    /// work off the request path. A fold that loses a race with another fold
    /// or a seed is skipped, not retried. Returns the number of indexes
    /// folded; 0 when persisted totals are not enabled.
    pub fn fold_fts_stats(&'s self, min_deltas: usize) -> Result<usize> {
        let Some(epoch) = self.fts_persist.epoch() else {
            return Ok(0);
        };
        let mut folded = 0;
        for idx in self.fts_indexes()? {
            if self.fold_fts_index(&idx, epoch, min_deltas)? {
                folded += 1;
            }
        }
        Ok(folded)
    }

    /// Fold one index if it holds at least `min_deltas` deltas. `false` when
    /// there was nothing to fold or a concurrent fold or seed won the race.
    fn fold_fts_index(
        &'s self,
        idx: &crate::runtime::relation::RelationHandle,
        epoch: u64,
        min_deltas: usize,
    ) -> Result<bool> {
        let plan = {
            let tx = self.transact()?;
            crate::fts::persist::plan_fold(&tx, idx, epoch, min_deltas.max(1))?
        };
        let Some(plan) = plan else {
            return Ok(false);
        };
        // A lock or commit conflict on the base means a concurrent fold or
        // seed rewrote it first; skip, the next call folds what remains.
        let mut tx = self.transact_write()?;
        Ok(matches!(
            crate::fts::persist::apply_seed(&mut tx, idx, epoch, plan),
            Ok(true)
        ) && tx.commit_tx().is_ok())
    }

    /// Recompute the persisted totals of every full-text index whose records
    /// disagree with a full posting scan, or are unusable. Each index is
    /// checked in one read-only snapshot and reseeded from a fresh scan.
    /// Returns the names of the indexes repaired.
    pub fn repair_fts_stats(&'s self) -> Result<Vec<String>> {
        let Some(epoch) = self.fts_persist.epoch() else {
            return Ok(Vec::new());
        };
        let mut repaired = Vec::new();
        for check in self.verify_fts_stats()? {
            if check.persisted == Some(check.scanned) {
                continue;
            }
            let idx = self
                .fts_indexes()?
                .into_iter()
                .find(|idx| idx.name.as_str() == check.index);
            if let Some(idx) = idx {
                if self.seed_fts_index(&idx, epoch, true)? {
                    repaired.push(check.index);
                }
            }
        }
        Ok(repaired)
    }

    /// Compare persisted totals with a full posting scan in the same
    /// read-only snapshot, for every full-text index.
    pub fn verify_fts_stats(&'s self) -> Result<Vec<crate::fts::persist::FtsStatsCheck>> {
        let tx = self.transact()?;
        let mut out = Vec::new();
        for idx in crate::fts::persist::list_fts_indexes(&tx)? {
            let epoch = self.fts_persist.epoch().unwrap_or(0);
            out.push(crate::fts::persist::FtsStatsCheck {
                index: idx.name.to_string(),
                persisted: tx.persisted_fts_doc_stats(&idx)?,
                scanned: tx.scan_fts_doc_stats(&idx)?,
                deltas: crate::fts::persist::count_fts_deltas(&tx, &idx, epoch)?,
            });
        }
        Ok(out)
    }

    /// Stop maintaining persisted BM25 totals in this process. No marker is
    /// written at close, so the next enabled open resets the records.
    pub fn disable_persisted_fts_stats(&self) {
        self.fts_persist.disable();
    }

    /// Turn the engine's own upkeep of persisted BM25 totals on (the default)
    /// or off. With it on, a script that found an index unseeded, or holding
    /// many unfolded delta records, seeds or folds that index after the
    /// script's own transaction has ended, in short transactions of its own;
    /// see `fts/persist.rs`. A host that runs [`Db::seed_fts_stats`] and
    /// [`Db::fold_fts_stats`] on its own schedule may turn it off.
    pub fn set_fts_stats_upkeep(&self, on: bool) {
        self.fts_persist.set_manual(!on);
    }

    /// Seed or fold the full-text indexes scripts marked for upkeep. Called
    /// after every script and multi-statement transaction, with no
    /// transaction of the caller open. Never fails the caller: an error is
    /// logged and the index is not tried again for a while.
    pub(crate) fn maintain_fts_stats(&'s self) {
        thread_local! {
            static RUNNING: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
        }
        let Some(epoch) = self.fts_persist.epoch() else {
            return;
        };
        if RUNNING.with(|r| r.get()) {
            return;
        }
        let wanted = self.fts_persist.take_wanted();
        if wanted.is_empty() {
            return;
        }
        let _upkeep = crate::counters::timer(
            crate::counters::Counter::FtsUpkeep,
            crate::counters::Counter::FtsUpkeepNs,
        );
        RUNNING.with(|r| r.set(true));
        let result = (|| -> Result<()> {
            // Resolve ids against the current catalog: an index dropped since
            // it was marked is skipped, so no record lands in a dead range.
            for idx in self.fts_indexes()? {
                if !wanted.contains(&idx.id) {
                    continue;
                }
                let seeded = {
                    let tx = self.transact()?;
                    tx.persisted_fts_doc_stats(&idx)?.is_some()
                };
                // Marks are rare (every FOLD_AT deltas), so fold all of them.
                let done = if seeded {
                    self.fold_fts_index(&idx, epoch, 1).map(|_| true)
                } else {
                    self.seed_fts_index(&idx, epoch, false)
                };
                match done {
                    Ok(true) => {}
                    Ok(false) => self.fts_persist.upkeep_failed(idx.id),
                    Err(error) => {
                        self.fts_persist.upkeep_failed(idx.id);
                        log::warn!(
                            "fts.persisted_stats_upkeep: index {} not maintained: {error}",
                            idx.name
                        );
                    }
                }
            }
            Ok(())
        })();
        RUNNING.with(|r| r.set(false));
        if let Err(error) = result {
            log::warn!("fts.persisted_stats_upkeep: {error}");
        }
    }

    /// Turn automatic after-script draining of deferred HNSW indexes on (the
    /// default) or off. Hosts that want to drive draining on their own schedule
    /// can turn automatic upkeep off and call [`Db::drain_hnsw_pending`].
    pub fn set_hnsw_deferred_upkeep(&self, on: bool) {
        self.hnsw_deferred.set_manual(!on);
    }

    /// Explicitly drain pending rows from all HNSW indexes that have
    /// `deferred_maintenance: true`, folding up to `max_rows` total rows (or
    /// all pending rows when `max_rows` is `None`) in short sub-batch
    /// transactions. Returns the number of pending base rows drained.
    pub fn drain_hnsw_pending(&'s self, max_rows: Option<usize>) -> Result<usize> {
        let indexes = {
            let tx = self.transact()?;
            tx.list_deferred_hnsw_indexes()?
        };
        let mut drained_total = 0usize;
        for (_, idx_handle, _) in indexes {
            let remaining = max_rows.map(|m| m.saturating_sub(drained_total));
            if remaining == Some(0) {
                break;
            }
            // A storage conflict the drain does not absorb (transaction-time
            // indexes, catalog reads) surfaces as `tx::conflict`.
            drained_total += self
                .drain_one_hnsw_index(idx_handle.id, remaining, &|| false, true)
                .map_err(|e| crate::runtime::conflict::classify(e, false))?;
        }
        Ok(drained_total)
    }

    /// Automatic upkeep after a script or transaction: wake the background
    /// worker (starting it the first time), or, where there is none (wasm32,
    /// a `Db` built with `Db::new` directly), drain the wanted indexes on
    /// this thread with a re-entrancy guard. Never fails the caller.
    pub(crate) fn maintain_hnsw_pending(&'s self) {
        if !self.hnsw_deferred.has_wanted() {
            return;
        }
        #[cfg(not(target_arch = "wasm32"))]
        if self.hnsw_upkeep.ensure_worker() {
            return;
        }
        thread_local! {
            static RUNNING: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
        }
        if RUNNING.with(|r| r.get()) {
            return;
        }
        let wanted = self.hnsw_deferred.take_wanted();
        if wanted.is_empty() {
            return;
        }
        RUNNING.with(|r| r.set(true));
        self.drain_wanted_hnsw_indexes(&wanted, &|| false);
        RUNNING.with(|r| r.set(false));
    }

    /// One round of automatic upkeep over `wanted`: each index drains up to
    /// `max(pending_cap / 2, 1)` rows; an index that may have more, or whose
    /// drain a stop request interrupted, is wanted again, so the round
    /// repeats until its PENDING records are gone. An index another drain
    /// holds is skipped and wanted again when that drain ends. A failure (or
    /// panic) is logged and backs the index off for 30 s.
    pub(crate) fn drain_wanted_hnsw_indexes(
        &'s self,
        wanted: &BTreeSet<crate::runtime::relation::RelationId>,
        should_stop: &dyn Fn() -> bool,
    ) {
        let indexes = match self
            .transact()
            .and_then(|tx| tx.list_deferred_hnsw_indexes())
        {
            Ok(indexes) => indexes,
            Err(error) => {
                log::warn!("hnsw.deferred_upkeep: {error}");
                return;
            }
        };
        // Marks this round does not finish (more pending, or a stop request
        // before or during the index's drain) are put back, so the worker
        // carries on, or resumes when upkeep is turned back on.
        let mut unfinished = BTreeSet::new();
        for (_, idx_handle, manifest) in indexes {
            if !wanted.contains(&idx_handle.id) {
                continue;
            }
            if should_stop() {
                unfinished.insert(idx_handle.id);
                continue;
            }
            let budget = manifest.drain_trigger() as usize;
            // A panic is a failed drain: it must neither kill the worker
            // nor reach a caller whose script has already committed. The
            // drain's guards and transaction unwind; the locks it may poison
            // are taken poison-tolerantly elsewhere.
            let drained = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                self.drain_one_hnsw_index(idx_handle.id, Some(budget), should_stop, false)
            }))
            .unwrap_or_else(|_| Err(miette!("drain panicked")));
            match drained {
                Ok(drained) => {
                    if drained >= budget || should_stop() {
                        unfinished.insert(idx_handle.id);
                    }
                }
                Err(error) => {
                    self.hnsw_deferred.upkeep_failed(idx_handle.id);
                    log::warn!(
                        "hnsw.deferred_upkeep: index {} not drained: {error}",
                        idx_handle.name
                    );
                }
            }
        }
        for id in unfinished {
            self.hnsw_deferred.requeue(id);
        }
    }

    /// Drain pending rows for a single deferred HNSW index in short sub-batch
    /// transactions.
    fn drain_one_hnsw_index(
        &'s self,
        target_idx_id: crate::runtime::relation::RelationId,
        budget: Option<usize>,
        should_stop: &dyn Fn() -> bool,
        wait_turn: bool,
    ) -> Result<usize> {
        use crate::runtime::hnsw::deferred::{
            DRAIN_BATCH_SIZE, DRAIN_BATCH_SIZE_TT, DRAIN_BATCH_TIME,
        };

        // One drain per index at a time. Automatic upkeep skips an index that
        // is being drained; an explicit `drain_hnsw_pending` waits its turn,
        // so it returns with the index drained even while the background
        // worker is at it.
        let _drain_guard = loop {
            let guard = if wait_turn {
                self.hnsw_deferred.try_acquire_drain(target_idx_id)
            } else {
                self.hnsw_deferred.try_acquire_drain_for_upkeep(target_idx_id)
            };
            match guard {
                Some(guard) => break guard,
                None if wait_turn => std::thread::sleep(std::time::Duration::from_millis(1)),
                None => return Ok(0),
            }
        };
        #[cfg(test)]
        if self.hnsw_deferred.panic_next_drain.swap(false, Ordering::AcqRel) {
            panic!("test: injected drain panic");
        }

        let (is_tt, base_name) = {
            let tx = self.transact()?;
            let Some((base_handle, _, manifest)) = tx.resolve_deferred_hnsw_index(target_idx_id)?
            else {
                return Ok(0);
            };
            if !manifest.deferred_maintenance {
                return Ok(0);
            }
            (base_handle.is_tt_only(), base_handle.name.clone())
        };
        let base_lock = self
            .obtain_relation_locks(iter::once(&base_name))
            .pop()
            .unwrap();

        let mut drained_total = 0usize;
        let max_total = budget.unwrap_or(usize::MAX);

        // Every lock is released between sub-batches; a stop request (the
        // `Db` is being dropped) is honoured there.
        while drained_total < max_total && !should_stop() {
            let remaining = max_total - drained_total;
            if is_tt {
                let sub_batch_limit = DRAIN_BATCH_SIZE_TT.min(remaining);
                // Lock order matches a writing script: writer admission, then the
                // base relation (exclusive, so writers of this relation wait one
                // sub-batch instead of failing on a conflict), then
                // `tt_commit_queue` -> `tt_commit_lock`; open `transact_write()`
                // AFTER holding `tt_commit_lock` (on mem/SQLite it takes the
                // store-wide write lock), drop `tx` BEFORE unlocking, and call
                // `invalidate_all()` only after commit.
                let _admission = self.admit_writer(true, &Poison::default())?;
                let _rel_guard = base_lock.write_with_poison(&Poison::default())?;
                let _turn = self.tt_commit_queue.write_with_poison(&Poison::default())?;
                let _lock = self
                    .tt_commit_lock
                    .lock()
                    .unwrap_or_else(|p| p.into_inner());
                let mut tx = self.transact_write()?;
                let Some((base_handle, idx_handle, manifest)) =
                    tx.resolve_deferred_hnsw_index(target_idx_id)?
                else {
                    drop(tx);
                    break;
                };
                let (batch_drained, has_more) = tx.drain_hnsw_pending_batch_v2(
                    &base_handle,
                    &idx_handle,
                    &manifest,
                    sub_batch_limit,
                    DRAIN_BATCH_TIME,
                )?;
                if batch_drained == 0 {
                    drop(tx);
                    break;
                }
                self.commit_tx_with_test_hook(&mut tx)?;
                drop(tx);
                self.hnsw_deferred
                    .sub_delta(target_idx_id, batch_drained as u32);
                self.tt_recent_mutations.invalidate_all();
                drained_total += batch_drained;
                if !has_more {
                    break;
                }
            } else {
                let sub_batch_limit = DRAIN_BATCH_SIZE.min(remaining);
                // Same admission and relation lock as the transaction-time branch.
                let _admission = self.admit_writer(true, &Poison::default())?;
                let _rel_guard = base_lock.write_with_poison(&Poison::default())?;
                let mut tx = self.transact_write()?;
                let Some((base_handle, idx_handle, manifest)) =
                    tx.resolve_deferred_hnsw_index(target_idx_id)?
                else {
                    drop(tx);
                    break;
                };
                let drain_res = tx.drain_hnsw_pending_batch_v2(
                    &base_handle,
                    &idx_handle,
                    &manifest,
                    sub_batch_limit,
                    DRAIN_BATCH_TIME,
                );
                let (batch_drained, has_more) = match drain_res {
                    Ok(v) => v,
                    Err(err) if Self::is_hnsw_drain_conflict(&err) => {
                        drop(tx);
                        break;
                    }
                    Err(err) => return Err(err),
                };
                if batch_drained == 0 {
                    drop(tx);
                    break;
                }
                match self.commit_tx_with_test_hook(&mut tx) {
                    Ok(()) => {
                        drop(tx);
                        self.hnsw_deferred
                            .sub_delta(target_idx_id, batch_drained as u32);
                        drained_total += batch_drained;
                        if !has_more {
                            break;
                        }
                    }
                    Err(err) if Self::is_hnsw_drain_conflict(&err) => {
                        drop(tx);
                        break;
                    }
                    Err(err) => return Err(err),
                }
            }
        }

        Ok(drained_total)
    }

    /// A drain sub-batch lost a race with another transaction; its rows stay
    /// pending. Storage conflict statuses only: the drain holds the base
    /// relation's lock exclusively, so no writer can change the index under
    /// its reads, and a dangling record it meets is damage, not a half-seen
    /// commit (mnestic fork, runtime/conflict.rs).
    fn is_hnsw_drain_conflict(err: &miette::Report) -> bool {
        crate::runtime::conflict::is_conflict_error(err, false)
    }

    /// Request a WAL sync on each subsequent write transaction's commit.
    ///
    /// RocksDB honors this setting and defaults to asynchronous commits.
    /// The destination transactions used by `import_relations` and
    /// `import_from_backup` use the setting. Full `restore_backup` writes
    /// raw rows. External SST ingestion and its metadata commit are separate
    /// operations. The option only governs transactional commits.
    ///
    /// Returns whether the backend honors the request. SQLite and the
    /// in-memory backend both return false. SQLite uses its own sync policy.
    pub fn set_durable_writes(&self, durable: bool) -> bool {
        self.db.set_durable_writes(durable)
    }

    /// The current Db-wide default per-query budget in seconds, or `None` if
    /// unset (mnestic fork, query budget).
    pub fn default_query_timeout(&self) -> Option<f64> {
        let ms = self.default_query_timeout_ms.load(Ordering::Relaxed);
        if ms == 0 {
            None
        } else {
            Some(ms as f64 / 1000.0)
        }
    }

    /// The Db-wide default per-query memory budget in estimated bytes, or
    /// `None` if unset (mnestic fork, query memory budget).
    pub fn default_query_mem_limit(&self) -> Option<usize> {
        let v = self.default_query_mem_limit.load(Ordering::Relaxed);
        if v == 0 {
            None
        } else {
            Some(v as usize)
        }
    }

    /// Export relations to JSON data.
    ///
    /// `relations` contains names of the stored relations to export.
    pub fn export_relations<I, T>(&'s self, relations: I) -> Result<BTreeMap<String, NamedRows>>
    where
        T: AsRef<str>,
        I: Iterator<Item = T>,
    {
        let tx = self.transact()?;
        let mut ret: BTreeMap<String, NamedRows> = BTreeMap::new();
        for rel in relations {
            let handle = tx.get_relation_for_read(rel.as_ref(), "data export")?;
            ret.insert(rel.as_ref().to_string(), export_relation_raw(&tx, &handle)?);
        }
        Ok(ret)
    }

    /// Export full transaction-time state for `relations` in a single read
    /// snapshot (mnestic fork, EA4 Batch 4.3).
    ///
    /// Captures the persisted `tt_hwm`, exact per-relation schemas, per-relation
    /// `::history_gc` floors, full raw version rows (including `tt` and
    /// assertion/retraction flags), and `mnestic_evict_audit` rows when present.
    pub fn export_txtime_state<I, T>(&'s self, relations: I) -> Result<TxTimeExportBundle>
    where
        T: AsRef<str>,
        I: Iterator<Item = T>,
    {
        let tx = self.transact()?;
        let tt_hwm = tx.read_persisted_tt_hwm()?.unwrap_or(0);
        let mut schemas: BTreeMap<String, TxTimeRelationSchema> = BTreeMap::new();
        let mut gc_floors: BTreeMap<String, i64> = BTreeMap::new();
        let mut ret: BTreeMap<String, NamedRows> = BTreeMap::new();
        for rel in relations {
            let name = rel.as_ref();
            if name == "mnestic_evict_audit" {
                // Exported exclusively in `evict_audit` below to avoid duplicate
                // inclusion when callers pass the full output of `::relations`.
                continue;
            }
            let handle = tx.get_relation_for_read(name, "txtime state export")?;
            schemas.insert(
                name.to_string(),
                TxTimeRelationSchema::from_metadata(&handle.metadata),
            );
            if let Some(floor) = handle.tt_gc_floor {
                gc_floors.insert(name.to_string(), floor);
            }
            ret.insert(name.to_string(), export_relation_raw(&tx, &handle)?);
        }
        let evict_audit = if tx.relation_exists("mnestic_evict_audit")? {
            let audit_handle =
                tx.get_relation_for_read("mnestic_evict_audit", "txtime state export")?;
            Some(export_relation_raw(&tx, &audit_handle)?)
        } else {
            None
        };
        Ok(TxTimeExportBundle {
            tt_hwm,
            schemas,
            gc_floors,
            relations: ret,
            evict_audit,
        })
    }

    /// Restore full transaction-time history from a [`TxTimeExportBundle`] into
    /// empty, schema-matched relations (mnestic fork, EA4 Batch 4.3).
    ///
    /// Preserves original commit timestamps and retractions verbatim, restores
    /// (or clears) per-relation `::history_gc` floors, rebuilds attached B-tree
    /// secondary indexes in-transaction from current asserted beliefs, advances
    /// and persists `tt_hwm` under `tt_commit_lock` (and invalidates concurrent
    /// detached index builds) so subsequent writes stay strictly monotonic even
    /// across backward wall-clock jumps, invalidates graph projections, and
    /// reports any search indexes (`::fts`/`::hnsw`/`::lsh`) requiring
    /// `::reindex`. Triggers are not fired.
    pub fn import_relations_with_history(
        &'s self,
        bundle: TxTimeExportBundle,
    ) -> Result<HistoryImportReport> {
        // A concurrent writer's storage conflict surfaces as `tx::conflict`
        // (mnestic fork, runtime/conflict.rs).
        self.import_relations_with_history_inner(bundle)
            .map_err(|e| crate::runtime::conflict::classify(e, false))
    }

    fn import_relations_with_history_inner(
        &'s self,
        bundle: TxTimeExportBundle,
    ) -> Result<HistoryImportReport> {
        ensure!(
            bundle.tt_hwm >= 0 && bundle.tt_hwm != i64::MAX,
            HistoryImportInvalidTt(format!("bundle tt_hwm {} must be in [0, i64::MAX)", bundle.tt_hwm))
        );
        for rel in bundle.schemas.keys() {
            ensure!(
                bundle.relations.contains_key(rel),
                HistoryImportSchemaMismatch(rel.clone())
            );
        }
        for (rel, &floor) in &bundle.gc_floors {
            ensure!(
                bundle.relations.contains_key(rel),
                HistoryImportInvalidGcFloor(
                    rel.clone(),
                    "gc_floor references a relation not present in bundle.relations".to_string()
                )
            );
            ensure!(
                floor >= 0 && floor != i64::MAX,
                HistoryImportInvalidGcFloor(
                    rel.clone(),
                    format!("gc_floor {floor} must be in [0, i64::MAX)")
                )
            );
        }
        for rel in bundle.relations.keys() {
            if rel.contains(':') {
                bail!(ImportIntoIndex(rel.clone()));
            }
            if rel.starts_with('-') {
                bail!("history import does not accept delete prefix in relation name '{rel}'");
            }
            if rel == "mnestic_evict_audit" {
                bail!("mnestic_evict_audit must be supplied via bundle.evict_audit, not bundle.relations");
            }
        }

        let mut lock_names: Vec<SmartString<LazyCompact>> = bundle
            .relations
            .keys()
            .map(|n| SmartString::from(n.as_str()))
            .collect();
        if bundle.evict_audit.is_some() {
            lock_names.push(SmartString::from("mnestic_evict_audit"));
        }

        // Exclusive writer admission + write relation locks serialize against
        // concurrent TxTime commits, DDL, and `tt_hwm` persistence across all
        // storage backends (including concurrent-writer RocksDB).
        let _writer_admission = self
            .writer_admission
            .write_with_poison(&Poison::default())?;
        let locks = self.obtain_relation_locks(lock_names.iter());
        let _guards = locks
            .iter()
            .map(|l| l.write_with_poison(&Poison::default()))
            .collect::<Result<Vec<_>>>()?;

        let cur_vld = current_validity();
        let mut tx = self.transact_write()?;

        let mut max_imported_tt: i64 = 0;
        let mut max_gc_floor: i64 = 0;
        let mut rows_imported: usize = 0;
        let mut indexes_needing_reindex: Vec<String> = Vec::new();
        let mut stranded_handles: Vec<(RelationHandle, String)> = Vec::new();
        let mut imported_tt_rel_ids: Vec<u64> = Vec::new();

        for (relation, in_data) in bundle.relations {
            let mut handle = tx.get_relation(&relation, false)?;
            if handle.access_level < AccessLevel::Protected {
                bail!(InsufficientAccessLevel(
                    handle.name.to_string(),
                    "history import".to_string(),
                    handle.access_level
                ));
            }
            let expected_schema = bundle
                .schemas
                .get(&relation)
                .ok_or_else(|| HistoryImportSchemaMismatch(relation.clone()))?;
            let actual_schema = TxTimeRelationSchema::from_metadata(&handle.metadata);
            ensure!(
                *expected_schema == actual_schema,
                HistoryImportSchemaMismatch(relation.clone())
            );
            let expected_headers: Vec<String> = handle
                .metadata
                .keys
                .iter()
                .chain(handle.metadata.non_keys.iter())
                .map(|c| c.name.to_string())
                .collect();
            ensure!(
                in_data.headers == expected_headers,
                HistoryImportSchemaMismatch(relation.clone())
            );

            let start = Tuple::default().encode_as_key(handle.id);
            let end = Tuple::default().encode_as_key(handle.id.next());
            if tx.store_tx.range_scan(&start, &end).next().is_some() {
                bail!(HistoryImportNonEmpty(relation.clone()));
            }

            tx.mark_dirty(&handle);

            if !handle.has_txtime() {
                ensure!(
                    !bundle.gc_floors.contains_key(&relation),
                    HistoryImportInvalidGcFloor(
                        relation.clone(),
                        "gc_floor is only valid for TxTime relations".to_string()
                    )
                );
                let col_defs: Vec<&ColumnDef> = handle
                    .metadata
                    .keys
                    .iter()
                    .chain(handle.metadata.non_keys.iter())
                    .collect();
                for row in in_data.rows {
                    ensure!(
                        row.len() == col_defs.len(),
                        HistoryImportSchemaMismatch(relation.clone())
                    );
                    let tuple: Vec<DataValue> = row
                        .into_iter()
                        .zip(col_defs.iter())
                        .map(|(v, col)| col.typing.coerce(v, cur_vld))
                        .try_collect()?;
                    write_import_tuple(&mut tx, &handle, tuple, false)?;
                    rows_imported += 1;
                }
                let stranded = stranded_index_names(&handle);
                if !stranded.is_empty() {
                    for idx_name in stranded {
                        indexes_needing_reindex.push(format!("{relation}:{idx_name}"));
                    }
                    stranded_handles.push((handle, relation));
                }
                continue;
            }

            imported_tt_rel_ids.push(handle.id.0);
            let kpos = handle.metadata.keys.len() - 1;
            let is_bitemporal = !handle.is_tt_only();
            let gc_floor = bundle.gc_floors.get(&relation).copied();
            if let Some(floor) = gc_floor {
                max_gc_floor = max_gc_floor.max(floor);
            }

            let col_defs: Vec<&ColumnDef> = handle
                .metadata
                .keys
                .iter()
                .chain(handle.metadata.non_keys.iter())
                .collect();

            // Enforce per-(logical_key, tt) assert/retract uniqueness and
            // gc_floor keeper invariant across all imported rows.
            let mut seen_op: BTreeMap<(Vec<u8>, i64), bool> = BTreeMap::new();
            let mut below_floor_counts: BTreeMap<Vec<u8>, usize> = BTreeMap::new();

            for row in in_data.rows {
                ensure!(
                    row.len() == col_defs.len(),
                    HistoryImportSchemaMismatch(relation.clone())
                );
                let mut coerced = Vec::with_capacity(col_defs.len());
                let mut tt_vld: Option<Validity> = None;
                for (i, (v, col)) in row.into_iter().zip(col_defs.iter()).enumerate() {
                    if i == kpos {
                        let vld = parse_history_tt(v, is_bitemporal, &relation)?;
                        tt_vld = Some(vld);
                        coerced.push(DataValue::Validity(vld));
                    } else {
                        coerced.push(col.typing.coerce(v, cur_vld)?);
                    }
                }
                let tt_vld = tt_vld.expect("tt column at kpos");
                let tt_us = tt_vld.timestamp.0 .0;
                max_imported_tt = max_imported_tt.max(tt_us);

                let (norm_key, flag) = if is_bitemporal {
                    let (vt_ts, vt_flag) = match &coerced[kpos - 1] {
                        DataValue::Validity(v) => (v.timestamp, v.is_assert.0),
                        _ => bail!(HistoryImportSchemaMismatch(relation.clone())),
                    };
                    let mut norm = coerced[0..kpos].to_vec();
                    norm[kpos - 1] = DataValue::Validity(Validity {
                        timestamp: vt_ts,
                        is_assert: std::cmp::Reverse(true),
                    });
                    (handle.encode_partial_key_for_store(&norm), vt_flag)
                } else {
                    (
                        handle.encode_partial_key_for_store(&coerced[0..kpos]),
                        tt_vld.is_assert.0,
                    )
                };

                if let Some(prev) = seen_op.insert((norm_key.clone(), tt_us), flag) {
                    if prev != flag {
                        #[derive(Debug, Error, Diagnostic)]
                        #[error("history import asserts AND retracts one key at the same tt in relation {0}")]
                        #[diagnostic(
                            code(eval::txtime_assert_retract_conflict),
                            help("a logical key cannot be both asserted and retracted at the same transaction time")
                        )]
                        struct HistoryAssertRetractConflict(String);
                        bail!(HistoryAssertRetractConflict(relation.clone()));
                    }
                }
                if let Some(floor) = gc_floor {
                    if tt_us < floor {
                        let count = below_floor_counts.entry(norm_key).or_insert(0);
                        *count += 1;
                        ensure!(
                            *count <= 1,
                            HistoryImportInvalidGcFloor(
                                relation.clone(),
                                format!(
                                    "multiple versions with tt < gc_floor ({floor}) for one logical key violate the ::history_gc invariant"
                                )
                            )
                        );
                    }
                }

                let key = handle.encode_key_for_store(&coerced, Default::default())?;
                let val = handle.encode_val_for_store(&coerced, Default::default())?;
                tx.store_tx.put(&key, &val)?;
                rows_imported += 1;
            }

            // Always synchronize destination `tt_gc_floor` (including clearing
            // a stale floor left behind by prior `::history_gc` + `::evict`).
            if handle.tt_gc_floor != gc_floor {
                handle.tt_gc_floor = gc_floor;
                persist_relation_handle(&mut tx, &handle)?;
            }

            if handle.is_tt_only() && !handle.indices.is_empty() {
                rebuild_tt_btree_indexes(&mut tx, &handle)?;
            }

            let stranded = stranded_index_names(&handle);
            if !stranded.is_empty() {
                for idx_name in stranded {
                    indexes_needing_reindex.push(format!("{relation}:{idx_name}"));
                }
                stranded_handles.push((handle, relation));
            }
        }

        if let Some(audit_data) = bundle.evict_audit {
            let audit_handle = self.tt_evict_audit_relation(&mut tx)?;
            if audit_handle.access_level < AccessLevel::Protected {
                bail!(InsufficientAccessLevel(
                    audit_handle.name.to_string(),
                    "history import".to_string(),
                    audit_handle.access_level
                ));
            }
            let expected_headers: Vec<String> = audit_handle
                .metadata
                .keys
                .iter()
                .chain(audit_handle.metadata.non_keys.iter())
                .map(|c| c.name.to_string())
                .collect();
            ensure!(
                audit_data.headers == expected_headers,
                HistoryImportSchemaMismatch("mnestic_evict_audit".to_string())
            );
            let col_defs: Vec<&ColumnDef> = audit_handle
                .metadata
                .keys
                .iter()
                .chain(audit_handle.metadata.non_keys.iter())
                .collect();
            tx.mark_dirty(&audit_handle);
            for row in audit_data.rows {
                ensure!(
                    row.len() == col_defs.len(),
                    HistoryImportSchemaMismatch("mnestic_evict_audit".to_string())
                );
                let tuple: Vec<DataValue> = row
                    .into_iter()
                    .zip(col_defs.iter())
                    .map(|(v, col)| col.typing.coerce(v, cur_vld))
                    .try_collect()?;
                if let Some(tt_i) = tuple.get(2).and_then(|v| v.get_int()) {
                    ensure!(
                        tt_i >= 0 && tt_i != i64::MAX,
                        HistoryImportInvalidTt(format!(
                            "mnestic_evict_audit tt {tt_i} must be in [0, i64::MAX)"
                        ))
                    );
                    max_imported_tt = max_imported_tt.max(tt_i);
                }
                write_import_tuple(&mut tx, &audit_handle, tuple, false)?;
                rows_imported += 1;
            }
        }

        let new_hwm = {
            let _tt_guard = self
                .tt_commit_lock
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let _invalidate_builds = InvalidateTtBuildsOnDrop {
                registry: &self.tt_index_builds,
                ids: &imported_tt_rel_ids,
            };
            let existing_persisted = tx.read_persisted_tt_hwm()?;
            let existing_hwm = existing_persisted.unwrap_or(0);
            let new_hwm = existing_hwm
                .max(bundle.tt_hwm)
                .max(max_imported_tt)
                .max(max_gc_floor);
            if new_hwm > existing_hwm || (new_hwm > 0 && existing_persisted.is_none()) {
                tx.store_tx
                    .put_externally_serialized(&tt_hwm_key(), &new_hwm.to_be_bytes())?;
            }
            if !tx.dirty_relations.is_empty() {
                self.graph_projections.begin_commit(&tx.dirty_relations);
                tx.commit_inflight = true;
            }
            let commit_res = tx.store_tx.commit();
            if tx.commit_inflight {
                tx.commit_inflight = false;
                self.graph_projections.finish_commit(&tx.dirty_relations);
                tx.dirty_relations.clear();
            }
            commit_res?;
            self.tt_recent_mutations.invalidate_all();
            if new_hwm > 0 {
                self.tt_clock.seed(Some(new_hwm));
            }
            new_hwm
        };

        self.graph_projections.invalidate_all();
        for (handle, relation) in &stranded_handles {
            warn_if_indexes_stranded(handle, relation, "history import into");
        }
        self.flush_warnings();

        Ok(HistoryImportReport {
            rows_imported,
            tt_hwm: new_hwm,
            indexes_needing_reindex,
        })
    }
    /// Export one triple-shaped relation as RDF (mnestic fork,
    /// `docs/specs/rdf-boundary-io.md` §6 — round-trip export, the inverse of
    /// `RdfReader`).
    ///
    /// The relation must match the reader's 6-column shape **by position**
    /// (strict, spec §12 Q5): `subject, predicate, object, graph,
    /// language_tag, datatype` — exactly six columns, `subject`/`predicate`/
    /// `object` strings, the rest string-or-null. `format` is one of
    /// `"turtle"`, `"ntriples"`, `"nquads"`, `"trig"`; the triple formats
    /// reject rows with a non-null `graph`, and `prefixes` (prefix name →
    /// namespace IRI) apply to Turtle/TriG only.
    ///
    /// Term reconstruction: values starting with `_:` are blank nodes; an
    /// object with null `language_tag` and null `datatype` is emitted as an
    /// IRI when it parses as an absolute IRI and as a plain literal
    /// otherwise. (The 6-column shape stores both as bare strings — RDF 1.1
    /// makes plain and `xsd:string` literals the same term, so the datatype
    /// column cannot disambiguate; a plain string literal whose lexical form
    /// is itself a valid absolute IRI will round-trip as an IRI.)
    ///
    /// Scan semantics mirror [`Self::export_relations`]: one read transaction,
    /// full range scan, storage order.
    #[cfg(feature = "rdf-io")]
    pub fn export_relation_as_rdf(
        &'s self,
        relation: &str,
        format: &str,
        prefixes: &BTreeMap<String, String>,
    ) -> Result<String> {
        use oxrdf::{BlankNode, GraphName, Literal, NamedNode, NamedOrBlankNode, Term};

        let is_quad_format = match format {
            "turtle" | "ntriples" => false,
            "nquads" | "trig" => true,
            _ => bail!(
                "unknown RDF export format {format:?}: expected one of 'turtle', 'ntriples', \
                 'nquads', 'trig'"
            ),
        };
        if !prefixes.is_empty() && matches!(format, "ntriples" | "nquads") {
            bail!("prefixes are not applicable to the line-oriented format {format:?}");
        }

        enum Writer {
            Turtle(oxttl::turtle::WriterTurtleSerializer<Vec<u8>>),
            NTriples(oxttl::ntriples::WriterNTriplesSerializer<Vec<u8>>),
            NQuads(oxttl::nquads::WriterNQuadsSerializer<Vec<u8>>),
            TriG(oxttl::trig::WriterTriGSerializer<Vec<u8>>),
        }
        let mut writer = match format {
            "turtle" => {
                let mut ser = oxttl::TurtleSerializer::new();
                for (name, iri) in prefixes {
                    ser = ser
                        .with_prefix(name.clone(), iri.clone())
                        .map_err(|e| miette!("invalid namespace IRI for prefix '{name}': {e}"))?;
                }
                Writer::Turtle(ser.for_writer(Vec::new()))
            }
            "ntriples" => Writer::NTriples(oxttl::NTriplesSerializer::new().for_writer(Vec::new())),
            "nquads" => Writer::NQuads(oxttl::NQuadsSerializer::new().for_writer(Vec::new())),
            _ => {
                let mut ser = oxttl::TriGSerializer::new();
                for (name, iri) in prefixes {
                    ser = ser
                        .with_prefix(name.clone(), iri.clone())
                        .map_err(|e| miette!("invalid namespace IRI for prefix '{name}': {e}"))?;
                }
                Writer::TriG(ser.for_writer(Vec::new()))
            }
        };

        let named_or_blank =
            |v: &DataValue, what: &str, row_n: usize| -> Result<NamedOrBlankNode> {
                let s = match v {
                    DataValue::Str(s) => s,
                    _ => bail!("row {row_n} of '{relation}': {what} must be a string, got {v:?}"),
                };
                Ok(match s.strip_prefix("_:") {
                    Some(label) => BlankNode::new(label)
                        .map_err(|e| {
                            miette!("row {row_n} of '{relation}': invalid blank node {s:?}: {e}")
                        })?
                        .into(),
                    None => NamedNode::new(s.as_str())
                        .map_err(|e| {
                            miette!("row {row_n} of '{relation}': invalid {what} IRI {s:?}: {e}")
                        })?
                        .into(),
                })
            };

        let tx = self.transact()?;
        let handle = tx.get_relation_for_read(relation, "data export")?;
        let n_cols = handle.metadata.keys.len() + handle.metadata.non_keys.len();
        ensure!(
            n_cols == 6,
            "cannot export '{}' as RDF: expected the 6-column triple shape (subject, \
             predicate, object, graph, language_tag, datatype), got {} columns",
            relation,
            n_cols
        );

        let start = Tuple::default().encode_as_key(handle.id);
        let end = Tuple::default().encode_as_key(handle.id.next());
        for (row_n, data) in tx.store_tx.range_scan(&start, &end).enumerate() {
            let (k, v) = data?;
            let tuple = try_decode_tuple_from_kv(&k, &v, Some(6))?;

            let subject = named_or_blank(&tuple[0], "subject", row_n)?;
            let predicate = match &tuple[1] {
                DataValue::Str(s) if !s.starts_with("_:") => {
                    NamedNode::new(s.as_str()).map_err(|e| {
                        miette!("row {row_n} of '{relation}': invalid predicate IRI {s:?}: {e}")
                    })?
                }
                other => bail!(
                    "row {row_n} of '{relation}': predicate must be an IRI string, got {other:?}"
                ),
            };
            let object: Term = match (&tuple[2], &tuple[4], &tuple[5]) {
                (DataValue::Str(o), DataValue::Str(lang), DataValue::Null) => {
                    Literal::new_language_tagged_literal(o.as_str(), lang.as_str())
                        .map_err(|e| {
                            miette!(
                                "row {row_n} of '{relation}': invalid language tag {lang:?}: {e}"
                            )
                        })?
                        .into()
                }
                (DataValue::Str(o), DataValue::Null, DataValue::Str(dt)) => {
                    Literal::new_typed_literal(
                        o.as_str(),
                        NamedNode::new(dt.as_str()).map_err(|e| {
                            miette!("row {row_n} of '{relation}': invalid datatype IRI {dt:?}: {e}")
                        })?,
                    )
                    .into()
                }
                (DataValue::Str(o), DataValue::Null, DataValue::Null) => {
                    if let Some(label) = o.strip_prefix("_:") {
                        BlankNode::new(label)
                            .map_err(|e| {
                                miette!(
                                    "row {row_n} of '{relation}': invalid blank node {o:?}: {e}"
                                )
                            })?
                            .into()
                    } else if oxiri::Iri::parse(o.as_str()).is_ok() {
                        NamedNode::new_unchecked(o.to_string()).into()
                    } else {
                        Literal::new_simple_literal(o.as_str()).into()
                    }
                }
                (DataValue::Str(_), DataValue::Str(_), DataValue::Str(_)) => bail!(
                    "row {row_n} of '{relation}' carries both a language_tag and a datatype; \
                     a language-tagged literal must leave the datatype column null"
                ),
                (o, lang, dt) => bail!(
                    "row {row_n} of '{relation}': expected object: Str, language_tag/datatype: \
                     Str or Null, got {o:?}, {lang:?}, {dt:?}"
                ),
            };
            let graph = match &tuple[3] {
                DataValue::Null => GraphName::DefaultGraph,
                DataValue::Str(_) if !is_quad_format => bail!(
                    "row {row_n} of '{relation}' names a graph, which the triple format \
                     {format:?} cannot carry: export as 'nquads' or 'trig' instead"
                ),
                g @ DataValue::Str(_) => match named_or_blank(g, "graph", row_n)? {
                    NamedOrBlankNode::NamedNode(n) => GraphName::NamedNode(n),
                    NamedOrBlankNode::BlankNode(b) => GraphName::BlankNode(b),
                },
                other => bail!(
                    "row {row_n} of '{relation}': graph must be a string or null, got {other:?}"
                ),
            };

            match &mut writer {
                Writer::Turtle(w) => {
                    let t = oxrdf::Triple {
                        subject,
                        predicate,
                        object,
                    };
                    w.serialize_triple(&t).into_diagnostic()?;
                }
                Writer::NTriples(w) => {
                    let t = oxrdf::Triple {
                        subject,
                        predicate,
                        object,
                    };
                    w.serialize_triple(&t).into_diagnostic()?;
                }
                Writer::NQuads(w) => {
                    let q = oxrdf::Quad {
                        subject,
                        predicate,
                        object,
                        graph_name: graph,
                    };
                    w.serialize_quad(&q).into_diagnostic()?;
                }
                Writer::TriG(w) => {
                    let q = oxrdf::Quad {
                        subject,
                        predicate,
                        object,
                        graph_name: graph,
                    };
                    w.serialize_quad(&q).into_diagnostic()?;
                }
            }
        }

        let bytes = match writer {
            Writer::Turtle(w) => w.finish().into_diagnostic()?,
            Writer::NTriples(w) => w.finish(),
            Writer::NQuads(w) => w.finish(),
            Writer::TriG(w) => w.finish().into_diagnostic()?,
        };
        String::from_utf8(bytes).into_diagnostic()
    }
    /// Check one HNSW index for structural damage without changing anything:
    /// the same as running `::hnsw verify <relation>:<index> { limit: N }`
    /// (mnestic fork, issue #56). Runs on a read transaction and honours the
    /// Db default query timeout and memory budget. Returns the summary row
    /// first, then one row per finding (at most `limit`, default 100); the
    /// columns are `index, severity, code, layer, vertex, other, detail,
    /// action, stats`.
    pub fn verify_hnsw_index(
        &'s self,
        relation: &str,
        index: &str,
        limit: Option<usize>,
    ) -> Result<NamedRows> {
        let op = SysOp::VerifyVectorIndex {
            relation: crate::data::symb::Symbol::new(relation, SourceSpan(0, 0)),
            index: crate::data::symb::Symbol::new(index, SourceSpan(0, 0)),
            limit: limit.unwrap_or(crate::parse::sys::HNSW_VERIFY_DEFAULT_LIMIT),
        };
        self.run_sys_op(
            op,
            true,
            self.effective_outer_deadline(None),
            self.effective_outer_mem_limit(None),
        )
    }
    /// Import relations. The argument `data` accepts data in the shape of
    /// what was returned by [Self::export_relations].
    /// The target stored relations must already exist in the database.
    /// Any associated B-tree indices will be updated; HNSW/FTS/LSH indices are
    /// **not** maintained — see the warning emitted per relation, and rebuild
    /// them with `::reindex`.
    ///
    /// Note that triggers and callbacks are _not_ run for the relations, if any exists.
    /// If you need to activate triggers or callbacks, use queries with parameters.
    pub fn import_relations(&'s self, data: BTreeMap<String, NamedRows>) -> Result<()> {
        // A concurrent writer's storage conflict surfaces as `tx::conflict`
        // (mnestic fork, runtime/conflict.rs).
        self.import_relations_inner(data)
            .map_err(|e| crate::runtime::conflict::classify(e, false))
    }

    fn import_relations_inner(&'s self, data: BTreeMap<String, NamedRows>) -> Result<()> {
        #[derive(Debug, Diagnostic, Error)]
        #[error("cannot import data for relation '{0}': {1}")]
        #[diagnostic(code(import::bad_data))]
        struct BadDataForRelation(String, JsonValue);

        let _writer_admission = self.admit_writer(true, &Poison::default())?;
        let rel_names = data.keys().map(|name| SmartString::from(name.strip_prefix('-').unwrap_or(name))).collect_vec();
        let locks = self.obtain_relation_locks(rel_names.iter());
        let _guards = locks.iter().map(|l| l.read().unwrap()).collect_vec();

        let cur_vld = current_validity();

        let mut tx = self.transact_write()?;
        tx.suppress_tt_triggers = true;

        for (relation_op, in_data) in data {
            let is_delete;
            let relation: &str = match relation_op.strip_prefix('-') {
                None => {
                    is_delete = false;
                    &relation_op
                }
                Some(s) => {
                    is_delete = true;
                    s
                }
            };
            if relation.contains(':') {
                bail!(ImportIntoIndex(relation.to_string()))
            }
            let handle = tx.get_relation(relation, false)?;
            // Graph-projection dirty-set hook (spec §3.4 row 7). Marked at
            // relation resolution, so it covers all three import modes: plain
            // put, the `-`-prefixed delete, and the TxTime-buffered branch.
            tx.mark_dirty(&handle);
            // Bulk import maintains B-tree secondary indices (below) but NOT
            // the HNSW/FTS/LSH indices, whose maintenance runs off the per-row
            // :put path this bypasses — imported rows silently stay invisible
            // to vector/text/LSH search until the index is rebuilt. Warn
            // loudly rather than corrupt-silently; a hard error would break
            // legitimate import-then-reindex callers. (mnestic fork, hardening)
            if !handle.has_txtime() {
                warn_if_indexes_stranded(&handle, relation, "bulk import into");
            }
            self.flush_warnings();

            if handle.access_level < AccessLevel::Protected {
                bail!(InsufficientAccessLevel(
                    handle.name.to_string(),
                    "data import".to_string(),
                    handle.access_level
                ));
            }

            let header2idx: BTreeMap<_, _> = in_data
                .headers
                .iter()
                .enumerate()
                .map(|(i, k)| -> Result<(&str, usize)> { Ok((k as &str, i)) })
                .try_collect()?;

            // tt-stamped relations (mnestic fork, bitemporality step 3): the
            // import must not carry tt (engine-assigned), deletes need :rm,
            // and rows are buffered so the whole import — one transaction —
            // is stamped with ONE tt (one belief event, spec §13.3).
            if handle.has_txtime() {
                if is_delete {
                    bail!(
                        "cannot import deletes into TxTime relation '{}': use :rm",
                        relation
                    );
                }
                let tt_name = &handle.metadata.keys.last().unwrap().name;
                if header2idx.contains_key(tt_name as &str) {
                    bail!(
                        "column {} of relation '{}' is engine-assigned at commit and cannot be imported",
                        tt_name,
                        relation
                    );
                }
                let kpos = handle.metadata.keys.len() - 1;
                let mut rows = Vec::with_capacity(in_data.rows.len());
                for row in &in_data.rows {
                    let mut extracted = Vec::with_capacity(kpos + handle.metadata.non_keys.len());
                    for col in handle.metadata.keys[..kpos]
                        .iter()
                        .chain(handle.metadata.non_keys.iter())
                    {
                        let idx = header2idx.get(&col.name as &str).ok_or_else(|| {
                            miette!(
                                "required header {} not found for relation {}",
                                col.name,
                                relation
                            )
                        })?;
                        let v = row
                            .get(*idx)
                            .ok_or_else(|| miette!("row too short: {:?}", row))?;
                        extracted.push(col.typing.coerce(v.clone(), cur_vld)?);
                    }
                    rows.push(extracted);
                }
                if !rows.is_empty() {
                    tx.pending_tt_writes
                        .push(crate::runtime::transact::PendingTtWrite {
                            handle: handle.clone(),
                            rows,
                            is_retract: false,
                            span: Default::default(),
                        });
                }
                continue;
            }

            let key_indices: Vec<_> = handle
                .metadata
                .keys
                .iter()
                .map(|col| -> Result<(usize, &ColumnDef)> {
                    let idx = header2idx.get(&col.name as &str).ok_or_else(|| {
                        miette!(
                            "required header {} not found for relation {}",
                            col.name,
                            relation
                        )
                    })?;
                    Ok((*idx, col))
                })
                .try_collect()?;

            let val_indices: Vec<_> = if is_delete {
                vec![]
            } else {
                handle
                    .metadata
                    .non_keys
                    .iter()
                    .map(|col| -> Result<(usize, &ColumnDef)> {
                        let idx = header2idx.get(&col.name as &str).ok_or_else(|| {
                            miette!(
                                "required header {} not found for relation {}",
                                col.name,
                                relation
                            )
                        })?;
                        Ok((*idx, col))
                    })
                    .try_collect()?
            };

            for row in in_data.rows {
                let keys: Vec<_> = key_indices
                    .iter()
                    .map(|(i, col)| -> Result<DataValue> {
                        let v = row
                            .get(*i)
                            .ok_or_else(|| miette!("row too short: {:?}", row))?;
                        col.typing.coerce(v.clone(), cur_vld)
                    })
                    .try_collect()?;
                if is_delete {
                    write_import_tuple(&mut tx, &handle, keys, true)?;
                } else {
                    let vals: Vec<_> = val_indices
                        .iter()
                        .map(|(i, col)| -> Result<DataValue> {
                            let v = row
                                .get(*i)
                                .ok_or_else(|| miette!("row too short: {:?}", row))?;
                            col.typing.coerce(v.clone(), cur_vld)
                        })
                        .try_collect()?;
                    let mut tuple = keys;
                    tuple.extend(vals);
                    write_import_tuple(&mut tx, &handle, tuple, false)?;
                }
            }
        }
        tx.commit_tx()?;
        Ok(())
    }
    /// Backup the running database into an Sqlite file
    #[allow(unused_variables)]
    pub fn backup_db(&'s self, out_file: impl AsRef<Path>) -> Result<()> {
        #[cfg(feature = "storage-sqlite")]
        {
            // A backup is one portable file: rollback journal, no WAL sidecar.
            let sqlite_db = crate::new_cozo_sqlite_with_options(
                out_file,
                crate::SqliteOptions::single_file(),
            )?;
            if sqlite_db.relation_store_id.load(Ordering::SeqCst) != 0 {
                bail!("Cannot create backup: data exists in the target database.");
            }
            let mut tx = self.transact()?;
            let iter = tx.store_tx.range_scan(&[], &[0xFF]);
            sqlite_db.db.batch_put(iter)?;
            tx.commit_tx()?;
            Ok(())
        }
        #[cfg(not(feature = "storage-sqlite"))]
        bail!("backup requires the 'storage-sqlite' feature to be enabled")
    }
    /// Restore from an Sqlite backup
    #[allow(unused_variables)]
    pub fn restore_backup(&'s self, in_file: impl AsRef<Path>) -> Result<()> {
        // Graph-projection dirty-set hook (spec §3.4 row 13). Defensive: the
        // precondition below admits only an empty store, in which no relation
        // exists to project. But the restore writes through `batch_put`,
        // outside any `SessionTx`, so no dirty set could ever see it — and the
        // check runs after this point, on an error path a caller may ignore.
        self.graph_projections.invalidate_all();
        let _fts_restore = self.fts_doc_stats_cache.raw_write();
        #[cfg(feature = "storage-sqlite")]
        {
            let sqlite_db = crate::new_cozo_sqlite_with_options(
                in_file,
                crate::SqliteOptions::keep_file_mode(),
            )?;
            let mut s_tx = sqlite_db.transact()?;
            {
                let mut tx = self.transact()?;
                let store_id = tx.relation_store_id.load(Ordering::SeqCst);
                if store_id != 0 {
                    bail!(
                        "Cannot restore backup: data exists in the current database. \
                You can only restore into a new database (store id: {}).",
                        store_id
                    );
                }
                tx.commit_tx()?;
            }
            let iter = s_tx.store_tx.total_scan();
            self.db.batch_put(iter)?;
            s_tx.commit_tx()?;
            // Raw restore bypasses SessionTx, so re-seed every in-memory
            // high-water mark, not only the transaction-time clock.
            self.load_last_ids()?;
            Ok(())
        }
        #[cfg(not(feature = "storage-sqlite"))]
        bail!("backup requires the 'storage-sqlite' feature to be enabled")
    }
    /// Import data from relations in a backup file.
    /// The target stored relations must already exist in the database, and it must not
    /// have any associated indices. If you want to import into relations with indices,
    /// use [Db::import_relations].
    ///
    /// Note that triggers and callbacks are _not_ run for the relations, if any exists.
    /// If you need to activate triggers or callbacks, use queries with parameters.
    #[allow(unused_variables)]
    pub fn import_from_backup(
        &'s self,
        in_file: impl AsRef<Path>,
        relations: &[String],
    ) -> Result<()> {
        // A concurrent writer's storage conflict surfaces as `tx::conflict`
        // (mnestic fork, runtime/conflict.rs).
        self.import_from_backup_inner(in_file.as_ref(), relations)
            .map_err(|e| crate::runtime::conflict::classify(e, false))
    }

    fn import_from_backup_inner(&'s self, in_file: &Path, relations: &[String]) -> Result<()> {
        #[cfg(not(feature = "storage-sqlite"))]
        bail!("backup requires the 'storage-sqlite' feature to be enabled");

        #[cfg(feature = "storage-sqlite")]
        {
            let source_db = crate::new_cozo_sqlite_with_options(
                in_file,
                crate::SqliteOptions::keep_file_mode(),
            )?;
            let mut src_tx = source_db.transact()?;

            // Inspect whether any requested relation is TxTime before acquiring
            // destination locks so TxTime restores take exclusive writer
            // admission and write relation locks cleanly without lock inversion.
            let mut any_txtime = false;
            for relation in relations {
                if relation.contains(':') {
                    bail!(ImportIntoIndex(relation.to_string()))
                }
                let src_handle = src_tx.get_relation(relation, false)?;
                if src_handle.has_txtime() {
                    any_txtime = true;
                }
            }

            let _exclusive_admission = if any_txtime {
                Some(
                    self.writer_admission
                        .write_with_poison(&Poison::default())?,
                )
            } else {
                None
            };
            let _writer_admission = if any_txtime {
                None
            } else {
                self.admit_writer(true, &Poison::default())?
            };
            let rel_names = relations.iter().map(SmartString::from).collect_vec();
            let locks = self.obtain_relation_locks(rel_names.iter());
            let _write_guards = if any_txtime {
                locks
                    .iter()
                    .map(|l| l.write_with_poison(&Poison::default()))
                    .collect::<Result<Vec<_>>>()?
            } else {
                vec![]
            };
            let _read_guards = if any_txtime {
                vec![]
            } else {
                locks.iter().map(|l| l.read().unwrap()).collect_vec()
            };

            let mut dst_tx = self.transact_write()?;
            let mut max_imported_tt: i64 = 0;
            let mut max_gc_floor: i64 = 0;
            let mut stranded_handles: Vec<(RelationHandle, String)> = Vec::new();
            let mut imported_tt_rel_ids: Vec<u64> = Vec::new();

            for relation in relations {
                if relation.contains(':') {
                    bail!(ImportIntoIndex(relation.to_string()))
                }
                let src_handle = src_tx.get_relation(relation, false)?;
                let mut dst_handle = dst_tx.get_relation(relation, false)?;

                // mnestic fork (0.13.0, Part III §0): this path raw-puts the
                // source's KV rows after a key rewrite — no `coerce`, no
                // per-value type check — so it was the ONE user-reachable way
                // to put a value at rest that violates its column's declared
                // type (a backed-up Float restored into a declared-Int column).
                // Every query-path write coerces; this restore must not be the
                // hole. Full-metadata equality is deliberately stricter than
                // the type argument needs (names and defaults too): a restore
                // across renamed columns is ambiguous about intent, and
                // refusing loudly beats guessing.
                #[derive(Debug, Error, Diagnostic)]
                #[error(
                    "cannot import relation '{0}' from backup: the source and destination \
                     schemas differ"
                )]
                #[diagnostic(code(tx::import_schema_mismatch))]
                #[diagnostic(help(
                    "the backup path copies raw rows without type coercion, so the schemas \
                     must match exactly (column names, types and defaults); re-create the \
                     destination relation with the source schema, or re-ingest through a query"
                ))]
                struct ImportSchemaMismatch(String);

                ensure!(
                    src_handle.metadata == dst_handle.metadata,
                    ImportSchemaMismatch(relation.to_string())
                );

                // Graph-projection dirty-set hook (spec §3.4 row 8): the rows
                // below go straight to `store_tx.put`, bypassing the mutation
                // paths that would otherwise mark this relation.
                dst_tx.mark_dirty(&dst_handle);

                if dst_handle.has_txtime() || src_handle.has_txtime() {
                    let dst_lower = Tuple::default().encode_as_key(dst_handle.id);
                    let dst_upper = Tuple::default().encode_as_key(dst_handle.id.next());
                    if dst_tx
                        .store_tx
                        .range_scan(&dst_lower, &dst_upper)
                        .next()
                        .is_some()
                    {
                        bail!(HistoryImportNonEmpty(relation.to_string()));
                    }
                }

                if !dst_handle.indices.is_empty() {
                    #[derive(Debug, Error, Diagnostic)]
                    #[error("Cannot import data into relation {0} from backup as the relation has indices")]
                    #[diagnostic(code(tx::bare_import_with_indices))]
                    #[diagnostic(help("Use `import_relations()` instead"))]
                    pub(crate) struct RestoreIntoRelWithIndices(pub(crate) String);

                    bail!(RestoreIntoRelWithIndices(dst_handle.name.to_string()))
                }

                if dst_handle.access_level < AccessLevel::Protected {
                    bail!(InsufficientAccessLevel(
                        dst_handle.name.to_string(),
                        "data import".to_string(),
                        dst_handle.access_level
                    ));
                }

                stranded_handles.push((dst_handle.clone(), relation.clone()));

                let src_lower = Tuple::default().encode_as_key(src_handle.id);
                let src_upper = Tuple::default().encode_as_key(src_handle.id.next());
                let size_hint =
                    src_handle.metadata.keys.len() + src_handle.metadata.non_keys.len();
                let tt_kpos = if src_handle.has_txtime() {
                    Some(src_handle.metadata.keys.len() - 1)
                } else {
                    None
                };

                let data_it = src_tx.store_tx.range_scan(&src_lower, &src_upper).map(
                    |src_pair| -> Result<(Vec<u8>, Vec<u8>, Option<i64>)> {
                        let (mut src_k, mut src_v) = src_pair?;
                        let row_tt = if let Some(kpos) = tt_kpos {
                            let tuple = try_decode_tuple_from_kv(&src_k, &src_v, Some(size_hint))?;
                            match tuple.get(kpos) {
                                Some(DataValue::Validity(v)) => Some(v.timestamp.0 .0),
                                _ => bail!(HistoryImportInvalidTt(format!(
                                    "corrupt tt value in backup relation '{relation}'"
                                ))),
                            }
                        } else {
                            None
                        };
                        dst_handle.amend_key_prefix(&mut src_k);
                        dst_handle.amend_key_prefix(&mut src_v);
                        Ok((src_k, src_v, row_tt))
                    },
                );
                for result in data_it {
                    let (key, val, row_tt) = result?;
                    if let Some(tt_us) = row_tt {
                        ensure!(
                            tt_us >= 0 && tt_us != i64::MAX,
                            HistoryImportInvalidTt(format!(
                                "invalid tt {tt_us} in backup relation '{relation}'"
                            ))
                        );
                        max_imported_tt = max_imported_tt.max(tt_us);
                    }
                    dst_tx.store_tx.put(&key, &val)?;
                }

                if dst_handle.has_txtime() {
                    imported_tt_rel_ids.push(dst_handle.id.0);
                    if let Some(floor) = src_handle.tt_gc_floor {
                        ensure!(
                            floor >= 0 && floor != i64::MAX,
                            HistoryImportInvalidGcFloor(
                                relation.clone(),
                                format!("invalid gc_floor {floor} in backup")
                            )
                        );
                        max_gc_floor = max_gc_floor.max(floor);
                    }
                    if dst_handle.tt_gc_floor != src_handle.tt_gc_floor {
                        dst_handle.tt_gc_floor = src_handle.tt_gc_floor;
                        persist_relation_handle(&mut dst_tx, &dst_handle)?;
                    }
                }
            }

            if any_txtime {
                let src_hwm = src_tx.read_persisted_tt_hwm()?.unwrap_or(0);
                src_tx.commit_tx()?;
                {
                    let _tt_guard = self
                        .tt_commit_lock
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    let _invalidate_builds = InvalidateTtBuildsOnDrop {
                        registry: &self.tt_index_builds,
                        ids: &imported_tt_rel_ids,
                    };
                    let existing_persisted = dst_tx.read_persisted_tt_hwm()?;
                    let existing_hwm = existing_persisted.unwrap_or(0);
                    let new_hwm = existing_hwm
                        .max(src_hwm)
                        .max(max_imported_tt)
                        .max(max_gc_floor);
                    if new_hwm > existing_hwm || (new_hwm > 0 && existing_persisted.is_none()) {
                        dst_tx
                            .store_tx
                            .put_externally_serialized(&tt_hwm_key(), &new_hwm.to_be_bytes())?;
                    }
                    if !dst_tx.dirty_relations.is_empty() {
                        self.graph_projections
                            .begin_commit(&dst_tx.dirty_relations);
                        dst_tx.commit_inflight = true;
                    }
                    let commit_res = dst_tx.store_tx.commit();
                    if dst_tx.commit_inflight {
                        dst_tx.commit_inflight = false;
                        self.graph_projections
                            .finish_commit(&dst_tx.dirty_relations);
                        dst_tx.dirty_relations.clear();
                    }
                    commit_res?;
                    self.tt_recent_mutations.invalidate_all();
                    if new_hwm > 0 {
                        self.tt_clock.seed(Some(new_hwm));
                    }
                }
                self.graph_projections.invalidate_all();
                for (handle, relation) in &stranded_handles {
                    warn_if_indexes_stranded(handle, relation, "backup restore into");
                }
                self.flush_warnings();
                Ok(())
            } else {
                for (handle, relation) in &stranded_handles {
                    warn_if_indexes_stranded(handle, relation, "backup restore into");
                }
                self.flush_warnings();
                src_tx.commit_tx()?;
                dst_tx.commit_tx()
            }
        }
    }
    /// Register a custom fixed rule implementation.
    pub fn register_fixed_rule<R>(&self, name: String, rule_impl: R) -> Result<()>
    where
        R: FixedRule + 'static,
    {
        match self.fixed_rules.write().unwrap().entry(name) {
            Entry::Vacant(ent) => {
                ent.insert(Arc::new(Box::new(rule_impl)));
                Ok(())
            }
            Entry::Occupied(ent) => {
                bail!(
                    "A fixed rule with the name {} is already registered",
                    ent.key()
                )
            }
        }
    }

    /// Unregister a custom fixed rule implementation.
    pub fn unregister_fixed_rule(&self, name: &str) -> Result<bool> {
        if DEFAULT_FIXED_RULES.contains_key(name) {
            bail!("Cannot unregister builtin fixed rule {}", name);
        }
        Ok(self.fixed_rules.write().unwrap().remove(name).is_some())
    }

    /// Register a custom aggregate — a user-supplied ⊕ operator usable in
    /// rule heads by `name` (mnestic fork, provenance semirings R0b; see
    /// `RegisteredAggr` for the registrant's contract). With
    /// `is_meet = true` the aggregate is admitted into recursive rules — the
    /// ⊕ MUST then be an absorptive semilattice operation. Builtin names are
    /// reserved (the parser tries builtins first, so shadowing would be
    /// silent); duplicate registrations error — unregister first to replace
    /// (programs already parsed keep their factory `Arc`).
    pub fn register_custom_aggr<F>(&self, name: String, is_meet: bool, factory: F) -> Result<()>
    where
        F: Fn() -> Box<dyn crate::data::aggr::MeetAggrObj> + Send + Sync + 'static,
    {
        if crate::data::aggr::parse_aggr(&name).is_some() {
            bail!(
                "Cannot register custom aggregate {}: builtin names are reserved",
                name
            );
        }
        if crate::data::expr::get_op(&name).is_some() {
            // antichain-bounded-meet spec §3.1: builtin FUNCTION names are
            // reserved too — the namespaces are technically separate, which
            // would make the collision silent (one token, two semantics).
            bail!(
                "Cannot register custom aggregate {}: builtin function names are reserved",
                name
            );
        }
        let name_ok = !name.is_empty()
            && name.chars().next().unwrap().is_ascii_lowercase()
            && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_');
        if !name_ok {
            bail!(
                "Cannot register custom aggregate {}: the name must be a lowercase identifier, or the grammar can never reach it",
                name
            );
        }
        // Fixed lock order (custom_aggrs, then custom_bounded_meets) in both
        // registration paths: closes the cross-registry TOCTOU without
        // deadlock risk.
        let mut aggrs = self.custom_aggrs.write().unwrap();
        if self
            .custom_bounded_meets
            .read()
            .unwrap()
            .contains_key(&name)
        {
            bail!(
                "A custom bounded-meet aggregate with the name {} is already registered",
                name
            );
        }
        match aggrs.entry(name) {
            Entry::Vacant(ent) => {
                ent.insert(crate::data::aggr::RegisteredAggr {
                    is_meet,
                    factory: Arc::new(factory),
                });
                Ok(())
            }
            Entry::Occupied(ent) => {
                bail!(
                    "A custom aggregate with the name {} is already registered",
                    ent.key()
                )
            }
        }
    }

    /// Unregister a custom aggregate. Programs already parsed keep working
    /// (they hold the factory `Arc`); future parses no longer resolve it.
    pub fn unregister_custom_aggr(&self, name: &str) -> Result<bool> {
        Ok(self.custom_aggrs.write().unwrap().remove(name).is_some())
    }

    /// Register a dominance bounded-meet aggregate (mnestic fork, spec
    /// `docs/specs/antichain-bounded-meet.md`): the head form `name(operand)`
    /// keeps, per group, the antichain (non-dominated / Pareto set) of
    /// operands under `dominates`, each survivor as its own output row.
    ///
    /// `dominates` MUST be a strict partial order (irreflexive + transitive)
    /// and pure, and must not panic; debug builds probe irreflexivity and
    /// asymmetry on encountered values. It receives ONLY the aggregated
    /// operand — pack every field it inspects. `max_survivors` is a
    /// mandatory resource guard: a group's non-dominated set exceeding it is
    /// a loud error, never a silent truncation. Builtin aggregate AND
    /// builtin function names are reserved; duplicates error (unregister
    /// first to replace; parsed programs keep their `Arc`). In-memory and
    /// `Db`-scoped: persisted output rows are plain data, readable after
    /// reopen with no re-registration, but re-running the query then needs
    /// the registration again. Nothing fingerprints the algebra — version
    /// names like schemas (e.g. `antichain_authority_v2`).
    pub fn register_bounded_meet_aggr<F>(
        &self,
        name: String,
        dominates: F,
        max_survivors: usize,
    ) -> Result<()>
    where
        F: Fn(&DataValue, &DataValue) -> bool + Send + Sync + 'static,
    {
        if crate::data::aggr::parse_aggr(&name).is_some() {
            bail!(
                "Cannot register bounded-meet aggregate {}: builtin names are reserved",
                name
            );
        }
        if crate::data::expr::get_op(&name).is_some() {
            bail!(
                "Cannot register bounded-meet aggregate {}: builtin function names are reserved",
                name
            );
        }
        let name_ok = !name.is_empty()
            && name.chars().next().unwrap().is_ascii_lowercase()
            && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_');
        if !name_ok {
            bail!(
                "Cannot register bounded-meet aggregate {}: the name must be a lowercase identifier, or the grammar can never reach it",
                name
            );
        }
        if max_survivors < 1 {
            bail!(
                "Cannot register bounded-meet aggregate {}: max_survivors must be at least 1",
                name
            );
        }
        // Same fixed lock order as register_custom_aggr (custom_aggrs first):
        // the read guard is held across the insert to close the TOCTOU.
        let aggrs = self.custom_aggrs.read().unwrap();
        if aggrs.contains_key(&name) {
            bail!(
                "A custom aggregate with the name {} is already registered",
                name
            );
        }
        match self.custom_bounded_meets.write().unwrap().entry(name) {
            Entry::Vacant(ent) => {
                ent.insert(crate::data::aggr::RegisteredBoundedMeet {
                    dominates: Arc::new(dominates),
                    max_survivors,
                });
                Ok(())
            }
            Entry::Occupied(ent) => {
                bail!(
                    "A custom bounded-meet aggregate with the name {} is already registered",
                    ent.key()
                )
            }
        }
    }

    /// Unregister a dominance bounded-meet aggregate. Programs already
    /// parsed keep working (they hold the registration by value); future
    /// parses no longer resolve it.
    pub fn unregister_bounded_meet_aggr(&self, name: &str) -> Result<bool> {
        Ok(self
            .custom_bounded_meets
            .write()
            .unwrap()
            .remove(name)
            .is_some())
    }

    /// Register callback channel to receive changes when the requested relation are successfully committed.
    /// The returned ID can be used to unregister the callback channel.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn register_callback(
        &self,
        relation: &str,
        capacity: Option<usize>,
    ) -> (u32, Receiver<(CallbackOp, NamedRows, NamedRows)>) {
        let (sender, receiver) = if let Some(c) = capacity {
            bounded(c)
        } else {
            unbounded()
        };
        let cb = CallbackDeclaration {
            dependent: SmartString::from(relation),
            sender,
        };

        let mut guard = self.event_callbacks.write().unwrap();
        let new_id = self.callback_count.fetch_add(1, Ordering::SeqCst);
        guard
            .1
            .entry(SmartString::from(relation))
            .or_default()
            .insert(new_id);

        guard.0.insert(new_id, cb);
        (new_id, receiver)
    }

    /// Unregister callbacks/channels to run when changes to relations are committed.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn unregister_callback(&self, id: u32) -> bool {
        let mut guard = self.event_callbacks.write().unwrap();
        let ret = guard.0.remove(&id);
        if let Some(cb) = &ret {
            guard.1.get_mut(&cb.dependent).unwrap().remove(&id);

            if guard.1.get(&cb.dependent).unwrap().is_empty() {
                guard.1.remove(&cb.dependent);
            }
        }
        ret.is_some()
    }

    fn statement_has_no_native_locks(tx: &SessionTx<'_>, program: &InputProgram) -> bool {
        match &program.out_opts.store_relation {
            None => true,
            Some((_, RelationOp::Create | RelationOp::Replace, _)) => false,
            Some((relation, _, _)) => tx.get_relation(&relation.name, false)
                .is_ok_and(|handle| handle.is_tt_only()),
        }
    }

    pub(crate) fn admit_writer(&self, write: bool, poison: &Poison) -> Result<Option<crate::runtime::relation_lock::RelationGuard<'_>>> {
        if !write { return Ok(None); }
        #[cfg(feature = "test-hooks")]
        let admission = crate::measurement::Span::new("transaction_admission");
        let guard = if self.db.supports_concurrent_writers() {
            self.writer_admission.read_with_poison(poison)?
        } else {
            self.writer_admission.write_with_poison(poison)?
        };
        #[cfg(feature = "test-hooks")]
        admission.finish();
        Ok(Some(guard))
    }

    // Single-writer backends already hold the exclusive writer gate on
    // standalone operations. Multi-writer backends hold this only while
    // obtaining their relation guards, never throughout backfill or the
    // subsequent storage/TT critical section.
    pub(crate) fn admit_relation_maintenance(&self, poison: &Poison) -> Result<Option<crate::runtime::relation_lock::RelationGuard<'_>>> {
        if self.db.supports_concurrent_writers() {
            #[cfg(feature = "test-hooks")]
            let admission = crate::measurement::Span::new("maintenance_admission");
            let guard = self.writer_admission.write_with_poison(poison)?;
            #[cfg(feature = "test-hooks")]
            admission.finish();
            Ok(Some(guard))
        } else { Ok(None) }
    }

    pub(crate) fn obtain_relation_locks<'a, T: Iterator<Item = &'a SmartString<LazyCompact>>>(
        &'s self,
        mut rels: T,
    ) -> Vec<Arc<RelationLock>> {
        // No names (every read-only query): no lock-map access at all.
        let Some(first) = rels.next() else {
            return Vec::new();
        };
        let Some(second) = rels.next() else {
            // Single relation, the common case: no BTreeSet allocation.
            if let Some(lock) = self.relation_locks.read().unwrap().get(first) {
                return vec![lock.clone()];
            }
            let mut locks = self.relation_locks.write().unwrap();
            return vec![locks.entry(first.clone()).or_default().clone()];
        };
        // Canonical order and deduplication must hold even when only some names
        // already exist. Partitioning existing/missing locks inverted order.
        let mut names = BTreeSet::from([first, second]);
        names.extend(rels);
        {
            let locks = self.relation_locks.read().unwrap();
            if names.iter().all(|name| locks.contains_key(*name)) {
                return names.iter().map(|name| locks[*name].clone()).collect();
            }
        }
        let mut locks = self.relation_locks.write().unwrap();
        names.into_iter().map(|name| locks.entry(name.clone()).or_default().clone()).collect()
    }

    fn compact_relation(&'s self) -> Result<()> {
        let l = Tuple::default().encode_as_key(RelationId(0));
        let u = vec![DataValue::Bot].encode_as_key(RelationId(u64::MAX));
        self.db.range_compact(&l, &u)?;
        Ok(())
    }

    fn load_last_ids(&'s self) -> Result<()> {
        let mut tx = self.transact_write()?;
        let persisted = tx.init_storage()?.0;
        let (observed, collisions) = tx.relation_id_census()?;
        self.relation_store_id
            .store(persisted.max(observed), Ordering::Release);
        for (id, names) in collisions {
            let names = names.join(", ");
            log::error!(
                "relation-id collision detected at open: id {id} is shared by {names}; \
                 do NOT run ::repair_corrupt on these relations because it can delete valid rows; \
                 restore the original backup into a fresh store with a fixed mnestic build"
            );
            // The log line alone went unread for seven months on a host that
            // embeds the engine. `::warnings` is the surface a host can read.
            self.record_warning(QueryWarning {
                code: "storage.relation_id_collision",
                message: format!(
                    "storage id {id} is shared by relations {names}: each reads and writes the others' rows"
                ),
                hint: "do not run ::repair_corrupt, ::remove or an index drop on any of them \
                       before each relation's own rows are copied out: removing one deletes \
                       the key range they share"
                    .to_string(),
            });
        }
        // Seed the tt commit clock (mnestic fork, bitemporality step 2):
        // max(persisted high-water mark, wall clock).
        self.tt_clock.seed(tx.read_persisted_tt_hwm()?);
        tx.commit_tx()?;
        Ok(())
    }

    /// The transaction-time commit clock (mnestic fork; test/introspection
    /// access — production allocation goes through `commit_tx_with_tt`).
    #[allow(dead_code)]
    pub(crate) fn tt_clock(&self) -> &TtClock {
        &self.tt_clock
    }
    pub(crate) fn transact(&'s self) -> Result<SessionTx<'s>> {
        // Read the watermark BEFORE opening the storage transaction: opening
        // is pinning, and the protocol's correctness rests on the capture
        // being sequenced before the snapshot (graph_projection.rs §3.3). A
        // struct-literal field would be evaluated in source order, which is
        // too easy to reorder by accident — hence the separate binding.
        let watermark = self.graph_projections.watermark();
        let tt_pre_seq = self.tt_recent_mutations.seq();
        let fts_stats = self.fts_doc_stats_cache.transaction();
        let ret = SessionTx {
            store_tx: Box::new(self.db.transact(false)?),
            temp_store_tx: self.temp_db.transact(true)?,
            relation_store_id: self.relation_store_id.clone(),
            temp_store_id: Default::default(),
            tokenizers: self.tokenizers.clone(),
            fts_stats,
            fts_persist: self.fts_persist.clone(),
            fts_pending: Default::default(),
            hnsw_deferred: self.hnsw_deferred.clone(),
            hnsw_deferred_reserved: Default::default(),
            hnsw_deferred_mark_on_commit: Default::default(),
            hnsw_deferred_released_on_commit: Default::default(),
            hnsw_mutations_incomplete: 0,
            keyed_access: self.enable_keyed_access.load(Ordering::Relaxed),
            tt_clock: self.tt_clock.clone(),
            tt_commit_lock: self.tt_commit_lock.clone(),
            tt_commit_queue: self.tt_commit_queue.clone(),
            tt_recent_mutations: self.tt_recent_mutations.clone(),
            tt_pre_seq,
            supports_concurrent_writers: self.db.supports_concurrent_writers(),
            pending_tt_writes: Vec::new(),
            tt_hwm_dirty: false,
            pending_tt_evicts: Vec::new(),
            tt_commit_failed: false,
            tt_index_builds: self.tt_index_builds.clone(),
            preparing_tt_index: false,
            prepared_tt_index: None,
            defer_tt_cleanup: false,
            tt_cleanup_ranges: Vec::new(),
            reconciled_tt_relations: Default::default(),
            script_deadline: None,
            script_cancellation: None,
            script_mem_limit: None,
            projections: self.graph_projections.clone(),
            watermark,
            dirty_relations: Default::default(),
            begun_commit_relations: Default::default(),
            commit_inflight: false,
            tt_trigger_executor: None,
            suppress_tt_triggers: false,
        };
        Ok(ret)
    }
    pub(crate) fn transact_write(&'s self) -> Result<SessionTx<'s>> {
        // See `transact`: the watermark capture must precede the pin.
        let watermark = self.graph_projections.watermark();
        let tt_pre_seq = self.tt_recent_mutations.seq();
        let fts_stats = self.fts_doc_stats_cache.transaction();
        let ret = SessionTx {
            store_tx: Box::new(self.db.transact(true)?),
            temp_store_tx: self.temp_db.transact(true)?,
            relation_store_id: self.relation_store_id.clone(),
            temp_store_id: Default::default(),
            tokenizers: self.tokenizers.clone(),
            fts_stats,
            fts_persist: self.fts_persist.clone(),
            fts_pending: Default::default(),
            hnsw_deferred: self.hnsw_deferred.clone(),
            hnsw_deferred_reserved: Default::default(),
            hnsw_deferred_mark_on_commit: Default::default(),
            hnsw_deferred_released_on_commit: Default::default(),
            hnsw_mutations_incomplete: 0,
            keyed_access: self.enable_keyed_access.load(Ordering::Relaxed),
            tt_clock: self.tt_clock.clone(),
            tt_commit_lock: self.tt_commit_lock.clone(),
            tt_commit_queue: self.tt_commit_queue.clone(),
            tt_recent_mutations: self.tt_recent_mutations.clone(),
            tt_pre_seq,
            supports_concurrent_writers: self.db.supports_concurrent_writers(),
            pending_tt_writes: Vec::new(),
            tt_hwm_dirty: false,
            pending_tt_evicts: Vec::new(),
            tt_commit_failed: false,
            tt_index_builds: self.tt_index_builds.clone(),
            preparing_tt_index: false,
            prepared_tt_index: None,
            defer_tt_cleanup: false,
            tt_cleanup_ranges: Vec::new(),
            reconciled_tt_relations: Default::default(),
            script_deadline: None,
            script_cancellation: None,
            script_mem_limit: None,
            projections: self.graph_projections.clone(),
            watermark,
            dirty_relations: Default::default(),
            begun_commit_relations: Default::default(),
            commit_inflight: false,
            tt_trigger_executor: Some(self),
            suppress_tt_triggers: false,
        };
        Ok(ret)
    }

    pub(crate) fn execute_single_program(
        &'s self,
        p: InputProgram,
        tx: &mut SessionTx<'_>,
        cleanups: &mut Vec<(Vec<u8>, Vec<u8>)>,
        cur_vld: ValidityTs,
        callback_targets: &BTreeSet<SmartString<LazyCompact>>,
        callback_collector: &mut CallbackCollector,
    ) -> Result<NamedRows> {
        #[allow(unused_variables)]
        let sleep_opt = p.out_opts.sleep;
        let (q_res, q_cleanups) =
            self.run_query(tx, p, cur_vld, callback_targets, callback_collector, true)?;
        cleanups.extend(q_cleanups);
        #[cfg(not(target_arch = "wasm32"))]
        if let Some(secs) = sleep_opt {
            thread::sleep(Duration::from_micros((secs * 1000000.) as u64));
        }
        Ok(q_res)
    }

    fn execute_single(
        &'s self,
        cur_vld: ValidityTs,
        p: InputProgram,
        read_only: bool,
        outer_deadline: Option<Instant>,
        outer_mem_limit: Option<usize>,
    ) -> Result<NamedRows, Report> {
        let mut callback_collector = BTreeMap::new();
        let write_lock_names = p.needs_write_lock();
        let is_write = write_lock_names.is_some();
        if read_only && is_write {
            bail!("write lock required for read-only query");
        }
        let block_deadline = p.out_opts.timeout.and_then(|seconds|
            budget_now().and_then(|start| deadline_from_secs(start, seconds)));
        let outer_deadline = outer_deadline.into_iter().chain(block_deadline).min();
        let admission_poison = Poison { deadline: outer_deadline, ..Default::default() };
        #[cfg(feature = "test-hooks")]
        let admission = is_write.then(|| crate::measurement::Span::new("relation_read_admission"));
        let writer_admission = self.admit_writer(is_write, &admission_poison)?;
        let write_lock = self.obtain_relation_locks(write_lock_names.iter());
        let _write_lock_guards = if is_write {
            let guard = write_lock[0].read_with_poison(&admission_poison)?;
            #[cfg(feature = "test-hooks")]
            admission.unwrap().finish();
            Some(guard)
        } else {
            None
        };
        let callback_targets = if is_write {
            self.current_callback_targets()
        } else {
            Default::default()
        };
        let mut cleanups = vec![];
        let res;
        {
            let mut tx = if is_write {
                self.transact_write()?
            } else {
                self.transact()?
            };
            // Carry the whole-script wall-clock + memory budgets on the tx so
            // run_query (and any triggers it fires) honour them (mnestic fork,
            // query budget + memory budget).
            tx.script_deadline = outer_deadline;
            tx.script_mem_limit = outer_mem_limit;

            let outcome = (|| {
                let res = self.execute_single_program(
                    p,
                    &mut tx,
                    &mut cleanups,
                    cur_vld,
                    &callback_targets,
                    &mut callback_collector,
                )?;
                for (lower, upper) in cleanups {
                    tx.store_tx.del_range_from_persisted(&lower, &upper)?;
                }
                tx.commit_tx()?;
                Ok(res)
            })();
            // A concurrent writer's failure surfaces as `tx::conflict`
            // (mnestic fork, runtime/conflict.rs).
            res = outcome.map_err(|e| tx.classify_failure(e))?;
        }
        drop(_write_lock_guards);
        drop(writer_admission);
        #[cfg(not(target_arch = "wasm32"))]
        if !callback_collector.is_empty() {
            self.send_callbacks(callback_collector)
        }

        Ok(res)
    }
    fn explain_compiled(
        &self,
        strata: &[CompiledProgram],
        advisory: Option<String>,
    ) -> Result<NamedRows> {
        let mut ret: Vec<JsonValue> = vec![];
        const STRATUM: &str = "stratum";
        const ATOM_IDX: &str = "atom_idx";
        const OP: &str = "op";
        const RULE_IDX: &str = "rule_idx";
        const RULE_NAME: &str = "rule";
        const REF_NAME: &str = "ref";
        const OUT_BINDINGS: &str = "out_relation";
        const JOINS_ON: &str = "joins_on";
        const FILTERS: &str = "filters/expr";

        let headers = vec![
            STRATUM.to_string(),
            RULE_IDX.to_string(),
            RULE_NAME.to_string(),
            ATOM_IDX.to_string(),
            OP.to_string(),
            REF_NAME.to_string(),
            JOINS_ON.to_string(),
            FILTERS.to_string(),
            OUT_BINDINGS.to_string(),
        ];

        for (stratum, p) in strata.iter().enumerate() {
            let mut clause_idx = -1;
            for (rule_name, v) in p {
                match v {
                    CompiledRuleSet::Rules(rules) => {
                        for CompiledRule { aggr, relation, .. } in rules.iter() {
                            clause_idx += 1;
                            let mut ret_for_relation = vec![];
                            let mut rel_stack = vec![relation];
                            let mut idx = 0;
                            let mut atom_type = "out";
                            for (a, _) in aggr.iter().flatten() {
                                if a.is_meet {
                                    if atom_type == "out" {
                                        atom_type = "meet_aggr_out";
                                    }
                                } else if a.is_bounded_meet {
                                    if atom_type == "out" {
                                        atom_type = "bounded_meet_aggr_out";
                                    }
                                } else {
                                    atom_type = "aggr_out";
                                }
                            }

                            ret_for_relation.push(json!({
                                STRATUM: stratum,
                                ATOM_IDX: idx,
                                OP: atom_type,
                                RULE_IDX: clause_idx,
                                RULE_NAME: rule_name.to_string(),
                                OUT_BINDINGS: relation.bindings_after_eliminate().into_iter().map(|v| v.to_string()).collect_vec()
                            }));
                            idx += 1;

                            while let Some(rel) = rel_stack.pop() {
                                // mnestic (join-reorder, 0.10.5): flag a join that
                                // shares no bound variables with its left input as a
                                // Cartesian step, so an N-way blow-up is visible in
                                // the plan (the greedy reorder also `log::warn`s).
                                let mut is_cartesian = false;
                                let (atom_type, ref_name, joins_on, filters) = match rel {
                                    r @ RelAlgebra::Fixed(..) => {
                                        if r.is_unit() {
                                            continue;
                                        }
                                        ("fixed", json!(null), json!(null), json!(null))
                                    }
                                    RelAlgebra::TempStore(TempStoreRA {
                                        storage_key,
                                        filters,
                                        ..
                                    }) => (
                                        "load_mem",
                                        json!(storage_key.to_string()),
                                        json!(null),
                                        json!(filters.iter().map(|f| f.to_string()).collect_vec()),
                                    ),
                                    RelAlgebra::Stored(StoredRA {
                                        storage, filters, ..
                                    }) => (
                                        "load_stored",
                                        json!(format!(":{}", storage.name)),
                                        json!(null),
                                        json!(filters.iter().map(|f| f.to_string()).collect_vec()),
                                    ),
                                    RelAlgebra::StoredWithValidity(StoredWithValidityRA {
                                        storage,
                                        filters,
                                        historical_scan_limit,
                                        ..
                                    }) => (
                                        if historical_scan_limit.is_some() {
                                            "load_stored_history"
                                        } else {
                                            "load_stored_with_validity"
                                        },
                                        json!(format!(":{}", storage.name)),
                                        json!(null),
                                        json!(filters.iter().map(|f| f.to_string()).collect_vec()),
                                    ),
                                    RelAlgebra::StoredBitemporal(
                                        crate::query::ra::StoredBitemporalRA {
                                            storage,
                                            filters,
                                            ..
                                        },
                                    ) => (
                                        "load_stored_bitemporal",
                                        json!(format!(":{}", storage.name)),
                                        json!(null),
                                        json!(filters.iter().map(|f| f.to_string()).collect_vec()),
                                    ),
                                    RelAlgebra::Join(inner) => {
                                        if inner.left.is_unit() {
                                            rel_stack.push(&inner.right);
                                            continue;
                                        }
                                        let t = inner.join_type(self.enable_keyed_access.load(Ordering::Relaxed));
                                        let InnerJoin {
                                            left,
                                            right,
                                            joiner,
                                            ..
                                        } = inner.as_ref();
                                        is_cartesian = joiner.left_keys.is_empty();
                                        rel_stack.push(left);
                                        rel_stack.push(right);
                                        let mut seek_pairs = joiner.as_map();
                                        let mut checked_pairs = Vec::new();
                                        // A point join seeks on the key and checks the
                                        // other pairs on the found row. For a temporal
                                        // relation the key is the plain key: the seek
                                        // never includes a temporal column.
                                        let seek_key_len = match (t, right) {
                                            ("stored_point_join", RelAlgebra::Stored(stored)) => {
                                                Some(stored.storage.metadata.keys.len())
                                            }
                                            (
                                                "stored_vld_point_join" | "stored_history_point_join",
                                                RelAlgebra::StoredWithValidity(stored),
                                            ) => Some(stored.storage.metadata.keys.len().saturating_sub(1)),
                                            ("stored_bt_point_join", RelAlgebra::StoredBitemporal(stored)) => {
                                                Some(stored.storage.metadata.keys.len().saturating_sub(2))
                                            }
                                            _ => None,
                                        };
                                        if let Some(seek_key_len) = seek_key_len {
                                            let (_, positions) = joiner.join_indices(
                                                &left.bindings_after_eliminate(),
                                                &right.bindings_after_eliminate(),
                                            )?;
                                            for ((l, r), pos) in joiner.left_keys.iter()
                                                .zip(&joiner.right_keys).zip(positions) {
                                                if pos >= seek_key_len {
                                                    seek_pairs.remove(l.name.as_str());
                                                    checked_pairs.push(format!("{} == {}", l, r));
                                                }
                                            }
                                        }
                                        let checked = if checked_pairs.is_empty() { json!(null) }
                                            else { json!(checked_pairs) };
                                        (t, json!(null), json!(seek_pairs), checked)
                                    }
                                    RelAlgebra::NegJoin(inner) => {
                                        let t = inner.join_type(self.enable_keyed_access.load(Ordering::Relaxed));
                                        let NegJoin {
                                            left,
                                            right,
                                            joiner,
                                            ..
                                        } = inner.as_ref();
                                        rel_stack.push(left);
                                        rel_stack.push(right);
                                        (t, json!(null), json!(joiner.as_map()), json!(null))
                                    }
                                    RelAlgebra::Reorder(ReorderRA { relation, .. }) => {
                                        rel_stack.push(relation);
                                        ("reorder", json!(null), json!(null), json!(null))
                                    }
                                    RelAlgebra::Filter(FilteredRA {
                                        parent,
                                        filters: pred,
                                        ..
                                    }) => {
                                        rel_stack.push(parent);
                                        (
                                            "filter",
                                            json!(null),
                                            json!(null),
                                            json!(pred.iter().map(|f| f.to_string()).collect_vec()),
                                        )
                                    }
                                    RelAlgebra::Unification(UnificationRA {
                                        parent,
                                        binding,
                                        expr,
                                        is_multi,
                                        ..
                                    }) => {
                                        rel_stack.push(parent);
                                        (
                                            if *is_multi { "multi-unify" } else { "unify" },
                                            json!(binding.name),
                                            json!(null),
                                            json!(expr.to_string()),
                                        )
                                    }
                                    RelAlgebra::HnswSearch(HnswSearchRA {
                                        hnsw_search, ..
                                    }) => (
                                        if hnsw_search.tx_valid_at.is_some() {
                                            "hnsw_history_scan"
                                        } else {
                                            "hnsw_index"
                                        },
                                        json!(format!(":{}", hnsw_search.query.name)),
                                        json!(hnsw_search.query.name),
                                        json!(hnsw_search
                                            .filter
                                            .iter()
                                            .map(|f| f.to_string())
                                            .collect_vec()),
                                    ),
                                    RelAlgebra::FtsSearch(FtsSearchRA { fts_search, .. }) => (
                                        "fts_index",
                                        json!(format!(":{}", fts_search.query.name)),
                                        json!(fts_search.query.name),
                                        json!(fts_search
                                            .filter
                                            .iter()
                                            .map(|f| f.to_string())
                                            .collect_vec()),
                                    ),
                                    RelAlgebra::LshSearch(LshSearchRA { lsh_search, .. }) => (
                                        "lsh_index",
                                        json!(format!(":{}", lsh_search.query.name)),
                                        json!(lsh_search.query.name),
                                        json!(lsh_search
                                            .filter
                                            .iter()
                                            .map(|f| f.to_string())
                                            .collect_vec()),
                                    ),
                                };
                                let op_str = if is_cartesian {
                                    format!("{atom_type} (cartesian)")
                                } else {
                                    atom_type.to_string()
                                };
                                ret_for_relation.push(json!({
                                    STRATUM: stratum,
                                    ATOM_IDX: idx,
                                    OP: op_str,
                                    RULE_IDX: clause_idx,
                                    RULE_NAME: rule_name.to_string(),
                                    REF_NAME: ref_name,
                                    OUT_BINDINGS: rel.bindings_after_eliminate().into_iter().map(|v| v.to_string()).collect_vec(),
                                    JOINS_ON: joins_on,
                                    FILTERS: filters,
                                }));
                                idx += 1;
                            }
                            ret_for_relation.reverse();
                            ret.extend(ret_for_relation)
                        }
                    }
                    CompiledRuleSet::Fixed(_) => ret.push(json!({
                        STRATUM: stratum,
                        ATOM_IDX: 0,
                        OP: "algo",
                        RULE_IDX: 0,
                        RULE_NAME: rule_name.to_string(),
                    })),
                }
            }
        }

        // mnestic fork (query factorization): the detector advisory rides along
        // as a final row (op = `factorize_advisory`, message in the filters
        // column) so it is visible in `::explain` output as well as the log.
        if let Some(msg) = advisory {
            ret.push(json!({
                OP: "factorize_advisory",
                FILTERS: msg,
            }));
        }

        // mnestic fork (E8): surface full-scan joins on bound non-key /
        // unindexed columns in `::explain` alongside `factorize_advisory`.
        let keyed_access = self.enable_keyed_access.load(Ordering::Relaxed);
        for adv in collect_missing_index_advisories(strata, keyed_access) {
            ret.push(json!({
                OP: "missing_index_advisory",
                FILTERS: format!("{} — {}", adv.message, adv.hint),
            }));
        }

        let rows = ret
            .into_iter()
            .map(|m| {
                headers
                    .iter()
                    .map(|i| DataValue::from(m.get(i).unwrap_or(&JsonValue::Null)))
                    .collect_vec()
            })
            .collect_vec();

        Ok(NamedRows::new(headers, rows))
    }
    /// Build an HNSW index into the in-RAM temp store, then publish its data to
    /// the live store (mnestic fork). On engines that support SST ingest the
    /// finished, key-sorted graph is bulk-loaded via `ingest_sorted`, which
    /// bypasses the transaction write-batch overlay entirely; other engines fall
    /// back to the per-key temp->store flush.
    ///
    /// Ordering invariant: the index *data* is ingested here, while the index
    /// *metadata* `put` (written transactionally by `create_hnsw_index`) only
    /// becomes visible at the enclosing `commit_tx`. So the keys an index
    /// references always exist on disk before any reader can observe the index —
    /// never the reverse.
    fn build_and_publish_hnsw(
        &'s self,
        tx: &mut SessionTx<'_>,
        config: &HnswIndexConfig,
    ) -> Result<()> {
        let idx_id = tx.create_hnsw_index(config)?;
        if self.db.supports_sst_ingest() {
            let lower = Tuple::default().encode_as_key(idx_id);
            let upper = Tuple::default().encode_as_key(idx_id.next());
            self.db
                .ingest_sorted(tx.temp_store_tx.range_scan(&lower, &upper))?;
        } else {
            tx.flush_temp_index_to_store(idx_id)?;
        }
        Ok(())
    }

    /// Build an HNSW index WITHOUT holding the per-relation write lock during the
    /// (multi-minute) graph construction, so concurrent reads are never blocked
    /// (mnestic fork). The write lock is taken only briefly to set up the empty
    /// index relation (Phase A) and to reconcile + publish (Phase D); the heavy
    /// build and the SST bulk-load happen lock-free in between.
    ///
    /// Consistency: the build reads every vector from one read-transaction
    /// snapshot, so the bulk graph is self-consistent. Base-relation rows that
    /// change during the unlocked window are folded in by `reconcile_hnsw_index`
    /// under the Phase-D lock. Ordering: the index data is ingested (live) before
    /// its metadata is committed, so a reader can never observe the index before
    /// its keys exist. RocksDB only (requires SST ingest).
    fn create_hnsw_index_nonblocking(&'s self, config: &HnswIndexConfig) -> Result<()> {
        let admission_poison = Poison::default();
        let idx_full_name = SmartString::<LazyCompact>::from(format!(
            "{}:{}",
            config.base_relation, config.index_name
        ));
        // Serialise concurrent builds of the *same* index: publication is
        // deferred past the unlocked window, so `has_index` alone can't catch a
        // racing builder. The RAII guard clears the marker on every exit path.
        let _build_guard = {
            let mut set = self.index_builds_in_progress.lock().unwrap();
            if !set.insert(idx_full_name.clone()) {
                bail!("an index build for `{idx_full_name}` is already in progress");
            }
            IndexBuildGuard {
                set: self.index_builds_in_progress.clone(),
                name: idx_full_name,
            }
        };

        let rel_lock = self
            .obtain_relation_locks(iter::once(&config.base_relation))
            .pop()
            .unwrap();

        // PHASE A — consume a fresh id. Publishing the name here would
        // strand it on error or crash and block a subsequent build.
        let (base_id, schema, idx_handle, manifest, filter) = {
            let admission = self.admit_relation_maintenance(&admission_poison)?;
            let _guard = rel_lock.write_with_poison(&admission_poison)?;
            drop(admission);
            let mut tx = self.transact_write()?;
            let (base, idx_handle, manifest, filter) = tx.prepare_hnsw_index(config, true)?;
            tx.commit_tx()?;
            (base.id, base.metadata, idx_handle, manifest, filter)
        };
        // The name and its lock can survive a drop/recreate. Never apply
        // offsets, compiled filters or graph keys to a replacement relation.
        let check_base = |base: &RelationHandle| -> Result<()> {
            if base.id != base_id || base.metadata != schema {
                bail!("relation `{}` changed during HNSW build", config.base_relation);
            }
            Ok(())
        };
        let idx_id = idx_handle.id;
        let lower = Tuple::default().encode_as_key(idx_id);
        let upper = Tuple::default().encode_as_key(idx_id.next());
        let filter_ref = if filter.is_empty() {
            None
        } else {
            Some(&filter)
        };
        // Test seam: no lock held; the build snapshot has not been taken yet.
        #[cfg(feature = "test-hooks")]
        self.run_tt_index_build_fence("hnsw_before_snapshot");

        // PHASE B/C — NO lock: scan + build the graph in the in-RAM temp store,
        // then bulk-publish it into the live store via SST ingest. Every vector
        // read uses this read transaction's single snapshot, so the graph is
        // self-consistent; mutations after this snapshot are caught in Phase D.
        let (snapshot_tuples, ingested) = {
            let mut tx = self.transact()?;
            let base_handle = tx.get_relation(&config.base_relation, false)?;
            check_base(&base_handle)?;
            let snapshot_tuples: Vec<Tuple> =
                base_handle.scan_all(&tx).collect::<Result<Vec<_>>>()?;
            let mut idx_temp = idx_handle.clone();
            idx_temp.is_temp = true;
            // The build only *writes* the temp store (is_temp routing) and only
            // *reads* the base relation via this snapshot — so a read transaction
            // is sufficient and holds no relation lock.
            tx.hnsw_build_index(
                &manifest,
                &base_handle,
                &idx_temp,
                filter_ref,
                &snapshot_tuples,
            )?;
            let ingested = self.db.ingest_sorted(tx.temp_store_tx.range_scan(&lower, &upper));
            (snapshot_tuples, ingested)
        };

        // PHASE D — brief write lock: reconcile mutations from the unlocked
        // window, then publish the metadata. Data is already live (ingested);
        // metadata becomes visible at commit, strictly after the data.
        let mut commit_attempted = false;
        let result = (|| -> Result<()> {
            ingested?;
            // The snapshot is released. Writes while the ingested graph
            // is unpublished must be folded in by the Phase-D reconcile.
            #[cfg(feature = "test-hooks")]
            self.run_tt_index_build_fence("hnsw_before_reconcile");
            let admission = self.admit_relation_maintenance(&admission_poison)?;
            let _guard = rel_lock.write_with_poison(&admission_poison)?;
            drop(admission);
            let mut tx = self.transact_write()?;
            let rel_handle = tx.get_relation(&config.base_relation, true)?;
            check_base(&rel_handle)?;
            if rel_handle.has_index(&config.index_name) {
                bail!(
                    "index `{}` already exists on relation `{}`",
                    config.index_name,
                    config.base_relation
                );
            }
            tx.check_new_index_name(&idx_handle.name)?;
            tx.reconcile_hnsw_index(
                &manifest,
                &rel_handle,
                &idx_handle,
                filter_ref,
                &snapshot_tuples,
            )?;
            // The standalone name and the base relation's index entry
            // become visible together with the reconciled data.
            tx.publish_relation_metadata(&idx_handle)?;
            tx.insert_hnsw_index_meta(rel_handle, idx_handle, manifest, &config.index_name)?;
            commit_attempted = true;
            tx.commit_tx().map_err(|err| tx.classify_failure(err))
        })();
        drop(snapshot_tuples);
        self.finish_hnsw_build(idx_id, commit_attempted, result)
    }

    fn finish_hnsw_build(
        &'s self,
        id: RelationId,
        commit_attempted: bool,
        result: Result<()>,
    ) -> Result<()> {
        // Before publication even a failed ingest can only affect this
        // reserved range. After a commit attempt require a definite rollback.
        // An I/O error may have left a live catalog entry pointing here.
        if result.as_ref().is_err_and(|e| !commit_attempted || crate::is_tx_conflict(e))
            && self.reclaim_unpublished_index(id).is_err()
        {
            log::warn!("unpublished HNSW data remains in a reserved range");
        }
        result
    }

    /// The id belongs only to a failed, unpublished build. Release the base
    /// lock first, then bound transaction point locks and staged key bytes.
    fn reclaim_unpublished_index(&'s self, id: RelationId) -> Result<usize> {
        let mut lower = id.raw_encode().to_vec();
        let upper = id.next().raw_encode();
        let mut batches = 0;
        loop {
            let _admission = self.admit_writer(true, &Poison::default())?;
            let mut tx = self.transact_write()?;
            let mut keys = Vec::new();
            let mut bytes = 0;
            tx.store_tx.range_visit(&lower, &upper, &mut |key, _| {
                bytes += key.len();
                keys.push(key.to_vec());
                Ok(keys.len() < 128 && bytes < 1024 * 1024)
            })?;
            let Some(last) = keys.last() else {
                return Ok(batches);
            };
            lower.clone_from(last);
            lower.push(0);
            for key in keys {
                tx.store_tx.del(&key)?;
            }
            tx.commit_tx()?;
            batches += 1;
        }
    }

    /// The reserved eviction-audit relation (mnestic fork, bitemporality
    /// step 5), created lazily on first `::evict`. Keys: (relation, key
    /// marker, tt); value: rows_deleted.
    fn tt_evict_audit_relation(&'s self, tx: &mut SessionTx<'_>) -> Result<RelationHandle> {
        use crate::data::relation::{ColType, ColumnDef, NullableColType, StoredRelationMetadata};
        let col = |name: &str, coltype: ColType| ColumnDef {
            name: SmartString::from(name),
            typing: NullableColType {
                coltype,
                nullable: false,
            },
            default_gen: None,
        };
        let meta = StoredRelationMetadata {
            keys: vec![
                col("relation", ColType::String),
                col("key", ColType::String),
                col("tt", ColType::Int),
            ],
            non_keys: vec![col("rows_deleted", ColType::Int)],
        };
        if let Ok(h) = tx.get_relation("mnestic_evict_audit", false) {
            // The audit puts are raw store writes: a divergent schema would
            // corrupt rows, and indices/triggers would silently not be
            // maintained.
            if h.metadata != meta
                || !h.has_no_index()
                || !h.put_triggers.is_empty()
                || !h.rm_triggers.is_empty()
                || !h.replace_triggers.is_empty()
            {
                bail!(
                    "the relation name mnestic_evict_audit is reserved for the eviction \
                     audit trail; the existing relation must keep the exact reserved \
                     schema and carry no indices or triggers"
                );
            }
            return Ok(h);
        }
        tx.create_relation(crate::runtime::relation::InputRelationHandle {
            name: Symbol::new("mnestic_evict_audit", Default::default()),
            metadata: meta,
            key_bindings: vec![],
            dep_bindings: vec![],
            span: Default::default(),
        })
    }

    pub(crate) fn run_sys_op_with_tx(
        &'s self,
        tx: &mut SessionTx<'_>,
        op: &SysOp,
        read_only: bool,
        skip_locking: bool,
        standalone: bool,
    ) -> Result<NamedRows> {
        let admission_poison = Poison { deadline: tx.script_deadline, parent_cancellation: tx.script_cancellation.clone(), ..Default::default() };
        // Imperative programs embed SysOps in their existing transaction. They
        // cannot use detached publication or acquire the TT commit section here.
        if skip_locking && !standalone && !tx.defer_tt_cleanup {
            let targets: Vec<_> = match op {
                SysOp::CreateIndex(name, _, _)
                | SysOp::SetTriggers(name, _, _, _)
                | SysOp::Reindex(name)
                | SysOp::RemoveIndex(name, _) => vec![name],
                SysOp::TtHistoryGc(name, _) | SysOp::RepairCorrupt(name) if skip_locking => vec![name],
                SysOp::RemoveRelation(names) => names.iter().collect(),
                SysOp::RenameRelation(pairs) => pairs.iter().flat_map(|(a, b)| [a, b]).collect(),
                _ => vec![],
            };
            for name in targets {
                if tx.get_relation(name, false).is_ok_and(|h| h.has_txtime()) {
                    #[derive(Debug, Error, Diagnostic)]
                    #[error("transaction-time index, catalog and maintenance changes must run as standalone commands")]
                    #[diagnostic(code(eval::txtime_ddl_standalone))]
                    struct TxTimeDdlStandalone;
                    bail!(TxTimeDdlStandalone);
                }
            }
        }
        match op {
            SysOp::Explain(prog) => {
                let mut prog = prog.as_ref().clone();
                let fixed_rules = self.get_fixed_rules();
                let custom_aggrs = self.get_custom_aggrs();
                let custom_bounded = self.get_custom_bounded_meets();
                stored_queries::resolve_stored_queries(
                    tx,
                    &mut prog,
                    &fixed_rules,
                    crate::data::aggr::CustomAggrRegistries {
                        meet: &custom_aggrs,
                        bounded: &custom_bounded,
                    },
                    current_validity(),
                )?;
                let (normalized_program, _) = prog.into_normalized_program(tx)?;
                // mnestic fork (query factorization): show the rewritten plan
                // when the kill switch is on, and surface the detector advisory
                // as an extra `::explain` row either way.
                let (normalized_program, advisory) =
                    crate::query::factorize::maybe_rewrite_and_advise(
                        normalized_program,
                        &*tx,
                        self.enable_factorize.load(Ordering::Relaxed),
                    );
                let (stratified_program, _) = normalized_program.into_stratified_program()?;
                let program = stratified_program.magic_sets_rewrite(tx)?;
                let compiled = tx.stratified_magic_compile(program)?;
                self.explain_compiled(&compiled, advisory)
            }
            SysOp::Compact => {
                if read_only {
                    bail!("Cannot compact in read-only mode");
                }
                self.compact_relation()?;
                Ok(NamedRows::new(
                    vec![STATUS_STR.to_string()],
                    vec![vec![DataValue::from(OK_STR)]],
                ))
            }
            SysOp::Warnings(clear) => self.list_warnings(*clear),
            SysOp::CreateStoredQuery {
                name,
                params,
                body_text,
                cur_vld,
            } => {
                if read_only {
                    bail!("Cannot create a stored query in read-only mode");
                }
                let catalog_name = SmartString::from(stored_queries::STORED_QUERY_CATALOG);
                let locks = if skip_locking {
                    vec![]
                } else {
                    self.obtain_relation_locks(iter::once(&catalog_name))
                };
                let _guards = locks.iter().map(|lock| lock.read_with_poison(&admission_poison)).collect::<Result<Vec<_>>>()?;
                let fixed_rules = self.get_fixed_rules();
                let custom_aggrs = self.get_custom_aggrs();
                let custom_bounded = self.get_custom_bounded_meets();
                stored_queries::create(
                    tx,
                    name,
                    params,
                    body_text,
                    &fixed_rules,
                    crate::data::aggr::CustomAggrRegistries {
                        meet: &custom_aggrs,
                        bounded: &custom_bounded,
                    },
                    *cur_vld,
                )
            }
            SysOp::RemoveStoredQuery(name) => {
                if read_only {
                    bail!("Cannot remove a stored query in read-only mode");
                }
                let catalog_name = SmartString::from(stored_queries::STORED_QUERY_CATALOG);
                let locks = if skip_locking {
                    vec![]
                } else {
                    self.obtain_relation_locks(iter::once(&catalog_name))
                };
                let _guards = locks.iter().map(|lock| lock.read_with_poison(&admission_poison)).collect::<Result<Vec<_>>>()?;
                stored_queries::remove(tx, name)
            }
            SysOp::ListStoredQueries => stored_queries::list(tx),
            SysOp::ShowStoredQuery(name) => stored_queries::show(tx, name),
            SysOp::RunStoredQuery {
                name,
                param_pool,
                cur_vld,
            } => {
                let definition = stored_queries::read_definition(tx, &name.name)?
                    .ok_or_else(|| miette!("stored query '{name}' does not exist"))?;
                let fixed_rules = self.get_fixed_rules();
                let custom_aggrs = self.get_custom_aggrs();
                let custom_bounded = self.get_custom_bounded_meets();
                let program = stored_queries::parse_definition(
                    &definition,
                    param_pool,
                    &fixed_rules,
                    crate::data::aggr::CustomAggrRegistries {
                        meet: &custom_aggrs,
                        bounded: &custom_bounded,
                    },
                    *cur_vld,
                )?;
                ensure!(
                    program.needs_write_lock().is_none(),
                    "stored query '{name}' is not read-only"
                );
                let mut callback_collector = BTreeMap::new();
                let callback_targets = BTreeSet::new();
                let mut cleanups = Vec::new();
                let rows = self.execute_single_program(
                    program,
                    tx,
                    &mut cleanups,
                    *cur_vld,
                    &callback_targets,
                    &mut callback_collector,
                )?;
                debug_assert!(cleanups.is_empty());
                Ok(rows)
            }
            SysOp::ListRelations => self.list_relations(tx),
            SysOp::ListFixedRules => {
                let rules = self.fixed_rules.read().unwrap();
                Ok(NamedRows::new(
                    vec!["rule".to_string()],
                    rules
                        .keys()
                        .map(|k| vec![DataValue::from(k as &str)])
                        .collect_vec(),
                ))
            }
            // mnestic fork, graph projection (`docs/specs/graph-projection.md`
            // §3.1). The registry is process-local in-memory state, so these
            // arms take no relation locks and are trivially correct under
            // `skip_locking` — but `::graph create` reads the catalog through
            // `tx` to validate its sources.
            SysOp::CreateGraph { name, edges, nodes } => {
                if read_only {
                    bail!("Cannot create a graph projection in read-only mode");
                }
                graph_projection::sysop_create_graph(tx, name, edges, nodes.as_deref())?;
                Ok(NamedRows::new(
                    vec![STATUS_STR.to_string()],
                    vec![vec![DataValue::from(OK_STR)]],
                ))
            }
            SysOp::DropGraph(name) => {
                if read_only {
                    bail!("Cannot drop a graph projection in read-only mode");
                }
                graph_projection::sysop_drop_graph(tx, name)?;
                Ok(NamedRows::new(
                    vec![STATUS_STR.to_string()],
                    vec![vec![DataValue::from(OK_STR)]],
                ))
            }
            SysOp::ListGraphs => graph_projection::sysop_list_graphs(tx),
            SysOp::TtHistory(rel, keys, limit, offset) => {
                // mnestic fork, bitemporality step 5: the introspection
                // surface — every (vt, tt) record of the given keys.
                let handle = tx.get_relation_for_read(rel, "history introspection")?;
                if !handle.has_txtime() {
                    bail!("::history requires a TxTime relation, {} is not", rel);
                }
                let kpos = handle.metadata.keys.len() - 1;
                let is_bitemporal = !handle.is_tt_only();
                let plain_len = if is_bitemporal { kpos - 1 } else { kpos };

                let mut headers: Vec<String> = handle.metadata.keys[..plain_len]
                    .iter()
                    .map(|c| c.name.to_string())
                    .collect();
                if is_bitemporal {
                    headers.push("vt_ts".to_string());
                }
                headers.push("op".to_string());
                headers.push("tt".to_string());
                headers.extend(handle.metadata.non_keys.iter().map(|c| c.name.to_string()));
                {
                    // consumers key rows by header name — a user column named
                    // `op`/`tt`/`vt_ts` would silently shadow one
                    let mut seen = std::collections::BTreeSet::new();
                    for h in &headers {
                        if !seen.insert(h.as_str()) {
                            bail!(
                                "::history synthesizes an output column named {}, which \
                                 collides with a column of {}; rename the column",
                                h,
                                rel
                            );
                        }
                    }
                }

                // spec §7: output is key-ascending
                let mut keys = keys.clone();
                keys.sort();
                keys.dedup();

                let mut rows: Vec<Vec<DataValue>> = Vec::new();
                for key in &keys {
                    if key.len() != plain_len {
                        bail!(
                            "::history key arity mismatch for {}: expected {} plain key column(s), got {}",
                            rel,
                            plain_len,
                            key.len()
                        );
                    }
                    let key = key
                        .iter()
                        .zip(handle.metadata.keys.iter())
                        .map(|(v, c)| {
                            c.typing
                                .coerce(v.clone(), crate::data::functions::MAX_VALIDITY_TS)
                        })
                        .collect::<Result<Vec<_>>>()?;
                    for found in handle.scan_prefix(tx, &key) {
                        let t = found?;
                        let mut row: Vec<DataValue> = t[..plain_len].to_vec();
                        let (op, tt_us) = if is_bitemporal {
                            let (vt_ts, vt_flag) = match &t[kpos - 1] {
                                DataValue::Validity(v) => (v.timestamp.0 .0, v.is_assert.0),
                                _ => bail!("corrupt vt component in {}", rel),
                            };
                            row.push(DataValue::from(vt_ts));
                            let tt_us = match &t[kpos] {
                                DataValue::Validity(v) => v.timestamp.0 .0,
                                _ => bail!("corrupt tt component in {}", rel),
                            };
                            (if vt_flag { "assert" } else { "retract" }, tt_us)
                        } else {
                            match &t[kpos] {
                                DataValue::Validity(v) => (
                                    if v.is_assert.0 { "assert" } else { "retract" },
                                    v.timestamp.0 .0,
                                ),
                                _ => bail!("corrupt tt component in {}", rel),
                            }
                        };
                        row.push(DataValue::from(op));
                        row.push(DataValue::from(tt_us));
                        row.extend_from_slice(&t[kpos + 1..]);
                        rows.push(row);
                    }
                }
                // spec §7 ordering: key-asc, vt-desc, tt-desc. The raw scan
                // interleaves a vt-group's assert and retract RUNS (physical
                // order), which misreads as the belief timeline.
                rows.sort_by(|a, b| {
                    a[..plain_len].cmp(&b[..plain_len]).then_with(|| {
                        if is_bitemporal {
                            b[plain_len]
                                .cmp(&a[plain_len])
                                .then_with(|| b[plain_len + 2].cmp(&a[plain_len + 2]))
                        } else {
                            b[plain_len + 1].cmp(&a[plain_len + 1])
                        }
                    })
                });
                let offset = offset.unwrap_or(0);
                let rows: Vec<_> = rows
                    .into_iter()
                    .skip(offset)
                    .take(limit.unwrap_or(usize::MAX))
                    .collect();
                Ok(NamedRows::new(headers, rows))
            }
            SysOp::TtHistoryGc(rel, cutoff) => {
                if read_only {
                    bail!("Cannot run ::history_gc in read-only mode");
                }
                let locks = if skip_locking {
                    vec![]
                } else {
                    self.obtain_relation_locks([&rel.name].into_iter())
                };
                let _guards = locks.iter().map(|l| l.read_with_poison(&admission_poison)).collect::<Result<Vec<_>>>()?;

                let mut handle = tx.get_relation(rel, true)?;
                // Graph-projection dirty-set hook (spec §3.4 row 11).
                tx.mark_dirty(&handle);
                if !handle.has_txtime() {
                    bail!("::history_gc requires a TxTime relation, {} is not", rel);
                }
                if handle.access_level < AccessLevel::Normal {
                    bail!(InsufficientAccessLevel(
                        handle.name.to_string(),
                        "history garbage collection".to_string(),
                        handle.access_level
                    ))
                }
                if tx
                    .pending_tt_writes
                    .iter()
                    .any(|w| w.handle.name == handle.name)
                {
                    bail!(
                        "relation {} has pending transaction-time writes in this transaction; \
                         commit them in their own transaction before running ::history_gc",
                        rel
                    );
                }
                let kpos = handle.metadata.keys.len() - 1;
                let is_bitemporal = !handle.is_tt_only();
                let cutoff = *cutoff;
                // A future cutoff can only be a typo — it would floor tts
                // that haven't been allocated yet.
                let present = wall_clock_micros().max(tx.tt_clock.peek());
                if cutoff > present {
                    bail!(
                        "::history_gc cutoff {} is in the future (present high-water mark: {})",
                        cutoff,
                        present
                    );
                }

                // Group per (plain key [, vt-ts]); within each group KEEP the
                // record the resolution would pick at tt = cutoff (greatest
                // tt <= cutoff, assert-wins on ties) plus everything at or
                // above the cutoff; delete the rest. NOTE v1 runs in one
                // transaction — chunked online gc is deferred until real
                // stores need it (recorded deviation).
                let mut group: Vec<(Vec<u8>, i64, bool)> = Vec::new(); // (key bytes, tt, is_assert-ish)
                let mut group_id: Option<Vec<DataValue>> = None;
                let mut to_delete: Vec<Vec<u8>> = Vec::new();
                let mut deleted = 0usize;
                let flush = |group: &mut Vec<(Vec<u8>, i64, bool)>,
                             to_delete: &mut Vec<Vec<u8>>| {
                    // keeper = greatest tt <= cutoff; tie -> assert
                    let keeper = group
                        .iter()
                        .enumerate()
                        .filter(|(_, (_, tt, _))| *tt <= cutoff)
                        .max_by(|(_, (_, ta, aa)), (_, (_, tb, ab))| {
                            ta.cmp(tb).then_with(|| aa.cmp(ab))
                        })
                        .map(|(i, _)| i);
                    for (i, (kb, tt, _)) in group.iter().enumerate() {
                        if *tt < cutoff && Some(i) != keeper {
                            to_delete.push(kb.clone());
                        }
                    }
                    group.clear();
                };
                {
                    let it = handle.scan_all(tx);
                    for t in it {
                        let t = t?;
                        let id: Vec<DataValue> = if is_bitemporal {
                            let mut id = t[..kpos - 1].to_vec();
                            match &t[kpos - 1] {
                                DataValue::Validity(v) => {
                                    id.push(DataValue::from(v.timestamp.0 .0))
                                }
                                // a silent omission here would merge adjacent
                                // vt-groups and over-delete
                                _ => bail!("corrupt vt component in {}", rel),
                            }
                            id
                        } else {
                            t[..kpos].to_vec()
                        };
                        let (tt_us, flag) = match &t[kpos] {
                            DataValue::Validity(v) => (v.timestamp.0 .0, v.is_assert.0),
                            _ => bail!("corrupt tt component in {}", rel),
                        };
                        // On bitemporal relations the op rides the VT flag
                        // (the tt flag byte is reserved-0); the tie-break
                        // below must compare the real assert/retract bit.
                        let flag = if is_bitemporal {
                            match &t[kpos - 1] {
                                DataValue::Validity(v) => v.is_assert.0,
                                _ => unreachable!("vt component checked above"),
                            }
                        } else {
                            flag
                        };
                        let key_bytes = t[..=kpos].to_vec().encode_as_key(handle.id);
                        if group_id.as_ref() != Some(&id) {
                            flush(&mut group, &mut to_delete);
                            group_id = Some(id);
                        }
                        group.push((key_bytes, tt_us, flag));
                    }
                    flush(&mut group, &mut to_delete);
                }
                for kb in to_delete {
                    tx.store_tx.del(&kb)?;
                    deleted += 1;
                }
                // Persist the gc floor on the relation metadata — but only
                // when something was deleted: after a no-op run every read
                // below the cutoff is still exact, and the floor is
                // irreversible.
                if deleted > 0 {
                    handle.tt_gc_floor = Some(handle.tt_gc_floor.unwrap_or(i64::MIN).max(cutoff));
                    let name_key =
                        vec![DataValue::Str(handle.name.clone())].encode_as_key(RelationId::SYSTEM);
                    let mut meta_val = vec![];
                    serde::Serialize::serialize(
                        &handle,
                        &mut rmp_serde::Serializer::new(&mut meta_val).with_struct_map(),
                    )
                    .unwrap();
                    tx.store_tx.put(&name_key, &meta_val)?;
                }

                Ok(NamedRows::new(
                    vec!["deleted".to_string(), "gc_floor".to_string()],
                    vec![vec![
                        DataValue::from(deleted as i64),
                        // the EFFECTIVE floor, which an older-cutoff re-run
                        // does not lower
                        match handle.tt_gc_floor {
                            Some(f) => DataValue::from(f),
                            None => DataValue::Null,
                        },
                    ]],
                ))
            }
            SysOp::TtEvict(rel, keys, unredacted) => {
                if read_only {
                    bail!("Cannot run ::evict in read-only mode");
                }
                let audit_name = SmartString::from("mnestic_evict_audit");
                let locks = if skip_locking {
                    vec![]
                } else {
                    self.obtain_relation_locks([&rel.name, &audit_name].into_iter())
                };
                let _guards = locks.iter().map(|l| l.read_with_poison(&admission_poison)).collect::<Result<Vec<_>>>()?;

                let mut handle = tx.get_relation(rel, false)?;
                if !handle.is_tt_only() { handle = tx.get_relation(rel, true)?; }
                // Graph-projection dirty-set hook (spec §3.4 row 12). The audit
                // relation this arm also writes is marked where it is resolved.
                tx.mark_dirty(&handle);
                if !handle.has_txtime() {
                    bail!("::evict requires a TxTime relation, {} is not", rel);
                }
                if handle.access_level < AccessLevel::Normal {
                    bail!(InsufficientAccessLevel(
                        handle.name.to_string(),
                        "eviction".to_string(),
                        handle.access_level
                    ))
                }
                if tx
                    .pending_tt_writes
                    .iter()
                    .any(|w| w.handle.name == handle.name)
                {
                    bail!(
                        "relation {} has pending transaction-time writes in this transaction; \
                         they would be stamped after the eviction and resurrect the evicted \
                         keys — commit them in their own transaction first",
                        rel
                    );
                }
                let kpos = handle.metadata.keys.len() - 1;
                let is_bitemporal = !handle.is_tt_only();
                let plain_len = if is_bitemporal { kpos - 1 } else { kpos };

                // salt for the audit key-hash, generated once per store
                // (locking read: two racing first-evicts must not each mint
                // a salt, or the loser's audit markers become unlinkable)
                let salt_key = {
                    let t = vec![DataValue::Null, DataValue::from("EVICT_SALT")];
                    t.encode_as_key(RelationId::SYSTEM)
                };
                let salt = match tx.store_tx.get(&salt_key, true)? {
                    Some(s) => s,
                    None => {
                        let mut buf = [0u8; 16];
                        rand::Rng::fill(&mut rand::thread_rng(), &mut buf);
                        tx.store_tx.put(&salt_key, &buf)?;
                        buf.to_vec()
                    }
                };
                let ns = uuid::Uuid::new_v5(&uuid::Uuid::NAMESPACE_OID, &salt);

                let audit = self.tt_evict_audit_relation(tx)?;
                // Graph-projection dirty-set hook (spec §3.4 row 12, second
                // relation): `::evict` writes audit rows into `mnestic_evict_audit`.
                tx.mark_dirty(&audit);
                let evict_tt = tx.tt_clock.advance();
                // route this tx's commit through the tt path so the burned
                // audit tt is covered by the persisted HWM (crash + clock
                // regression must not re-allocate it)
                tx.tt_hwm_dirty = true;

                let headers = vec![
                    "relation".to_string(),
                    "key".to_string(),
                    "rows_deleted".to_string(),
                    "tt".to_string(),
                ];
                let mut out_rows = Vec::new();
                let mut seen_keys = std::collections::BTreeSet::new();
                for key in keys {
                    if key.len() != plain_len {
                        bail!(
                            "::evict key arity mismatch for {}: expected {} plain key column(s), got {}",
                            rel,
                            plain_len,
                            key.len()
                        );
                    }
                    // coerce through the column types: a mistyped key must
                    // error loudly, not silently evict nothing
                    let key = key
                        .iter()
                        .zip(handle.metadata.keys.iter())
                        .map(|(v, c)| {
                            c.typing
                                .coerce(v.clone(), crate::data::functions::MAX_VALIDITY_TS)
                        })
                        .collect::<Result<Vec<_>>>()?;
                    if !seen_keys.insert(key.clone()) {
                        // a repeated key would overwrite its own audit row
                        // (same tt) with rows_deleted = 0
                        continue;
                    }
                    let mut kill: Vec<Vec<u8>> = Vec::new();
                    for found in handle.scan_prefix(tx, &key) {
                        let t = found?;
                        kill.push(t[..=kpos].to_vec().encode_as_key(handle.id));
                    }
                    let n = kill.len();
                    if handle.is_tt_only() {
                        crate::runtime::txtime_index::check_evict_limit(&handle, seen_keys.len())?;
                        tx.pending_tt_evicts.push(crate::runtime::txtime_index::PendingTtEvict {
                            handle: handle.clone(), logical_key: key.clone(), physical_keys: kill,
                        });
                    } else {
                        for kb in kill { tx.store_tx.del(&kb)?; }
                    }
                    // the audit marker: a salted hash by default — storing
                    // the key itself would re-enshrine the PII the eviction
                    // removes; `unredacted` opts out.
                    let key_repr = if *unredacted {
                        format!("{key:?}")
                    } else {
                        let enc = key.to_vec().encode_as_key(handle.id);
                        uuid::Uuid::new_v5(&ns, &enc).to_string()
                    };
                    let audit_row = vec![
                        DataValue::from(handle.name.to_string().as_str()),
                        DataValue::from(key_repr.as_str()),
                        DataValue::from(evict_tt),
                        DataValue::from(n as i64),
                    ];
                    let ak = audit.encode_key_for_store(&audit_row, Default::default())?;
                    let av = audit.encode_val_for_store(&audit_row, Default::default())?;
                    tx.store_tx.put(&ak, &av)?;

                    out_rows.push(vec![
                        DataValue::from(handle.name.to_string().as_str()),
                        DataValue::from(key_repr.as_str()),
                        DataValue::from(n as i64),
                        DataValue::from(evict_tt),
                    ]);
                }
                Ok(NamedRows::new(headers, out_rows))
            }
            SysOp::RemoveRelation(rel_names) => {
                if read_only {
                    bail!("Cannot remove relations in read-only mode");
                }
                let rel_name_strs = rel_names.iter().map(|n| &n.name);
                let locks = if skip_locking {
                    vec![]
                } else {
                    self.obtain_relation_locks(rel_name_strs)
                };
                let _guards = locks.iter().map(|l| l.read_with_poison(&admission_poison)).collect::<Result<Vec<_>>>()?;
                let mut bounds = vec![];
                for rs in rel_names {
                    let bound = tx.destroy_relation(rs)?;
                    if !rs.is_temp_store_name() {
                        bounds.extend(bound);
                    }
                }
                for (lower, upper) in bounds {
                    if tx.defer_tt_cleanup { tx.tt_cleanup_ranges.push((lower, upper)); }
                    else { tx.store_tx.del_range_from_persisted(&lower, &upper)?; }
                }
                Ok(NamedRows::new(
                    vec![STATUS_STR.to_string()],
                    vec![vec![DataValue::from(OK_STR)]],
                ))
            }
            SysOp::DescribeRelation(rel_name, description) => {
                if read_only {
                    bail!("Cannot describe relation in read-only mode");
                }
                tx.describe_relation(rel_name, description)?;
                Ok(NamedRows::new(
                    vec![STATUS_STR.to_string()],
                    vec![vec![DataValue::from(OK_STR)]],
                ))
            }
            SysOp::Reindex(rel_name) => {
                if read_only {
                    bail!("Cannot reindex a relation in read-only mode");
                }
                // The relation WRITE lock, held for the whole rebuild: every
                // index row is deleted and re-derived, so a concurrent reader
                // would otherwise see a half-built index. On a large relation
                // this blocks that relation for the duration — `::reindex` is a
                // maintenance operation, and its docs say so. (It is never
                // auto-invoked: the import paths point at it, they do not run
                // it.)
                let locks = if skip_locking {
                    vec![]
                } else {
                    self.obtain_relation_locks(iter::once(&rel_name.name))
                };
                let _guards = locks.iter().map(|lock| lock.write_with_poison(&admission_poison)).collect::<Result<Vec<_>>>()?;

                let handle = tx.get_relation(rel_name, true)?;
                // Graph-projection dirty-set hook: the index rows below are
                // rewritten under the projection cache's nose.
                tx.mark_dirty(&handle);

                let reports = tx.reindex_relation(&rel_name.name)?;
                if reports.is_empty() {
                    // Not an error: this keeps `::reindex` scriptable across a
                    // set of relations without the caller having to know which
                    // of them carry search indexes.
                    return Ok(NamedRows::new(
                        vec![STATUS_STR.to_string()],
                        vec![vec![DataValue::from(
                            "no HNSW/FTS/LSH index on this relation — nothing to rebuild",
                        )]],
                    ));
                }
                let (headers, rows) = crate::runtime::reindex::reindex_rows(reports);
                Ok(NamedRows::new(headers, rows))
            }
            SysOp::VerifyVectorIndex {
                relation,
                index,
                limit,
            } => {
                // Read-only by construction: no relation locks, no writes.
                // Standalone, `run_sys_op` runs it on a read transaction
                // whatever the script's mutability. (mnestic fork, #56)
                ensure!(
                    *limit <= crate::parse::sys::HNSW_VERIFY_MAX_LIMIT,
                    "Invalid limit: {} (must be between 0 and {})",
                    limit,
                    crate::parse::sys::HNSW_VERIFY_MAX_LIMIT
                );
                let base = tx.get_relation(relation, false)?;
                let Some((idx_handle, manifest)) = base.hnsw_indices.get(&index.name) else {
                    #[derive(Debug, Error, Diagnostic)]
                    #[error("Relation '{0}' has no HNSW index named '{1}'")]
                    #[diagnostic(code(eval::hnsw_index_not_found))]
                    #[diagnostic(help("{2}"))]
                    struct HnswIndexNotFound(String, String, String);
                    let known = base.hnsw_indices.keys().join(", ");
                    bail!(HnswIndexNotFound(
                        base.name.to_string(),
                        index.name.to_string(),
                        if known.is_empty() {
                            "the relation has no HNSW index; `::indices <relation>` lists \
                             its indexes"
                                .to_string()
                        } else {
                            format!("its HNSW indexes: {known}")
                        }
                    ));
                };
                let full_name = format!("{}:{}", base.name, index.name);
                // Same access rule as reading the index relation: the lower of
                // the base relation's and the index's access levels.
                tx.get_relation_for_read(&full_name, "verifying an HNSW index")?;
                let filters = SessionTx::make_hnsw_filters(&base)?;
                let poison = crate::runtime::hnsw::verify::sysop_poison(tx);
                let report = tx.hnsw_integrity_check(
                    &base,
                    idx_handle,
                    manifest,
                    filters.get(&index.name),
                    &Default::default(),
                    *limit,
                    &poison,
                )?;
                Ok(report.into_named_rows(&full_name))
            }
            SysOp::RepairCorrupt(rel_name) => {
                if read_only {
                    bail!("Cannot repair relation in read-only mode");
                }
                let locks = if skip_locking {
                    vec![]
                } else {
                    self.obtain_relation_locks(iter::once(&rel_name.name))
                };
                let _guards = locks.iter().map(|lock| lock.write_with_poison(&admission_poison)).collect::<Result<Vec<_>>>()?;
                let handle = tx.get_relation(rel_name, true)?;
                ensure!(
                    !handle.has_txtime() || !crate::runtime::txtime_index::has_search_indexes(&handle),
                    "drop transaction-time search indexes before repairing corrupt base rows, then recreate them"
                );
                if handle.has_txtime() {
                    self.tt_index_builds.lock().unwrap_or_else(std::sync::PoisonError::into_inner).invalidate(handle.id.0, None);
                }
                // Graph-projection dirty-set hook (spec §3.4 row 10).
                tx.mark_dirty(&handle);
                let expected = handle.metadata.keys.len() + handle.metadata.non_keys.len();
                let lower = Tuple::default().encode_as_key(handle.id);
                let upper = Tuple::default().encode_as_key(handle.id.next());
                // Key bytes survive value truncation (keys and values are
                // separate byte strings), so a short DECODED tuple still has
                // an intact store key we can delete by.
                let mut bad_keys: Vec<Vec<u8>> = vec![];
                for kv in tx.store_tx.range_scan(&lower, &upper) {
                    let (k, v) = kv?;
                    if try_decode_tuple_from_kv(&k, &v, None)
                        .map(|tuple| tuple.len() < expected)
                        .unwrap_or(true)
                    {
                        bad_keys.push(k);
                    }
                }
                let removed = bad_keys.len();
                for k in &bad_keys {
                    tx.store_tx.del(k)?;
                }
                Ok(NamedRows::new(
                    vec!["removed".to_string()],
                    vec![vec![DataValue::from(removed as i64)]],
                ))
            }
            SysOp::CreateIndex(rel_name, idx_name, cols) => {
                if read_only {
                    bail!("Cannot create index in read-only mode");
                }
                if skip_locking {
                    tx.create_index(rel_name, idx_name, cols)?;
                } else {
                    let lock = self
                        .obtain_relation_locks(iter::once(&rel_name.name))
                        .pop()
                        .unwrap();
                    let _guard = lock.write_with_poison(&admission_poison)?;
                    tx.create_index(rel_name, idx_name, cols)?;
                }
                Ok(NamedRows::new(
                    vec![STATUS_STR.to_string()],
                    vec![vec![DataValue::from(OK_STR)]],
                ))
            }
            SysOp::CreateVectorIndex(config) => {
                if read_only {
                    bail!("Cannot create vector index in read-only mode");
                }
                if skip_locking {
                    self.build_and_publish_hnsw(tx, config)?;
                } else {
                    let lock = self
                        .obtain_relation_locks(iter::once(&config.base_relation))
                        .pop()
                        .unwrap();
                    let _guard = lock.write_with_poison(&admission_poison)?;
                    self.build_and_publish_hnsw(tx, config)?;
                }
                Ok(NamedRows::new(
                    vec![STATUS_STR.to_string()],
                    vec![vec![DataValue::from(OK_STR)]],
                ))
            }
            SysOp::CreateFtsIndex(config) => {
                if read_only {
                    bail!("Cannot create fts index in read-only mode");
                }
                if skip_locking {
                    tx.create_fts_index(config)?;
                } else {
                    let lock = self
                        .obtain_relation_locks(iter::once(&config.base_relation))
                        .pop()
                        .unwrap();
                    let _guard = lock.write_with_poison(&admission_poison)?;
                    tx.create_fts_index(config)?;
                }
                Ok(NamedRows::new(
                    vec![STATUS_STR.to_string()],
                    vec![vec![DataValue::from(OK_STR)]],
                ))
            }
            SysOp::CreateMinHashLshIndex(config) => {
                if read_only {
                    bail!("Cannot create minhash lsh index in read-only mode");
                }
                if skip_locking {
                    tx.create_minhash_lsh_index(config)?;
                } else {
                    let lock = self
                        .obtain_relation_locks(iter::once(&config.base_relation))
                        .pop()
                        .unwrap();
                    let _guard = lock.write_with_poison(&admission_poison)?;
                    tx.create_minhash_lsh_index(config)?;
                }

                Ok(NamedRows::new(
                    vec![STATUS_STR.to_string()],
                    vec![vec![DataValue::from(OK_STR)]],
                ))
            }
            SysOp::RemoveIndex(rel_name, idx_name) => {
                if read_only {
                    bail!("Cannot remove index in read-only mode");
                }
                let bounds = if skip_locking {
                    tx.remove_index(rel_name, idx_name)?
                } else {
                    let lock = self
                        .obtain_relation_locks(iter::once(&rel_name.name))
                        .pop()
                        .unwrap();
                    let _guard = lock.read_with_poison(&admission_poison)?;
                    tx.remove_index(rel_name, idx_name)?
                };

                for (lower, upper) in bounds {
                    if tx.defer_tt_cleanup { tx.tt_cleanup_ranges.push((lower, upper)); }
                    else { tx.store_tx.del_range_from_persisted(&lower, &upper)?; }
                }
                Ok(NamedRows::new(
                    vec![STATUS_STR.to_string()],
                    vec![vec![DataValue::from(OK_STR)]],
                ))
            }
            SysOp::ListColumns(rs) => self.list_columns(tx, rs),
            SysOp::ListIndices(rs) => self.list_indices(tx, rs),
            SysOp::RenameRelation(rename_pairs) => {
                if read_only {
                    bail!("Cannot rename relations in read-only mode");
                }
                let rel_names = rename_pairs.iter().flat_map(|(f, t)| [&f.name, &t.name]);
                let locks = if skip_locking {
                    vec![]
                } else {
                    self.obtain_relation_locks(rel_names)
                };
                let _guards = locks.iter().map(|l| l.read_with_poison(&admission_poison)).collect::<Result<Vec<_>>>()?;
                for (old, new) in rename_pairs {
                    tx.rename_relation(old, new)?;
                }
                Ok(NamedRows::new(
                    vec![STATUS_STR.to_string()],
                    vec![vec![DataValue::from(OK_STR)]],
                ))
            }
            SysOp::ListRunning => self.list_running(),
            SysOp::KillRunning(id) => {
                let queries = self.running_queries.lock().unwrap();
                Ok(match queries.get(id) {
                    None => NamedRows::new(
                        vec![STATUS_STR.to_string()],
                        vec![vec![DataValue::from("NOT_FOUND")]],
                    ),
                    Some(handle) => {
                        handle.poison.kill();
                        NamedRows::new(
                            vec![STATUS_STR.to_string()],
                            vec![vec![DataValue::from("KILLING")]],
                        )
                    }
                })
            }
            SysOp::ShowTrigger(name) => {
                let rel = tx.get_relation(name, false)?;
                let mut rows: Vec<Vec<JsonValue>> = vec![];
                for (i, trigger) in rel.put_triggers.iter().enumerate() {
                    rows.push(vec![json!("put"), json!(i), json!(trigger)])
                }
                for (i, trigger) in rel.rm_triggers.iter().enumerate() {
                    rows.push(vec![json!("rm"), json!(i), json!(trigger)])
                }
                for (i, trigger) in rel.replace_triggers.iter().enumerate() {
                    rows.push(vec![json!("replace"), json!(i), json!(trigger)])
                }
                let rows = rows
                    .into_iter()
                    .map(|row| row.into_iter().map(DataValue::from).collect_vec())
                    .collect_vec();
                Ok(NamedRows::new(
                    vec!["type".to_string(), "idx".to_string(), "trigger".to_string()],
                    rows,
                ))
            }
            SysOp::SetTriggers(name, puts, rms, replaces) => {
                if read_only {
                    bail!("Cannot set triggers in read-only mode");
                }
                if let Ok(rel) = tx.get_relation(name, false) {
                    if rel.is_tt_only() {
                        let cur_vld = current_validity();
                        let fixed_rules = self.fixed_rules.read().unwrap();
                        for trigger in puts.iter().chain(rms.iter()) {
                            let program = parse_script(
                                trigger,
                                &Default::default(),
                                &fixed_rules,
                                crate::data::aggr::CustomAggrRegistries {
                                    meet: &Default::default(),
                                    bounded: &Default::default(),
                                },
                                cur_vld,
                            )?
                            .get_single_program()?;
                            check_tt_trigger_target(tx, &name.name, &program)?;
                        }
                    }
                }
                tx.set_relation_triggers(name, puts, rms, replaces)?;
                Ok(NamedRows::new(
                    vec![STATUS_STR.to_string()],
                    vec![vec![DataValue::from(OK_STR)]],
                ))
            }
            SysOp::SetAccessLevel(names, level) => {
                if read_only {
                    bail!("Cannot set access level in read-only mode");
                }
                for name in names {
                    tx.set_access_level(name, *level)?;
                }
                Ok(NamedRows::new(
                    vec![STATUS_STR.to_string()],
                    vec![vec![DataValue::from(OK_STR)]],
                ))
            }
        }
    }
    fn run_sys_op(
        &'s self,
        op: SysOp,
        read_only: bool,
        outer_deadline: Option<Instant>,
        outer_mem_limit: Option<usize>,
    ) -> Result<NamedRows> {
        // `::hnsw verify` never writes: give it a read transaction and no
        // writer admission even when the script is mutable.
        let read_only = read_only || matches!(op, SysOp::VerifyVectorIndex { .. });
        // ::warnings, ::running and ::kill touch only in-memory state, so
        // they dispatch before any transaction is opened: on mem/sqlite a
        // write tx takes a store-wide lock that queues behind every running
        // read query — a ::kill would otherwise block until the query it is
        // trying to kill finishes. (mnestic fork, interruptibility; the arms
        // in run_sys_op_with_tx stay for the imperative in-script path)
        match &op {
            SysOp::ListRunning => return self.list_running(),
            SysOp::Warnings(clear) => return self.list_warnings(*clear),
            SysOp::KillRunning(id) => {
                let queries = self.running_queries.lock().unwrap();
                return Ok(match queries.get(id) {
                    None => NamedRows::new(
                        vec![STATUS_STR.to_string()],
                        vec![vec![DataValue::from("NOT_FOUND")]],
                    ),
                    Some(handle) => {
                        handle.poison.kill();
                        NamedRows::new(
                            vec![STATUS_STR.to_string()],
                            vec![vec![DataValue::from("KILLING")]],
                        )
                    }
                });
            }
            _ => {}
        }
        let writer_poison = Poison { deadline: outer_deadline, ..Default::default() };
        let mut writer_admission = if self.db.supports_concurrent_writers() { None }
            else { self.admit_writer(!read_only, &writer_poison)? };
        if let Some(rows) = self.run_tt_index_op(&op, read_only, outer_deadline)? { return Ok(rows); }
        if let Some(rows) = self.run_tt_metadata_op(&op, read_only, outer_deadline)? { return Ok(rows); }

        // RocksDB builds HNSW indexes off-lock so reads aren't blocked for
        // minutes; that path manages its own transactions and locks, so it runs
        // outside the single-tx wrapper below. (mnestic fork)
        if let SysOp::CreateVectorIndex(config) = &op {
            if !read_only && self.db.supports_sst_ingest() {
                self.create_hnsw_index_nonblocking(config)?;
                return Ok(NamedRows::new(
                    vec![STATUS_STR.to_string()],
                    vec![vec![DataValue::from(OK_STR)]],
                ));
            }
        }
        // Relation admission precedes storage writer/catalog locks on every
        // standalone path. Otherwise a queued build can wait for a mutation
        // whose storage lock is held by a later request waiting for admission.
        let mut admission_names = BTreeSet::new();
        let exclusive = match &op {
            SysOp::Reindex(name)
            | SysOp::RepairCorrupt(name)
            | SysOp::CreateIndex(name, _, _)
            | SysOp::SetTriggers(name, _, _, _) => {
                admission_names.insert(name.name.clone()); true
            }
            SysOp::CreateVectorIndex(c) => { admission_names.insert(c.base_relation.clone()); true }
            SysOp::CreateFtsIndex(c) => { admission_names.insert(c.base_relation.clone()); true }
            SysOp::CreateMinHashLshIndex(c) => { admission_names.insert(c.base_relation.clone()); true }
            SysOp::RemoveRelation(names) => { admission_names.extend(names.iter().map(|n| n.name.clone())); false }
            SysOp::RenameRelation(pairs) => { admission_names.extend(pairs.iter().flat_map(|(a,b)| [a.name.clone(),b.name.clone()])); false }
            SysOp::RemoveIndex(name, _) | SysOp::TtHistoryGc(name, _) => { admission_names.insert(name.name.clone()); false }
            SysOp::TtEvict(name, _, _) => {
                admission_names.insert(name.name.clone());
                admission_names.insert(SmartString::from("mnestic_evict_audit")); false
            }
            SysOp::CreateStoredQuery { .. } | SysOp::RemoveStoredQuery(_) => {
                admission_names.insert(SmartString::from(stored_queries::STORED_QUERY_CATALOG)); false
            }
            _ => false,
        };
        if self.db.supports_concurrent_writers() && !read_only {
            writer_admission = if exclusive { self.admit_relation_maintenance(&writer_poison)? }
                else { self.admit_writer(true, &writer_poison)? };
        }
        let admission_locks = self.obtain_relation_locks(admission_names.iter());
        let admission_poison = Poison { deadline: outer_deadline, ..Default::default() };
        let _admission = admission_locks.iter().map(|lock| {
            if exclusive { lock.write_with_poison(&admission_poison) }
            else { lock.read_with_poison(&admission_poison) }
        }).collect::<Result<Vec<_>>>()?;
        if exclusive && self.db.supports_concurrent_writers() { drop(writer_admission.take()); }
        let mut tx = if read_only {
            self.transact()?
        } else {
            self.transact_write()?
        };
        // `::query run` is a sysop syntactically but evaluates an ordinary
        // query program. Preserve the same per-call/Db deadline and memory
        // ceilings that a top-level query receives; other sysops ignore them.
        tx.script_deadline = outer_deadline;
        tx.script_mem_limit = outer_mem_limit;
        let res = self.run_sys_op_with_tx(&mut tx, &op, read_only, true, true)?;
        #[cfg(feature = "test-hooks")]
        if matches!(&op, SysOp::TtEvict(_, _, _)) { self.run_tt_index_build_fence("evict_pre_commit"); }

        tx.commit_tx()?;
        Ok(res)
    }
    /// This is the entry to query evaluation
    pub(crate) fn run_query(
        &self,
        tx: &mut SessionTx<'_>,
        input_program: InputProgram,
        cur_vld: ValidityTs,
        callback_targets: &BTreeSet<SmartString<LazyCompact>>,
        callback_collector: &mut CallbackCollector,
        top_level: bool,
    ) -> Result<(NamedRows, Vec<(Vec<u8>, Vec<u8>)>)> {
        tx.ensure_tt_usable()?;
        let mut input_program = input_program;
        let fixed_rules = self.fixed_rules.read().unwrap().clone();
        let custom_aggrs = self.custom_aggrs.read().unwrap().clone();
        let custom_bounded = self.custom_bounded_meets.read().unwrap().clone();
        stored_queries::resolve_stored_queries(
            tx,
            &mut input_program,
            &fixed_rules,
            crate::data::aggr::CustomAggrRegistries {
                meet: &custom_aggrs,
                bounded: &custom_bounded,
            },
            cur_vld,
        )?;
        // cleanups contain stored relations that should be deleted at the end of query
        let mut clean_ups = vec![];

        // Some checks in case the query specifies mutation
        if let Some((meta, op, _)) = &input_program.out_opts.store_relation {
            if *op == RelationOp::Create {
                #[derive(Debug, Error, Diagnostic)]
                #[error("Stored relation {0} conflicts with an existing one")]
                #[diagnostic(code(eval::stored_relation_conflict))]
                struct StoreRelationConflict(String);

                ensure!(
                    !tx.relation_exists(&meta.name)?,
                    StoreRelationConflict(meta.name.to_string())
                )
            } else if *op != RelationOp::Replace {
                #[derive(Debug, Error, Diagnostic)]
                #[error("Stored relation {0} not found")]
                #[diagnostic(code(eval::stored_relation_not_found))]
                struct StoreRelationNotFoundError(String);

                let existing = tx.get_relation(&meta.name, false)?;

                ensure!(
                    tx.relation_exists(&meta.name)?,
                    StoreRelationNotFoundError(meta.name.to_string())
                );

                existing.ensure_compatible(meta, *op)?;
            }
        };

        // query compilation
        let entry_head_or_default = input_program.get_entry_out_head_or_default()?;
        let (normalized_program, out_opts) = input_program.into_normalized_program(tx)?;
        // mnestic fork (query factorization, 0.10.5): detector advisory (always)
        // + automatic count rewrite (behind the Db kill switch, default OFF).
        // Output headers come from `entry_head_or_default` (captured above from
        // the original program), so the rewrite never changes the result schema.
        let (normalized_program, _advisory) = crate::query::factorize::maybe_rewrite_and_advise(
            normalized_program,
            &*tx,
            self.enable_factorize.load(Ordering::Relaxed),
        );
        let (stratified_program, store_lifetimes) = normalized_program.into_stratified_program()?;
        let program = stratified_program.magic_sets_rewrite(tx)?;
        let compiled = tx.stratified_magic_compile(program)?;
        for adv in collect_missing_index_advisories(&compiled, tx.keyed_access) {
            crate::runtime::diagnostics::emit("query.missing_index", adv.message, adv.hint);
        }

        // poison terminates queries early: on `::kill` (its flag) or when the
        // effective wall-clock deadline passes (mnestic fork, query budget).
        // The deadline is the minimum of the whole-script budget carried on the
        // transaction (per-call timeout + Db default, anchored at script start,
        // inherited by triggers running in the same tx) and this block's own
        // `:timeout` (re-armed from now). `min` makes a `:timeout` a guard that
        // can only tighten the budget, never extend past the call/Db-default.
        let effective_deadline = {
            let mut deadline = tx.script_deadline;
            if let Some(secs) = out_opts.timeout {
                if let Some(block) = budget_now().and_then(|start| deadline_from_secs(start, secs))
                {
                    deadline = Some(deadline.map_or(block, |existing| existing.min(block)));
                }
            }
            deadline
        };
        // memory budget (mnestic fork; spec `docs/specs/memory-budget.md`):
        // the block's effective limit is the minimum of the whole-script limit
        // carried on the transaction (per-call option + Db default) and this
        // block's own `:mem_limit` — a block can only tighten the budget.
        let mem_budget = {
            let script = tx.script_mem_limit;
            let block = out_opts.mem_limit;
            match (script, block) {
                (None, None) => None,
                (Some(a), None) => Some(MemBudget::new(a, "the per-call run option or Db default")),
                (None, Some(b)) => Some(MemBudget::new(b, "the block's `:mem_limit` option")),
                (Some(a), Some(b)) => Some(if b < a {
                    MemBudget::new(b, "the block's `:mem_limit` option")
                } else {
                    MemBudget::new(a, "the per-call run option or Db default")
                }),
            }
        };
        let mut poison = Poison::with_limits(effective_deadline, mem_budget.clone());
        poison.parent_cancellation = tx.script_cancellation.clone();
        if poison.parent_cancellation.is_some() {
            poison.check()?;
        }
        // give the query an ID and store it so that it can be queried and cancelled
        let id = self.queries_count.fetch_add(1, Ordering::AcqRel);

        // time the query
        let since_the_epoch = seconds_since_the_epoch()?;

        let handle = RunningQueryHandle {
            started_at: since_the_epoch,
            poison: poison.clone(),
        };
        self.running_queries.lock().unwrap().insert(id, handle);

        // RAII cleanups of running query handle
        let _guard = RunningQueryCleanup {
            id,
            running_queries: self.running_queries.clone(),
        };

        let total_num_to_take = if out_opts.sorters.is_empty() {
            out_opts.num_to_take()
        } else {
            None
        };

        let num_to_skip = if out_opts.sorters.is_empty() {
            out_opts.offset
        } else {
            None
        };

        // A custom fixed rule may be uncooperative while running. Governed
        // transactions also check its query poison after it returns, before
        // the query is reported successful or any transaction can commit.
        let governed_poison = tx.script_cancellation.as_ref().map(|_| poison.clone());

        // Compilation is complete; include evaluation and full output materialization.
        #[cfg(feature = "test-hooks")]
        let execution_span = crate::measurement::Span::new("query_execution");
        // the real evaluation
        let (result_store, early_return) = tx.stratified_magic_evaluate(
            &compiled,
            store_lifetimes,
            total_num_to_take,
            num_to_skip,
            poison,
        )?;

        // deal with assertions
        if let Some(assertion) = &out_opts.assertion {
            match assertion {
                QueryAssertion::AssertNone(span) => {
                    if let Some(tuple) = result_store.all_iter().next() {
                        #[derive(Debug, Error, Diagnostic)]
                        #[error(
                            "The query is asserted to return no result, but a tuple {0:?} is found"
                        )]
                        #[diagnostic(code(eval::assert_none_failure))]
                        struct AssertNoneFailure(Tuple, #[label] SourceSpan);
                        bail!(AssertNoneFailure(tuple.into_tuple(), *span))
                    }
                }
                QueryAssertion::AssertSome(span) => {
                    if result_store.all_iter().next().is_none() {
                        #[derive(Debug, Error, Diagnostic)]
                        #[error("The query is asserted to return some results, but returned none")]
                        #[diagnostic(code(eval::assert_some_failure))]
                        struct AssertSomeFailure(#[label] SourceSpan);
                        bail!(AssertSomeFailure(*span))
                    }
                }
            }
        }

        let result = if !out_opts.sorters.is_empty() {
            // sort outputs if required
            let sorted_result = tx.sort_and_collect(
                result_store,
                &out_opts.sorters,
                &entry_head_or_default,
                mem_budget.as_ref(),
            )?;
            let sorted_iter = if let Some(offset) = out_opts.offset {
                Left(sorted_result.into_iter().skip(offset))
            } else {
                Right(sorted_result.into_iter())
            };
            let sorted_iter = if let Some(limit) = out_opts.limit {
                Left(sorted_iter.take(limit))
            } else {
                Right(sorted_iter)
            };
            if let Some((meta, relation_op, returning)) = &out_opts.store_relation {
                let to_clear = tx
                    .execute_relation(
                        self,
                        sorted_iter,
                        *relation_op,
                        meta,
                        &entry_head_or_default,
                        cur_vld,
                        callback_targets,
                        callback_collector,
                        top_level,
                        if *returning == ReturnMutation::Returning {
                            &meta.name.name
                        } else {
                            ""
                        },
                    )
                    .wrap_err_with(|| format!("when executing against relation '{}'", meta.name))?;
                clean_ups.extend(to_clear);
                let returned_rows =
                    tx.get_returning_rows(callback_collector, &meta.name, returning)?;
                Ok((returned_rows, clean_ups))
            } else {
                // not sorting outputs
                let rows: Vec<Tuple> = sorted_iter.collect_vec();
                Ok((
                    NamedRows::new(
                        entry_head_or_default
                            .iter()
                            .map(|s| s.to_string())
                            .collect_vec(),
                        rows,
                    ),
                    clean_ups,
                ))
            }
        } else {
            let scan = if early_return {
                Right(Left(
                    result_store.early_returned_iter().map(|t| t.into_tuple()),
                ))
            } else if out_opts.limit.is_some() || out_opts.offset.is_some() {
                let limit = out_opts.limit.unwrap_or(usize::MAX);
                let offset = out_opts.offset.unwrap_or(0);
                Right(Right(
                    result_store
                        .all_iter()
                        .skip(offset)
                        .take(limit)
                        .map(|t| t.into_tuple()),
                ))
            } else {
                Left(result_store.all_iter().map(|t| t.into_tuple()))
            };

            if let Some((meta, relation_op, returning)) = &out_opts.store_relation {
                let to_clear = tx
                    .execute_relation(
                        self,
                        scan,
                        *relation_op,
                        meta,
                        &entry_head_or_default,
                        cur_vld,
                        callback_targets,
                        callback_collector,
                        top_level,
                        if *returning == ReturnMutation::Returning {
                            &meta.name.name
                        } else {
                            ""
                        },
                    )
                    .wrap_err_with(|| format!("when executing against relation '{}'", meta.name))?;
                clean_ups.extend(to_clear);
                let returned_rows =
                    tx.get_returning_rows(callback_collector, &meta.name, returning)?;

                Ok((returned_rows, clean_ups))
            } else {
                // memory budget (mnestic fork): the final result Vec is a
                // second copy of the store's rows — charged, fallible here.
                let rows: Vec<Tuple> = match &mem_budget {
                    Some(m) => {
                        let mut rows = Vec::new();
                        for (i, t) in scan.enumerate() {
                            m.charge(est_tuple_bytes(&t));
                            if i & 4095 == 0 {
                                m.error_if_tripped()?;
                            }
                            rows.push(t);
                        }
                        m.error_if_tripped()?;
                        rows
                    }
                    None => scan.collect_vec(),
                };

                Ok((
                    NamedRows::new(
                        entry_head_or_default
                            .iter()
                            .map(|s| s.to_string())
                            .collect_vec(),
                        rows,
                    ),
                    clean_ups,
                ))
            }
        };
        if let Some(poison) = governed_poison {
            poison.check()?;
        }
        #[cfg(feature = "test-hooks")]
        if result.is_ok() { execution_span.finish(); }
        result
    }
    pub(crate) fn list_running(&self) -> Result<NamedRows> {
        let rows = self
            .running_queries
            .lock()
            .unwrap()
            .iter()
            .map(|(k, v)| {
                vec![
                    DataValue::from(*k as i64),
                    DataValue::from(format!("{:?}", v.started_at)),
                ]
            })
            .collect_vec();
        Ok(NamedRows::new(
            vec!["id".to_string(), "started_at".to_string()],
            rows,
        ))
    }
    fn list_indices(&'s self, tx: &SessionTx<'_>, name: &str) -> Result<NamedRows> {
        let handle = tx.get_relation(name, false)?;
        let mut rows = vec![];
        for (name, (rel, cols)) in &handle.indices {
            rows.push(vec![
                json!(name),
                json!("normal"),
                json!([rel.name]),
                json!({ "indices": cols }),
            ]);
        }
        for (name, (rel, manifest)) in &handle.hnsw_indices {
            rows.push(vec![
                json!(name),
                json!("hnsw"),
                json!([rel.name]),
                json!({
                    "vec_dim": manifest.vec_dim,
                    "dtype": manifest.dtype,
                    "vec_fields": manifest.vec_fields,
                    "distance": manifest.distance,
                    "ef_construction": manifest.ef_construction,
                    "m_neighbours": manifest.m_neighbours,
                    "m_max": manifest.m_max,
                    "m_max0": manifest.m_max0,
                    "level_multiplier": manifest.level_multiplier,
                    "extend_candidates": manifest.extend_candidates,
                    "keep_pruned_connections": manifest.keep_pruned_connections,
                    "layout_version": manifest.normalized_layout_version(),
                    // Consumers can reject filtered indexes without reading filter text.
                    "has_filter": manifest.index_filter.is_some(),
                    "deferred_maintenance": manifest.deferred_maintenance,
                    "pending_cap": manifest.pending_cap,
                }),
            ]);
        }
        for (name, (rel, manifest)) in &handle.fts_indices {
            rows.push(vec![
                json!(name),
                json!("fts"),
                json!([rel.name]),
                json!({
                    "extractor": manifest.extractor,
                    "tokenizer": manifest.tokenizer,
                    "tokenizer_filters": manifest.filters,
                }),
            ]);
        }
        for (name, (rel, inv_rel, manifest)) in &handle.lsh_indices {
            rows.push(vec![
                json!(name),
                json!("lsh"),
                json!([rel.name, inv_rel.name]),
                json!({
                    "extractor": manifest.extractor,
                    "tokenizer": manifest.tokenizer,
                    "tokenizer_filters": manifest.filters,
                    "n_gram": manifest.n_gram,
                    "num_perm": manifest.num_perm,
                    "n_bands": manifest.n_bands,
                    "n_rows_in_band": manifest.n_rows_in_band,
                    "threshold": manifest.threshold,
                }),
            ]);
        }
        let rows = rows
            .into_iter()
            .map(|row| row.into_iter().map(DataValue::from).collect_vec())
            .collect_vec();
        Ok(NamedRows::new(
            vec![
                "name".to_string(),
                "type".to_string(),
                "relations".to_string(),
                "config".to_string(),
            ],
            rows,
        ))
    }
    fn list_columns(&'s self, tx: &SessionTx<'_>, name: &str) -> Result<NamedRows> {
        let handle = tx.get_relation(name, false)?;
        let mut rows = vec![];
        let mut idx = 0;
        for col in &handle.metadata.keys {
            let default_expr = col.default_gen.as_ref().map(|gen| format!("{}", gen));

            rows.push(vec![
                json!(col.name),
                json!(true),
                json!(idx),
                json!(col.typing.to_string()),
                json!(col.default_gen.is_some()),
                json!(default_expr),
            ]);
            idx += 1;
        }
        for col in &handle.metadata.non_keys {
            let default_expr = col.default_gen.as_ref().map(|gen| format!("{}", gen));

            rows.push(vec![
                json!(col.name),
                json!(false),
                json!(idx),
                json!(col.typing.to_string()),
                json!(col.default_gen.is_some()),
                json!(default_expr),
            ]);
            idx += 1;
        }
        let rows = rows
            .into_iter()
            .map(|row| row.into_iter().map(DataValue::from).collect_vec())
            .collect_vec();
        Ok(NamedRows::new(
            vec![
                "column".to_string(),
                "is_key".to_string(),
                "index".to_string(),
                "type".to_string(),
                "has_default".to_string(),
                "default_expr".to_string(),
            ],
            rows,
        ))
    }
    fn list_relations(&'s self, tx: &SessionTx<'_>) -> Result<NamedRows> {
        let lower = vec![DataValue::from("")].encode_as_key(RelationId::SYSTEM);
        let upper =
            vec![DataValue::from(String::from(LARGEST_UTF_CHAR))].encode_as_key(RelationId::SYSTEM);
        let mut rows: Vec<Vec<JsonValue>> = vec![];
        for kv_res in tx.store_tx.range_scan(&lower, &upper) {
            let (k_slice, v_slice) = kv_res?;
            if upper <= k_slice {
                break;
            }
            let meta = RelationHandle::decode(&v_slice)?;
            let n_keys = meta.metadata.keys.len();
            let n_dependents = meta.metadata.non_keys.len();
            let arity = n_keys + n_dependents;
            let name = meta.name;
            let access_level = if name.contains(':') {
                "index".to_string()
            } else {
                meta.access_level.to_string()
            };
            rows.push(vec![
                json!(name),
                json!(arity),
                json!(access_level),
                json!(n_keys),
                json!(n_dependents),
                json!(meta.put_triggers.len()),
                json!(meta.rm_triggers.len()),
                json!(meta.replace_triggers.len()),
                json!(meta.description),
            ]);
        }
        let rows = rows
            .into_iter()
            .map(|row| row.into_iter().map(DataValue::from).collect_vec())
            .collect_vec();
        Ok(NamedRows::new(
            vec![
                "name".to_string(),
                "arity".to_string(),
                "access_level".to_string(),
                "n_keys".to_string(),
                "n_non_keys".to_string(),
                "n_put_triggers".to_string(),
                "n_rm_triggers".to_string(),
                "n_replace_triggers".to_string(),
                "description".to_string(),
            ],
            rows,
        ))
    }
}

/// Evaluate a string expression in the context of a set of parameters and variables
pub fn evaluate_expressions(
    src: &str,
    params: &BTreeMap<String, DataValue>,
    vars: &BTreeMap<String, DataValue>,
) -> Result<DataValue> {
    _evaluate_expressions(src, params, vars).map_err(|err| {
        if err.source().is_none() {
            err.with_source_code(format!("{src} "))
        } else {
            err
        }
    })
}

/// Get the variables referenced in a string expression
pub fn get_variables(src: &str, params: &BTreeMap<String, DataValue>) -> Result<BTreeSet<String>> {
    _get_variables(src, params).map_err(|err| {
        if err.source().is_none() {
            err.with_source_code(format!("{src} "))
        } else {
            err
        }
    })
}

fn _evaluate_expressions(
    src: &str,
    params: &BTreeMap<String, DataValue>,
    vars: &BTreeMap<String, DataValue>,
) -> Result<DataValue> {
    let mut expr = parse_expressions(src, params)?;
    let mut ctx = vec![];
    let mut binding_map = BTreeMap::new();
    for (i, (k, v)) in vars.iter().enumerate() {
        ctx.push(v.clone());
        binding_map.insert(Symbol::new(k, Default::default()), i);
    }
    expr.fill_binding_indices(&binding_map)?;
    expr.eval(&ctx)
}

fn _get_variables(src: &str, params: &BTreeMap<String, DataValue>) -> Result<BTreeSet<String>> {
    let expr = parse_expressions(src, params)?;
    expr.get_variables()
}

/// Used for user-initiated termination of running queries (`::kill`) and
/// per-query wall-clock budgets (mnestic fork, query budget). Two independent
/// trip conditions, distinguished by the error they raise:
///
/// * `flag` — set by `::kill`; raises `eval::killed`.
/// * `deadline` — a monotonic instant computed from the effective budget
///   (a `:timeout` option, a per-call timeout, or the Db default); raises the
///   distinct `eval::timeout` once `Instant::now()` reaches it.
///
/// Cheap to clone (an `Arc` handle plus a `Copy` deadline), so it is threaded
/// into fixed rules and the RA enumeration pipeline. The carried deadline
/// replaces the old detached timer thread: no per-query thread leak, and
/// `:timeout` no longer depends on spawning a thread.
/// The query memory budget's trip diagnostic (mnestic fork; spec
/// `docs/specs/memory-budget.md`). Figures are logical estimates of
/// engine-held bytes, not process RSS. Retriable: the aborted query holds
/// nothing after the abort, and the Db and concurrent queries are unaffected.
#[derive(Debug, Error, Diagnostic)]
#[error(
    "Query exceeded its memory budget: estimated {used} bytes held (attempted charge \
     of {attempted} more) against a limit of {limit} bytes set by {knob}{at}"
)]
#[diagnostic(code(eval::mem_budget_exceeded))]
#[diagnostic(help(
    "The budget is the minimum of the per-block `:mem_limit` option, the per-call \
     run option, and the Db default (`set_default_query_mem_limit`) — a block can \
     only tighten it. Raise the governing knob, or narrow the query (check \
     `::explain` for full scans and unfactorized counts). The figures are \
     estimates of engine-held bytes, not process RSS."
))]
pub(crate) struct MemBudgetExceeded {
    pub(crate) used: usize,
    pub(crate) attempted: usize,
    pub(crate) limit: usize,
    pub(crate) knob: &'static str,
    /// Rule/epoch context, filled in by the evaluator when the trip surfaces
    /// inside a rule's evaluation (empty otherwise). A field rather than a
    /// `wrap_err` so the diagnostic code survives `format_error_as_json`.
    pub(crate) at: String,
}

/// Shared per-block estimated-bytes accounting for the query memory budget
/// (mnestic fork; spec `docs/specs/memory-budget.md`). Cheap to clone — one
/// `Arc`. Charging is infallible (the temp stores' write methods stay
/// non-`Result`); crossing the limit arms `tripped`, and every shipped check
/// cadence — the poisoned RA iterators, the per-rule `poison.check()`s —
/// converts it into the `eval::mem_budget_exceeded` error. The debit path
/// never trips and never underflows ("free should never throw").
#[derive(Debug, Clone)]
pub(crate) struct MemBudget {
    inner: Arc<MemBudgetInner>,
}

#[derive(Debug)]
struct MemBudgetInner {
    /// Live estimated bytes charged by this block's stores + staging.
    counter: AtomicUsize,
    /// Effective limit in bytes (min-composed from the knob triple).
    limit: usize,
    /// Which knob produced the effective limit, for the error message.
    knob: &'static str,
    tripped: AtomicBool,
    trip_used: AtomicUsize,
    trip_attempted: AtomicUsize,
}

impl MemBudget {
    pub(crate) fn new(limit: usize, knob: &'static str) -> Self {
        Self {
            inner: Arc::new(MemBudgetInner {
                counter: AtomicUsize::new(0),
                limit,
                knob,
                tripped: AtomicBool::new(false),
                trip_used: AtomicUsize::new(0),
                trip_attempted: AtomicUsize::new(0),
            }),
        }
    }
    /// Infallible charge: add estimated bytes; arm the trip if over limit.
    #[inline]
    pub(crate) fn charge(&self, n: usize) {
        let old = self.inner.counter.fetch_add(n, Ordering::Relaxed);
        if old.saturating_add(n) > self.inner.limit
            && !self.inner.tripped.swap(true, Ordering::Relaxed)
        {
            self.inner.trip_used.store(old, Ordering::Relaxed);
            self.inner.trip_attempted.store(n, Ordering::Relaxed);
        }
    }
    /// Infallible debit; never underflows, never trips, never un-trips.
    #[inline]
    pub(crate) fn debit(&self, n: usize) {
        // saturating at zero via fetch_update would cost a CAS loop; a plain
        // sub is safe because every debit releases a prior charge of the same
        // estimate (the stores' `charged` fields enforce the pairing).
        self.inner.counter.fetch_sub(n, Ordering::Relaxed);
    }
    /// Fallible charge for staging contexts (sort/result collection), which
    /// can error directly instead of waiting for a check cadence.
    #[inline]
    pub(crate) fn charge_checked(&self, n: usize) -> Result<()> {
        self.charge(n);
        self.error_if_tripped()
    }
    /// The check-cadence half: raise the trip as its diagnostic.
    #[inline]
    pub(crate) fn error_if_tripped(&self) -> Result<()> {
        if self.inner.tripped.load(Ordering::Relaxed) {
            bail!(MemBudgetExceeded {
                used: self.inner.trip_used.load(Ordering::Relaxed),
                attempted: self.inner.trip_attempted.load(Ordering::Relaxed),
                limit: self.inner.limit,
                knob: self.inner.knob,
                at: String::new(),
            });
        }
        Ok(())
    }
    /// Current live estimated bytes (observability; consumed by tests today
    /// and by the planned `::running` bytes column later).
    #[allow(dead_code)]
    pub(crate) fn used(&self) -> usize {
        self.inner.counter.load(Ordering::Relaxed)
    }
}

#[derive(Clone, Default)]
pub struct Poison {
    pub(crate) flag: Arc<AtomicBool>,
    pub(crate) parent_cancellation: Option<Arc<AtomicBool>>,
    pub(crate) deadline: Option<Instant>,
    /// Query memory budget (mnestic fork); `None` = unlimited. Rides the
    /// poison so every shipped check cadence also checks the budget trip.
    pub(crate) mem: Option<MemBudget>,
}

/// A monotonic clock reading for a wall-clock query budget, or `None` where no
/// Warn when a bulk-load path is about to write rows underneath HNSW/FTS/LSH
/// indexes it does not maintain (mnestic fork, hardening).
///
/// Both bulk paths — `import_relations` and `import_from_backup` — bypass the
/// per-row `:put` path that maintains those indexes, so the imported rows are
/// silently invisible to vector/text/LSH search until the index is rebuilt.
/// `import_relations` has warned since the fork's early hardening pass;
/// `import_from_backup` never did (0.12.1 fix), which is why this lives in one
/// place: the two must not drift again. B-tree secondary indexes are unaffected
/// — both paths maintain those.
///
/// A warning rather than a hard error, deliberately: import-then-rebuild is a
/// legitimate and common flow, and refusing it would break the very callers who
/// are doing the right thing. `verb` names the operation for the message
/// ("bulk import into", "backup restore into").
pub(crate) fn warn_if_indexes_stranded(handle: &RelationHandle, relation: &str, verb: &str) {
    let mut kinds = vec![];
    if !handle.hnsw_indices.is_empty() {
        kinds.push("HNSW");
    }
    if !handle.fts_indices.is_empty() {
        kinds.push("FTS");
    }
    if !handle.lsh_indices.is_empty() {
        kinds.push("LSH");
    }
    if kinds.is_empty() {
        return;
    }
    crate::runtime::diagnostics::emit(
        "import.stranded_indexes",
        format!(
            "{} relation '{}' does not maintain its {} index(es); the imported rows are \
             invisible to those indices until you rebuild them — run `::reindex {}`",
            verb,
            relation,
            kinds.join("/"),
            relation
        ),
        format!("run `::reindex {relation}`"),
    );
}

/// Write one already-coerced, storage-ordered bulk-import tuple while keeping
/// ordinary B-tree indexes synchronized. Search indexes, triggers, and
/// callbacks deliberately remain outside the bulk-import contract.
///
/// The equality check is against the coerced tuple, not the caller's source
/// row. This avoids needless index rewrites for reordered or differently
/// represented inputs and gives every bulk source one canonical comparison.
pub(crate) fn write_import_tuple(
    tx: &mut SessionTx<'_>,
    handle: &RelationHandle,
    tuple: Vec<DataValue>,
    is_delete: bool,
) -> Result<()> {
    let n_keys = handle.metadata.keys.len();
    let expected = if is_delete {
        n_keys
    } else {
        n_keys + handle.metadata.non_keys.len()
    };
    ensure!(
        tuple.len() == expected,
        "bulk import tuple for relation '{}' has {} columns, expected {}",
        handle.name,
        tuple.len(),
        expected
    );

    let keys = &tuple[..n_keys];
    let k_store = handle.encode_key_for_store(keys, Default::default())?;
    if !handle.indices.is_empty() {
        if let Some(existing) = tx.store_tx.get(&k_store, false)? {
            let mut old = keys.to_vec();
            try_extend_tuple_from_v(&mut old, &existing)?;
            if is_delete || old != tuple {
                for (idx_rel, extractor) in handle.indices.values() {
                    let idx_tup = extractor.iter().map(|i| old[*i].clone()).collect_vec();
                    let encoded = idx_rel.encode_key_for_store(&idx_tup, Default::default())?;
                    tx.store_tx.del(&encoded)?;
                }
            }
        }
    }

    if is_delete {
        tx.store_tx.del(&k_store)?;
        return Ok(());
    }

    let v_store = handle.encode_val_only_for_store(&tuple[n_keys..], Default::default())?;
    tx.store_tx.put(&k_store, &v_store)?;
    for (idx_rel, extractor) in handle.indices.values() {
        let idx_tup = extractor.iter().map(|i| tuple[*i].clone()).collect_vec();
        let encoded = idx_rel.encode_key_for_store(&idx_tup, Default::default())?;
        tx.store_tx.put(&encoded, &[])?;
    }
    Ok(())
}

/// Serializable descriptor of one relation column in a [`TxTimeExportBundle`].
#[derive(Debug, Clone, Eq, PartialEq, serde_derive::Serialize, serde_derive::Deserialize)]
pub struct TxTimeColumnSchema {
    pub name: String,
    pub typing: crate::data::relation::NullableColType,
    pub default_expr: Option<String>,
}

/// Serializable descriptor of a relation's exact schema (`keys` + `non_keys`,
/// types, nullability, and defaults) stored in a [`TxTimeExportBundle`].
#[derive(Debug, Clone, Eq, PartialEq, serde_derive::Serialize, serde_derive::Deserialize)]
pub struct TxTimeRelationSchema {
    pub keys: Vec<TxTimeColumnSchema>,
    pub non_keys: Vec<TxTimeColumnSchema>,
}

impl TxTimeRelationSchema {
    pub(crate) fn from_metadata(meta: &crate::data::relation::StoredRelationMetadata) -> Self {
        let conv = |col: &ColumnDef| TxTimeColumnSchema {
            name: col.name.to_string(),
            typing: col.typing.clone(),
            default_expr: col.default_gen.as_ref().map(|e| e.to_string()),
        };
        Self {
            keys: meta.keys.iter().map(conv).collect(),
            non_keys: meta.non_keys.iter().map(conv).collect(),
        }
    }
}

/// Portable transaction-time snapshot bundle produced by
/// [`Db::export_txtime_state`] and consumed by
/// [`Db::import_relations_with_history`] (mnestic fork, EA4 Batch 4.3).
#[derive(Debug, Clone, Default, serde_derive::Serialize, serde_derive::Deserialize)]
pub struct TxTimeExportBundle {
    /// Persisted commit-clock high-water mark at export time (`0` if never written).
    pub tt_hwm: i64,
    /// Exact schema metadata (`keys`, `non_keys`, types, nullability, defaults)
    /// for every relation in `relations`.
    pub schemas: BTreeMap<String, TxTimeRelationSchema>,
    /// Per-relation `::history_gc` floor (`relation_name -> cutoff_us`) for
    /// exported relations that have a floor set.
    pub gc_floors: BTreeMap<String, i64>,
    /// Full raw version rows (including `tt` and assertion/retraction flags) per relation.
    pub relations: BTreeMap<String, NamedRows>,
    /// Optional `mnestic_evict_audit` rows present in the snapshot.
    pub evict_audit: Option<NamedRows>,
}

impl TxTimeExportBundle {
    /// Convert this bundle to Cozo's portable JSON format (`DataValue::Validity`
    /// encoded as `[timestamp_us, is_assert]`).
    pub fn into_json(self) -> JsonValue {
        let relations: serde_json::Map<String, JsonValue> = self
            .relations
            .into_iter()
            .map(|(k, v)| (k, v.into_json()))
            .collect();
        let evict_audit = match self.evict_audit {
            Some(rows) => rows.into_json(),
            None => JsonValue::Null,
        };
        json!({
            "tt_hwm": self.tt_hwm,
            "schemas": self.schemas,
            "gc_floors": self.gc_floors,
            "relations": relations,
            "evict_audit": evict_audit,
        })
    }

    /// Reconstruct a bundle from Cozo's portable JSON format.
    pub fn from_json(value: &JsonValue) -> Result<Self> {
        let obj = value
            .as_object()
            .ok_or_else(|| miette!("TxTimeExportBundle requires a JSON object"))?;
        let tt_hwm = obj
            .get("tt_hwm")
            .and_then(|v| v.as_i64())
            .ok_or_else(|| miette!("TxTimeExportBundle requires integer 'tt_hwm' field"))?;
        let schemas: BTreeMap<String, TxTimeRelationSchema> = match obj.get("schemas") {
            Some(v) => serde_json::from_value(v.clone()).into_diagnostic()?,
            None => BTreeMap::new(),
        };
        let mut gc_floors = BTreeMap::new();
        if let Some(floors_val) = obj.get("gc_floors") {
            let floors_obj = floors_val
                .as_object()
                .ok_or_else(|| miette!("'gc_floors' must be a JSON object"))?;
            for (k, v) in floors_obj {
                let floor = v.as_i64().ok_or_else(|| {
                    miette!("gc_floor for relation '{}' must be an integer", k)
                })?;
                gc_floors.insert(k.clone(), floor);
            }
        }
        let rels_obj = obj
            .get("relations")
            .and_then(|v| v.as_object())
            .ok_or_else(|| miette!("TxTimeExportBundle requires object 'relations' field"))?;
        let mut relations = BTreeMap::new();
        for (k, v) in rels_obj {
            relations.insert(k.clone(), NamedRows::from_json(v)?);
        }
        let evict_audit = match obj.get("evict_audit") {
            None | Some(JsonValue::Null) => None,
            Some(v) => Some(NamedRows::from_json(v)?),
        };
        Ok(Self {
            tt_hwm,
            schemas,
            gc_floors,
            relations,
            evict_audit,
        })
    }
}

struct InvalidateTtBuildsOnDrop<'a> {
    registry: &'a crate::runtime::txtime_index::SharedBuildRegistry,
    ids: &'a [u64],
}

impl Drop for InvalidateTtBuildsOnDrop<'_> {
    fn drop(&mut self) {
        if self.ids.is_empty() {
            return;
        }
        let mut guard = self
            .registry
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for &id in self.ids {
            guard.invalidate(id, None);
        }
    }
}

/// Summary returned by [`Db::import_relations_with_history`] (mnestic fork, EA4 Batch 4.3).
#[derive(Debug, Clone, Default, PartialEq, Eq, serde_derive::Serialize, serde_derive::Deserialize)]
pub struct HistoryImportReport {
    /// Total raw version rows imported across all relations (including `mnestic_evict_audit`).
    pub rows_imported: usize,
    /// Effective persisted `tt_hwm` after the import commits.
    pub tt_hwm: i64,
    /// Search indexes (`"<relation>:<index>"`) not populated by raw history
    /// restore; run `::reindex <relation>` after import to rebuild them.
    pub indexes_needing_reindex: Vec<String>,
}

#[derive(Debug, Error, Diagnostic)]
#[error("cannot import historical rows into non-empty TxTime relation '{0}'")]
#[diagnostic(
    code(tx::history_import_non_empty),
    help(
        "merging historical timestamps into a non-empty relation would interleave commit history; \
         import into an empty relation or restore the full store with restore_backup()"
    )
)]
struct HistoryImportNonEmpty(String);

#[derive(Debug, Error, Diagnostic)]
#[error("cannot import relation '{0}' with history: schema does not match destination relation")]
#[diagnostic(
    code(tx::import_schema_mismatch),
    help("re-create the destination relation with the exact exported column names and types")
)]
struct HistoryImportSchemaMismatch(String);

#[derive(Debug, Error, Diagnostic)]
#[error("invalid transaction timestamp in history import: {0}")]
#[diagnostic(code(tx::history_import_invalid_tt))]
struct HistoryImportInvalidTt(String);

#[derive(Debug, Error, Diagnostic)]
#[error("invalid gc_floor for relation '{0}' in history import: {1}")]
#[diagnostic(code(tx::history_import_invalid_gc_floor))]
struct HistoryImportInvalidGcFloor(String, String);

fn export_relation_raw(tx: &SessionTx<'_>, handle: &RelationHandle) -> Result<NamedRows> {
    let size_hint = handle.metadata.keys.len() + handle.metadata.non_keys.len();
    let headers: Vec<String> = handle
        .metadata
        .keys
        .iter()
        .chain(handle.metadata.non_keys.iter())
        .map(|col| col.name.to_string())
        .collect();
    if handle.hnsw_view.is_some() {
        // A layout-v2 HNSW index exports its rows in the documented v1 shape.
        let rows = handle.scan_all(tx).collect::<Result<Vec<_>>>()?;
        return Ok(NamedRows::new(headers, rows));
    }
    let start = Tuple::default().encode_as_key(handle.id);
    let end = Tuple::default().encode_as_key(handle.id.next());
    let mut rows = vec![];
    for data in tx.store_tx.range_scan(&start, &end) {
        let (k, v) = data?;
        let tuple = try_decode_tuple_from_kv(&k, &v, Some(size_hint))?;
        rows.push(tuple);
    }
    Ok(NamedRows::new(headers, rows))
}

fn parse_history_tt(value: DataValue, is_bitemporal: bool, relation: &str) -> Result<Validity> {
    let vld = match value {
        DataValue::Validity(v) => v,
        DataValue::List(l) if l.len() == 2 => {
            let Some(ts) = l[0].get_int_strict() else {
                bail!(HistoryImportInvalidTt(format!(
                    "relation '{relation}': expected integer microsecond timestamp, got {:?}",
                    l[0]
                )));
            };
            let Some(is_assert) = l[1].get_bool() else {
                bail!(HistoryImportInvalidTt(format!(
                    "relation '{relation}': expected boolean assert flag, got {:?}",
                    l[1]
                )));
            };
            Validity {
                timestamp: ValidityTs(std::cmp::Reverse(ts)),
                is_assert: std::cmp::Reverse(is_assert),
            }
        }
        other => {
            bail!(HistoryImportInvalidTt(format!(
                "relation '{relation}': expected Validity or [ts_us, is_assert], got {other:?}"
            )));
        }
    };
    let ts = vld.timestamp.0 .0;
    ensure!(
        ts >= 0 && ts != i64::MAX,
        HistoryImportInvalidTt(format!(
            "relation '{relation}': timestamp {ts} must be in [0, i64::MAX)"
        ))
    );
    if is_bitemporal {
        ensure!(
            vld.is_assert.0,
            HistoryImportInvalidTt(format!(
                "relation '{relation}': bitemporal tt flag must be true (retractions ride the vt column)"
            ))
        );
    }
    Ok(vld)
}

fn persist_relation_handle(tx: &mut SessionTx<'_>, handle: &RelationHandle) -> Result<()> {
    let name_key = vec![DataValue::Str(handle.name.clone())].encode_as_key(RelationId::SYSTEM);
    let mut meta_val = vec![];
    serde::Serialize::serialize(
        handle,
        &mut rmp_serde::Serializer::new(&mut meta_val).with_struct_map(),
    )
    .into_diagnostic()?;
    tx.store_tx.put(&name_key, &meta_val)?;
    Ok(())
}

fn rebuild_tt_btree_indexes(tx: &mut SessionTx<'_>, handle: &RelationHandle) -> Result<()> {
    let current_rows: Vec<Tuple> = handle
        .skip_scan_all(tx, MAX_VALIDITY_TS)
        .collect::<Result<Vec<_>>>()?;
    for (idx_handle, extraction_indices) in handle.indices.values() {
        for row in &current_rows {
            let vals: Vec<DataValue> = extraction_indices
                .iter()
                .map(|&i| row[i].clone())
                .collect();
            let key = idx_handle.encode_key_for_store(&vals, Default::default())?;
            tx.store_tx.put(&key, &[])?;
        }
    }
    Ok(())
}

pub(crate) fn stranded_index_names(handle: &RelationHandle) -> Vec<String> {
    handle
        .hnsw_indices
        .keys()
        .chain(handle.fts_indices.keys())
        .chain(handle.lsh_indices.keys())
        .map(ToString::to_string)
        .collect()
}

/// monotonic clock is available: wasm has no `std` monotonic `Instant`, so on
/// that target queries simply carry no time budget rather than panicking on
/// `Instant::now()` (mnestic fork, query budget).
#[cfg(not(target_arch = "wasm32"))]
#[inline]
fn budget_now() -> Option<Instant> {
    Some(Instant::now())
}
#[cfg(target_arch = "wasm32")]
#[inline]
fn budget_now() -> Option<Instant> {
    None
}

/// The deadline `start + secs`, or `None` if `secs` is non-positive/non-finite
/// or the addition would overflow `Instant`. Saturating cast + `checked_add`,
/// so an infinite or absurdly large user-supplied budget (`:timeout 1e300`, an
/// HTTP `timeout` of `1e400`) yields "no deadline" — still interruptible via
/// `::kill` — instead of panicking. (mnestic fork, query budget)
fn deadline_from_secs(start: Instant, secs: f64) -> Option<Instant> {
    if !secs.is_finite() || secs <= 0.0 {
        return None;
    }
    // float→int casts saturate in Rust, so a huge finite `secs` clamps to
    // u64::MAX ms (~5.8e8 years) and `checked_add` then reports the overflow.
    let ms = (secs * 1000.0) as u64;
    start.checked_add(Duration::from_millis(ms))
}

impl Poison {
    /// Returns `Err` if the query has been killed (`eval::killed`) or has
    /// exceeded its wall-clock budget (`eval::timeout`). Cheap: an atomic load,
    /// plus one monotonic clock read only when a deadline is armed — safe at
    /// the batched (every-`POISON_CHECK_INTERVAL`-pulls) cadence it is called
    /// at, but keep it off any per-tuple inline path.
    #[inline(always)]
    pub fn check(&self) -> Result<()> {
        #[derive(Debug, Error, Diagnostic)]
        #[error("Running query is killed before completion")]
        #[diagnostic(code(eval::killed))]
        #[diagnostic(help("The query was killed by an explicit `::kill` command"))]
        struct ProcessKilled;

        if self.flag.load(Ordering::Relaxed) {
            bail!(ProcessKilled)
        }
        if self
            .parent_cancellation
            .as_ref()
            .is_some_and(|flag| flag.load(Ordering::Relaxed))
        {
            #[derive(Debug, Error, Diagnostic)]
            #[error("Parent transaction was cancelled")]
            #[diagnostic(code(eval::killed))]
            struct TransactionCancelled;
            bail!(TransactionCancelled)
        }

        // memory budget (mnestic fork): a charge that crossed the limit
        // armed the trip; every check cadence surfaces it as its own error.
        if let Some(mem) = &self.mem {
            mem.error_if_tripped()?;
        }

        if let Some(deadline) = self.deadline {
            if Instant::now() >= deadline {
                #[derive(Debug, Error, Diagnostic)]
                #[error("Query exceeded its time budget")]
                #[diagnostic(code(eval::timeout))]
                #[diagnostic(help(
                    "The query ran past its wall-clock budget, set by a `:timeout` \
                     option, a per-call timeout, or the Db default query timeout. \
                     Narrow the query or raise the budget."
                ))]
                struct QueryTimeout;
                bail!(QueryTimeout)
            }
        }
        Ok(())
    }

    /// Mark the query as killed (`::kill`); a subsequent [`Poison::check`]
    /// raises `eval::killed`.
    #[inline]
    pub(crate) fn kill(&self) {
        self.flag.store(true, Ordering::Relaxed);
    }

    /// Construct a poison carrying an optional wall-clock deadline (mnestic
    /// fork, query budget). The kill flag starts un-set.
    pub(crate) fn with_deadline(deadline: Option<Instant>) -> Self {
        Poison {
            flag: Arc::new(AtomicBool::new(false)),
            parent_cancellation: None,
            deadline,
            mem: None,
        }
    }
    /// Construct a poison carrying an optional wall-clock deadline AND an
    /// optional memory budget (mnestic fork; spec
    /// `docs/specs/memory-budget.md`).
    pub(crate) fn with_limits(deadline: Option<Instant>, mem: Option<MemBudget>) -> Self {
        Poison {
            flag: Arc::new(AtomicBool::new(false)),
            parent_cancellation: None,
            deadline,
            mem,
        }
    }
}

#[derive(Debug, Clone)]
struct MissingIndexAdvisory {
    message: String,
    hint: String,
}

fn stored_handle_of(ra: &RelAlgebra) -> Option<&RelationHandle> {
    match ra {
        RelAlgebra::Stored(r) => Some(&r.storage),
        RelAlgebra::StoredWithValidity(r) => Some(&r.storage),
        RelAlgebra::StoredBitemporal(r) => Some(&r.storage),
        _ => None,
    }
}

fn col_name_at(handle: &RelationHandle, pos: usize) -> Option<&str> {
    if pos < handle.metadata.keys.len() {
        Some(handle.metadata.keys[pos].name.as_str())
    } else {
        handle
            .metadata
            .non_keys
            .get(pos - handle.metadata.keys.len())
            .map(|c| c.name.as_str())
    }
}

fn is_temporal_col(handle: &RelationHandle, pos: usize) -> bool {
    handle.metadata.keys.get(pos).is_some_and(|k| {
        matches!(
            k.typing.coltype,
            crate::data::relation::ColType::Validity | crate::data::relation::ColType::TxTime
        )
    })
}

fn build_missing_index_advisory(
    rule_name: &str,
    op: &str,
    handle: &RelationHandle,
    positions: &[usize],
) -> Option<MissingIndexAdvisory> {
    if handle.is_temp || handle.name.starts_with('_') || handle.name.contains(':') {
        return None;
    }
    let mut bound_cols: Vec<String> = Vec::new();
    for &pos in positions {
        if let Some(name) = col_name_at(handle, pos) {
            if !bound_cols.iter().any(|c| c == name) {
                bound_cols.push(name.to_string());
            }
        }
    }
    if bound_cols.is_empty() {
        return None;
    }
    let message = format!(
        "missing index on relation '{}' for bound column(s) [{}] in rule '{}': \
         falling back to full-relation scan ({})",
        handle.name,
        bound_cols.join(", "),
        rule_name,
        op
    );
    let binds_temporal = positions.iter().any(|&p| is_temporal_col(handle, p));
    let hint = if handle.has_txtime() {
        "bind a leading primary-key prefix (secondary indexes are not yet supported on TxTime relations)".to_string()
    } else if positions.contains(&0) || binds_temporal {
        "bind a contiguous leading primary-key prefix or filter after a keyed lookup \
         (a secondary index is not selected when primary-key column 0 or a temporal column is bound)"
            .to_string()
    } else {
        let mut suggested_cols = bound_cols.clone();
        for key in &handle.metadata.keys {
            if matches!(
                key.typing.coltype,
                crate::data::relation::ColType::Validity | crate::data::relation::ColType::TxTime
            ) {
                continue;
            }
            if !suggested_cols.iter().any(|c| c == key.name.as_str()) {
                suggested_cols.push(key.name.to_string());
            }
        }
        let idx_name = format!("by_{}", bound_cols.join("_"));
        format!(
            "create a secondary index covering the lookup, e.g. `::index create {}:{} {{{}}}`",
            handle.name,
            idx_name,
            suggested_cols.join(", ")
        )
    };
    Some(MissingIndexAdvisory { message, hint })
}

/// Detect joins against stored relations that bind column(s) not covered by any
/// primary-key prefix or secondary index, causing a silent full-relation scan
/// (`stored_mat_join` / `stored_neg_mat_join` / `stored_bt_mat_join` /
/// `stored_vld_neg_mat_join` / `stored_bt_neg_mat_join`) (E8).
fn collect_missing_index_advisories(
    strata: &[CompiledProgram],
    keyed_access: bool,
) -> Vec<MissingIndexAdvisory> {
    let mut seen: BTreeSet<(String, String, Vec<usize>)> = BTreeSet::new();
    let mut out = Vec::new();
    for p in strata {
        for (rule_name, v) in p {
            let CompiledRuleSet::Rules(rules) = v else {
                continue;
            };
            let rule_label = rule_name.to_string();
            for CompiledRule { relation, .. } in rules {
                let mut stack = vec![relation];
                while let Some(rel) = stack.pop() {
                    match rel {
                        RelAlgebra::Join(inner) => {
                            if inner.left.is_unit() {
                                stack.push(&inner.right);
                                continue;
                            }
                            stack.push(&inner.left);
                            stack.push(&inner.right);
                            if inner.joiner.right_keys.is_empty() {
                                continue;
                            }
                            let op = inner.join_type(keyed_access);
                            if matches!(op, "stored_mat_join" | "stored_bt_mat_join") {
                                if let Some(handle) = stored_handle_of(&inner.right) {
                                    if let Ok((_, positions)) = inner.joiner.join_indices(
                                        &inner.left.bindings_after_eliminate(),
                                        &inner.right.bindings_after_eliminate(),
                                    ) {
                                        let key = (
                                            rule_label.clone(),
                                            handle.name.to_string(),
                                            positions.clone(),
                                        );
                                        if seen.insert(key) {
                                            if let Some(adv) = build_missing_index_advisory(
                                                &rule_label,
                                                op,
                                                handle,
                                                &positions,
                                            ) {
                                                out.push(adv);
                                            }
                                        }
                                    }
                                }
                            }
                        }
                        RelAlgebra::NegJoin(inner) => {
                            stack.push(&inner.left);
                            stack.push(&inner.right);
                            if inner.joiner.right_keys.is_empty() {
                                continue;
                            }
                            let op = inner.join_type(keyed_access);
                            if matches!(
                                op,
                                "stored_neg_mat_join"
                                    | "stored_vld_neg_mat_join"
                                    | "stored_bt_neg_mat_join"
                            ) {
                                if let Some(handle) = stored_handle_of(&inner.right) {
                                    if let Ok((_, positions)) = inner.joiner.join_indices(
                                        &inner.left.bindings_after_eliminate(),
                                        &inner.right.bindings_after_eliminate(),
                                    ) {
                                        let key = (
                                            rule_label.clone(),
                                            handle.name.to_string(),
                                            positions.clone(),
                                        );
                                        if seen.insert(key) {
                                            if let Some(adv) = build_missing_index_advisory(
                                                &rule_label,
                                                op,
                                                handle,
                                                &positions,
                                            ) {
                                                out.push(adv);
                                            }
                                        }
                                    }
                                }
                            }
                        }
                        RelAlgebra::Reorder(r) => stack.push(&r.relation),
                        RelAlgebra::Filter(f) => stack.push(&f.parent),
                        RelAlgebra::Unification(u) => stack.push(&u.parent),
                        RelAlgebra::HnswSearch(s) => stack.push(&s.parent),
                        RelAlgebra::FtsSearch(s) => stack.push(&s.parent),
                        RelAlgebra::LshSearch(s) => stack.push(&s.parent),
                        _ => {}
                    }
                }
            }
        }
    }
    out
}

pub(crate) fn seconds_since_the_epoch() -> Result<f64> {
    #[cfg(not(target_arch = "wasm32"))]
    let now = SystemTime::now();
    #[cfg(not(target_arch = "wasm32"))]
    return Ok(now
        .duration_since(UNIX_EPOCH)
        .into_diagnostic()?
        .as_secs_f64());

    #[cfg(target_arch = "wasm32")]
    Ok(js_sys::Date::now())
}

#[cfg(all(test, feature = "storage-rocksdb"))]
mod ingest_tests;

#[cfg(all(test, not(target_arch = "wasm32")))]
mod admission_order_tests {
    use super::*;
    use crate::{DbInstance, GovernedTransactionOptions, ScriptMutability, ScriptRunOptions};

    fn waiting(db: &DbInstance, count: usize) {
        let end = Instant::now() + Duration::from_secs(5);
        loop {
            let pending = match db {
                DbInstance::Mem(db) => db.writer_admission.queued_len(),
                #[cfg(feature = "storage-sqlite")]
                DbInstance::Sqlite(db) => db.writer_admission.queued_len(),
                #[cfg(feature = "storage-rocksdb")]
                DbInstance::RocksDb(db) => db.writer_admission.queued_len(),
                #[allow(unreachable_patterns)]
                _ => unreachable!(),
            };
            if pending == count { return; }
            assert!(Instant::now() < end, "operation queued before taking relation/storage locks");
            std::thread::yield_now();
        }
    }

    #[test]
    fn governed_writer_can_finish_while_mutation_and_build_are_queued() {
        let engines = ["mem", #[cfg(feature = "storage-sqlite")] "sqlite", #[cfg(feature = "storage-rocksdb")] "rocksdb"];
        for engine in engines {
            let dir = tempfile::tempdir().unwrap();
            let db = DbInstance::new(engine, dir.path().join("db").to_str().unwrap(), "{}").unwrap();
            db.run_script(":create doc {id:String => body:String}", BTreeMap::new(), ScriptMutability::Mutable).unwrap();
            let (mut client, worker) = db.governed_transaction(true,
                GovernedTransactionOptions::new(Instant::now() + Duration::from_secs(10))).unwrap();
            let worker = std::thread::spawn(move || worker.run());
            client.run_script("?[id,body] <- [['a','first']] :put doc{id=>body}", BTreeMap::new()).unwrap();
            let other = db.clone();
            let mutation = std::thread::spawn(move || other.run_script_with_options(
                "?[id,body] <- [['a','second']] :put doc{id=>body}", BTreeMap::new(), ScriptMutability::Mutable,
                ScriptRunOptions::new().with_timeout(8.0)));
            #[cfg(feature = "storage-rocksdb")]
            if engine == "rocksdb" {
                // A is admitted globally and blocked by G's catalog/row lock.
                let end = Instant::now() + Duration::from_secs(5);
                let DbInstance::RocksDb(inner) = &db else { unreachable!() };
                while inner.writer_admission.active_readers() < 2 {
                    assert!(Instant::now() < end);
                    std::thread::yield_now();
                }
            }
            if engine != "rocksdb" { waiting(&db, 1); }
            let other = db.clone();
            let build = std::thread::spawn(move || other.run_script_with_options(
                "::fts create doc:text {extractor:body,tokenizer:Simple,filters:[Lowercase]}",
                BTreeMap::new(), ScriptMutability::Mutable, ScriptRunOptions::new().with_timeout(8.0)));
            waiting(&db, if engine == "rocksdb" { 1 } else { 2 });
            client.run_script("?[id,body] <- [['c','third']] :put doc{id=>body}", BTreeMap::new()).unwrap();
            client.commit().unwrap();
            worker.join().unwrap();
            if let Err(error) = mutation.join().unwrap() {
                // Rocks created this transaction before G committed the same
                // key. Optimistic validation can reject its stale snapshot;
                // that is distinct from an admission timeout/deadlock.
                assert_eq!(engine, "rocksdb");
                assert!(crate::is_tx_conflict(&error), "{error:?}");
                assert!(format!("{error:?}").contains("Resource busy"), "{error:?}");
            }
            build.join().unwrap().unwrap();
            let rows = db.run_script("?[id] := *doc{id}", BTreeMap::new(), ScriptMutability::Immutable).unwrap();
            assert_eq!(rows.rows.len(), 2);
        }
    }
}
