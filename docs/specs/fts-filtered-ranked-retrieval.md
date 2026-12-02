# Filtered ranked full-text retrieval

Status: **APPROVED v6, 2026-12-02.** The owner delegated approval that day on the
condition that the accepted recommendations of the Codex and Gemini reviews were in the
text; after three rounds they are. Batches 0–2 may start; Batch 4 needs its own reviewed
design addendum first (D5).
Covers mnestic and its adoption in mindgraph-rs. Roadmap row: MNESTIC-ROADMAP E7.

Provenance:
- Evidence: read-path plan (overlay `docs/plans/read-path-full-text-latency.md`), batches
  B0–B3 and O2 (overlay `docs/evidence/read-path-2026-12/RESULTS.md`); hybrid depth, stage 1
  (`hybrid-depth/README.md`); `/retrieve/context` by depth (`context-depth/README.md`);
  the v4 prototype and source-text measurements (`spec-v4/README.md`), all under the same
  evidence directory.
- Passes 1–5 on v1–v3: 2026-12-01 (grounding; draft; two panel rounds, 38 findings, all
  folded; prior art from Lucene, Elasticsearch, Vespa, Tantivy; simplification).
- v4 (2026-12-02): owner direction of 2026-12-01 (commit to per-term statistics under a
  write budget; bring hybrid search into scope; fix the test set), new measurements, and a
  redesign of D1. Re-grounded against mnestic `e5f109f4` and mindgraph-rs `a07b3e2`.
- External review of v4 (2026-12-02, owner's request): Codex (gpt-6.2-astra, high) and
  Gemini 4 Neon (high), each read-only against both checkouts and the evidence. 27
  findings (8 blockers, 17 major, 2 minor); both verdicts "do not approve" as drafted.
  All folded in v5.
- Confirmation round on v5 (2026-12-02, same reviewers): Gemini "approve with changes"
  (5 changes); Codex "do not approve" (1 blocker, 8 major, all on v5's new text). All
  folded in v6.
- Final round on v6 (2026-12-02): Gemini "approve", no blockers; Codex "approve with
  changes", one blocker with three text changes, made as written. The record is at the
  end.

## Problem

The floor for full-text search is 25 ms; the objective is to be the best (owner,
2026-12-01). Measured on the owner's production graph (162,000 live nodes) and on a copy
of it:

1. **Per-hit work at depth 1000.** `/retrieve text` costs 72 ms p50 in production after
   the stop-word change (rs #304) and `/retrieve hybrid` 74 ms after rs #308. rs asks
   every full-text atom for 1,000 hits and filters afterwards; the engine reads the base
   row of each hit. With the same postings scanned, the text query costs 75.9 ms at 1,000
   hits per index and 5.1 ms at 10 (M1, M3).
2. **Filtering after the cut loses results.** The source-text search of
   `/retrieve/context` is a hybrid search restricted to chunks. Chunks are 2% of the live
   nodes and long, so they rank low in the shared content index: the fifth-best chunk sits
   at rank 538 (median over 80 queries; 1,427 at p90; 3,762 at worst, M7). Through the
   endpoint, the search returns 345 of 400 chunks asked for at depth 1000 and nothing for
   4 of 80 queries; at depth 300, 190 of 400; at depth 10000, 398. This is why the default
   depth cannot be lowered today.
3. **Common-word postings.** Document frequency is counted by scanning each query term's
   postings on every search. A five-word stop-word query costs 345 ms in production;
   keyword queries at 10 hits per index still cost 46.5 ms at p90 (M3); the public
   hybrid-recall benchmark's full-text p50 is about 16 ms against SQLite FTS5's 5.5 ms.

A smaller depth alone is not correct for cause 1: filters drop 3–30% of each index's top
hits (far more for one query in the test set), and at 10 hits per index the query returned
770 of 800 rows over 80 calls and a different top 10 for 36 of them (M3).

## Verified current state

mnestic citations: `main` at `e5f109f4`. rs citations: `origin/main` at `a07b3e2`.

| # | Claim | Where | Consequence |
|---|---|---|---|
| S1 | `query_fts_search` asks each enabled FTS atom for `k = max(limit, 1000)`, joins the full `*node` row of every combined hit, applies live, type, layer, exclusion and scope filters in that join, then `:order -score, uid :limit` | rs `src/storage/cozo.rs:11253`, atoms `:11356-11375`, final rule `:11390-11397`, filters `:11307-11348` | Up to 1,000 hits per index pay base-row reads, the sort and the join |
| S2 | The atoms are `node:label_fts`, `node:summary_fts`, `node_search:search_text_fts`, each enabled by its own option and combined by `max(score)`. `/retrieve text` passes the default exclusions (nine types, fewer when the request names a type or asks for the ledger) | rs `cozo.rs:11350-11377`; `mindgraph-server/src/handlers.rs:9986-10009`, `:10013`, `:10028` | Up to three atoms |
| S3 | `query_fts_search` also serves `MindGraph::search`, `MindGraph::hybrid_search` when no query vector is given, and the text-only calls inside `/retrieve/context` | rs `src/graph.rs:5289`, `:5309-5330`; `mindgraph-server/src/ingestion.rs:7265`, `:9648`, `:10826` | D3 changes every one of them |
| S4 | `node_search` holds `uid => search_text` and has a TxTime form; it carries no type, layer or tombstone | rs `src/storage/migrations.rs:117-122`; `src/storage/txtime_stage1.rs:287` | A filter on the content atom cannot see them |
| S5 | The plain-term top-k path is skipped whenever the atom has a `filter:` | mnestic `cozo-core/src/fts/indexing.rs:1206-1212` | A filtered atom ranks every match on the slow path |
| S6 | Top-k also needs no `bind_spans`, no prefix literal, and one literal or an OR of literals | `indexing.rs:948-967` | rs queries qualify |
| S7 | The merge visits each matching document once in key order, sums (BM25) or maxes (TF, TF-IDF) term scores in query-term order, and keeps the best `k` in a heap whose root is the worst kept hit. The postings are local to `fts_search_topk` and dropped when it returns | `indexing.rs:969-1046`, `fts_topk_offer` `:1049-1066` | A deeper list costs heap work only; widening needs the postings kept |
| S8 | The heap breaks score ties on the encoded document-key bytes; the exhaustive path sorts decoded tuples | `indexing.rs:130-136`; `:1081-1085` | The two orders agree only where a key's encoding preserves its value order |
| S9 | `fts_fetch_ranked` reads base rows best first, in batches of exactly the rows still needed, skips a missing base row as a dangling posting before anything else, pushes the score, and evaluates the filter. A batch never exceeds the rows still needed, so no row beyond the k-th survivor is read or evaluated | `indexing.rs:1092-1148` | Best-first filtered reading exists; larger batches would need an explicit stop |
| S10 | On a truncated top-k that leaves fewer than k rows, the engine re-ranks every match on the exhaustive path, which scans the postings again | `indexing.rs:1213-1222`, `fts_ranked_exhaustive` `:1070-1087` | |
| S11 | A filter can name only the atom's own bindings | mnestic `cozo-core/src/query/ra.rs:1279-1293` | The `node` atoms must bind `node_type`, `layer`, `tombstone_at` to filter on them |
| S12 | For plain terms, `candidates:` restricts an FTS atom to a set of logical document keys, tested in memory against each posting during the scan; `df` still counts every posting. Each atom builds its own set from the option | `indexing.rs:872-930` (`:898-903`); `cozo-core/src/data/program.rs:1578-1620` | A small set filters with no row reads; scores are unchanged |
| S13 | Document frequency is counted by scanning each term's postings on every search | `indexing.rs:894-898` | Common words cost a full range scan at any k |
| S14 | Corpus totals are persisted (RocksDB only, on by default, an open option turns them off) as base plus fixed-size per-transaction delta records, trusted per epoch, folded by upkeep after `FOLD_AT` deltas; a write that changes no posting writes no delta | `cozo-core/src/fts/persist.rs:1-55`, `:339`; `indexing.rs:1274-1291`, `:1351-1364` (#113) | Pattern, and constraints, for per-term statistics (D5) |
| S15 | `fts_search` has two callers, the RA atom and the engine hybrid leg (which builds its own `FtsSearch` and its own `Poison`); neither passes `Poison` (cancel, deadline, memory budget) into `fts_search` | `query/ra.rs:1343`; `runtime/hybrid.rs:1297`, `:1458-1466`; `Poison` `runtime/db.rs:5401-5408` | A long merge cannot be cancelled or timed out today |
| S16 | `hybrid_search_fused` asks each FTS atom for `max(limit, depth)` hits, depth from `SearchOptions::fts_depth` (clamped to 1..=10000) or `MINDGRAPH_HYBRID_FTS_DEPTH` (default 1000); `fts_eligible` then joins `*node` and filters. Without `explain`, the fusion ranks ids and the rows of the returned nodes are read afterwards, in another snapshot | rs `cozo.rs:545-580`, `:15018-15022`, atoms `:15124-15133`, `fts_eligible` `:15309-15312`, `:15321-15346`; `src/query.rs:282-290` | The depth is counted over every node type, before the filters |
| S17 | The vector leg takes `3 × limit` neighbours of every type when filters are present and can size a deeper search from one probe (`vector_extra`); under an exact scope it scores the scope's embeddings exactly instead | rs `cozo.rs:15165-15170`, `:15212-15287` | The vector leg has two answers to a selective filter; the full-text leg has none |
| S18 | The source-text search: `node_type: Chunk`, content index only, `limit = chunk_candidates` (`chunk_limit`, or `max(3 × chunk_limit, 48)` under a time filter, `known_on`, an identifier or a resolved subject), `vector_extra` with passages, scope resolved with chunks included | rs `mindgraph-server/src/ingestion.rs:14415-14476`, constants `:832`, `:836` | The type-restricted hybrid search this specification changes |
| S19 | Other type-restricted searches: the context node search copies the request's type filters into its hybrid options; `fts_search_by_type_batch` and the name-witness query in `naming.rs` post-filter full-text hits by type | rs `ingestion.rs:8829-8856`; `cozo.rs:16056`; `src/naming.rs:1018-1026` | Same loss pattern; not changed here (D4a is opt-in per caller) |
| S20 | An exact scope (at most 20,000 nodes) is passed to the FTS atoms as `candidates:` today, resolved in an earlier read than the search | rs `cozo.rs:15030-15042`, `:11259-11271` | The mechanism D4a uses is in production |
| S21 | `node:type_tombstone_idx {node_type, tombstone_at}`; `CozoStorage::read_snapshot()` runs several queries on one snapshot | rs `migrations.rs:132`; `src/storage/maintenance_read.rs:60-80` | The live nodes of a type are one prefix scan, and it can share the search's snapshot |
| S22 | Post-storage filters: `MindGraph::search` and `hybrid_search` drop results above the caller's classification ceiling; `/retrieve text` applies `source` with a 3× over-fetch of the limit it passes down | rs `src/graph.rs:5289-5293`, `:5349`; `handlers.rs:10030-10040` | Responses can be shorter than `limit` today; unchanged here |
| S23 | Other FTS call sites keep their own k (floors of 500 and 100; the alias and type batches) | rs `cozo.rs:12061`, `:15711`, `:15769`, `:15945`, `:16056` | Out of scope; each keeps its formula |

Measured for v4 on the copy (80 queries: 40 rank-eval queries as keywords and as
sentences; warm p50; storage-level scripts timed in process, not HTTP calls;
`spec-v4/README.md`):

| # | Measurement | Result |
|---|---|---|
| M1 | Text query, today's shape (1,000 hits per index) | keyword 75.9 ms, sentence 81.0 ms |
| M2 | Text query, D1 prototype without widening: `node` atoms filtered in the atom at k = 10; content atom at k = 36 joined to `node`, a stand-in for D2 | keyword 7.3 ms, sentence 13.4 ms (p90 49.8 and 30.0); same rows, order and scores as M1 for 79 of 80 queries, and for 80 of 80 with the stand-in at k = 300. D2 itself and the widening pass are not measured |
| M3 | Text query, three atoms at k = 10 with no in-atom filter (the final join still filters) | keyword 5.1 ms, sentence 11.1 ms (p90 46.5 and 25.8); 770 of 800 rows |
| M4 | Source-text query (top 5 chunks) by depth, harness | 1000: 52 ms, 347 of 400 chunks, 4 queries with none. 3000: 118 ms, 397. 10000: 189 ms keyword, 326 ms sentence, 400. (Through the endpoint: 345, not run, 398.) |
| M5 | Source-text query with the content atom restricted to the live chunks by `candidates:` (3,166 uids, read from S21's index on every call; no eligibility join) | 100 chunks deep: 35 ms keyword, 37 ms sentence; 400 of 400 chunks; the same top 5 in the same order as depth 10000 for 80 of 80 queries. 1,000 deep: 45 and 52 ms, the same results. 20 deep: 32–35 ms, 77 of 80 queries the same |
| M6 | Cost of M5 against the size of the set (other node types; one index; loaded box, 2 passes: rough) | 7,800 uids: 47 ms. 13,800: 65 ms. 27,600: 83 ms. 55,700: 145 ms. Reading the set costs about 1.2 ms per 1,000 uids |
| M7 | Rank of the n-th best chunk in the content index | 5th: 538 median, 1,427 p90. 25th: 1,747 median, 3,645 p90. 100th: 4,513 median, 8,503 p90 |

## Decisions

### D1 — Engine: a filtered atom ranks a deeper list, then reads best first (mnestic)

Seam: `fts_search` (`indexing.rs:1150`), `fts_search_topk` (`:941`), `fts_fetch_ranked`
(`:1092`), and both callers of `fts_search` (S15).

- A filtered atom takes the top-k path (S5 no longer skips it). The merge ranks the best
  `h = 2k + 16` matches (saturating) without reading any row; an unfiltered atom keeps
  `h = k`. `k` may be any positive integer, so neither heap reserves capacity from it:
  both grow with the matches found, with checked arithmetic and a memory-budget check
  before each growth.
- `fts_fetch_ranked` is unchanged (S9): it reads that list best first in batches of the
  rows still needed and stops at the k-th survivor. Per ranked key, in this order: base
  row present (else a dangling posting, skipped); with D2, lookup row present (else a
  missing lookup row, skipped); filter; admission.
- **Widening, at most once.** If the list is exhausted with fewer than k survivors and
  matches were cut off, the merge runs once more over the same postings, which
  `fts_search` now owns for the whole search (S7), and keeps every match that ranks
  strictly after the list's last entry in the total order, in a best-first heap.
  `fts_fetch_ranked` continues from that heap until k rows survive or no match is left.
  Postings are not scanned again: today's S10 scan goes away for filtered and unfiltered
  atoms alike.
- **Total order.** Score descending, then document key ascending in decoded tuple order,
  as `fts_ranked_exhaustive` sorts today (S8). The top-k path compares encoded key bytes
  and runs only for an index whose document-key column types all encode in exactly that
  order; a per-type property test establishes the list, and vector columns, untyped
  (`Any`) columns and lists containing either do not qualify. Any other index keeps the
  exhaustive path and its tuple comparator. Admission to the list, the list's output, the
  widening boundary and the heap all use this one order. Summation stays in query-term
  order.
- **Exactness.** The list and the heap are consecutive prefixes of that order and rows
  are filtered in it, so the result is the first k passing matches: the same rows, order
  and scores as the exhaustive path.
- **Cost.** Reads are the rank of the k-th passing match: about `k / p` rows for a filter
  passing a share `p` near the top of the ranking (15 rows for k = 10 at p = 0.7), against
  about 160 for v3's admission-time design. A widening pass costs a second merge
  (`O(P log T)` for P postings of T terms), `O(M)` to build the heap over M matches, and
  `O(log M)` per row then read; its heap is one key reference and one score per match,
  charged to the query memory budget when the query has one.
- **Worst case.** A filter that fewer than k matches pass reads a row for every match, in
  batches no larger than k, as the exhaustive path does for a filtered atom today (S5).
  The share that passes near the top can be well below a filter's share of the relation
  (chunks are 2% of nodes and under 1% of the best 500 content hits, M7). A selective
  condition therefore belongs in a candidate set where the host can enumerate one (D3,
  D4a), not in `filter:`; cancel and deadline bound the rest.
- A filter that errors on an evaluated row fails the query, as today.
- `fts_search` receives the caller's `Poison` (S15; the engine hybrid leg passes its own).
  One counter per search is checked every 65,536 postings or documents across the corpus
  statistics scan on a cold cache, the term scans (`fts_term_postings` and the exhaustive
  scan), both merges, the heap build, the ordered extraction of the list and of the heap,
  and between read chunks (a batch is read in chunks of at most 1,024 rows), so a long
  search honours cancel and deadline. Charging the postings themselves to the memory budget is a separate
  change to `docs/specs/memory-budget.md`.
- Query shapes outside S6 keep today's path.

### D2 — Engine: keyed lookup for the filter (mnestic)

An FTS atom may name a stored relation keyed like its base relation, and columns of that
relation that `filter:` may use:

```cozoscript
~node_search:search_text_fts{ uid |
    query: $q, k: $k, bind_score: score,
    lookup: 'node', lookup_bind: ['node_type', 'layer', 'tombstone_at'],
    filter: tombstone_at == 0.0 && node_type != 'Chunk' }
```

- **Grammar.** Two options, each evaluated to a constant like `candidates:`
  (`program.rs:1578-1620`; options are `ident: expr`, `cozoscript.pest:69`, `:113`).
  `filter:` alone stays valid. If either lookup option is given, both of them and
  `filter:` are required.
  `lookup_bind` is a non-empty list of distinct column names of the lookup relation, none
  equal to a binding the atom writes, to `bind_score` or to `bind_spans` (checked on the
  names as written, before the compiler renames repeated variables).
- **Resolution** (in `SearchInput::normalize`, which passes its transaction on to
  `normalize_fts`): the option is evaluated once per search atom, and that one name and
  handle serve target validation, the access check, the `:as_of` check, column binding and
  execution. The target is a stored base relation: a name containing `:` (an index) and a
  temporary relation (`_` prefix) are rejected explicitly, and the relation is resolved
  with `get_relation_for_read` (`cozo-core/src/runtime/relation.rs:143`) so the effective
  read permission applies. Its logical key (`index_key_len`, `runtime/relation.rs:580-582`) must equal the
  base relation's in length and in exact column type; a lookup relation with a Validity
  column anywhere in its key is rejected.
- **Binding.** Lookup columns are filter-local names, appended to the filter's bindings
  after the atom's own bindings (S11), score and spans, and cut off before output, so the
  score stays the last output column (the engine hybrid leg relies on it and sets no
  lookup). Lookup names never join with outer variables.
- **Reading.** For each batch `fts_fetch_ranked` reads the base rows, then the lookup rows
  of the keys whose base row exists, with `get_current_batch` on the logical key, in the
  atom's snapshot. It is the one place a filter runs, on every path (top-k, exhaustive,
  shapes outside S6, `FTS_FORCE_EXHAUSTIVE`).
- **As-of.** A lookup reads current belief. A query with `:as_of` whose FTS atom names a
  transaction-time lookup relation fails with `search::as_of_unsupported`, also when the
  base relation is plain; `apply_as_of_default` sees the target through the same single
  evaluation (`program.rs:1023-1117`).
- **Missing rows.** A document with a base row and no lookup row fails the filter and is
  counted in its own counter and diagnostic naming the lookup relation. With neither row
  it is a dangling posting.
- This is generic mechanism: a keyed semi-join evaluated with the filter. The engine
  learns nothing about MindGraph's schema.

### D3 — rs: `query_fts_search` filters in the atoms, k = limit (mindgraph-rs)

Seam: `query_fts_search` in rs `cozo.rs`; it serves every caller in S3.

- The two `node` atoms bind `node_type`, `layer` and `tombstone_at` (S11) and take
  `filter:` with `tombstone_at == 0.0` and the type, layer and exclusion conditions now
  applied in the final join (S1), and `k: limit`. The `node_search` atom takes the same
  filter through `lookup: 'node'` (D2) and `k: limit`. `limit` is the limit the storage
  call receives (the handler's over-fetch included); a limit of 0 returns empty before any
  atom is built. `node_types: Some([])` keeps today's meaning, no type condition.
- `score >= $min_score` stays after the atom (ranking is by score, so it removes only the
  lowest survivors).
- A type restriction over at most `N` live nodes is passed as a candidate set, read as in
  D4a on the search's snapshot, instead of a filter condition, so a rare type never drives
  the read count; liveness, layer and exclusions stay in `filter:`.
- **Scope.** An unscoped search, and one whose exact scope `query_fts_search` resolves
  itself, take this path; the scope is then resolved on the search's snapshot and passed
  as `candidates:`. The final rule keeps its join, its filters and its scope rules and now
  covers at most `3 × limit` rows.
- **What the result is.** Each atom returns its `limit` best eligible hits in the order
  `score DESC, uid ASC`. A node in the top `limit` of the full eligible ranking by
  `max(score)` is among the `limit` best of the atom that gives its maximum, so it is
  returned with its true score; every other node is returned with a score no higher than
  its true one. The result is therefore the top `limit` of the full eligible ranking on
  that snapshot. For a scope resolved by this call, `include_chunks` is derived from the
  atoms' effective type condition: a present `node_types` takes precedence over
  `node_type`, an empty list admits every type, and `exclude_node_types` still applies
  (today's helper combines the two fields, `src/query.rs:341`, and can leave chunks out of
  a scope whose search admits them). I4 states the permitted differences from today's
  query.
- **Residual 1, scopes this path cannot make exact.** Two cases keep today's query
  unchanged (`k = max(limit, 1000)`, candidates as today, post-join scope rules): any
  `ScopedUids::Broad` (project documents, spaces, or their intersection above the
  20,000-node exact threshold), and an exact scope the caller resolved earlier and passed
  in (`opts.resolved_scope`), whose members can have changed before the search's snapshot:
  with `k = limit`, a member revoked in between could take a place and then be dropped by
  the recheck. The request records which path ran.
- **Residual 2, post-storage filters (S22).** The classification ceiling and `source`
  filter keep their current behaviour and can still return fewer than `limit` rows.

### D4 — rs: hybrid search (mindgraph-rs)

Seam: `hybrid_search_fused` in rs `cozo.rs`; its caller for source text (S18).

**D4a. A type-restricted hybrid search can rank only nodes of those types.** Needs no
engine change.

- **Opt-in per caller.** `SearchOptions` gains `type_candidates: bool`, false by default.
  The source-text search (S18) sets it when `MINDGRAPH_HYBRID_TYPE_CANDIDATES` is on (off
  by default). No other caller changes; S19's are candidates for later adoption, each
  behind its own check.
- With the option set and a non-empty type restriction, rs opens one read snapshot (S21)
  and on it reads the live nodes of the requested types (deduplicated, minus
  `exclude_node_types`) from `node:type_tombstone_idx`, stopping at `N + 1` rows in all,
  `N = 10,000`. A snapshot holds an execution permit until it is closed, so every read the
  search makes while it is open (scope, the embedding count, the vector leg's sizing
  probe, the fused query) goes through it, and it is closed before the rows are read,
  before the vector extras are fetched and before any fallback to today's path.
- At most `N` rows: the set, intersected with an exact scope when there is one, is passed
  to every enabled FTS atom as `candidates:` (S12, S20), and the fused query runs on the
  same snapshot. Every full-text hit is then a live node of a requested type. The depth is
  unchanged: `max(limit, depth)`, an explicit `fts_depth` honoured as today. An empty set
  returns no results (the same snapshot shows no live node of those types). An exact scope
  the caller resolved earlier restricts the set as given; the eligibility join rechecks
  it, as today.
- More than `N` rows: today's path, and a counter records it. `N` is an enumeration
  budget, not a claim about selectivity: at this graph's 2% chunk share it covers graphs
  up to about 500,000 live nodes. Past it the search degrades to today's behaviour, not
  below it. The follow-up, when a tenant's counter shows it, is a candidate set cached
  per relation generation (Lucene's `LRUQueryCache`, Elasticsearch's node query cache) or
  read by the engine from the index; it is not designed here.
- `fts_eligible`, the vector leg and the fusion are unchanged. Conditions the set does not
  encode (layer, a Broad scope's rules) still filter after the cut, as today, over a list
  that now holds only nodes of the requested types. Rows of the returned nodes are read
  afterwards in another snapshot, as since rs #308.
- Reciprocal-rank fusion gives no guarantee at any finite depth: a node the vector leg
  ranks well gains from its full-text rank however deep that is. The depth is therefore
  left where it is, and a smaller one is an experiment (gate 1), not a default.
- **Rollout.** The change returns chunks today's search misses and can reorder the fused
  chunks; a reordering of fused chunks once cost BEAM 1.0 point (comment at rs
  `cozo.rs:15222-15231`). Gates, in order, each on a pinned graph copy and pinned query
  vectors, compared per request:
  1. Free, on the owner's-graph copy, through `/retrieve/context` in the request shapes
     of `context-depth/README.md` plus one with a time filter (48 candidates) and one with
     passages (`vector_extra`); the manifest of requests and the held-out queries are
     frozen before the first run. Arms: `off`; `off-10000` (the source-text search at
     depth 10,000, every other search at baseline); `on`; `on-full` (`on` with the
     source-text depth at `N`, so every candidate chunk is ranked); `on-100` (`on` capped
     at 100 chunks); and `reference`, which fuses the full eligible lexical ranking with an
     exact vector ranking of the candidate set's embeddings (the comparison Vespa makes
     when a filter is selective). Recorded per request: ordered chunk, node and article
     ids, counts, whether the candidate path ran, and a hash of the rendered text. Pass for
     `on`: the path ran for every request whose source-text search had a lexical query; no
     request returns fewer chunks than `off` or `off-10000`; node and article ids identical
     to `off`; context p50 on a quiet box, arms interleaved, not more than 5% above `off`.
     Reported, not gating: ordered chunk ids of `on` against `off-10000`, `on-full` and
     `reference`, and `on-100` on the 40 held-out queries. A cap and an exact vector leg
     are adopted only by a later ruling on those numbers.
  2. Free: a replay of the retrieval requests of BEAM-100K and of HERB (their own
     questions, request shapes and settings) with the setting on and off. If the path ran
     and every response is identical in what the reader model receives, the setting
     changes nothing those benchmarks can measure and it turns on without a paid run.
     Gates 1 and 2 are repeated on the build that carries Batch 2 before that conclusion
     is relied on, since D3 changes the text-only searches inside a context read.
  3. Otherwise one arm in the next paid BEAM and HERB run (already planned, owner
     2026-12-02), scored on the same questions as the baseline arm. For each benchmark let
     Δ be the arm's score minus the baseline's on those questions and `m` the margin: for
     BEAM 1.3 points (the two-run null of 2026-11-17); for HERB the spread of a repeated
     baseline arm in that run, by a calculation written down before scoring and applied
     before the treatment arm's scores are read. Δ ≥ 0 passes; −m ≤ Δ < 0 is
     inconclusive, and the setting stays off unless a repeat run passes; Δ < −m fails.
     Both benchmarks must pass.
  The setting is removed once the default is decided.

**D4b. The depth of searches with no type restriction.** With D4a on, the source-text
search's full-text list no longer mixes types, which removes the reason the depth could
not move. The evidence for 300: on `/retrieve hybrid`, 3 of 800 top-10 results change, all
at positions 8–10, and the top 3 are the same for 79 of 80 queries; in
`/retrieve/context`, 2 of 655 nodes in the 8-node shape and 28 of 2,215 in the 27-node
shape; hybrid p50 on the copy falls 40% with rows read after the fusion (97.6 to 58.3 ms).
Depth 300 runs as one arm of the same paid run with gate 3's rule. Both arms have D4a
on, honour an explicit `fts_depth`, and keep 1,000 for every type-restricted search (the
candidate path and the above-`N` path alike); only the default for unrestricted searches
differs, 1,000 against 300, and the effective depth is recorded per call. A default
approved on that result uses the same rule: the setting then governs unrestricted searches
only. The default moves only on that result and the owner's ruling. Until then it stays
1000.

**Not done: in-atom filters for hybrid searches.** Unrestricted searches' filters pass
70–97% of hits, so moving them into the atoms saves one join of ids and changes the fused
lists slightly; not worth a second ranking change. For a type too large for a candidate
set, an in-atom type filter reads `k / p` rows with `p` unknown (M7 scales to tens of
thousands of reads on a graph ten times larger), so that path stays as today until the
follow-up above.

### D5 — Engine: persisted per-term statistics and MaxScore (mnestic)

Committed (owner, 2026-12-01), built after Batch 2. Starting code: the B3 prototype
(mnestic #120, statistics in memory), which took its benchmark-shaped harness from 18 to
2.7 ms p50 and sentence queries at k = 100 from 181 to 8 ms, and gained nothing at
k = 1000, which is why D5 follows D3.

The review of v4 showed the record format, its trust protocol and the pruning rules need
more than this section can fix. **Batch 4 therefore starts with a design addendum to this
specification, reviewed by a panel before any code**, and the addendum must meet these
requirements:

- **Records.** Per index and term: a base `(df, max_tf, min_doc_len)` and deltas keyed by
  term, one per index, distinct changed term and committed transaction, written in the
  same transaction as the postings and only when a posting changes (S14's no-op guards),
  so a reader range-reads only its query terms.
- **Trust.** Term records carry their own version and index generation, separate from
  the corpus totals' marker: an engine that maintains totals but not term records must
  leave them untrusted, and a reindex or an incompatible writer invalidates them.
  Untrusted, unseeded, over a per-term read budget of deltas, or inside a write
  transaction with its own uncommitted changes, a search counts postings and runs without
  MaxScore. Both the top-k and the exhaustive path take `df` from the same source within
  one query.
- **Folding.** How upkeep finds the terms to fold without scanning the vocabulary (a
  per-index set of dirty terms), and how a seed or fold stays correct under concurrent
  writers and readers.
- **Write budget.** Measured before the batch merges, on a pinned workload (corpus,
  document length and distinct terms, transaction size, indexes per document, concurrency,
  enough writes to include folds): single-document write p50 and bulk ingest throughput
  may each worsen by at most 10%. Over budget, records are kept only for common terms,
  held in an in-memory set so that a write does no extra read; a term enters the set when
  a search that counted its postings finds `df` above the threshold, and is then seeded
  exactly. The fallback must pass the same budget.
- **Bounds and pruning.** Bounds come per query from `(max_tf, min_doc_len)` through the
  scoring function, rounded up so that floating-point order never puts a bound below a
  true score; a rewrite that raises a term's `tf` must raise `max_tf`. MaxScore runs only
  for BM25 with finite `k1 ≥ 0`, finite boosters and finite `idf`. A document is pruned
  only when its bound is strictly below the threshold, and the threshold is the score of
  the h-th best match (D1's h) among candidate-admissible documents only.
- **With D1.** When the first list yields k survivors, nothing the result needs was
  pruned. Otherwise the widening pass is one complete, unpruned reconstruction on the
  same snapshot: it scans the postings MaxScore skipped, rescoring every document in
  query-term order with the same `df` and candidates, and continues from D1's boundary.
- **Exactness.** Per-document term contributions are summed in query-term order whatever
  the order of discovery; repeated query terms are never merged.

### D6 — Engine: per-block bounds (gated, own specification)

Starts only after D5 is measured, and only if A10's latency targets are missed. No
published system maintains block-max bounds over a mutable store with one row per (term,
document); Lucene and Tantivy compute them when immutable segments are written. Its
specification must define a block in key order, how inserts and deletes loosen a block's
bound, and when it is rebuilt, and must store (tf, length) summaries, never scores.

## Invariants

- I1. For any query and a deterministic filter that does not error, a filtered top-k
  returns the same rows, order and scores as the exhaustive path (`FTS_FORCE_EXHAUSTIVE`,
  `fts/mod.rs:61`) on the same snapshot.
- I2. A filtered atom returns k rows whenever at least k matches pass; fewer only when
  every match has been considered.
- I3. No result is dropped to fit a cap. Resource limits fail the query; a long search
  honours cancel and deadline.
- I4. Outside Residual 1 (unscoped, or an exact scope resolved on the search's snapshot),
  `query_fts_search` returns the top `limit` of the full eligible ranking on that snapshot
  (`max(score)` over the enabled indexes; `score DESC, uid ASC`), before S22's
  post-storage filters. A difference from today's query must trace to an eligible hit that
  its per-atom cut at 1,000 removed, or to a chunk its scope resolver left out although
  the effective type condition admits it. Inside Residual 1 the query and its results are
  today's.
- I5. A search that runs the fused path (a query vector is given and embeddings are
  configured) is unchanged by Batches 1–2 with `MINDGRAPH_HYBRID_TYPE_CANDIDATES` off and
  the depth at 1000. A search that falls back to `query_fts_search`, and whatever a context
  read derives from its text-only searches, changes only as I4 allows.
- I6. With `type_candidates` set and at most `N` live nodes of the requested types, every
  node in a full-text list of the fused query is a live node of a requested type on the
  query's snapshot, and the set is complete for that snapshot within any scope the caller
  supplied.

## Acceptance tests

Test set, frozen in `mindgraph-benchmarks/rank-eval/` before Batch 0's gate 1 with its manifest
(query files, request shapes, harness revision, limits, warm-up and repeats): the 40
rank-eval queries as keywords and as sentences; 20 added short questions (under 7
distinct terms, so they keep their stop words); the five-word stop-word control
(reported, no threshold); 40 further queries held out for gate 1's capped arm. Each action
is timed in its own pass, at the storage level and through the endpoint separately.

- A1 (engine, property, against a reference written in the test: score every
  candidate-admissible match, sort by D1's total order, then visit in rank order checking
  base row, lookup row when asked for, and predicate, stopping at the k-th admission or
  the first evaluated error): random corpora, OR queries, filters and lookups; filtered
  top-k
  and the exhaustive path both equal the reference (I1), with ties (an equal-score group
  on both sides of `h`), repeated terms, boosters, dangling postings, missing lookup rows,
  both missing, `candidates:` with `filter:` and `lookup:`, plain and transaction-time
  base and lookup relations in every combination with updated and retracted rows, filters
  that pass every list entry, none of the first list, and nothing at all (the widening
  pass). An index with a vector-typed key takes the exhaustive path, and of two
  equal-score documents keyed `[-1]` and `[+1]` it returns `[-1]` at k = 1. Validation
  and execution of a lookup use one resolution of its target. Every D2 compile
  error has a case: an unpaired option, an empty or repeated `lookup_bind`, an unknown
  column, a name collision, an index or temporary relation as target, an unreadable
  target, a key mismatch, a Validity key, and `:as_of` with a transaction-time lookup.
- A2 (engine): k rows when k pass; all passing rows when fewer pass (I2).
- A3 (engine, against the same reference): a filter that errors on a row ranked after the
  k-th survivor does not fail the query; one that errors on a dangling posting's lookup
  row does not either; one that errors at or before the k-th survivor does.
- A4 (engine): cancel and deadline interrupt a search during the cold statistics scan, a
  term scan, each merge, the extraction of the list and of the heap, and the read loop; on
  the 1,500,000-document corpus the overshoot past the deadline is at most 50 ms, and the
  longest uninterruptible storage call is reported. A very large `k` on a tiny corpus
  neither panics nor allocates for `k`; a memory budget too small for the heap fails the
  query.
- A5 (engine, timing, the `fts_topk` harness with the stop-word corpus generator of
  mnestic #120, brought in with Batch 1, at 150,000 and 1,500,000 documents): filters
  passing 70%, 1%, 0.1% and 0% of documents, and one that rejects in rank order; filtered
  top-k within 1.5× of unfiltered top-k at 70%, and within 1.1× of
  `FTS_FORCE_EXHAUSTIVE` in every case; rows read, predicates evaluated and peak memory
  reported per case.
- A6 (rs, on the owner's-graph copy): every test-set query through `query_fts_search`
  returns the top `limit` of the full eligible ranking (I4), computed by the exhaustive
  path at unbounded depth over an independently computed eligible set; each difference
  from today's query is traced to one of I4's two causes. In a separate fixture, a search
  of a space holding one live matching chunk, with no exclusions and no scope passed in,
  returns that chunk both for `node_types: Some([])` and for `node_type: Person` with
  `node_types: Some([Chunk])`. Covered:
  `node_type`, `node_types` (within and above `N`, and empty), `layer`, `min_score`,
  limit 0, and an exact scope resolved by the call. Under Residual 1 (Broad scope, or an
  exact scope passed in) results equal today's query, and their gap to the full ranking is
  reported separately.
- A7 (rs, on the copy): the `/retrieve text` shape at the storage level, keyword p50
  ≤ 8 ms and sentence p50 ≤ 15 ms; the endpoint's figures are reported beside them.
- A8 (rs): I5 with a query vector, without one, and with one while embeddings are not
  configured; D4a's gate 1; a test that a type with more than `N` live nodes takes today's
  path and counts it; with a test hook between the candidate read and the fused query of
  one request, a commit that inserts a higher-scoring node, retypes or tombstones the best
  hit, or creates the first node of the type changes neither that request's set nor its
  ranking, and the next request sees it in both; passages and a Broad scope's sizing run
  with execution admission at one permit; on a pinned graph the fused ranking is the same
  with and without `explain`, the vector extras checked separately.
- A9 (production, after the owner deploys Batches 1–2): `/retrieve text` p50 < 25 ms on
  the keyword and sentence forms; the short questions and the control are reported.
- A10 (after D5, on the copy and in production): every form p50 < 25 ms and p90 ≤ 30 ms,
  short questions included; the public hybrid-recall benchmark's full-text p50 at or
  below SQLite FTS5's, both run on the same host and corpus; D5's write budget holds.
- A11 (D5 correctness, before A10): persisted `df`, scores and results equal an
  independent posting scan after rewrites (including one that raises `tf` with `df`
  unchanged), deletes, rollback, overlapping readers and writers, a reindex, and a clean
  reopen after writes by an engine without D5; a case that prunes and then widens, with
  repeated terms, boundary ties and a high-scoring non-candidate.

## Layering ruling

Per `docs/strategy/LAYERING.md`: mechanism in the engine, meaning in MindGraph. D1, D2, D5
and D6 are generic engine mechanism; no MindGraph type or field reaches the engine. Which
filters, which lookup, which types form a candidate set, the stop-word list (rs #304) and
the fusion depth stay in rs.

## Rejected alternatives

- **Smaller k in rs alone.** Inexact (770 of 800 rows and 36 of 80 top-10 lists changed at
  k = 10, M3).
- **A deeper depth for the source-text search** (`SearchOptions::fts_depth`). Depth 3000
  recovers the chunks at 118 ms against 52 ms today; depth 10000 costs 189–326 ms (M4).
  D4a returns the same chunks as depth 10000 at about today's cost or less (M5).
- **v3's D1: read each document's row as it enters the heap.** Exact, but about
  `(k/p) × (1 + ln(pM/k))` reads (160 for k = 10 over 400,000 matches at p = 0.7), a read
  budget, and a switch to score-order fetching. Lucene filters at admission because its
  filter is an in-memory bitmap; here it is a row read.
- **Read batches larger than the rows still needed, and reading the lookup row before the
  base row** (v4). Both change which rows are read or evaluated relative to the exhaustive
  path (a dangling posting's filter would run; a decode error could surface from a row
  never needed) and matter only for selective filters, which D3 and D4a keep out of
  `filter:`.
- **A shortfall guard that re-runs at k = 1000** (v2–v4). rs cannot see per-atom row
  counts in one query, a `min_score` makes a short result legitimate, and the guard
  cannot detect a full but wrong result. A6 checks the parity it was guarding.
- **An in-atom type filter for types above `N`** (v4). See D4.
- **Capping a candidate search's depth at 100 by default** (v4). Measured on one request
  shape and one graph; it is an arm of gate 1 instead.
- **v1's D1: record every match, then filter in selection rounds.** Rounds sized by the
  shortfall alone are unbounded under a selective filter. The widening is one pass, kept
  as a heap, and read best first.
- **v1's D3: copy node_type and tombstone_at into `node_search`.** About 45 code paths
  write `node` rows; `node_search` has a TxTime form whose schema drives migrate, rollback
  and restore; rs has no resumable migration runner; import and restore would write rows
  without the columns, and stale defaults fail open; it omitted `layer`. D2's lookup reads
  the same snapshot and cannot go stale.
- **A chunk-only full-text index.** The engine's partial indexes (`extract_filter`) see
  only the indexed relation's row, and `node_search` has no type (S4); a separate chunk
  relation has v1-D3's migration cost. D4a needs neither.
- **Filter as a required iterator or bitset (Lucene, Vespa pre-filter).** The engine has
  no index over arbitrary filter predicates. `candidates:` is the same idea for a set the
  host can enumerate, and D4a uses it where the set is small.
- **D5 gated on a production miss** (v3). One of that gate's conditions, the public
  benchmark against FTS5, is true today and D1–D3 cannot change it, so the gate decided
  nothing. D5 is committed and bounded by its write budget instead.
- **D5 and D6 first.** Per-hit work, not posting scans, dominates at k = 1000 (M1 against
  M3), and MaxScore gains nothing at that depth.
- **Stop-word removal in the engine or index.** Which words are noise is the host's
  decision; rs #304 does it at query time and keeps the index complete for phrases.

## Batches

0. **D4a**: the frozen test set and gate manifest; one rs PR (the option, the setting, the
   candidate path on one snapshot, A8's D4a tests); then gates 1 and 2 on the build box.
   No engine change, no dependency on the other batches.
1. **D1 + D2**: one mnestic PR with A1–A5. No storage-format change. Before merge, the rs
   suite runs against the branch (mnestic CI has no rs job).
2. **D3**: one rs PR with A6–A8, after Batch 1 merges; then gates 1 and 2 again on that
   build.
3. **Measure**: after the owner deploys Batches 0–2, the test set on production (A9). The
   next paid BEAM and HERB run carries D4b's depth-300 arm and, if gate 2 did not settle
   it, D4a's arm.
4. **D5**: its design addendum and panel review; then one mnestic PR with the write-budget
   measurement and A11; then A10.
5. **D6**: its own specification, if A10's latency targets are missed.

## Owner rulings recorded

- 2026-12-01: 25 ms is the floor; the objective is to be the best.
- 2026-12-01: commit to per-term statistics, bounded by a write budget (10%); keep
  per-block bounds gated; add short questions and a ten-times corpus to the test set; run
  the hybrid depth experiment.
- 2026-12-02: `MINDGRAPH_HYBRID_FTS_DEPTH` stays 1000.
- 2026-12-02: v4 goes to Gemini 4 Neon and Codex for review; the specification is approved
  once their accepted recommendations are in.

Still the owner's to rule, when the evidence exists: turning D4a on by default if gate 3
is reached; a depth cap or an exact vector leg for the source-text search (gate 1's
reported arms); moving the depth to 300 (D4b).

## Notes for implementation review

From the final round; none changes a decision.

- D1: the key-type property test also covers tuple-typed and nullable key columns.
- D2: `apply_as_of_default` runs before `normalize`, so the evaluated lookup target is
  carried from the first to the second (for example by rewriting the option to a
  constant).
- D3: Residual 1 is keyed on a passed-in `Exact` or `Broad` scope, not on
  `resolved_scope.is_some()` (unscoped `/retrieve text` requests pass `Some(Unscoped)`,
  `mindgraph-server/src/lib.rs:2386-2389`); a type set and an exact scope resolved on the
  snapshot are intersected before `candidates:`; the snapshot closes before rows are
  hydrated.
- D4a: the `explain` branch hydrates rows itself and must also close the snapshot first;
  the identifier lookup clones the source-text options (`ingestion.rs:14456-14458`), so
  decide whether it inherits `type_candidates`; under a time filter a deeper chunk
  ranking can replace an in-window chunk by a higher-scoring one outside the window,
  which gate 1's chunk count would show.
- A4: assert the returned rows in the large-`k` case (the `i64` to `usize` cast truncates
  on 32-bit targets). A8: capture the in-flight ranked uids before hydration in the
  tombstone case; check revocation of the best member of a passed-in exact scope under
  Residual 1.

## Review record

**v1–v3 panels (2026-12-01).** Folded in v2: memory-budget plumbing (`Poison` threaded
for cancel and deadline; budget charging split out); v1 D3's migration and write-path
blockers (replaced by D2); layer filter; Broad scope from any source; hybrid fusion depth;
unbounded rounds and out-of-order filter evaluation; post-storage filters; call-site list;
filter sees the bound score; `fts_search`'s two callers; TxTime form of `node_search`; D5
delta read cost; MaxScore under a filter; summation order and `df` source; bounds per
query; D6 stores summaries. Folded in v3: lookup on every filter path; as-of with a
transaction-time lookup rejected; logical-key and type rules; cancellation inside term
scans; constant-option grammar; filter-local lookup names; separate missing-row counter;
deterministic filters in I1. Superseded: v1-D3 findings on migration, import, restore and
repair; v3's read budget.

**External review of v4 (2026-12-02; Codex 17 findings, Gemini 10).** All accepted and
folded in v5:

- Tie order differs between the heap (encoded bytes) and the exhaustive sort (tuples) for
  some key types (Codex 1): S8; D1 total order; A1.
- The candidate set and the search ran on different snapshots (Codex 2, Gemini 2): one
  snapshot (S21, D3, D4a, I6, A8).
- Reading the lookup row first and larger read batches changed which rows are evaluated,
  and the batch size was undefined after zero survivors (Codex 3, Gemini 1, 5): both cut;
  per-key order stated in D1; A3 against an independent reference.
- Lookup resolution: indexes and temporary relations as targets, effective read access,
  Validity anywhere in the key, option pairing and name collisions, `:as_of` on a constant
  expression, the engine hybrid leg (Codex 4, Gemini 7): D2; A1.
- D5: trust marker separate from corpus totals, stale `max_tf`, strict pruning with
  conservative rounding, non-finite `k1`, thresholds from admissible documents, skipped
  postings on widening, fold discovery, no-op writes, the fallback's promotion route, the
  write-budget workload (Codex 5, 12, 13; Gemini 3, 6): D5 now requires a reviewed design
  addendum meeting these; A11.
- D4a's depth counted type members, not eligible nodes, under a Broad scope or a layer
  condition; an explicit `fts_depth` was clamped; `node_types: Some([])` changed meaning;
  fusion has no finite-depth guarantee (Codex 6, Gemini 2): depth left unchanged, cap
  moved to a gate arm, D3 and D4a wording.
- D3's proof is against the full eligible ranking, not today's cut; the shortfall guard
  misfires and cannot see per-atom counts; limit 0 (Codex 7, Gemini 9): D3, I4, A6; guard
  cut.
- Other callers reach the same code: type-restricted context searches, hybrid without a
  vector, text-only context calls (Codex 8): S3, S19; D4a opt-in per caller; I5.
- Widening: posting ownership, best-first heap, costs, memory charge, cancellation points
  (Codex 9): S7, D1, A4, A5.
- `N` is not a selectivity bound and the above-`N` filter path would read tens of
  thousands of rows on a larger graph (Codex 10, Gemini 4): above `N` stays on today's
  path; scaling limit and follow-up stated.
- Gates could pass without the path running or with different chunks, and gate 2 named the
  wrong queries (Codex 11, Gemini 8): gates rewritten per request, with activation
  counters, benchmark replays, margins and an inconclusive outcome; D4b compared against
  D4a on.
- Measurement labels: rows against calls, storage-level timing, harness against endpoint
  counts, the 46% figure, the B3 harness (Codex 14, Gemini 10): Problem, M1–M6, D4b, D5.
- Acceptance protocol: manifests, held-out queries, A5's corpus, timing boundaries, the
  FTS5 comparison, A4's threshold, A5's tolerance and 0% case (Codex 15, Gemini 8): test
  set, A1–A11.
- Grounding qualifiers and missing call sites (Codex 16, Gemini 10): S2, S12, S14, S16,
  S18, S19, S23.
- Prior art: Vespa's exact nearest-neighbour search under a selective filter (Codex 17):
  gate 1's reference arm. Lucene's cached filter sets (Gemini): D4a's follow-up.

Rejected: none.

**Confirmation round on v5 (2026-12-02).** Gemini: 8 of its 9 findings resolved, 1 partly;
5 changes required. Codex: 7 resolved, 9 partly; 9 new findings. All accepted and folded
in v6:

- The normative tie order is the decoded tuple order; byte comparison only where a key
  type preserves it; `Any` and lists excluded as well as vectors; A1 asserts the winner
  (Codex 2, Gemini 1): D1, A1.
- An exact scope resolved before the search's snapshot can lose a result at `k = limit`
  (Codex 1, Gemini 3): D3 resolves its own exact scope on the snapshot; a scope passed in
  keeps today's query (Residual 1); I4, I6, A6.
- The test reference must stop at the k-th admission or first evaluated error, and
  `filter:` alone stays valid (Codex 3): D2 grammar, A1, A3.
- The lookup target is evaluated once and used for every check; indexes and temporary
  relations are rejected explicitly, since `get_relation_for_read` accepts both (Codex 4,
  Gemini 2): D2, A1.
- Broad scope keeps today's query in full; I5 follows whether the fused path runs;
  `explain` compared on the fused ranking only (Codex 5): Residual 1, I5, A6, A8.
- A snapshot holds an execution permit: every read while it is open goes through it
  (Codex 6): D4a, A8.
- Heaps must not reserve from `k`; cancellation during extraction and inside large read
  batches (Codex 7): D1, A4.
- Gate 1 lacked its comparison arms and compared against a shallower list; gate 3 had
  overlapping outcomes and an undefined HERB margin; the manifest could be frozen after
  gate 1; a waiver from Batch 0 need not hold after Batch 2 (Codex 8, Gemini 4, 5): gates
  1–3, test set, Batches 0 and 2.
- The depth-300 arm also changed type-restricted searches (Codex 9): D4b's selection rule.
- A8's snapshot tests placed the write between requests (Codex, finding 2 status): A8.

Rejected: none.

**Final round on v6 (2026-12-02).** Gemini: all resolved, no new blocker, "approve".
Codex: its nine round-2 findings resolved; one new blocker, an existing scope-resolver
case that D3's exactness claim exposed (`include_chunks` ignores the precedence of
`node_types`, so an exact scope can omit chunks the search admits); "approve with
changes". Its three text changes are in D3, I4 and A6 as written. Both reviewers'
remaining remarks are under "Notes for implementation review".
