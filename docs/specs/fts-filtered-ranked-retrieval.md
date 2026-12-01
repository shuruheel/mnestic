# Filtered ranked full-text retrieval

Status: **DRAFT v3, 2026-12-01; owner approval required. Not approved.**
Covers mnestic and its adoption in mindgraph-rs. Roadmap row: MNESTIC-ROADMAP E7.

Provenance:
- Evidence: read-path plan (overlay `docs/plans/read-path-full-text-latency.md`), batches
  B0–B3 and O2 (overlay `docs/evidence/read-path-2026-12/RESULTS.md`).
- Pass 1 (grounding) and Pass 2 (draft v1): 2026-12-01.
- Pass 3 (panel, 2026-12-01): code-grounding verifier, engine adversary, rs consistency
  adversary. 29 findings (5 blockers, 18 major, 6 minor). All folded or rejected below;
  the record is at the end.
- Pass 4 (prior art, 2026-12-01): Lucene, Elasticsearch, Vespa, Tantivy. D1 changed from
  post-filter rounds to admission-time filtering; v1's D3 (copying filter columns into
  `node_search`) was replaced by D2's engine lookup.
- Pass 5 (simplification): applied in v2 (see Rejected alternatives).
- Pass 3, round 2 (2026-12-01, on v2's D1 and D2): no blockers; 4 major, 5 minor, all
  folded in v3 (lookup on every filter path, as-of and key rules, an exact read budget
  with a switch to score-order fetching, cancellation inside term scans).

## Problem

MindGraph's `/retrieve text` costs 262 ms p50 on sentence queries and 75 ms on keyword
queries on the owner's production graph (2026-12-01). The floor is 25 ms; the objective is
to be the best (owner, 2026-12-01).

Two causes, measured on a copy of that graph (O2):

1. **Per-hit work at k = 1000.** rs asks every FTS atom for `k = max(limit, 1000)` and
   applies its filters (live rows, the caller's excluded types, layer, scope) after the
   atoms. The engine reads the base row of each of up to 1,000 hits per index; rs then
   sorts up to 3,000 hits and joins `*node` for each. With the same postings scanned,
   keyword queries cost 75.5 ms at k = 1000, 15.8 ms at k = 100 and 5.4 ms at k = 10.
2. **Stop-word postings.** Sentences still cost 180 ms at k = 10, because the content
   index scans the postings of words such as "the". rs #304 drops stop words from
   sentence-length queries. With that and k = 10, sentences cost 10.7 ms p50, 26.5 ms p90.

A plain small k is not correct: filters drop 3–30% of each index's top hits, and at
k = 10 the production query returned 1,930 rows for 2,000 calls. The filters have to run
inside the engine's top-k.

## Verified current state

mnestic citations: `main` at `cf26dce0`. rs citations: `origin/main` on 2026-12-01
(`git show origin/main:<path>`).

| # | Claim | Where | Consequence |
|---|---|---|---|
| S1 | rs asks each FTS atom for `k = max(limit, 1000)`; live, type, layer and scope filters follow the atoms; then `:order -score, uid :limit {limit}` | rs `src/storage/cozo.rs:10711`, filters `:10772-10790`, final rule `:10853` | Up to 1,000 hits per index pay base-row reads, sort and join |
| S2 | `/retrieve text` searches `node:label_fts`, `node:summary_fts`, `node_search:search_text_fts`, combined by `max(score)`; the handler passes nine excluded types | rs `cozo.rs` `query_fts_search` (10677-10870); `mindgraph-server/src/handlers.rs:10001`, `:10016` | Three atoms, each at k = 1000 |
| S3 | `node_search` holds `uid => search_text` (plain form) and has a TxTime form; it carries no type, layer or tombstone | rs `src/storage/migrations.rs:117-121`; `src/storage/txtime_stage1.rs:286-296` | A filter on the content atom cannot see them |
| S4 | The plain-term top-k path is skipped whenever the atom has a `filter:` | mnestic `cozo-core/src/fts/indexing.rs:1206` | A filtered atom ranks every match by the slow path |
| S5 | Top-k also needs no `bind_spans`, no prefix literal, and one literal or an OR of literals | `indexing.rs:948`, `:952-967` | rs queries qualify |
| S6 | The merge visits each matching document once in key order, sums (BM25) or maxes (TF, TF-IDF) term scores in query-term order, and offers the document to a k-sized heap when its key changes | `indexing.rs:997-1033`; exhaustive order `:643-681` | A filter can be applied at that offer point |
| S7 | Base rows of ranked hits are read best first in batches of exactly the rows still needed; the filter sees the base tuple plus the bound score | `indexing.rs:1092-1147` (`need = k − survivors`, `:1105-1109`; score pushed before the filter, `:1117-1141`); `query/ra.rs:1265-1280` | The filter can test `score` |
| S8 | On a truncated top-k that leaves fewer than k rows, the engine re-ranks every match by the exhaustive path, which re-scans | `indexing.rs:1216-1219`, `fts_ranked_exhaustive` `:1070` | |
| S9 | Document frequency is counted by scanning each term's postings on every search | `fts_term_postings` `indexing.rs:872-938` (`:898`) | Common words cost a full range scan at any k |
| S10 | Corpus totals are persisted as base plus fixed-size per-transaction delta records, trusted per epoch, folded at `FOLD_AT` | `cozo-core/src/fts/persist.rs:1-55` (#113) | Pattern for per-term statistics, with a read-cost caveat (D4) |
| S11 | `fts_search` has two callers, the RA atom and the engine hybrid leg; neither passes `Poison` (cancel, deadline, memory budget) into it | `query/ra.rs:1330`; `runtime/hybrid.rs:1458`; `Poison` `runtime/db.rs:5385-5392` | A long merge cannot be cancelled or timed out today |
| S12 | Filters drop 3–30% of each index's top 1,000 hits on the owner's graph | O2 `live-*` rows | Admission-time filtering costs few extra reads |
| S13 | `hybrid_search_fused` feeds the whole FTS list (k = max(limit, 1000)) to reciprocal-rank fusion; fusion depends on the list's depth | rs `cozo.rs:14405`, `:14438`, fusion `~14720-14735`; mnestic `runtime/hybrid.rs:1263-1267` | Lowering hybrid's FTS k changes results even with no filter |
| S14 | Post-storage filters: `MindGraph::search` drops results above the caller's classification ceiling; `/retrieve text` applies `source` with a 3× over-fetch | rs `src/graph.rs:5243-5248`; `handlers.rs` ~10027-10036 | Responses can be shorter than `limit` today; unchanged here |
| S15 | Other FTS call sites keep their own k: `query_nodes_filtered_in_snapshot` (500), `fuzzy_resolve_alias[_scoped]` (100), `fts_resolve_aliases_batch`, `fts_search_by_type_batch` | rs `cozo.rs:11502`, `:15115`, `:15173`, `:15397`, `:15514` | Out of scope |

## Decisions

### D1 — Engine: admission-time filtering in the plain-term top-k (mnestic)

Seam: `fts_search_topk` (`indexing.rs:941`), its offer point (`fts_topk_offer`, `:1049`),
`fts_search` (`:1150`) and both callers of `fts_search` (S11).

- A filtered atom takes the top-k path (S4 no longer skips it).
- In the merge, a document whose score would enter the heap (it beats the current k-th,
  or the heap holds fewer than k) is first **admitted**: its base row is read and, with
  D2, its lookup row; the filter runs on the tuple plus the score; only a passing document
  enters the heap. A missing base row is a dangling posting and is skipped, as today.
- Admissions may be buffered and read in small `multi_get` batches (up to 32); each
  buffered document's score is checked against the threshold again after its batch is
  read, so batching never admits a document the heap would refuse.
- The heap's threshold therefore reflects passing documents only (prior art: Lucene
  applies FILTER clauses and live docs inside scoring, `MaxScoreBulkScorer`; Elasticsearch
  offers `post_filter` only for aggregations).
- **Cost.** With document keys independent of score (random UUIDs in MindGraph), a filter
  passing a share p costs about `(k/p) × (1 + ln(pM/k))` admission reads for M matches:
  about 116 for k = 10, M = 400,000, p = 1, and about 160 at p = 0.7. The exhaustive path
  reads about `k/p` rows (it fetches in score order), so admission does
  `1 + ln(pM/k)` times more reads: about 7,000 against 1,000 at p = 0.01. Worst cases (keys
  ordered like scores, or a filter rejecting the top scorers) read all M.
- **Read budget, exact switch.** When admission reads exceed `2 × k × (1 + ln(M/k))`
  (twice the unfiltered expectation, about 230 for k = 10, M = 400,000), or, after `2 × k`
  reads, rejected admissions exceed admitted ones, admission stops. The merge continues without reads,
  collecting every document that could still beat the current threshold of passing
  documents; these are sorted (score descending, key ascending) and fetched in score
  order from the postings already in memory, with the filter, until k pass. No re-scan;
  the result is unchanged (the same total order).
- The heap's rows are returned best first; their base rows are already read, so
  `fts_fetch_ranked` is not called for filtered atoms.
- Unfiltered atoms keep today's heap and fetch. On a dangling-posting shortfall, the
  merge re-runs from the postings already in memory with admission-time reads, instead of
  the exhaustive re-scan (S8); the postings therefore outlive the first pass.
- Order: score descending, then document key ascending, as on the exhaustive path (S6).
  Summation stays in query-term order. Scores are unchanged.
- A filter that errors fails the query. Admission evaluates the filter on documents the
  exhaustive path might never reach, so a filter that errors only on such a document fails
  here and succeeds there; I1 is stated for deterministic filters that do not error.
- `fts_search` receives the caller's `Poison` (S11; `ra.rs` clones it before moving it
  into `parent.iter`) and checks it every 65,536 postings in each term scan
  (`fts_term_postings` and the exhaustive scan), every 65,536 documents in the merge, and
  at each admission batch, so a long search honours cancel and deadline.
  Charging the postings to the query memory budget is a separate change to
  `docs/specs/memory-budget.md` (the postings already held in `TermPostings` are the
  dominant allocation and are uncharged today).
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

- **Grammar.** Two constant options, evaluated like `candidates:` (`program.rs:1578-1620`;
  options are `ident: expr`, `cozoscript.pest:69`, so a relation atom cannot be an option
  value). `lookup` without `filter` is an error.
- **Resolution** (in `SearchInput::normalize`, which has the transaction and the access
  check, `program.rs:1910-1916`): the relation must exist and be readable; its logical key
  (`index_key_len`, `relation.rs:577-582`) must equal the base relation's in length, with
  equal column types and no coercion; a Validity-keyed lookup is rejected.
- **Binding.** Lookup columns are filter-local names, appended to the filter's bindings
  after the atom's own bindings, score and spans, and cut off before output. A name equal
  to one of the atom's bindings is a compile error; lookup names never join with outer
  variables.
- **Reading.** The lookup row is read with `get_current_batch`, in the atom's snapshot,
  wherever the filter runs: at admission (D1) and in `fts_fetch_ranked` (the exhaustive
  path, shapes outside S5, and `FTS_FORCE_EXHAUSTIVE`, I1's reference).
- **As-of.** A lookup reads current belief. A query with `:as_of` whose FTS atom names a
  transaction-time lookup relation fails with `search::as_of_unsupported`;
  `apply_as_of_default` inspects the lookup option (`program.rs:1077-1090`).
- **Missing rows.** A document with no lookup row fails the filter and is counted in its
  own counter and diagnostic naming the lookup relation, not as a dangling posting.
- This is generic mechanism: a keyed semi-join evaluated with the filter. The engine
  learns nothing about MindGraph's schema.

### D3 — rs: `/retrieve text` filters move into the atoms, k = limit (mindgraph-rs)

Seam: `query_fts_search` in rs `cozo.rs`.

- The two `node` atoms take `filter:` with `tombstone_at == 0.0` and the type, layer and
  exclusion conditions now applied after the join (S1), and `k: limit`. The `node_search`
  atom takes the same filter through `lookup: 'node'` (D2) and `k: limit`.
- `score >= $min_score` may stay after the atom (ranking is by score, so it removes only
  the lowest survivors) or move into `filter:` (S7).
- Exact scope stays `candidates:`; the post-join scope rules are then redundant (the
  resolver's sets are subsets of them) and stay, unchanged.
- **Residual 1, Broad scope.** Any `ScopedUids::Broad` (project documents, spaces, or
  their intersection above the 20,000-node exact threshold) keeps `k = max(limit, 1000)`
  and the post-join scope rules. The request records which path ran.
- **Residual 2, post-storage filters (S14).** The classification ceiling and `source`
  filter keep their current behaviour and can still return fewer than `limit` rows, as
  today.
- **Shortfall guard.** If the final row count is below `limit` while some atom returned
  exactly `limit` rows, rs re-runs once with `k = max(limit, 1000)` and counts the event.
  Under D1–D2 the atoms and the post-join rules filter identically, so the counter should
  stay at zero; a non-zero count is a bug to investigate (A5).
- The final `*node` join stays and now covers at most `3 × limit` rows.

### D4 — Engine: persisted per-term statistics and MaxScore (gated, mnestic)

Starts only if the Batch 3 gate opens. The B3 prototype (mnestic #120, statistics in
memory) is the starting code.

- **Records.** Per term: base `(df, max_tf, min_doc_len)` and per-transaction deltas
  **keyed by term** (`[Bot, "tstats", term, txn_id]`), so a reader range-reads only its
  query terms, at most `FOLD_AT` small records each; writers never contend (prior art:
  RocksDB merge operator). The cost moves to writes, one extra key per distinct term per
  transaction; it is measured against the write-path baseline (W0b) before this batch
  merges.
- **Fallbacks.** An unseeded index, an untrusted epoch, or a search inside a write
  transaction with its own uncommitted changes counts postings and runs without MaxScore.
  Both the top-k and the exhaustive path take `df` from the same source within one query.
- **Bounds.** Term bounds are computed per query from the stored `(max_tf, min_doc_len)`
  with the query's `avgdl`, `k1`, `b` and booster, through the same scoring function
  (Lucene `MaxScoreCache`; Elasticsearch stores (tf, length), never scores). Deletes
  leave the bounds loose; a fold may tighten them by a scan. MaxScore runs only for BM25
  with `k1 ≥ 0` (validated at parse time, or MaxScore off).
- **With a filter.** The threshold comes from D1's heap of passing documents, so pruning
  never drops a document the filtered top-k needs.
- **Exactness.** Per-document term contributions are summed in query-term order whatever
  the order of discovery; repeated query terms are never merged.

### D5 — Engine: per-block bounds (gated, own specification)

Starts only after D4 is measured, and only if medium-common terms still miss the target.
No published system maintains block-max bounds over a mutable store with one row per
(term, document); Lucene and Tantivy compute them when immutable segments are written.
Its specification must define a block in key order, how inserts and deletes loosen a
block's bound, and when it is rebuilt, and must store (tf, length) summaries, never
scores.

## Invariants

- I1. For any query and a deterministic filter that does not error, a filtered top-k returns the same
  rows, order and scores as the exhaustive path (`FTS_FORCE_EXHAUSTIVE`, `fts/mod.rs:61`)
  on the same snapshot.
- I2. A filtered atom returns k rows whenever at least k matches pass; fewer only when
  every match has been considered.
- I3. No result is dropped to fit a cap. Resource limits fail the query; a long search
  honours cancel and deadline.
- I4. With no Broad scope, `/retrieve text`'s top `limit` (before S14's post-storage
  filters) equals the result with k = 1000 whenever k = 1000 itself lost no rows to
  filters.
- I5. `hybrid` results are unchanged by this specification.

## Acceptance tests

- A1 (engine, property): random corpora, OR queries, filters and lookups; filtered top-k
  equals the exhaustive path (I1), with ties, repeated terms, boosters, dangling postings,
  missing lookup rows (the reference path evaluates the same lookup), and a filter
  rejecting everything; an `:as_of` query with a transaction-time lookup fails; lookup
  key-shape mismatches fail at compile time.
- A2 (engine): k rows when k pass; all passing rows when fewer pass (I2).
- A3 (engine): cancel and deadline interrupt a search over a term matching every
  document; overshoot past the deadline is measured on a single-term scan.
- A4 (engine, timing, `fts_topk` harness on its stop-word corpus): filters passing 70%,
  1% and 0.1% of documents, and an adversarial case with score rising in key order;
  filtered top-k is within 1.5× of unfiltered top-k at 70%, and no slower than
  `FTS_FORCE_EXHAUSTIVE` in the other three (the read budget's switch guarantees the
  bound).
- A5 (rs, on the owner's-graph copy): the 40 rank-eval queries in all four forms through
  `/retrieve text` return identical uids, order and scores before and after D3 (I4); the
  shortfall counter stays at 0.
- A6 (rs, on the copy): `/retrieve text` keyword p50 ≤ 8 ms; sentence p50 ≤ 15 ms with
  stop words dropped; every form p90 ≤ 30 ms.
- A7 (rs): `hybrid` returns identical results before and after (I5).
- A8 (production, after the owner deploys): `/retrieve text` p50 < 25 ms in every form on
  the B1 script.

## Layering ruling

Per `docs/strategy/LAYERING.md`: mechanism in the engine, meaning in MindGraph. D1, D2, D4
and D5 are generic engine mechanism; no MindGraph type or field reaches the engine. Which
filters, which lookup, the stop-word list (rs #304) and the fusion depth stay in rs.

## Rejected alternatives

- **Smaller k in rs alone.** Inexact (1,930 of 2,000 rows at k = 10).
- **v1's D1: record every match, then filter in selection rounds.** Panel: rounds sized
  by the shortfall alone are unbounded under a selective filter (about 20,000 rounds for
  a 99.9%-rejecting filter over 400,000 matches), and a pre-fetched row past the k-th
  survivor can make a filter error where the exhaustive path succeeds. Prior art filters
  before heap entry. Admission-time filtering needs no match vector and no rounds.
- **v1's D3: copy node_type and tombstone_at into `node_search`.** Panel: about 45 code
  paths write `node` rows; `node_search` has a TxTime form whose schema drives migrate,
  rollback and restore; rs has no resumable migration runner; import and restore would
  write rows without the columns, and stale defaults fail open; it omitted `layer`, which
  custom types set per node. Prior art does favour denormalization (Lucene soft deletes,
  Elasticsearch's guidance), but D2's lookup reads the same snapshot, cannot go stale, and
  costs one point read per admission.
- **Filter as a required iterator or bitset (Lucene, Vespa pre-filter).** The engine has
  no index over arbitrary filter predicates, and a maintained live-documents bitmap would
  either encode host meaning or need its own write-path upkeep. Admission-time filtering
  gives the same threshold property. Revisit if A4's 1% case misses.
- **Lower k for `hybrid`.** Reciprocal-rank fusion depends on the FTS list's depth (S13).
  A smaller depth is a ranking change, judged on BEAM and HERB under the experiment-design
  noise floor, not a latency change. Proposed as a separate experiment.
- **D4 and D5 first.** O2 shows per-hit work, not posting scans, dominates keyword
  queries at k = 1000, and the floor is reachable without a format change.
- **Stop-word removal in the engine or index.** Which words are noise is the host's
  decision; rs #304 does it at query time and keeps the index complete for phrases.

## Batches

1. **D1 + D2**: one mnestic PR with A1–A4. No storage-format change; the deploy builds
   mnestic `main`.
2. **D3**: one rs PR with A5–A7, after Batch 1 merges.
3. **Measure**: after the owner deploys Batches 1–2, the B1 script on production (A8).
   **Gate for D4**: keyword p50 above 8 ms, any form's p50 above 25 ms, or sentence p90
   above 30 ms on production; or the public hybrid-recall benchmark's FTS p50 above SQLite
   FTS5's (5.5 ms, E7 row).
4. **D4**, if the gate opens.
5. **D5**: its own specification, if D4's measurements leave medium-common terms above
   target.

## Open questions for the owner

- Q1. D4 and D5 are gated on measurement rather than scheduled. The request was one
  specification covering them; this draft keeps them in it, gated. Agree?
- Q2. Hybrid keeps its FTS depth (I5). Run a separate fusion-depth experiment
  (BEAM/HERB) to see whether a smaller depth is both faster and no worse?

## Panel record (Pass 3, v1)

Folded: memory-budget plumbing (D1 now threads `Poison` for cancel and deadline; budget
charging split to its own change); v1 D3 migration and write-path blockers (v1 D3 replaced by
D2); layer filter (lookup carries `layer`); Broad scope from any source (Residual 1);
hybrid fusion depth (I5, hybrid out of scope); unbounded rounds and out-of-order filter
evaluation (D1 redesigned); round fetch-count change (unfiltered fetch unchanged);
post-storage filters (Residual 2); silent shortfall (shortfall guard); S13 call-site list
(S15 corrected: `semantic_search_query` is HNSW; two alias and type-batch sites added);
filter sees the bound score (S7); `fts_search`'s two callers (S11); TxTime form of
`node_search` (S3); D4 delta read cost (deltas keyed by term); MaxScore under a filter
(threshold from passing documents); summation order and `df` source (D4 exactness);
bounds per query, `k1 ≥ 0` (D4); D5 stores summaries, not scores.

Round 2 (v2's D1, D2), all folded: lookup on every filter path; as-of with a
transaction-time lookup rejected; logical-key and type rules; cost restated against the
exhaustive path with an exact read-budget switch; cancellation inside term scans;
constant-option grammar; filter-local lookup names; separate missing-row counter;
deterministic filters in I1.

Rejected: none. Superseded by the redesign: v1-D3-specific findings on TxTime migration,
import/restore and repair (no longer apply; D2 reads `node` directly).
