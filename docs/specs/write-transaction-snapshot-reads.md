# Consistent reads in RocksDB write transactions

Status: **DRAFT.** §2 describes what shipped (error classification). §3–§6
propose binding write-transaction reads to the transaction's snapshot; none
of it has shipped. A prototype was built and reviewed (branch
`fix/rocksdb-write-conflict-errors`, commit `01d1e80f`); the review found
the regressions listed in §4, which a shippable version must fix first.

## 1. Problem

A RocksDB write transaction is a pessimistic transaction opened with
`set_snapshot = true` (`cozo-core/src/storage/rocks.rs`, `transact`). The
snapshot is used only to validate writes: a `Put`, `Delete` or
`GetForUpdate` of a key that another transaction changed after the snapshot
fails with `Busy` (RocksDB 8.8.1 `PessimisticTransaction::TryLock` and
`ValidateSnapshot`). Reads (`TxBridge::get`, `multi_get`, `exists` and
`IterBridge::start` in `cozorocks/bridge/tx.h` and `iter.h`) pass a
`ReadOptions` with no snapshot, so each read sees the transaction's own
writes over whatever was committed when that read ran. Keys the transaction
only reads are never validated.

Writers of one relation run concurrently (shared relation admission,
`runtime/relation_lock.rs`). HNSW maintenance reads one record and follows
it to others: an `OUT` record names neighbours, a `REV` scan names
predecessors whose `OUT` must list the vertex, an index entry names a base
row. A commit landing between two of those reads gives the transaction a
view no committed state ever had, and maintenance stops with "corrupt HNSW
v2 index: missing predecessor OUT record for REV", "missing OUT record on
layer 0", "missing forward edge for REV", "Cannot find compound key for HNSW
v2" or "Indexed vector not found". The transaction rolls back and the index
is intact; the message says otherwise.

Measured with `cozo-core/tests/write_conflict_errors.rs` (8 threads × 200
single-row `:put`/`:rm`, 256 keys, debug build), per run, before any change:

| Relation | `kBusy`/`kTimedOut` | "corrupt"-looking |
|---|---|---|
| plain, HNSW synchronous | 717–757 | 16–34 |
| plain, HNSW `deferred_maintenance` | 88–294 | 6–14 |
| plain, FTS only | 17–27 | 0 |
| plain, no index | 11–23 | 0 |
| TxTime, HNSW synchronous or deferred, or no index | 0 | 0 |

TxTime relations never conflict here: their index maintenance runs in the
serialized transaction-time commit section (`hnsw-layout-v2.md` §5.2).

## 2. Shipped: classification

`runtime/conflict.rs`. Every failure a concurrent writer causes surfaces as
`TxConflict` (code `tx::conflict`), with the original error rendered into
its message as the cause:

- RocksDB `Busy` (not `kLockLimit`), `TimedOut`, `TryAgain`; the same kinds
  from `newrocksdb`; TiKV write conflicts, deadlocks, retryable key errors
  and unresolved locks. Backends whose errors pass through `into_diagnostic`
  (which hides the error type) mark these as `StorageConflict` at the call
  site (`IntoStorageDiagnostic`).
- A `DanglingIndexRecord` (the HNSW "record points at a missing record"
  sites) when `StoreTx::read_skew_possible()`: another transaction committed
  since this one began (RocksDB latest sequence number, taken before the
  snapshot). On a quiescent database the error keeps its own message.

Boundaries: single and imperative scripts, multi-statement and governed
transactions (statements and commit), system ops, `import_relations`,
`import_relations_with_history`, `import_from_backup`,
`drain_hnsw_pending`. The deferred drain's quiet-stop test uses the same
status check.

Limits of the classification:

- In a busy database any commit counts, including background HNSW upkeep,
  so real damage met by a write transaction can be reported as
  `tx::conflict` (the damage stays in the cause). Callers must bound their
  retries; the Python `run_governed` helper does (`max_attempts`, default 3,
  within `timeout`). If the same conflict repeats, run `::hnsw verify`.
- The cause is text; the original error value is not kept.
- The half-seen commits still happen; they are only named correctly. With
  classification only, about 18–38 per run of the HNSW workloads are
  conflicts of this kind (§3 removes them).

## 3. Proposal: bind reads to the snapshot

`TxBridge` gains a `snapshot_reads` flag (`TxBuilder::snapshot_reads`,
`Tx::set_snapshot_reads`). When set, the transaction's `ReadOptions.snapshot`
is `tx->GetSnapshot()` and iterators bind to it when they start. A
`StoreTx::pin_reads_to_snapshot` turns it on for single and imperative
scripts, whose transaction opens after writer admission and the relation
locks.

What the prototype showed:

- Half-seen commits in single scripts: 18–38 per run → 0, in every HNSW
  workload, with the same conflict and success counts; every index
  verified.
- Cost (release, RocksDB, single-row `:put` of new keys at 40,000 rows,
  4,000 puts, 8 alternating runs on a shared 12-core host at load 6–50):

  | Configuration | Unpinned (median) | Pinned (median) |
  |---|---|---|
  | no index, 1 writer | 16,700 puts/s, p50 51 µs | 16,900 puts/s, p50 51 µs |
  | HNSW (dim 8, m 16), 1 writer | 383 puts/s, p50 2.44 ms | 377 puts/s, p50 2.45 ms |
  | HNSW, 8 writers | 608–1,241 puts/s | 527–1,750 puts/s |
  | whole run, CPU s (3 runs) | 72.6 / 67.4 / 66.3 | 68.6 / 69.7 / 68.7 |

  No difference at one writer; at eight writers both arms vary 2× between
  runs with no consistent direction.

Semantics it keeps: read-your-own-writes (`GetFromBatchAndDB`, the
base-delta iterator); keys the transaction writes or locks are validated
against the same snapshot as before, so their reads cannot differ from
today's whenever the write succeeds.

## 4. Requirements for a safe version (review findings)

1. **TxTime precondition reads must be validated.** `:insert`, `:update`,
   `:ensure` and `:ensure_not` on a TxTime relation check the current belief
   (`query/stored.rs` `buffer_tt_puts`, `buffer_tt_update`, `tt_ensure`)
   with plain reads. TxTime rows are written after the commit section
   clears the snapshot, and their keys include `tt`, so nothing validates
   those reads. Unpinned, a concurrent insert of the same key makes the
   second `:insert` fail with "key exists"; pinned, it reads the begin
   snapshot and silently supersedes the first, and a concurrent update of
   another column is lost. A safe version must re-read these preconditions
   after the snapshot is cleared inside the commit section, read them with
   `GetForUpdate`, or leave TxTime scripts unpinned.
2. **Every relation a script writes must be admitted or its catalog
   validated.** `needs_write_lock` (`data/program.rs`) returns only the
   script's target; a trigger's targets are not admitted, and `:put`
   resolves the catalog without a lock (`query/stored.rs`). Pinned, a
   trigger writing into a relation whose index was created after the
   snapshot writes rows the new index never receives. A safe version must
   admit trigger targets (shared relation lock before the transaction
   opens), or read the target catalog row with `GetForUpdate` so a change
   after the snapshot fails validation.
3. **Savepoint rollback must refresh the bound snapshot.** RocksDB restores
   the transaction's snapshot on `RollbackToSavePoint`; the prototype's
   `TxBridge::rollback_to_savepoint` did not refresh `r_opts->snapshot`, so
   a snapshot set after the savepoint can be released while still bound
   (use after free).
4. **Release order.** The new bridge calls require bumping `mnestic-rocks`
   (pinned by `cozo-core/Cargo.toml`) and publishing it before `mnestic`.

## 5. Multi-statement and governed transactions

`run_multi_transaction` and `run_governed_transaction` open the storage
transaction when the transaction starts and admit each statement later, so
pinning at begin would let a later statement read the catalog as of the
start, before an index created while it waited. Options:

1. **Pin at begin and validate the catalog.** Read each statement's target
   catalog row with `GetForUpdate` in shared mode, so an index created or
   dropped after the snapshot fails validation (`tx::conflict`). Cost: one
   locked read per statement, and index builds wait for open transactions.
   Semantics change: the whole transaction reads one snapshot (repeatable
   read), where today each statement sees commits made since it began.
2. **Re-pin per statement.** Call `SetSnapshot` at each statement's
   admission. Reads within a statement are consistent, and each statement
   still sees what was committed before it started. Keys locked by earlier
   statements stay locked. Open question: values an earlier statement read
   without locking can change before commit unnoticed (as today); it must be
   shown that no index maintenance spans statements.

System ops (`::hnsw create`, `::reindex`, transaction-time index builds,
imports) stay out of scope: several open a write transaction and then wait
on fences or locks inside it.

## 6. Tests a shippable version needs

- `write_conflict_errors.rs` script workloads with zero half-seen conflicts.
- TxTime `:insert`/`:update`/`:ensure`/`:ensure_not` racing a concurrent
  commit of the same key: the later one fails (conflict or "key exists"),
  never supersedes or loses an update.
- A trigger writing into a relation while an index is created on it: the
  index ends up containing the trigger's rows, or the write fails with
  `tx::conflict`.
- Savepoint rollback after `set_snapshot`: reads stay valid.
