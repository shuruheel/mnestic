# mnestic

**mnestic** is an independently maintained fork of
[CozoDB](https://github.com/cozodb/cozo) — a transactional,
relational-graph-vector database that uses Datalog for queries ("the
hippocampus for AI"). The fork continues the project as a substrate for
**agentic memory**, with performance, correctness, and operational work on top
of upstream `481af05` (the last upstream commit, 2024-12-04).

> mnestic is **not** the official CozoDB and is not affiliated with or endorsed
> by its original authors. All credit for the original design belongs to Ziyang
> Hu and the Cozo Project Authors. See
> [`FORK.md`](https://github.com/shuruheel/mnestic/blob/main/FORK.md) for
> provenance and licensing, and
> [`CHANGELOG-FORK.md`](https://github.com/shuruheel/mnestic/blob/main/CHANGELOG-FORK.md)
> for what diverges from upstream.

## What mnestic adds over CozoDB

Upstream's last commit was 2024-12-04. mnestic continues the engine, with these
capabilities on top of it:

- **Cached graph projections** — `::graph create G { edges: knows }` names an
  in-memory adjacency that twelve graph algorithms reuse across queries instead
  of rebuilding on every call. Always fresh: a projection never serves data
  differing from what the consuming transaction's own scan would return, and a
  write to a source frees what was built from it.
  ([spec](https://github.com/shuruheel/mnestic/blob/main/docs/specs/graph-projection.md))
- **Budgeted weighted traversal** — `BudgetedTraversal` expands cheapest-first
  from a set of seeds, over non-negative weights, under a global distinct-node
  budget (plus optional cost ceiling and exact hop bound) and an in-expansion
  admission gate, emitting each admitted node's `(cost, parent, depth)`.
  Deterministic by construction, interruptible, and able to consume a cached
  graph projection — the primitive for filling a fixed context window with the
  cheapest graph neighborhood around a set of search hits.
  ([spec](https://github.com/shuruheel/mnestic/blob/main/docs/specs/budgeted-traversal.md))
- **Bitemporality** — a `TxTime` column type with a crash-safe monotone commit
  clock, `:as_of` reads, the two-level `(valid time, transaction time)`
  resolution, and `::history` / `::history_gc` / `::evict`.
  ([spec](https://github.com/shuruheel/mnestic/blob/main/docs/specs/bitemporality.md))
- **Calendar-aware datetime library** — component extractors (`dt_year` …
  `dt_dow`), `dt_trunc`, calendar-aware `dt_add` / `dt_diff`, timezone-aware
  `dt_format`, and `dt_to_validity` — the typed bridge from float Unix *seconds*
  to a `Validity`'s integer microseconds, so a timestamp reaches the valid-time
  axis *as* a validity rather than a bare number whose unit the engine must
  guess.
- **Provenance semirings** — user-defined absorptive combines inside recursion
  (`Db::register_custom_aggr`), the `min_cost_k` bounded-meet aggregate returning
  the *k* best derivations with their evidence chains, and `:reconcile`
  recompute-based belief revision.
  ([spec](https://github.com/shuruheel/mnestic/blob/main/docs/specs/provenance-semirings.md))
- **Skyline / Pareto-frontier aggregates** — `pareto_min` / `pareto_max` keep, per
  group, the non-dominated set over a numeric vector (native componentwise
  dominance), surfacing a *contested set* — answers none of which beats another —
  instead of collapsing to one winner. Reachable from every binding through plain
  `run_script`; arbitrary caller-defined dominance is available in Rust via
  `register_bounded_meet_aggr`.
  ([spec](https://github.com/shuruheel/mnestic/blob/main/docs/specs/antichain-bounded-meet.md))
- **In-engine hybrid retrieval** — reciprocal-rank fusion over vector, full-text
  and graph legs as one Datalog-composable fixed rule, with MMR diversification.
  Each leg is optional, and a graph leg can run as budgeted cheapest-first
  expansion — seeded from the vector/FTS hits — to fill a fixed context budget
  with the cheapest graph neighborhood around what recall found.
- **Read-only Cypher** — an openCypher subset translated to CozoScript (alpha;
  feature `cypher`, off by default).
  ([spec](https://github.com/shuruheel/mnestic/blob/main/docs/specs/cypher-read.md))
- **Stored / named queries** — `::query create/list/show/run/remove` persists
  reusable, optionally typed and defaulted read rules. Invoke one by name or as
  a normal rule atom; atom form is hygienically spliced before magic-set
  rewriting, so caller bindings specialize through the stored rule chain.
  ([spec](https://github.com/shuruheel/mnestic/blob/main/docs/specs/stored-queries.md))
- **Atomic Parquet / Arrow copy-in** — the feature-gated host API imports one
  local Parquet or Arrow IPC file into an existing relation in a single
  transaction, with explicit conversion/resource limits and a report naming
  search indexes that require rebuilding.
  ([spec](https://github.com/shuruheel/mnestic/blob/main/docs/specs/parquet-arrow.md))
- **Candidate-scoped full-text retrieval** — `candidates:` restricts an FTS
  atom to an allowlist of base-relation primary keys before top-k truncation,
  while retaining corpus-global BM25 scores for eligible documents.
  ([spec](https://github.com/shuruheel/mnestic/blob/main/docs/specs/fts-candidates.md))
- **Faster lookups and plans** — equality pushdown turns post-filter point
  lookups into keyed seeks (~28× at 5k rows), plus a deterministic greedy join
  reorder and a default-on factorized `count()` rewrite (covering inequalities,
  behind a type gate).
- **Non-blocking vector index builds** — HNSW builds in RAM in parallel and no
  longer blocks reads for minutes; search-path neighbour vectors batch-fetch
  through RocksDB `MultiGet`.
- **Operational recovery** — `::reindex` rebuilds a relation's HNSW / FTS / LSH
  indexes in place from the configuration the database already stores, so a bulk
  load or a backup restore (neither of which maintains those indexes) has a repair
  path that is not "drop it and reconstruct the creation script by hand"; and
  `::repair_corrupt` surgically deletes truncated tuples instead of forcing you to
  drop a database that fails an integrity check.
- **Interruptibility that works** — `::kill` and `:timeout` abort running
  queries, including long graph-adjacency builds.
- **Governed multi-transactions** — a native Rust host-owned
  worker retains admission through cancellation and cleanup, with one deadline,
  bounded idle waiting, inherited statement memory limits and warning flushes.
  Any query error aborts the transaction; the legacy API remains available.
  ([contract](https://github.com/shuruheel/mnestic/blob/main/docs/specs/governed-transactions.md))

Everything else — CozoScript, the storage engines, the data model — is upstream
CozoDB, unchanged unless noted in
[`CHANGELOG-FORK.md`](https://github.com/shuruheel/mnestic/blob/main/CHANGELOG-FORK.md).

## New in 0.21.0

**Faster writes and reads: a packed HNSW layout, top-k full-text ranking, keyed temporal joins, and persisted BM25 totals by default.**

- **HNSW layout v2 for new indexes:** each vertex's out-links are one packed row plus an exact reverse-edge row per link, so a neighbour read is one point lookup and pruning or removal needs no scan. On the `hnsw_ab` harness (20,000 vectors, RocksDB) an insert costs 39–51% less than on layout v1 and a 100-row transaction-time commit holds its lock 64–70% less time, with recall unchanged. Existing indexes stay v1 until `::reindex`; `::hnsw create … { layout: 1 }` keeps the old layout. The index stays readable as a graph relation (`*rel:idx{layer: 0, fr_id, to_id, dist}`) on either layout.
- **Full-text search:** plain-term and `OR` queries rank only the top k (16 ms against 33–40 ms on 400k documents); `lookup:` / `lookup_bind:` filter ranked hits on columns of a second relation keyed like the first; persisted BM25 corpus totals are on by default for RocksDB and maintained by the engine, so searches no longer rescan an index while writes commit (full-text p99 under 20 writes/s at 400k chunks: 3,364 → 51 ms).
- **Keyed joins on temporal relations:** a join that binds a transaction-time or validity relation's whole key seeks it instead of materializing the relation (255 → 18 ms on a 160k-row relation).
- **Fixes:** `true` followed by whitespace evaluates to `true` (it was `false` since 0.8.0); FTS `candidates` on transaction-time relations take the logical key; SST ingest no longer leaves empty staging files.

**Before upgrading:** 0.20.0 and earlier cannot read a v2 HNSW index. Full-text ties now rank by ascending document key, and HNSW distances on `f32` vectors can differ in their last bits. No storage version change; `mnestic-rocks` moves to 0.1.15. Details: [`CHANGELOG-FORK.md`](https://github.com/shuruheel/mnestic/blob/main/CHANGELOG-FORK.md).

## From 0.20.0

**Complete transaction-time indexing, triggers, projections, and history-preserving backup/restore — plus keyed planner seeks, parallel native `hybrid_search`, and GCC 15+ RocksDB builds.**

- **Transaction-time (`TxTime`) current-belief search, B-tree indexes, triggers, graph projections, and history I/O:** FTS, HNSW, LSH, and secondary B-tree indexes (`::index create`) now maintain current asserted beliefs on `tt-only` relations (with off-lock RocksDB `SortedKvArena` SST backfills, `WRITE_ONLY` shadow dual-write maintenance, and persistent shadow `VectorCache`). `:as_of` vector queries execute a bounded exact history scan (`hnsw_history_scan`, 200,000-row fail-closed bound). `::set_triggers` (`on put`/`on rm`) and cached `::graph` projections work on `tt-only` relations, and `export_txtime_state` / `import_relations_with_history` / `import_from_backup` preserve full `TxTime` history, `gc_floor`, and monotonic `tt_hwm`.
- **Planner keyed access & stored negation:** Trailing equalities, full-key joins with nonadjacent value columns (`stored_point_join`), and stored negations (`stored_neg_point_join`) use keyed point lookups instead of full-relation scans. Unindexed stored joins now emit `missing_index_advisory` in `::explain` and `query.missing_index` in `::warnings`.
- **Native parallel `hybrid_search` & HNSW/FTS query speedups:** Single-snapshot parallel leg execution in `Db::hybrid_search` (`GraphLeg` adds `target_relation`/`target_node_col`/`target_id_col`/`limit`), 128 MiB default RocksDB block cache, raw-KV HNSW neighbour decoding, zero-allocation FTS posting fast path, and batched top-`k` fetches.
- **Operational diagnostics & GCC 15+ fix:** Shared relation storage IDs now surface `storage.relation_id_collision` through `::warnings` at open, and `mnestic-rocks` moves to **0.1.14** to include `<cstdint>` for GCC 15+ builds.

No storage-format change; existing databases open without migration. `mnestic-rocks` moves to 0.1.14.

## From 0.19.4

**A full-text posting with no row no longer fails the search.** A search reads
the row of every ranked hit, and a missing row raised `corrupted index`, so one
stale posting failed every query that ranked it. The search now skips that hit,
returns the next-best one in its place, and records an `fts.dangling_posting`
warning (`::warnings`); `cozo::fts_dangling_postings_skipped()` returns the
process-wide count.

Such postings exist where a relation with only a full-text index was updated in
place by a release through 0.12.0 and never rebuilt, or where rows were removed
by bulk import. `::reindex <relation>` removes them.

No storage-format change; `mnestic-rocks` stays 0.1.13.

## From 0.19.3

**Full-text search no longer rescans its index when writes overlap.** BM25 needs
each index's document and token totals. They lived only in memory, so a search
after opening a database, or one whose snapshot overlapped a write commit,
rescanned every posting of the index. On RocksDB at 40,000 documents such a
search took 1,168 ms at the median against 122 ms warm; the scan grows with the
index.

- `db.enable_persisted_fts_stats()` (RocksDB) stores the totals inside each
  index as a base record plus one delta record per write transaction. Writers
  never contend on them. A read-only search sums them for its snapshot: exact,
  and no scan.
- `db.seed_fts_stats()` computes the base once without pausing writers;
  `db.fold_fts_stats(min_deltas)` folds deltas into the base (call it
  periodically); `db.verify_fts_stats()` and `db.repair_fts_stats()` check and
  correct them against a scan.
- Records are trusted only if nothing else wrote to the store since the last
  clean close, compared through RocksDB's sequence number. After a crash, a
  restore, or a write by an engine without this feature, they are ignored until
  reseeded. Off unless enabled.

Also new: governed transactions from Python (see the PyPI readme). No storage
version change; `mnestic-rocks` moves to 0.1.13.

## From 0.19.2

**Faster writes, complete filtered search, no ANN-orphaned rows.** Measured at
40,000 rows (dim 384) against 0.19.0 on SQLite:

- **SQLite uses a write-ahead log by default** (`synchronous = FULL`, so an
  acknowledged commit still survives power loss), a 32 MiB page cache, a 5 s busy
  timeout, and `WITHOUT ROWID` storage for new files. Update p50 300 → 20 ms,
  delete p50 193 → 7 ms, hybrid search p50 189 → 37 ms. Existing files switch to WAL on
  first open and gain `-wal`/`-shm` sidecars while open; use `::backup` to copy a
  database. Opt out with `{"journal_mode": "delete"}`.
- **No corpus scan on the write path:** the first write after opening a database
  with a full-text index took 7.8 s; it now takes 0.03 s. The first search seeds
  BM25 totals instead.
- **Unchanged fields skip index work:** editing only text keeps the HNSW entry;
  re-embedding keeps the FTS postings.
- **Filtered vector search is complete:** when fewer than `k` candidates pass a
  `filter:`, the search scores every eligible row exactly (bounded at 200,000
  rows, else warns `hnsw.filtered_incomplete`). A 1.9% filter went from recall@10
  0.18 to 1.0; a partial index remains the fast path (0.999 at 8 ms).
- **HNSW orphan guards:** fallback repairs no longer leave a vector with no
  incoming edge, which no search could reach. No writes are rejected under churn
  (0.19.0: 517 of 6,000).
- **Python `mnestic.MnesticError`** (an `Exception` subclass; `args[0]` unchanged)
  with `code`, `kind`, `retryable` and `message`.

No storage-format change.

### From 0.19.1

HNSW repair limits fall back with a structured `hnsw.repair_fallback` warning
instead of failing the write (0.19.0 rejected 3,293 writes over ten churn rounds
at 10,000 rows). Rows the fallback leaves hard to reach stay available to exact
scans, keyed queries and other indexes; `::reindex <relation>` rebuilds the graph.

### From 0.19.0

0.19.0 added governed native Rust transactions and repaired transactional FTS
statistics and HNSW mutation connectivity.

- **Governed transactions (native Rust):** `db.governed_transaction(write, options)`
  returns a serialized client and host-owned worker. One deadline, bounded idle
  waiting, inherited statement memory limits and warning flushes apply across the
  transaction; every query error rolls it back. Hosts retain admission until the
  worker exits. Cancellation is cooperative and can race a commit, so hosts must
  reconcile uncertain outcomes. Python and other bindings do not expose this API.
- **BREAKING (results):** FTS scores/top-k now use statistics from the querying
  transaction's posting snapshot and pending writes. Aborts and failed commits no
  longer leak speculative totals. Recheck score thresholds and ranking fixtures;
  there is no legacy-statistics switch. Overlapping snapshots may rescan postings.
- **Rebuild pre-0.19 HNSW indexes with `::reindex <relation>`** after a backup, then
  validate search against exact base-row/vector queries. New mutations preserve
  directed paths; existing disconnections and missing legacy reverse records need
  that explicit rebuild. From 0.19.1 a repair that
  exceeds local degree/work caps falls back instead of failing the write and
  records an `hnsw.repair_fallback` warning.
- `::warnings` stays responsive during active memory/SQLite transactions.
  `parser.string_decoding_changed` is retired as promised; decoding is unchanged.
  The permanent 0.18 migration guidance still applies to legacy scripts.

Storage encoding and `mnestic-rocks` 0.1.12 are unchanged. The local repair caps
are not total memory or latency guarantees; filtered-ANN eligibility and its
approximate-recall limitations remain. Schedule maintenance time for index rebuilds
and evaluate write costs on your workload. A focused comparison between two 0.19
builds measured write p95 increases of 3.1% on RocksDB and 11.8% on SQLite, with
seed-sensitive tails; a separate one-seed window also showed roughly 16% increases
in selected exact scans. These are not 0.18-to-0.19 measurements or a bound on
upgrade cost. No general speedup or exact ANN recall is promised.

Full upgrade guidance is in the [`CHANGELOG-FORK.md`](https://github.com/shuruheel/mnestic/blob/main/CHANGELOG-FORK.md).

## Importable name

The published crate is `mnestic`, but the importable Rust crate name is `cozo`,
so existing CozoDB code works unchanged:

```toml
[dependencies]
mnestic = "0.21.0"
```

```rust
use cozo::{DbInstance, ScriptMutability};
```

The query language (CozoScript / Datalog) and engine semantics are unchanged
unless noted in the fork changelog.

## Features

Default is `compact` (SQLite backend). RocksDB, vector (HNSW), full-text search,
and graph-algorithm features match upstream Cozo 0.7.x. See the crate docs and
the [upstream CozoDB documentation](https://docs.cozodb.org/) for the query
language and feature flags.

## License

Mozilla Public License 2.0. Original work © 2022 The Cozo Project Authors;
fork modifications © 2026 Shan Rizvi.
