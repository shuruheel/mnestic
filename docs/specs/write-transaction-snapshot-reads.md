# Snapshot-bound reads in RocksDB write transactions

Status: §1–§4 shipped (Unreleased, after 0.21.0) for single and imperative
scripts. §5 is a **DRAFT** proposal for the transactions it leaves out.

## 1. Problem

A RocksDB write transaction is a pessimistic transaction opened with
`set_snapshot = true` (`cozo-core/src/storage/rocks.rs`, `transact`). The
snapshot was used only to validate writes: a `Put`, `Delete` or
`GetForUpdate` of a key that another transaction changed after the snapshot
fails with `Busy`. Reads (`TxBridge::get`, `multi_get`, `exists` and
`IterBridge::start` in `cozorocks/bridge/tx.h` and `iter.h`) passed a
`ReadOptions` with no snapshot, so each read saw the transaction's own writes
over whatever had been committed when that read ran.

Writers of one relation run concurrently (shared relation admission,
`runtime/relation_lock.rs`). HNSW maintenance reads many records and follows
references between them: an `OUT` record names neighbours, a `REV` record
names a predecessor whose `OUT` record must list it, an index entry names a
base row. A commit landing between two of those reads gives the transaction a
view no committed state ever had, and maintenance stops with "corrupt HNSW v2
index: missing predecessor OUT record for REV", "missing OUT record on layer
0", "missing forward edge for REV", "Cannot find compound key for HNSW v2" or
"Indexed vector not found". The transaction rolls back and the index stays
intact; the message says otherwise.

Measured with `cozo-core/tests/write_conflict_errors.rs` (8 threads × 200
single-row `:put`/`:rm` scripts, 256 keys, debug build), per run:

| Relation | `kBusy`/`kTimedOut` | "corrupt"-looking |
|---|---|---|
| plain, HNSW synchronous | 717–757 | 21–34 |
| plain, HNSW `deferred_maintenance` | 88–294 | 6–14 |
| plain, FTS only | 17–27 | 0 |
| plain, no index | 11–23 | 0 |
| TxTime, HNSW synchronous or deferred, or no index | 0 | 0 |

TxTime relations never conflict here: their index maintenance runs inside the
serialized transaction-time commit section (`hnsw-layout-v2.md` §5.2).

## 2. Change

`TxBridge` gains a `snapshot_reads` flag (`TxBuilder::snapshot_reads`,
`Tx::set_snapshot_reads`; new in `mnestic-rocks`). When set, the
transaction's read `ReadOptions.snapshot` is the transaction's own snapshot,
and iterators bind to it when they start. The pointer is refreshed wherever
the snapshot can change: after `BeginTransaction`, `SetSnapshot` and
`ClearSnapshot`. It is never kept across `ClearSnapshot`, which releases the
snapshot.

`StoreTx::pin_reads_to_snapshot` turns it on. `execute_single` and
`execute_imperative` call it on their write transaction, which they open
after writer admission and the relation locks
(`runtime/db.rs`, `runtime/imperative.rs`).

## 3. Semantics

- **Read-your-own-writes holds.** `Transaction::Get`/`MultiGet` read the
  write batch first, then the database at the snapshot; the iterator merges
  the write batch over a base iterator at the snapshot.
- **Validation is unchanged.** A key the transaction writes or locks is still
  checked against the same snapshot, so for every such key the snapshot value
  equals the latest value whenever the write succeeds. Only keys the
  transaction reads and does not write can now differ from before, and for
  them the old answer came from a state that was never committed as a whole.
- **Transaction-time commit section.** `put_externally_serialized` clears the
  snapshot; the bound snapshot becomes null and reads see the latest state,
  as before. That section is serialized by `tt_commit_lock`.
- **Why single and imperative scripts only.** Their transaction opens after
  relation admission, so its snapshot already includes any exclusive index
  change (index create/drop, a deferred drain sub-batch) they waited for. A
  multi-statement or governed transaction opens first and takes admission per
  statement; pinning it would make a later statement read the catalog as of
  the transaction's start (§5).

Result (same test, 3 runs): no "corrupt"-looking failure and no conflict
caused by a half-seen commit on any script workload; the conflict counts and
the success counts are unchanged within run-to-run variation. Every index
verifies after each run. The multi-statement workload (unpinned) still sees
such conflicts (19 in one run), and `runtime/conflict.rs` reports them as
`tx::conflict`.

## 4. Cost

Release build, RocksDB, single-row `:put` of new keys into a relation with
40,000 rows, 4,000 puts per configuration (`write_throughput` in the same
test file, `--ignored`), alternating unpinned/pinned runs on a shared
12-core host (load 6–50 from other jobs). The pinned arm was a prototype that
pinned every write transaction, seeding included, behind an environment
switch:

| Configuration | Unpinned (median of 8) | Pinned (median of 8) |
|---|---|---|
| no index, 1 writer | 16,700 puts/s, p50 51 µs | 16,900 puts/s, p50 51 µs |
| HNSW (dim 8, m 16), 1 writer | 383 puts/s, p50 2.44 ms | 377 puts/s, p50 2.45 ms |
| HNSW, 8 writers | 608–1,241 puts/s | 527–1,750 puts/s |
| whole run, CPU seconds (3 runs) | 72.6, 67.4, 66.3 | 68.6, 69.7, 68.7 |

No difference shows at one writer. At eight writers both arms vary by a
factor of two between runs with no consistent direction; failures per 4,000
puts are 43–65 in both. Binding a snapshot adds no RocksDB work: the snapshot
already exists, and a read at a snapshot differs from a latest read only in
the sequence number it compares against.

## 5. DRAFT: multi-statement and governed transactions

Not shipped. `run_multi_transaction` and `run_governed_transaction` open the
storage transaction when the transaction starts and admit each statement
later. Two options:

1. **Pin, and validate the catalog.** Pin reads at begin, and have each
   statement read its target relation's catalog row with `GetForUpdate` in
   *shared* mode (`exclusive = false`), so an index created or dropped after
   the snapshot fails validation with `Busy` (reported as `tx::conflict`)
   instead of letting the statement maintain the indexes the snapshot knew.
   Shared locks keep concurrent writers of one relation compatible; an index
   build's exclusive `Put` of the row then waits for them. Cost: one locked
   read per statement and a new wait between index builds and open
   transactions. Semantics change: a multi-statement transaction reads one
   snapshot throughout (repeatable read), where today each statement sees
   commits made since the transaction began. Hosts may rely on that.
2. **Re-pin per statement.** Take a fresh snapshot at each statement's
   admission (`SetSnapshot`, which refreshes the bound read snapshot). Reads
   within a statement are consistent and each statement still sees what was
   committed before it started, as today. Keys locked by earlier statements
   stay locked, so they cannot change underneath. Open question: a later
   statement validates its writes only against its own, newer snapshot, so a
   value an earlier statement read (and did not lock) can change before
   commit unnoticed; that is today's behaviour too, but it must be shown that
   no index maintenance spans statements.

Until then those transactions keep unpinned reads, and a dangling index
record seen while another transaction committed is reported as
`tx::conflict` (with its message as the cause).

System ops (`::hnsw create`, `::reindex`, transaction-time index builds,
`import_relations`) also stay unpinned: several open a write transaction and
then wait on fences or locks inside it, and none was audited for this change.
