# mnestic fork changelog

Divergences from upstream CozoDB `481af05` (2024-12-04). See `FORK.md` for
provenance and licensing.

## Unreleased

Vector indexes that stay whole, and say so when they are not. An HNSW index
can now defer graph maintenance for new rows, which makes a single-row insert
of a new key about 10× cheaper at 40,000 rows and 49× at 400,000, while every
committed row stays visible to the next search. `::hnsw verify` checks an
index for damage without changing it, and damaged index bytes now fail an
operation with an error instead of panicking the process. Inserts, deletes and
bulk builds no longer leave rows that no search returns, and parallel bulk
builds of ordered data search at least as well as serial ones. A write that
loses a race with a concurrent writer fails with one retryable code,
`tx::conflict`.

```
::hnsw create docs:vec { dim: 384, dtype: F32, fields: [v], distance: Cosine,
                         m: 16, ef_construction: 50, deferred_maintenance: true }
::hnsw verify docs:vec
```

| Measurement | Before | After |
|---|---:|---:|
| Single-row insert of a new key, 40k rows, p50 (synchronous → deferred) | 2.43 ms | 0.25 ms |
| Single-row insert of a new key, 400k rows, p50 (synchronous → deferred) | 22.9 ms | 0.47 ms |
| Single-row replace of an indexed row, 400k rows, p50 (synchronous → deferred) | 24.8 ms | 5.26 ms |
| Single-row removals that cut rows off layer 0, 69,000-removal sweep (v2, `m` 2–4) | 8 | 0 |
| Recall@10 at `ef: 64`, parallel bulk build, rows in cluster order | 0.806 | 0.943 |

The latency rows are `examples/hnsw_deferred_latency.rs` (release build,
RocksDB, 384-dim clustered vectors, Cosine, `m: 16`, `ef_construction: 50`,
`pending_cap: 512`, 1,000 back-to-back single-row scripts per phase with the
synchronous and deferred relations alternating, the background drain running,
each run started with the 1-minute load average below 3; 40k is the median of
3 runs, 400k one run). Deletes cost the same either way. The recall row is `hnsw_ab` with `order=sorted`
(100,000 clustered 384-dim vectors, `ef_construction: 50`, RocksDB, 8 builds
over 2 seeds); with rows in random order recall is unchanged.

**Before upgrading:**

- **An index created with `deferred_maintenance: true` cannot be opened by
  0.21.0 or earlier.** It is stored as HNSW layout 3, which they refuse
  ("unsupported HNSW layout version 3; upgrade mnestic"). Before going back to
  0.21.0, drain (`drain_hnsw_pending(None)`) and drop every deferred index, or
  recreate it without the option. Indexes created without it are stored
  exactly as before.
- **Write conflicts fail with a different error.** On RocksDB, a write that
  loses a race with a concurrent writer used to fail with a raw `rocksdb::kBusy`
  or `kTimedOut` status, or with a message saying the HNSW index was corrupt.
  It now fails with `tx::conflict`. The same writes fail as before; code that
  matched on the old text should check `cozo::is_tx_conflict(&err)` and retry.
- **A damaged HNSW index returns an error instead of panicking.** Searches,
  writes, drains, Datalog reads of the index relation and exports fail with
  `hnsw::index_damaged`; a host that caught the panic now gets an `Err`.
- **`::hnsw verify` may flag indexes that earlier releases built.** Its
  reachability check follows layer-0 edges only, as search does once it
  reaches layer 0, so `hnsw.unreachable` and the summary's `unreachable` count
  rows that even an exhaustive search cannot return. Bulk builds, inserts and
  deletes in 0.21.0 and earlier could leave such rows (see Fixed). `::reindex`
  rebuilds the index with the fixed builder.

No storage version change; existing databases open without migration.

### Added

- **`::hnsw verify <relation>:<index>` checks a vector index for damage
  without changing it** (#56). It reports everything it finds instead of
  stopping at the first problem: one row per finding, with a stable code
  (`hnsw.missing_vertex`, `hnsw.dangling_neighbour`, `hnsw.layer_gap`,
  `hnsw.undecodable`, …), a severity, the layer and vertex concerned, a short
  explanation, and the recommended action (`reindex`, or `inspect` for records
  it does not recognise, which may come from a newer engine). A summary row
  comes first, with the index's size, its entry point, how many vertices
  search cannot reach, how many rows were checked, and the time taken; on a
  healthy index it is the only row and reads `clean`.
  - It finds the damage behind "Cannot find compound key for HNSW"
    (cozodb/cozo#232), vectors that bulk imports left out of the index or
    changed under it (cozodb/cozo#231), broken reverse edges that make the
    next `:rm` fail or corrupt the graph, unreadable records, a manifest that
    does not match the stored layout, and records it does not recognise.
  - Reachability is a walk from the entry point over layer-0 edges only,
    matching what search explores once it reaches layer 0.
  - `{ limit: N }` caps the findings returned (default 100, at most 100,000).
    The summary still counts all of them, and its recommended action accounts
    for the findings left out.
  - The check runs on a read snapshot, takes no write locks, works in
    read-only scripts, needs the same access as reading the index, and stops
    with the usual error when the query's time or memory budget runs out.
  - Layout-1 indexes get a shorter check and a note that `::reindex` upgrades
    them.
  - From Rust, `DbInstance::verify_hnsw_index` returns the same rows.

- **Deferred HNSW maintenance (opt-in, per index).** `::hnsw create rel:idx
  { …, deferred_maintenance: true }` makes inserting a row with a new key
  cheap: the row's vectors go into a small pending list inside the index,
  written in the same transaction as the row, and are folded into the graph
  later. Every search reads the pending list exactly, so a committed row is
  found by the next search (read-your-writes, inside a transaction too). On
  the lead table's workload, a new-key insert drops from 2.43 to 0.25 ms (p50,
  40k rows) and from 22.9 to 0.47 ms (400k); replacing a row's vectors from
  3.56 to 1.07 ms and from 24.8 to 5.26 ms. Query p99 under 20 writes/s rose
  1.10× at 400k (1.20× with the pending list full); scanning a full default
  pending list adds 0.06 ms to a 384-dim search and 0.89 ms at 1,536 dims;
  recall@10 stays within the run-to-run noise of synchronous builds. Under a sustained 20 writes/s with
  the background drain running, the slowest write at 400k rows was 19.9 ms and
  the drain kept the list at about one row; a synchronous drain folded 618
  rows/s at 40k and 88 rows/s at 400k.
  - `pending_cap` (default 512, 1 to 4,096) bounds the list. When it is full,
    a write inserts into the graph synchronously, as without the option;
    results never change, only the cost of that write. Every search also
    scores each pending row, so a larger cap costs search time. Giving
    `pending_cap` without `deferred_maintenance: true` is an error.
  - The list is folded into the graph in the background by one worker thread
    per database, which starts the first time a deferred index has pending
    rows and stops when the database is dropped. It works in short
    transactions (at most 32 rows, 16 on transaction-time relations, and
    about 20 ms each), so a writer waits for at most one of them and a script
    never pays for a drain. A sub-batch that loses a race with a writer ends
    quietly and its rows stay pending; it recognises that case by the same
    storage-status check as `tx::conflict`, not by the message text. A
    drain that fails or panics is logged and backs that index off for 30 s;
    it never stops the worker or reaches a script.
  - `Db::set_hnsw_deferred_upkeep(false)` turns the worker off, and turning it
    back on resumes a drain it interrupted. `Db::drain_hnsw_pending(max_rows)`
    drains synchronously on your schedule and returns the number of rows it
    folded in; the worker finishes whatever such a call leaves pending. Both
    are on `DbInstance` too.
  - Without a worker (wasm32, or a `Db` built with `Db::new` directly) the
    drain runs after scripts on the caller's thread once the list reaches
    half the cap.
  - Only inserts are deferred. Deleting a row that is in the graph, or a row
    leaving the index's `filter`, removes it synchronously (the cost of a
    delete today). Replacing a row's vectors removes the old vectors
    synchronously and defers the new ones. Changing or deleting a row that
    is still pending only rewrites or deletes its pending entry.
  - `::indices` shows `deferred_maintenance` and `pending_cap` for every HNSW
    index (`false` and `0` without the option); `::reindex` keeps both and
    empties the list. `::hnsw verify` checks the list too: a
    row both in the graph and in the list, an entry that no longer matches
    its row or whose row is gone, entries on an index without the option, and
    more entries than the cap are reported (`hnsw.pending_*` codes), and the
    summary counts `pending_records`.
  - The option needs layout v2 and is set at create time only.

### Changed

- **A write that loses a race with a concurrent writer fails with one
  retryable code, `tx::conflict`, instead of a raw RocksDB status or a message
  that says the index is corrupt.** On RocksDB, writers of one relation run
  concurrently. When eight threads issued single-row `:put`/`:rm` scripts
  against a relation with an HNSW index, about half failed with
  `rocksdb::kBusy` (some with `kTimedOut`), and 1–2% failed with "corrupt HNSW
  v2 index: missing predecessor OUT record for REV", "missing OUT record on
  layer 0", "missing forward edge for REV", "Cannot find compound key for
  HNSW v2" or "Indexed vector not found". All of them rolled back cleanly and
  the index still verified: reads inside a write transaction see the latest
  committed data (only its writes are checked against its snapshot), so index
  maintenance could see another transaction's commit halfway.
  - Single and imperative scripts, multi-statement and governed transactions,
    system ops, `import_relations`, `import_relations_with_history`,
    `import_from_backup` and `drain_hnsw_pending` now report such a failure as
    `TxConflict` (code `tx::conflict`, "transaction conflict with a concurrent
    writer; retry (cause)").
  - That covers RocksDB `Busy` (validation or deadlock, not `kLockLimit`),
    `TimedOut` and `TryAgain`; the same statuses from the `newrocksdb`
    backend; TiKV write conflicts, deadlocks, key errors TiKV marks retryable
    and unresolved locks (not an undetermined commit); and an index record
    that points at a missing one when another transaction committed while
    this one ran. With no other commit in that time, a missing record is
    damage and keeps its own message.
  - Only the error changes: the same writes fail as before. The cause is kept
    as text; the original error value is not, so match on the code, not on
    the cause.
  - **Retry the whole script or transaction on `tx::conflict`; the engine
    does not, since a script can have side effects.** Bound the retries: in a
    busy database (any other commit, including background HNSW upkeep,
    counts), real index damage met by a multi-statement or governed
    transaction is also reported as `tx::conflict`, with the damage in the
    cause; if it repeats, run `::hnsw verify`.
  - From Rust, `cozo::is_tx_conflict(&err)` checks for it and
    `cozo::TX_CONFLICT_CODE` names the code. The Python binding reports it as
    `kind == "conflict"`, `retryable == True`, `maybe_committed == False`, and
    `run_governed` tries the function up to `max_attempts` times (default 3)
    within its `timeout`.
  - Measured (`tests/write_conflict_errors.rs`, 8 threads × 200 ops, 256 keys,
    debug build): HNSW synchronous 717–757 `kBusy` and 16–34 "corrupt" per run
    before, all `tx::conflict` after (about 38 of them half-seen commits);
    deferred maintenance 88–294 and 6–14 before, all `tx::conflict` after;
    FTS-only and no-index relations 11–27 `kBusy` before, all `tx::conflict`
    after; transaction-time relations, whose index maintenance is serialized,
    none either way. Every HNSW index verifies after each run.

### Fixed

- **A bulk-built HNSW index could leave rows that no search returns.**
  `::hnsw create` over existing rows, `::reindex`, and the transaction-time
  index build construct the graph with the flat in-RAM builder, whose
  neighbour shrink dropped every link the diversity heuristic rejected, even a
  vertex's last way in. The incremental path never did (path-preserving
  shrink and an orphan guard), so `::reindex`, the documented recovery path,
  was the one that could lose rows. Both layouts were affected. On 48 random
  8-dim vectors, layer-0 vertices were unreachable from the entry point after
  ~5% of builds at `m: 4` and ~65% at `m: 2`; parallel builds were worse at
  every `m` (55 of 200 builds of 2,000 vectors at `m: 16` and 8 threads).
  - The builder now removes a rejected link only while a 2-hop detour or
    another link into its target survives, and a final pass links any vertex
    that is unreachable from the entry point, or cannot reach it, through a
    cap-respecting edge. In the tests (random vectors at `m` 2 to 16, serial
    and parallel, both layouts; identical vectors at `m: 16`) layer 0 of every
    bulk build came out strongly connected, so a search with `ef` at least the
    row count returned every row.
  - It is not a guarantee: a saturated structure with no detours (e.g. a
    complete bipartite block at the degree cap) would defeat the pass.
    Upper-layer repairs often fail at `m: 2` (degree cap 2) and over many
    identical vectors; that costs descent quality, not layer-0 reachability.
  - Cost, on `hnsw_ab` (100,000 clustered 384-dim vectors, `ef_construction:
    50`, RocksDB, mean of 4 runs over 2 seeds): `m: 16` build 6.40 s → 6.75 s
    (+5.5%, 0.08 s of it the connectivity pass), recall@10 unchanged within
    noise; `m: 4` build 3.44 s → 3.79 s, recall@10 at `ef: 128` 0.573 → 0.626.
    The pass stays linear when repairs fail en masse (random vectors at
    `m: 2`: 0.26 s of repair for 160,000 vectors against 6.8 s of insertion):
    a tail that cannot take a link is skipped for the rest of its layer,
    vertices that cannot reach the entry point are handled per strongly
    connected component (sinks first), and each layer costs time in
    proportion to its own vertices.
  - `runtime/hnsw_build.rs`; guarded by
    `hnsw_build::tests::bulk_build_is_strongly_connected_at_small_m`,
    `hnsw_build::tests::repair_work_is_linear` and
    `hnsw::verify::tests::bulk_build_reaches_every_row_at_small_m`.

- **Parallel HNSW bulk builds searched worse than serial ones on ordered
  data.** When keys follow position (time-ordered or pre-sorted rows), the
  flat builder's workers insert spatial neighbours at the same moment, and
  two things went wrong that a serial build never meets.
  - A worker writes a node's links top layer first, so another worker's
    descent (a beam of 1) could land on a node still being inserted, find
    nothing below it, and link its own node at the edge of the inserted
    region. On 5,050 points on a line (`x = key`, `m: 16`,
    `ef_construction: 50`), a k = 1 self-search at `ef: 80` missed rows in 9
    of 240 builds on 12 threads (495 rows), with or without 12 extra busy
    loops, against 0 of 240 serially. Searches above layer 0 now skip nodes
    still being inserted: 0 of 240, and 0 in 600 more builds with stalls
    injected after taking a node, before its search, or between choosing and
    writing its links.
  - A node joined the graph only once its links were written, so concurrent
    inserts could not find each other and each linked to older, farther
    nodes. Each worker now announces the node it is inserting, and a node
    also links to the announced ones that the neighbour selection keeps, on
    top of the links it selected from its search.
  - On `hnsw_ab` with keys running cluster by cluster (`order=sorted`;
    100,000 clustered 384-dim vectors, `m: 16`, `ef_construction: 50`,
    RocksDB, 8 builds over 2 seeds), recall@10 went from 0.667 / 0.760 /
    0.806 / 0.834 at `ef` 16 / 32 / 64 / 128 (a serial build: 0.692 / 0.779
    / 0.823 / 0.840) to 0.763 / 0.889 / 0.943 / 0.966. The build takes longer
    there: median 6.41 s → 7.45 s (+16%, measured at a higher host load; the
    extra links cost about 4% in memory-only runs). With rows in random order
    recall is unchanged within noise (0.787 / 0.908 / 0.970 / 0.989 before,
    0.787 / 0.914 / 0.974 / 0.989 after) and so is build time (median of 8
    at load 3–6 on 12 cores: 7.66 s → 7.44 s).
  - `runtime/hnsw_build.rs`; guarded by
    `hnsw_build::tests::descent_skips_nodes_still_being_inserted`,
    `hnsw_build::tests::parallel_build_of_a_line_finds_every_point` and
    `hnsw_build::tests::insertion_links_to_a_concurrent_peer`;
    `probe_ordered_build_quality` measures it, and `hnsw_ab` takes
    `order=sorted`.

- **Deleting or replacing a row could leave other rows that no search
  returns (layout v2).** When the path-preserving repair of a removed vertex
  could not fit its bypass edges under the degree cap, the removal fell back
  to one replacement edge per in-neighbour and a `hnsw.repair_fallback`
  warning. At a vertex bridging two clusters that cut the far cluster off the
  entry point, so an exhaustive search (`k` and `ef` above the row count)
  missed committed rows until `::reindex`. Over 69,000 single-row deletes and
  replaces on small random and clustered data at `m` 2 to 4 (plain and
  transaction-time relations), 8 removals left rows unreachable on layer 0 (4
  in 1,448 on clustered 2-d data at `m: 2`), and in a randomized fuzz (`m: 3`,
  `ef_construction: 8`) one removal left 6 to 10 rows unreachable in 30 of 40
  replays.
  - The exact plan was the problem more often than the cap: it prunes its
    bypasses by distance alone, so they piled up on one in-neighbour while
    others had room. A removal that hits a repair limit now first tries a
    degree-aware plan: it links the strongly connected components of the
    removed vertex's neighbours in a cycle and reaches every remaining
    out-neighbour component from a vertex with spare degree, nearest first,
    searching a bounded distance beyond the neighbourhood when no neighbour
    has room. It only adds edges within the cap, so every path between
    surviving vertices survives.
  - Afterwards no removal in the same runs left a row unreachable, and
    removal fallbacks fell from 70 to 8, none of them on layer 0. The
    one-edge fallback remains for when the bounded search finds no vertex
    with spare degree.
  - Single-row synchronous delete latency is unchanged within noise
    (`hnsw_deferred_latency`, RocksDB, 40,000 384-dim rows, `m: 16`: median
    p50 of five runs 0.96 ms before and after, on a heavily loaded host).
  - `runtime/hnsw/repair.rs` (`hnsw_plan_remove_connect_v2`); guarded by
    `hnsw::removal_reachability_tests::removal_never_disconnects_layer0_seeded`
    and `delete_heavy_churn_keeps_every_row_reachable`.

- **Inserting a row could leave other rows that no search returns (layout
  v2).** When every neighbour of a new vertex was at the degree cap and
  declined its link back, the insertion's orphan guard made a full neighbour
  swap out its farthest edge whose target "kept another in-edge". That
  in-edge could come from a vertex only the swapped-out edge reached, so a
  whole loop of rows could drop off layer 0 and out of exhaustive search
  until `::reindex`. On small random and clustered data (plain and
  transaction-time relations, `m` 2 to 4), 17 of about 236,000 inserts
  (counting the insert half of replaces) did this, all at `m: 2`: about 1 in
  4,600 there.
  - The guard now swaps out only an edge a detour replaces (the new vertex's
    own link to the target, or a link to it from another out-neighbour of
    either vertex), and otherwise links the new vertex from the first vertex
    with spare degree that a bounded forward search from its neighbours
    reaches. If that finds nothing either, the new vertex stays without an
    in-link on that layer and the insert emits a `hnsw.repair_fallback`
    warning; no existing path is lost. Afterwards the same runs showed no
    insert or removal that cut layer 0.
  - Single-row synchronous insert latency is unchanged within noise
    (`hnsw_deferred_latency`, RocksDB, 40,000 384-dim rows, `m: 16`, four
    rounds running the two builds side by side: p50 4.20 ms before, 4.30 ms
    after, round differences of both signs within ±0.31 ms). The guard runs
    only when every neighbour declined, which `m: 16` almost never meets.
  - `runtime/hnsw/repair.rs` (`hnsw_restore_in_link_v2`); guarded by
    `hnsw::removal_reachability_tests::insert_never_disconnects_layer0_seeded`.

- **Damaged HNSW index bytes panicked searches and writes instead of
  failing them.** The memcmp key decoder panics on malformed bytes, and every
  ordinary reader of an HNSW index decoded stored bytes with it unchecked:
  search (plain, filtered and hybrid), `:put` and `:rm` maintenance, the
  deferred drain, a Datalog read of the index relation, and export. On the
  integrity corpus (22 damage classes, 17 operations, mem, SQLite and
  RocksDB), 16 classes panicked at least one operation (69 operation × class
  cells) on both layouts. The damage included a neighbour entry with a
  damaged field/sub-index suffix or tuple key, a truncated `REV` key, an
  `OUT`, `REV`, `PENDING` or canary entry-point key whose value bytes do not
  decode, and damaged v1 edge keys.
  - Each of these operations now fails with `hnsw::index_damaged`:
    `HNSW index pts:idx is damaged: undecodable …`, with the help text "run
    `::hnsw verify pts:idx` to list the damage, then `::reindex pts` to
    rebuild the index". Healthy indexes behave as before, and `::reindex`
    still heals every class.
  - Stored bytes are checked with `memcmp::checked_key_value_len` where they
    enter decoding: the `layout_v2` key and entry decoders,
    `decode_edge_destination`, the search's batched neighbour fetch (once per
    vertex fetched), and the v1-shaped read view. That view now also serves
    layout-v1 index relations, so v1 reads and exports are checked as well.
    The v1 entry-point and self-row scans are checked too.
  - Search pays for one check per neighbour vector it fetches. On 40,000
    random 384-dim vectors (RocksDB, `m: 16`, `k: 10`, `ef: 64`), a query
    fetches about 1,955 vectors, and the check plus the checked
    field/sub-index decode add about 17 ns each, so about 33 µs per query, or
    0.6% of the 5.5 ms p50. Wall-clock A/B runs with identical results (p50
    5.39 ms before, 5.64 ms after; medians of 9 rounds) stayed inside the
    noise of the loaded host.
  - `runtime/hnsw/damage.rs`; guarded by `hnsw::verify::corpus::panics`
    (`runtime/hnsw/verify/corpus/panics.rs`).

### API and compatibility

- New public items: `cozo::TxConflict`, `cozo::is_tx_conflict` and
  `cozo::TX_CONFLICT_CODE`; `verify_hnsw_index(relation, index, limit)`,
  `drain_hnsw_pending(max_rows) -> Result<usize>` and
  `set_hnsw_deferred_upkeep(on)` on `Db` and `DbInstance`.
- `cozo::parse::sys::HnswIndexConfig` has two new public fields,
  `deferred_maintenance: bool` and `pending_cap: u32` (0 when the option is
  off), and `cozo::parse::sys::SysOp` a new variant, `VerifyVectorIndex`.
  Code that builds the struct with a literal or matches `SysOp` exhaustively
  must add them.
- Python: `tx::conflict` arrives as `MnesticError` with `kind == "conflict"`
  and `retryable == True`. `::hnsw verify` and `deferred_maintenance` work
  through scripts; `drain_hnsw_pending` and `set_hnsw_deferred_upkeep` are
  Rust-only.
- No storage version change. Deferred indexes are stored as HNSW layout 3,
  which 0.21.0 and earlier refuse; see Before upgrading.

### Known limitations

- **Deferred maintenance** stays opt-in. Its gate passes on the engine's own
  benchmarks (`docs/specs/hnsw-deferred-maintenance.md` §9.2); the reference
  benchmark waits for this release. Only inserts are deferred. Writes paced
  with idle time between them cost about 0.6 ms each at 40k rows (a relation
  with no index costs 0.53 ms the same way: a woken thread runs on cold
  caches). A writer that writes back-to-back to one relation while the
  background worker drains it waits on the drain (p50 1.95 ms at 40k), so
  deferral helps bursts and paced writers, not a writer that saturates one
  relation. An explicit `drain_hnsw_pending` can wait for the
  worker's current round before it gets an index, and after
  `set_hnsw_deferred_upkeep(false)` returns, one sub-batch already running (at
  most 32 rows, about 20 ms) can still commit. The wasm32 caller-thread path
  is compiled but not tested.
- **`::hnsw verify`** does not detect stale stored edge distances. Its damage
  corpus uses a plain relation with one vector column and no filter;
  transaction-time relations, list-of-vector columns and filtered indexes are
  covered only by healthy-index tests.
- **Damaged bytes:** values that decode but have the wrong type (e.g. a
  non-integer v1 layer) are not covered, and damaged keys in ordinary
  (non-index) relations still panic the generic decoder.
- **Reachability:** layout 1 removals and insertion fallbacks, which can
  still cut reachability at very small `m`, are unchanged; `::reindex`
  upgrades an index to v2. Parallel bulk builds cost one extra distance per
  concurrent insert per layer, which grows with the thread count; not
  measured above 12 cores.
- **`tx::conflict`:** write-transaction reads still see other transactions'
  commits halfway; the conflict is reported, not prevented.
  `docs/specs/write-transaction-snapshot-reads.md` (draft) proposes making
  write-transaction reads consistent, which removes the half-seen commits.

## 0.21.0 — 2026-12-06

Write and read latency. New HNSW indexes use a packed adjacency layout (v2)
that roughly halves the cost of an insert and of the lock a transaction-time
commit holds; plain-term full-text searches rank only the top k; full-text
search can filter ranked hits through a second relation; a join on a temporal
relation's whole key seeks that key; and persisted BM25 corpus totals are on by
default for RocksDB, so searches no longer rescan an index while writes
commit. `mnestic-rocks` moves to 0.1.15.

| Measurement | Before | After |
|---|---:|---:|
| HNSW insert per row, 384-dim, 100-row statements, layout v1 → v2 | 2.86 ms | 1.39 ms |
| HNSW insert per row, 1,536-dim, transaction-time relation, v1 → v2 | 4.81 ms | 2.62 ms |
| Commit lock held per 100-row transaction-time commit, 1,536-dim, v1 → v2 | 171 ms | 52 ms |
| Full-text top-100, 6-term OR query, 400k documents, median | 33–40 ms | 16 ms |
| Full-text p99 under 20 writes/s, 400k chunks, persisted totals off → on | 3,364 ms | 51 ms |
| Space-scoped search joining a 160k-row transaction-time relation on its key | 255 ms | 18 ms |

The HNSW rows compare the two layouts on the same build, on the `hnsw_ab`
harness (20,000 clustered vectors, `m: 16`, `ef_construction: 50`, RocksDB,
mean of two seeds); against 0.20.0 the release also includes cheaper distance
kernels and `m` links per new vertex (entries below). Full-text numbers are
from `examples/fts_topk.rs` and the hybrid-recall benchmark's mixed phase; the
join is MindGraph's own query. Recall@10 is unchanged within run-to-run
noise.

**Before upgrading:**

- **0.20.0 and earlier cannot read the new HNSW layout.** Existing indexes
  stay v1 until you run `::reindex`. If a database must stay openable by an
  older engine, create its indexes with `layout: 1` and do not reindex.
- **Some results change.** Full-text ties at equal score rank by ascending
  document key on every path (they followed hash order); HNSW distances on
  `f32` vectors can differ in their last bits; `true` followed by whitespace
  now evaluates to `true` (it was `false` since 0.8.0); and an `:as_of` join on
  a temporal relation's key counts the rows it finds, not the relation's size,
  against the 200,000-row history scan limit.

No storage version change; existing databases open without migration.

### Added

- Full-text search accepts `lookup` and `lookup_bind` to filter ranked hits on
  columns of a second stored relation with the same logical key. Plain-term
  searches read matching rows best first and can widen once over the retained
  postings when too few rows pass. Both paths use the query snapshot and
  preserve decoded-key order for score ties.

- **Internal: write-path operation counters and `hnsw_ab` statement shapes.**
  With `test-hooks`, `measurement::capture` now also returns counters for one
  script's write path: storage calls (reads, batched reads and their keys,
  puts, deletes, iterator seeks and steps, each with time) on the RocksDB and
  in-memory backends; the HNSW insert's phases (candidate search, neighbour
  selection, linking, shrinks, path-preservation proofs, adjacency scans and
  edge-key decoding, distance evaluations, vector fetches); the
  transaction-time pre-search and in-lock maintenance; and the full-text
  upkeep after a script. `measurement::hnsw_distance_kernel_ns` times the
  distance kernel alone. The `hnsw_ab` example takes `stmt=`,
  `replace_stmt=`, `paths=` and `queries=`, reports per-statement p50/p99,
  and with `test-hooks` prints the counters per row and the time each
  transaction-time commit waited for and held the commit lock. Without
  `test-hooks` the counters compile to nothing.
  `cozo-core/src/counters.rs`, `measurement.rs`, `examples/hnsw_ab.rs`.

- **Python: `CozoDbPy.enable_persisted_fts_stats()` and `seed_fts_stats()`.**
  Persisted BM25 corpus totals (0.19.3) were reachable only from Rust. Without
  them, a full-text search that starts while a write to the same index is in
  progress recomputes the corpus totals by scanning every posting, so a
  search's cost under concurrent writes grows with the corpus: in the
  hybrid-recall benchmark's mixed read/write phase, mnestic's full-text p99
  rose from 8 ms to 234 ms at 40k chunks and its fused p99 to 2.3 s at 400k.
  `enable_persisted_fts_stats()` returns `"trusted"`, `"reset"` or
  `"unsupported"` (backends other than RocksDB); `seed_fts_stats()` returns
  the number of indexes seeded. Since the change below turns persisted totals
  on at open, these are needed only to read the open's outcome or to seed
  ahead of the first search. `cozo-lib-python/src/lib.rs`; guarded by
  `cozo-lib-python/tests/test_fts_persisted_stats.py`, run against every built
  wheel and the sdist.

### Changed

- **New HNSW indexes use a packed adjacency layout (v2), which roughly halves
  insert cost.** Layout v1 stores one row per directed edge, so reading a
  vertex's neighbours means an iterator seek and a decode per edge, and pruned
  edges stay behind as rows that later scans step over. Layout v2 stores each
  vertex's out-neighbours on one layer as one packed row with their distances,
  plus an exact reverse-edge row per link, so a neighbour read is one point
  lookup and a removal finds its in-neighbours without a scan. `::hnsw create`
  builds v2, on plain and transaction-time relations. Measured on the
  `hnsw_ab` harness (20,000 clustered vectors, `m: 16`, `ef_construction: 50`,
  100-row insert statements, RocksDB, mean of two seeds), v2 against v1 on the
  same build:

  | Path | v1 | v2 | Change |
  |---|---:|---:|---:|
  | Insert, 384-dim, plain relation, per row | 2.86 ms | 1.39 ms | −51% |
  | Insert, 384-dim, transaction-time relation, per row | 3.47 ms | 1.69 ms | −51% |
  | Insert, 1,536-dim, plain, per row | 4.02 ms | 2.45 ms | −39% |
  | Insert, 1,536-dim, transaction-time, per row | 4.81 ms | 2.62 ms | −46% |
  | Replace (vector changed), per row | 5.18–8.49 ms | 2.86–5.31 ms | −34% to −45% |
  | Commit lock held per 100-row transaction-time commit, 384 / 1,536-dim | 122 / 171 ms | 44 / 52 ms | −64% / −70% |
  | Query, 384-dim plain, `ef: 32` | 1.78 ms | 1.12 ms | −37% |

  Recall@10 was equal within run-to-run noise at `ef` 16–128 on every path.
  - Existing indexes keep layout v1 and stay readable and writable; nothing is
    rebuilt at open. `::reindex <relation>` rebuilds a relation's HNSW indexes
    as v2 in one transaction. `::indices <relation>` reports each index's
    `layout_version`.
  - `::hnsw create` takes `layout: 1` or `layout: 2` to choose explicitly; the
    environment variable `MNESTIC_HNSW_LAYOUT_V2=0` changes the default back
    to v1 for a whole process.
  - **The index stays readable as a graph relation.** Datalog reads of the
    index relation (`*rel:idx{layer: 0, fr_id, to_id, dist}`), its exports and
    point lookups return the documented row shape on either layout. On v2 the
    rows are the live directed links only: `ignore_link` is always `false`,
    and a link appears in one direction unless both vertices keep it.
  - **Downgrade:** 0.20.0 and earlier cannot use a v2 index. On a relation
    that has one, vector searches and writes fail with
    `eval::corrupt_value_blob`; the data is intact and 0.21.0 reads it
    normally. Do not follow that error's advice to run `::repair_corrupt`,
    which would delete the index rows. To keep a database usable by an older
    engine, create its indexes with `layout: 1`; `::reindex` always builds v2.
  A plain-relation `:put` or `:update` now shares one vector cache across the
  statement's rows, evicting a row's entry when the statement replaces it.
  Spec: `docs/specs/hnsw-layout-v2.md`. `runtime/hnsw.rs`, `hnsw/layout_v2.rs`,
  `hnsw/v2_ops.rs`, `hnsw/repair.rs`, `hnsw/v1_view.rs`, `runtime/reindex.rs`;
  guarded by `tests/hnsw_layout_v2.rs`, `tests/hnsw_v1_view.rs`, the
  `hnsw::verify` dual-layout checks, and the HNSW mutation-repair suite, which
  CI runs on both layouts.

- **A join on a temporal relation's whole key plus a value column seeks the
  key.** A transaction-time relation keeps its `tt` column as the last key
  column, so `*node_space{node_uid, space_uid}` with both bound joins on
  positions `{0, 2}`. That is not a leading key run, and the join used to
  materialize the whole relation; so did a literal on a value column next to a
  bound key. Such a join now seeks on the plain key, resolves the version as
  before, and checks the remaining join pairs on the resolved row, for
  validity, transaction-time and bitemporal relations (current state, `@`,
  and `:as_of`). Rows are unchanged. Measured from MindGraph on a 160k-row
  transaction-time relation: a Space-scoped search 255 ms to 18 ms, a keyed
  guard query 182 ms to 0.1 ms. `::explain` labels the join
  `stored_vld_point_join`, `stored_history_point_join` or
  `stored_bt_point_join` and lists the checked pairs, and the missing-index
  warning no longer fires for it. A partial key with a value column, a join
  pair on a temporal column, an untyped key and a fallible right-side filter
  keep the materialized join. Under `:as_of`, the 200,000-row history scan
  limit now counts the rows these joins find rather than the relation's size:
  a query over a larger relation that needs few keys now succeeds, and one
  whose left side matches more than 200,000 rows now fails with
  `query::as_of_scan_limit`, as a join on the key alone already did. This is batch 3 of
  `docs/specs/planner-keyed-access.md`. `cozo-core/src/query/keyed_access.rs`,
  `query/ra.rs`, `runtime/db.rs`; guarded by `cozo-core/tests/keyed_access.rs`,
  which compares the rule switched on and off on every backend.

- **Full-text search of plain terms ranks only the top k.** A query of one
  term, or of terms joined by `OR` (MindGraph's retrieval form), with no
  spans and no `filter:`, used to decode every posting into a tuple, sum
  scores in a hash map keyed by those tuples, and sort every matching
  document. Each term's postings now stream from RocksDB without copying
  (`StoreTx::range_visit`), keeping only the document-key bytes and
  `(tf, doc_len)`; a k-way merge over the terms, which are already in key
  order, sums each document's scores in query order, and a k-sized heap
  keeps the best. Scores are bit-identical to the old path. On a 400k-document
  corpus shaped like the hybrid-recall benchmark (6-term OR queries, k = 100,
  two terms with ~40k postings each), median search time fell from 33-40 ms
  to 16 ms (`cozo-core/examples/fts_topk.rs`). Ties at equal score now rank
  by ascending document key on every path, where before they followed hash
  order, so results are deterministic. If dangling postings leave fewer than
  k rows, the full ranking supplies the rest, as before. Other query shapes
  (AND, NOT, NEAR, phrases, prefixes, spans, filters) keep the exhaustive
  path. `cozo-core/src/fts/indexing.rs`, `storage/mod.rs`, `storage/rocks.rs`;
  guarded by `cozo-core/tests/fts_topk.rs`, which compares both paths on mem,
  SQLite and RocksDB.

- **Cheaper HNSW inserts: one distance kernel, batched reads in write
  transactions, and copy-free edge scans.** On the
  `hnsw_ab` harness (20,000 clustered vectors, `m: 16`, `ef_construction: 50`,
  100-row statements, RocksDB, two seeds) an insert costs about 7% less at 384
  dimensions and 18% less at 1,536, on plain and transaction-time relations,
  with recall@10 unchanged within run-to-run noise.
  - Every HNSW distance (insert, search, repair, exact scan, bulk build) uses
    one eight-accumulator kernel (`runtime/hnsw/kernels.rs`). The incremental
    path's old scalar loop widened each `f32` to `f64`; the kernel alone is
    about 40% faster. `f32` vectors are now summed in `f32`, as the bulk
    builder always did, so returned distances can differ in their last bits;
    a vector's distance to itself stays exactly 0. When a kernel sum is not
    finite, the distance is recomputed from `f64`-widened sums, as before: a
    finite vector whose `f32` sums overflow keeps a finite distance, and a
    vector holding an infinity keeps its non-finite one, which callers use to
    refuse it. (A follow-up had clamped every non-finite distance to 2.0, so
    such a vector was silently ranked last instead; MindGraph's
    `semantic_neighbors_within_returns_non_finite_distances` caught it.)
  - Inside a write transaction a non-locking `multi_get` is one RocksDB
    `Transaction::MultiGet` (own write batch first, then the database) instead
    of a loop of single gets: 9–20% less per batch. Locking reads keep the
    per-key loop. New bridge call `Tx::multi_get` in mnestic-rocks, which must
    publish first.
  - Adjacency scans lend each edge row's key and value from the iterator
    instead of copying them (`StoreTx::range_visit`, shared with the full-text
    top-k change above) and decode only the
    destination half of the key.
  `runtime/hnsw.rs`, `hnsw_build.rs`, `hnsw/repair.rs`, `storage/rocks.rs`,
  `runtime/relation.rs`; `cozorocks/bridge/tx.h`, `src/bridge/tx.rs`.

- **Persisted BM25 corpus totals are on by default for RocksDB, and the engine
  maintains them itself.** Until now a host had to call
  `enable_persisted_fts_stats()` after open and then run `seed_fts_stats()` and
  `fold_fts_stats()` on a schedule; a host that did not saw full-text searches
  rescan their index whenever they overlapped a write. In the hybrid-recall
  benchmark's mixed phase (20 writes a second), turning them on took mnestic's
  full-text p99 from 246 ms to 7.9 ms at 40k chunks and from 3,364 ms to 51 ms
  at 400k, with write latency and recall unchanged. Now `new_cozo_rocksdb`,
  `new_cozo_rocksdb_with_memory` and `DbInstance::new("rocksdb", …)` enable
  them, and a second `enable_persisted_fts_stats()` returns the first one's
  outcome instead of starting a new epoch. Upkeep needs no thread: a search
  that finds an index unseeded, or holding 256 or more unfolded delta records,
  and a writer whose deltas to an index reach 256, mark the index; after the
  script ends, the engine seeds or folds it in short transactions of its own.
  An index is therefore seeded by the first script that searches it after a
  reset, and that script pays one posting scan. A failed automatic seed is not
  retried for 30 seconds. Opt out per open with
  `{"persisted_fts_stats": false}` in the RocksDB options (or
  `new_cozo_rocksdb_without_fts_stats`); `Db::set_fts_stats_upkeep(false)`
  keeps the records but leaves seeding and folding to the host. No format
  change: an older engine's writes still invalidate the records at the next
  open. `cozo-core/src/fts/persist.rs`, `runtime/db.rs`, `storage/rocks.rs`,
  `lib.rs`; guarded by `cozo-core/tests/fts_persisted_stats.rs`.

- **A new HNSW vertex selects `m` links on layer 0, not `2m`.** Layer 0 caps
  every vertex at `m_max0 = 2m`, and the insert path selected up to that cap
  for the new vertex. Each vertex therefore started full, and nearly every
  later back-link forced a shrink of the neighbour it landed on. The new vertex
  now selects `m` (Malkov & Yashunin 2018, Alg. 1; hnswlib does the same), and
  the cap stays at `2m`, so back-links fill the headroom. Upper layers are
  unchanged (their cap is already `m`). Applies to incremental inserts, updates
  and `::hnsw create` bulk builds; existing graphs are not rewritten and keep
  their degrees until their vectors are re-inserted. `runtime/hnsw.rs`
  (`HnswIndexManifest::insert_degree`), `runtime/hnsw_build.rs`; guarded by
  `a_new_vertex_selects_m_links_on_layer_zero`.
  Measured with this release's other changes against 0.20.0 (20,000 clustered
  384-dim vectors, Cosine, `m: 16`, `ef_construction: 50`, RocksDB, 200
  queries, mean of two seeds on the shared CI host): per-row insert 10% faster
  on a plain relation and 14% on a tt-only one, replacement 13% and 12%, bulk
  build 9%; recall@10 equal within noise at `ef` 16–128 on all three paths
  (for example 0.9983 against 0.9960 at `ef: 32` incremental, 0.9718 against
  0.9643 at `ef: 16` bulk); query time 6–20% lower on an incrementally built
  plain index, 24–30% lower on a tt-only one, and 3–5% lower on a bulk-built one.
- **RocksDB block cache shards are at least 16 MiB (`mnestic-rocks`).** With
  RocksDB's default sharding a 128 MiB cache has 64 shards of 2 MiB. An entry
  larger than its shard is never retained, so the Bloom filter of a compacted
  64 MiB SST (about 2.05 MiB) was re-read on every point lookup. The shard count
  now keeps each shard at 16 MiB or more (at most 64 shards), for both a
  standalone cache and the shared `RocksMemoryResources` cache. Index and
  filter blocks are inserted with high priority, which keeps them resident in
  the shared cache's high-priority pool; the standalone cache keeps no
  high-priority pool, so all of it stays available to data blocks.
  `cozorocks/bridge/db.{h,cpp}`.

- **One-pass index builds no longer fill the block cache.** Building a search
  index scans the whole base relation once; the scanned blocks used to evict
  the working set of concurrent readers and writers. The TxTime backfills
  (blocking and detached) and the attached LSH, FTS and HNSW builds now read
  with `fill_cache(false)` through `RelationHandle::scan_current_uncached`.
  Non-RocksDB backends read as before. B-tree builds are unchanged.
  `storage/{mod,rocks}.rs`, `runtime/relation.rs`, `runtime/txtime_build.rs`.
- **Batched current-row lookups on tt-only relations share one iterator.**
  `RelationHandle::get_current_batch`, which fetches neighbour vectors on each
  hop of HNSW search and maintenance (`VectorCache::ensure_keys`) and the
  HNSW and FTS top-`k` rows, opened a fresh storage iterator per key. It now
  probes every key in sorted order through one iterator
  (`StoreTx::multi_skip_first`; RocksDB override, per-key default elsewhere).
  Results are identical to `get_current`, including retracted and missing
  keys. `storage/{mod,rocks}.rs`, `runtime/relation.rs`.
- **Read-only queries no longer touch the relation-lock map.** A query with no
  write target returned an empty lock list only after taking the map's read
  lock; a single-relation write no longer builds a `BTreeSet`.
  `runtime/db.rs` (`obtain_relation_locks`).

### Fixed

- **`true` followed by whitespace evaluated as `false`.** Since the fix for
  upstream #281 (2026-05-30, first shipped in 0.8.0), the `boolean` grammar
  rule was non-atomic, so pest skipped whitespace before its word-boundary
  lookahead and the literal's text became `"true "`, which compared unequal to
  `"true"`. Any `true` followed by a space, tab or newline was `false`: in a
  binding (`b = true :put t {k => b}` stored `false`), a filter
  (`b == true` on its own line matched nothing), a list, a function argument
  or a fixed-rule option such as `keep_pruned_connections: true }`. A `true`
  followed directly by `,`, `)`, `]` or the end of the script was unaffected,
  which is why most queries kept working. `boolean` and `null` are now atomic
  rules. Regression test:
  `tests/fork_regressions.rs::keyword_literals_followed_by_whitespace_keep_their_value`.

- **SST ingest no longer leaves empty staging files behind.** `ingest_sorted`
  stages each bulk index load as `idx_build_<pid>_<seq>.sst` beside the RocksDB
  data directory. Opening the SST writer creates that file, but it was only
  deleted after an ingest was attempted: when there was nothing to publish, or
  an entry or writer error ended the build early, the file stayed. A restore
  drill of MindGraph's production volume (2026-11-24) found 60 such zero-byte
  files next to tenant databases. RocksDB never reads them, so no data was
  affected. The file is now removed on every exit path. Files left by earlier
  versions, or by a process that died mid-build, are not swept. `storage/rocks.rs`

- **FTS `candidates` on a tt-only relation take the logical key.** Postings
  identify a row of a TxTime relation by its key without the engine-assigned
  `tt` column, but the `candidates` parser checked values against the stored
  key, `tt` included. On a relation keyed `{uid, tt}` every bare UID was refused
  with "FTS candidates for a composite-key relation must be lists", and no list
  could ever match a posting. MindGraph's Space-scoped searches on TxTime
  `node`/`node_search` failed this way in production (2026-11-24 to 11-29).
  Candidates now match the logical key: a bare value for a one-column key, a
  list for a composite one. `data/program.rs`

### API and compatibility

- `cozo::parse::sys::HnswIndexConfig` has a new public field,
  `layout_version: Option<u8>` (`None` = the engine default). Code that builds
  the struct with a literal must add it.
- No storage version change. New HNSW indexes are layout v2, which 0.20.0 and
  earlier cannot read; see the layout entry under Changed.

## 0.20.0 — 2026-11-22

Complete transaction-time (`TxTime`) current-belief indexing (FTS, HNSW, LSH, and B-tree), bounded exact `:as_of` vector search, commit-section triggers, cached `:graph` projections, and history-preserving export/import/backup — plus planner keyed access & stored negation, native parallel `hybrid_search`, HNSW/FTS query speedups, `query.missing_index` & `storage.relation_id_collision` warnings, and GCC 15+ RocksDB builds. No storage version change; existing databases open without migration. `mnestic-rocks` moves to `0.1.14`.

### Fixed

- **The RocksDB backend builds with GCC 15 and later (`mnestic-rocks` 0.1.14).** The vendored RocksDB
  8.8 uses `uint64_t` in two headers that never include `<cstdint>`. Through
  GCC 14 the standard library pulled it in indirectly; on GCC 15 and later
  (Ubuntu 26.04, Fedora 42) the build stopped with `'uint64_t' has not been
  declared`. The build script now includes `<cstdint>` ahead of every C++
  translation unit on non-MSVC targets. `cozorocks/build.rs`.

### Changed

- **A storage ID shared by more than one relation is reported through
  `::warnings`.** The check at open already logged an error for each shared
  ID. A host that embeds the engine and does not read its log never saw it: a
  production deployment carried ten such stores for seven months. Each shared
  ID now also records a `storage.relation_id_collision` warning, visible to
  `::warnings` and `Db::recent_warnings` from the moment the store is opened.
  The log line is unchanged. `runtime/db.rs`; guarded by
  `a_shared_relation_id_is_reported_as_a_warning_at_open`.

  **What a shared ID does.** The relations read and write one key range, so
  each returns the others' rows, and removing any of them (`::remove`, an index
  drop, `::repair_corrupt`) deletes the rows of all of them. Stores restored by
  a build before 0.13.0 (`f125fbd2`) can hold such IDs.

### Added — history-preserving export, import, and backup contract for transaction-time relations (EA4 Batch 4.3)

- Added `Db::export_txtime_state` / `DbInstance::export_txtime_state` returning
  `TxTimeExportBundle` (`tt_hwm`, exact per-relation `schemas`, per-relation
  `gc_floors`, raw `relations` with full `tt` version history and retraction
  flags, and optional `evict_audit`, with portable `into_json` / `from_json`
  round-trip).
- Added `Db::import_relations_with_history` /
  `DbInstance::import_relations_with_history` returning `HistoryImportReport`.
  Restores raw `TxTime` history into empty schema-matched relations (rejecting
  non-empty targets with `tx::history_import_non_empty`, schema mismatches with
  `tx::import_schema_mismatch`, invalid timestamps, and same-`tt`
  assert/retract collisions with `eval::txtime_assert_retract_conflict`),
  restores `gc_floor` and `mnestic_evict_audit`, rebuilds attached B-tree
  secondary indexes in-transaction, advances and persists `tt_hwm` under
  `tt_commit_lock`, invalidates graph projections, and reports stranded search
  indexes via `indexes_needing_reindex` and `import.stranded_indexes` without
  firing triggers. Ordinary `import_relations` continues to reject `tt` columns.
- `Db::import_from_backup` now admits empty schema-matched `TxTime` relations,
  copying raw history, restoring `gc_floor`, advancing `tt_hwm` under
  `tt_commit_lock`, invalidating projections, and warning on stranded search
  indexes while continuing to reject non-empty targets with
  `tx::history_import_non_empty`. Added explicit physical `backup_db` /
  `restore_backup` parity and clock-skew monotonicity integration tests.

### Added — commit-section triggers and cached graph projections on transaction-time relations (EA4 Batch 4.2)

- `::set_triggers` `on put` and `on rm` are now supported on tt-only relations.
  Trigger scripts execute inside the `tt_commit_lock` section after the base
  commit so `_new` and `_old` reflect the logical-key belief transition (with
  `_old` resolved from the prior asserted row when updating or retracting).
  `on replace` and bitemporal triggers remain rejected; writes into any
  transaction-time relation from inside a tt trigger are rejected statically at
  `::set_triggers` and dynamically at runtime with
  `eval::txtime_trigger_nested_tt_write`; bulk `import_relations` suppresses
  triggers; `::set_triggers` on a tt-only relation is standalone exclusive DDL
  serialized through `tt_commit_lock`. Event callbacks on derived trigger
  targets are not dispatched from inside `tt_commit_lock`.
- Cached graph projections (`::graph create` / `drop` / `list`) now accept
  tt-only relations as sources (bitemporal sources remain rejected, and source
  arity checks exclude the engine `tt` column). Cached CSR variants track
  current asserted beliefs and remain fresh across base mutations, retractions,
  imports, and `::evict`. Querying `graph: <name>` under query-level `:as_of`
  bypasses and preserves the cached current projection, building an ephemeral
  CSR over historical beliefs subject to `:mem_limit`, the `::history_gc`
  floor, and the 200,000-row scan bound (`query::as_of_scan_limit`).

### Added — as-of vector search and B-tree secondary indexes on transaction-time relations (EA4 Batch 4.1)

- `:as_of` vector search on tt-only relations executes a bounded exact scan over
  historical beliefs (up to 200,000 rows; exceeding fails closed with
  `query::as_of_scan_limit`, never falling back to the current HNSW graph),
  respecting index filters, query filters, `radius`, `::history_gc` floor, and
  query deadlines/cancellation. `::explain` labels it `hnsw_history_scan`.
  Historical FTS/LSH and direct index atoms remain rejected with
  `search::as_of_unsupported`.
- `::index create` / `::index drop` are now supported on tt-only relations.
  Index keys omit `tt` (naming `tt` fails with `eval::txtime_index_column`),
  maintain current asserted beliefs atomically inside the `tt_commit_lock`
  section, build off-lock on RocksDB, and move with `::rename`. Current reads
  use secondary indexes; historical (`:as_of` / `@ (tt: ...)`) reads bypass
  indexes, show history scan labels in `::explain`, and fail closed past the
  200,000-row scan bound (`query::as_of_scan_limit`) across base scans,
  prefix joins, negations, and fixed-rule inputs.

### Added — current-belief search on transaction-time relations

- FTS, HNSW and LSH indexes can be created on tt-only relations. Index identity
  uses logical keys; corrections, retractions, imports and evictions maintain
  the current belief atomically with the base rows. Historical base reads
  remain available; historical FTS/LSH search fails with `search::as_of_unsupported`
  (historical `:as_of` vector search is served via `hnsw_history_scan` per Batch 4.1 above).
- RocksDB builds and rebuilds use private generations, a pinned snapshot and a
  bounded touched-key log; publication catches up concurrent commits before
  attaching the generation. Mem and SQLite use their existing single-writer
  transaction model. Failed rebuilds preserve the attached generation.
- **WRITE_ONLY shadow dual-write maintenance for detached RocksDB TxTime HNSW
  builds and strict FIFO `tt_commit_queue`.** After initial detached graph
  construction completes, HNSW builds transition the detached generation to a
  `WRITE_ONLY` shadow state and release the pinned snapshot immediately. Live
  writers dual-write their committed key changes directly into the detached
  generation (with error isolation so shadow failures abort only the build,
  never user writes), while the builder drains keys touched during the snapshot
  phase one key per strict FIFO `tt_commit_queue` (`RelationLock`) turn before
  atomic publication. `runtime/db.rs`, `runtime/transact.rs`, `runtime/hnsw.rs`,
  `runtime/txtime_index.rs`, `runtime/txtime_build.rs`.
- **RocksDB SST `ingest_sorted` backfills, persistent shadow `VectorCache`, and lock-free precompute (`#99`, `#100`, `#102`).** Detached RocksDB HNSW, FTS, and B-tree backfills stream into per-index `SortedKvArena` SST files via `ingest_sorted` (eliminating monolithic `WriteBatch` commit stalls); shadow drain retains a persistent `VectorCache` with `O(1)` logical-key eviction; single-writer SQLite skips off-lock HNSW pre-warming via `supports_concurrent_writers()`; HNSW repairs use unconditional redundant-edge pruning and fast raw-KV edge decoding.
- TxTime index/catalog DDL must be standalone. The tt column cannot appear in
  indexed fields, extractors or filters. Eviction of an indexed relation is
  limited to 1,000 logical keys per command. Bitemporal search remains deferred
  (tt-only B-tree secondary indexes and `:as_of` vector search are shipped in
  this release above).
- Qualification: EA3 Phase 8 passed 18/18 Stage 1 recording controls and 17/17
  TxTime engine gates (`T1`, `T2`, `C1`, `C2`, `H1`) on dedicated steal-free
  NVMe hardware, accepted with 5 disclosed `P1` plain-baseline caveats (`11/16`).

### Changed — HNSW & FTS query latency (E6, E7) and missing-index diagnostic (E8)

- **Lazy error-key formatting on value-blob decoding (`runtime/relation.rs`).**
  `decode_val_blob` previously formatted the key bytes to hex (`encoded_key_label`)
  or `Debug` (`format!("tuple {key:?}")`) eagerly on every successful row decode.
  Making key formatting lazy removes 43.5% of sampled FTS query CPU and 5.5% of
  HNSW query CPU across every storage read.
- **HNSW query path optimizations (`runtime/hnsw.rs`, `storage/rocks.rs`, E6).**
  Sets a lazy 128 MiB default RocksDB block cache cap when no `options` file is
  supplied (keeping SST Bloom filter blocks resident instead of re-reading and
  re-checksumming them on every HNSW prefix seek — 37.3% of sampled HNSW CPU),
  adds a raw-KV `hnsw_get_unvisited_neighbours` fast path that skips decoding
  unused edge distance/hash payloads, precomputes query norm squared with
  single-pass slice distance kernels, and batches final top-`k` base-row fetches
  via `get_batch`.
- **FTS query path optimizations (`fts/indexing.rs`, E7).** Adds a zero-allocation
  MessagePack `(tf, doc_len)` posting fast path for non-position / non-span
  queries, folds `FtsExpr::Or` literal terms directly into one score map without
  per-term intermediate maps or `PositionInfo` allocations, and batches top-`k`
  base-row fetches via `get_batch` while preserving dangling-posting skips and
  warnings.
- **Missing-index diagnostic (`runtime/db.rs`, E8).** Joins against non-temporary
  stored relations that bind columns not covered by any primary-key prefix or
  secondary index (`stored_mat_join` / `stored_neg_mat_join` / `stored_bt_mat_join`)
  now surface a `missing_index_advisory` row in `::explain` and emit a structured
  `query.missing_index` warning (`log::warn!` + `::warnings` / `Db::recent_warnings`)
  suggesting the `::index create` command.

### Changed — native `hybrid_search` parity (E5)

- **Native `Db::hybrid_search` executes independent legs in parallel on one
  read-only snapshot.** When a `HybridSearch` query has no `extra_lists`,
  `mmr`, budgeted (`max_nodes`) graph legs, or temporal relations, the engine
  runs the HNSW, FTS, and recursive graph legs directly against one shared
  read snapshot (concurrently via `rayon::scope` when `rayon` is enabled,
  using primary/secondary prefix indexes for graph expansion) and fuses them
  with exact RRF math — matching `hybrid_search_script` output while avoiding
  per-query CozoScript parsing and serial leg evaluation. `runtime/hybrid.rs`,
  `runtime/db.rs`.
- **`GraphLeg` adds optional `target_relation` (`target_node_col`,
  `target_id_col`) and `limit`.** Graphs that traverse entity/node edges and
  map reached nodes (including seeds at hop 0) to target items (e.g., an
  entity→chunk `mention` relation) no longer need a mixed edge table that
  leaks non-target node IDs into RRF; `limit` caps the graph leg's candidate
  list before fusion, matching `vector_k` and `fts_k`. Exposed in both Rust
  and Python (`cozo-lib-python`). Existing `hybrid_search_script` output is
  byte-identical when the new fields are unset.

### Changed — planner keyed access

- Eligible trailing equalities now bind immediately before their stored-relation
  read, enabling primary or secondary index seeks without changing join order.
  Earlier binding producers, generator multiplicity, numeric type boundaries,
  temporal reads and volatile expressions retain their existing behavior.
- Positive plain-relation joins with every primary-key column bound now use a
  point lookup even when additional joined value columns are nonadjacent
  (`stored_point_join`), and stored negations on a full key plus values use
  keyed point lookups (`stored_neg_point_join`, `#90`), with sought pairs in
  `joins_on` and residual equality checks in `filters/expr`.
- Differential coverage is in `tests/keyed_access.rs` under `test-hooks`;
  existing planner and recursive-workload shape baselines remain unchanged.
  Memory, SQLite and RocksDB differential and timing checks pass (`#89`, `#90`).

### Fixed — maintenance admission under sustained writes

- Queue maintenance fairly and cancel expired admission requests without
  stranding later work. Resolve multiple relation guards in canonical order.
- Drain native-lock-owning writers before maintenance takes relation guards;
  release global admission before maintenance storage work. Buffered TT-only
  multi-transactions retain their ability to span index attachment and rebuild.
- Regression coverage includes governed writers, index publication, eviction,
  caller deadlines and cancellation.

### Added — internal keyed/TxTime timing harness

- `test-hooks` instrumentation records compile-excluded execution, commits,
  direct TxTime section waits/holds and detached index-build phases. A bounded
  thread-local trace preserves errors and reports overflow.
- A development-only runner validates a batched T2 comparator, concurrent
  writers, build phase coverage and recording overhead, supporting the
  dedicated-hardware EA3 Phase 8 qualification (18/18 Stage 1 recording
  controls + 17/17 TxTime engine gates passed, accepted with 5 disclosed `P1`
  plain-baseline caveats). See
  [harness evidence](docs/reviews/keyed-txtime-timing-harness.md) and
  [admission history](docs/reviews/keyed-txtime-admission.md).

## 0.19.4 — 2026-11-15

One fix: a full-text search no longer fails on a posting whose row is gone. No
storage version change; `mnestic-rocks` stays 0.1.13.

### Fixed

- **A full-text posting with no row no longer fails the search.** A search
  reads the row of every ranked hit, and a missing row raised
  `corrupted index`, so one stale posting failed every query that ranked it.
  The search now skips the hit and returns the next-best one in its place.
  Each search that skips a hit records an `fts.dangling_posting` warning
  (`::warnings`), and `cozo::fts_dangling_postings_skipped()` returns the
  process-wide count for a health metric. `fts/indexing.rs`; guarded by
  `cozo-core/tests/fts_dangling_posting.rs`.

  **Who has such postings.** A relation with only a full-text index that was
  updated in place by a release through 0.12.0 and never rebuilt: the leaked
  postings of a row's old text outlive the row once it is removed. A bulk-import
  delete strands postings the same way. `::reindex <relation>` removes them;
  the skip keeps searches working until it runs.

## 0.19.3 — 2026-11-14

Two additions, both opt-in: persisted BM25 corpus totals on RocksDB, and
governed transactions from Python. No storage version change; existing files
keep working. `mnestic-rocks` moves to 0.1.13 for one new bridge function
(`RocksDb::latest_sequence_number`).

### Added — persisted BM25 corpus totals (opt-in, RocksDB)

- A full-text search needs each index's document and token totals. They lived
  only in memory, so a search after opening the database, or one whose
  snapshot overlapped a write, scanned every posting of the index. On RocksDB
  at 40,000 documents a search overlapping writes took about ten times its
  warm time; the scan grows with the index.
- `Db::enable_persisted_fts_stats` (and `DbInstance::enable_persisted_fts_stats`)
  turns on persisted totals: a base record plus one delta record per write
  transaction, stored inside each index's key range above its postings.
  Writers write only their own delta, so they never contend. A read-only
  search sums the base and the deltas in its snapshot, exact for that
  snapshot, with no posting scan.
- `Db::seed_fts_stats` computes the base by one scan in a read-only snapshot
  and installs it in a short write transaction, without pausing writers.
  `Db::verify_fts_stats` compares the persisted totals with a scan.
- Records are trusted only if nothing wrote to the store since the last clean
  close: the engine records RocksDB's sequence number at close and compares it
  at the next enable. Otherwise, including after a crash, a restore, or a
  write by an engine without this feature, the records are ignored until
  reseeded. Index build and reindex also leave the index unseeded.
- Off unless enabled; an unseeded index behaves exactly as before. No storage
  version change. `mnestic-rocks` gains `RocksDb::latest_sequence_number`.
- `Db::fold_fts_stats(min_deltas)` folds an index's delta records into its
  base once it holds at least that many, keeping the totals read short. Call
  it periodically; it never pauses writers and skips an index whose base
  another fold or seed changed first. `Db::repair_fts_stats` reseeds any index
  whose records disagree with a scan. `FtsStatsCheck` reports the number of
  unfolded deltas.

### Added — governed transactions from Python

Spec: `docs/specs/python-governed-transactions.md`. Binding only; no engine
change.

- **`db.governed_transact(write, timeout=…, idle_timeout=5.0, mem_limit=None)`**
  exposes the engine's governed multi-transactions. Each transaction gets one
  deadline, a bounded wait between statements, an optional per-statement memory
  limit, and rollback on any error.
  - It returns a `GovernedTx` with `run_script`, `commit`, `abort` and
    `cancel`. It works as a context manager: a clean exit commits, an exception
    aborts.
  - Each transaction runs on its own named worker thread, which never takes the
    GIL. Invalid arguments raise `ValueError`, not a panic.
- **`db.run_governed(fn, write=True, timeout=30.0, max_attempts=3)`** retries
  `retryable` errors with jittered exponential backoff within one overall
  timeout. It never retries an ambiguous commit.
- **`MnesticError.maybe_committed`** is True when `commit()` failed and the
  commit may have completed (a timeout, cancellation or storage error during
  the commit). It is False on every other error, and is never True together
  with `retryable`.
- **`db.close()` cancels the handle's open governed transactions.** Legacy
  `multi_transact` transactions are unaffected.
- **SQLite:** while a governed write from a handle is open, other calls on that
  handle raise `transaction::governed_write_open` (`kind` "conflict",
  `retryable` False) instead of waiting on the store lock.

## 0.19.2 — 2026-11-12

Patch release focused on the gaps a head-to-head comparison with Neo4j Labs'
Relate measured: slow single-row writes, a multi-second first write after
reopening, ANN-unreachable rows after churn, incomplete selective filtered
search, and unstructured Python errors. No storage-format change; existing
files keep working and `mnestic-rocks` stays 0.1.12. SQLite files switch to
write-ahead logging on first open (below).

Measured with `mnestic-benchmarks` (40,000 memories, dim 384, synthetic
clustered vectors; lifecycle churn = 10% re-embedded + 5% deleted; SQLite unless
noted; same machine, one run each):

| | 0.19.0 | 0.19.2 | Relate 1.0.0 |
|---|---|---|---|
| writes rejected during churn | 517 of 6,000 | 0 | 0 |
| update / delete p50 | 300 / 193 ms | 20 / 7.2 ms | 0.8 / 0.2 ms |
| update / delete p50, RocksDB | — | 37 / 78 ms | — |
| first write after reopen | 7.8 s | 0.03 s | 0.01 s |
| reopen / first query | 38 / 285 ms | 43 / 19.5 ms | 4,988 / 247 ms |
| recall@10 after churn and reopen | 0.9985 | 0.999 | 1.0 (exact scan) |
| filtered search, 1.9% filter, `ef: 100` | recall 0.18 | recall 1.0, 100 ms | recall 1.0, 45 ms |
| hybrid search p50 / fused p99 | 189 / 4,454 ms | 37 / 65 ms | 440 / 737 ms |

BEIR SciFact (real embeddings) nDCG@10, vector / BM25 / fused: mnestic 0.717 /
0.662 / 0.715, Relate 0.721 / 0.662 / 0.719 (Relate's vector search is exact).
Neither engine lost an acknowledged write when killed mid-write.

### Changed — SQLite connections (write-ahead log, larger cache)

- Every SQLite connection previously ran with SQLite's defaults: a rollback
  journal (each write copied its touched pages to a journal and fsynced twice),
  a 2 MB page cache and no busy timeout. Defaults are now `journal_mode = WAL`
  with `synchronous = FULL` (an acknowledged commit still survives power loss),
  a 32 MiB page cache per pooled connection, a 5 s busy timeout, and
  `BEGIN IMMEDIATE` for write transactions, so a second process waits instead
  of failing with `database is locked`. A write transaction now finalizes its
  cached lookup statements before `COMMIT`; one left on a row kept a read open
  on the writer's connection, which would have blocked every WAL checkpoint
  (the log reached 326 MB over 105 MB of data until close). Opening an existing file converts it to
  WAL; the database then has `-wal`/`-shm` sidecar files while open. Copy a
  database with `::backup` (still a single rollback-journal file), not by
  copying the file of an open database. Opt out with
  `{"journal_mode": "delete"}`; other keys: `synchronous`, `cache_mb`,
  `busy_timeout_ms`, `mmap_mb` (Rust: `SqliteOptions`,
  `new_cozo_sqlite_with_options`). Unknown keys are still ignored.
- Newly created SQLite files store the key-value table `WITHOUT ROWID`, so a
  key lookup or range scan reads one B-tree instead of an index plus the table.
  Existing files keep their layout; a `::backup` file has the new layout and can
  be opened directly as the database. Older mnestic versions open both layouts.

### Fixed — writes no longer scan the full-text corpus

- A write to a relation with an FTS index seeded BM25's corpus totals (`N`,
  `avgdl`) with a full scan of every posting whenever the in-memory totals were
  absent — always on the first write after opening the database. At 10,000
  documents that write took 6.8–30 s on SQLite. Writes now apply deltas only to
  totals they already hold; otherwise they invalidate them and the next search
  seeds them (its cost moves to the first search after opening: about 0.5 s at
  10,000 documents). Scores are unchanged.

### Changed — unchanged fields skip index maintenance

- `:put` and `:update` now skip index work whose inputs did not change. Editing
  only a row's text keeps its HNSW graph entry (previously removed with path
  repair and searched back in); re-embedding only its vector keeps its FTS
  postings. Identical rows touch no index. Index contents are the same as before.

### Fixed — HNSW orphan guards

- The 0.19.1 fallbacks could leave a vector with no active in-edge on a layer,
  so no ANN search could reach it at any `ef` (1–2 such rows per 4,000 after ten
  churn rounds). Insertion now restores an in-link when every neighbour declined
  it, the heuristic fallback shrink keeps an edge that is its target's only
  in-edge, and the removal fallback reconnects out-neighbours that would lose
  their only in-edge first. Degree caps are preserved and no write fails. Same
  churn, three runs: 0 orphans (0.19.1: 2, 1, 2); the remaining misses (3–24 of
  4,000) are ordinary approximate-search misses found at a wider `ef`. Spec:
  `docs/specs/hnsw-mutation-repair.md` § Orphan guards.

### Fixed — selective filtered vector search returns complete results

- A filtered HNSW search (`filter:` in `~rel:idx{...}`) took the `ef` vertices
  nearest the query and then filtered them, so a selective filter returned
  fewer than `k` rows or the wrong ones (recall@10 0.18 for a 1.9% filter at
  40,000 rows with default `ef`). When fewer than `k` candidates pass the
  filter, the search now scores every eligible row exactly and returns the true
  top `k`. When at least `k` pass, the result is as good as unfiltered ANN, as
  before. The exact pass reads at most 200,000 base rows; past that it keeps the
  ANN result and warns `hnsw.filtered_incomplete`. For frequent selective
  filters, a partial index (`::hnsw create ... filter: <expr>`) stays faster.

### Added — Python `MnesticError`

- Engine errors from `run_script`, multi-statement transactions, `hybrid_search`,
  `run_cypher`, `eval_expressions` and `variables` now raise
  `mnestic.MnesticError`, a subclass of `Exception`: existing handlers still
  catch it and `args[0]` is the same diagnostic dict. New stable attributes:
  `code` (diagnostic code or `None`), `kind` (`parse`, `query`, `timeout`,
  `conflict`, `limit` or `other`), `retryable` (true only for lock or
  transaction conflicts, where rerunning the same call can succeed) and
  `message`.

## 0.19.1 — 2026-11-12

Patch release. No storage-format or API change; `mnestic-rocks` stays 0.1.12.
Upgrading from 0.18 still needs the 0.19.0 `::reindex` step below. The
`py-v0.19.1` release also published `mnestic-mcp` 0.3.0 (entries below).

### Fixed — HNSW repair limits no longer fail writes

- 0.19.0's path-preserving HNSW repair rejected the user's write with
  `hnsw::repair_limit` whenever a repair exceeded its work bounds. Under sustained
  churn on clustered vectors (2,000 rows, m=16; each round re-embedding 10%,
  deleting 5% and inserting 5%) that rejected about 4% of writes in the first
  round, rising to about 20% by the seventh. 0.18.0 accepted every write but left
  11% of rows unreachable by ANN after ten rounds. A repair limit now falls back
  to a bounded step for that layer or neighbour instead of failing the write —
  every limit is checked before the repair writes, so the fallback starts from an
  untouched graph — and records a structured `hnsw.repair_fallback` warning
  (`::warnings`). On removal, each in-neighbour of the deleted vertex is first
  reconnected to its nearest live out-neighbour of the deleted vertex
  (degree-preserving, after arXiv 2503.00402), then the vertex is unlinked. On
  insertion pruning, the neighbour keeps its existing edges and declines the new
  link when they fit the degree cap, otherwise it uses the heuristic selection.
  Same churn, ten rounds: 0 writes rejected, recall@10 1.000, 1 of 2,000 rows
  unreachable (9 with a plain unlink, 227 on 0.18.0); at 10,000 rows, 32
  unreachable and recall@10 0.997 (0.18.0: 789 and 0.912; 0.19.0: 3,293 writes
  rejected). Residual unreachable rows are restored by `::reindex` and stay
  reachable by exact scans, keyed queries and other indexes. Writes that repair within
  bounds keep the full guarantee; corruption and other errors still fail the
  write and block commit. Spec: `docs/specs/hnsw-mutation-repair.md` § Bounded
  fallback.

### Added — `mnestic-mcp` 0.3.0: two-axis recall with evidence

- New relation `memory_belief {id, vt: Validity, tt: TxTime => text, meta, source}`,
  written in the same transaction as every store, update and delete. Writes take
  optional `source` (the evidence) and `valid_from` / `valid_until` (backdated
  corrections and retractions).
- `recall_believed(valid_at, known_at, query)` answers what was true at one time
  according to what had been recorded by another; each result carries
  `valid_from`, `recorded_at` (the engine's commit stamp, which callers cannot
  supply) and `source`. `memory_timeline(id)` lists every assertion and
  retraction with its evidence. Existing stores gain the relation on open;
  their earlier history remains available through `recall_as_of`.

### Fixed — `mnestic-mcp` 0.3.0: byte budgets count wire bytes

- `max_bytes` was measured as compact-JSON *characters* of a per-item estimate,
  while FastMCP sends indented UTF-8 JSON. Non-ASCII results passed the check
  far over budget (300 CJK characters reported fitting 512 bytes while taking
  925), and at the 20 000 default a 40-item CJK result went out uncut at
  27 172 bytes. The slicer now measures the complete response (token and note
  included) as FastMCP serializes it and keeps the longest fitting prefix. Every
  response is within `max_bytes` except a single item larger than the budget,
  which is served alone with `oversized_item: true` and its `response_bytes`.
  A protocol test pins the measurement to a real client session.

## 0.19.0 — 2026-11-08

This release adds governed native Rust transactions and repairs transactional
FTS statistics and HNSW mutation connectivity. Native hosts can call
`db.governed_transaction(write, options)` to obtain a client and a worker whose
lifetime owns admission; every query error rolls back that governed transaction.
**Before using existing HNSW indexes, rebuild them with `::reindex <relation>`.**
There is no storage-format migration, and `mnestic-rocks` remains at 0.1.12.

### Added

- **Governed native Rust multi-transactions:** a serialized client and host-owned
  worker with an absolute deadline, bounded idle waiting, inherited statement
  memory limits, cooperative cancellation and per-query warning flushes. Hosts
  retain admission until the worker actually exits. After a successful commit,
  stalled bounded callbacks are disconnected with `callback.delivery_timeout`;
  committed data stays committed. See the
  [contract and host example](docs/specs/governed-transactions.md).

### Changed

- **BREAKING (results): Transactional FTS statistics.** Document counts and average
  lengths now follow the querying transaction's posting snapshot and pending
  writes. Aborts, failed commits and overlapping snapshots can therefore produce
  different scores/top-k from 0.18, which could leak speculative or stale totals.
  Ranking formulas are unchanged; there is no switch to retain the incorrect
  statistics. Recheck score thresholds and ranking fixtures against committed
  data. Serialized successful writes retain the warm cache path; cold,
  invalidated or overlapping snapshots may scan postings. An incomplete posting
  mutation prevents commit until a complete rebuild restores consistency;
  normally abort the failed transaction. Contributed by GrumpyChubbyCat in
  [PR #69](https://github.com/shuruheel/mnestic/pull/69); see the
  [transactional statistics contract](docs/specs/fts-transaction-stats.md).

### Removed

- Retired `parser.string_decoding_changed`, the temporary 0.18 migration warning.
  String decoding and errors are unchanged. Keep auditing legacy interpolated
  scripts using the permanent [migration guidance](docs/specs/string-literals.md#migration-and-diagnostics);
  parameter binding remains preferred.

### Fixed

- **HNSW mutations preserve directed paths through a removed vertex.** Vector
  replacement/deletion installs bypasses, incremental pruning retains required
  paths, and degree accounting counts only active outgoing edges. Vector fields
  and list elements within one row retain distinct identities. Online-build
  reconciliation uses snapshot vectors for changed/deleted nodes.
  Pruning uses bounded local and external path proofs, preserving new links
  while checking older edges. Infeasible degree/work constraints fail explicitly.
- **`::warnings` remains responsive during active transactions.** Reads and clears
  access the in-memory warning ring without opening a storage transaction, avoiding
  the wait behind an active memory/SQLite multi-transaction.

### API and compatibility

- The governed API is additive, native Rust only; Python and other bindings do not
  expose it. The legacy transaction API remains available. Host governance is not
  activated by upgrading the engine alone.
- **HNSW writes can now fail with `hnsw::repair_limit`**, including fresh incremental
  insertions when preserving paths cannot meet the degree cap or local work limits.
  Incomplete HNSW mutations prevent commit through every transaction API, including
  legacy explicit transactions. **Abort and open a new transaction**; a later
  successful statement cannot clear this guard. Investigate index configuration
  or use exact eligible-key retrieval if the limit recurs.
- **Rebuild pre-0.19 HNSW indexes with `::reindex <relation>`** after taking a backup
  and scheduling an appropriate maintenance window. This repairs existing
  disconnections and establishes missing reverse-edge records from legacy
  `extend_candidates:true` incremental pruning. Local mutation repair cannot
  discover those hidden incoming edges; raising `ef` cannot reconnect components.
  Validate search against exact base-row/vector queries after rebuilding. See the
  [repair and recovery contract](docs/specs/hnsw-mutation-repair.md).

### Known limitations

- Deadlines and cancellation are cooperative: they do not preempt blocking storage
  or arbitrary host fixed-rule code. Cancellation racing a commit can leave its
  outcome uncertain; retain worker admission and reconcile using host idempotency.
  Per-statement memory estimates do not bound total process RSS or retained state.
- HNSW repair caps are local: 256 incident/pruning vertices, 4,096 physical rows per
  adjacency scan, 1,048,576 incident-vector components per layer, 16,777,216 distance
  components per layer repair, and 1,048,576 adjacency checks per pruning pass.
  They do not bound total RSS, retained vector caches or wall-clock latency.
- Filtered-ANN eligibility is unchanged. Mutation repair does not guarantee exact
  ANN recall or constitute a general index-integrity verifier. Optional consumer
  automatic exact-routing changes are deferred.
- **Allow for workload-dependent upgrade costs.** Rebuilding old HNSW indexes
  takes maintenance time; path-preserving writes perform additional work and can
  reach repair limits. A focused comparison of two 0.19 builds (`3a8815a2` →
  `d6b9b5bf`) measured write p95 of 38.015 → 39.200 ms on RocksDB (+3.1%) and
  46.123 → 51.545 ms on SQLite (+11.8%). SQLite tails were strongly seed-specific.
  A separate one-seed RocksDB/1536-dimension window flagged five read cases,
  including exact scans around 249 → 288 ms (about +16%) and filtered ANN at
  38.55 → 44.80 ms. These synthetic, window-sensitive observations neither compare
  0.18 with 0.19 nor establish a small upgrade penalty or general speedup. See the
  [measurement scope and release decision](docs/plans/0.19-planning.md#november-8-release-decision-and-measurement-scope).

## 0.18.0

This release corrects string-literal decoding, makes nested JSON conversions
consistent with top-level results, and normalizes single-term FTS prefixes.
For example, `Di*` now matches `Diwank` on a lowercase index without rebuilding
that index. **Existing scripts and JSON consumers may need changes:** audit
escaped literals, whitespace-sensitive values, and typed fields before upgrading.
Stored values are not rewritten, and the storage format and `mnestic-rocks`
0.1.12 dependency are unchanged.

### Changed

- **BREAKING (results): String literals (#53).** Double-quoted strings now
  decode the existing quoted escape grammar: `"a\nb"` contains three characters.
  Use `_"a\nb"_` for a literal backslash, or bind a parameter. Double-quoted
  and fenced raw strings retain edge whitespace and comment-like text; trim
  explicitly when intended. Raw fences require matching runs of one or more
  underscores, adjacent to the quotes. Choose a fence longer than any underscore
  run after a quote in its contents. Spaced fences such as `__ "abc" __` now fail.
  Unknown quoted escapes now fail, including in FTS phrases. A trailing backslash
  can escape the closing quote and cause an error later or at end of input.
  Comment markers inside a literal can no longer hide a quote: audit affected
  scripts because an old single literal can become multiple expressions.
  Stored strings and descriptions stay unchanged, but stored-query bodies are
  reparsed on invocation and require the same audit. Parameters and single-quoted
  value semantics are unchanged. See [the contract](docs/specs/string-literals.md).
- **BREAKING (results): Canonical JSON conversion (#54).** Nested values, JSON
  builtins, `to_string`, value-derived object keys and paths, and new writes into
  `Json` columns now use UUID strings, padded standard-base64 byte strings, and
  `"INFINITY"` / `"NEGATIVE_INFINITY"` for scalar infinities. Lists and sets recurse
  through the same conversion. String-valued `to_string` results stay unquoted.
  **Stored JSON and persisted `to_string` output are not rewritten.** Old array/null
  forms can coexist with new strings. Audit known typed fields and migrate them
  client-side if needed: `uuid.UUID(bytes=bytes(arr))` for UUIDs and
  `base64.b64encode(bytes(arr)).decode()` for bytes. Do not infer types from
  arbitrary arrays. Infinity values previously reduced to null cannot be recovered
  without another source of truth. Consumers requiring old array forms must
  explicitly convert known UUID/base64 string fields back to byte arrays; there is
  no legacy-output flag. See [the contract](docs/specs/json-canonical.md).
- **BREAKING (results): FTS prefix normalization (#55).** Prefix queries apply
  configured `Lowercase` / `LowerCase` and `AsciiFolding` filters in order, so `Di*`
  matches `Diwank` on a lowercase index. Incomplete prefixes remain one token;
  tokenization, stemming, stopword removal, length limits and compound splitting
  are skipped. Existing indexes need no rebuild. Applications requiring
  case-sensitive prefix matching must use an index without `Lowercase` (and omit
  `AsciiFolding` if accent distinctions must be preserved). Exact terms retain
  their full analyzer pipeline. See [the contract](docs/specs/fts-prefix.md).

### Fixed

- Integer FTS boosts such as `Di*^3` no longer panic; integer and decimal boosts
  use the same scoring behavior.
- Unsupported quoted multi-token prefixes are rejected before filters can remove
  a word, including inside NEAR. Empty prefixes cannot scan all postings.
- Non-contiguous vectors no longer panic during JSON conversion. The internal
  bottom sentinel renders as null instead of panicking.

### API and compatibility

- The temporary `parser.string_decoding_changed` warning reports potentially
  changed escapes or edge trivia once per script warning drain, using a byte
  offset without literal contents. It is conservative, may flag already-correct
  FTS or hash-containing literals, and cannot detect every hidden-quote case.
  Warnings preceding AST or execution failures remain with the correct database.
  **Remove this migration warning in 0.19.0.**
- Top-level JSON forms remain unchanged except the internal bottom sentinel.
  NaN and non-finite vector elements remain null; F32 elements retain widened-f64
  representation. Existing JSON payloads remain opaque, integers remain exact i64,
  and inbound JSON conversion remains lossy. Native binding conversions and
  MindGraph's separately persisted snapshot format are unchanged.

### Known limitations

- `\uXXXX` escapes remain BMP-only: surrogate pairs and lone surrogates are
  rejected. Literal non-BMP characters work; use Python `ensure_ascii=False` when
  embedding JSON-encoded strings in scripts, or bind parameters.
- Prefixes search indexed terms, including stems: `run*` may match an indexed
  `run` while `running*` does not. Leading wildcards, substring search and
  multi-token phrase-prefix search remain unsupported. Candidate restrictions
  and bounded posting-key scans are unchanged.

## 0.17.0 — 2026-08-31

This release adds atomic, host-controlled copy-in from Parquet and Arrow IPC,
plus candidate-scoped full-text retrieval. Enable Rust's `columnar-io` feature
and call `db.import_columnar_file("events", "events.parquet", &options)`, or use
the same `import_columnar_file` method from the published Python package. An
import commits all decoded rows in one transaction or leaves the target
relation unchanged. FTS `candidates:` changes which documents are eligible for
top-k without changing a retained document's corpus-global BM25 score. There is
no storage-format migration. The `mnestic-rocks` bridge advances to 0.1.12 and
must be published before the `mnestic` crate.

### Added

- **Atomic Parquet and Arrow IPC copy-in**
  ([#11](https://github.com/shuruheel/mnestic/issues/11),
  [`docs/specs/parquet-arrow.md`](docs/specs/parquet-arrow.md)): the
  off-by-default `columnar-io` feature adds `Db::import_columnar_file` and the
  backend-erased `DbInstance` equivalent. One local Parquet, Arrow IPC file, or
  Arrow IPC stream is projected into an existing non-`TxTime` relation using
  put/upsert semantics, target-schema coercion, lossless numeric checks, and
  fail-closed handling for unsupported logical types. Column mappings and
  explicit ceilings for source bytes, rows, decoded-batch bytes, value bytes,
  nesting depth, and wall-clock time let hosts bound admitted work. The report
  returns processed rows and batches plus any HNSW, FTS, or LSH indexes that
  require `::reindex` after the bulk load.

- **Candidate-scoped full-text retrieval**
  ([`docs/specs/fts-candidates.md`](docs/specs/fts-candidates.md)): an FTS atom
  accepts a constant `candidates:` list of base-relation primary keys. Candidate
  membership is applied before sorting, top-k truncation, and base-row fetches;
  noncandidate literal hits are also removed before scoring and result-map
  growth. An eligible document below the global top-k can therefore surface.
  One-column and composite keys are coerced through their declared types; empty
  lists return no rows and malformed or nonconstant inputs fail loudly. Queries
  without `candidates:` retain their previous behavior.

### Changed

- **Python distributions include columnar copy-in:** published wheels and
  source distributions compile `columnar-io`, and
  `CozoDbPy.import_columnar_file` releases the GIL while decoding and committing.
  On the measured macOS arm64 ABI3 wheel, the added Arrow/Parquet support
  increases the artifact by 1,711,642 bytes (14.92%).
- **Bridge build maintenance:** `mnestic-rocks` 0.1.12 carries no-behavior-change
  Rust 1.98 Clippy fixes in its build script. Publish it before `mnestic` 0.17.0,
  which pins the new bridge version.

### API and compatibility

- The Rust surface is additive and feature-gated:
  `ColumnarFileFormat`, `ColumnarImportOptions`, `ColumnarImportReport`, and
  `import_columnar_file` exist only with `columnar-io`. The Python method accepts
  `parquet`, `arrow_ipc_file`, or `arrow_ipc_stream` explicitly; format inference
  from a path extension is deliberately absent.
- Older engines reject the new FTS `candidates:` option instead of silently
  falling back to a global top-k. BM25 document count, average document length,
  and term document frequencies remain corpus-global, so candidate scopes are
  eligibility boundaries rather than statistical-isolation boundaries.

### Known limitations

- Columnar import accepts one process-readable local regular file and requires
  an existing relation. It does not infer schemas, read remote or partitioned
  datasets, import into `TxTime` relations, run triggers or callbacks, or
  maintain search indexes during the load. Arrow export is not included.
- `batch_rows` bounds conversion-loop slices, not peak memory. A decoder may
  allocate a full record batch before `max_decoded_batch_bytes` is checked, and
  the single atomic storage transaction can exceed the conversion batch size.
- Candidate-aware FTS still scans matching posting ranges to preserve global
  document-frequency statistics; its cost is not strictly proportional to the
  allowlist size. Callers remain responsible for bounding candidate lists.

## 0.16.0 — 2026-08-18

A query-reuse minor release: persistent, composable named read queries with
declared parameter contracts. There is no storage-format migration, and the
`mnestic-rocks` bridge remains at 0.1.11.

- **Stored / named read queries** ([#9](https://github.com/shuruheel/mnestic/issues/9),
  [`docs/specs/stored-queries.md`](docs/specs/stored-queries.md)): `::query
  create/remove/list/show/run` persists reusable CozoScript definitions in the
  ordinary reserved relation `mnestic_stored_queries`. A stored query can be
  invoked as a rule atom, where it is hygienically namespace-mangled and enters
  the normal stratification, magic-set, planner, budget, and relation-ACL path;
  local rules shadow catalog names with a structured warning. Parameter
  signatures are declared and introspectable, with optional type coercion and
  definition-time defaults. Bodies are read-only in v1; atom form loudly
  rejects program-level options such as `:limit`, while `::query run` honors
  them. Definitions are transactional snapshot data, survive reopen and
  export/import, enforce dependency-restricted removal, and carry a depth-32
  defense against hand-edited catalog cycles. SQLite integration coverage pins
  chained/diamond expansion, capture hygiene, typed parameters, aggregation,
  negation, explain output, triggers, imperative scripts, ACLs, tamper defense,
  and live fixed-rule registry revalidation.

## 0.15.0 — 2026-08-18

An operations-and-interchange minor release: bounded query memory, RDF at the
relational boundary, one shared RocksDB memory envelope for multi-database
processes, and a runnable guide for migrating JSON-LD and tree-shaped data.
`mnestic-rocks` 0.1.11 carries the bridge half of the shared-memory work and
must be published before the `mnestic` crate.

- **Runnable JSON-LD / tree-shaped modeling guide**
  ([#7](https://github.com/shuruheel/mnestic/issues/7)): documents the stable
  relational shapes for nested objects (parent/child rows with IDs), arrays
  (one row per element with a zero-based position), and heterogeneous trees
  (node plus adjacency relations). It also shows how to keep a raw `Json`
  relation queryable with `parse_json()`, `get()`, `maybe_get()`, and `json()`
  during an incremental migration. An SQLite integration test executes the
  guide's schemas, writes, joins, and recursive traversal so the examples
  cannot silently drift from CozoScript.

- **A per-query memory budget** (spec
  [`docs/specs/memory-budget.md`](docs/specs/memory-budget.md), signed
  2026-08-16): the temp stores that hold every intermediate of semi-naive
  evaluation previously had zero accounting, so a mis-authored join — a
  cartesian intermediate is the canonical case — would OOM-kill the **host
  process**. Now every store charges an estimated byte cost per allocation
  event (real insertions, merge key-clones, bounded/dominance
  re-materializations; moves are accounting-neutral, evictions and duplicate
  drops are debited, and each store releases exactly what it charged on
  drop), the sort and final-result staging copies are charged too, and a
  budget trip aborts the query with the new
  **`eval::mem_budget_exceeded`** diagnostic — before the memory is spent and
  before any commit, so a tripped mutable script leaves no partial writes and
  the Db keeps serving. The knob is a triple, min-composed exactly like the
  wall-clock budget: a per-block **`:mem_limit <bytes>`** option, a per-call
  `ScriptRunOptions::with_mem_limit`, and a Db-wide
  `set_default_query_mem_limit` — **script text can only tighten the budget a
  host set, never raise it** (scripts are increasingly LLM-authored). The
  figures are logical estimates of engine-held bytes, not process RSS, and are
  not stable across releases. **Known-uncharged channels** (spec §4/Q3 — the
  seam was not clean, so they are documented instead): `materialized_join`'s
  right-side cache and the normal-aggregate work map; an aggr-heavy or
  matjoin-heavy query can exceed an armed budget through them. The engine
  default stays **unset** (a library
  must not change behavior under its hosts), but `cozo-bin` — an application —
  ships with a 4 GiB default budget (`--default-query-mem-limit`, `0` for
  unlimited), and its HTTP query payload accepts a per-request `mem_limit`.
  Determinism posture, per the signed spec: a query comfortably over budget
  always errors and one comfortably under always succeeds; at the margin,
  trip-vs-succeed and the rule named in the error may vary with parallel
  scheduling. No embedded Datalog engine ships a per-query memory bound
  (Soufflé has none; Datomic queries can OOM the host JVM; RDFox's
  `max-memory` is whole-server) — this is the "safe substrate inside your
  process" story made concrete.

### RDF at the boundary: Turtle-family reader, IRI helpers, round-trip export

RDF/OWL/SHACL as interchange languages, Datalog as the implementation: RDF
converts to ordinary relations at the edge, and nothing inside the engine
knows it came from RDF. Spec: `docs/specs/rdf-boundary-io.md` (all §12
decisions signed 2026-08-16; Q6 overridden — see the migration note below).
Zero grammar changes, zero new sysops, zero new column types.

- **`RdfReader` fixed rule** (new `rdf-io` feature): reads Turtle, N-Triples,
  N-Quads and TriG (via oxttl) into the fixed 6-column shape
  `subject, predicate, object, graph, language_tag, datatype` — all
  `Str`/`Null`. Triple formats emit `Null` graphs; IRIs are plain strings;
  blank nodes keep their `_:label` form by default, with opt-in
  `skolemize: <namespace-iri>` minting deterministic source-salted uuid-v5
  IRIs (same source ⇒ same IRIs, different source ⇒ different). Literals stay
  lexical with the tag/datatype carried alongside — **no silent coercion**;
  an explicit `xsd:string` datatype normalizes to `Null` (RDF 1.1: same term
  as a plain literal). Options: required `url` (`file://` local; anything
  else needs `requests`, exactly like CsvReader), `format` (defaulting from
  the `.ttl`/`.nt`/`.nq`/`.trig` extension), `base`, `prefixes`,
  `prepend_index`. First syntax error aborts with position — no
  lenient/error-recovery modes. The poison flag is consulted every 4,096
  statements (an improvement on the shipped readers, which never check it).
- **IRI helper builtins** (always registered, like every scalar function):
  `iri_valid(s)`, `iri_resolve(base, rel)` (typed errors, never panics),
  `curie_expand(prefix_map, curie)`, `curie_compact(prefix_map, iri)` — the
  prefix map is a JSON object. Backed by oxiri, which becomes an
  **unconditional dependency** by signed decision (spec §12 Q3; small,
  pure-Rust, zero transitive deps).
- **Round-trip export**: `Db::export_relation_as_rdf(relation, format,
  prefixes)` (Rust API behind `rdf-io`, mirroring `export_relations`' scan
  semantics) serializes relations that match the 6-column shape by position
  — strict in v1 (spec §12 Q5) — back to any of the four formats.
- Feature wiring: `rdf-io = ["data-import", "dep:oxttl", "dep:oxrdf"]` —
  the parser deps compile only under the feature (stricter than the `csv`
  precedent; the default build gains zero bytes), and no oxttl/oxrdf/oxiri
  type ever appears in the public API. `rdf-io` **implies `data-import`**
  deliberately: an RDF reader is a script-controlled file reader, and there
  is exactly one trust gate for those.

**Migration note — the PyPI wheel's reader posture is deliberately reversed
(signed Q6 override).** The published `mnestic` wheel now builds with
`rdf-io`. Because `rdf-io` implies `data-import`, the wheel **also registers
`CsvReader` and `JsonReader` again** — the 0.14.0 "wheels expose no
script-controlled reader" posture is traded for reach (Python users are the
likeliest RDF-corpus holders). And since the wheel has always compiled
`requests`, **script-controlled HTTP(S) fetch is reachable from CozoScript in
the wheel**: any script you run can read process-readable files and make
outbound requests. Run only trusted CozoScript, or build the binding from
source without `rdf-io` to restore the locked-down default. Rust consumers
are unaffected unless they opt into `rdf-io`.

### Cross-instance shared memory for the RocksDB backend

One shared block cache + `WriteBufferManager` envelope for many embedded
RocksDB instances in one process (spec:
`docs/specs/cross-instance-memory.md`; the construction Kafka Streams, Flink,
and TiKV each converged on). **Requires a mnestic-rocks release, which must
publish before the mnestic crate that pins it.**

- **The handle**: `RocksMemoryResources::new(RocksMemoryConfig { total_bytes,
  memtable_fraction })` — one LRU cache of `total_bytes` (THE envelope;
  `strict_capacity_limit=false`, default high-priority pool) plus one
  `WriteBufferManager` of `total_bytes × memtable_fraction` charged INTO the
  cache as dummy entries (cost-to-cache: the memtable share is a carve-out of
  the envelope, not an addition beside it; `allow_stall=false`). Validation
  is typed and total: nonzero total, fraction strictly in (0, 1). Immutable
  after construction; clones are refcounted handles to the same live objects.
- **Entry points**: `new_cozo_rocksdb_with_memory(path, &handle)` beside
  `new_cozo_rocksdb` for Rust hosts; for bindings and string-configured
  hosts, `DbInstance::new`'s previously-ignored `options` JSON gains
  `{"shared_memory": {"total_bytes": …, "memtable_fraction": 0.25}}`
  (fraction optional, default 0.25) — the first use fixes the process-default
  config, an identical later config joins, a differing one is a typed
  conflict error naming both configs. Non-RocksDB engines ignore the key.
- **Override loudness**: with a handle present, the shared cache overrides
  any `block_cache` the `<path>/options` file declares — and the open logs a
  warning naming both capacities (the 0.13.0 lesson: never drop declared
  options silently). Participating instances also get
  `cache_index_and_filter_blocks_with_high_priority=true`.
- **Property surface**: per-instance `rocksdb.block-cache-usage`,
  `rocksdb.cur-size-all-mem-tables`, `rocksdb.estimate-table-readers-mem`
  via `Db::rocksdb_memory_stats()` / `DbInstance::rocksdb_memory_stats()`
  (a struct of `Option<u64>`; all `None` on non-RocksDB engines), plus
  handle-level accessors (`memory_usage`, `mutable_memtable_memory_usage`,
  `dummy_entries_in_cache_usage`, `buffer_size`, `cache_capacity`,
  `cache_usage`). Charged into the envelope: data blocks, index/filter
  blocks, memtable bytes. NOT charged: table readers outside the cache, WAL,
  allocator retention — a soft envelope, disjoint from the query memory
  budget.
- **Bridge (`cozorocks`, all additive)**: opaque `RocksMemoryResources`
  crossing cxx as a `SharedPtr` function argument,
  `open_db_with_resources(...)` beside an untouched `open_db` (both now call
  one shared install helper), `get_int_property` on `RocksDbBridge`, and a
  `DbOpenReport` carrying the override facts to Rust for logging. Also fixes
  the options-file cache-attach CF loop (`bridge/db.cpp`), which indexed
  descriptor `[0]` on every iteration and dereferenced
  `GetOptions<BlockBasedTableOptions>()` without the null check its sibling
  0.13.0 fix block has — a non-block-based table factory in an options file
  crashed the open (reachable only by direct bridge consumers passing a
  cache).
- Tests: `cozo-core/tests/cross_instance_memory.rs` (spec §8 matrix —
  sharing-is-real, conflict semantics, validation, override loudness,
  CF-loop regression, non-RocksDB `None`s, over-budget write storm).

## 0.14.0 — 2026-08-08

A security-first minor release, with the full-text retrieval, diagnostics,
durability, planner-regression, and MCP work that had accumulated after
0.13.1. This is 0.14.0 rather than the previously sketched 0.13.2 patch because
the bank now includes deliberate default and access-boundary changes that need
one visible migration point.

### Security — close the engine's indirect-read and deployment boundaries

Six independently reachable security boundaries are now explicit and tested:

- **Stored-relation reads use one checked resolver**
  ([#40](https://github.com/shuruheel/mnestic/pull/40)). Ordinary indexes
  inherit their base relation's effective ACL, and positive/negated atoms,
  fixed-rule inputs and arity checks, imperative returns, exports, history
  reads, and graph-projection sources all resolve through the same access
  check. A relation changed to `Hidden` can no longer remain observable through
  an index or a graph projection's cold or warm cache.
- **The HTTP server authenticates loopback by default**
  ([#39](https://github.com/shuruheel/mnestic/pull/39)). The explicit
  loopback-only `--insecure-no-auth` escape hatch validates the configured
  HTTP/1 Host or HTTP/2 authority, Origin, and Fetch Metadata before granting
  local access. Remote transactions are bound to stable principals and
  re-authorized on every operation; active work cannot be reaped as idle;
  concurrent finish/query races are rejected; and read-only transactions
  reject writes. Import and backup require mutable grants, and HTTP backup
  paths are confined to the configured backup directory.
- **CozoScript data readers are opt-in**
  ([#36](https://github.com/shuruheel/mnestic/pull/36)). `CsvReader` and
  `JsonReader` can read process-local files and, with HTTP support, make
  outbound requests. They are no longer registered by default; trusted Rust
  deployments must enable the new `data-import` feature explicitly. The
  default engine, server, and Python wheels expose no script-controlled file or
  network reader.
- **Malformed vectors fail before unsafe decoding**
  ([#28](https://github.com/shuruheel/mnestic/pull/28)). MessagePack byte
  payloads whose length is not aligned to the declared `f32` or `f64` element
  width now return a deserialization error instead of reaching an out-of-bounds
  unsafe copy.
- **Python vector-store configuration cannot inject CozoScript**
  ([#24](https://github.com/shuruheel/mnestic/pull/24)). The LangChain and
  LlamaIndex adapters accept only bare identifiers for relation, column, index,
  distance, and dtype fields and coerce numeric HNSW settings before script
  construction. The fixed packages publish as `langchain-mnestic` 0.2.1 and
  `llama-index-vector-stores-mnestic` 0.2.1.
- **Persistent relation IDs serialize across TiKV clients**
  ([#37](https://github.com/shuruheel/mnestic/pull/37)). Allocation now reads
  and advances the persisted counter inside the relation-creation transaction,
  so stale independent clients cannot assign the same ID. A pinned real-cluster
  CI test races two clients and asserts distinct relations; abandoned TiKV
  transactions roll back on drop instead of panicking.

The combined security tree passed the complete mnestic CI matrix and
MindGraph's Linux/macOS, RocksDB-backed core and server acceptance suites. The
crates.io publishing workflow was hardened too
([#22](https://github.com/shuruheel/mnestic/pull/22)): its OIDC token is issued
only after the protected `crates-io` GitHub Environment gate.

**0.14.0 migration notes:**

- HTTP clients, including loopback clients, must authenticate unless the server
  is deliberately started with loopback-only `--insecure-no-auth`.
- HTTP backup paths are relative to the configured backup directory.
- Indirect reads that previously leaked a `Hidden` relation now fail with an
  access error.
- Rust callers that intentionally expose `CsvReader` or `JsonReader` to trusted
  scripts must enable `data-import`; add `requests` too for HTTP(S) sources.
- Quoted multi-word FTS queries now mean exact phrases. Drop the quotes to keep
  the old AND-of-terms behavior.

### Added — bounded, resumable MCP output (`mnestic-mcp` 0.2.0)

Every wide-result MCP tool (`search`, `find_related`, `list_recent`, and
`recall_as_of`) now accepts `max_bytes` (default 20,000). Results cut at item
boundaries, never inside content, and return `truncated`, `remaining`, and a
single-use continuation token. `continue_result(token)` walks the remaining
items under the same bound; an individually oversized first item is returned
alone and flagged so pagination can never stall on an empty page. Tokens are
in-process, LRU-capped, and return an actionable re-run hint after expiry or a
server restart.

### Verification and release operations

- The recursive planner tier now pins transitive closure, seeded reachability,
  and same-generation plan shapes plus exact-count execution oracles, with a
  nightly 10,000-iteration deep-fixpoint cap.
- The temporal-belief benchmark is published in the sibling
  `mnestic-benchmarks` repository: both time axes are checked against an
  independent Python oracle across proof search, contradiction, retraction,
  and reconciliation.
- The dependency-drift monitor moved to the ecosystem-level `mindgraph-rs`
  workflow, while this repository keeps its self-contained version and
  dependency-freshness checks.

### Changed — a quoted full-text query is now an exact phrase

**The migration note first, because the break is the fix working:** a quoted
multi-word FTS query — `'"connection refused"'` — previously matched any
document containing both words *anywhere*, in any order; the quotes were
parsed and then silently discarded (`parse/fts.rs` collapsed every kernel to
the same literal, and tokenization split it into an AND of independent terms).
It now matches only documents containing the words **adjacent and in order** —
strictly fewer, more relevant rows. If you relied on quoted-means-AND, drop
the quotes: unquoted queries are byte-identical to before.

Design, prior-art verification (Lucene/FTS5/Elasticsearch), and the empirical
record are in `docs/specs/fts-phrase-and-snippets.md` — every §10 decision was
verified against the shipped 0.13.1 engine before build.

What "exact phrase" means, precisely:

- Matching anchors on the **token positions the postings have stored since the
  fork point**: document matches at anchor `p` iff every query token with
  analyzer position `qᵢ` occurs at exactly `p + (qᵢ − q₀)`. Overlapping
  occurrences are found; tf for scoring = anchor count; df = the phrase's own
  matching-doc count. No storage-format change in either direction — a 0.14.0
  index opens under 0.13.0 and vice versa.
- **A removed stopword is a one-token wildcard slot, symmetrically.** The
  tokenizer numbers tokens before filters run and `Stopwords` skips without
  renumbering, so `"jumped over the lazy dog"` (EN stopwords) matches "jumped
  over *that* lazy dog" — the position the stopword held constrains nothing.
  This is Lucene's contract, and the alternative (dense renumbering) is the
  `enablePositionIncrements=false` option Lucene *removed* in 4.4 for
  producing broken token streams.
- **Phrases match stems, symmetrically** — both sides run the index analyzer,
  so with an English stemmer `"connection refused"` matches "connections
  refusing" (in that order).
- Quoted single tokens are unchanged: `'"fox"'` ≡ `fox`, including `'"fox"*'`
  prefix search.

Three silent failures became named errors instead of wrong answers:

- **`parser::fts::phrase_prefix_unsupported`** — `'"connection refu"*'`
  previously matched **nothing, silently**: the un-tokenized quoted string was
  prefix-matched against single-token posting keys. The error names the
  `"connection refused" OR refu*` workaround; the real phrase-prefix
  (Elasticsearch `match_phrase_prefix`-style) can land later without breaking
  anything.
- **`parser::fts::phrase_in_near_unsupported`** — a quoted multi-word phrase
  inside `NEAR(...)` previously degraded to its bag of tokens, dropping the
  adjacency the quotes asked for. Quoted *single* tokens inside NEAR stay
  legal.
- **`eval::fts::phrase_without_positions`** — a phrase query against an
  `NGram`-tokenized index: every gram is stored at position 0, so adjacency is
  unfalsifiable and a phrase would match every document containing the grams.
  Term search on such indexes still works. (Lucene answers this same case with
  `IllegalStateException: field was indexed without position data`.)

Also fixed while in that loop: **`NEAR` scanned its first literal twice** —
seeded the intersection, then re-scanned it against itself. Results were
unchanged (self-distance 0 always survived) but every `NEAR` query paid one
redundant full posting fetch; a thread-local scan counter now pins the count
in CI, since the bug class is invisible in results by construction.

### Added — the recursive-workload planner pin (the suite's outstanding tier)

The planner regression suite gated 0.13.1's factorization flip through its
plan-shape gate and nightly LSQB execution tier — but the roadmap's stated
position was that **no further planner pass ships default-on until the
*recursive* workload is pinned**, fixpoint reachability being what this engine
is fastest at and therefore what a regression would hurt most. It is now
pinned (`cozo-core/tests/recursive_workload.rs`):

- **Per-PR:** plan-shape baselines for the three canonical recursive shapes —
  full transitive closure, seeded reachability (the magic-sets shape),
  same-generation (the magic-sets stress shape) — over empty relations, plus
  exact-count execution oracles: closed forms on constructed graphs (chains at
  depth 64→1024, a cycle, a full binary tree) and a Rust-side BFS oracle on a
  seeded pseudo-random digraph, sharing nothing with the engine but the edge
  list.
- **Nightly (`planner-guard.yml`):** a deep-fixpoint pathology cap — 10,000
  semi-naive iterations down a chain, exact answer, generous wall-clock bound.
  Self-contained: the graph is generated in-test.

A finding the baseline records: today the two arms (greedy reorder on/off) are
**identical** on every recursive shape — no shipped pass touches recursive
rules at all (derived-rule atoms disqualify them, and the base cases sit below
the reorder's 3-stored-atom horizon). The moment a future pass does touch
them, the baseline fires. With this tier in place, the standing restriction is
lifted: a future planner pass may go default-on by the same route
factorization took — plan-shape gate, then nightly soak.

### Added — an explicit durability knob: `set_durable_writes`

The RocksDB backend commits **without syncing its WAL** — the log is written
but not fsynced, so an OS crash or power loss can lose the most recent
acknowledged commits (a mere process crash cannot). A defensible default for
an embedded engine, and an indefensible *invisible* one for a database that
offers audited eviction and a crash-safe commit clock. It is now explicit:
`db.set_durable_writes(true)` makes every subsequent write transaction fsync
on commit, and returns whether the backend honors the knob at all. Per-backend
contract (documented on `Storage::set_durable_writes`): `rocksdb` honors it
(note the bulk channels — `batch_put` / SST ingest, i.e. `import_relations`
and restore — are separate non-transactional paths outside the knob);
`sqlite` reports `false` because its writes are **already durable**
(`synchronous=FULL` default); `mem` has nothing to sync. Third-party `Storage`
impls keep compiling — the trait method has a default no-op.

### Added — structured query diagnostics: `::warnings`

The engine has long *known* things worth telling the query author and said
them only through `log::warn!`, where nothing programmatic can see them — a
downstream project shipped a full-scan traversal for months while the engine
warned about it on every call. Warnings are now **typed** (`code`, `message`,
actionable `hint`), buffered in a bounded per-`Db` ring (256, monotone `seq`
so consumers can track what they've seen), and readable from **every** binding
via plain CozoScript — `::warnings` lists, `::warnings clear` empties — plus
`Db::recent_warnings` for embedded Rust. The log side is unchanged; four
findings emit structured warnings today:

| code | finding |
|---|---|
| `query.cartesian_step` | a rule still contains a disconnected conjunction after the greedy reorder — the exact finding that once rotted in the logs |
| `import.stranded_indexes` | a bulk import / restore left FTS/HNSW/LSH indexes stale; the hint names the `::reindex` |
| `fixed_rule.pagerank.unconverged` | PageRank stopped at its `iterations` cap above `epsilon` |
| `graph_projection.over_capacity` | a projection exceeds the cache ceiling and is rebuilt per query |

Codes are stable identifiers; new ones may appear in any release — match on
the ones you know, ignore the rest. Guard: `cozo-core/tests/query_warnings.rs`.

### Added — `bind_spans` and `snippet()`: return the part that matched

For agentic memory, returning a 4k-token document when a 40-token window
matched is the context-budget failure mode. Two pieces, split so neither
tokenizes at read time:

- **`bind_spans: sp`** on the FTS search atom (beside `bind_score`): per
  returned document, the list of `[from, to]` **byte offsets into the original
  text** of the occurrences that evidence the match — a term's own spans, a
  phrase anchor's first-token-`from` to last-token-`to`, `NEAR`'s surviving
  occurrences. The offsets were **already written per posting by every release
  since the fork point** and discarded at decode (`PositionInfo.from/to` sat
  commented out); this reads them, only when the binding is requested. Because
  the index-side analyzer recorded them, they point at the source words even
  when the posting key is a stem — Lucene's offsets-in-postings highlighting
  mode, natively.
- **`snippet(text, spans, window)`** (and `snippet(text, spans, window, open,
  close)` for markup): a pure formatting scalar over those spans — coalesces
  overlaps so markers never nest, picks the densest cluster fitting the
  `window` char budget, cuts on char boundaries only (multi-byte text safe),
  marks truncation with `…`. It never tokenizes, so it cannot disagree with
  the index analyzer — the failure mode that ruled out a `highlight(text,
  query)` shape re-analyzing text at read time.

Guards: `cozo-core/tests/fts_phrase.rs` — 18 fixtures covering adjacency,
ordering (incl. overlapping anchors), the stopword-hole contract from both
sides, stemmed phrases, all-stopword degeneration, the three named errors,
quoted-single-token equivalence, byte-exact spans on multi-byte text, snippet
end-to-end and edge cases, the scan-count regression, and a subset oracle
(phrase results ⊆ AND results on a generated corpus).

## 0.13.1 — 2026-07-27

### Changed — the factorized `count()` rewrite is ON by default

The rewrite shipped in 0.10.5 and has been opt-in ever since, most recently
with its restored `!=` inclusion–exclusion extension (0.13.0, measured ~140× on
LSQB q6). The stated gate was a nightly planner-guard soak on the restored
rewrite, and the soak has now run **green every night since the workflow's
first-ever green on the 0.13.0 PR** — including the tier that asserts the q6
toggle-ON result. So the default flips.

What this changes for you: an eligible single-clause `count()`-over-a-positive-
join is now counted without materializing the join. **Answers are unchanged** —
the pass fires only on a *provably exact* decomposition and declines on anything
unverifiable, and the differential suite asserts naive-equals-factorized on
every shape it covers. What changes is the plan, and therefore the time and
memory a counting query spends.

Measured on LSQB sf0.1 (SQLite, release, M-series, 2026-07-27); both paths
return LDBC's published expected-output count:

| query | naive | factorized | |
|---|---|---|---|
| q1 | 72,360.7 ms | **1,048.2 ms** | ~69× |
| q6 | 42,120.8 ms | **314.0 ms** | ~134× |

The rewrite declines q2, q3 and q9 — a predicate, a negation or a cyclic shape
disqualifies them — and their plans are byte-identical to 0.13.0, which the
plan-shape gate asserts rather than assumes.

**The q1 number is also a correction to how this release was gated.** The
nightly soak that cleared the flip ran the rewrite-ON path on **q6 only**: the
tier's main loop ran the default, and the default was OFF. So q1 — which the
rewrite also fires on — had never been executed in the configuration this
release makes the default. We found it because the plan-shape gate went red on
two queries when we expected one. The execution tier now covers every firing
query, pins the firing set, and asserts that the default path really fired
(a silent decline would otherwise hide behind a green-but-slow run); the rule
going forward is that a default flip widens its coverage *first*.

The kill switch is unchanged and still a `Db`-wide toggle:
`db.set_query_factorization(false)` restores the previous behaviour;
`db.query_factorization()` reports the current setting. The detector advisory
(the `log::info!` line and the `::explain` row) is unaffected — it always ran
independently of the toggle.

### Fixed — the 0.13.0 expected-token parse hints were silently disabled by pest 2.8

0.13.0 shipped "parse errors that name the expected tokens": a `help:` line
listing the literal tokens the grammar would have accepted, and a span pointing
at the real defect rather than at `err.location` (which, for `?[a] a = 1`,
points inside the rule head while the missing `:=` is later). Both are built
from pest's parse-attempt tracking.

**pest 2.8.0 made that tracking opt-in and off by default.** Our dependency
requirement is `pest = "2.7.9"`, which is a caret requirement, so any consumer
resolving fresh after pest 2.8's release builds mnestic 0.13.0 against 2.8.x —
where `err.parse_attempts()` returns `None`, the token list is dropped, and the
span falls back to the location the feature exists to correct. The degradation
is silent and total: the feature reverts to pre-0.13.0 behaviour with no error
and no warning. Our own builds and CI never saw it, because the committed
`Cargo.lock` pinned 2.7.x — a lockfile makes this whole class of regression
invisible to CI, which is why a scheduled fresh-resolve lane now runs
(`.github/workflows/dependency-freshness.yml`).

Fixed by enabling the setting explicitly, and the dependency floor is raised to
`pest = "2.8"` (`pest::set_error_detail` does not exist in 2.7.x, so the floor
is now load-bearing in both directions).

**Where it is enabled matters, and it is not enabled globally.** `set_error_detail`
is a pest-*wide* global, and pest's own documentation notes it "has a higher
performance cost (hence, it's off by default)". An embedded engine that switches
it on at first parse and leaves it on would tax every subsequent *successful*
parse — parse is the dominant cost on cheap high-frequency point reads — and
would silently change the behaviour of any other pest-based parser in the host
process, which now includes whatever process `mnestic-mcp` or
`langgraph-store-mnestic` is running inside. So mnestic enables it only around a
**re-parse of a script that has already failed**: the success path pays nothing,
the flag is on only for the duration of a re-parse of an already-failing script,
and a depth counter makes concurrent failing parses safe (the last one out
restores it). `parse/mod.rs`.

### Fixed

- **Source compatibility across the uuid 1.x range.** `op_rand_uuid_v1` now
  builds its context through the version-neutral `uuid::v1::Context` alias
  (under `#[allow(deprecated)]`) instead of the `uuid::ContextV1` name
  introduced later in the 1.x line, so the crate compiles against any uuid a
  consumer's lockfile resolves within our declared `1.8.0` requirement. No
  behavioural change; the generated UUIDs are identical.

### Changed

- **Dependency refresh** across the workspace (`Cargo.lock`), with the Rust
  sources reformatted. No API or behavioural change beyond the two items above.

## 0.13.0 — 2026-07-18

### Fixed — RocksDB table options were silently discarded on every open (`mnestic-rocks`)

**Any `BlockBasedTableOptions` you configured — block cache, block size, index/filter caching —
never reached RocksDB.** `open_db` loaded your options file, then a few lines later
default-constructed a fresh `BlockBasedTableOptions`, set exactly two fields on it
(`filter_policy`, `whole_key_filtering`), and **reset the table factory with it**
(`cozorocks/bridge/db.cpp`). Everything the options file supplied — and everything
`default_db_options()` had set — was thrown away. The block cache reverted to RocksDB's 8 MB
default, `block_size` to 4 KB, `cache_index_and_filter_blocks` to `false`. Silently: no error, no
warning, and nothing in the API to observe it with.

It fired on **every** open, because `cozo-core`'s RocksDB backend sets `use_bloom_filter`
unconditionally (`cozo-core/src/storage/rocks.rs`). An embedded engine was quietly running with a
read cache two orders of magnitude smaller than its host had asked for.

Measured against RocksDB's own effective-options dump (the `OPTIONS-######` file it writes on open),
with an options file requesting `block_size=16384` and `cache_index_and_filter_blocks=true`:

| | before | after |
|---|---|---|
| `block_size` | 4096 *(default)* | **16384** |
| `cache_index_and_filter_blocks` | false *(default)* | **true** |

Fixed by seeding the table options from the factory **already in effect** rather than from a
default-constructed one — the same `GetOptions<BlockBasedTableOptions>()` idiom the function already
used correctly for its `block_cache_size` path.

Two adjacent bugs in the same function, fixed with it:
- **`block_cache_size` was ignored.** It hardcoded a 1 GiB LRU cache regardless of the value passed,
  so a caller asking for 64 MB silently got sixteen times that.
- **That cache was then dropped on the floor** unless an options file was also supplied — it was only
  ever installed inside the options-file branch.

⚠️ **This changes what RocksDB *writes*, not only what it caches.** With the table options now
honoured, newly written SSTs pick up the configured `block_size` (and any `checksum` /
`format_version` the options file sets). Existing SSTs record their own settings and stay readable —
RocksDB handles the mix — so this is forward-compatible and needs no migration. But a store upgraded
in place will begin emitting differently-formatted blocks as it compacts.

⚠️ **Performance numbers taken before this fix measured a slower engine than mnestic actually is.**
Any read-path benchmark run against a RocksDB store — ours included — ran with a 4 KB block size and
no configured block cache.

Inherited from upstream Cozo; present since the options-file path was introduced. Requires a
`mnestic-rocks` release, which must publish **before** the `mnestic` crate that pins it.

### Fixed

- **BM25 counted the wrong corpus, by re-scanning the whole relation on every
  query.** Okapi BM25's IDF is `ln(1 + (N − df + 0.5) / (df + 0.5))`. `df` is
  counted from the full-text index and `avgdl` is averaged over the full-text
  index — but `N` was counted over the **base relation**, by a `range_count`
  over its entire key range, **on every FTS query**. (The 0.8.4 work made
  `avgdl` an O(1) read off a process-level doc-stats cache and left `N` behind;
  the cache that would have served it sits ten lines away in the same file.)

  Two consequences, both measured:

  - **Wrong scores.** A row whose extracted text yields no tokens is a row in
    the relation but *not a document in the collection being searched* — it
    carries no postings and can never be a hit, yet it enlarged `N`. Rows loaded
    by `import_relations` (which maintains no FTS index) did the same, at
    arbitrary magnitude. Measured: **200 empty-body rows beside 3 real documents
    moved a BM25 score from 0.1335 to 4.065 — a 30× error.** (The FTS posting
    leak fixed in 0.12.1 was, for comparison, a 55% error.)
  - **Ruinous latency at scale.** O(corpus) per query — and in practice
    O(corpus *bytes*), because counting rows drags the relation's whole value
    payload through the block cache. On the first-ever `medium`-scale run of
    `hybrid-recall-bench` (RocksDB, real embeddings, 384-d): at 400k chunks the
    **FTS leg cost 2,621 ms against 350 ms for the HNSW leg**, and hybrid p50
    went from 150 ms at 40k chunks to **3,396 ms** at 400k (p99: 201 ms →
    10,358 ms) while recall, ingest rate and disk all scaled linearly.

  `N` now comes from the same doc-stats cache as `avgdl` — the number of
  documents carrying at least one posting — so it is both correct and free:
  the cache is already seeded and already maintained on every write. The
  per-query scan is *deleted*, not memoized (`FtsCache` is now stateless).
  `fts/indexing.rs`; `docs/specs/fts-corpus-stats.md`; guarded by
  `cozo-core/tests/fts_corpus_stats.rs`.

- **The FTS doc-count drifted upward on every no-op write.** A value-unchanged
  `:put` skips the posting delete (an identical tuple derives identical
  postings — `query/stored.rs`), but the put still bumped the doc-stats counter
  `+1` with no matching `−1`. This was invisible for as long as
  `avgdl = total / n` was the counter's only consumer — a re-put inflates both
  terms together and the ratio barely moves — but BM25's `N` reads `n` directly.
  Measured: **ten identical re-puts moved a score from 0.1335 to 2.27 (17×).**
  `put_fts_index_item` now probes whether the document is already indexed before
  counting it, mirroring the probe `del_fts_index_item` already performs.

- **Pre-epoch timestamps no longer panic or poison an in-memory/SQLite
  database.** Conversion between `SystemTime` and signed microseconds now
  handles dates before 1970, validity strings can round-trip those values, and
  the affected store/pool locks recover after a panic instead of making every
  later operation fail. Guard: `cozo-core/tests/pre_epoch_validity.rs`.

- **HNSW rebuilds and updates preserve their graph invariants for invalid and
  removed vectors.** Zero-vector cosine distance is finite, `NaN` candidates
  use a total order instead of panicking in heaps, bulk builds restore paired
  tombstoned edges, and updates that null or remove a vector delete its stale
  HNSW slot. Guards: `hnsw_correctness.rs`, `hnsw_build.rs`, plus the exact
  total-order unit test.

- **Hybrid search keeps fusion legs and graph seeds distinct.** Generated
  relation labels are unique across semantic, text, extra and graph legs, and
  a graph seed is no longer reported as its own graph-derived contribution.
  Guard: `cozo-core/tests/hybrid_graph_leg.rs`.

- **Restore/open cannot silently reuse a live relation id.** The persisted
  counter is reconciled with the highest id observed in relation metadata after
  restore and at open; duplicate ids are diagnosed instead of being hidden by
  the counter. Internal backup/restore regressions cover both paths.

- **Corrupt value blobs are ordinary query errors, not process panics.** All
  built-in storage backends now use the additive fallible decoder
  `try_decode_tuple_from_kv`; point joins preserve nested read errors, and
  `::repair_corrupt` treats an undecodable value as a row to remove. The
  existing `decode_tuple_from_kv` signature remains available for source
  compatibility. The SQLite regression corrupts a real row, verifies scan and
  point-lookup errors, repairs it, and reads the relation again.

- **Corrupt HNSW and FTS index rows also return ordinary errors.** The original
  fallible-decoder pass stopped at base relations: three HNSW mutation paths and
  the FTS posting reader still sliced and deserialized index values with
  `unwrap()`, while the HNSW neighbour iterator unwrapped the newly reachable
  scan error. Index value decoding now uses the same checked value-blob path,
  HNSW row shapes are validated before indexing into them, and iterator errors
  propagate instead of being swallowed or panicking. Rebuild an affected index
  with `::reindex <relation>`. SQLite regressions corrupt real HNSW and FTS index
  rows and assert `eval::corrupt_value_blob` errors.

- **`::reindex` and `::repair_corrupt` participate in imperative-program lock
  planning.** They request a write transaction and relation lock up front, then
  skip their local lock when the program already owns it, avoiding an unlocked
  mutation on some backends and a recursive-lock deadlock on others.

### Added — `HybridSearch` budgeted-expansion mode and optional legs

The 0.12.0 headline (`BudgetedTraversal`) is now reachable from the one-call
`hybrid_search` surface — the dict the PyPI wheel already exposes — instead of
only by hand-writing Datalog around a FixedRule.

- **Budgeted graph legs** (spec §9, resolved): setting `GraphLeg::max_nodes`
  switches the leg from the recursive min-hop rule to a generated
  `BudgetedTraversal` call — cheapest-first weighted expansion under a global
  distinct-node budget, with optional `max_cost`, an exact layered-label depth
  bound (`max_hops` → `max_depth`), optional `weight_col`, an optional
  liveness gate (`gate_relation`/`gate_cols`/`admit` — emitted in the named,
  order-independent binding form), and `graph:` naming a pre-created cached
  projection (**the production path**: the positional edge input pays a full
  scan + CSR build before any budget applies). Seeds default to the union of
  the configured vector/FTS legs' own top-k (`seed_from_legs`), plus explicit
  `seeds`; seed roots are excluded from the fusion contribution. With
  `detailed: true`, the output head gains the cheapest-path witness
  (`parent`, `depth`) — opt-in: without a budgeted leg every existing shape
  is byte-identical (snapshot-guarded).
- **Optional legs**: `vector_index`/`fts_index` are now `Option<String>` —
  configure any non-empty subset of {vector, FTS, graph legs, extra lists}
  and only those are generated and fused. A payload without its leg
  (`query_vector` with no `vector_index`, and vice versa) is a loud error,
  never a silently dropped signal.
- **`GraphLeg` in recursive mode is unchanged** — adding the budgeted mode
  leaves its generated script byte-identical (snapshot-guarded), and it
  remains the only graph leg in a `minimal` build (`BudgetedTraversal` registers under `graph-algo`);
  a budgeted leg configured without the feature errors loudly at build time.
- **Source-breaking (the honest minor):** `HybridSearch` and `GraphLeg` are
  now `#[non_exhaustive]` — construct with `Default` + field mutation. This
  is deliberately paid once, in the same release that adds eight `GraphLeg`
  fields, so that future field additions are never breaking again. The Python
  wheel's dict surface gains **optional keys only** (`max_nodes`, `max_cost`,
  `weight_col`, `graph`, `seed_from_legs`, `gate_relation`, `gate_cols`,
  `admit`; `graph_legs` entries no longer hard-require
  `edge_relation`/`seeds`/`max_hops` — the builder's validation owns the
  invariants) — existing dicts parse unchanged. Because every leg key is now
  optional, **unknown keys in a `graph_legs` entry are rejected loudly**: a
  typo (`max_hop`, `seed_from_leg`) would otherwise silently run the leg with
  defaults.
- **Validation symmetry and no silently-ignored config**: a configured FTS
  leg requires a non-empty `query_text` (mirroring the vector leg — an empty
  query previously surfaced as a cryptic parse error mid-execution), and a
  budgeted `graph:` leg rejects non-default `from_col`/`to_col` exactly as it
  already rejected a stray `edge_relation`/`weight_col` (the projection
  carries its own edges; ignored config is never accepted silently). The
  newly-usable named fixed-rule input form rejects a **repeated column key**
  (`*g{uid: a, uid: b}` used to silently drop the first pair).

### Added — the `!=` inclusion–exclusion count rewrite is restored, behind a type gate (default OFF)

The factorized-count pass's `!=` extension — built in 0.10.5 and cut 34
minutes later (`a60a8013`) for a silent Int/Float miscount — is back, sound
this time. The miscount class: the correction term implements "equals" as a
**join** (under which `Int(1)` and `Float(1.0)` are distinct) while `!=` is
evaluated by `op_neq` (under which they are numerically equal), so a
cross-variant pair escaped both terms. The restore adds a **type gate**: the
rewrite fires only when every binding occurrence of both operands of every
inequality is a declared non-nullable, **variant-stable** stored column and
all occurrences agree on one type — then join equality and `op_neq` agree on
every value the operands can hold (soundness argument written down in
`docs/specs/cardinality-algebra.md` §3.3a; gate discrimination proven by
bypass — the mixed-type suite miscounts 4-for-3 without it).

- **Variant-stable excludes `Any` AND `Json`, recursively through
  `List`/`Tuple` element types**: `JsonData`'s structural `Eq` and its
  `to_string()`-based `Ord` diverge in the current build (`json(-0.0)` vs
  `json(0.0)` are op_neq-equal but join-distinct — the fired rewrite
  overcounted 2-for-0 before the exclusion; found and fixed in the 0.13.0
  review).
- **Default stays OFF** (`Db::set_query_factorization`); the default-on flip
  waits for a nightly soak on the restored path, per the 0.10.5→0.10.7
  planner lesson.
- **Measured** (2026-07-17, LSQB sf0.1, sqlite, M-series, release): q6
  41.7 s → **0.30 s (~140×)** with the rewrite on, count exactly LSQB's
  published oracle either way. The nightly LSQB tier now runs q6 with the
  toggle forced on **and asserts the rewrite actually fired** (the `*fac`
  plan signature), so neither a miscount nor a silently-declining gate can
  ship behind a green arm again.
- The pass now takes catalog access (`&SessionTx`) for the gate — each
  distinct relation's metadata is fetched once per query; with no inequality
  present it stays purely syntactic.

### Changed — `import_from_backup` refuses mismatched schemas

The backup-import path raw-puts the source's rows after a key rewrite — no
type coercion — so it was the one user-reachable way to put a value at rest
that violates its column's declared type (a backed-up `Float` restored into a
declared-`Int` column), which is exactly the invariant the `!=` type gate
rests on. It now requires the source and destination schemas to match
(column names, types and defaults — deliberately stricter than the type
argument needs: a restore across renamed columns is ambiguous about intent,
and refusing loudly beats guessing). Error → error for the corrupting case;
a same-schema restore is unchanged. Code: `tx::import_schema_mismatch`.

### Fixed — a bare `minimal` build did not compile (ungated `rayon`)

`query/eval.rs` imported `rayon` gated only on `not(wasm32)`, while `rayon`
is an optional dependency that `minimal` does not enable — so
`--no-default-features --features minimal` had been **uncompilable**, with
nobody noticing because CI never built that combination and every known
consumer enables `rayon`. Parallel stratum evaluation now degrades to
sequential without the feature, and CI gained a `minimal` job so the
combination (and the budgeted-leg feature-seam error) stays covered.

### Fixed — the named `*rel{col}` fixed-rule input form always panicked

The `fixed_named_relation_rel` parse arm stripped `':'` from an identifier
the grammar defines as `*`-prefixed, so the `unwrap` panicked on every use —
the named binding form for fixed-rule stored inputs was unusable (inherited
upstream bug, present at fork-base). It now parses and binds **by name** in
schema order, which is what makes the budgeted gate's order-independent
`gate_cols` form possible.

### Added — datetime function library (`dt_*`)

We market a bitemporal database; its datetime standard library was three
functions with inconsistent units. This adds the missing surface, on one loudly
stated convention: **timestamps are float Unix seconds** (what `now()` and
`parse_timestamp` already return); **a float second-count is NOT a validity**
(validities count integer microseconds, or an abstract logical tick), and the
one bridge between the two worlds is `dt_to_validity`. Timezone-sensitive
functions take an optional trailing IANA-name string, default UTC — the same
convention `format_timestamp` already used.

- **Component extractors** `dt_year`, `dt_month`, `dt_day`, `dt_hour`,
  `dt_minute`, `dt_second`, `dt_dow` (ISO: Monday = 1), `dt_doy` — all
  `(ts, tz?) -> Int`.
- **`dt_trunc(ts, unit, tz?) -> Float`** — unit ∈ `year | quarter | month |
  week | day | hour | minute | second`; weeks are ISO (Monday). DST rules,
  documented: for sub-day units an ambiguous local time resolves to the fold
  arm **the input instant itself belongs to** (its own offset disambiguates —
  truncation stays containing and idempotent inside a fall-back fold); for
  `day` and coarser, to the earliest occurrence. A local time in a gap
  resolves to the first valid local time after it — probed in 15-minute steps
  for 4 hours, then hourly to 26 hours, so historic deep transitions (the
  6–10 h Antarctic station foundings, full-day Pacific date skips) resolve
  instead of erroring. Range edges error loudly, never panic.
- **`dt_add(ts, n, unit) -> Float`** — calendar-aware for
  `month`/`quarter`/`year`, clamping to month end (Jan-31 + 1 month =
  Feb-28/29); fixed-duration for `week`/`day`/`hour`/`minute`/`second`.
  Overflow errors, it never panics.
- **`dt_diff(a, b, unit) -> Int`** — signed `a - b`, truncating toward zero,
  antisymmetric (`dt_diff(a,b,u) == -dt_diff(b,a,u)`); `month`/`quarter`/
  `year` compute the calendar magnitude on the (later, earlier) pair — the
  largest `n` with `earlier + n unit <= later`, consistent with `dt_add`'s
  clamping in the forward direction — and apply the sign afterward. Because
  clamping is asymmetric, a negative result is deliberately NOT the floor
  form: `dt_diff(Jan-30, Mar-31, 'month')` is `-2`, not `-3`.
- **`dt_format(ts, fmt, tz?) -> Str`** — strftime. The format string is
  pre-validated: an invalid specifier is a loud error, where calling chrono
  directly would panic (`dt_format` is expected to receive LLM-authored text).
  `format_timestamp` stays, for RFC3339.
- **`dt_to_validity(ts_seconds, is_assert?) -> Validity`** — the typed bridge:
  seconds → microseconds *inside* the function, where the unit is known. With
  it, `@` and `:as_of` now accept a `Validity`-typed expression
  (`@ dt_to_validity(parse_timestamp('2024-01-01'))` reads as-of that instant);
  previously `DataValue::Validity` in a temporal spec was an error. Together
  with 0.12.2's float rejection this closes the seconds-vs-microseconds trap:
  the raw-float misread errors loudly, and the typed path is the idiomatic
  spelling. The seconds-as-`Int` form (`@ 1704067200`) remains inherently
  ambiguous — valid time is an abstract clock, so no magnitude gate can reject
  it — which is exactly why the typed bridge exists. Both `dt_to_validity`
  and `validity()` now **reject the reserved i64 extremes** (`MAX_VALIDITY_TS`
  = 'NOW'/'END', and the terminal retract sentinel) that every other write
  path already fences.
- **`parse_timestamp` widened** (error → success, additive): accepts exactly
  three enumerated forms — RFC3339; `"YYYY-MM-DD hh:mm:ss[.fff]"` read as UTC;
  `"YYYY-MM-DD"` read as midnight UTC. Nothing else; the error message
  enumerates the accepted forms. **Validity string literals (`@ '...'`,
  `:as_of '...'`) share the same grammar** — one parser
  (`parse_datetime_utc`), so a literal one entry point accepts is never
  rejected by the other (the naive-datetime form is new for `@` literals too).
- Note: the new `dt_*` names are now **reserved against user registration** —
  a downstream `register_custom_aggr` under one of these names will fail at
  registration after the upgrade.

### Added — parse errors name the expected tokens

A failed parse now points its caret at the **deepest position the parser
reached** (previously `err.location`, which for `?[a] a = 1` sat inside the
rule head while the defect — the missing `:=` — was later), and carries a
`help:` line naming the literal tokens that would have been accepted there,
e.g. `expected one of: \`:=\`, \`<-\`, \`<~\``. Whitespace/comment noise is
filtered; the hint is suppressed entirely when the surviving candidate set is
empty or too large to identify a defect — an unactionable hint being the
failure mode this exists to kill. Built on pest's parse-attempts tracking; no
grammar change, and `ParseError` stays crate-private (the improved text flows
to every surface — Rust, Python wheel, REPL — for free).

In the same agent-actionable-errors spirit, **index-search diagnostics now
carry the code of the index kind that actually failed** (upstream #231/#257):
an FTS search with a missing `query:` no longer says "required for HNSW
search" under an `hnsw_query_required` code (now `fts_query_required`, and
the same for a missing `k`); the LSH normalizer's two reused HNSW codes are
now `lsh_query_required`/`expected_int_for_lsh_k`; FTS `k` gets
`expected_int_for_fts_k`; and the generic index-not-found fall-through —
which fires when *no* index of any kind matched — is `eval::index_not_found`
instead of `eval::hnsw_index_not_found`. User-visible error **codes** change;
no consumer in the ecosystem asserts on the old ones (verified).

### Verification and release gates

- **Continuous FTS/HNSW maintenance is now a release regression.** A persistent
  SQLite test creates both indexes over an empty relation, performs 64 indexed
  writes across a database reopen, repeatedly verifies exact-vector HNSW recall,
  and replaces FTS documents while asserting that old postings disappear. No
  `::reindex` is used. Guard: `cozo-core/tests/index_continuous_writes.rs`.
- **Clippy now covers every target.** CI and both publish workflows run
  `cargo clippy -p mnestic --all-targets -- -D warnings`, so integration tests
  and registered benchmarks cannot silently rot outside the release gate. The
  stale `read_path` benchmark call to `parse_script` was repaired, and
  `cargo check -p mnestic --benches --release` is green. Same rot class, same
  fix: the `cozo-core-examples` `run_parse_ast` binary — uncompilable since
  `parse_script` gained the custom-aggregate registries parameter — was
  repaired (it is outside the clippy gate, which is how it rotted silently).

### Changed

- **BM25 scores change on corpora containing rows that are not documents** —
  rows whose extracted text is empty, whitespace-only or `Null`, and rows
  bulk-loaded via `import_relations`. Their presence no longer inflates `N`, so
  IDF (and therefore ranking, for multi-term queries) shifts. On a corpus in
  which every row is a document — the ordinary case — scores are unchanged, and
  the existing `bm25.rs` / `fts_avgdl.rs` suites pass byte-identically.

## 0.12.2 — 2026-07-13

### Fixed — the validity float channel (a silent temporal corruption)

**A float in a validity or transaction-time position was silently denominated one million
times too small, landing in 1970.** Validity timestamps are integer *microseconds* since the
epoch, while `now()` and `parse_timestamp()` return float *seconds* — and `Num::get_int`
accepted any integral float, coercing one into the other without a word. It is one bug,
reachable from four places: the `@` valid-time selector, the `@ (tt: …)` / `:as_of`
transaction-time selector, the `validity(...)` constructor, and — worst — the write path.

The write path is why this is a correctness release and not an ergonomics one. A `:put` of
`[parse_timestamp('2024-06-01T00:00:00Z'), true]` into a `Validity` column **succeeded** and
stamped the row at 1970-01-01T00:28:37Z — 1,717 seconds past the epoch. The row reads back
correctly on an ordinary query; the damage
is visible only under time travel, which is precisely where a bitemporal database is supposed
to be trustworthy. On the read side the failure is equally quiet: `@ parse_timestamp(…)`
returned **zero rows and no error**, because the misread always lands *before* any row was
asserted — indistinguishable from "no data yet". `@ 1e300` was accepted too, saturating to
`i64::MAX`, i.e. silently querying the end of time.

**The bug is inherited, and it is as old as Cozo's time travel.** Three of the four sites
are verbatim upstream code at the fork point (`481af05`, 2024-12-04): the `@` valid-time
selector (`expr2vld_spec`, `parse/query.rs`), the `validity(...)` constructor (`op_validity`,
`data/functions.rs`), and — worst, and byte-identical to upstream's — the write path, the
`DataValue::List` arm of `ColType::Validity` in `data/relation.rs`. So is the accessor all
three funnel through: `Num::get_int` (`data/value.rs`), which coerces any whole-numbered
float to an `i64`. Only the fourth site, the transaction-time selector (`expr2tt_spec`), is ours —
and it did not introduce the coercion, it inherited it: 0.10.0 extended the same accessor
onto a new axis. `Validity` columns and `@` time travel are a Cozo feature that predates the
fork by years. This is not something bitemporality broke; every CozoDB database with a
`Validity` column has it.

All four sites now reject a float and say what to write instead
(`parser::float_validity_spec`, `eval::float_validity`).

**Upgrade action — and note carefully *where* it bites.** The schema still compiles; it
is the next **write** that now fails. The idiom `Validity default [floor(now()), true]` —
and any spelling that yields a *whole-numbered* float, so `floor(now())`, `round(now())`,
or `parse_timestamp(...)` on a whole second — has been silently writing 1970 into your
valid-time axis. It now errors on write. (Bare `[now(), true]` already errored before this
release, but only by luck: `now()` returns a *fractional* float, and the coercion only ever
accepted whole-numbered ones.) Write instead:
```
last_seen: Validity default [to_int(now() * 1000000), true]
```

We found exactly one caller of the broken idiom anywhere: **upstream's own HNSW test**
(`runtime/tests.rs`), which we inherited unchanged and which is still in upstream today. It
had been writing 1970 into upstream's own valid-time axis for as long as the test has
existed. It never asserted on the value, so nothing ever went red. If it was in the test
suite we inherited, it is in someone's schema.

**What this does *not* fix, deliberately.** An integer in *seconds* (`@ 1704067200`) is still
accepted and still silently returns nothing. That is not an oversight: valid time is an
abstract, user-settable logical clock — the tutorial itself queries `@ 2019` — so no
magnitude check can tell a wrong-unit timestamp from a legitimate small one, and any such
check would be wrong. The real answer is a *typed* path (`dt_to_validity` + `@ <Validity>`),
which lands with the datetime library. Until then, integer microseconds remain the low-level
form, and the string forms (`@ '2024-06-01'`, `@ '2024-06-01T12:00:00Z'`) remain the safe ones.

Public Rust API is byte-identical. Guard: `cozo-core/tests/validity_units.rs` (14 tests; each
of the four sites has a test that goes red when that site alone is reverted).

## 0.12.1 — 2026-07-12

**Six correctness bugs inherited from upstream Cozo, and the repair path for the worst
of them.** None is a regression the fork introduced — every one predates the fork point,
which is rather the point: nobody was auditing this code. Two are silent failures a caller
cannot detect from the outside. `MultiTransaction::commit()` returned `Ok(())` for a commit
that had *failed* — and `cozo-bin`'s HTTP `/transact` endpoint sat directly on top of it,
answering `200 {"ok": true}` for transactions that never committed. And full-text postings
leaked on every in-place `:put` update of a relation carrying only an FTS index: ghost hits,
an index growing without bound, and BM25 statistics drifting far enough to measure a **55%
score error** on a two-document corpus.

**Upgrade action, if you use full-text search.** The write-path fix stops new leakage but
**cannot evict postings that are already written**. A relation with only an FTS index that
has ever been updated in place is affected *today*, and upgrading alone does not repair it.
Rebuild it once with the new `::reindex`:

```
::reindex my_relation
```

Engine (`cozo-core`) only, plus CI. No `cozorocks`/`mnestic-rocks` change. No planner or
query-plan change; the grammar gains exactly one system op (`::reindex`). Query results
change only on relations affected by the FTS leak, where they were wrong — see that entry.

### Added

- **`::reindex <relation>`** — rebuild a relation's HNSW / FTS / LSH indexes in
  place, from the index configuration the database already stores. It is the
  repair path for three separate problems that all reduced to one missing
  operation:
  - **the FTS posting leak fixed below** — the write-path fix stops new leakage
    but cannot evict postings already written, so every database that updated
    rows in place on an FTS-only relation needs this once;
  - **the bulk-load paths** (`import_relations`, `import_from_backup`), which do
    not maintain these indexes and used to tell you to "drop + recreate" — i.e.
    to reconstruct the original `::hnsw`/`::fts` creation script (extractor,
    tokenizer, filters, `ef_construction`, `m_neighbours`…) by hand from
    `::indices` output;
  - any index whose contents have drifted from its base relation.

  It runs in one write transaction (a crash rolls back to the intact old index;
  re-running is always the cure) and holds the relation's write lock for the
  duration — a maintenance operation, not an online one. Nothing auto-invokes
  it. A relation with no HNSW/FTS/LSH index is a loud no-op, not an error, so it
  stays scriptable across a set of relations.

  Each index is rebuilt against its **own stored manifest**, not a reconstructed
  config — which matters for LSH, whose manifest keeps the derived band geometry
  (`n_bands`, `n_rows_in_band`, `perms`) but not the weights that produced it. A
  drop-and-recreate would have silently recomputed that geometry from defaults
  and returned an index with a different recall profile than the one you asked
  for. *(The HNSW verify/repair pass for dangling keys — upstream #232 — is a
  separate, later piece of work; a full rebuild already cures that database.)*

### Fixed

- **FTS postings leaked when a row was updated in place** (inherited from
  upstream; affects every release through 0.12.0). Deletion of a row's old
  postings was gated on `has_indices` — which counts only *plain B-tree secondary
  indexes*. A relation carrying **only** an FTS index therefore never deleted the
  old document's postings on a `:put` over an existing key: terms the document no
  longer contained kept matching it, the index grew without bound, and the BM25
  `df`/`avgdl` statistics drifted (measured: a **55% score error** on a
  two-document corpus). `:rm` and the `update` op were unaffected — they always
  deleted correctly. `query/stored.rs`; guarded by
  `cozo-core/tests/fts_lsh_update_leak.rs`.

  **Results change on an affected relation** — which is the point of the fix:
  terms a document no longer contains stop matching it, and its BM25 scores move.
  There is deliberately no flag to restore the old behaviour; the old behaviour
  was a leak.

  **The fix stops new leakage; it does not evict postings already written.** If
  you have an FTS-only relation that has ever been updated in place, its index is
  affected today — rebuild it with `::reindex` (this release). *(Historical
  workaround, for the record: giving the relation any plain secondary index
  re-armed the correct deletion path.)*

  **LSH does not leak**, despite sitting behind the same gate: its write path is
  self-cleaning (it removes the row's old bands before writing new ones), so the
  gated deletion was only ever redundant for LSH. We first reported this as an
  "FTS/LSH" leak and are correcting that here.

- **`MultiTransaction::commit()` reported success for a failed commit.** It
  matched `Ok(_) => Ok(())` on the channel receive, discarding the
  `Result<NamedRows>` the transaction thread sends back — so a commit that
  errored returned `Ok(())` and the caller believed its data was durable. The
  HTTP server's `/transact` endpoint sat directly on top of this and answered
  `200 {"ok": true}` for failed transactions. `abort()` had the same shape.
  (`run_script` on the same type always propagated correctly.) `cozo-core/src/lib.rs`.

- **Change callbacks fired after a *failed* commit** (inherited from upstream).
  In the multi-statement transaction path (`run_multi_transaction`),
  `send_callbacks` ran unconditionally after the commit, so subscribers received
  `Put`/`Rm` events for rows that were never committed — anything syncing off the
  change feed (a search mirror, an audit log, a cache) could silently diverge
  from the database. `register_callback`'s own contract is "when the requested
  relation are *successfully committed*"; the single-statement path always
  honoured it. Callbacks now dispatch only on a successful commit; the abort path
  was already correct. `runtime/db.rs`; guarded by
  `cozo-core/tests/callback_commit_contract.rs`.

  *Known limitation, unchanged:* `send_callbacks` still dispatches synchronously
  on the committing thread over bounded channels, so a slow subscriber can stall
  writers.

- **The `newrocksdb` backend silently lost concurrent updates** (inherited from
  upstream; `--features storage-new-rocksdb`, non-default). It ran an
  `OptimisticTransactionDB` but discarded `for_update` on `get`/`exists` and the
  `write` flag on `transact`, so conflict validation never armed: two
  transactions could read a key, both write it, and **both commit** — one
  acknowledged write silently vanished. `for_update` reads now register the key
  via `get_for_update`, and writing transactions take a snapshot (matching the
  pessimistic RocksDB backend). `storage/newrocks.rs`; guarded by
  `cozo-core/tests/backend_transaction_contract.rs`, which reproduces the lost
  update against the unfixed backend.

- **The `sled` backend's `del()` never deleted** (upstream **#306**;
  `--features storage-sled`, non-default). It wrote `PUT_MARKER` where
  `DEL_MARKER` belonged, so a delete inside a transaction was recorded in the
  changes overlay as a put-with-empty-value: `exists` kept answering `true` and
  the commit re-inserted the key. Thanks to the issue reporter, who diagnosed
  this precisely — and wrote a fix and tests upstream never merged.
  `storage/sled.rs`. *(The issue's second half — `range_skip_scan_tuple` is
  unimplemented, so time travel does not work on sled — remains open.)*

  Both secondary backends now run their transaction-contract suite in CI; until
  0.12.1 nothing in CI compiled them.

- **`import_from_backup` silently stranded HNSW/FTS/LSH indexes** (inherited
  from upstream). It guarded only against *B-tree* indexes and then raw-put the
  source's KV rows straight into the store, so an operator restored a backup and
  hybrid retrieval quietly returned nothing for the restored rows — with no
  signal anywhere. It now warns, as its sibling `import_relations` already did.
  Neither path maintains those indexes (that is what makes bulk loading fast);
  the bug was doing it silently. Both warnings now point at **`::reindex`**
  instead of telling the user to drop and recreate the index by hand — which
  meant reconstructing the original `::hnsw`/`::fts` creation script (extractor,
  tokenizer, filters, `ef_construction`, `m_neighbours`…) from `::indices`
  output. The two call sites now share one helper so they cannot drift apart
  again. `runtime/db.rs`; guarded by
  `cozo-core/tests/import_index_staleness.rs`.

## 0.12.0 — 2026-07-11

**Budgeted weighted traversal — the context-fill primitive.** `BudgetedTraversal` is a new
`graph-algo` FixedRule: cheapest-first multi-seed expansion over non-negative weights under a
required global distinct-node budget (`max_nodes`), an optional cost ceiling (`max_cost`) and an
**exact** hop bound (`max_depth`, layered per-`(node, hops)` labels — never depth-pruned
Dijkstra), with an optional in-expansion admission gate (`*gate[node, …]` + `admit:`):

```
context[node, cost, parent, depth] <~ BudgetedTraversal(
    graph: 'knows', seeds[n], *live[uid, ok],
    admit: ok, max_nodes: 200, max_cost: 12.0)
```

Validated at the release's merge gate against the flagship consumer's production host-side
BFS (mindgraph-rs `traverse_reachable`) via a defined-equivalence oracle, green on
mem/sqlite/rocksdb through the generic `admit:` gate. Measured there (release build, RocksDB,
hub-degree-1000 fixtures at 4k nodes/21k edges and 20k/101k, budgets 100/500, gated,
`max_depth: 10`): one call over a cached `graph:` projection replaces the host's ~2·depth
engine round-trips and runs **2–4× faster** than that BFS; the positional form pays a per-call
O(live edges) scan + CSR build and is slower than the host at those scales — at scale,
maintain a derived cost relation and a projection (spec §10).

Engine (`cozo-core`) only; zero planner/grammar/projection changes — the call surface is the
existing fixed-rule syntax, and the `graph:` arm rides the 0.11.0 projection cache. No
`cozorocks`/`mnestic-rocks` change, and no existing query changes result (one new reserved
rule name behind `graph-algo`).

### Added

- **`BudgetedTraversal(edges | graph: 'G', seeds[node, initial_cost?], gate?, max_nodes: …)`** —
  emits the settled shortest-path-tree fragment `(node, cost, parent, depth)`: the `max_nodes`
  cheapest distinct admissible nodes reachable from the seed set, deterministic by construction
  (admission by `(cost, node)` total order; the `(parent, depth)` witness by strict lexicographic
  relaxation), form-independent (positional ≡ `graph:` byte-for-byte, tie rows included), and
  interruptible (`:timeout` / `::kill`, every-4096 mask). Costs accumulate in f64; weights are
  consumed *as costs* — monotone transforms like `−ln(weight)` are the caller's. An inadmissible
  node spends no budget and never bridges; gated `admit:` is existential over the node's gate
  rows; `max_cost` is finite-only; CSR-absent seeds emit as loose roots. Tests:
  `cozo-core/tests/budgeted_traversal.rs` (38, sqlite), incl. an 8-mutation discrimination run
  recorded in the spec. Spec:
  [`docs/specs/budgeted-traversal.md`](docs/specs/budgeted-traversal.md) §11.

### API and compatibility

- **The optional `rayon` dependency is now bounded `>=1.10, <1.11`** (`rayon` is pulled by the
  `graph-algo` and `rayon` features). rayon 1.11 breaks `graph_builder` 0.4.x — the CSR-builder
  crate behind `graph-algo` — whose `edges()` par-iter no longer compiles, so a downstream crate
  enabling `graph-algo` on a fresh resolve landed on a broken combination (mnestic's own
  committed lockfile had masked it). The bound makes every fresh resolve land on a working
  pair; it will be relaxed only after a verified fresh `graph-algo` build against a newer rayon
  (`cozo-core/Cargo.toml`).

## 0.11.1 — 2026-07-10

**Built-in skyline aggregates, reachable from every binding.** The registered
dominance aggregate `register_bounded_meet_aggr` (0.10.1) keeps a Pareto frontier
per group, but is a host-Rust closure — unreachable from the PyPI wheel,
`cozo-bin`, langchain or llama-index. `pareto_min` / `pareto_max` close that gap
for the case that covers almost every real skyline — componentwise dominance over
a numeric vector — as ordinary CozoScript aggregates callable through plain
`run_script` with no registration and no FFI.

Engine (`cozo-core`) only. The addition is two reserved aggregate names attached
in `parse_rule_head_arg` (`builtin_skyline_dominance`) plus a per-candidate
validator on the internal `DominanceMeetStore` (`builtin_skyline_validator`); the
store, eval and stratifier are untouched, the public `RegisteredBoundedMeet` is
byte-identical to 0.11.0, and no existing query changes result — a purely
additive, non-breaking patch. No `cozorocks`/`mnestic-rocks` change.

### Added

- **Built-in skyline aggregates `pareto_min` / `pareto_max`.** They keep, per
  group, the Pareto frontier of a numeric vector — the points not dominated by
  any other, `pareto_min` treating smaller as better and `pareto_max` larger:

  ```
  ?[frontier] := offer[price, quality], v = [price, -quality], frontier = pareto_min(v)
  ```

  Use them to surface a *contested set* — several answers none of which beats
  another — instead of collapsing to a single winner. Mixed objectives (minimize
  price, maximize quality) are expressed by negating the maximized components, as
  above. The dominance is native — the product order, a provable strict partial
  order — so unlike a registered `antichain` these need no host registration and
  are reachable from **every** binding (the PyPI wheel, `cozo-bin`, langchain,
  llama-index) through plain `run_script`, and they stay correct in a release
  build where the debug order-law probes are compiled out. They work in recursive
  rules and inherit the confluence and cycle-pruning of the registered dominance
  aggregate they build on. A malformed operand (non-list, non-numeric component,
  NaN, or empty vector) is a loud error; two vectors of differing length are
  treated as incomparable (both survive), since arity mismatch is not detectable
  per candidate. There is no cap — the frontier is bounded by the group's own
  tuple count, like `collect`, so keep the objective vector low-dimensional
  (skyline cardinality grows with dimensionality). Tests:
  `cozo-core/tests/pareto_skyline.rs` (9, sqlite). Spec:
  [`docs/specs/antichain-bounded-meet.md`](docs/specs/antichain-bounded-meet.md) §10.

## 0.11.0 — 2026-07-10

**Cached graph projections.** `::graph create G { edges: knows, nodes: person }`
names an in-memory adjacency over stored relations that twelve graph algorithms
reuse across queries instead of rebuilding on every call:

```
::graph create g { edges: knows, nodes: person }

?[node, group] <~ ConnectedComponents(graph: 'g')
?[node, rank]  <~ PageRank(graph: 'g', iterations: 20)
```

It is **always fresh**. A projection never serves a transaction data that differs
from what that transaction's own scan of the sources would return — in either
direction, so a long-lived reader is not handed an entry newer than its snapshot
either. Writing to a source frees the adjacencies built from it. Under continuous
write churn the cache degrades to build-per-query; it never goes stale.

Measured on a 400,000-edge graph (release build; *cold* is the positional form,
i.e. today's behaviour):

| kernel | cold | warm | |
|---|---|---|---|
| `ConnectedComponents` | 127 ms | 7.9 ms | **16×** |
| `PageRank`, 20 iterations | 150 ms | 10 ms | **15×** |
| `ClusteringCoefficients` | 169 ms | 56 ms | 3× |

What is cached is the *setup* — scanning the edge relation and building the CSR —
so the gain shrinks as the kernel itself dominates: `ClusteringCoefficients`
spends its time counting triangles, and `CommunityDetectionLouvain` rebuilds a
coarsened graph per level internally, so only its first build is reused.

A database that defines no projections pays one atomic load per transaction, one
set insert per mutation *statement* (not per row), and one uncontended mutex
acquisition per *writing* commit. Read-only commits touch none of it.

### Added

- **`::graph create NAME { edges: R, nodes: R2 }`** — `nodes` optional; sources
  may be written bare or quoted. Validated on the spot: the relations must exist
  and `edges` must have arity ≥ 2. Index, temporary and transaction-time
  relations are refused with an explanation. Nothing is built at create time;
  adjacencies materialise per `(direction, weighted)` variant on first use.
- **`::graph drop NAME`** frees the definition and every adjacency built from it.
- **`::graph list`** reports one row per built variant —
  `name, edges, nodes, variant, est_bytes, built_at, last_used` — and one
  null-variant row for a projection that has built nothing yet.
- **`graph: 'G'` on twelve algorithms**, in place of their positional edge
  relation: `ConnectedComponents`, `StronglyConnectedComponents` / `SCC`,
  `PageRank`, `ClusteringCoefficients`, `TopSort`, `BetweennessCentrality`,
  `ClosenessCentrality`, `ShortestPathDijkstra`, `KShortestPathYen`,
  `MinimumSpanningTreePrim`, `MinimumSpanningForestKruskal`, `LabelPropagation`,
  `CommunityDetectionLouvain`. Their remaining positional inputs shift down by
  one, and optional trailing inputs stay optional.
- **`nodes:` makes isolated vertices real.** A vertex named by the node relation
  but by no edge becomes a genuine degree-0 vertex: `PageRank` counts it in `N`
  and ranks it, `ConnectedComponents` emits it as its own component. The vertex
  set is the union of the two relations.
- **A 512 MiB memory ceiling**, enforced on the spot by least-recently-used
  eviction. Set it with `Db::set_graph_projection_capacity(bytes)`,
  `DbInstance::set_graph_projection_capacity(bytes)`, or, from Python,
  `CozoDbPy.set_graph_projection_capacity(bytes)`. `0` turns caching off while
  leaving `::graph create`/`list`/`drop` working. A single variant larger than
  the whole ceiling is built for each query, with a warning.
- **Concurrent cold callers coalesce into one build** per variant rather than
  each building their own.
- **`PageRank` accepts an optional second input naming the vertices**, as
  `ConnectedComponents` already did. Passing it changes the ranks: isolated
  vertices enter `N`, so every rank moves. On LDBC SNB sf1, 694 of 10,620
  persons have no `knows` edge and were previously absent from the ranking
  altogether. Single-input queries are unaffected.

### Changed

- **BREAKING (results): `PageRank`'s default `iterations` is now 20, up from
  10.** Ten was a below-upstream override — the `graph` crate's own default is
  20 — and it is measurably non-convergent: on sf1 the ranks still move by
  `2.1e-4` at iteration 10 against the default `epsilon` of `1e-4`, versus
  `1.6e-6` at iteration 20. **Pass `iterations: 10` to restore the old numbers.**
- **`PageRank` now warns** (`log::warn`) when the `iterations` cap stops it short
  of `epsilon`, instead of silently returning unconverged ranks. `epsilon: 0.0`
  means "run exactly `iterations`" and stays quiet.
- **A `graph:` option on a rule that cannot consume one is now a parse error.**
  Unknown fixed-rule options are ignored engine-wide, so this would otherwise
  silently rebuild the graph the slow way. `BFS`, `DFS`, `ShortestPathBFS`,
  `RandomWalk`, `ShortestPathAStar` and `DegreeCentrality` are excluded by
  design: they evaluate per-tuple condition, heuristic and weight expressions
  against the edge relation, which a compressed adjacency does not carry.
  **If you registered a custom `FixedRule` that reads an option named `graph`,
  override the new `supports_projection()` to return `true`.** `SimpleFixedRule`
  is exempt automatically — it forwards every option to its closure.
- **`PageRank` rejects a positional nodes relation combined with `graph:`** — a
  cached variant's vertex ids are fixed when it is built. Declare them on the
  projection with `nodes:`. `ConnectedComponents` still takes a positional nodes
  relation, as an overlay on top of the projection.
- **`ConnectedComponents` and `SCC` group ids renumber** when a projection
  declares `nodes:` — isolated vertices interleave rather than being appended.
  The partition is unchanged, and the labels always were arbitrary.
- **`MinimumSpanningTreePrim` starts from the lowest vertex with an edge**, not
  vertex 0, so a nodes-bearing projection whose first vertex is isolated still
  spans a tree. A supplied starting relation is unaffected, diagnostics included.
- Errors raised while scanning edges (`algo::not_an_edge`,
  `algo::invalid_edge_weight`) now surface eagerly rather than after the graph
  has been built.

### Fixed

- **An empty edge relation panicked seven graph algorithms**, aborting the
  process: `TopSort`, `ConnectedComponents`, `StronglyConnectedComponents`,
  `ClusteringCoefficients`, `BetweennessCentrality`, `ClosenessCentrality` and
  `LabelPropagation`. They now return no rows, as `PageRank` already did. The
  builder sizes a graph from its largest edge endpoint, and `max` over an empty
  edge list is `0`, so an empty relation produced a *one-vertex* graph with an
  empty id map and the first index aborted. Four of these algorithms already
  carried a `node_count() == 0` guard for exactly this case; it could never
  fire. Present in upstream CozoDB.
- **`multi_transaction` could deadlock the process.** It ran its transaction
  loop on a `rayon` global-pool worker, which the loop then parked in a blocking
  receive for the transaction's whole life. With as many open transactions as
  the pool has workers — one, on a single-core host or under a CPU quota — every
  parallel query in the process blocked forever. It now uses a dedicated thread,
  as its documentation always claimed. Affects every caller, not just graph
  algorithms.
- **An oversized graph wrapped silently.** The CSR indexes vertices and edge
  offsets with `u32`; both counts are now checked before the build
  (`algo::graph_too_large`).
- **Long CSR builds were un-interruptible.** The scan now checks the poison flag
  every 4096 tuples, so `::kill` and `:timeout` abort a large build instead of
  waiting it out. Previously the flag was only observed once the algorithm
  proper began, which on a 300k-edge graph was most of the query.

### API and compatibility

- New public types under `graph-algo`: `VariantSpec`, `VariantKey`,
  `GraphVariant`, `ProjectionVariant`, `GraphSource`, and
  `FixedRulePayload::graph_input`.
- New defaulted trait method `FixedRule::supports_projection` — non-breaking for
  out-of-tree implementations; see the parse-error note above.
- New on `FixedRuleInputRelation`: `as_directed_graph_checked` and
  `as_directed_weighted_graph_checked`, which take an optional node relation and
  a `Poison`. The existing `as_directed_graph` / `as_directed_weighted_graph` are
  unchanged and now delegate to them.
- **`graph` is now a public dependency.** Its adjacency types are re-exported
  under `graph-algo` (`DirectedCsrGraph`, `Graph`, `DirectedNeighbors`,
  `DirectedNeighborsWithValues`), so moving off `graph = "0.3"` is a
  semver-major event for mnestic.
- New internal `test-hooks` feature exposing `Db::set_commit_fence_for_tests`,
  `Db::set_graph_build_fence_for_tests` and
  `Db::graph_projection_builds_for_tests`, which let a test park a transaction
  inside the freshness protocol's race windows. **Not a supported API**; never
  enable it in production.

### Known limitations

- **Projections are not persisted.** After a restart, using one is a loud error
  naming the fix; re-create them at startup.
- **Transaction-time relations cannot be projection sources.** Everywhere else
  in the engine, a selector-less read of a tt-stamped relation means its
  *current belief*, while a projection's raw scan would deliver the whole
  history keyspace, retracted rows included. Plain `Validity` relations project
  fine. Current-belief projections of tt relations may come later.
- **Weighted variants are built permissively**, so one adjacency serves every
  consumer. An algorithm whose result is undefined under negative weights —
  `ShortestPathDijkstra`, `KShortestPathYen`, `CommunityDetectionLouvain`,
  `BetweennessCentrality`, `ClosenessCentrality` — fails loudly if it meets one,
  naming itself and the projection.

Design and correctness argument: [`docs/specs/graph-projection.md`](docs/specs/graph-projection.md)
and the module docs in `cozo-core/src/runtime/graph_projection.rs`. Proven by 58
end-to-end tests, 6 RocksDB interleaving tests that drive the protocol's race
windows directly, and 37 mutations verified to turn those tests red.


## 0.10.7 — 2026-07-08

A plan-quality fix for the 0.10.5 greedy join reorder, plus a Python-facing
binding addition and a docs note. The headline corrects a tie-break that could
demote a full-key filter to a partial-key expansion — pulling a high-fan-out
edge ahead of a selective atom and producing a strictly worse plan on
high-fan-out cyclic joins. Engine (`cozo-core`) plus the Python binding; no
`cozorocks`/`mnestic-rocks` change and **no query-result change** (join reorder
is result-invariant under set semantics).

- **Fix: the greedy join reorder no longer demotes a full-key filter to a
  partial-key expansion.** The greedy tie-break shipped in 0.10.5
  (`query/reorder.rs`) rewarded any atom whose *leading* composite-key column was
  bound. On a `knows{src, dst}`-style composite key, binding only `src` scored as
  if it were a point lookup — but it is a keyed *expansion* over every neighbour
  of `src` (the highest-fan-out relation in a graph), not a filter. So the pass
  could pull a fan-out `knows` edge ahead of a selective membership atom and
  produce a strictly worse plan: an external benchmarker (LDBC-SNB LSQB) measured
  Q3 — a same-country `knows` triangle — go from ~19 s to a >120 s timeout at
  SF0.1, while the tie-break won nothing across the other eight queries at two
  scale factors. The tie-break helper is renamed
  `bound_key_prefix_len` → `full_key_lookup_bonus`: it now rewards ONLY a
  *complete*-key point lookup (all key columns bound — an existence filter that
  matches ≤1 tuple and cannot increase cardinality) and scores a *partial* prefix
  `0`, so a partial-key tie falls back to the written order. **No result change**
  (conjunction is commutative under set semantics), and 0.10.5's ~54.5×
  "min-new-vars" win is preserved — it is driven by the new-vars criterion, not
  this tie-break. Regression-guarded by a new high-fan-out integration test
  (`tests/join_reorder.rs::partial_key_prefix_not_pulled_forward_{sqlite,mem}`,
  which FAILS on the pre-fix engine) plus rewritten unit tests
  (`greedy_prefers_full_key_lookup_on_tie`,
  `greedy_ignores_partial_key_prefix_on_tie`). Anyone relying on the default
  `:reorder greedy` over high-fan-out cyclic joins benefits.
- **Python binding: `set_query_factorization` / `query_factorization` are now
  exposed on `CozoDbPy`.** The 0.10.5 factorized-`count()` rewrite shipped behind
  a Db-wide kill switch (`Db::set_query_factorization(bool)`, default OFF "to
  soak") that was reachable only from Rust `DbInstance`. Python callers can now
  toggle it exactly like the timeout methods that already crossed:
  `db.set_query_factorization(True)` and `db.query_factorization()` (returns the
  current state). Purely additive; the default stays OFF. This lets Python-based
  benchmarks generate the soak evidence the 0.10.5 changelog said default-on is
  waiting on. (`cozo-lib-python/src/lib.rs`.)
- **Docs: an "algebra ⟷ fixed-rule map"** in
  `docs/concepts/semirings-and-fixedrules.md` records which built-in graph
  fixed-rules are expressible as semiring recursion
  (`ShortestPathDijkstra`/`ConnectedComponents` validated identical to `min_cost`
  / min-label forms) and corrects two easy conflations (community
  `LabelPropagation` is NOT a meet; `KShortestPathYen` ≈ `min_cost_k` only
  approximately).

## 0.10.6 — 2026-07-08

An urgent upgrade-safety patch. The headline fixes a data-availability
regression the 0.10.0 bitemporality work introduced: relation catalogs last
written before 0.10.0 (or by an index/rename/destroy path) could fail to open,
taking the whole database down — **anyone who upgraded a pre-0.10.0 database to
any of 0.10.0–0.10.5 should upgrade to 0.10.6.** Two internal items ride along.
Engine (`cozo-core`) plus Python-wheel CI; no `cozorocks`/`mnestic-rocks` change
and no query-behavior change.

- **Fix: relation catalogs written before 0.10.0 no longer fail to open
  ("Cannot deserialize relation metadata from bytes").** The bitemporality
  work (0.10.0) inserted `RelationHandle::tt_gc_floor` *mid-struct*. rmp_serde
  encodes structs positionally on the pre-`with_struct_map` catalog-write
  paths, and `#[serde(default)]` only rescues a *missing trailing* element — so
  every relation whose catalog was last written as a 13-field positional array
  (any graph created before 0.10.0, or updated by an index/rename/destroy path)
  failed to deserialize on open, taking the whole database down. This silently
  took down a production multi-tenant deployment on its 0.10.0 upgrade. Two-part
  fix: (1) `tt_gc_floor` moved to the **last** field of `RelationHandle` so the
  trailing default applies to legacy arrays; (2) the seven catalog-rewrite paths
  (`::index`/HNSW/FTS/LSH create, relation rename, index destroy) now serialize
  with `.with_struct_map()` like the create path, so catalogs are uniformly
  self-describing maps and future field additions can't reintroduce this class
  of bug. No migration: legacy arrays stay readable, and re-canonicalize to
  maps on their next write. Regression-guarded by a real pre-0.10.0 `edge`
  catalog fixture (`runtime/relation.rs::catalog_compat_tests`).
- **Greedy join reorder is now a pure function over a resolved `SchemaView`.**
  Internal refactor of the deterministic join-reorder pass shipped in 0.10.5
  (`query/reorder.rs`): the reorder no longer reads mutable planner state,
  making it independently unit-testable. No query-plan or behavior change.
- **Python wheel CI hardened for `storage-rocksdb`.** The x86_64 manylinux leg
  now builds on `manylinux_2_28` and installs `libclang` (`clang-devel`) so
  zstd-sys's bindgen resolves; the aarch64, macOS and Windows legs are
  unaffected. Wheel-build only — no engine change.

## 0.10.5 — 2026-07-07

A liveness + performance release responding to an external
Ladybug-vs-mnestic benchmark. Two themes: queries you can always stop
(interruptible `::kill`/`:timeout` + a per-query wall-clock budget), and
naively-ordered queries that stop being pathological (a deterministic join
reorder + an opt-in factorized-count rewrite). Engine (`cozo-core`) plus the
Python binding and its wheel CI; no `cozorocks`/`mnestic-rocks` change.

- **`::kill` and `:timeout` now actually interrupt a running query.** Two
  defects the benchmark surfaced: (1) `::running`/`::kill` opened a storage
  transaction before dispatching, so on the mem/sqlite backends a `::kill`
  queued behind the very read query it was trying to kill and blocked for that
  query's entire remaining runtime — they now dispatch before any transaction
  (they touch only the in-memory running-query registry). (2) The poison flag
  was only checked between rule applications, never inside the relational-algebra
  enumeration, so a naive single-rule join that yields no output for a long time
  went uninterruptible — the per-query `Poison` is now threaded through
  `RelAlgebra::iter` and checked every 4096 pulls at every operator boundary and
  raw scan (the signature change makes coverage compiler-enforced). Overhead is
  within noise on the `point_lookup` baseline.

- **Per-query wall-clock budget.** A query can carry a deadline three ways —
  the in-script `:timeout <secs>` option, a per-call
  `Db::run_script_with_options(payload, params, mutability, ScriptRunOptions { timeout })`,
  and a Db-wide default `Db::set_default_query_timeout(Option<f64>)`. The
  effective deadline is the **minimum** of whichever are set, computed once per
  `run_script` call and shared across every statement of an imperative/multi-
  statement script and any triggers it fires — a `:timeout` (or per-call
  timeout) can only *tighten* the budget, never extend past the Db default.
  Expiry raises a distinct **`eval::timeout`** diagnostic (a `::kill` still
  raises `eval::killed`). `Poison` gained an `Option<Instant>` deadline and lost
  its per-timed-query detached timer thread — no more thread leak — riding the
  interruptibility fix's 4096-pull check cadence so it aborts promptly inside
  long enumerations. Absurd or non-finite budgets (`:timeout 1e300`, an HTTP
  `timeout` of `1e400`) clamp to "no deadline" (still `::kill`-able) instead of
  panicking. On wasm, which has no `std` monotonic clock, a query carries no
  wall-clock budget rather than panicking on `Instant::now()`. Exposed on
  `DbInstance` and in cozo-bin (`timeout` field on the HTTP query payload;
  `--default-query-timeout` CLI flag). A budget-aborted mutable script rolls
  back with no partial commit. **In-tree breaking:** `Poison` is now a
  named-field struct — use `Poison::check()`/`Default`, not `.0`.

- **Deterministic greedy join reorder** (default ON; `:reorder written` opts
  out; spec `docs/specs/join-reorder.md`). No pass considered join order, so a
  naively-ordered conjunction — exactly what an LLM agent authors — could spin
  on an N³ intermediate (the benchmark's members-first same-group triangle). A
  stat-free min-new-vars greedy pre-pass (`query/reorder.rs`, after the #1
  equality-pushdown) reorders the positive relation atoms of an eligible
  conjunction (measured 54.5× on the repro; N³→N²). Eligible = ≥3 stored
  `Relation` atoms, no rule-application or Hnsw/Fts/Lsh atom, no multi-valued
  `in`-unification, and not a bare `:limit` without `:sort`. Results are
  unchanged: conjunction is commutative under set semantics, the binding-before-
  use pass remains the correctness arbiter (with fallback to written order if a
  reordered body fails to compile), and the pass is the **identity** on any
  stepwise-greedy-consistent written order, so hand-tuned plans stay byte-
  identical. The multi-valued-`in` exclusion is load-bearing — that construct is
  a multiplicity injector (generator vs. filter by position) that would
  otherwise silently change a non-idempotent aggregation (`count`/`sum`/
  `collect`). A residual Cartesian step (a genuinely disconnected conjunction)
  is `log::warn!`-ed and annotated `<op> (cartesian)` in `::explain`.

- **Automatic factorized `count()` rewrite** (opt-in, **default OFF**; spec
  `docs/specs/cardinality-algebra.md`). `count()` over a join streams every
  match (O(#matches)); the benchmark measured 4–342× vs an optimizer that counts
  without enumerating. A normal-form pre-pass (`query/factorize.rs`) rewrites an
  eligible single-clause `count()`-over-positive-join into Yannakakis-style
  per-key counting sub-rules — a bit-identical (exact-i64, `Int`-typed) answer
  computed without materializing the join. It fires only on shapes it can prove
  exact (declining cyclic, non-free-connex, repeated-variable, negated,
  recursive, bitemporal, `count_unique`/mixed-aggregate, and any body with a
  `!=` predicate) and
  accumulates in an internal `int_sum_prod` aggregate that **errors, never
  wraps,** on overflow. Behind a Db kill switch `set_query_factorization(bool)`,
  default OFF this release to soak before any default-on consideration; verified
  by a 400-case differential harness (naive vs factorized, mem + sqlite, exact
  row+type equality). An always-on companion detector surfaces a factorization
  advisory in `::explain` / `log::info!`.

- **Bulk `import_relations` into an index-bearing relation now warns.** The bulk
  path maintains B-tree secondary indexes but not HNSW/FTS/LSH, so imported rows
  silently stay invisible to vector/text search until the index is rebuilt — a
  `log::warn!` now flags it (a warning, not a hard error: consumers legitimately
  import a snapshot then reindex).

- **RocksDB in the PyPI `mnestic` wheel.** `CozoDbPy("rocksdb", path)` failed
  from `pip install mnestic` because the wheel build pinned `features=compact` —
  the binding already forwarded the engine string, so this was purely a build-
  feature gap. Wheels now compile `storage-rocksdb` on all five platform legs
  (feature list moved onto the maturin CLI as a per-leg matrix knob; mac legs
  pin `MACOSX_DEPLOYMENT_TARGET=11.0`), gated by a new `test-wheels` smoke job.
  The sdist stays compact (no rocksdb sources), so the persist engine is
  wheel-only.

- **Python binding: interior-mutable `CozoDbPy`.** `close()` took `&mut self`
  while an in-flight `run_script(&self)` held a shared PyCell borrow, so a
  concurrent `close()` raised "Already borrowed". The handle is now
  `RwLock<Option<DbInstance>>`; every method takes `&self` and reads clone the
  Arc-backed `DbInstance` out of a momentary guard, released before the blocking
  engine call. `run_script` gains an optional `timeout=None` kwarg plus
  `set_default_query_timeout`/`default_query_timeout`.

- **New spec: `docs/specs/cardinality-algebra.md`** — the manual factorized-
  counting authoring patterns (join-tree count DP, star product, `!=` and
  anti-join inclusion-exclusion) with their exactness conditions, the reference
  for shapes the automatic rewrite declines.

## 0.10.1 — 2026-07-06

A small additive release on top of 0.10.0 — two new query primitives (the
antichain/skyline aggregate and interval predicates) plus a correctness fix to
the `bit_and`/`bit_or` meet aggregates. Pure `cozo-core`; no
`cozorocks`/`mnestic-rocks` change.

- **Follow-up review fixes (0.10.0 hardening)**: (1) `bit_and`/`bit_or` meet
  aggregates now report whether the value actually CHANGED — the byte loop
  returned true unconditionally, the same defect family as the 0.10.0
  `and`/`or` inverted-changed-bit fix, so a non-changing fold (e.g.
  `[0xF0] & [0xFF]`) re-entered the semi-naive delta every epoch. (2) The
  bounded-meet divergence cap counts TOTAL changed epochs instead of a
  consecutive streak that reset on quiet epochs. Behaviorally identical
  today: the stratifier poisons every cross-rule edge into or out of an
  aggregated rule except direct self-recursion (in-SCC poisoned edges are
  rejected as unstratifiable — pinned by
  `bounded_meet_relay_recursion_unstratifiable` — and cross-SCC ones are
  forced across a stratum boundary) and exempts aggregated rules from
  magic-set rewriting, so a bounded rule's only in-stratum input is its
  own delta and its changed epochs form a contiguous prefix. The total
  count keeps the guard sound if the isolation is ever relaxed — a
  displacement cycle improving the k-set only every other epoch evades a
  resetting streak forever. (3) `bit_and`/`bit_or` `init_val` documented as
  a lazy identity: the true ⊕-identity (all-ones for `bit_and`, all-zeros
  for `bit_or`) has runtime-determined width, so empty bytes is a seed
  sentinel consumed by `update`'s first-contact branch, not the algebra's
  identity element.

- **Dominance bounded-meet registration — the antichain / skyline aggregate**
  (spec: `docs/specs/antichain-bounded-meet.md`, signed off + implemented
  2026-07-04): `register_bounded_meet_aggr(name, dominates, max_survivors)`
  opens the bounded-meet category (R1's recorded deferred item) to a
  host-registered strict partial order. The head form `name(operand)` keeps,
  per group, the non-dominated set of operands — each survivor its own
  output row — riding `AggrKind::BoundedMeet`, the stratifier permit, and
  the 4096-epoch divergence cap exactly like `min_cost_k`. New
  `DominanceMeetStore` (BNL in-buffer insert: structural-equality dedup,
  reject-if-dominated, multi-removal eviction; survivors kept in memcmp
  order so output is canonical, not arrival-dependent; equality-dedup-only
  delta twin). `max_survivors` is a mandatory resource guard — overflow is
  a loud error, never a silent truncation (an antichain has no canonical
  k-subset). Debug builds probe irreflexivity + asymmetry of the registered
  closure; call-site args are rejected at parse time (the cap lives in the
  registration). Trigger scripts keep rejecting custom aggregates at
  `::set_triggers`. Name reservation now also covers builtin FUNCTION names,
  retrofitted onto `register_custom_aggr` (one token, two semantics — the
  `coalesce` lesson). Rust-embedded-only v1 (host closures do not cross the
  Python/served surfaces; see the spec §5). Pinned by the §6 matrix in
  `cozo-core/tests/antichain_bounded_meet.rs` — Pareto frontier, recursion
  with a cycle, permuted-input confluence, cap overflow, lawless-closure
  probes, registration policy, persistence-without-registration.

- **Interval primitives** (spec: `docs/specs/cozoscript-extensions.md` §3.4 v1):
  `interval_overlaps(a, b)` builtin function and `interval_coalesce(span)`
  aggregate over half-open `[start, end)` list intervals. Deliberately plain
  list utilities decoupled from the vt axis (point-event `Validity` storage is
  unchanged). Touching spans do not overlap but do coalesce
  (`[0,5)` + `[5,10)` = `[0,10)`); empty spans `[x, x)` overlap nothing;
  mixed int/float bounds compare numerically (not by `Num`'s storage order);
  malformed spans (start > end, non-numeric or NaN bounds, non-list operands)
  are loud errors, never silent falses.
  `interval_coalesce` is the spec-mandated rename away from the original
  `coalesce` proposal, which silently collides with the shipped null-coalescing
  builtin / `~` operator. Pinned by `cozo-core/tests/spec_doc_validation.rs`,
  which also pins every validated listing in the companion spec.

## 0.10.0 — 2026-07-04
The release has two pillars, in order of impact:

1. **Bitemporality** — engine-assigned transaction time alongside Cozo's
   valid time. System-versioned (`tt: TxTime`) and fully bitemporal
   (`vld: Validity, tt: TxTime`) relations: a crash-safe monotone commit
   clock stamps every write; reads default to the current belief and
   time-travel with `@ (vt: …, tt: …)` or `:as_of`; existence-checking
   writes target the resolved current belief; `::history` /
   `::history_gc` (persisted floor) / `::evict` (audited hard deletion)
   manage the record's lifecycle; and a measured performance gate keeps
   current-belief reads within ~4–12% of the single-axis baseline.
   "What did we believe at time T about period Y" — in-engine.
   Spec: `docs/specs/bitemporality.md`.
2. **Provenance semirings** — the same recursive rules compute existence,
   cost, confidence, or evidence: `register_custom_aggr` for user-defined
   absorptive combines in recursion; `min_cost_k` bounded-meet aggregates
   returning the k best derivations per answer WITH the evidence chains
   that justify them; annotation persistence (resolved: no format change
   needed); and `:reconcile` — recompute-based belief revision that keeps
   derived annotations consistent under base-fact retraction, composed
   with the tt axis. Spec: `docs/specs/provenance-semirings.md`.

Plus **four upstream CozoDB bugs fixed** along the way: the inverted
changed-bit in `and`/`or` meet aggregates, a panic on negated validity
atoms, wrong answers from prefix-truncated temporal-column joins, and the
braced-`%return` imperative parse panic.

Detailed entries below, pillar by pillar.

### New — transaction-time commit clock (bitemporality step 2; internal, no user surface)
- The engine-assigned transaction-time (tt) allocator for the bitemporality
  work (`docs/specs/bitemporality.md` §5, decisions §13.10): a wall-clock-floored
  strictly monotonic commit counter `tt = max(now_µs, last_tt + 1)` held as an
  `AtomicI64` high-water mark on `Db` (`runtime/tt_clock.rs`), seeded at open
  from `max(persisted mark, wall clock)` and persisted as a system key
  (`[Null, "TT_HWM"]` under `RelationId::SYSTEM`, the `STORAGE_VERSION` idiom)
  **inside the committing transaction** — no crash window between advancing and
  persisting. `SessionTx::commit_tx_with_tt` allocates under a per-`Db`
  critical section so tt order == commit order == visibility order; values
  advanced by transactions that abort are burned, preserving monotonicity.
  Hardened by adversarial review: the HWM put goes through a new
  `StoreTx::put_externally_serialized` (RocksDB override clears the
  pessimistic transaction's begin-snapshot for this one key — otherwise any
  two temporally-overlapping tt commits would make the later one abort with
  `Resource busy`, the 0.8.4 `avgdl` hot-key failure mode; default impl is a
  plain put for sqlite/mem, whose storage-level write locks preclude
  overlapping write transactions). Seeding is monotone (`fetch_max`, so
  re-`initialize` and the step-3 restore re-seed can never regress the
  authority); a malformed persisted mark refuses to open (loud, mirroring the
  version-mismatch bail) instead of silently degrading to wall-clock seeding;
  the commit section recovers from mutex poisoning (sound: a mid-section
  panic only burns a never-committed value); the wall-clock read is
  cfg-guarded for wasm32 like `current_validity`. Nothing in the write path
  calls the clock yet — step 3 (schema opt-in + buffered stamping) routes
  tt-stamped commits through it, and **owes**: the restore/import re-seed
  (`max(persisted, max restored tt, wall clock)` after `restore_backup`) and
  the HWM+data-rows same-tx atomicity test. Pinned by tests: same-µs strict
  monotonicity, backward-clock step, concurrent per-caller monotonicity +
  global uniqueness, restart re-seeding from the persisted mark (sqlite),
  corrupt-mark open refusal, abort-doesn't-persist, mem-backend operation,
  and overlapping-commit non-conflict on RocksDB.
### New — TxTime relations: schema opt-in + write path (bitemporality step 3)
- **`TxTime` column type** (`docs/specs/bitemporality.md` §4): a relation whose
  last key column is `tt: TxTime` is transaction-time-stamped — tt-only
  (`{k, tt: TxTime => v}`, system-versioned) or bitemporal
  (`{k, v: Validity, tt: TxTime => x}`). The engine stamps every write with the
  commit clock's tt at commit; user-supplied tt values are rejected on every
  path (put specs, `:create`-with-rows headers, imports). **Relations declaring
  `TxTime` are unreadable by pre-fork/upstream builds.**
- **Temporal-axis rule enforced at `:create`** — axes are the trailing key
  columns, vt-then-tt, at most one of each; seven malformed shapes are
  `:create`-time errors whose message contains the copy-pasteable corrected
  declaration (deliberately stricter than `Validity`'s shipped query-time-only
  check).
- **Buffered commit-time stamping**: writes to tt-stamped relations buffer on
  the transaction and are stamped + written inside the commit critical section,
  so the whole transaction shares one tt (one belief event) and tt order ==
  commit order. Consequences, all pinned by tests: same-transaction writes are
  **not visible to later reads in the same script**; a key cannot be both
  asserted and retracted in one transaction (unbreakable resolution tie —
  rejected across statements, including tt-only `:put`+`:rm` mixes); double-puts
  of one (key [, vt]) in one transaction collapse last-write-wins; `::remove` of
  a relation with pending tt writes in the same script is rejected.
- **`:rm` on tt-only relations appends a retraction** at commit-tt (never a
  physical delete); values snapshot the key's latest row at statement time;
  `:rm` of a missing key is a no-op; `:delete` of a missing or believed-deleted
  key fails its existence assertion. **Deviations recorded:** on *bitemporal*
  relations `:rm` is rejected in v1 (removal is a valid-time statement — use
  `:put` with vt `"RETRACT"`; the spec-§6 remap is deferred to step 4);
  `:insert`/`:update`/`:ensure`/`:ensure_not` are rejected pending the as-of
  read path (step 4); `:replace` of an existing TxTime relation is rejected
  (destroy-and-recreate would silently drop history); triggers, secondary and
  search indexes, callbacks, and `:returning` are rejected on TxTime relations
  (indexes: step 5). A put-trigger on a *plain* relation may write into a
  TxTime relation (buffers and stamps normally; pinned).
- **Imports**: `import_relations` stamps **one tt per batch** (one belief
  event; spec §13.3), rejects tt columns in payload headers and delete-imports;
  `restore_backup` preserves tt bytes verbatim and **re-seeds the commit
  clock** from the backup's persisted mark; `import_from_backup` is rejected
  for TxTime relations (its rows would carry a foreign clock's tts — restore
  the full store or re-ingest). Export→import therefore does not round-trip
  TxTime relations; use backup/restore.
- **Interim read behavior**: bare scans work (all versions, newest tt first —
  the tt column decodes as a Validity value; use `:order` for chronological
  output); any `@` as-of read on a TxTime relation fails with a distinct
  "lands in step 4" error, so vt semantics never silently apply to the tt axis.
- Closes step 2's owed items: the restore re-seed and the HWM+rows same-tx
  atomicity test (an aborted transaction leaves neither rows nor a persisted
  mark). 24 txtime/tt_clock tests; hardened against a three-lens adversarial
  review (cross-statement conflict detection, `::remove`-with-pending-writes
  orphan bytes, believed-deleted `:delete` consistency were review catches).

### New — system-versioned relations complete: tt-only reads (bitemporality step 4a)
- **The labeled temporal selector** `@ (vt: …)` / `@ (tt: …)` / order-free
  `@ (vt: …, tt: …)` parses on every relation-access form; bare `@ E` still
  means valid time, everywhere, forever. tt tokens: `"NOW"`/`"END"` =
  end-of-tt-time (current belief — deliberately not the wall clock), numeric
  µs, ISO-8601 (bare dates now accepted as midnight UTC — on the vt axis too;
  strict RFC3339 previously rejected the docs' own `@ "2026-01-01"` examples).
- **tt-only relations are now fully readable**: the default read is the
  CURRENT STATE (one seek per key; believed-deleted keys absent) — replacing
  step 3's all-versions interim scan and completing the §4 migration
  invariant: adding `tt: TxTime` to a relation changes no existing query's
  results. `@ (tt: T)` reads the state as of any past commit time. Rides the
  existing single-axis skip-scan; fixed-rule inputs resolve the same way.
  (Bitemporal relations gained their reads in step 4b below — migrating vt
  relations to vt+tt is now supported.)
- **Fixed: negation against versioned scans panicked** (`unreachable!()` in
  `NegJoin`) — with the current-state default this would have made every
  `not *audit{…}` against a tt-only relation a crash that poisons the Db
  handle; `StoredWithValidityRA` gained `neg_join` (skip-scan mirror of the
  stored one). This also fixes the **pre-existing upstream panic** on negated
  vt atoms with `@` selectors (`not *rel{k @ 'NOW'}`).
- Also: nullable `Validity` is rejected when `TxTime` is declared (the 4b
  resolution has no semantics for a null vt); `choose_index`'s validity flag
  is honest for tt-stamped reads (inert until step 5 legalizes indexes on tt
  relations); a projected tt column currently renders as a `[ts, flag]` pair —
  timestamp-only rendering arrives with `::history` (step 5).

### New — bitemporal reads complete: the two-level (vt, tt) resolution (bitemporality step 4b)
- **Bitemporal relations are now fully readable.** The §3 resolution algorithm
  is live: per key, vt-groups are walked newest-first from the selected valid
  time, each group resolved to its greatest `tt ≤ T` belief **across both
  is_assert runs** (a later-recorded cessation at the same vt is never
  shadowed by the assert run); assertions answer, retractions mean
  believed-deleted (no shine-through), empty-at-T groups fall through; equal
  `(vt, tt)` ties resolve to the assertion. All four §4 selector forms work:
  bare scan = every vt record at current belief (retract rows included — the
  migration invariant: a vt relation's results are unchanged by adding
  `tt: TxTime`, pinned comparatively); `@ V` = the belief now about V;
  `@ (tt: T)` = the whole relation as it stood at T; `@ (vt: V, tt: T)` = the
  full quadrant. Implemented as a probe-driven scan (`data/bitemporal.rs`)
  with a generic default over every backend; per-backend seek-loop overrides
  are step-6 work (measured ~5x a plain scan on sqlite for correction-heavy
  data — acceptable until then).
- **`:as_of <t>`** — one query option pinning the default transaction time for
  every tt-stamped relation atom in the block that lacks an explicit
  selector (explicit wins; plain/vt relations untouched; using it in a query
  that references no tt-stamped relation is an error). The spec's #1 use case:
  re-run a report exactly as it would have answered at T.
- **Fixed: joins binding temporal columns silently truncated resolution** —
  a prefix join whose join columns reached into the trailing temporal key
  columns clamped the scan to one version: superseded/ceased values were
  resurrected on sqlite and mem panicked (`BTreeMap::range` inversion).
  Dispatch now falls back to a materialized join over the resolved scan
  whenever the join prefix leaves the plain key columns — **including the
  pre-existing upstream variant on vt-only relations** (`@`-selected joins
  binding the Validity column had the same wrong answers/panic since before
  the fork). Defensively, the bitemporal probe treats out-of-range bounds as
  exhausted. Pinned on mem and sqlite.
- Recorded deferrals: the unquoted-date parse lint (no warning channel in the
  engine yet) and the §6 write ops owed by step 3 (`:insert`/`:update`/
  `:ensure`/`:ensure_not`/bitemporal `:rm` remap) move to **step 4c**, now
  unblocked by the read path; error messages updated to say so.

### New — existence-checking writes on TxTime relations (bitemporality step 4c)
- The §6 write ops owed by step 3 are live, all evaluated against the
  **resolved current belief** ((vt=NOW, tt=current) on bitemporal relations):
  `:insert` (tt-only: current-belief absence — re-inserting a believed-deleted
  key is legal; **bitemporal: no records at any valid time** — a NOW-only gate
  would let an "insert" silently rewrite past or future vt-groups; duplicate
  keys within one statement rejected); `:update` (merges provided value
  columns over the current belief; the correction lands in that belief's own
  vt-group; binding the vt column is rejected — use `:put` to correct a
  specific version); `:ensure`/`:ensure_not` (assertions about the current
  belief; binding vt or tt is rejected — a silently retargeted assertion is
  worse than none; a key rewritten by the same transaction is an ambiguous
  target and errors; pending writes/removals count as existing for
  `:ensure_not`); and the **bitemporal `:rm {k, vt}` remap** — a cessation:
  buffers a vt-retraction with values copied from the belief at that valid
  time (no belief → no-op; `:delete` asserts one exists). One belief event
  per transaction throughout: writes and existence-checks of one key cannot
  mix in one transaction.
- `:replace` on TxTime relations stays rejected (destroy-and-recreate would
  drop history); triggers/indexes/callbacks remain step-5 work.

### New — bitemporal system operations (bitemporality step 5)
- **`::history rel [[k]…] [limit] [offset]`** — the introspection surface: every
  (vt, tt) record of the given keys, raw. Columns `keys…, vt_ts, op, tt,
  values…` (`op` ∈ assert/retract; `vt_ts` absent on tt-only relations; both
  timestamps as integer µs); ordering key-asc, vt-desc, tt-desc. Errors on
  non-TxTime relations.
- **`::history_gc rel <cutoff-tt>`** — drops superseded records below the
  cutoff while preserving, per (key, vt-group), exactly the record the
  resolution would pick at tt = cutoff — so as-of reads at or above the
  cutoff are unchanged. Persists a per-relation **gc floor**: an as-of read
  below it errors instead of silently returning a post-hoc reconstruction as
  if it were the historical belief. Read-only-guarded. *(v1 runs in one
  transaction; chunked online gc is deferred until real store sizes pull it.)*
- **`::evict rel [[k]…] [unredacted]`** — hard-deletes every record of the
  given keys (the one deliberate break of append-only, for GDPR), writing an
  audit row (relation, key marker, eviction tt, rows deleted) to the reserved
  `mnestic_evict_audit` relation **in the same transaction**. The key marker
  is a **salted hash** by default — storing the key itself would re-enshrine
  the PII the eviction removes; `unredacted` opts out. Read-only-guarded.
- Recorded deviation: **B-tree index legalization on TxTime relations is
  deferred** (spec §10 step 5 listed it) — statement-time index maintenance is
  structurally incompatible with buffered commit-time stamping, and there are
  zero consumers; the rejection message now says so without a step number.
- Adversarial-review hardening (all empirically confirmed before fixing):
  `::evict`/`::history_gc` bail when the same transaction holds pending tt
  writes for the target relation (they'd be stamped after the deletes and
  resurrect the evicted keys); imperative-only `{::evict}`/`{::history_gc}`
  programs now get a write transaction + per-relation locks (previously an
  error on RocksDB, an unlocked mutation elsewhere); all three ops enforce
  access levels (history ≥ read_only, gc/evict ≥ normal); the
  `mnestic_evict_audit` name is enforced as reserved (a pre-existing relation
  with a divergent schema, indices, or triggers is rejected — raw audit puts
  would corrupt/diverge it); duplicate keys in one `::evict` no longer
  overwrite the audit row with `rows_deleted = 0`; `::history`/`::evict` keys
  coerce through the column types (a mistyped key errors instead of silently
  matching nothing); `::history_gc` reports the *effective* floor, refuses
  future cutoffs, and no longer raises the floor on a no-op run (nothing
  deleted ⇒ every read below the cutoff is still exact — and the floor is
  irreversible); its keeper tie-break now reads the vt flag on bitemporal
  relations (the tt flag byte is reserved-0 there) and bails on a corrupt vt
  column instead of silently merging adjacent groups; `::history` output is
  key-ascending, rejects header collisions with user columns named
  `op`/`tt`/`vt_ts`, and its limit/offset are strict `pos_int` tokens (`2 -1`
  no longer silently parses as the single limit `2 - 1`); the burned audit tt
  is covered by the persisted clock HWM (evict transactions commit through
  the tt path).

### Perf — temporal-read budget: pinned-cursor bitemporal scans + the bench gate (bitemporality step 6)
- **`benches/time_travel.rs` rewritten** from the nightly-only `#![feature(test)]`
  relic into a stable criterion bench (registered `harness = false`;
  `autobenches = false` keeps the remaining nightly relics pokec/wiki_pagerank
  from breaking a bare `cargo bench`). Matrix per §9: versions-per-key
  (1/10/100) × corrections-depth (0/2), point reads + full-scan aggregation +
  an as-of-past-tt read, against the named baseline "the identical workload on
  a vt-only relation at `@ 'NOW'`", plus tt-only parity and a plain
  non-temporal reference. Setup sanity-asserts the gate cells answer
  identically. `MNESTIC_BACKEND=mem|rocksdb` selects the backend.
- **The generic probe default measured 4–8× the baseline on scans** (a fresh
  `range_scan` per probe: statement prepare / iterator construction
  dominated). Three step-6 changes brought it inside or near the §9 envelope:
  - **per-backend pinned-cursor overrides** of `range_bitemporal_scan_tuple`
    (sqlite: one prepared statement, reset+rebind per seek; rocksdb: one
    pinned iterator) driven through a shared `HybridProbe` — cache-hit →
    one speculative sequential `step()` → real seek, with a `far` hint from
    the walk so positional skips (past a whole key/group) seek directly;
  - **byte-spliced probe bounds** in `BitemporalIter` (a `Validity` key
    component is exactly 10 bytes) instead of tuple re-encoding, and landings
    decode only the two temporal axes — the full tuple is decoded only for
    emitted rows;
  - **landing reuse**: a landing that already answers the next (monotone)
    bound is reused without touching the backend.
- **Measured (medians, 1000 keys; sqlite / rocksdb; end-to-end `run_script`
  incl. parse — the same basis as the baseline and the AeonG envelope; the
  storage-layer-only delta is proportionally larger)** — point reads at
  (vt: NOW, current belief), the §10 fast-path-parity gate: **+3.8–8.8% /
  +8.2–11.5%** vs the vt-only baseline (≤ ~10% ✓). tt-only current reads:
  at-or-below baseline on both backends (parity ✓). Non-temporal relations:
  untouched dispatch (zero by construction). Full scans: v1 **beats the
  baseline ~2×** on both backends (the sequential walk out-runs the skip
  scan's per-key seeks); deeper version counts run over — c0 +21–53%, c2 up
  to ~2× — a **recorded deviation**: the two-level walk has a structural
  floor of two backend probes per key (assert + retract run) where the
  single-axis scan needs one, and corrections are physical rows the vt-only
  baseline cannot even represent. Revisit only if a real scan-heavy workload
  on deep-version relations shows up.

### Fixed — `::history` output order now matches spec §7 (step-5 follow-up)
- Rows were emitted in physical scan order, which interleaves a vt-group's
  assert and retract RUNS — a belief timeline read top-to-bottom misordered
  cessations against corrections (surfaced by the R3 review). Output is now
  key-asc, vt-desc, tt-desc as §7 documents.

### New — custom aggregate registration (provenance semirings R0b)
- **`Db::register_custom_aggr(name, is_meet, factory)` / `unregister_custom_aggr`**
  (+ `DbInstance` dispatchers): register a user-supplied ⊕ operator
  (`MeetAggrObj`, re-exported with `NormalAggrObj`/`RegisteredAggr`) usable in
  rule heads by name — the registration slot of the provenance-semirings plan
  (`docs/specs/provenance-semirings.md` §5 R0b). With `is_meet = true` the
  aggregate is admitted into **recursive rules**, riding the existing
  stratifier guard and `changed`-bit saturation with zero stratifier change;
  the ⊕ must then be an absorptive semilattice operation (the registrant's
  obligation; a **debug-build probe** in the meet path re-applies operands on
  custom aggregates and panics on observed non-idempotence). Outside recursion
  a custom aggregate runs through a derived normal-path adapter (state = 0̄,
  set = ⊕). Registry is in-memory and `Db`-scoped (persistence is R2); builtin
  names are reserved; duplicates error (unregister to replace — already-parsed
  programs keep their factory); names must be lowercase identifiers; custom
  aggregates take no arguments in R0; ⊗ stays ordinary rule-body arithmetic.
  Factories and operators must not panic (no `catch_unwind` in the engine) and
  factories must be cheap (called O(rules × epochs) per query).
- **Custom aggregates are rejected in trigger scripts** at `::set_triggers`
  time (a trigger is persisted CozoScript re-parsed on every write; a fresh
  `Db` open would lack the registration — unsupported until R2).
- **Breaking (fork-internal API):** `parse::parse_script` gains a
  `custom_aggrs` parameter.

### New — bounded-meet aggregates: `min_cost_k` top-k proofs (provenance semirings R1)
- **A third aggregate category, `AggrKind::BoundedMeet`** — the genuinely-new
  engine work of the semirings feature (spec §6/§9.4): a recursive aggregate
  that keeps **up to k rows per group**, so a query returns the k best whole
  derivations for each answer instead of one. Rows flow through recursion as
  ordinary tuples (⊗ stays rule-body arithmetic, exactly like `min_cost`),
  while the ENGINE owns truncation at every fixpoint step: the new
  `BoundedMeetStore` insert-sorts each candidate under the aggregate's total
  order, deduplicates on `Ordering::Equal` (the `○=` equivalence), and
  truncates to k. NOT the meet path — displacement means rows can leave the
  store, which the idempotent-semilattice assumptions of `Meet` never allow.
- **Shipped instance: `min_cost_k([payload, cost], k)`** — the k lowest-cost
  packs per group, one output row each, cost-ordered (ties break on the whole
  pack; exact duplicates collapse). K-shortest-paths is the direct idiom:
  the `min_cost` recursion with `min_cost_k(pack, k)` in the head. The
  finance/audit shape: "the k most-likely paths plus the exact evidence
  chains that justify them".
- **Convergence guard**: the changed-bit is only a saturation check for
  non-idempotent tags, so the evaluator bails after 4096 CONSECUTIVE epochs
  in which some bounded k-set changed — catching cost-decreasing cycles
  loudly instead of hanging (review must-fix: an earlier stratum-wide cap
  falsely killed converged bounded rules co-stratified with unrelated long
  recursions; the consecutive-change counter caps only live divergence).
  Known limit: a legitimate bounded recursion deeper than 4096 epochs also
  trips the cap (the error says so).
- Semantics documented: **Scallop-style approximate top-k** — upstream
  truncation prunes derivations, and candidates already consumed by earlier
  epochs are not retracted; the k-set at fixpoint = the k best candidates
  ever surfaced. Cost-order of the k rows is guaranteed only when the
  bounded aggregate is the entry head (downstream rules re-sort into value
  order). NaN costs are admitted and deterministically rank worst.
- v1 restrictions (validated with a loud error): the bounded aggregate must
  be the single aggregated column, in the last head position; mutual
  recursion between bounded rules stays unstratifiable; custom registration
  of bounded-meet operators is deferred (the R0b registry still only takes
  meet/normal aggregates).
- Adversarially reviewed: 16-scenario probe battery (relay displacement,
  DAG-exactness vs brute force, zero-cost cycles converge, equal-cost
  lexicographic divergence hits the cap, stratification shapes, `::explain`,
  `:limit`/`:order` post-application) — all sound after the must-fix.

### Resolved — annotation persistence needs no storage-format change (provenance semirings R2)
- The spec anticipated persisting semiring tags via a row-format change. The
  tags-as-columns architecture (R0/R1) made that unnecessary: annotation
  values are ordinary `DataValue`s, so **`:put` of an annotated query output
  already persists them** in the existing memcomparable row format — the R2
  acceptance criterion ("an annotated derivation is materialized and
  queryable without recompute") holds by construction. Pinned by
  `semiring_tags_persist_in_rows` across a real reopen:
  - meet-annotated derivations (`min_cost` packs) round-trip;
  - bounded-meet outputs materialize as k rows per group (pack in the key);
  - **composition with the tt axis**: materializing an annotated derivation
    into a `TxTime` relation yields *annotated belief history* — `::history`
    shows each materialization with its engine-stamped tt, and an as-of read
    returns the annotation as believed at that time ("what did we believe,
    and why, as of T" — the persistence half of the R3 story);
  - custom-aggregate outputs stay readable after reopen with NO
    re-registration; re-computing without the registration errors loudly.
- Recorded decisions: a hidden per-row tag slot (Scallop-style) is overbuild
  — no consumer, contradicts tags-as-columns; custom aggregates in trigger
  scripts stay rejected **permanently** (factories are process-scoped Rust
  closures and cannot persist — the doc comment no longer promises R2).

### New — `:reconcile`: recompute-based belief revision (provenance semirings R3)
- **`:reconcile rel {…}`** — declare a query output to BE a TxTime relation's
  new complete current belief. The engine diffs the output against the
  resolved current belief and records, as ONE belief event at commit-tt:
  assertions for new/changed keys; retractions (tt-only) or vt-cessations
  with values copied (bitemporal) for currently-believed keys absent from
  the output. Unchanged keys record nothing — an identical re-reconcile is
  a true no-op (no tt burned, no history bloat). This is the R3
  truth-maintenance step in its honest recompute form: retract or append
  base facts, re-derive, `:reconcile` the derived (annotated) relation —
  derived annotations stay consistent with the revised base, and
  `::history` + as-of reads answer **"what did we believe, and why, as of
  T"** across the revision (pinned end-to-end with a `min_cost_k`-annotated
  path relation surviving a base-edge retraction). **Truth maintenance is
  user-driven**: no automatic base→derived propagation; incremental
  (DRed/counting) maintenance is recorded future work.
- **The declaration is protected transaction-wide** (review must-fix,
  empirically probed): a reconciled relation admits no other write in the
  same transaction, before or after the reconcile — including cases where
  an idempotent reconcile buffers no rows and would otherwise leave no
  pending trace (`{reconcile} {rm}` would silently empty the relation the
  reconcile just declared). Witnessed by a transaction-scoped
  reconciled-relations set, not the pending-write buffer.
- Documented contracts: TxTime relations only (plain relations keep
  `:replace`); the revision is invisible to later reads in the same script
  (§5 one-belief-event); duplicate keys with conflicting values in one
  output error; bitemporal inputs must carry assert-flagged, explicit vt
  timestamps (`'NOW'` mints a fresh group per run); value columns with
  non-constant defaults defeat idempotence if omitted; cost is
  O(relation) per call.

### Fixed — `and`/`or` meet aggregates reported an inverted changed-bit (upstream bug)
- `MeetAggrAnd`/`MeetAggrOr::update` returned `true` when the value was
  **stable** and `false` when it **changed** — so in recursive rules a real
  change never propagated through the semi-naive delta (wrong results) and
  stable values were re-enqueued. Found by the R0b adversarial review while
  auditing the new idempotence probe; fixed to report change, pinned by a
  unit test.

### Fixed — `%return { <query> }` panicked in imperative scripts (upstream bug)
- The match arm expected `query_script_inner` where the grammar delivers
  `imperative_clause`; any braced clause in `%return` hit `unreachable!()`.


## 0.9.0 — 2026-06-28

Adds the **read-only Cypher query surface** (the headline feature) and bundles
the corrupt-database tooling that was banked as 0.8.6 but never published
(0.8.5 → 0.9.0 ships both; there is no separate 0.8.6 crates.io artifact).

### New — read-only Cypher query surface (alpha, feature `cypher`, off by default)
- Translate a subset of **openCypher** to CozoScript so the engine can be
  evaluated and adopted without first learning Datalog. Datalog stays the native,
  full-power language; this is a **read-only** on-ramp (no write clauses). New API:
  `DbInstance::run_cypher` / `cypher_to_script` (+ Python `run_cypher`), driven by
  a caller-supplied `CypherGraphSchema` / `NodeMap` / `EdgeMap` mapping the
  property-graph model onto stored relations — supporting both the
  relation-per-label and the shared-relation-with-discriminator conventions
  (the latter matches MindGraph's reified `node`/`edge` model).
- v1 subset: `MATCH` (fixed-length, directed, labels, types, inline property
  maps), `WHERE` (comparisons, `AND`/`OR`/`NOT`, `IN`, `IS NULL`, `STARTS`/`ENDS
  WITH`, `CONTAINS`), `RETURN` (`DISTINCT`, aliases, aggregates
  `count`/`sum`/`avg`/`min`/`max`/`collect`), `ORDER BY` / `SKIP` / `LIMIT`.
  Literals pass as params and every interpolated identifier is validated. True
  bag semantics (`count(*)`/`LIMIT` match openCypher), **null-aware `WHERE`**
  (a null operand drops the row instead of aborting the query), and per-`MATCH`
  edge-isomorphism. Module `cozo-core/src/cypher/`; design + scope in
  `docs/specs/cypher-read.md`; hardened against a multi-agent adversarial review.
  Off by default — enable the
  `cypher` feature (the published PyPI wheel ships without it for now; build with
  `--features cypher` to get the Python `run_cypher`). Deferred with explicit
  errors: undirected relationships, the
  schema `filter` field, variable-length paths, `OPTIONAL MATCH`, `WITH`. Known
  divergence: `sum` over an integer column returns a float (engine accumulator is
  f64).

### Fixed — `cozo-bin` token-table bearer auth ignored on query-string URLs
- The server's `authorize` evaluated `Authorization: Bearer` against the token
  table only in the `uri().query() == None` branch, so any endpoint that takes
  query params (`/transact?write=true`, `/rules/name?arity=2`) rejected valid
  bearer tokens. Bearer auth is now evaluated independently of the query string
  (a `?auth=<secret>` credential still takes precedence, then bearer falls
  through regardless of other query params). CORS also now allows the
  `Authorization` header so browser bearer clients pass preflight.

### Fixed — `cozo-bin` had no default feature, failed to build bare
- `cargo build -p cozo-bin` (no features) failed to resolve `rayon` — cozo-core
  uses rayon unconditionally on non-wasm, but it is pulled in only via the
  `graph-algo` feature, which `cozo-bin` did not enable by default — and any
  binary it did produce had no storage backend. `cozo-bin` now defaults to the
  `compact` combo (sqlite + requests + graph-algo): a runnable server/REPL out
  of the box. Opt into rocksdb explicitly.

### Fixed — `::index create` no longer panics on corrupt tuples
- Index population extracted columns by position with no bounds check: one
  truncated stored tuple (e.g. from an interrupted write) panicked the whole
  build — and since applications may (re)create indexes while initializing a
  database, one bad row made the database unopenable (observed in production
  2026-06-12). Corrupt tuples are now skipped with a loud error naming the
  relation, the index, and the arity mismatch, plus a build-level summary
  ("N corrupt tuple(s) skipped — the base relation needs repair").

### New — `::repair_corrupt <relation>`: surgically delete truncated tuples
- Tuples whose stored arity is shorter than the schema (truncated value bytes
  from interrupted writes) are deleted by their intact store keys; returns the
  removed count. Gives applications a surgical alternative to dropping a
  database that fails integrity checks — the motivating incident (2026-06-12)
  saw an application-level "repair" delete a production database over 15 bad
  rows. Pinned by `tests/fork_regressions.rs`.

## 0.8.5 — 2026-06-12

### Changed — flat in-RAM parallel HNSW bulk build (`::hnsw create`)
- `::hnsw create` now constructs the graph in flat, integer-indexed memory
  (one contiguous vector slab + per-node adjacency arrays, the
  hnswlib/pgvector/Lucene layout) instead of the temp-store BTreeMap of
  encoded tuples, and inserts in parallel with per-node locks. A profile of
  the old build showed >50% of CPU in tuple encode/decode, `CompoundKey`
  hashing and allocator traffic — all gone. The finished graph is serialised
  into the index relation's existing tuple format in one pass: the on-disk
  layout, the search path, incremental maintenance (`hnsw_put`/`hnsw_remove`),
  and the non-blocking Phase A–D build/reconcile orchestration are unchanged.
- `MNESTIC_INDEX_BUILD_THREADS` controls worker count (unset/0 = all cores;
  1 = serial insertion in scan order, the old behaviour). Parallel insertion
  makes the built graph non-deterministic across runs (link sets vary with
  interleaving, as in hnswlib/pgvector); recall agreement is guarded by
  `tests/hnsw_build.rs::parallel_build_recall_agreement`.
- Two parallel-only divergences from the serial insertion algorithm, both
  required for lock-safety: neighbour-overflow shrinking never extends
  candidates (would need two node locks at once), and a node's own link-list
  write merges with concurrently-arrived backlinks instead of replacing them
  (replacement severed edges and, on chain-shaped data, broke connectivity).

### Changed — plain-snapshot read path for read-only scripts (RocksDB)
- Read-only scripts no longer open a pessimistic transaction. They read the
  base DB through a plain snapshot (`SnapshotReadBridge` in `mnestic-rocks`
  0.1.9): the same consistent view as before — the old read path also pinned
  one snapshot — but with no lock-manager bookkeeping and no transaction
  write-batch overlay consulted on every read. This is the standard MVCC
  read pattern (TiKV, CockroachDB). Writing scripts keep the pessimistic
  transaction unchanged. Isolation semantics are pinned by
  `tests/snapshot_reads.rs` (uncommitted writes invisible, read transactions
  keep their snapshot view across concurrent commits).
- Measured (RocksDB, immutable scripts, 50k rows): keyed point read p50
  **28.5 → 23.9 µs** (−16%), p99 −19%; 20-row prefix scan p50 **46.0 →
  41.5 µs**. Retrieval-scale queries (40–150 ms) on a block-cache-resident
  corpus showed no measurable change, as expected — per-script transaction
  overhead is µs-scale. Parse/compile (~20 µs) now dominates point reads,
  which is the stored-queries → plan-cache item's territory.
- A write attempted through a read-only transaction now errors explicitly
  instead of silently succeeding inside a transaction that had no business
  existing. (No in-tree path did this; the error guards against future ones.)

### Changed — batched HNSW neighbour reads on the search path
- `hnsw_search_level` fetches all unvisited neighbours' vectors per expansion
  step through one `StoreTx::multi_get` — a true RocksDB `MultiGet` (shared
  bloom-filter probes, batched block reads) on the snapshot read path —
  instead of one serial point get per neighbour (`VectorCache::ensure_key`).
  Other backends fall back to a serial loop via the trait default. Neutral on
  a block-cache-resident corpus (fused p50 unchanged); the win case is
  cold-cache / larger-than-RAM data, where serial point gets pay one block
  read each.

### Changed — FTS bulk build (`::fts create`)
- The populate loop no longer runs a del pass per row: the index relation is
  freshly created and empty, so the old code tokenised every document a
  second time to delete postings that could not exist.
- Tokenisation + posting-row encoding now fan out across worker threads
  (same `MNESTIC_INDEX_BUILD_THREADS` control); the row format is unchanged.
- Corpus doc-stats (`avgdl`) are counted exactly during the build and seeded
  directly, replacing the post-build full index scan.

### Fixed — `::describe` was unreachable upstream; now parses and is read-only-guarded
- Upstream defines `describe_relation_op` in the grammar and implements
  `SysOp::DescribeRelation`, but never wired the rule into the `sys_script`
  alternations — `::describe rel 'note'` always failed to parse. The op is
  now reachable (top-level and inside imperative blocks).
- `::describe` writes relation metadata; it was also the only mutating sys op
  without a read-only guard. It now rejects `ScriptMutability::Immutable`
  with a clear error, like its siblings, instead of falling through to the
  storage layer. Pinned by `tests/fork_regressions.rs`.

### Tests — bulk-build coverage from the post-ship bug-hunt audit
- The audit (three independent reviews of the flat HNSW build, the snapshot
  read path/FFI bridge, and the FTS bulk build) found no correctness bug; it
  found untested live paths, now covered: HNSW flat build over a
  **list-of-vectors column** (`[<F32; N>]`, the `sub_idx` branch), an
  **F64 + Cosine** flat-build recall guard, and bulk-vs-incremental FTS
  doc-stats score equality on a **multi-column-PK** relation.
- Documented in the `hnsw_build.rs` module header: the flat build omits
  pruned edges where the incremental path writes tombstoned rows —
  indistinguishable to search (`include_deleted=false`); the degree counter
  it feeds was already approximate upstream.

## 0.8.4 — 2026-06-10

Fifth fork release: a defect fix for 0.8.3's concurrent-write regression plus
the per-leg fusion detail that powers MindGraph's "why retrieved" surface.

### New — per-leg retrieval detail: `detailed` on RRF and `HybridSearch`
- `ReciprocalRankFusion(..., detailed: true)` switches the output from
  `[item, fused_score]` to the long-format
  `[item, fused_score, list_id, leg_rank, leg_score]` — one row per
  *(item, contributing list)*. `leg_rank` is the 1-based within-list rank the
  fusion actually used (after best-score dedup); `leg_score` is that
  deduplicated raw score; lists an item did not appear in contribute no row.
  `detailed` must be a constant boolean (output arity depends on it). This is
  the mechanism behind a consumer's "why was this retrieved" surface: the rows
  reconstruct the fused score exactly (`Σ 1/(k + leg_rank)`).
- `HybridSearch::detailed: bool` plumbs it through the one-call helper. Without
  MMR the head is `[id, score, list_id, leg_rank, leg_score]` and the row limit
  widens to `limit × leg-count` so the top `limit` items are always fully
  covered; with MMR the per-leg detail is joined onto MMR's selection and the
  head is `[id, rank, score, list_id, leg_rank, leg_score]`.
- Python binding: pass `detailed: True` in the `hybrid_search` dict.

### Fixed — concurrency regression in the 0.8.3 doc-stats counter
- 0.8.3's durable `avgdl` counter was one shared storage key per FTS index,
  read (without a lock) and rewritten inside **every** document transaction.
  Under RocksDB pessimistic transactions this made all concurrent writers to
  an FTS-indexed relation conflict on a single row lock (held until commit),
  and the unlocked read-modify-write also lost updates, silently drifting the
  counter. Concurrent ingest produced `Resource busy`-class storage errors.
- The counter is now **process-cached and scan-seeded**: one deduplicated
  full scan per index per process (the path 0.8.3 already used for legacy
  indices), maintained incrementally in memory on every put/delete, with no
  shared storage key in the hot path. Per-query `avgdl` stays O(1); the
  pinned behaviours (deletes net correctly, scores identical across reopen,
  BM25 denominator) are unchanged and covered by `tests/fts_avgdl.rs`.
  Index rebuilds reseed the cache and delete any legacy 0.8.3 counter key.
- Deltas from rolled-back transactions are not undone; the drift is
  negligible for a smoothing denominator and clears on restart or rebuild.

### Fixed
- `log::error` import in `jlines.rs` is now gated behind the `requests`
  feature (was an unused-import warning under minimal feature sets).

## 0.8.3 — 2026-05-31

Fourth fork release. Two agentic-memory wedge features land together and are
**validated end-to-end** on the `mnestic-benchmarks` hybrid suite (2026-05-31,
SQLite-backed wheel, vs SQLite/DuckDB/LanceDB/Kuzu): **native 3-way fused recall**
(Bet 1a) and **BM25-correct FTS with O(1) `avgdl`** (Bet 1b). All 169 inherited
lib tests + feature suites pass; `cargo clippy -p mnestic -- -D warnings` is clean.

> **Heads-up — the FTS default scorer changed.** The default `::fts` score kind
> moves from `tf_idf` to Okapi `bm25` (a behaviour change). `tf` and `tf_idf`
> stay selectable for byte-identical upstream scoring.

**Measured (2026-05-31):**
- **BM25 + O(1) `avgdl`:** fused recall **0.75 → 0.954** (parity with DuckDB
  0.957 / SQLite 1.0); decomposed-path p50 **927 → 175 ms** and the cold p99 tail
  **2,900 → 258 ms**. (The tail was the per-query `avgdl` scan, *not* cold HNSW as
  first assumed — the vector leg even got faster cold→warm, 117 → 23 ms, unchanged.)
- **Native 3-way:** the one fused call runs vector+FTS+graph at **41.55 ms p50**
  (recall 0.873) — **~4× faster** than the 175 ms hand-decomposed path, fusing a
  signal (graph) no other engine here has (LanceDB native is 2-way only: recall
  0.456). The one-call advantage reappeared exactly as predicted once the `avgdl`
  fix removed the FTS scan that had masked it.

### New — native 3-way fused recall: typed `GraphLeg` on `HybridSearch`
- `HybridSearch::graph_legs: Vec<GraphLeg>` (new `GraphLeg` type, re-exported from
  the crate root). Each leg expands from a set of `seeds` over a stored edge
  relation up to `max_hops`, scores every reached node by its **minimum hop
  distance** (closer ⇒ higher rank), and contributes that ranked list to the
  *same* Reciprocal Rank Fusion as the vector/keyword legs — one call, one
  transaction, no hand-written recursion.
- Why a new type rather than the existing `extra_lists`: an `extra_lists` entry is
  a *single* spliced rule body, which cannot express the recursive shortest-path
  rule that bounded-hop proximity needs. `GraphLeg` generates that rule — a seed
  relation, a hop-1 base rule, and a `min(dist)` recursive rule gated at
  `max_hops` — for you. Supports `undirected` traversal (also follows edges in
  reverse) and multiple seeds (unioned).
- **Injection-safe.** Seed values are passed as query **params** (`$hg{i}_seed{j}`),
  never string-interpolated; the label, edge relation, and column names are
  validated as bare identifiers, and empty seeds / `max_hops == 0` are rejected.
  The generated script remains inspectable via `hybrid_search_script`.
- `runtime/hybrid.rs`; guarded by `tests/hybrid_graph_leg.rs` (recall a neighbour
  the fixed legs miss, closer-outranks-farther via `min(dist)`, hop bound,
  undirected reverse edges, multi-seed union, script-is-recursive-and-parametrised,
  input validation). Backward compatible: an empty `graph_legs` generates the exact
  prior script.

### Added — read-path latency baseline (groundwork for a future plan/stored-query cache)
- `benches/read_path.rs` (criterion) times `parse_only` (parse + compile-to-AST)
  vs `full_run` (end-to-end `run_script`) for a point read and a multi-rule
  retrieval query on SQLite, to size the parse/compile fraction a compiled-plan
  cache could eliminate before any cache is built (the fork's baseline-first
  rule). **Finding:** parse/compile is a roughly *fixed* ~20–85 µs cost — ≈39% of
  a 55.7 µs point read but only ≈1.1% of a 7.68 ms multi-rule retrieval query — so
  a plan cache helps cheap point reads but is noise for the retrieval workload,
  where execution (and, on RocksDB, the pessimistic txn) dominates. That makes
  **Bet 1a (one fused call instead of three `run_script`s) the read-path latency
  fix that matters**, not the plan cache. A real plan cache must also clear two
  structural blockers: parse-time param inlining, and the lack of a reusable-plan
  execute entry point.

### FTS — Okapi BM25 scoring + summed disjunction + O(1) `avgdl`

The recall lever the hybrid-retrieval benchmark localized the entire fused-recall
gap to (FTS recall-agreement 0.72 vs vector 0.99 / graph 1.00).

- **New default score kind `bm25`** for `::fts`/`~rel:idx{… | score_kind: 'bm25'}`.
  Implements `idf · tf·(k1+1) / (tf + k1·(1 − b + b·|D|/avgdl))`: term-frequency
  **saturation** (`k1`, default 1.2) and **document-length normalization** (`b`,
  default 0.75, range `[0,1]`), both tunable as query params. Replaces upstream's
  raw `tf · idf`, which had neither — long documents and high raw term counts
  dominated unfairly. Two upstream defects fixed:
  - *No length normalization.* The per-document token length was **already stored**
    on every posting (`vals[3]`) but **discarded** at search time; it is now read
    (`LiteralStats::doc_len`) and used. Average document length (`avgdl`) is an
    **O(1) read** of a durable per-index doc-stats counter (see below).
  - *Disjunction did not sum.* An `a OR b` query took the **max** of per-term scores,
    so a document matching both terms could tie one matching a single term — forcing
    callers into app-side per-term aggregation with wide over-fetch. Under `bm25`,
    `OR` now **sums** per-term contributions (a document matching more query terms
    ranks higher). `tf`/`tf_idf` keep upstream's max-combine.
- **Backward compatible:** `score_kind: 'tf_idf'` and `'tf'` are unchanged
  (byte-identical scoring and the original `OR`=max semantics). Only the *default*
  moved to `bm25`.
- Guarded by `tests/bm25.rs` (sqlite backend, stored path): OR-sum beats
  repeated-single-term, length normalization favors the shorter doc, and `b: 0.0`
  provably disables length normalization (proving `b` is wired through).
- **`avgdl` is now O(1) (durable doc-stats counter).** The bench validated BM25's
  recall (0.75 → 0.96) but exposed a **~10× FTS latency regression** (71 → 755 ms
  p50): the initial `avgdl` was a full deduplicated index scan (O(#docs),
  ~680 ms/query at 40k chunks) recomputed on *every* query, because the cache lived
  on the per-operator `FtsCache`. Fixed: each FTS index maintains a durable
  `(total_tokens, n_docs)` counter at a reserved `[Bot]` key (sorts above all
  `[term, …doc_key]` postings, so it is invisible to term scans). `put_fts_index_item`
  adds a document's tokens, `del_fts_index_item` subtracts them (guarded by a posting
  existence probe), and `create_fts_index` publishes the authoritative count via one
  final scan — so `avgdl` is a single keyed `get`. A legacy index that predates the
  counter migrates itself on its first write (seed-by-scan) and, until then, reads
  fall back to a `Db`-scoped cross-query cache (one scan per process, not per query —
  correct because an un-migrated index is immutable). Identical scores to the prior
  scan (the counter value equals the scan); guarded by `tests/fts_avgdl.rs`
  (delete-equals-fresh-build, survives reopen, `avgdl` feeds the BM25 denominator).
  Well-behaved workloads (insert, delete, del-then-put update) are exact; an FTS-only
  relation with no secondary index can drift on in-place update, mirroring upstream's
  existing posting leak there (an index rebuild resets it). **Bench-confirmed:** the
  FTS leg returned to ~71 ms and decomposed p99 fell 2,900 → 258 ms with recall held
  at 0.954.

### Python
- `cozo-lib-python`'s `hybrid_search` now accepts a `graph_legs` list (mapped to
  `Vec<GraphLeg>`), so the embedded `mnestic` wheel can drive the native 3-way
  fused recall from Python. `cozo-lib-python` stays workspace-excluded (built only
  when the wheel is built).

## 0.8.2 — 2026-05-30

Third fork release. Makes HNSW index builds **non-blocking for readers**: an
index build no longer freezes all reads on the base relation for the (often
multi-minute) duration of the build. All 169 inherited lib tests + the
integration/feature suites pass; `cargo clippy -p mnestic -- -D warnings` is clean.

### Performance — non-blocking HNSW index builds (readers no longer stall)
- Building/rebuilding an HNSW index (`::hnsw create`) used to hold the base
  relation's **exclusive write lock** for the *entire* build, so every concurrent
  read (which takes the same lock shared) blocked until the build finished — in
  production, **10–20+ minutes** (76 min for a 151K × 1536 index). The stall was
  cozo's per-relation `ShardedLock`, not RocksDB.
- The build is now done **off-lock** on RocksDB: the heavy graph construction runs
  under a read-only snapshot with **no relation lock held**, and the lock is taken
  only briefly to set up the empty index relation and to publish the result.
  Measured: building a **40,000**-vector index takes ~5.6 s, during which
  **90,507** concurrent reads of the same relation completed, the slowest in
  **0.8 ms** (release). Previously those reads would have queued behind the whole
  ~5.6 s build.
- **How it stays correct.** The finished, key-sorted graph is bulk-published into
  the live store via `SstFileWriter` / `IngestExternalFile` (bypassing the
  transaction write-batch), and the index *data* is always ingested before its
  *metadata* is committed — so a reader can never observe an index before its keys
  exist. Base-relation rows that change during the unlocked build are folded in by
  a short reconcile pass (re-scan + diff against the build snapshot, applying the
  same incremental `hnsw_put`/`hnsw_remove` maintenance) under a brief final lock.
  Concurrent builds of the same index are serialised; a lost race cleans up its
  ingested data. Index relation ids are always freshly allocated, so a crash
  mid-publish leaves at worst unreferenced dead keys, never a torn index.
- Non-RocksDB backends (sqlite/mem/…) keep the in-transaction build + per-key
  flush unchanged. New `Storage::ingest_sorted` (default-errors; real impl only on
  RocksDB) carries the SST bulk-load. Guarded by `tests/hnsw_nonblocking_build.rs`
  (build correctness, persistence across reopen, reads-during-build, reconcile of
  concurrent inserts, drop+recreate).

## 0.8.1 — 2026-05-30

Second fork release. Adds the one-call hybrid-retrieval API, a substantial HNSW
index-build speedup, the maintained `mnestic-rocks` bridge fork, and a blocking
clippy CI gate. All 169 inherited lib tests + integration/feature tests pass.

### New — one-call hybrid retrieval (`HybridSearch`)
- `DbInstance::hybrid_search` / `Db::hybrid_search` (and `*_script` to inspect the
  generated CozoScript) run an HNSW + FTS (+ optional graph-traversal) recall,
  fuse it with `ReciprocalRankFusion`, and optionally diversify with
  `MaximalMarginalRelevance` — in one typed call. Previously this was ~7
  hand-assembled Datalog rules. Read-only; the query vector/text are passed as
  script params (never string-interpolated) and every interpolated identifier is
  validated against injection. New module `runtime/hybrid.rs`; tested in
  `tests/hybrid_helper.rs`.

### Performance — HNSW index build ~3× faster
- `::hnsw create` (and backfill) over a large relation was **superlinear**: the
  whole graph was built inside the script's pessimistic transaction, so every
  neighbour read/write round-tripped through RocksDB's `WriteBatchWithIndex`
  overlay (whose cost grows with the index). Measured baseline: **135 s for
  20k × 128** vectors (release).
- The build now constructs the graph in the in-RAM temp store (`is_temp` routing
  via new `idx_put`/`idx_get`/`idx_del`/`idx_exists` helpers) and bulk-migrates
  the finished, key-sorted graph to the persistent store in one pass; and it
  shares one `VectorCache` across the whole build instead of rebuilding it per
  node. Combined **~3.1× faster** (20k × 128: 135 s → 43.6 s; 10k: 51.8 s →
  16.5 s). The built graph is byte-identical; guarded by `tests/hnsw_build.rs`.
- *Investigated and dropped:* batched secondary-index writes (drafted "#4",
  claimed 2–3× ingest). Measured: index writes are ~7 % of ingest even with 4
  indexes, and within a pessimistic txn each `put` only appends to an in-memory
  batch — batching saves <1 %. The real ingest floor is the per-script
  pessimistic transaction, which that change doesn't touch.

### Bridge — `mnestic-rocks`
- Forked the C++/RocksDB bridge crate `cozorocks` → **`mnestic-rocks`** (v0.1.8),
  keeping the importable crate name `cozorocks` (`[lib] name`) so `use cozorocks::`
  and `cozorocks?/feature` references are unchanged. Enables shipping future
  bridge-level work (e.g. out-of-transaction index build + `IngestExternalFile`
  atomic publish) on crates.io.

### Maintenance
- `document-features` 0.2.8 → 0.2.12 to clear a future-incompat warning.
- **Blocking clippy CI gate** (`cargo clippy -- -D warnings`, default features).
  Pervasive/intrinsic inherited lints are allow-listed with rationale in
  `lib.rs` so the gate catches new issues. `cargo fmt --check` is deliberately
  not gated yet (a ~178-file reformat is deferred to its own pass).

### Deferred (designed, not in this release)
- **Lock-free index build** (out-of-transaction build against a snapshot +
  `SstFileWriter`/`IngestExternalFile` atomic publish) — directly fixes "rebuild
  holds the write lock and blocks readers"; touches the transaction lifecycle.
- **Native in-RAM graph** (adjacency as integer arrays, no per-edge
  (de)serialization) for a further ~10–50× build speedup, like hnswlib.

## 0.8.0 — 2026-05-30

First fork release. Lineage: cozo 0.7.6 + 30 unreleased upstream commits (our fork
point). Bumped to **0.8.0** (not 0.7.7) to mark the fork's identity as a maintained,
agentic-memory-focused engine: it ships real planner/parser fixes *and* the first
hybrid-retrieval primitives (RRF, MMR). All changes are pure `cozo-core` (Rust) —
no `cozorocks` bridge changes — so the rocksdb feature still resolves to upstream
`cozorocks 0.1.7`. 169 inherited lib tests + 68 air_routes + all fork/feature tests
pass.

### Fork bootstrap
- Forked from `cozodb/cozo` at `481af05`; full history preserved, upstream
  remote retained as `upstream`, fork point tagged `fork-base`.
- Renamed brand and core package from `cozo` to `mnestic`. Original MPL-2.0
  per-file copyright notices preserved.
- Added `FORK.md` (provenance/attribution) and this changelog.

### Audit of MindGraph's drafted upstream bugs against the fork point

The fork's pre-fork bug drafts were written against the
**crates.io 0.7.6 release**. Our fork point (`481af05`) is the upstream `main`
HEAD, which is **30 commits ahead of the `v0.7.6` tag** (Ziyang merged fixes
after the release but never cut another version). Each draft was therefore
re-verified against HEAD with a backend-correct reproducer:

| # | Bug | Status at fork HEAD | Evidence |
|---|-----|---------------------|----------|
| 3 | `mat_join` joins on wrong symbols (silent 0 rows) | **Already fixed** by the PR #286 "fix-stored-prefix-join" cluster | `tests/matjoin_regression.rs` passes; plan now emits `stored_prefix_join {"**2":"uid"}` instead of `stored_mat_join {"**2":"**0"}` |
| 1 | Equality post-filter → full scan, not prefix lookup | **Was present; now FIXED in the fork** (measured ~28–29× at 5k rows) | fix in `query/reorder.rs`; `tests/fork_regressions.rs::equality_post_filter_uses_prefix_lookup` now active — see "Shipped" below |
| 2 | top-level `:create _foo` silent no-op | **Present, but is a scoping nuance** — `_`-relations are legitimate transaction-scoped temporaries (work across imperative `{...}` blocks). Only the top-level form is a silent trap. Fix is a design call. | `tests/fork_regressions.rs::top_level_create_underscore_relation_is_a_silent_noop` (ignored) |
| 4 | Secondary-index puts: N separate `.put()` calls | **Present** (perf 2-3×) | `cozo-core/src/query/stored.rs` still loops `store_tx.put()` per index |
| 7 | `hnsw` serial neighbor fetches | **Present** (perf 10-20% HNSW) | `cozo-core/src/runtime/hnsw.rs::VectorCache::ensure_key` still single-key `handle.get()` |

Note: the fork being 30 commits ahead of the released 0.7.6 means simply
adopting mnestic already gives MindGraph bug #3's fix (and the other unreleased
fixes) for free.

### Shipped in the fork

#### Phase 1 — agentic-memory features
- **`ReciprocalRankFusion` fixed rule (hybrid retrieval, Bet 1)** —
  `cozo-core/src/fixed_rule/utilities/rrf.rs`, aliased `RRF`. Fuses several ranked
  result lists (vector/HNSW + full-text/FTS + graph traversal) into one ranking
  via `Σ_lists 1/(k + rank_in_list)`. Input is a single relation
  `[list_id, item, score]`; rows are grouped by `list_id`, ranked within each list
  by `score` (`descending` option, default true), and the reciprocal-rank
  contributions are summed per item. Options: `k` (default 60), `descending`.
  Output `[item, fused_score]`, composable in further Datalog. Not feature-gated.
  Rationale: Datalog can already *sum* reciprocal contributions but cannot assign
  a *rank position within a group* — that intra-list ranking is the missing
  primitive. Tests: `cozo-core/tests/rrf.rs` (fusion math, `k` smoothing,
  ascending direction, alias, default-k).
- **`MaximalMarginalRelevance` fixed rule (diversity rerank, Bet 1)** —
  `cozo-core/src/fixed_rule/utilities/mmr.rs`, aliased `MMR`. Re-ranks a candidate
  set to balance relevance against diversity (avoids recalling near-duplicate
  memories). Input `[item, relevance, vector]`; greedily selects
  `argmax(λ·relevance − (1−λ)·max cosine_sim to already-selected)`. Options:
  `lambda` (default 0.5, clamped to [0,1]), `k` (default 0 = all). Output
  `[item, rank]` (selection order). Tests: `cozo-core/tests/mmr.rs`.
- **End-to-end hybrid retrieval test** — `cozo-core/tests/hybrid_retrieval_e2e.rs`
  runs a real HNSW (vector) search + a real FTS (keyword) search over one
  relation, fuses with `ReciprocalRankFusion`, then reranks with
  `MaximalMarginalRelevance` — proving the full hybrid path composes, not just
  synthetic ranked lists.
- Next on Bet 1: a higher-level one-call convenience + a LangChain/LlamaIndex
  adapter once the surface stabilises.
- **Pre-release review hardening** (all guarded by tests): RRF/MMR reject
  non-finite (NaN/inf) scores; MMR rejects inconsistent vector dimensions instead
  of panicking and now uses the true max cosine (not a 0 floor) so anti-correlated
  candidates are rewarded; `ulid_timestamp` rejects malformed/non-canonical ULIDs
  (wrong length, invalid char, leading char > 7) instead of silently truncating.
- **ULID functions (`rand_ulid`, `ulid_timestamp`)** — `data/functions.rs`,
  upstream cozo #296. `rand_ulid()` returns a lexicographically-sortable 26-char
  Crockford-base32 ULID (48-bit ms timestamp + 80-bit randomness); sortable string
  IDs are ideal keys for time-ordered agentic-memory scans (unlike random UUIDv4).
  `ulid_timestamp(s)` extracts the embedded Unix-ms timestamp. Tests:
  `cozo-core/tests/ulid.rs` (format, two hand-derivable decode vectors, recency,
  sortability, distinctness).

#### Phase 0 — fixes
- **#1 equality-pushdown for stored relations** (`query/reorder.rs`). Equality
  post-filters on a stored relation — `*rel[k, ..], k == <ground>` and
  `*rel{k, ..}, k == <ground>` — now compile to a keyed `stored_prefix_join`,
  identical to the binding-first form `k = <ground>, *rel{..}`. Upstream left
  these as a full `load_stored` scan + `eq(..)` post-filter. Implemented as a
  pre-pass (`push_equality_filters_to_bindings`) that converts qualifying
  `eq(var, ground)` predicates into unifications and hoists only those converted
  unifications ahead of the relation that produces the variable; the existing
  well-ordering logic then emits the prefix lookup. Pure optimization — result
  sets are unchanged. (NB: the fix is in `reorder.rs`, not `relation.rs::choose_index`
  as originally guessed — `choose_index` only selects *secondary* indices.)
  - **Correctness boundary (numeric grounds are NOT pushed):** `op_eq` treats
    `Int(n) == Float(n)` as equal across types, but a keyed lookup uses the index's
    strict `Num` ordering where `Int(n) != Float(n)`. Converting a numeric equality
    would silently drop cross-type matches, so the conversion is gated to non-numeric
    ground values (str/uuid/bytes/bool/null); numeric `==` keeps full `op_eq`
    post-filter semantics. User-written unifications are never reordered. Guarded by
    `tests/fork_regressions.rs::numeric_equality_keeps_cross_type_semantics`.
  - **Measured** (criterion, SQLite backend, 5000-row relation, single-row PK
    lookup): positional post-filter **1.746 ms → 61.1 µs (~28.6×)**; brace
    post-filter **1.756 ms → 59.4 µs (~29.5×)**; binding-first unchanged
    (~48–51 µs). The speedup scales with row count (O(N) scan → O(log N) lookup).
  - Tests: `tests/fork_regressions.rs::equality_post_filter_uses_prefix_lookup`
    (now active, was `#[ignore]`); baseline bench `benches/point_lookup.rs`.
- **#281 keyword-prefixed identifiers now parse** (`cozo-core/src/cozoscript.pest`).
  An identifier starting with a keyword literal — `nullable_column`, `trueValue`,
  `falsey` — failed to parse in value positions (`*rel{col: nullable_column}`)
  because `term` tries `literal` before `var` and `null`/`boolean` had no word
  boundary, so `null` greedily matched the `null`-prefix and the parse aborted.
  Added an identifier-boundary lookahead (`~ !("_" | XID_CONTINUE)`) to the `null`
  and `boolean` rules. Closes upstream cozo #281. Tests:
  `tests/fork_regressions.rs::keyword_prefixed_identifiers_parse` (includes a guard
  that real `null`/`true`/`false` literals still parse).
- **#287 `env_logger` moved to a dev-dependency** (`cozo-core/Cargo.toml`). It was
  a hard dependency but is only used by `runtime/tests.rs` (cfg(test)). Closes
  upstream cozo #287; trims downstream build graphs.
- `tests/matjoin_regression.rs` — regression guard pinning the #3 fix.
- `benches/point_lookup.rs` — first stable/CI-runnable criterion bench (the
  upstream pokec/wiki/time_travel benches need nightly `#![feature(test)]` +
  external datasets, so they don't run in CI).

### Next (ordered by value/confidence)
- **#4** batch secondary-index writes into a single `WriteBatch` — perf, needs the cozorocks bridge to expose batch put.
- **#7** `multi_get` for HNSW neighbor fetches — perf, needs bridge support.
- **bit-rot (deferred, low value)**: #307 — the upstream pokec/wiki/time_travel
  benches need nightly `#![feature(test)]` + external datasets, so they can't run
  in CI and can't be compile-verified on a stable toolchain; superseded by the
  criterion harness (`benches/point_lookup.rs`). #298 — newer rayon raises MSRV;
  builds fine on our toolchain (rustc 1.93.1, rayon 1.10/core 1.12.1), only bites
  users below rayon's MSRV, not reproducible for us. Revisit if either becomes
  load-bearing.
- **#2** decide + implement the top-level temp-create behavior (warn vs error vs surface scope).
