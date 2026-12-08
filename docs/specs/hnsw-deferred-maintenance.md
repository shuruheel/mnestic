# HNSW Optional Deferred Maintenance (W4 / D6)

**Version:** v3, 2026-12-07.
**Status:** APPROVED (owner decision 2026-12-07, option B: defer only inserts). Supersedes v2 (APPROVED 2026-12-02), whose "suppressed vertex" design lost committed rows.
**Tracks:** Mnestic W4 / D6 (`docs/plans/mnestic-write-path.md` §Decisions D6, D8).
**Base:** mnestic 0.21.0 (`7426043c`), branch `fix/w4-review`.

---

## 1. Decision (2026-12-07)

### What v2 did and why it was replaced

v2 deferred every kind of write. A delete or a replacement wrote a PENDING record and left the old graph vertex in place; searches and later graph edits treated that vertex as "suppressed": walked through, never scored, never linked to, skipped by removal repair. Two independent reviews found that this loses committed rows. Each case below had a failing test:

1. **Edgeless vertices.** When everything an insert could reach was suppressed, the insert wrote a vertex with no edges. A cap-fallback insert behind a suppressed entry point was missing from search in 19–20 of 20 trials; draining after re-embedding every row of a small index left 1–3 rows permanently unreachable (the synchronous control kept all of them).
2. **Orphaned pending row.** A row re-written with an unchanged vector kept its graph vertex but lost its in-neighbours (repair skipped it), and the drain's "same vector hash, nothing to do" shortcut never relinked it.
3. **Orphaned live rows.** Repair that skips suppressed neighbours can cut off untouched live vertices (path ep → S → V → B with S and V both pending deletes).
4. **TxTime at the cap** (a reviewer's claim, confirmed by a v3 test on mem). A multi-row transaction-time commit at the cap read neighbour vectors from base rows the commit had already overwritten and failed with `corrupt HNSW vector subindex`.

The two reviews split on how to fix it. The owner chose option B: never leave a stale vertex in the graph.

### Why deferring only inserts is enough

- Synchronous deletes are cheap: measured on this machine under load, a synchronous delete costs 0.83 ms p50 at 40k rows and 2.08 ms at 400k (inserts 1.88 / 12.3 ms, replacements 2.65 / 14.5 ms).
- The write-latency gate (§9) is about upserts, and in the benchmark an upsert is the insert of a new key. Inserts are what deferred maintenance makes cheap; a delete does not need it.
- With no stale vertex in the graph, every graph operation stays the ordinary synchronous one, and all of the suppressed-vertex code goes away.

A replacement of a row that is already in the graph pays one synchronous removal (about the cost of a delete) and defers the new vectors.

## 2. The invariant

For a deferred index, each base key `K` is in exactly one of:

- **the graph**: every indexed sub-vector of `K` is a vertex, with the vector the base row holds;
- **PENDING**: one record holding every indexed sub-vector of `K`'s current row;
- **neither**: `K` has no row, its row fails `index_filter`, or it has no valid vector.

Never both. The graph therefore never contains a vertex whose base row says something else, and searches, inserts, removals, repairs and the drain are the ordinary synchronous v2 operations.

## 3. Configuration and catalog

### 3.1 Options (`::hnsw create`)

Deferred maintenance is opt-in, per index, off by default, and set at create time.

| Option | Type | Default | Validation |
|---|---|---|---|
| `deferred_maintenance` | bool | `false` | Non-boolean literals rejected. |
| `pending_cap` | positive integer | `512` when deferred, else not allowed | `1 <= pending_cap <= 4096`. Giving `pending_cap` without `deferred_maintenance: true` is an error. |

Deferred maintenance requires layout v2. If the environment forces v1 (`MNESTIC_HNSW_LAYOUT_V2=0` or `MNESTIC_HNSW_LAYOUT_VERSION=1`), `::hnsw create` with `deferred_maintenance: true` fails. `::reindex` keeps both options.

### 3.2 Manifest

`HnswIndexManifest` gains two trailing fields after `layout_version` (`deferred_maintenance: bool`, `pending_cap: u32`, both `#[serde(default)]`), so legacy positional catalogs still decode. `validate_deferred_config()` requires layout v2 and a valid cap when deferred, and is checked on create, read, write, reindex and verify.

### 3.3 Downgrade gate: layout 3 on disk

In memory a deferred index is layout 2 with `deferred_maintenance: true`. On disk its manifest is written with `layout_version = 3` (`HNSW_LAYOUT_V2_DEFERRED`); non-deferred indexes keep 2, so their encoding is unchanged. Engines without deferred maintenance (0.21.0 and earlier) refuse any layout above 2 ("unsupported HNSW layout version 3; upgrade mnestic"), so an older engine fails loudly instead of reading the graph without its PENDING rows. To go back to 0.21.0: drain (`Db::drain_hnsw_pending(None)`), then drop every deferred index (or recreate it without `deferred_maintenance`) before opening the database with the older engine.

`::indices` reports `layout_version: 2` plus `deferred_maintenance` and `pending_cap`.

## 4. PENDING records

### 4.1 Key space

Layout v2 splits the index relation by a leading tag: `OUT` (layer ≤ 0), canary (1), `REV` (2). PENDING records use tag 3: key `[RelationId][encode(3)][encode(tuple_key…)]`, one record per base key. The v2 `OUT` and `REV` range scans end below tag 3 and never see them; `clear_index_relation` (`::reindex`, drop) removes them with the rest of the index. The v1 read view of a v2 index skips them.

### 4.2 Value

Little-endian, fixed header then entries:

```text
0   1  version   0x02 (0x01, with u16 counts, was pre-release and is now corruption)
1   1  op        0x01 (the only value; 0x02 was a pre-release delete record and is now corruption)
2   1  dtype     0x00 F32, 0x01 F64 (must match the manifest)
3   1  reserved  0
4   4  vec_count u32, >= 1 (a list field may hold more than 65,535 vectors)
8   4  vec_dim   u32 (must match the manifest)
12  8  commit_tt i64 (0 on plain relations; diagnostics only)
20  …  vec_count entries: field u16, sub_idx i32 (-1 for a single vector), vec_dim raw elements
```

Encode checks every narrowing conversion; decode checks version, op, reserved byte, dtype, dimension, `vec_count >= 1` and the exact length, and fails loudly on any mismatch. A 384-dim F32 row with one vector is 1,562 bytes.

## 5. Write path

Live writes route through deferred maintenance; internal maintenance (shadow builds, off-lock build catch-up, the cap fallback and the drain) uses the synchronous entry points and never writes PENDING.

### 5.1 Rules

For a changed base row `K` (old row `old`, new row `new`), with `entries` = the indexed sub-vectors of `new` if it passes `index_filter`, else none:

| Where `K` is | `entries` non-empty | `entries` empty (delete, leaves filter, no valid vector) |
|---|---|---|
| neither | write PENDING (new slot), or insert synchronously at the cap | nothing |
| graph | remove every graph vertex of `K` synchronously (v2 removal and repair), then write PENDING (new slot) or insert synchronously at the cap | remove every graph vertex of `K` synchronously |
| PENDING | overwrite the record (no new slot) | delete the record; its slot is released when the transaction commits |

- **Unchanged vectors and filter outcome:** nothing to do (`K` stays where it is, and a PENDING record still matches the row).
- **Where `K` is comes from storage, never from the filter.** `K` is "PENDING" when its record exists in the transaction's view; otherwise any graph vertices are found by the layer-0 prefix scan the removal does (a no-op when there are none). `index_filter` is evaluated only on the new row, to decide whether to add it. Re-evaluating it on the old row would be wrong for a time-dependent filter (`exp > now()`): a row written while the filter held and deleted or replaced after it stopped holding would leave its PENDING record or graph vertex behind. So a `:rm` of a row that never passed the filter costs one lookup and one empty prefix scan, and takes no slot.
- Several writes to one key in a statement or transaction each see the previous one's effect (the record is keyed by the base key), so insert → replace → delete leaves nothing behind.
- Every deferred write is bracketed by `hnsw_mutations_incomplete`, like synchronous maintenance; PENDING is written in the same storage transaction as the base row.

### 5.2 Plain relations

`stored.rs` runs index maintenance for a row before writing the base row, so when `K` is removed from the graph its neighbours' base rows still agree with the graph. The statement's shared vector cache evicts `K`'s old row before and after the removal.

### 5.3 Transaction-time relations

`stamp_pending_tt_writes` writes the whole commit's new rows before index maintenance, so the base relation no longer holds the old vector of a neighbour that the same commit changes. `maintain_tt_hnsw_deferred` therefore works per index on the whole batch, as the synchronous path does:

1. classify each changed key by what is stored (PENDING record or not) and compute its entries from the new row;
2. seed one vector cache with the old rows of every graph key in the batch, remove all their graph vertices, then evict those old rows;
3. write, overwrite or delete PENDING records, or insert synchronously at the cap, reading current rows.

`prewarm_tt_hnsw_outside_lock` skips deferred indexes (their inserts are mostly deferred, so a presearch is wasted work).

### 5.4 Cap and counter

No pending count is stored on disk (it would be a write hotspot). `HnswDeferredState` on `Db` keeps one counter per index:

- **Lazy init:** the first writer after open counts the PENDING keys once, under a per-index mutex.
- **Relative updates only** (never an absolute store): `+1` when a transaction reserves a slot for a new record (compare-and-swap while below `pending_cap`); `-reserved` when that transaction aborts or is dropped; `-released` after a transaction that deleted PENDING records commits (pending-only rows deleted or leaving the index, `::reindex`); `-drained` after a drain sub-batch commits. Every decrement follows the commit that removed the records, so the counter is never below the on-disk count and the on-disk count never exceeds the cap.
- **At the cap:** the write inserts synchronously into the graph (an ordinary v2 insert: the graph holds no stale vertex) and asks for a drain.
- **Drain trigger:** a transaction that writes a new PENDING record, or hits the cap, marks the index for automatic upkeep on commit. With the background worker (§7.1) any pending row marks it; where upkeep runs on the caller's thread (wasm32, a `Db` built with `Db::new` directly) the count must reach `max(pending_cap / 2, 1)`, so that scripts pay for a drain rarely.

## 6. Read path

`:as_of` searches on transaction-time relations scan the base relation at that time and never read the index, so they are unaffected.

A current search on a deferred index:

1. **Exact PENDING scan.** One range scan over tag 3, scoring every inline vector with the W1 fused kernels (same arithmetic as `VectorCache`), applying `radius`. Without a query filter it keeps the `k` nearest; with one it keeps every candidate (at most `pending_cap` rows) so the filter cannot starve them.
2. **Graph search.** The ordinary v2 search. An empty graph returns no candidates instead of returning early when PENDING has some.
3. **Merge.** The two candidate sets are disjoint by base key (the invariant), so they are concatenated, sorted by `(distance, key)`, truncated to `k` when unfiltered, joined to the base rows and filtered. The filtered-exact fallback (`hnsw_filtered_exact`) scans the base relation and so covers pending rows too.

A search inside a transaction reads that transaction's own PENDING records and graph edits (read-your-writes).

## 7. Drain

### 7.1 Scheduling (background worker, owner decision 2026-12-07)

Automatic upkeep runs on one background thread per `Db` (`mnestic-hnsw-drain`), never on the caller's thread:

- **Started lazily.** No thread exists until a deferred index first wants draining; a `Db` with no deferred index never starts one. The `new_cozo_*` constructors install the spawner; after a script, a multi-statement commit, a governed-transaction commit or a hybrid search, `maintain_hnsw_pending` only makes sure the worker runs.
- **Woken by `want()`.** A committing transaction that wrote a PENDING record marks its index, which signals a condvar. The worker takes the marked indexes and drains each by up to `max(pending_cap / 2, 1)` rows per round in sub-batches (§7.2); an index that may have more is marked again, so the worker empties PENDING without further writes, then parks.
- **Off switch.** `Db::set_hnsw_deferred_upkeep(false)` stops automatic draining (the worker stops between sub-batches and parks); an index whose drain it interrupted stays marked, so turning upkeep back on resumes that drain without another write. `Db::drain_hnsw_pending(max_rows)` stays a synchronous call on the caller's thread, for hosts that schedule draining themselves; if the worker is draining the same index it waits its turn, so it returns with the index drained. The worker skips an index another drain holds; that drain's end marks the index again, so rows it leaves pending (a `max_rows` budget) are still drained.
- **Errors.** A failed drain, or one that panics, is logged with the `hnsw.deferred_upkeep:` prefix and backs that index off for 30 s; it never reaches an unrelated caller, and a panic neither ends the worker nor reaches the caller of a committed script on the caller-thread fallback. A conflict on RocksDB ends that index's drain quietly (the rows stay pending and searchable).
- **Shutdown.** Every user handle (clone) of a `Db` shares one `HnswUpkeepLink`; the worker runs on its own `Db` clone carrying a separate, inert link, so it never keeps the user's handles alive. When the last user handle is dropped, the link stops the worker, which finishes the sub-batch in progress (at most `DRAIN_BATCH_TIME` plus a commit) and exits; the drop joins it, then the worker's clone is dropped and the storage closes. A sub-batch is a complete transaction, so an interrupted drain leaves a consistent database: the next open counts the PENDING records on disk.
- **Fallback.** On wasm32 (no threads), and for a `Db` built with `Db::new` directly, upkeep runs on the caller's thread after the script, from half the cap, with a thread-local re-entrancy guard, as before.

Because the drain runs in the background, the pending count and the graph change while scripts run; results never depend on it (pending rows are searched exactly). Code that inspects the index at a precise moment (tests, diagnostics) should turn automatic upkeep off or drain explicitly.

### 7.2 One sub-batch

Each sub-batch is its own write transaction:

1. read up to `DRAIN_BATCH_SIZE` (32) PENDING records (`DRAIN_BATCH_SIZE_TT`, 16, on transaction-time relations);
2. for each record, insert every sub-vector with the ordinary synchronous v2 insert (the key has no graph vertex), using the inline vectors (no base-row read for the drained key), then delete the record; stop after the record that takes the sub-batch past `DRAIN_BATCH_TIME` (20 ms), always folding in at least one;
3. commit, then subtract the number drained from the counter (and on transaction-time relations invalidate the recent-mutation tracker).

### 7.3 Lock order

Per sub-batch, the same order as a writing script:

1. writer admission (`admit_writer`: shared on RocksDB, exclusive on single-writer backends);
2. the base relation's lock, **exclusive** (writers of that relation take it shared, so they wait for one sub-batch instead of failing on a conflict);
3. transaction-time relations only: `tt_commit_queue`, then `tt_commit_lock`;
4. open the write transaction (after the locks, so on mem/SQLite it takes the store-wide write lock last and has a fresh view);
5. drop the transaction before releasing the locks.

Writers to the relation (and, on transaction-time relations, every transaction-time committer, through `tt_commit_lock`) wait for at most one sub-batch: the row and time bounds keep that short even on a large graph, where one insert takes ~13 ms at 400k rows. The index is re-resolved from the catalog in each sub-batch; a dropped or rebuilt index is skipped. A per-index in-process guard stops two drains of one index from running at once. Conflicts on RocksDB end the drain quietly (the rows stay pending).

## 8. Verify, reindex, shadow builds

- **`::reindex`** clears the index relation (PENDING included), rebuilds the graph from the base relation with nothing pending, keeps the deferred options, and releases the cleared records from the counter on commit.
- **`::hnsw verify <rel>:<idx>`** (the read-only integrity check, `docs/specs/hnsw-integrity-verification.md` §7) knows PENDING records: pending rows are not missing vertices, and it reports `hnsw.pending_in_graph` (a key with a graph vertex and a PENDING record), `hnsw.pending_stale` (a record whose vectors differ from its base row's), `hnsw.pending_without_row`, `hnsw.pending_unexpected` (a record on a non-deferred index), `hnsw.pending_over_cap` (warning) and `hnsw.undecodable`; the summary counts `pending_records`. It does not re-evaluate the index filter (it may be time-dependent). Tests use the same check through `verify_hnsw_index`.
- **Shadow (online) and off-lock builds** use the synchronous entry points and publish with nothing pending; live writes after publication defer.

## 9. Targets and measurements

### 9.1 Gate (unchanged)

Deferred maintenance stays opt-in until all four parts pass on `hnsw_ab` and the reference benchmark:

1. Single-row new-key upsert p50 ≤ 0.5 ms at 40k rows and ≤ 1.0 ms at 400k (384-dim), and mixed-phase write p99 well below synchronous v2.
2. Query p99 at the cap under 20 writes/s at 400k ≤ 2× quiet p99; exact-scan overhead at `pending_cap = 512` ≤ 2 ms (384-dim) / 4 ms (1,536-dim).
3. Read-your-writes on every path: insert, replace, delete, filter enter/leave, cap fallback, concurrent drain.
4. Recall@10 within run-to-run noise of synchronous v2 at ef 16–128, with zero bottom-layer orphans and 100% self-recall.

### 9.2 Status (2026-12-07)

Part 1's p50 targets are met back-to-back with the background drain running (§11.1). Parts 2 and 4 were not re-measured for v3; part 3 is covered by the tests (§10).

## 10. Invariants

1. **Search completeness:** every committed row is found by every search that starts after its commit, whether it is in PENDING or in the graph.
2. **Atomicity:** base rows, graph edits and PENDING records commit together; an interrupted mutation blocks commit (`hnsw_mutations_incomplete`); a drain commits its graph inserts and PENDING deletes together.
3. **Cap:** reaching `pending_cap` changes write cost, never results.
4. **Disjointness:** no key is both in the graph and in PENDING (§2).
5. **Compatibility:** existing manifests read as `deferred_maintenance = false`; non-deferred indexes are written exactly as before; deferred ones are written as layout 3 (§3.3).
6. **Bounded memory:** the read path streams PENDING; a drain sub-batch holds at most `DRAIN_BATCH_SIZE` records.

### Tests

`cozo-core/src/runtime/hnsw/deferred_tests.rs`, `deferred_invariant_tests.rs` and `deferred_review_tests.rs` cover, on mem and SQLite (and RocksDB where built): configuration and manifest compatibility; empty graph with pending rows; deleting the entry point and its neighbours then cap-fallback inserts with `extend_candidates`; insert → replace → delete before drain; replacing a graph row then draining; list fields shrinking, growing and reordering in the graph and in PENDING; `index_filter` enter/leave for graph and pending rows; transaction-time multi-row replace and retract below and at the cap; `:as_of` across drains; `::reindex`; automatic upkeep; reopen with PENDING on disk; aborted transactions (the counter equals the on-disk count after each scenario); re-embedding every row of a small index (m 2 and 16) then draining; RocksDB writers beside a drain loop; the review probes (cap fallback behind a deleted entry point, every graph row replaced, same-vector rewrite, time-dependent filter, more than 65,535 sub-vectors); and the background worker (it empties PENDING without further writes; with upkeep off nothing drains and no thread starts; no thread without a deferred index; no write pays for a 256-row drain; dropping the last handle while it drains returns promptly and the reopened database is consistent). `verify/corpus.rs` P0–P6 cover `::hnsw verify` on deferred indexes. Each checks the verifier (which asserts disjointness), connectivity after draining, and self-recall.

## 11. Measurements

### 11.1 Background drain, 32/16-row and 20 ms sub-batches (2026-12-07, round 3)

`cozo-core/examples/hnsw_deferred_latency.rs`, release build, RocksDB, 384-dim clustered vectors, Cosine, m 16, ef_construction 50, `pending_cap` 512, automatic upkeep on (the background worker drains while the writer runs). Load average 2.8–5.6 during the runs (shared machine).

Back-to-back single-row scripts (`latency` mode: 1,000 per phase, synchronous and deferred relations alternating; the deferred relation is drained, untimed, between phases):

| Rows | Operation | Synchronous p50 / p99 / max | Deferred p50 / p99 / max |
|---:|---|---:|---:|
| 40k | insert, new key | 2.68 / 5.71 / 8.5 ms | **0.31** / 3.85 / 5.9 ms |
| 40k | replace a graph row | 3.36 / 7.21 / 10.4 ms | 1.07 / 4.44 / 6.7 ms |
| 40k | delete | 0.87 / 3.31 / 5.4 ms | 0.88 / 3.11 / 6.0 ms |
| 400k | insert, new key | 15.5 / 26.0 / 27.9 ms | **0.50** / 11.9 / 15.9 ms |
| 400k | replace a graph row | 18.0 / 28.3 / 35.6 ms | 2.88 / 14.2 / 17.6 ms |
| 400k | delete | 1.66 / 7.63 / 12.0 ms | 1.64 / 8.01 / 11.6 ms |

A sustained 20 writes/s for 60 s (`sustain` mode; inserts of new keys and replacements alternating), with the worker draining:

| Rows | Insert p50 / p99 / max | Replace p50 / p99 / max | Backlog left at the end | Drain throughput |
|---:|---:|---:|---:|---:|
| 40k | 0.61 / 0.80 / 1.1 ms | 1.51 / 2.99 / 8.0 ms | 1 row | 618 rows/s |
| 400k | 0.55 / 0.79 / 1.4 ms | 2.42 / 9.60 / 19.9 ms | 1 row | 88 rows/s |

Drain throughput is a synchronous `drain_hnsw_pending` of 512 pending rows through the same sub-batches. Findings:

- No write pays for a drain any more: the slowest write in any phase is 19.9 ms, against 2.7–2.9 s for the script that drained 256 rows in the v3 measurement below. A writer waits for at most one sub-batch, which the 20 ms budget bounds (at 400k a sub-batch is one or two inserts of ~11–13 ms each).
- The drain keeps up with 20 writes/s at both sizes (one row left when the writer stopped), with ample margin at 400k (88 rows/s drained against 10 new pending rows/s).
- The time budget costs little throughput at 400k: 88 rows/s is ~11 ms per row, about the cost of the insert itself. 20 ms stays.
- Insert p50 meets the gate back-to-back (0.31 ms at 40k, 0.50 ms at 400k, at its limit and under load); in the paced run it was 0.55–0.61 ms at both sizes, above the 40k target. The paced run sleeps between scripts, so caches and CPU frequency are colder; it was not investigated further.

### 11.2 v3, upkeep on the caller's thread (2026-12-07, round 1, superseded)

Same harness, 1,000 single-row scripts per phase, upkeep after scripts on the caller's thread, 64/32-row sub-batches. Load average 2.7–4.6.

| Rows | Operation | Synchronous p50 / p99 | Deferred p50 / p99 |
|---:|---|---:|---:|
| 40k | insert, new key | 1.74 / 4.24 ms | 0.13 / 0.35 ms |
| 40k | replace | 2.41 / 5.37 ms | 0.87 / 2.85 ms |
| 40k | delete | 0.77 / 3.02 ms | 0.76 / 2.90 ms |
| 400k | insert, new key | 13.5 / 127 ms | 0.34 / 0.51 ms |
| 400k | replace | 14.5 / 25.5 ms | 2.48 / 12.0 ms |
| 400k | delete | 1.53 / 7.91 ms | 1.54 / 8.16 ms |

One script in 256 drained 256 rows on the caller's thread: deferred insert mean 8.07 ms and max 2,695 ms at 400k (replace max 2,881 ms). The batch-size sweep (one writer beside a drain loop at 40k, load 11–21) showed writer p99 tracking the sub-batch time: 96 ms at 64 rows, 60–63 ms at 32, 35–38 ms at 16, 24–25 ms at 8, at 590–604, 530–548, 470–505 and 385–414 rows/s of drain throughput. That led to the row-and-time bound of §7.2.

## 12. Owner decisions

- 2026-12-02: `pending_cap` default 512 (max 4096); create-time only; inline vectors in PENDING; automatic drain of `pending_cap / 2` rows in 64-row sub-batches (32 on transaction-time relations).
- 2026-12-07: option B, defer only inserts (§1). Deletes and the removal half of a replacement are synchronous; the suppressed-vertex design is withdrawn.
- 2026-12-07: automatic upkeep moves to one background worker per `Db` (§7.1).
- 2026-12-07 (delegated to the coordinator): drain sub-batches are bounded by rows and time: at most 32 rows (16 on transaction-time relations) and about 20 ms (§7.2).

## Status log

- 2026-12-02 DRAFT v1, adversarial review, DRAFT v2, APPROVED.
- 2026-12-06 Implementation rebased on 0.21.0; review fixes (layout 3 on disk, drain lock order, `::indices` fields).
- 2026-12-07 Two external reviews found committed rows lost by the suppressed-vertex design (§1). Owner chose option B. v3: invariant §2, write rules §5, plain read path §6, drain §7; PENDING delete records removed.
- 2026-12-07 Review round 2: removals follow stored state, not a (possibly time-dependent) filter (§5.1); PENDING counts widened to u32 (§4.2).
- 2026-12-07 Round 3: rebased on `::hnsw verify` (#133), which now checks PENDING (§8); background drain worker (§7.1); sub-batches bounded by rows and time (§7.2); measurements §11.1.
