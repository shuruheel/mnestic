# mnestic — Roadmap

mnestic is an actively maintained fork of [CozoDB](https://github.com/cozodb/cozo), focused on
being the best embedded substrate for agentic memory. This is the public, forward-looking roadmap.
Shipped detail lives in [`CHANGELOG-FORK.md`](CHANGELOG-FORK.md); implementation contracts live in
[`docs/specs/`](docs/specs/); provenance and attribution live in [`FORK.md`](FORK.md).

## Commitment and north star

Mnestic provides steady maintenance, clear releases, and a focused path for developers building
long-lived local or embedded memory. Its defining combination is:

- vector, full-text, and graph retrieval in one engine;
- valid-time and transaction-time history;
- recursive inference and proof-carrying results;
- incremental indexes and bounded operations; and
- trustworthy production maintenance without a separate database service.

Every new feature must fit that agentic-memory wedge as a general engine mechanism.

### Beyond recall — strategic clarification, September 7, 2026

Long-lived applications also need to revise evidence, track changing work and
coordinate participants. Mnestic's role is to make general storage, history,
transactions, recursive queries and bounded retrieval dependable for those uses.
Application ontologies, hypotheses, projects/tasks, approvals and model-curation
policies belong in consumers such as MindGraph, not inside the engine.

Prefer verified use of existing primitives to new mechanisms. Bring a minimal,
domain-neutral reproducer and explicit correctness/resource bounds when a real
workflow exposes a gap. Keep engine correctness and resource measurements separate
from end-to-end reasoning, collaboration or token-saving claims. Markdown-backed
applications remain legitimate alternatives; an engine feature alone does not
establish their inferiority.

This clarification creates no new release commitment or benchmark campaign. The
maintenance priorities, 0.19 selection rules and demand gates below are unchanged;
release/issue descriptions retain their September 6 reconciliation date.

## Current state

- `mnestic` 0.19.0 release scope was approved November 8, 2026, with the latency
  caveats below; `mnestic-rocks` stays at 0.1.12. Registry/tag confirmation belongs
  to the release delivery record, not this roadmap.
- `mnestic` 0.19.1 (approved by the owner November 12, 2026) is a patch: HNSW repair
  limits fall back with an `hnsw.repair_fallback` warning instead of failing the
  write. Measured churn evidence is in the
  [0.19.1 changelog](CHANGELOG-FORK.md#0191--2026-11-12) and the
  [repair spec](docs/specs/hnsw-mutation-repair.md#bounded-fallback-0191). The
  "measured degradation after churn" evidence gate for HNSW long-run prevention is
  now met by those measurements; 0.19.2 adds the guards against orphaned vertices.
- `mnestic` 0.19.2 is a patch driven by the head-to-head comparison with Neo4j Labs'
  Relate (`mnestic-benchmarks`): SQLite write-ahead logging and `WITHOUT ROWID` for
  new files, no corpus scan on the write path, index work skipped for unchanged
  fields, HNSW orphan guards, complete results for selective filtered search, and a
  structured Python `MnesticError`. Numbers are in the
  [0.19.2 changelog](CHANGELOG-FORK.md). Remaining measured gaps against Relate:
  single-row write latency (tens of milliseconds against under one), and filtered
  search that falls back to an exact scan (100 ms against 45 ms at 40,000 rows; a
  partial index is 8.9 ms).

- `mnestic` 0.19.3 (November 14, 2026) ships selected items 2 and 3: governed
  transactions from Python, and persisted BM25 corpus totals on RocksDB (opt-in;
  full-text searches no longer rescan the index after opening or while writes
  commit). `mnestic-rocks` moves to 0.1.13. Numbers are in the
  [0.19.3 changelog](CHANGELOG-FORK.md).
- `mnestic` 0.19.4 (November 15, 2026) is a fix release: a full-text search
  skips a posting whose row is gone instead of failing with `corrupted index`,
  and reports it through `::warnings`. `::reindex` removes such postings.
- `mnestic` 0.20.0 (November 22, 2026) ships transaction-time (`TxTime`)
  current-belief search/B-tree indexes (EA3 + EA4 Batch 4.1), bounded exact
  `:as_of` vector search, commit-section triggers & cached `:graph` projections
  (EA4 Batch 4.2), history-preserving export/import/backup (EA4 Batch 4.3),
  planner keyed access & stored negation (EA1/EA2), native parallel
  `hybrid_search` & HNSW/FTS latency optimizations (E5–E8),
  `storage.relation_id_collision` warnings, and the GCC 15+ RocksDB fix
  (`mnestic-rocks` moves to 0.1.14).
- `mnestic` 0.21.0 (December 6, 2026) is a write- and read-latency release. New
  HNSW indexes use a packed adjacency layout (v2) that roughly halves insert
  cost; `::reindex` upgrades existing indexes. Full-text search ranks only
  the top k for plain-term queries and filters ranked hits through a second
  relation; joins on a temporal relation's whole key seek it; persisted BM25
  totals are on by default for RocksDB. `mnestic-rocks` moves to 0.1.15.
  Numbers are in the [0.21.0 changelog](CHANGELOG-FORK.md).

### Selected next — owner decision, December 6, 2026

Write latency was raised in priority on December 1, 2026: consumers write to
memory on every agent turn and ingest documents with highly concurrent model
calls, so graph writes, not model time, bound throughput. The target is a
single-row upsert under 5 ms at 400,000 rows, under concurrency.

| Order | Work | Current state and gate |
|---:|---|---|
| 1 | Re-measure the reference benchmark on 0.21.0 | Single-row upsert at 40k and 400k rows (21–24 ms p50 at 400k on 0.20.0), bulk build, and query latency alone and under writes. The engine harness numbers behind 0.21.0 are at 20,000 rows; this run says how much of the gap remains |
| 2 | Publish the hybrid-recall benchmark | Reference runs on 0.21.0 at 40k and 400k chunks against sqlite-vec, DuckDB and LanceDB, with the filtered-query workload and read-your-writes latency. Publish every leg, including the ones mnestic loses |
| 3 | Optional deferred HNSW maintenance | A write commits its row and a pending record; searches scan pending rows exactly until a drain links them into the graph. Off by default; qualification covers query overhead, crash recovery and the mixed read/write phase before any default changes. Spec approved December 3, 2026 |

Proposed, not yet selected: a read-only HNSW integrity verifier with a failure
corpus ([#56](https://github.com/shuruheel/mnestic/issues/56)), now that the
index has two layouts; a date after which v1 HNSW indexes must be rebuilt;
MaxScore pruning for full-text top-k with persisted per-term statistics; and a
fresh HNSW query-latency profile on the v2 layout.

### Selected November 13, 2026 (all shipped)

| Order | Work | Current state and scope |
|---:|---|---|
| 1 | Search indexes on transaction-time relations | `::fts`, `::hnsw`, `::lsh` and `::index create` are rejected on `TxTime` relations ([bitemporality spec](docs/specs/bitemporality.md), deferred in v1), so history and search cannot be combined. Approved batch 1: current-belief FTS/HNSW/LSH on tt-only relations, logical-key index identity and atomic commit maintenance. Historical search and B-tree indexes are later batches; current implementation and qualification are tracked in `CHANGELOG-FORK.md`. Approved spec (November 13, 2026): [search and secondary indexes on transaction-time relations](docs/specs/txtime-search-indexes.md) |
| 2 | Governed transactions from Python (shipped in 0.19.3) | `db.governed_transaction(write, options)` (deadline, idle wait, statement limits, abort on error) is Rust-only since 0.19.0; Python's `multi_transact` uses the ungoverned path. Scope: expose the governed client and its options in `cozo-lib-python`, with `MnesticError` kinds for deadline and limit aborts. Approved spec (November 13, 2026): [governed transactions from Python](docs/specs/python-governed-transactions.md) |
| 3 | Persisted FTS corpus statistics (reopened November 13, 2026; shipped in 0.19.3) | BM25 totals live only in memory. A search rebuilds them with a scan of every posting after the database opens and whenever its snapshot overlaps a write, so searches slow down in proportion to index size while writes continue. Measured on RocksDB at 40,000 documents: 122 ms warm, 592 ms first after reopen, 1,168 ms p50 while a writer commits; an emulated totals read costs about 2 ms and adds about 1% to a write. Scope: a base record plus one delta record per writing transaction, folded and seeded off the request path, trusted at open only if nothing else has written to the store since a clean close; RocksDB only; no storage-version change. Spec drafted, not yet approved; it needs one `mnestic-rocks` bridge function. |

Considered and not selected on November 13, 2026:

- **Sub-millisecond single-row writes.** The gap to Relate is architectural (in-RAM
  graph against durable disk-resident indexes). Closing it means deferred or batched
  index maintenance, with consistency trade-offs. Revisit when a consumer workload
  shows write latency, not LLM extraction, bounding throughput. (Revisited December
  1, 2026: a consumer workload showed it; see the December 6 selection above.)
- The preceding engine release is 0.18.0.
- Atomic Parquet/Arrow import and candidate-aware FTS shipped in 0.17.0.
- Arrow export is not implemented and remains demand-gated.
- LangChain, LlamaIndex, LangGraph, and MCP integrations are published.

### Already shipped through 0.18.0

| Capability | Release | Boundary |
|---|---:|---|
| String-literal correctness (#53) | 0.18.0 | Quoted escapes decode and raw strings preserve contents; audit scripts and stored-query bodies |
| Canonical nested JSON (#54) | 0.18.0 | UUID/base64/infinity forms match top-level JSON; stored JSON is not rewritten |
| FTS prefix normalization (#55) | 0.18.0 | Lowercase and ASCII folding apply to prefixes of indexed terms; integer boosts no longer panic |
| Atomic Parquet/Arrow copy-in | 0.17.0 | One local file into an existing non-`TxTime` relation; Arrow export remains demand-gated |
| Candidate-aware FTS | 0.17.0 | Exact primary-key allowlist before top-k; BM25 statistics remain corpus-global |

## After 0.18.0

0.18.0 ships the reviewed [string-literal](docs/specs/string-literals.md),
[canonical JSON](docs/specs/json-canonical.md), and
[FTS prefix](docs/specs/fts-prefix.md) contracts, plus the integer-FTS-boost panic fix.
The crate and Python release tags identify commit `1d13aedc`; storage format and bridge
version are unchanged. Read the [migration notes](CHANGELOG-FORK.md) before upgrading:
existing script literals and newly constructed JSON can change.

Implementation evidence remains in the [string/JSON review](docs/reviews/2026-09-05-string-json.md)
and [FTS review](docs/reviews/2026-09-05-fts-prefix.md); these are historical implementation
snapshots, separate from release evidence. Consumer compatibility changes are merged in core
PR #80; core adoption of `v0.18.0` merged in
[PR #81](https://github.com/shuruheel/mindgraph-rs/pull/81). The
[documentation update](https://github.com/shuruheel/mnestic-site/pull/3) is deployed.
These are separately verified delivery states; no cloud deployment is implied.

### 0.19 release scope and decision

The owner authorized release on November 8 following independent review of the
focused runtime measurements. The [release decision](docs/plans/0.19-planning.md#november-8-release-decision-and-measurement-scope)
records the accepted caveats and supersedes the provisional November 12/19 dates
and earlier quiet-window hold. The
[0.19.0 changelog](CHANGELOG-FORK.md#0190--2026-11-08) owns upgrade instructions.

| Included capability | Behavior and upgrade boundary |
|---|---|
| Governed native Rust multi-transactions | Host-owned worker, one deadline, bounded idle waiting and statement limits; every query error aborts. Host admission must follow worker lifetime |
| Responsive `::warnings` | In-memory reads/clears avoid storage locks during active transactions |
| Transactional FTS statistics ([PR #69](https://github.com/shuruheel/mnestic/pull/69)) | Scores/top-k use the transaction's posting snapshot and pending writes; recheck score thresholds and ranking fixtures |
| Retirement of `parser.string_decoding_changed` | Diagnostic removed; decoding and permanent migration guidance retained |
| HNSW mutation connectivity | Preserve directed paths during removal/pruning or fail with `hnsw::repair_limit`; incomplete mutations cannot commit. Rebuild pre-0.19 indexes explicitly |

Rebuild pre-0.19 HNSW indexes with `::reindex <relation>` after backup and validate
against exact queries. Budget maintenance time and evaluate write costs on the
actual workload. Repair has local work caps, not total RSS/latency bounds or an
exact ANN recall guarantee.

The focused measurements compare two 0.19 builds, `3a8815a2` → `d6b9b5bf`, not
0.18 → 0.19. Write p95 rose 3.1% on RocksDB and 11.8% on SQLite, with strong
seed-specific SQLite tails. A separate one-seed RocksDB/1536-dimension window
flagged five read cases, including exact scans around 249 → 288 ms and filtered
ANN at 38.55 → 44.80 ms. Those observations remain caveats; they do not justify a
general speedup or a uniformly small upgrade penalty. The original R2 campaign
remains incomplete and the follow-up pair remains separate in the evidence.

| Deferred work | Gate |
|---|---|
| Consumer automatic exact routing | Deferred after material full-API overhead; any renewed implementation needs its own consumer acceptance |
| New filtered-ANN mechanism | Inherited selective-retrieval limitations remain; require a bounded contract and measured benefit |
| Plan caching | Parameter-binding guidance first; require residual planning cost on a real high-frequency workload |
| General HNSW integrity verifier ([#56](https://github.com/shuruheel/mnestic/issues/56)) | Separate bounded contract, failure corpus and accepted evidence |
| [Temporary-relation diagnostics #12](https://github.com/shuruheel/mnestic/issues/12) | Agree warning behavior and preserve legitimate transaction-scoped relations |
| [SQLite WITHOUT ROWID #6](https://github.com/shuruheel/mnestic/issues/6) | Shipped for newly created files in 0.19.2 after profiles showed rowid indirection dominating range scans; existing files keep their layout (migrate via `::backup`) |

Layered storage is not selected. Broader HNSW, Arrow export and quantization work
retain the gates below. A refreshed public 0.18-to-0.19 performance comparison is
not claimed by the focused release evidence. Final publication-SHA checks and
registry confirmation remain part of the release workflow.

### Historical measurement-first selection — October 27, 2026

The next engine work is small and measurement-led. Consumers building retrieval on mnestic
report end-to-end latencies an order of magnitude above the engine's measured fused
hybrid-recall time, so the engine is not the bottleneck today and does not earn a feature
release on that basis. Three items are selected above: a fresh benchmark on the current
build, a bounded investigation of filtered vector search, and a measurement of vector-literal
parse cost. Storage-layout and ergonomics proposals (#6, #8, #10, #11, #12, #19, #20, #57)
keep their demand gates and sit behind those three. Scope boundaries below are unchanged.

[Arrow export #11](https://github.com/shuruheel/mnestic/issues/11) tracks the unimplemented,
demand-gated export work. Its import half shipped in 0.17.0 and is retained as completed history.

## Adoption work

- Verify clean installation and first successful use of published integrations.
- Improve discovery, examples, and error quality before adding another adapter.
- Accept a framework integration only when it exposes on-wedge capabilities and has a credible
  distribution path.
- Remeasure public benchmark claims on the current engine before reusing them.

## Evidence-gated work

| Area | Activation evidence |
|---|---|
| Arrow export | A released-import user names an Arrow-native or zero-copy workflow |
| HNSW long-run prevention | Measured degradation after churn — **met November 12, 2026** (0.18.0: 7.9% of 10,000 rows unreachable after ten churn rounds; 0.19.1: 0.32%). Orphan guards shipped in 0.19.2 (0 orphans across three 4,000-row churn runs); remaining: a decision on automatic consolidation |
| Plan cache | Repeated planning cost on a real high-frequency workload |
| Filtered-vector redesign | Measured November 12, 2026 (recall@10 0.18 for a 1.9% filter at default `ef`); 0.19.2 answers it with a bounded exact fallback. A faster in-graph method (ACORN-style) still needs a measured latency case beyond partial indexes |
| FTS scale work | User-visible latency or documented corpus-scale pressure |
| Phrase-prefix / phrases inside NEAR | Concrete demand beyond current named errors and workarounds; agree matching and resource-limit contracts |
| Vector quantization | Corpus-scale storage pressure plus accepted recall bounds |
| Shared-cache expansion | Multi-instance memory evidence |
| Extended Cypher read | Observed evaluator friction |
| Additional query-language features | Concrete agentic-memory demand and a signed compatibility contract |

Correctness defects, storage contract tests, operational visibility, backup ergonomics, schema
migrations, and actionable errors remain valid maintenance or contributor work. The issue tracker
owns item-level status.

## Scope boundaries

Mnestic will not pursue:

- federation, virtualization, lakehouse breadth, or an extension marketplace;
- document/KV/time-series multi-model breadth or multiple write languages;
- distributed clustering or consensus inside the embedded engine;
- Cypher writes, CRDT sync, or browser/WASM persistence;
- native RDF/triple storage, SPARQL, or OWL reasoning;
- worst-case-optimal joins or competitive cyclic-subgraph matching; or
- a SOTA FTS rewrite or embedded Tantivy.

Boundary readers, read-only interoperability, and targeted general primitives remain valid when
they preserve the relational/Datalog core.

## Contributing and releases

- Discuss larger features in an issue before implementation.
- Make performance work baseline-first and keep inherited semantics green.
- Use the SQLite backend for planner and stored-relation tests; see
  [`CONTRIBUTING.md`](CONTRIBUTING.md).
- Preserve MPL-2.0 and inherited Cozo attribution.
- Publish `mnestic-rocks` before `mnestic` whenever the bridge changes.
- Treat roadmap text as intent; releases, registries, source, tests, and CI are delivery evidence.

Mnestic is developed alongside MindGraph, its most demanding consumer, but remains an independent
engine for the broader embedded and local-first agent-memory community.
