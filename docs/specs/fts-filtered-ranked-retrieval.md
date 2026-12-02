# Filtered ranked full-text retrieval

Status: **DRAFT v4, 2026-12-02. Under external review; not approved.**
Covers mnestic and its adoption in mindgraph-rs. Roadmap row: MNESTIC-ROADMAP E7.

Provenance:
- Evidence: read-path plan (overlay `docs/plans/read-path-full-text-latency.md`), batches
  B0–B3 and O2 (overlay `docs/evidence/read-path-2026-12/RESULTS.md`); hybrid depth, stage 1
  (`hybrid-depth/README.md`); `/retrieve/context` by depth (`context-depth/README.md`);
  the v4 prototype and source-text measurements (`spec-v4/README.md`), all under the same
  evidence directory.
- Passes 1–5 on v1–v3: 2026-12-01 (grounding; draft; two panel rounds, 38 findings, all
  folded; prior art from Lucene, Elasticsearch, Vespa, Tantivy; simplification). The
  record is at the end.
- v4 (2026-12-02): owner direction of 2026-12-01 (commit to per-term statistics under a
  write budget; bring hybrid search into scope; fix the test set), new measurements, and a
  redesign of D1. Re-grounded against mnestic `e5f109f4` and mindgraph-rs `a07b3e2`.
- External review of v4: pending.

## Problem

The floor for full-text search is 25 ms; the objective is to be the best (owner,
2026-12-01). Measured on the owner's production graph (162,000 live nodes) and on a copy
of it:

1. **Per-hit work at depth 1000.** `/retrieve text` costs 72 ms p50 in production after
   the stop-word change (rs #304) and `/retrieve hybrid` 74 ms after rs #308. rs asks
   every full-text atom for 1,000 hits and filters afterwards; the engine reads the base
   row of each hit. With the same postings scanned, `text` costs 75.9 ms at 1,000 hits per
   index and 5.1 ms at 10.
2. **Filtering after the cut loses results.** The source-text search of
   `/retrieve/context` is a hybrid search restricted to chunks. Chunks are 2% of the live
   nodes and long, so they rank low in the shared content index: the fifth-best chunk sits
   at rank 538 (median over 80 queries; 1,427 at p90; 3,762 at worst). At depth 1000 the
   search returns 347 of 400 chunks asked for and nothing for 4 of 80 queries; at depth
   300, 190 of 400. This is why the default depth cannot be lowered today.
3. **Common-word postings.** Document frequency is counted by scanning each query term's
   postings on every search. A five-word stop-word query costs 345 ms in production;
   keyword queries at 10 hits per index still cost 46.5 ms at p90; the public hybrid-recall
   benchmark's full-text p50 is about 16 ms against SQLite FTS5's 5.5 ms.

A smaller depth alone is not correct for cause 1: filters drop 3–30% of each index's top
hits (far more for one query in the test set), and at 10 hits per index the production
query returned 770 rows for 800 calls.

## Verified current state

mnestic citations: `main` at `e5f109f4`. rs citations: `origin/main` at `a07b3e2`.

| # | Claim | Where | Consequence |
|---|---|---|---|
| S1 | `/retrieve text` asks each FTS atom for `k = max(limit, 1000)`, joins the full `*node` row of every combined hit, applies live, type, layer, exclusion and scope filters in that join, then `:order -score, uid :limit` | rs `src/storage/cozo.rs:11253`, atoms `:11360-11373`, final rule `:11390-11397`, filters `:11307-11348` | Up to 1,000 hits per index pay base-row reads, the sort and the join |
| S2 | `/retrieve text` searches `node:label_fts`, `node:summary_fts`, `node_search:search_text_fts`, combined by `max(score)`; the handler passes the default exclusions (nine types) | rs `cozo.rs` `query_fts_search` (`:11219-11419`); `mindgraph-server/src/handlers.rs:10013`, `:10028` | Three atoms |
| S3 | `node_search` holds `uid => search_text` and has a TxTime form; it carries no type, layer or tombstone | rs `src/storage/migrations.rs:117-122`; `src/storage/txtime_stage1.rs:287` | A filter on the content atom cannot see them |
| S4 | The plain-term top-k path is skipped whenever the atom has a `filter:` | mnestic `cozo-core/src/fts/indexing.rs:1206-1212` | A filtered atom ranks every match on the slow path |
| S5 | Top-k also needs no `bind_spans`, no prefix literal, and one literal or an OR of literals | `indexing.rs:948-967` | rs queries qualify |
| S6 | The merge visits each matching document once in key order, sums (BM25) or maxes (TF, TF-IDF) term scores in query-term order, and keeps the best `k` in a heap; the postings of every query term are held in memory for the merge | `indexing.rs:969-1046`, `fts_topk_offer` `:1049-1066` | A deeper list costs heap work only, no reads |
| S7 | `fts_fetch_ranked` reads base rows best first, in batches of exactly the rows still needed, pushes the score, and evaluates the filter on the row in rank order; it never evaluates a row beyond the k-th survivor | `indexing.rs:1092-1148` | Best-first filtered reading already exists |
| S8 | On a truncated top-k that leaves fewer than k rows, the engine re-ranks every match on the exhaustive path, which scans the postings again | `indexing.rs:1213-1222`, `fts_ranked_exhaustive` `:1070-1087` | |
| S9 | A filter can name only the atom's own bindings | mnestic `cozo-core/src/query/ra.rs:1279-1293` | The `node` atoms must bind `node_type`, `layer`, `tombstone_at` to filter on them |
| S10 | `candidates:` restricts an FTS atom to a set of document keys, tested in memory against each posting during the scan; `df` still counts every posting | `indexing.rs:872-930` (`:898-903`); `cozo-core/src/data/program.rs:1578-1620` | A small set filters with no row reads; scores are unchanged |
| S11 | Document frequency is counted by scanning each term's postings on every search | `indexing.rs:894-898` | Common words cost a full range scan at any k |
| S12 | Corpus totals are persisted as base plus fixed-size per-transaction delta records, trusted per epoch, folded at `FOLD_AT` | `cozo-core/src/fts/persist.rs:1-55` (#113) | Pattern for per-term statistics (D5) |
| S13 | `fts_search` has two callers, the RA atom and the engine hybrid leg; neither passes `Poison` (cancel, deadline, memory budget) into it | `query/ra.rs:1343`; `runtime/hybrid.rs:1458`; `Poison` `runtime/db.rs:5401-5408` | A long merge cannot be cancelled or timed out today |
| S14 | `hybrid_search_fused` asks each FTS atom for `max(limit, depth)` hits, depth from `SearchOptions::fts_depth` or `MINDGRAPH_HYBRID_FTS_DEPTH` (default 1000); `fts_eligible` then joins `*node` and filters; the fusion ranks ids and the rows of the returned nodes are read afterwards | rs `cozo.rs:545-580`, `:15018-15022`, atoms `:15124-15133`, `fts_eligible` `:15309-15312`, `:15321-15346`; `src/query.rs:290` | The depth is counted over every node type, before the filters |
| S15 | The vector leg takes `3 × limit` neighbours when filters are present and can size a deeper search from one probe (`vector_extra`) | rs `cozo.rs:15165-15170`, `:15212-15269` | The vector leg already compensates for a selective filter; the full-text leg does not |
| S16 | The source-text search: `node_type: Chunk`, content index only, `limit = chunk_candidates` (`chunk_limit`, or `max(3 × chunk_limit, 48)` under a time filter, identifier or resolved subject), scope resolved with chunks included | rs `mindgraph-server/src/ingestion.rs:14415-14476`, constants `:832`, `:836` | The one type-restricted hybrid search on the hot path |
| S17 | An exact scope (at most 20,000 nodes) is already passed to the FTS atoms as `candidates:` | rs `cozo.rs:15030-15042`, `:11259-11271` | The mechanism D4 uses is in production |
| S18 | `node:type_tombstone_idx {node_type, tombstone_at}` | rs `migrations.rs:132` | The live nodes of a type are one prefix scan |
| S19 | Post-storage filters: `MindGraph::search` and `hybrid_search` drop results above the caller's classification ceiling; `/retrieve text` applies `source` with a 3× over-fetch | rs `src/graph.rs:5289-5293`, `:5349`; `handlers.rs:10030-10040` | Responses can be shorter than `limit` today; unchanged here |
| S20 | Other FTS call sites keep their own k: `query_nodes_filtered_in_snapshot` (500), `fuzzy_resolve_alias[_scoped]` (100) | rs `cozo.rs:12061`, `:15711`, `:15769` | Out of scope |

Measured for v4 on the copy (80 queries: 40 rank-eval queries as keywords and as
sentences; warm p50; `spec-v4/README.md`):

| # | Measurement | Result |
|---|---|---|
| M1 | `/retrieve text`, today (1,000 hits per index) | keyword 75.9 ms, sentence 81.0 ms |
| M2 | `/retrieve text`, D1 prototype: `node` atoms filtered in the atom at k = 10; content atom at k = 36 joined to `node` (stand-in for D2) | keyword 7.3 ms, sentence 13.4 ms (p90 49.8 and 30.0); same rows, order and scores as M1 for 79 of 80 queries; 80 of 80 with the stand-in at k = 300 |
| M3 | `/retrieve text`, three atoms at k = 10, no filter | keyword 5.1 ms, sentence 11.1 ms (p90 46.5 and 25.8); 770 rows for 800 calls |
| M4 | Source-text search (top 5 chunks) by depth | 1000: 52 ms, 347 of 400 chunks, 4 queries with none. 3000: 118 ms, 397. 10000: 189 ms keyword, 326 ms sentence, 400 |
| M5 | Source-text search with the content atom restricted to the live chunks by `candidates:` (3,166 uids, read from S18's index on every call), 100 chunks deep | 35 ms keyword, 37 ms sentence; 400 of 400 chunks; the same top 5 in the same order as depth 10000 for 80 of 80 queries. 20 deep: 32–35 ms, 396 of 400 shared |
| M6 | Cost of M5 against the size of the set (other node types) | 7,800 uids: 47 ms. 13,800: 65 ms. 27,600: 83 ms. 55,700: 145 ms. Reading the set costs about 1.2 ms per 1,000 uids |
| M7 | Rank of the n-th best chunk in the content index | 5th: 538 median, 1,427 p90. 25th: 1,747 median, 3,645 p90 |

## Decisions

### D1 — Engine: a filtered atom ranks a deeper list, then reads best first (mnestic)

Seam: `fts_search` (`indexing.rs:1150`), `fts_search_topk` (`:941`), `fts_fetch_ranked`
(`:1092`), and both callers of `fts_search` (S13).

- A filtered atom takes the top-k path (S4 no longer skips it). The merge ranks the best
  `h = 2k + 16` matches without reading any row; an unfiltered atom keeps `h = k`.
- `fts_fetch_ranked` reads that list best first, evaluating the filter in rank order, and
  stops at the k-th survivor (S7, unchanged). A missing base row is a dangling posting and
  is skipped, as today.
- **Widening, at most once.** If the list is exhausted with fewer than k survivors and
  matches were cut off, the merge runs once more over the postings already in memory and
  keeps every match that ranks after the list's last entry, as a binary heap in the same
  total order (built in linear time). Reading continues from the heap, best first, until
  k rows survive or no match is left. Postings are not scanned again (today's S8 scan
  goes away for filtered and unfiltered atoms alike; under D5 the widening pass first
  scans whatever MaxScore skipped).
- **Exactness.** The list and the heap are prefixes of one total order (score descending,
  then document key ascending, as on the exhaustive path), and rows are filtered in that
  order, so the result is the first k passing matches: the same rows, order and scores as
  the exhaustive path. Summation stays in query-term order.
- **Cost.** Reads are the rank of the k-th passing match: about `k / p` for a filter
  passing a share `p` (15 rows for k = 10 at p = 0.7), against about 160 for v3's
  admission-time design. The second merge and the heap cost CPU proportional to the
  number of matches, and memory of one key reference and one score per match beside the
  postings already held.
- **Worst case.** A filter that fewer than k matches pass reads a row for every match,
  as the exhaustive path does for a filtered atom today (S4). The share that passes near
  the top of a ranking can be well below the filter's share of the relation (chunks are 2%
  of nodes and under 1% of the best 500 content hits, M7). Hosts keep selective conditions
  out of `filter:` where they can enumerate the set (D3, D4a); the deadline bounds the
  rest.
- **Read batches.** The first batch is the rows still needed (so an unfiltered atom on a
  healthy index still reads exactly k rows). Later batches are the rows still needed
  divided by the share that has passed so far, at most 256 rows. A row read in a batch
  but ranked after the k-th survivor is never evaluated, so a filter cannot fail on a row
  the exhaustive path would not have evaluated.
- A filter that errors fails the query, as today.
- `fts_search` receives the caller's `Poison` (S13) and checks it every 65,536 postings in
  each term scan (`fts_term_postings` and the exhaustive scan), every 65,536 documents in
  each merge, and at each read batch, so a long search honours cancel and deadline.
  Charging the postings to the query memory budget is a separate change to
  `docs/specs/memory-budget.md` (they are the dominant allocation and are uncharged today).
- Query shapes outside S5 keep today's path.

### D2 — Engine: keyed lookup for the filter (mnestic)

An FTS atom may name a stored relation keyed like its base relation, and columns of that
relation that `filter:` may use:

```cozoscript
~node_search:search_text_fts{ uid |
    query: $q, k: $k, bind_score: score,
    lookup: 'node', lookup_bind: ['node_type', 'layer', 'tombstone_at'],
    filter: tombstone_at == 0.0 && node_type != 'Chunk' }
```

- **Grammar.** Two constant options, evaluated like `candidates:`
  (`program.rs:1578-1620`; options are `ident: expr`, `cozoscript.pest:69`, `:113`, so a
  relation atom cannot be an option value). `lookup` without `filter` is an error.
- **Resolution** (in `SearchInput::normalize`, which has the transaction and the access
  check, `program.rs:1910-1918`): the relation must exist and be readable; its logical key
  (`index_key_len`, `relation.rs:580-582`) must equal the base relation's in length, with
  equal column types and no coercion; a Validity-keyed lookup is rejected.
- **Binding.** Lookup columns are filter-local names, appended to the filter's bindings
  after the atom's own bindings (S9), score and spans, and cut off before output. A name
  equal to one of the atom's bindings is a compile error; lookup names never join with
  outer variables.
- **Reading.** The lookup row is read with `get_current_batch`, in the atom's snapshot, in
  `fts_fetch_ranked`: the one place a filter runs, on every path (top-k, exhaustive,
  shapes outside S5, `FTS_FORCE_EXHAUSTIVE`).
- **Lookup first.** When the filter uses only lookup columns and the score, a batch reads
  its lookup rows, evaluates the filter, and reads base rows for the survivors only. The
  base rows of `node_search` carry the content text, so this is most of the cost of a
  selective filter. A survivor with no base row is a dangling posting.
- **As-of.** A lookup reads current belief. A query with `:as_of` whose FTS atom names a
  transaction-time lookup relation fails with `search::as_of_unsupported`;
  `apply_as_of_default` inspects the lookup option (`program.rs:1023-1090`).
- **Missing rows.** A document with no lookup row fails the filter and is counted in its
  own counter and diagnostic naming the lookup relation, not as a dangling posting.
- This is generic mechanism: a keyed semi-join evaluated with the filter. The engine
  learns nothing about MindGraph's schema.

### D3 — rs: `/retrieve text` filters move into the atoms, k = limit (mindgraph-rs)

Seam: `query_fts_search` in rs `cozo.rs`.

- The two `node` atoms bind `node_type`, `layer` and `tombstone_at` (S9) and take
  `filter:` with `tombstone_at == 0.0` and the type, layer and exclusion conditions now
  applied in the final join (S1), and `k: limit`. The `node_search` atom takes the same
  filter through `lookup: 'node'` (D2) and `k: limit`.
- `score >= $min_score` stays after the atom (ranking is by score, so it removes only the
  lowest survivors).
- A type restriction (`node_type`, `node_types`) over at most `N` live nodes is passed as
  a candidate set, as in D4a, instead of a filter condition, so a rare type never drives
  the read count; the liveness and exclusion conditions stay in `filter:`.
- Exact scope stays `candidates:`; the post-join scope rules are then redundant (the
  resolver's sets are subsets of them) and stay, unchanged.
- The final rule keeps its join and filters and now covers at most `3 × limit` rows.
- **Why the top `limit` is unchanged.** Each atom returns its `limit` best passing hits. A
  node in the true top `limit` by `max(score)` is among the `limit` best of the atom that
  gives its maximum, so it is returned with its true score; every other node is returned
  with a score no higher than its true one. M2 confirms it on the copy.
- **Residual 1, Broad scope.** Any `ScopedUids::Broad` (project documents, spaces, or
  their intersection above the 20,000-node exact threshold) keeps `k = max(limit, 1000)`
  and the post-join scope rules. The request records which path ran.
- **Residual 2, post-storage filters (S19).** The classification ceiling and `source`
  filter keep their current behaviour and can still return fewer than `limit` rows.
- **Shortfall guard.** If the final row count is below `limit` while some atom returned
  exactly `limit` rows, rs re-runs once with `k = max(limit, 1000)` and counts the event.
  Under D1–D2 the atoms and the final join filter identically, so the counter should stay
  at zero; a non-zero count is a bug to investigate (A6).

### D4 — rs: hybrid search (mindgraph-rs)

Seam: `hybrid_search_fused` in rs `cozo.rs`; its caller for source text (S16).

**D4a. A type-restricted hybrid search ranks only nodes of those types.** Needs no engine
change.

- When `node_type` or `node_types` is set, rs reads the live nodes of those types from
  `node:type_tombstone_idx` (S18), stopping at `N + 1` rows, `N = 10,000`.
- At most `N` rows: the set, intersected with an exact scope when there is one, is passed
  to every FTS atom as `candidates:` (S10, S17), and each atom is asked for
  `max(limit, min(depth, 100))` hits. Those hits are all of the requested types, so the
  depth now counts eligible nodes. An empty set returns no results.
- More than `N` rows: today's path until Batch 2; from Batch 2, the atoms take the type
  condition as an in-atom filter (D1, with D2 for the content atom) at the same depth.
  At that size a type is common enough for best-first reads to be cheap.
- `fts_eligible`, the vector leg and the fusion are unchanged. The candidates were live
  when read and the query runs in a later snapshot, so `fts_eligible` keeps its join.
- **Why 100.** On the copy, 100 chunks deep returns the same top 5 in the same order as
  1,000 chunks deep and as depth 10000 for 80 of 80 queries (M5). **Why 10,000.** The set
  costs about 2 ms per 1,000 nodes in all (M6); at 10,000 the search costs about what the
  source-text search costs today (M4).
- **Rollout.** `MINDGRAPH_HYBRID_TYPE_CANDIDATES`, off by default. The change returns
  chunks today's search misses and can reorder the fused chunks, and a reordering of fused
  chunks once cost BEAM 1.0 point (comment at rs `cozo.rs:15222-15231`). Gate for turning
  it on by default, in order:
  1. Free: on the copy, the `/retrieve/context` comparison of `context-depth/README.md`
     with the setting on and off. Pass: chunks returned at least equal to the depth-10000
     arm (398 of 400), node and article ids identical to off, context p50 not higher.
  2. Free: the same comparison on one BEAM-100K database and one HERB database. If every
     response is identical to off, the setting changes nothing those benchmarks can
     measure and it turns on without a paid run.
  3. Otherwise one arm in the next paid BEAM and HERB run (already planned, owner
     2026-12-02). Pass: not below the baseline arm by more than that run's noise floor
     (BEAM: 1.3 points, two-run null of 2026-11-17).
  The setting is removed once the default is decided.

**D4b. The depth of searches with no type restriction.** After D4a is on by default, the
source-text search no longer depends on `MINDGRAPH_HYBRID_FTS_DEPTH`, and the evidence for
300 stands on its own: 3 of 800 top-10 results change on `/retrieve hybrid`, none above
position 8; in `/retrieve/context`, 2 of 655 nodes in the 8-node shape and 28 of 2,215 in
the 27-node shape; hybrid full-text cost falls 46%. Depth 300 runs as one arm of the same
paid run, with the same pass rule; the default moves only on that result and the owner's
ruling. Until then it stays 1000.

**Not done: in-atom filters for unrestricted hybrid searches.** Their filters pass 70–97%
of hits, so moving them into the atoms saves one join of ids and changes the fused lists
slightly. It is not worth a second ranking change; revisit if D4b's depth leaves the
full-text leg above the vector leg's cost.

### D5 — Engine: persisted per-term statistics and MaxScore (mnestic)

Committed (owner, 2026-12-01), built after Batch 2. The B3 prototype (mnestic #120,
statistics in memory) is the starting code: 18 to 2.7 ms on the public benchmark's
full-text p50, 181 to 8 ms on sentence queries at k = 100, and no gain at k = 1000, which
is why it follows D3.

- **Records.** Per term: base `(df, max_tf, min_doc_len)` and per-transaction deltas
  **keyed by term** (`[Bot, "tstats", term, txn_id]`), so a reader range-reads only its
  query terms, at most `FOLD_AT` small records each; writers never contend (prior art:
  RocksDB merge operator).
- **Write budget.** One extra key per distinct term per transaction. Measured against the
  write-path baseline (W0b) before the batch merges: single-document write p50 and bulk
  ingest throughput may each worsen by at most 10%. Over budget, statistics are kept only
  for terms a fold has already recorded with `df` above a threshold (the terms whose
  scans cost the most); other terms count postings as today.
- **Fallbacks.** An unseeded index, an untrusted epoch, a term with no record, or a search
  inside a write transaction with its own uncommitted changes counts postings and runs
  without MaxScore. Both the top-k and the exhaustive path take `df` from the same source
  within one query.
- **Bounds.** Term bounds are computed per query from the stored `(max_tf, min_doc_len)`
  with the query's `avgdl`, `k1`, `b` and booster, through the same scoring function
  (Lucene `MaxScoreCache`; Elasticsearch stores (tf, length), never scores). Deletes leave
  the bounds loose; a fold may tighten them by a scan. MaxScore runs only for BM25 with
  `k1 ≥ 0` (validated at parse time, or MaxScore off).
- **With a filter (D1).** MaxScore prunes against the score of the h-th best match of the
  list being built. When k of those h matches pass, that score is not above the k-th
  passing match's, so nothing the result needs was pruned. When fewer pass, the widening
  pass (D1) scans the postings MaxScore skipped and runs without pruning.
- **With `candidates:`.** Unchanged: `df` comes from the record, and the candidate test
  applies to the postings that are scanned.
- **Exactness.** Per-document term contributions are summed in query-term order whatever
  the order of discovery; repeated query terms are never merged.

### D6 — Engine: per-block bounds (gated, own specification)

Starts only after D5 is measured, and only if medium-common terms still miss the targets
of A10. No published system maintains block-max bounds over a mutable store with one row
per (term, document); Lucene and Tantivy compute them when immutable segments are written.
Its specification must define a block in key order, how inserts and deletes loosen a
block's bound, and when it is rebuilt, and must store (tf, length) summaries, never
scores.

## Invariants

- I1. For any query and a deterministic filter that does not error, a filtered top-k
  returns the same rows, order and scores as the exhaustive path (`FTS_FORCE_EXHAUSTIVE`,
  `fts/mod.rs:61`) on the same snapshot.
- I2. A filtered atom returns k rows whenever at least k matches pass; fewer only when
  every match has been considered.
- I3. No result is dropped to fit a cap. Resource limits fail the query; a long search
  honours cancel and deadline.
- I4. With no Broad scope, `/retrieve text`'s top `limit` (before S19's post-storage
  filters) equals the result with k = 1000 whenever k = 1000 itself lost no rows to
  filters.
- I5. With `MINDGRAPH_HYBRID_TYPE_CANDIDATES` off and the depth at 1000, `hybrid` and
  `/retrieve/context` results are unchanged by this specification.
- I6. With it on, a type-restricted hybrid search over at most `N` live nodes of those
  types fuses each index's best `max(limit, min(depth, 100))` nodes of those types: no
  node of another type takes a place in the full-text list.

## Acceptance tests

Test set, fixed before Batch 1 (owner, 2026-12-01): the 40 rank-eval queries as keywords
and as sentences; 20 added short questions (under 7 distinct terms, so they keep their
stop words); the five-word stop-word control. Each action is timed in its own pass.

- A1 (engine, property): random corpora, OR queries, filters and lookups; filtered top-k
  equals the exhaustive path (I1), with ties, repeated terms, boosters, dangling postings,
  missing lookup rows (the reference path evaluates the same lookup), filters that pass
  every list entry, none of the first list, and nothing at all (the widening pass); an
  `:as_of` query with a transaction-time lookup fails; lookup key-shape mismatches fail at
  compile time.
- A2 (engine): k rows when k pass; all passing rows when fewer pass (I2).
- A3 (engine): a filter that errors on a row ranked after the k-th survivor does not fail
  the query, on both paths.
- A4 (engine): cancel and deadline interrupt a search over a term matching every
  document; overshoot past the deadline is measured on a single-term scan.
- A5 (engine, timing, `fts_topk` harness on its stop-word corpus, at 150,000 and
  1,500,000 documents): filters passing 70%, 1% and 0.1% of documents; filtered top-k is
  within 1.5× of unfiltered top-k at 70%, and no slower than `FTS_FORCE_EXHAUSTIVE` in
  every case; base-row and lookup-row reads are reported per case.
- A6 (rs, on the owner's-graph copy): every test-set query through `/retrieve text`
  returns identical uids, order and scores before and after D3 (I4); the shortfall counter
  stays at 0.
- A7 (rs, on the copy): `/retrieve text` keyword p50 ≤ 8 ms, sentence p50 ≤ 15 ms.
- A8 (rs): with the setting off, `hybrid` and `/retrieve/context` return identical
  results before and after (I5). With it on: D4a's gate 1, and a test that a type with
  more than `N` live nodes takes the other path.
- A9 (production, after the owner deploys Batches 1–2): `/retrieve text` p50 < 25 ms in
  every form of the test set except the stop-word control and the short questions, which
  are reported.
- A10 (after D5, on the copy and in production): every form p50 < 25 ms and p90 ≤ 30 ms,
  including the short questions; the stop-word control is reported; the public
  hybrid-recall benchmark's full-text p50 is at or below SQLite FTS5's (5.5 ms); the write
  budget of D5 holds.

## Layering ruling

Per `docs/strategy/LAYERING.md`: mechanism in the engine, meaning in MindGraph. D1, D2, D5
and D6 are generic engine mechanism; no MindGraph type or field reaches the engine. Which
filters, which lookup, which types form a candidate set, the stop-word list (rs #304) and
the fusion depth stay in rs.

## Rejected alternatives

- **Smaller k in rs alone.** Inexact (770 of 800 rows at k = 10, M3).
- **A deeper depth for the source-text search** (`SearchOptions::fts_depth`). Depth 3000
  recovers the chunks at 118 ms against 52 ms today; depth 10000 costs 189–326 ms (M4).
  D4a returns the same chunks as depth 10000 at 35 ms.
- **v3's D1: read each document's row as it enters the heap.** Exact, but about
  `(k/p) × (1 + ln(pM/k))` reads (160 for k = 10 over 400,000 matches at p = 0.7), a read
  budget, and a switch to score-order fetching. Lucene filters at admission because its
  filter is an in-memory bitmap; here it is a row read. Ranking a deeper list first reads
  about `k/p` rows and reuses `fts_fetch_ranked`.
- **v1's D1: record every match, then filter in selection rounds.** Rounds sized by the
  shortfall alone are unbounded under a selective filter. v4's widening is one pass, kept
  as a heap, and read best first.
- **v1's D3: copy node_type and tombstone_at into `node_search`.** About 45 code paths
  write `node` rows; `node_search` has a TxTime form whose schema drives migrate, rollback
  and restore; rs has no resumable migration runner; import and restore would write rows
  without the columns, and stale defaults fail open; it omitted `layer`. D2's lookup reads
  the same snapshot and cannot go stale.
- **A chunk-only full-text index.** The engine's partial indexes (`extract_filter`) see
  only the indexed relation's row, and `node_search` has no type (S3); a separate chunk
  relation has v1-D3's migration cost. D4a needs neither.
- **Filter as a required iterator or bitset (Lucene, Vespa pre-filter).** The engine has
  no index over arbitrary filter predicates. `candidates:` is the same idea for a set the
  host can enumerate, and D4a uses it where the set is small.
- **A candidate set read by the engine from a stored relation or index.** It would save
  passing the uids through the query (about half of M6's cost). Not needed at `N =
  10,000`; revisit if larger sets matter before Batch 2.
- **D5 gated on a production miss** (v3). One of that gate's conditions, the public
  benchmark against FTS5, is true today and D1–D3 cannot change it, so the gate decided
  nothing. D5 is committed and bounded by its write budget instead.
- **D5 and D6 first.** Per-hit work, not posting scans, dominates at k = 1000 (M1 against
  M3), and MaxScore gains nothing at that depth.
- **Stop-word removal in the engine or index.** Which words are noise is the host's
  decision; rs #304 does it at query time and keeps the index complete for phrases.

## Batches

0. **D4a**: one rs PR (the setting, the candidate path, A8), then gates 1 and 2 on the
   build box. No engine change, no dependency on the other batches.
1. **D1 + D2**: one mnestic PR with A1–A5. No storage-format change. Before merge, the rs
   suite runs against the branch (mnestic CI has no rs job).
2. **D3, and D4a's path for types above `N`**: one rs PR with A6–A8, after Batch 1 merges.
3. **Measure**: after the owner deploys Batches 0–2, the test set on production (A9). The
   next paid BEAM and HERB run carries D4b's depth-300 arm and, if gate 2 did not settle
   it, D4a's arm.
4. **D5**: one mnestic PR with its write-budget measurement, then A10.
5. **D6**: its own specification, if A10's latency targets are missed.

## Owner rulings recorded

- 2026-12-01: 25 ms is the floor; the objective is to be the best.
- 2026-12-01: commit to per-term statistics, bounded by a write budget (10%); keep
  per-block bounds gated; add short questions and a ten-times corpus to the test set; run
  the hybrid depth experiment.
- 2026-12-02: `MINDGRAPH_HYBRID_FTS_DEPTH` stays 1000.

Still the owner's to rule, when the evidence exists: turning D4a on by default (gate 3,
if reached) and moving the depth to 300 (D4b).

## Panel record (Pass 3, v1–v3)

Folded in v2: memory-budget plumbing (D1 threads `Poison` for cancel and deadline; budget
charging split to its own change); v1 D3 migration and write-path blockers (v1 D3 replaced
by D2); layer filter (lookup carries `layer`); Broad scope from any source (Residual 1);
hybrid fusion depth; unbounded rounds and out-of-order filter evaluation (D1 redesigned);
round fetch-count change (unfiltered fetch unchanged); post-storage filters (Residual 2);
silent shortfall (shortfall guard); call-site list (S20); filter sees the bound score;
`fts_search`'s two callers (S13); TxTime form of `node_search` (S3); D5 delta read cost
(deltas keyed by term); MaxScore under a filter; summation order and `df` source; bounds
per query, `k1 ≥ 0`; D6 stores summaries, not scores.

Folded in v3 (round 2): lookup on every filter path; as-of with a transaction-time lookup
rejected; logical-key and type rules; an exact read budget with a switch to score-order
fetching (superseded by v4's D1); cancellation inside term scans; constant-option grammar;
filter-local lookup names; separate missing-row counter; deterministic filters in I1.

Rejected: none. Superseded by redesign: v1-D3-specific findings on TxTime migration,
import, restore and repair (D2 reads `node` directly); v3's read budget (v4's D1 reads in
rank order and needs none).
