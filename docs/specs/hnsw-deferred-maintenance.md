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
- **Drain trigger:** a transaction that takes the count to `max(pending_cap / 2, 1)` or more, or hits the cap, marks the index for after-script upkeep on commit.

## 6. Read path

`:as_of` searches on transaction-time relations scan the base relation at that time and never read the index, so they are unaffected.

A current search on a deferred index:

1. **Exact PENDING scan.** One range scan over tag 3, scoring every inline vector with the W1 fused kernels (same arithmetic as `VectorCache`), applying `radius`. Without a query filter it keeps the `k` nearest; with one it keeps every candidate (at most `pending_cap` rows) so the filter cannot starve them.
2. **Graph search.** The ordinary v2 search. An empty graph returns no candidates instead of returning early when PENDING has some.
3. **Merge.** The two candidate sets are disjoint by base key (the invariant), so they are concatenated, sorted by `(distance, key)`, truncated to `k` when unfiltered, joined to the base rows and filtered. The filtered-exact fallback (`hnsw_filtered_exact`) scans the base relation and so covers pending rows too.

A search inside a transaction reads that transaction's own PENDING records and graph edits (read-your-writes).

## 7. Drain

### 7.1 Scheduling

No background threads (same pattern as D8's persisted full-text totals). After a script, a multi-statement commit, a governed-transaction commit or a hybrid search, `maintain_hnsw_pending` drains each index marked for upkeep by up to `max(pending_cap / 2, 1)` rows, outside any caller transaction, with a thread-local re-entrancy guard. A failed automatic drain is logged and backs off for 30 s; it never fails the caller. Hosts can turn automatic upkeep off (`Db::set_hnsw_deferred_upkeep(false)`) and call `Db::drain_hnsw_pending(max_rows)` themselves.

For a multi-statement transaction the automatic drain runs on the transaction's worker thread after the commit has been reported, so `MultiTransaction::commit()` can return while that drain is still running. Results never depend on it (pending rows are searched exactly), but the pending count and the graph can still change for a moment after `commit()` returns, and the drain holds the relation's lock for each sub-batch. Code that inspects the index right after a commit (tests, diagnostics) should turn automatic upkeep off or drain explicitly.

### 7.2 One sub-batch

Each sub-batch is its own write transaction:

1. read up to `DRAIN_BATCH_SIZE` (64) PENDING records (`DRAIN_BATCH_SIZE_TT`, 32, on transaction-time relations);
2. for each record, insert every sub-vector with the ordinary synchronous v2 insert (the key has no graph vertex), using the inline vectors (no base-row read for the drained key), then delete the record;
3. commit, then subtract the number drained from the counter (and on transaction-time relations invalidate the recent-mutation tracker).

### 7.3 Lock order

Per sub-batch, the same order as a writing script:

1. writer admission (`admit_writer`: shared on RocksDB, exclusive on single-writer backends);
2. the base relation's lock, **exclusive** (writers of that relation take it shared, so they wait for one sub-batch instead of failing on a conflict);
3. transaction-time relations only: `tt_commit_queue`, then `tt_commit_lock`;
4. open the write transaction (after the locks, so on mem/SQLite it takes the store-wide write lock last and has a fresh view);
5. drop the transaction before releasing the locks.

The index is re-resolved from the catalog in each sub-batch; a dropped or rebuilt index is skipped. A per-index in-process guard stops two drains of one index from running at once. Conflicts on RocksDB end the drain quietly (the rows stay pending).

## 8. Verify, reindex, shadow builds

- **`::reindex`** clears the index relation (PENDING included), rebuilds the graph from the base relation with nothing pending, keeps the deferred options, and releases the cleared records from the counter on commit.
- **`verify_hnsw_index_v2`** (test and diagnostic use) on a deferred index: every PENDING record decodes, their number is at most `pending_cap`, **no key has both a graph vertex (any layer) and a PENDING record**, the layer-0 vertex set equals the indexed base vectors of keys that are not pending, and each PENDING record holds exactly its base row's indexed vectors. A PENDING record on a non-deferred index is an error. The usual checks (edges, `REV` parity, canary, `diverse_prefix`, orphans, reachability) are unchanged.
- **Shadow (online) and off-lock builds** use the synchronous entry points and publish with nothing pending; live writes after publication defer.

## 9. Targets and measurements

### 9.1 Gate (unchanged)

Deferred maintenance stays opt-in until all four parts pass on `hnsw_ab` and the reference benchmark:

1. Single-row new-key upsert p50 ≤ 0.5 ms at 40k rows and ≤ 1.0 ms at 400k (384-dim), and mixed-phase write p99 well below synchronous v2.
2. Query p99 at the cap under 20 writes/s at 400k ≤ 2× quiet p99; exact-scan overhead at `pending_cap = 512` ≤ 2 ms (384-dim) / 4 ms (1,536-dim).
3. Read-your-writes on every path: insert, replace, delete, filter enter/leave, cap fallback, concurrent drain.
4. Recall@10 within run-to-run noise of synchronous v2 at ef 16–128, with zero bottom-layer orphans and 100% self-recall.

### 9.2 Status (2026-12-07)

Part 1's p50 targets are met (§11). Parts 2 and 4 were not re-measured for v3; part 3 is covered by the tests (§10).

## 10. Invariants

1. **Search completeness:** every committed row is found by every search that starts after its commit, whether it is in PENDING or in the graph.
2. **Atomicity:** base rows, graph edits and PENDING records commit together; an interrupted mutation blocks commit (`hnsw_mutations_incomplete`); a drain commits its graph inserts and PENDING deletes together.
3. **Cap:** reaching `pending_cap` changes write cost, never results.
4. **Disjointness:** no key is both in the graph and in PENDING (§2).
5. **Compatibility:** existing manifests read as `deferred_maintenance = false`; non-deferred indexes are written exactly as before; deferred ones are written as layout 3 (§3.3).
6. **Bounded memory:** the read path streams PENDING; a drain sub-batch holds at most `DRAIN_BATCH_SIZE` records.

### Tests

`cozo-core/src/runtime/hnsw/deferred_tests.rs`, `deferred_invariant_tests.rs` and `deferred_review_tests.rs` cover, on mem and SQLite (and RocksDB where built): configuration and manifest compatibility; empty graph with pending rows; deleting the entry point and its neighbours then cap-fallback inserts with `extend_candidates`; insert → replace → delete before drain; replacing a graph row then draining; list fields shrinking, growing and reordering in the graph and in PENDING; `index_filter` enter/leave for graph and pending rows; transaction-time multi-row replace and retract below and at the cap; `:as_of` across drains; `::reindex`; automatic upkeep; reopen with PENDING on disk; aborted transactions (the counter equals the on-disk count after each scenario); re-embedding every row of a small index (m 2 and 16) then draining; RocksDB writers beside a drain loop; and the review probes (cap fallback behind a deleted entry point, every graph row replaced, same-vector rewrite). Each checks the verifier (which asserts disjointness), connectivity after draining, and self-recall.

## 11. Measurements (2026-12-07)

`cozo-core/examples/hnsw_deferred_latency.rs`, release build, RocksDB, 384-dim clustered vectors, Cosine, m 16, ef_construction 50, `pending_cap` 512, automatic upkeep on. Synchronous and deferred indexes on the same data in the same process, phases alternating between them; 1,000 single-row scripts per phase; the deferred relation is drained (untimed) between phases. The machine was shared: load average 2.7–4.3 during the 40k run and 2.9–4.3 during the 400k run.

| Rows | Operation | Synchronous p50 / p99 | Deferred p50 / p99 | Deferred mean / max |
|---:|---|---:|---:|---:|
| 40k | insert, new key | 1.74 / 4.24 ms | **0.13** / 0.35 ms | 1.45 ms / — |
| 40k | replace a graph row | 2.41 / 5.37 ms | 0.87 / 2.85 ms | 2.21 ms / — |
| 40k | delete | 0.77 / 3.02 ms | 0.76 / 2.90 ms | 0.88 ms / — |
| 400k | insert, new key | 13.5 / 127 ms | **0.34** / 0.51 ms | 8.07 / 2,695 ms |
| 400k | replace a graph row | 14.5 / 25.5 ms | 2.48 / 12.0 ms | 11.6 / 2,881 ms |
| 400k | delete | 1.53 / 7.91 ms | 1.54 / 8.16 ms | 2.05 / 11.0 ms |

The gate's p50 targets (≤ 0.5 ms at 40k, ≤ 1 ms at 400k) hold. Deletes cost the same as synchronous ones, as designed. The deferred mean and max include the automatic drain: one script in 256 drains 256 rows on the caller's thread after its transaction (2.7–2.9 s at 400k), so the mean is close to synchronous and the tail moves into those scripts. Hosts that cannot take that on a request thread should turn automatic upkeep off and drain elsewhere.

**Drain sub-batch size.** One writer inserting new keys (one row per script) while another thread drains the backlog every 100 ms in b-row transactions (40k rows, load average 11–21, two runs for plain relations):

| b | Plain: writer p99 / max | Plain: drain rows/s | Transaction-time: writer p99 / max | Transaction-time: drain rows/s |
|---:|---:|---:|---:|---:|
| 64 | 96 / 168 ms | 590–604 | 66 / 127 ms | 483 |
| 32 | 60–63 / 77–85 ms | 530–548 | 64 / 83 ms | 501 |
| 16 | 35–38 / 49–53 ms | 470–505 | 40 / 58 ms | 421 |
| 8 | 24–25 / 33–43 ms | 385–414 | 28 / 35 ms | 340 |

Writer p50 was 0.07–0.11 ms throughout. A writer waits for at most one sub-batch, so its p99 tracks the sub-batch time; each halving costs drain throughput (about 10% from 64 to 32 on plain relations). The batch sizes stay 64 (plain) and 32 (transaction-time); lowering the plain size to 32 trades about 10% drain throughput for a third off the writer p99.

## 12. Owner decisions

- 2026-12-02: `pending_cap` default 512 (max 4096); create-time only; inline vectors in PENDING; automatic drain of `pending_cap / 2` rows in 64-row sub-batches (32 on transaction-time relations).
- 2026-12-07: option B, defer only inserts (§1). Deletes and the removal half of a replacement are synchronous; the suppressed-vertex design is withdrawn.

## Status log

- 2026-12-02 DRAFT v1, adversarial review, DRAFT v2, APPROVED.
- 2026-12-06 Implementation rebased on 0.21.0; review fixes (layout 3 on disk, drain lock order, `::indices` fields).
- 2026-12-07 Two external reviews found committed rows lost by the suppressed-vertex design (§1). Owner chose option B. v3: invariant §2, write rules §5, plain read path §6, drain §7; PENDING delete records removed.
