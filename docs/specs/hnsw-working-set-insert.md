# HNSW working-set insert (write-path plan D4, Stage A)

**Status:** DRAFT v2, 2026-12-01. Not approved — specs never self-approve. Source plan:
`docs/plans/mnestic-write-path.md` (workspace overlay), decision D4, batch W2. Stage A only:
serial, on today's v1 edge-row layout.

| Pass | Result |
|---|---|
| 0 UX | Not applicable (no screen) |
| 1 Code facts | Two grounding files (plain-relation insert; transaction-time commit), re-verified against `perf/hnsw-write-w1` `3a4b1928`, which carries W1's D1, D2 and D3 commits. v2 citations come from the panel's evidence, spot-checked against the same tree (`hnsw.rs:975-1036`, `:1176-1415`; `tti.rs:741-782`). Nothing was built or run |
| 2 Draft | v1; this v2 folds Passes 3 and 5 |
| 3 Panel | Three lenses, 31 findings, all folded (owner triage: accept all). Code grounding: 5 major, 5 minor. Concurrency and crash: 1 blocker, 5 major, 4 minor. Graph semantics and cost: 1 blocker, 5 major, 5 minor. Blockers: the mutation counter now rises at the first queued insert (D9); transaction-time commits keep the fast-drop and precomputed shrinks (D10) |
| 4 Prior art | Reuses the plan's notes (workspace overlay, `research_notes/Mnestic write path prior art/`): `batched_index_maintenance_and_bulk_load.md` (BIM §n) and `hnsw_insert_constant_factors.md` (CF §name) |
| 5 Simplification | Six requirement-neutral cuts applied (Rejected alternatives, marked *Pass 5*). Five requirement changes left to the owner (Open decisions) |

Paths are relative to the mnestic worktree. `hnsw.rs` = `cozo-core/src/runtime/hnsw.rs`,
`repair.rs` = `cozo-core/src/runtime/hnsw/repair.rs`, `build.rs` = `cozo-core/src/runtime/hnsw_build.rs`,
`tti.rs` = `cozo-core/src/runtime/txtime_index.rs`, `stored.rs` = `cozo-core/src/query/stored.rs`,
`transact.rs`, `db.rs`, `relation.rs` under `cozo-core/src/runtime/`.

Out of scope: Stage B (parallel search), the packed layout (plan D5), deferred maintenance (D6).
What Stage A must leave possible for B and D5 is one paragraph in D12.

## Goal

Make one 100-row `:put` into an HNSW-indexed relation, and one 100-row transaction-time commit,
read each index vertex from storage at most once per statement (per commit), run the insert
algorithm in integer-indexed memory, and write each touched vertex once — without changing what
the index promises: same neighbour selection, same degree caps, the same path-preserving shrink
with its orphan guards, limits and fallback warnings, atomic commit with the base rows, and the
row-wise path kept as oracle and fallback behind an engine option that defaults to row-wise. One
deliberate difference on plain relations: a statement's removals run before its inserts (D6).

### Expected effect, against the W0 table

Per inserted row, plain relation, 100-row statements, harness `hnsw_ab` (20,000 rows, `m: 16`,
`ef_construction: 50`). W0 µs are the plan's table at `6f188dab`. Everything after the arrow is an
*estimate* for Stage A alone, W1 not counted.

The decisive variable is `f`, the share of a row's reads that are first touches within its
statement, split into `f_vec` (vector fetches) and `f_page` (adjacency pages and liveness reads).
v1 guessed 0.75–0.9 from the harness's 200 clusters. The W0 log contradicts that: the
transaction-time pre-search already shares one vector cache across a 100-row commit and fetches
79.6 / 80.1 keys per row against 516.7 / 523.1 on plain relations with the same rows (W0 log
lines 127, 531 vs 31, 435). So `f_vec` ≈ 0.15 on the harness: its graph (≤ 20,000 vertices) is
small next to one statement's touched set (about 8,000 distinct vectors). `f_page` is unmeasured
and probably higher (0.15–0.5). A large graph with spread statements is the low-overlap case
(`f` ≈ 0.8, assumed). MindGraph's own `f` is Open question 2.

| W0 line | 384 RocksDB: W0 → after | 1,536 RocksDB: W0 → after | What Stage A does |
|---|---:|---:|---|
| Batched reads (511–518 keys in 46–47 calls) | 748 → 748·f_vec | 1,206 → 1,206·f_vec | One fetch per distinct vertex per statement, again only after eviction |
| Vector decode and cache work (vector fetch minus batched reads) | 247 → 247·f_vec | 346 → 346·f_vec | Decode once into the slab; no per-access `Vector` clone |
| Point reads (79–99: liveness and reverse-flag reads, degree, hash) | 186 → 186·f_page | 299 → 299·f_page | Reads about resident vertices come from memory; probes of non-resident vertices remain |
| Iterator seeks + steps (search expansions and proof scans) | 1,250 → 1,250·f_page | 1,510 → 1,510·f_page | Each page is scanned once per statement, ignored rows included |
| Edge-key decode | 118 → 118·f_page | 121 → 121·f_page | Once per page-in |
| First-touch interning (new: partner key decode and slot lookup, about 1,430 rows per insert) | 0 → ~140·f_page | 0 → ~140·f_page | Replaces part of today's visited-set hashing; paid on every first touch |
| Puts and deletes (33) | 70 → 45 + 25·f_page | 90 → 55 + 35·f_page | Diff write-back; fewer self-row puts where rows share back-link targets |
| Commit | 53 → 53 | 68 → 68 | Unchanged |
| Distance kernel (1,094–1,157 evaluations) | 274 → 274 | 1,181 → 1,181 | Same evaluations; W1's D1 changes their cost |
| Stale sub-vector scan | 11 → 11 | 13 → 13 | Unchanged |
| Path-proof CPU (CompoundKey sets, maps, clones) | 340 → 340 | 460 → 460 | Unchanged: the proof keeps `CompoundKey` (D4) |
| Search, selection and link bookkeeping (remainder minus proof CPU) | 583 → 145–235 | 860 → 215–345 | Integer slots and a bitset visited set instead of `CompoundKey` hashing and tuple queues |
| **Total** | **3,880 → 913 ± 45 + 995·f_vec + 1,719·f_page** | **6,154 → 2,057 ± 65 + 1,552·f_vec + 2,105·f_page** | |

Path proofs (W0 1,018 / 1,353 µs, 2.43 per row) are about two-thirds storage (≈ 41 seeks, ≈ 1,400
steps and ≈ 75 point reads per row: about 680 / 890 µs, inside the storage lines above) and
one-third CPU (340 / 460 µs, its own line). Stage A takes the storage share to memory where pages
are resident; witness partners two or three hops out are resident only when the statement's
overlap is high, so that share scales with `f_page`.

| Shape | Stage A alone, 384 / 1,536 | With W1 at its gate (−20% / −25%) |
|---|---|---|
| Harness, `f_vec` 0.15, `f_page` 0.15–0.5 | 0.34–0.50 / 0.42–0.54 | 0.27–0.40 / 0.31–0.41 |
| Low overlap, `f` ≈ 0.8 | 0.78–0.81 / 0.80–0.82 | 0.62–0.65 / 0.60–0.62 |
| Single-row statements (within-row `f` 0.75–0.9) | about 0.75–0.9 | — |

Break-even for the plan's W2 gate (a third of W0 with W1 at its gate), taking `f_vec` = `f_page`:
`f` ≤ 0.26 at 384 and ≤ 0.185 at 1,536 by this model; the panel's cost model gives about 0.4 and
0.3. Treat the band (0.25–0.4 / 0.18–0.3) as the gate's real input: measured `f` is reported with
every gate run (D11) and the owner reads the result against it (Open decision 1). In memory,
storage is 40% / 33% of an insert, so the `f`-scaled share is smaller; not estimated line by line.

Transaction-time, 100-row commit on RocksDB:
- Pre-search outside the lock (W0 2,551 / 3,985 µs per row) already has the commit-wide vector
  cache, so the plain path's two largest savings are taken there. Stage A removes repeated
  adjacency scans and bookkeeping only: about 0.75–0.9 of W0 pre-search.
- Lock hold (W0 116 / 156 ms; `tt.maintain_ns` 1,098 / 1,488 µs per row, of which path proofs
  778 / 1,031). Every read stays under the lock and the fast-drop and precomputed shrinks stay
  (D10), so the proof count does not rise; each distinct item is read once per commit instead of
  once per row. About 0.45–0.65 of W0 at `f` 0.15–0.5, 0.85–0.9 at `f` 0.8. The floor is proof CPU
  plus one storage read per distinct item; D5 turns those reads into batched point reads.

The gate reads these W0 counters per row: `stmt.put_ns`, `store.multi_get_keys`, `store.get`,
`store.seek`, `store.step`, `store.put`, `hnsw.vec_fetch_keys`, `hnsw.adj_scan`,
`hnsw.path_proof_ns`, `hnsw.dist`, `tt.prewarm_ns`, `tt.maintain_ns`, the harness's
`tt_commit_lock` hold per commit, and the new `hnsw.ws_*` counters and measured `f` (D11).

## Verified current state

| # | Claim | Where | Consequence |
|---|---|---|---|
| 1 | Plain statements run HNSW maintenance per row inside the statement loop, then FTS and LSH, then put the base row; trigger collection runs after the loop | `stored.rs:326-437` (loop; key encoded at `:345-347`, old-row read `:351-403`), `:403-410` (`update_in_hnsw_changed`), `:432-436` (base put), `:439-452` (`collect_mutations`) | During row i's insert, rows 1..i-1's base rows and graph writes are visible. Write-back must finish before `:439` |
| 2 | The rows of a plain statement come from an already materialised result store | `db.rs:4939-4975` | A second pass over the rows adds no materialisation |
| 3 | Each plain `hnsw_put` builds a fresh `VectorCache` so a later row cannot read an earlier row's replaced vector | `hnsw.rs:1842-1845` | A statement-wide cache is safe only if every replacement and base-row put precedes it (D6) |
| 4 | v1 layout: key `[level, from(key, field, sub), to(key, field, sub)]`, value `[dist, hash?, ignore_link]`; one self row per (vertex, level) holding `[degree, vector hash]`; every link writes both directions; a prune flips a row to ignored | `relation.rs:1817-1879`; `hnsw.rs:1105-1155` (link), `:1524-1532` (flip). The delete-if-already-ignored branch at `:1522-1523` cannot be reached from the live-only candidate scan (`:1348-1353`) | A page must hold its full physical row set, ignored rows included, because removal and the witness search enumerate predecessors from it |
| 5 | Every write that changes a vertex's live out-rows also puts that vertex's self row: insert linking re-puts each neighbour's self row; removal re-puts a neighbour's self row when its edge to the removed vertex was live; the insertion orphan guard runs after the caller re-put the neighbour; removal repair re-puts vertices whose degree changed | `hnsw.rs:1210-1218`, `:2462-2490`; `repair.rs:840-918` called at `hnsw.rs:1220-1241`; `repair.rs:1619-1627` | The self row is the per-vertex conflict key for plain writers (plan D4). Removal deletes `[l, v, x]` without a self-row put when `v→x` was already ignored (`hnsw.rs:2438-2462`): harmless, since nothing reads liveness from a row that is gone |
| 6 | Path proof, witness search and orphan guards touch storage through five operations: a budgeted adjacency scan that charges every physical row, self row and ignored rows included, before it filters the self row; a liveness point read returning false on a missing row; the witness's reverse-flag read, which raises a corruption error on a missing row; an edge value read; an edge put | `repair.rs:714-757` (charges at `:730`, `:734-736`, self filter at `:751`); `:656-677`; `:433-437`; `:678-702` | Four trait methods carry them, with charging kept in one shared wrapper (D4) |
| 7 | Proof limits: 256 candidates, 4,096 rows per scan, 1,024 witness vertices, 16,384 witness rows including reverse point reads, 1,048,576 steps; every limit trips before any write and falls back with a `hnsw.repair_fallback` warning | `repair.rs:8-14`, `:56-88`; `hnsw.rs:1434-1465` | Parity includes warning counts; the charge must land on the same physical row on both paths |
| 8 | Plain relations: every shrink rescans the target, runs the heuristic and the path proof. Transaction-time: a shrink first tries the fast drop (only when `skip_rescan`, i.e. ≤ 1 removed and ≤ 1 inserted row and no concurrent mutation), then, after the rescan, the precomputed shrink when the live set equals `expected_existing ∪ {inserted}` exactly (fast drop or precomputed heuristic); the proof runs only on the slow path. W0 transaction-time: 2.38 / 2.55 shrinks per row, 1.37 / 1.36 fast, 1.01 / 1.19 proofs | `hnsw.rs:1281-1347`, `:1356-1407`, `:1422-1433`; `:1191-1192`; `tti.rs:750-751` | Transaction-time working sets must keep both fast paths, or proofs under the lock double (D10) |
| 9 | With `extend_candidates: true` the shrink heuristic can select a non-neighbour; on the heuristic fallback that member gets only a forward row | `hnsw.rs:1409-1420`, `:1455-1463`, `:1479-1499`; `:1571-1583` | Pre-existing hazard. MindGraph uses `extend_candidates: false` (`mindgraph-rs/src/storage/cozo.rs:13022`). Stage A excludes these indexes |
| 10 | The bulk builder holds vectors in a `VecSlab`; distances go through the shared kernels, and a squared norm is the same sum as a self dot product | `build.rs:64-98`, `:21-29`; `hnsw/kernels.rs:1-18` | Reuse the slab type. Distances agree bit for bit with `VectorCache` (`hnsw.rs:250-330`), so an exact differential test is possible |
| 11 | Levels come from `rand::thread_rng` | `hnsw.rs:52-58` | Exact differential tests need a test-only level source (D11) |
| 12 | The entry point is the first index row in key order with level ≤ 0, read at every insert; an injected pre-search survives only if `target_level >= bottom_level` and `is_usable` (≥ max(cap/2, 1) candidates per level); the pre-search branch never calls `hnsw_put_fresh_at_levels`. An empty index takes the first-vector branch (fresh levels, no linking). The canary value is `[new top level, vertex key]` of the latest new-top vertex | `hnsw.rs:979-1003`, `:593-603`, `:1004-1033`, `:1243-1255`, `:1784-1830` (`:1814-1823`) | The working set tracks the entry point, handles the empty index, and puts the last new-top vertex's canary. Test injection needs its own entry (D11) |
| 13 | Replacement is decided per (key, field, sub) from the level-0 self row's vector hash; the new vector is cached before the old vertex is removed with full repair; stale sub-vectors and filter exits are removed first | `hnsw.rs:944-976`, `:2199-2271` (`hnsw_put_inner`), `:2299` (`hnsw_remove_except`) | Classification and removal split cleanly from the insert |
| 14 | "Written in this transaction" is `SessionTx.dirty_relations`, filled by `mark_dirty` at statement entry; some index writers do not mark | `transact.rs:136`, `:326-330`; `stored.rs:259`; `relation.rs:1993-2027` | The first-write test is `!dirty_relations.contains(id)` before `stored.rs:259` |
| 15 | `commit_tx` refuses a transaction with `hnsw_mutations_incomplete != 0`. Only the put wrapper and `hnsw_remove` raise and lower it; `hnsw_remove_vec` and `hnsw_remove_except` have no counter. A multi-transaction keeps accepting statements and Commit after a statement error; a governed transaction exits | `transact.rs:346-348`, `:65`; `hnsw.rs:1886-1902`, `:2280-2294`, `:2356-2368`; `db.rs:634-708`, `:1086-1088` | The counter must cover queued inserts and the split-out removal step (D9) |
| 16 | A write transaction reads the latest committed data plus its own writes; the begin snapshot only validates writes. `commit_tx_with_tt` clears it (`put_externally_serialized`), then runs commit-section triggers, which may write plain relations | `cozorocks/bridge/tx.h:89-100`, `:121-138`; `storage/rocks.rs:369`, `:547-558`; `transact.rs:499`, `:504-517`; `tti.rs:332-333` | Plain: a later concurrent change to a vertex we write fails our self-row put, except in statements run after the snapshot was cleared (D1) |
| 17 | Transaction-time commit: pre-search outside the lock on RocksDB only; under the lock stamp, then per index removals (seeded old vectors) strictly before inserts, then triggers, then shadow indexes | `transact.rs:470-534`; `tti.rs:459-593` (attached), `:593-659` (shadow), `:705-823`; `transact.rs:504`, `:518` | Removals-first already holds here; write-back must finish inside `maintain_tt_indexes` |
| 18 | `mutated_since` reports base keys committed since transaction begin (512-entry ring), not index rows; `None` on overflow or invalidation | `tti.rs:26`, `:53-71`, `:104-122` | It cannot say which vertices changed |
| 19 | Pre-search searches each row against the pre-commit graph and computes tentative selection, precomputed shrinks and fast drops (`hnsw_find_fast_drop`) on its read view; a replaced key's old vector is seeded for its removal plan; only `hnsw_presearch_and_warm` errors are swallowed, per row | `hnsw.rs:537-604`, `:622-905`; `repair.rs:605-652`; `tti.rs:538`, `:563-567`, `:569-584` | Kept; the working set changes where pre-search reads, not what it computes |
| 20 | Every writer of a transaction-time relation's attached HNSW rows holds `tt_commit_lock` | `transact.rs:483-491`; `cozo-core/src/runtime/txtime_build.rs:354`, `:782` | Anything read under the lock is current |
| 21 | `RocksMemoryResources` exposes read-only accessors; the cross-instance memory spec says memory outside RocksDB is not charged; the reservation mechanism RocksDB uses for memtables is an internal header | `cozorocks/src/bridge/db.rs:249-300`; `docs/specs/cross-instance-memory.md:72`; `cozorocks/rocksdb/cache/cache_reservation_manager.h` | Charging needs new bridge code and a spec amendment (D8) |
| 22 | RocksDB is opened with default transaction options: deadlock detection off, lock timeout 1,000 ms | `cozorocks/bridge/db.cpp:227`; `rocksdb/utilities/transaction_db.h:173`, `:268`; `bridge/tx.h:38` | A lock cycle stalls one second, then fails with `TimedOut` (Risk 4) |

Citation drift in the plan at this HEAD: per-back-link self-row put `hnsw.rs:1210-1218` (plan
`:1236-1243`); builder back-link shrink `build.rs:321-337` (plan `:364-372`); classification
`hnsw.rs:944-976` (plan `:990-1008`); removals first `tti.rs:783-808` (plan `:781-803`); fresh
per-put cache `hnsw.rs:1842-1845` (plan claim 2, `:1891-1903`); plan claim 5 is stale (both paths
share `hnsw/kernels.rs`).

## Decisions

**D1. Eligibility and the engine option.**
- Option `hnsw_write_path ∈ {row_wise (default), working_set}` per `Db`: an `Arc<AtomicU8>` with
  setter `Db::set_hnsw_write_path` and a `DbInstance` dispatcher, copied into `SessionTx` at
  `transact_write` (`db.rs:3045`, as `supports_concurrent_writers`). An options-JSON key sits in
  `RocksDbOpts` beside `shared_memory` (`lib.rs:266-273`), so it is RocksDB-only; Mem ignores the
  options string (`lib.rs:243`) and SQLite parses its own (`:246`), so both use the setter.
- A plain statement takes the working set for an index when all hold: the option is
  `working_set`; the statement is `:put` or `:insert` through `put_into_relation`; the relation is
  not temp; `!dirty_relations.contains(id)`, evaluated before `stored.rs:259`; the begin snapshot
  has not been cleared (a `SessionTx` flag set by `put_externally_serialized`, so commit-section
  triggers inside `commit_tx_with_tt` run row-wise, claim 16); the manifest has
  `extend_candidates: false` (claim 9). `:update`, `:rm`, reconciliation and builds stay row-wise.
- A transaction-time commit takes it per attached index under the same option and
  `extend_candidates` rule. Shadow (in-build) indexes and the builder's drain stay row-wise
  (`tti.rs:964`, `txtime_build.rs:782`).
- A repeated key is detected when it is encoded (D6), not by materialising the key set.

**D2. Memory shape.** New module `cozo-core/src/runtime/hnsw/working_set.rs`, one `WorkingSet` per
(statement or commit, index):
- `slots`: `Vec<SlotMeta { key: CompoundKey, enc: Box<[u8]> }>` plus `FxHashMap<CompoundKey, u32>`.
  `enc` is the encoded `(key, field, sub)` suffix; it orders rows as storage does. Slots are
  never reused inside one working set.
- Vectors: fixed-size cells in a `VecSlab` (claim 10) with a free list; `slot → Option<cell>`;
  norms beside the cell, computed with the shared kernels. A transaction-time pre-search query
  vector lives outside the slab, so a replaced key's slot keeps its old vector, which the removal
  plan and expansions through the old vertex need (claim 19); the new vector pages in from the
  stamped base row under the lock.
- Pages: `FxHashMap<(level, slot), Page>`. `Page { self_row: (f64 degree, hash bytes),
  rows: Option<Vec<(slot, f64 dist, bool live)>>, added: Vec<…>, orig: Option<Box<…>> }`. `rows`
  holds every physical row of the prefix except the self row, ignored rows included (claim 4),
  sorted by partner `enc`; `None` means only the self row was read (a degree read), and back-links
  added meanwhile sit in `added` until the row list loads and merges them. `orig` is the copy
  taken at first modification.
- Liveness probes: `FxHashMap<(level, u, v), EdgeState>`, `EdgeState ∈ {Missing, Ignored, Live}`,
  for `u→v` when `u`'s rows are not resident; dropped for `u` when its rows load.
- Entry point `(level, slot)` and the last new-top vertex for the canary. Read from storage when
  the working set is created (plain) or under the lock (transaction-time, D10), then updated by
  this working set's own inserts with the row-wise rule (first in key order). The builder's rule
  (replace only on a strictly higher level) is not used. An empty index takes the first-vector
  branch for the first queued insert (fresh levels, canary, no linking); later inserts link to it.
- Search scratch: the ported search's queues over slot ids and a bitset visited set (D5).

**D3. Page-in.** A page's rows load with one `scan_prefix_raw_visit` over `[level, vertex]`
(`relation.rs:908`, W1's D3), decoding only destinations; the self row comes from the same scan. A
degree-only need reads the self row with one point get, as row-wise does. Vectors page in per
expanded vertex as one batched fetch of the missing keys through the write transaction
(`VectorCache::ensure_keys` semantics, `hnsw.rs:393-454`, `MultiGet`). Rules:
- A dirty page is always served from memory and never re-read.
- A liveness question `u→v` is answered from `u`'s rows when resident, else from a point read
  cached as a probe — the read the row-wise proof makes (`repair.rs:656-677`). A `Missing` answer
  to the witness's reverse-flag read raises today's corruption error (`repair.rs:433-437`).
- Witness vertices outside the touched set page in on demand, charged to the byte budget (D8) as
  clean pages; the proof's own row and vertex limits are charged by the shared wrapper (D4).
- A vector named by a resident page but missing from storage (a concurrent removal on a plain
  relation) is not a hard error. If the naming page is clean, re-read it and continue; if it still
  names the vertex, or the naming page is dirty, return a retryable conflict (Busy class): a dirty
  page's self row would fail validation at commit anyway. `bail!("Cannot find compound key")`
  (`hnsw.rs:435`, `:450`) stays only for the row-wise path and for pages read under the
  transaction-time lock, where it means corruption.

**D4. One implementation of the shrink rules over two adjacency sources.** Not a second copy:
- In `repair.rs`, a trait `HnswAdjacency` with four methods carrying claim 6's five operations:
  `scan_raw(level, node, visit)` yields every physical row of the prefix in storage key order,
  self row and ignored rows included; `edge_state(level, u, v) -> EdgeState` serves the liveness
  read (`== Live`) and the reverse-flag read (`Missing` → the caller's corruption error);
  `edge_value`; `put_edge`. `SessionTx` implements it over storage with today's code; `WorkingSet`
  over pages (it emits the self row at its key position).
- `repair_neighbours_with_budget` becomes the shared wrapper over `scan_raw`: it charges
  `MAX_ADJACENCY_ROWS` and `rows_left` per yielded row, then filters the self row, as today
  (`repair.rs:714-757`), so limits trip on the same row on both paths.
  `hnsw_preserve_pruned_paths`, `hnsw_pruning_witness`, `has_other_live_in`,
  `hnsw_protect_sole_in_edges`, `hnsw_restore_in_link` and `hnsw_find_fast_drop` become generic
  over the trait.
- `hnsw_shrink_neighbour` (`hnsw.rs:1260-1538`) splits into a decision (fast drop when
  `skip_rescan`; live list; precomputed-shrink match; heuristic; path proof; on a limit,
  decline-the-new-link or protect-sole-in-edges, with the warning) and an application (row writes
  today; page edits in the working set). The decision takes `pre_shrink` and `skip_rescan`
  exactly as today: `None`/`false` on plain relations, today's values on transaction-time commits.
- The node type stays `CompoundKey` inside the proof, so its `keys.sort()` order and tie-breaks are
  unchanged; the working set maps keys to slots at the trait boundary.
- The degree is ported as the counter it is (stored + 1, the shrink's new degree, or the guard's
  live + 1), so a drifted legacy counter evolves identically on both paths.

**D5. Search and selection.** `hnsw_search_level` and `hnsw_select_neighbours_heuristic`, the latter
also as the shrink heuristic (`hnsw.rs:1409-1420`, `:1539-1566`), become generic over a read-only
view: `Id`, `live_neighbours(id, level, visit)` in storage key order, `dist(a, b)`, and `key(id)` for
any comparison that today orders `CompoundKey`s. Storage implements it with `CompoundKey` over
`VectorCache` and today's scans (monomorphised, no behaviour change); the working set with slots
over pages (fallible, so the view returns `Result`). Neighbours are pushed in key order, so
priority-queue ties, which follow insertion order, match on duplicate vectors. Descent with
`ef = 1`, `ef_construction` per linking level, `insert_degree = min(M, cap)` (`hnsw.rs:67-69`) and
`keep_pruned_connections` are the incremental code itself. The bulk builder is not touched.

**D6. Applying a plain statement: two passes.** Seam: `stored.rs:324-452` and `hnsw_put_inner`
(`hnsw.rs:2199-2271`), which splits into `classify_and_remove` and `insert_vector`.
1. Pass 1, per row, as today except the HNSW insert: old-row read, B-tree, FTS, LSH, and for each
   eligible index whose vectors or filter verdict changed (`stored.rs:554-569`) run
   `classify_and_remove` on the existing serial path, wrapped in the counter like the put (D9): a
   filter exit → `hnsw_remove`; stale sub-vectors → `hnsw_remove_except`; per (field, sub) read
   the level-0 self row: equal hash → skip; different → `hnsw_remove_vec` with full repair, then
   queue an insert; absent → queue an insert. The queue holds `(key, field, sub)` only. The first
   queued insert of an index raises its counter (D9). Put the base row (`stored.rs:432-436`).
2. Pass 2, per index in `hnsw_indices` order: create the working set, run the queued inserts in
   statement order, write back (D7), lower the counter.
3. Then `collect_mutations` (`stored.rs:439`), unchanged.

Why this is correct: when pass 2 starts every replacement has been removed and every base row
holds its new value, so the working set pages in only current vectors (claim 3's hazard cannot
arise), and each queued insert sees the earlier rows' inserts in memory, as row-wise sees them in
storage. Removals run before inserts, as on the transaction-time path (claim 17).

What changes against today's row-wise path: row-wise interleaves remove and insert per row, and
per sub-vector within a multi-vector row. There an earlier row can link to a vertex that a later
row then replaces, and a later removal's repair sees earlier inserts; under two passes neither
happens. So on statements with replacements the graph differs legitimately. Against true row-wise
only structural and recall parity are claimed; byte identity is checked against a row-wise mode
with the same two-pass order (E1).

Repeated key: pass 1 keeps a set of encoded keys and checks it when row j's key is encoded
(`stored.rs:345`), before row j's old-row read. On the first repeat it runs pass 2 for rows 1..j-1
to write-back completion and lowers the counter, then processes rows j.. entirely row-wise, which
see the earlier occurrence in storage and replace it as today (claim 13). The set is bounded by the
statement's rows, which the result store already holds.

**D7. Write-back.** All dirty pages of the working set in global encoded key order (the canary
`[1, …]` sorts last):
- put every row whose `(dist bits, live)` differs from `orig`, every row in `added`, and every
  new row, with the standard value encoding (`encode_val_only_for_store`), so readers keep the
  42-byte fast path (`hnsw.rs:2963-2989`);
- **always put the page's self row**, changed or not;
- never delete a row: Stage A only adds rows and flips liveness (removal, which deletes, stays
  row-wise in pass 1);
- put the canary with the last new-top vertex in statement order, if any.

Then the page is clean. Rows are written only under the prefix of a dirty page, so every changed
live row is covered by its own page's self row (S1). Grouping back-links per target and writing
each once is the Meilisearch/hannoy shape (BIM §4) and SurrealDB's per-target link step (CF,
SurrealDB). On plain relations the canary key also serialises concurrent new top levels: two
writers that both open one conflict on it.

**D8. Byte budget and eviction.**
- One process-wide budget, default 256 MiB (SurrealDB's default for its HNSW vector cache, CF
  §SurrealDB), set by `cozo::set_hnsw_working_set_budget(bytes)`. Working sets reserve from an
  `AtomicU64` in 1 MiB chunks. Each working set is capped at `min(budget / 4, 64 MiB)`, and may
  always hold a 16 MiB floor whatever the process total (an insert at 1,536 dimensions touches
  about 1,100 vectors, 6.6 MiB). Process total ≤ budget + 16 MiB × concurrent working sets; time
  over budget is counted (`hnsw.ws_over_budget`).
- Charged bytes: vector cells, page rows (24 B each) and overhead, `orig` copies, slot metadata,
  map entries, probes. Search scratch is per insert and bounded by `ef`.
- At its limit a working set first evicts vectors by CLOCK (every vector is evictable, including a
  dirty vertex's, because base rows are readable through the transaction). If still over, it
  flushes: writes back all dirty pages as a sub-batch (D7) and drops all state, then continues
  fresh. Nothing is dropped unwritten; reaching a limit changes cost, never the result (S4, E3).
- Before each insert, if pinned bytes (dirty pages, `orig`, slots) exceed half the reservation,
  flush first, so one insert's pinned set always fits.
- Reservations are released on `Drop` (RAII), including unwinds and failed or poisoned
  transaction-time commits.
- A transaction-time pre-search set, before it enters the commit queue (`transact.rs:483`), drops
  its pages, probes and entry point (unused under the lock, D10) and keeps only vectors within its
  cap; so a queued committer holds at most its vector cells, which today's `PrewarmedIndex` holds
  uncharged.
- Charging into `RocksMemoryResources` (plan invariant 5) is commit A4: retain the process-default
  handle on `RocksDbStorage`, add a bridge reservation call built on RocksDB's cache-reservation
  mechanism (the one the write-buffer manager uses), charge in 1 MiB steps, and amend
  `cross-instance-memory.md` §5. Without a shared handle (per-instance caches, Mem, SQLite) the
  process counter is the only bound, and the docs say so.

**D9. Mutation guard and errors.**
- Plain: per eligible index, `hnsw_mutations_incomplete += 1` when pass 1 queues that index's
  first insert, `-= 1` after the last write-back put of its pass 2 (for a repeated key, the pass 2
  before the switch). Each `classify_and_remove` call is wrapped like
  `hnsw_put_with_cache_and_presearch`: raise on entry, lower on success (`hnsw.rs:1886-1902`),
  because `hnsw_remove_vec` and `hnsw_remove_except` have no counter of their own (claim 15). Any
  error in pass 1 or pass 2 leaves the counter raised, so `commit_tx` refuses the transaction,
  including a multi-transaction whose client sends Commit after the statement error.
- Transaction-time: the same raise and lower for uniformity; the guard there is error propagation
  inside `commit_tx_with_tt`, whose counter check has already passed (`transact.rs:503`, `:532`).
- Pre-search outside the lock: any error discards the whole working set and the commit runs cold,
  as today's per-row swallow does for one row (`tti.rs:569-584`).

**D10. Transaction-time commits.** Seams: `prewarm_tt_hnsw_outside_lock` (`tti.rs:459-593`),
`maintain_tt_indexes` HNSW block (`tti.rs:705-823`), `PrewarmedIndex` (`tti.rs:125-136`).
- Outside the lock (RocksDB only, as today): build the working set and run each inserted row's
  pre-search on it: descent, per-level candidates, drawn level, tentative selection, and the
  precomputed shrinks with their fast drops (`hnsw_find_fast_drop` over the trait, D4). Output is
  today's `HnswPresearch`. Removal plans are precomputed as today. Before the queue the set drops
  its pages (D8) and moves into `PrewarmedIndex`.
- Under the lock, after stamping:
  1. Validity logic unchanged: `mutated_since`; `None` → cold; `Some(mutated)` → evict those keys'
     vectors, `prune_keys`, `is_usable` (`tti.rs:741-781`).
  2. Removals on the existing serial path (`tti.rs:783-808`); then evict the removed rows' old
     vectors.
  3. Read the entry point (one bounded scan, `hnsw.rs:979-989`) and apply the existing pre-search
     filter, `target_level >= bottom_level` and the rest (`hnsw.rs:997-1003`), against it. A row
     whose pre-search fails takes the incremental search on the working set.
  4. Run the inserts in memory in commit order. Pages fill under the lock on first need — a point
     get for a degree, one prefix scan for a row list — and serve later rows from memory. A shrink
     decides with today's inputs (D4): `matched_pre` compares `expected_existing ∪ {inserted}` with
     the target's row list as read under the lock, the same set today's rescan reads, and the
     fast drop's witness edge is read through `edge_state`. The fast and precomputed shrinks fire
     exactly where they fire row-wise, so `hnsw.path_proof` per row does not rise.
  5. Write back (D7) before `maintain_tt_indexes` returns, so before triggers (`transact.rs:504`).
- Every read the linking uses is made under the lock (claim 20), as row-wise. No page, probe or
  entry point from pre-search is used for linking, so a concurrent commit between pre-search and
  the lock can change recall (as pre-search already accepts, claim 19), never the graph's
  correctness.
- Mem and SQLite skip pre-search (`transact.rs:476-480`); their working set is built under the lock.
- Why the linking runs under the lock: removals run there first (claim 17) and change pages the
  linking reads, and the proof read set must be current. Speculative linking outside the lock with
  a redo is a follow-up (D12).

**D11. Counters and test hooks (all `test-hooks` only, no release behaviour).**
- Counters: `hnsw.ws_page_req`, `hnsw.ws_page_in`, `hnsw.ws_page_in_rows`, `hnsw.ws_vec_req`,
  `hnsw.ws_vec_page_in`, `hnsw.ws_probe` (non-resident liveness reads), `hnsw.ws_evict`,
  `hnsw.ws_flush`, `hnsw.ws_writeback_rows`, `hnsw.ws_over_budget`, `hnsw.ws_bytes_peak`,
  `hnsw.ws_lock_timeout`, and `hnsw.dist_link` (distances in selection on given candidates,
  shrinks and proofs). The working set counts `hnsw.dist` where `VectorCache` does. The harness
  prints them and the measured `f_vec = ws_vec_page_in / ws_vec_req` and
  `f_page = ws_page_in / ws_page_req`, over the run and over its last 10% of rows.
- Level source: a thread-local seeded sequence replacing `get_random_level` (`hnsw.rs:52-58`).
- Candidate recorder and injector: the working-set path records each row's per-level candidates
  and drawn level. A test-only injection entry on the row-wise path takes them, bypasses the
  pre-search filter and `is_usable` (`hnsw.rs:997-1003`), and for a row that opens a new top level
  calls `hnsw_put_fresh_at_levels`, then links from `bottom_level`. A counter asserts that no
  replayed row reaches the search branch.
- Two-pass row-wise mode (the E1 oracle): pass 1 as D6, then row-wise `hnsw_put_vector` per queued
  `(key, field, sub)` in statement order with injected candidates.
- Conflict-key audit: per transaction, the set of pages whose live out-rows changed and the set of
  self rows put; asserted ⊆ at commit.
- Failpoints: inside pass 1 after k base puts; after pass 1; inside the n-th sub-batch write-back;
  between write-back and commit; a barrier after transaction-time pre-search.

**D12. What Stage A must not preclude.** Stage B (parallel candidate search for a statement's rows
against a frozen view, ParlayANN/hannoy, BIM §4–5): search reads go through D5's view, the working
set's search state is separable from its pages, and write-back is a separate phase, so a frozen
copy of the pages can serve many searching threads while one thread links and writes. D5 (packed
layout): page-in and write-back sit behind one codec for v1 rows; a v2 codec reads and writes one
packed value per (level, vertex), which turns the under-lock reads into one batched point read.
Then two follow-ups may pay: carrying pre-search pages across the lock with a re-check, and
speculative linking outside the lock with a redo on mismatch. Skipping under-lock reads when
`mutated_since` is empty needs every writer of a transaction-time relation's attached HNSW rows to
record into `tt_recent_mutations` or call `invalidate_all` (index DDL, reindex, repair); unaudited.

## Invariants

Carried from the plan (numbers as there):
1. A committed row is found by every search that starts after its commit. Stage A changes when
   index rows are written within a statement, never what is written by commit.
2. Base rows and their index rows commit atomically; a failed working-set application blocks the
   commit; the application counts as one mutation from its first queued insert to its last
   write-back put, and each removal step counts as one (D9).
3. No silent truncation: the budget, cap, floor and sub-batch are explicit, and reaching them
   changes cost, never results (E3).
4. v1 indexes stay readable and writable: Stage A writes the same rows in the same encoding.
5. Working-set memory is bounded (D8) and, where a shared handle exists, charged to
   `RocksMemoryResources` (A4).
6. `:as_of` reads and history are unchanged: Stage A touches only current-belief index rows,
   written at the same point of the commit section.
7. The row-wise path stays selectable until two releases after the working-set path becomes the
   default.
8. An index row is written back only from a view of it that is current at write time: plain
   relations by RocksDB's validation of the self-row put (S1), which is why statements run with
   the snapshot cleared are ineligible (D1); transaction-time relations by reading under the lock
   (S5).

Spec-level:
- **S1 Conflict key.** Every row Stage A writes lies under the prefix of a dirty page, and every
  dirty page's self row is put in the same transaction (D7). Checked by the conflict-key audit.
- **S2 Paired rows.** Stage A never deletes an edge row and never writes a live row without its
  partner row; shrink output stays within the target's live list plus the inserted vertex
  (guaranteed by excluding `extend_candidates`, claim 9).
- **S3 Same rules, same limits.** Selection, caps, the fast and precomputed shrinks, the path
  proof, its limits (charged per physical row by one wrapper), fallbacks and warnings are shared
  code (D4, D5); the working set only changes where reads come from.
- **S4 Determinism.** For a fixed level sequence and candidate sets, output does not depend on the
  budget, eviction, sub-batching or flushes.
- **S5 Linking reads under the lock.** On transaction-time commits every page, self row, probe and
  entry point that linking reads was read under `tt_commit_lock` (D10).
- **S6 Write-back precedes triggers** on both paths.

## Acceptance tests

Differential (spec-level, exact):
- **E1 Linking parity.** The level hook fixed; rows recorded by the working-set path and replayed
  by the two-pass row-wise mode with injected candidates (D11). After every statement the index
  relations are byte-identical; `hnsw.repair_fallback` warnings identical in count and content;
  `hnsw.shrink`, `hnsw.shrink_fast`, `hnsw.path_proof` and `hnsw.dist_link` counts equal; no
  replayed row reaches the search branch. Data: tie-free Gaussian at 384 and 1,536; a
  duplicate-vector fixture; an `m: 4` fixture that forces fallbacks; a vertex with exactly 4,095
  partner rows plus its self row (scan-limit boundary); the existing repair fixtures (bridge,
  sequential pruning, wide component, sole in-edge) driven as statements, with and without
  replacements. Also on transaction-time commits on Mem, whose row-wise order is already
  removals-first.
- **E2 Search parity.** On the same runs, the incremental search on the working set and on storage,
  same graph state, produce identical candidate lists and the same search-phase `hnsw.dist`
  (compared against a non-injected row-wise run). Any difference blocks merge.
- **E3 Budget invariance.** Budget at the floor (forcing evictions and flushes) against 4 GiB:
  byte-identical index rows, plain and transaction-time on Mem.

Oracle parity against true row-wise (plan): structural checks (degree counters equal live
out-degree where they were before, caps, both rows of every pair, reachability from the entry
point), recall@10 within noise at `ef` 16/32/64/128, plain and transaction-time, 384 and 1,536,
sub-batched and unbatched; per row, zero bottom-layer orphans and every inserted row in the top 10
of a search for its own vector at `ef` 64.

Statement shapes (plan list, each on both paths): one row; 100 rows; larger than the cap; a
statement on an empty index; several rows opening new top levels (canary holds the last); rows
that are each other's nearest neighbours; replacements of vectors that are other rows'
neighbours; a second write to the relation in one transaction (row-wise; counter shows no working
set); a plain HNSW relation written by a transaction-time commit-section trigger (row-wise); a key
repeated at row 50, including a partial index where row 50 exits the filter (rows 1–49 by working
set, rest row-wise; structural and recall parity); a reordered and a shortened multi-vector list;
a partial index with rows entering and leaving the filter; two HNSW indexes on one relation; churn
replacing hub and entry-point vectors; `extend_candidates: true` (row-wise); an error injected in
the second sub-batch (commit refused, nothing visible after abort).

Errors in a multi-transaction (the D9 blocker): an error injected at row 50 of pass 1, and an
`:insert` duplicate at row 50, each followed by Commit: refused. A retry of the statement in the
same transaction followed by Commit: refused. The same statement in a fresh transaction: every
row indexed.

Concurrency:
- Two plain writers back-linking into one vertex: one commits, the other fails with a conflict or
  retries; no vertex over its cap; conflict-error rate reported for both paths.
- Conflict-key audit (S1) over the churn and shape suites, both paths.
- Plain, concurrent deletion of a paged neighbour mid-statement: no "Cannot find compound key";
  the statement succeeds or returns a retryable conflict.
- Plain, a concurrent writer removes a guard or proof witness mid-statement: orphan count reported
  on both paths (measures Risk 3; no pass criterion until Open decision 2).
- Flush lock cycles: two writers at the floor budget with overlapping, interleaved vertex sets,
  forced to flush. Reports `TimedOut` rate and stall time (`hnsw.ws_lock_timeout`); it measures
  Risk 4, it does not require zero.
- Transaction-time: between pre-search and the lock (barrier), (a) rewrite a paged vertex's rows
  directly: the linking uses the concurrent row; (b) delete a paged neighbour: B commits.
- Three committers on one transaction-time relation (barriers): B pre-searches; A commits; B
  commits. Variants: A back-links into a vertex B paged; A prunes an edge on the witness path B's
  proof would use; A opens a new top level. Each: no cap exceeded, no orphan, B's row linked to
  A's new-top vertex where row-wise would link it, reachability from the entry point holds.
- Ring overflow (more than 512 concurrent keys) → cold path, same result shape.
- Budget contention: N transaction-time committers blocked behind a held lock plus a plain writer
  on another database sharing a small budget: all complete; cap, floor and overrun counters
  behave as specified; reservations return to zero after every commit, abort and poisoned commit.

Crash (child process re-invoking the test binary, killed at a failpoint, parent reopens and
verifies the index against base rows with the structural checker): inside pass 1 after k base
puts; after pass 1; inside a sub-batch write-back; after write-back before commit; inside the
transaction-time section after write-back. Each reopens to the pre-transaction state, and the next
write succeeds.

Existing suites pass unchanged under both option values: `hnsw_mutation_repair.rs`,
`hnsw_build.rs`, `hnsw_correctness.rs`, `hnsw_duplicate_batches.rs`, `txtime_search_indexes.rs`,
`txtime_index_concurrency.rs`, `txtime_btree_and_asof_vector.rs`,
`txtime_triggers_and_projections.rs`, `write_path_0192.rs`.

Gates (harness, idle machine, two seeds, `test-hooks` off for timing, on for attribution):
- The plan's W2 gate (per-row cost in 100-row statements at most a third of W0), reported with
  measured `f_vec` and `f_page` and the break-even band, on three shapes: the default harness
  (20,000 rows; low `f`, gate borderline by the estimate); a large graph, `hnsw_ab 200000 384`
  (spread statements, high `f`; expected to fail — the shape that can); the reference benchmark's
  upsert phase at 400k (product proxy). Which shape decides is Open decision 1.
- Transaction-time at 1,536: lock hold per 100-row commit below W0's 156 ms; `hnsw.path_proof`
  and `hnsw.shrink_fast` per row equal to the row-wise path on the same run.
- Counters per row against W0: `hnsw.vec_fetch_keys`, `store.seek`, `store.step`, `store.get`,
  `store.multi_get_keys` fall; `hnsw.dist`, `hnsw.shrink`, `hnsw.path_proof` do not rise.
- The reference benchmark's upsert and mixed phases: write p50/p99, recall, fused query p50 does
  not rise.

## Layering ruling

Everything here is engine mechanism and lives in `mnestic` (`cozo-core`, plus `cozorocks` for A4).
`mindgraph-rs`: nothing new; it gains through the engine pin once the default flips. Opting the
product in earlier, as a canary, would be a separate owner decision.

## Rejected alternatives

- **The builder's plain shrink** (`select_from_list`). No path proof; safe only for a build that
  runs alone (`build.rs:21-29`).
- **A second, copied implementation of the proof for memory.** Two copies of the hardest code in
  the index would drift; the trait and the shared charging wrapper (D4) keep one.
- **Dropping the fast-drop and precomputed shrinks on working sets** (v1). Roughly doubles the
  proofs under the transaction-time lock (claim 8) and raises lock hold above W0.
- **Linking outside the transaction-time lock with a redo** (Stage A). Removals under the lock
  change the pages it reads (claim 17) and the redo must cascade through orphan guards and proofs;
  kept as a follow-up (D12).
- **A per-database "vertex written" log** to skip under-lock reads. Every writer of index rows must
  record into it, and one missed writer silently breaks invariant 8.
- **Interleaving removals with inserts in one pass.** Every replacement row would force a flush, so
  re-embedding statements would lose the working set; the plan orders removals first.
- **Materialising the key set to detect repeats before the statement.** The check at key encoding
  (D6) has the same semantics without a second copy.
- **Holding the queued rows' vectors in memory.** Base rows are already written in pass 1; pass 2
  pages vectors in like any other vertex.
- **A per-database budget.** A multi-tenant server holds many databases; the plan fixed one per
  process, as SurrealDB does (CF §SurrealDB).
- **Charging the query memory budget** (`docs/specs/memory-budget.md`). Per script, and documented
  as disjoint from storage-side memory.
- **Letting rows of one transaction-time commit see each other in pre-search** (as SurrealDB
  merges nearest batch elements, CF §SurrealDB). A recall change, not a port; backlog item.
- *Pass 5:* **Carrying pre-search pages across the lock, validated by fingerprint and a batched
  re-check** (v1 D10). On v1 a re-check is the same prefix scan as a fresh read, so it saved
  nothing on the lock while needing a 128-bit fingerprint per page, a validated flag, a
  search-grade/link-grade split, its own write-skew argument, an entry-point and probe carve-out,
  and a dropped-page rule for removed vertices. Reading under the lock (D10) needs none of them.
  Revisit with D5 (D12).
- *Pass 5:* **Making the builder's search and selection generic, with an A1 differential check and
  a fallback port if they disagreed** (v1 D5). Porting the incremental functions onto the view is
  the fallback taken directly: parity by construction, ties included, and the builder untouched.
  Removes v1's Residual risk 9 and v1's Open question 2 (builder tie parity).
- *Pass 5:* **Three eviction stages (clean pages, flush, reset)** (v1 D8). Vectors are most of the
  bytes; evicting vectors, then flushing and dropping everything, is one fewer mode and one fewer
  counter, and the result is unchanged (S4).
- *Pass 5:* **Per-row partial-state rules for pre-search errors.** Any pre-search error discards the
  set and the commit runs cold (D9): rare, cost only.
- *Pass 5:* **Eviction of a queued pre-search set "down to its validated-needed minimum"** (panel
  wording). With pages unused under the lock, the set simply drops them before the queue (D8).
- *Pass 5:* **The `stmt_clusters` harness option** (v1 D11). On a 20,000-row graph it cannot fail
  (clusters of ≤ 100 vertices), and the default shape already overlaps heavily (low `f`). The existing positional
  `n` gives the shape that can fail.

## Residual risks

1. **The W2 gate depends on `f`, and the harness flatters it.** Its 20,000-row graph puts `f_vec`
   near 0.15, where the gate is borderline (0.27–0.41 with W1); on a large graph with spread
   statements the estimate is about 0.6. The product's `f` is unmeasured (Open question 2).
2. **Lock hold falls modestly at low overlap** (about 0.85–0.9 of W0): every linking read stays
   under the lock, one storage read per distinct item, plus proof CPU. D5 is the lever.
3. **Plain proof and guard read sets are read-committed and cached at first touch.** A concurrent
   writer can remove or prune a witness after our read without touching a vertex we write: we drop
   `u→v` because `x→v` was live, both commit, and `v` can be orphaned (invariant 1). The orphan
   guards (`has_other_live_in`, sole-in-edge protection) decide from the same cached liveness.
   Row-wise has this for one row's window; Stage A widens it to the statement. The fix (lock the
   self rows the decision relied on) is Open decision 2.
4. **Lock cycles.** Key-ordered write-back is deadlock-free only for working sets that write back
   in one sub-batch and hold no earlier locks on the index. Flushes, pass-1 removals, base-row puts
   and earlier statements all hold locks to commit, so two flushing writers can wait on each other.
   Deadlock detection is off, so the cycle stalls one second and ends in `TimedOut` (claim 22).
   Flushes happen under budget pressure, when concurrency is highest. Measured, not prevented
   (Open decision 3).
5. **Budget overrun** up to 16 MiB per concurrent working set, counted, not refused; queued
   transaction-time committers hold their vector cells while they wait.
6. **A4 depends on an internal RocksDB header** (`cache/cache_reservation_manager.h`).
7. **The first-write test** reads `dirty_relations`, which some index writers do not mark (claim 14).
   Harmless if the condition is conservative (Open question 1).
8. **Vertices with many ignored rows** make large pages; bytes are charged, and the 4,096-row scan
   limit applies to proofs, but not to search page-in, as today.
9. **Proof CPU stays.** 340 / 460 µs per row on `CompoundKey`; it bounds the gain at any `f`
   (Open decision 4).
10. **More retryable conflicts** on plain statements under concurrent deletes (D3), where row-wise
    reads were microseconds apart. Rate reported by the concurrency tests.
11. **Pre-existing, outside Stage A:** with `extend_candidates: true`, the heuristic fallback shrink
    can write a live forward row with no reverse row (claim 9). Report as a separate fix.

## Batches = review units

Each batch merges to `main` behind the option, default `row_wise`; flipping the default is the
owner's decision after the W2 gates, not part of these batches.

| Commit | Contents | Gate to merge |
|---|---|---|
| **A0** | Test hooks and counters (D11): level source, candidate recorder, conflict-key audit, failpoints; harness counter and `f` printout. No behaviour change | Existing suites; harness output unchanged with hooks off |
| **A1** | Refactor, no behaviour change: `HnswAdjacency` with tri-state `edge_state` and the shared charging wrapper; generic proof, guards and fast drop; shrink split; `hnsw_put_inner` split into `classify_and_remove` (counter-wrapped) and `insert_vector`; incremental search and selection generic over the view; injection entry; two-pass row-wise mode | Existing suites; byte-identical index rows against A0 with fixed levels on the churn fixtures; scan-limit boundary test |
| **A2** | `working_set.rs`: slots, slab, pages (row lists, self-row-only pages, `added`), probes, page-in, missing-vector rule, budget, cap, eviction, flush, RAII release, write-back; unit tests on Mem. Not wired | Unit tests; E3 at module level |
| **A3** | Plain relations: D1 eligibility (snapshot flag), D6 two passes and repeat switch, D9, wiring behind the option | E1–E3, oracle parity, shapes, multi-transaction errors, plain concurrency, crash; gates reported |
| **A4** | Charging into `RocksMemoryResources`: bridge reservation, retained handle, `cross-instance-memory.md` amendment; `mnestic-rocks` publishes before the engine re-pins | Budget tests on RocksDB with a shared handle; existing storage suite |
| **B1** | Transaction-time commits: pre-search on the working set (with precomputed shrinks and fast drops), page drop before the queue, under-lock entry point and page reads, write-back before triggers; shadow untouched | Transaction-time suites, E1 on tt, the between-pre-search-and-lock and three-committer tests, crash in the section, oracle parity on tt |
| **B2** | Gate run and record: three shapes, two seeds, 384 and 1,536, RocksDB and Mem, measured `f`; reference benchmark | The W2 gates as stated above |

## Open questions

1. Is the plan's first-write condition needed for correctness? A later statement's page-in sees
   the transaction's own earlier writes (claim 16); no dependency was found. Kept as specified.
2. What is `f` for MindGraph page writes? Cheap to measure before Stage A exists: on today's code,
   the transaction-time pre-search's `vec_fetch_keys` over the plain path's, on the same rows,
   estimates `f_vec` (0.15 on the harness). Run it on a replay of MindGraph pages.
3. Can the bridge use RocksDB's internal cache-reservation class without patching the vendored tree?

## Open decisions

Requirement changes surfaced by the panel or Pass 5; not applied.

1. **Which shape decides the W2 gate.** On the default harness the gate is borderline; on a large
   graph it is expected to fail; the reference upsert phase is the product proxy. Recommended:
   decide on measured `f` against the break-even band, with the reference benchmark as the
   product reading.
2. **Read-set locking on plain relations** (closes Risk 3). At write-back, `get_for_update` the self
   row of every non-dirty vertex whose liveness a proof or guard relied on; its cost would be
   counted by `hnsw.ws_readset_locks`. Beyond today's row-wise guarantee, and adds locks (Risk 4).
3. **Deadlock detection for working-set transactions** (`deadlock_detect = true`): turns Risk 4's
   one-second stall into an immediate retryable error, at the cost of detection on every lock wait.
4. **A slot-based path proof**, sorting by `enc` (which orders as `CompoundKey`), to cut the
   340 / 460 µs proof CPU that bounds the gain at any `f`. Raises the reachable gain; widens the
   refactor of the hardest code.
5. **Defer A4** (plan invariant 5) until D5: the process counter bounds working-set memory
   meanwhile, and the internal-header dependency (Risk 6) waits for a RocksDB upgrade.
