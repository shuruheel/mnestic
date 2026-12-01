# Filtered ranked full-text retrieval

Status: **DRAFT v1, 2026-12-01; owner approval required. Not approved.**
Covers mnestic and its adoption in mindgraph-rs. Roadmap row: MNESTIC-ROADMAP E7.

Provenance: read-path plan (overlay `docs/plans/read-path-full-text-latency.md`), batches
B0–B3 and O2 (overlay `docs/evidence/read-path-2026-12/RESULTS.md`). Method: spec-authoring
passes 1 (grounding, 2026-12-01) and 2 (this draft). Passes 3–5 pending.

## Problem

MindGraph's `/retrieve text` and the text leg of `hybrid` cost 262 ms p50 on sentence
queries and 75 ms on keyword queries on the owner's production graph (2026-12-01). The
latency floor is 25 ms; the objective is to be the best (owner, 2026-12-01).

Two causes, measured on a copy of that graph (O2):

1. **Per-hit work at k = 1000.** rs asks every FTS atom for `k = max(limit, 1000)` and
   applies its filters (live rows, nine excluded node types, scope) after the atoms. The
   engine reads the base row of each of the 1,000 hits per index, then rs sorts up to
   3,000 hits and joins `*node` for each. With the same postings scanned, keyword queries
   cost 75.5 ms at k = 1000, 15.8 ms at k = 100 and 5.4 ms at k = 10.
2. **Stop-word postings.** Sentences keep costing 180 ms at k = 10, because the content
   index scans the postings of words such as "the". rs #304 drops stop words from
   sentence-length queries; with that and k = 10, sentences cost 10.7 ms p50, 26.5 ms p90.

A plain small k is not correct: filters drop 3–30% of each index's top hits, and at
k = 10 the production query returned 1,930 rows for 2,000 calls. The filters have to run
inside the engine's top-k, which has to continue until k hits pass them.

## Verified current state

All mnestic citations are `main` at `cf26dce0`; rs citations are `origin/main` on
2026-12-01.

| # | Claim | Where | Consequence |
|---|---|---|---|
| S1 | rs asks each FTS atom for `k = max(limit, 1000)` and filters after the atoms (live, type exclusions, scope rules), then `:order -score, uid :limit {limit}` | rs `src/storage/cozo.rs:10711`, `:10853`; hybrid `:14438` | 1,000 hits per index pay base-row reads, sort and join |
| S2 | `/retrieve text` searches three indexes: `node:label_fts`, `node:summary_fts`, `node_search:search_text_fts`; combined by `max(score)` | rs `cozo.rs` `query_fts_search` (10677–10870) | Three atoms, each at k = 1000 |
| S3 | `node_search` holds only `uid => search_text` | rs `src/storage/migrations.rs:117-121` | A filter on the content atom cannot see type or tombstone |
| S4 | The engine's plain-term top-k path is skipped whenever the atom has a `filter:` | mnestic `cozo-core/src/fts/indexing.rs:1206` | A filtered atom falls back to ranking every match by the slow path |
| S5 | The top-k path also requires no `bind_spans`, no prefix literal, and a query that is one literal or an OR of literals | `indexing.rs:948`, `:965`, `:952-963` | rs queries satisfy all three (OR of plain terms, no spans) |
| S6 | Base rows of ranked hits are read best first in `multi_get` batches until k rows survive; the filter runs on each fetched row; dangling postings are skipped | `indexing.rs:1092-1147` | The survive-until-k loop already exists |
| S7 | If the top-k result was truncated and fewer than k rows survived, the engine reranks every match by the exhaustive path | `indexing.rs:1216-1219`, `fts_ranked_exhaustive` `:1070` | Exact today, but a filtered search would often pay the slow path |
| S8 | Each term's postings are one row per (term, document) carrying positions, tf and document length; document frequency is counted by scanning the term's range on every search | `fts_term_postings` `indexing.rs:872-938` (`out.df += 1` at `:898`) | Common words cost a full range scan, independent of k |
| S9 | Corpus totals (`N`, token count) are persisted as base plus per-transaction delta records in each index's key range, trusted per epoch, folded by upkeep | `cozo-core/src/fts/persist.rs:1-37` (#113) | The pattern a per-term statistic would reuse |
| S10 | A `:put` that leaves an index's extracted text unchanged skips that index's FTS work | `cozo-core/src/query/stored.rs:526-530` | Extra non-text columns on `node_search` cost a row write, not a reindex |
| S11 | `candidates:` restricts eligibility by key without changing scores; `filter:` runs on fetched base tuples after ranking | `docs/specs/fts-candidates.md` | Scope with an exact allowlist already reaches the engine |
| S12 | Filters drop 3–30% of each index's top 1,000 hits on the owner's graph | O2 `live-*` rows | Small k with in-engine filtering is cheap |
| S13 | Other rs FTS call sites use their own k floors: `query_nodes_filtered_in_snapshot` (500), `semantic_search_query`, `fuzzy_resolve_alias[_scoped]` (100) | rs `cozo.rs:11502`, `:13632`, `:15115`, `:15173` | Out of scope here; listed so adoption is explicit |

## Decisions

### D1 — Engine: filtered plain-term top-k (mnestic)

The plain-term top-k path serves filtered atoms too. Seam: `fts_search`
(`indexing.rs:1150`), `fts_search_topk` (`:941`), `fts_fetch_ranked` (`:1092`).

- When the atom has no `filter:`, behavior is unchanged: the merge keeps a k-sized heap.
- When it has one, the k-way merge (which already visits every posting of every query
  term) records every matched document as `(key, score)` in one compact vector instead of
  offering it to a k-sized heap. Ranking then proceeds in rounds: select the best
  `r = 2 × (k − survivors)` remaining entries (`select_nth_unstable_by`, then sort those
  r), fetch their base rows in one `multi_get`, apply the filter, and repeat on the
  remainder until k rows survive or every match has been tried.
- The same rounds replace the exhaustive fallback (S7) for unfiltered plain-term queries
  whose top-k lost rows to dangling postings.
- Order is score descending, then document key ascending, exactly as the exhaustive path
  (S7). Scores are unchanged: `N`, `avgdl` and document frequency stay index-global, as
  with `candidates:` (S11).
- The match vector is charged to the query's memory budget (governed transactions). A
  query that exceeds the budget fails with the memory error; nothing is truncated.
- Query shapes outside S5 (AND, NOT, phrases, NEAR, prefix, spans) keep today's path.

### D2 — rs: filters move into the atoms, k = limit (mindgraph-rs)

Seam: `query_fts_search` and `hybrid_search_fused` in rs `cozo.rs`.

- The two `node` atoms take `filter: tombstone_at == 0.0` plus the type and layer
  conditions that today follow the join (S1), and `k: limit`.
- The `node_search` atom takes the same filter over its new columns (D3) and `k: limit`.
- `score >= $min_score` stays after the atom: ranking is by score, so the threshold only
  removes the lowest-ranked survivors and the top `limit` stays exact.
- Exact scope (`candidates:`) is unchanged. **Broad space scope** (`space_scope_node`
  join, more than the 20,000-node exact threshold) cannot be expressed as an atom filter;
  for that case rs keeps `k = max(limit, 1000)` and the post-join filter. This is a stated
  residual, not a silent fallback: the request logs which path ran.
- The final `*node` join stays (it returns the full node), now over at most
  `3 × limit` rows.

### D3 — rs: `node_search` carries `node_type` and `tombstone_at` (mindgraph-rs)

- Schema: `node_search { uid: String => search_text: String default '', node_type:
  String default '', tombstone_at: Float default 0.0 }`.
- Migration: a new relation is created, rows are copied with the two columns taken from
  `node`, the FTS index is built on it, and the old relation is dropped, inside rs's
  existing migration runner, once per database, resumable. Its cost is measured on the
  owner's-graph copy before the batch ships (acceptance A8).
- Every write of a `node_search` row writes both columns. Every path that changes a
  node's `tombstone_at` or `node_type` (tombstone, restore, cascade, merge, retype) also
  writes its `node_search` row in the same transaction; by S10 this does no FTS work.
- A consistency check (`node_search` columns equal `node`'s for every uid) runs in tests
  and as a repair backfill that rewrites mismatched rows.

### D4 — rs: adoption scope

`/retrieve text` and `hybrid` adopt D2 in this work. The call sites in S13 keep their k
floors; each is a separate change once D1 has shipped and been measured.

### D5 — Engine: persisted per-term statistics and MaxScore (gated, mnestic)

Starts only if the Batch 3 gate below says so.

- Each FTS index carries, per term, a base record `(df, max_tf, min_doc_len)` and
  per-transaction delta records, in the index's key range above the postings, on the
  #113 pattern (S9): one delta key per write transaction per index whose value lists the
  terms it changed, so writers never contend; readers sum base and deltas in their
  snapshot; upkeep folds them; records are trusted per epoch.
- `df` is exact. `max_tf` only grows and `min_doc_len` only shrinks on writes; deletes
  leave them loose, which keeps them valid upper bounds; a fold may tighten them by a
  scan.
- Search reads each query term's statistics instead of counting its postings, and
  MaxScore skips the postings of non-essential terms by seeking. The B3 prototype
  (mnestic #120, in memory) is the starting code.

### D6 — Engine: per-block score bounds (gated, mnestic)

Starts only after D5 is measured, and only if medium-common terms still miss the target.
Postings gain per-block summaries (score upper bound per run of about 128 postings in key
order), so block-max pruning can skip blocks of medium-common terms. This is a storage
format change and gets its own specification before code.

## Invariants

- I1. For any query and filter, the rows, order and scores of a filtered top-k equal those
  of the exhaustive path (`FTS_FORCE_EXHAUSTIVE`) on the same snapshot.
- I2. A filtered atom returns k rows whenever at least k matching rows pass the filter;
  fewer only when every match has been tried.
- I3. No result is dropped to fit a cap; resource limits fail the query loudly.
- I4. `node_search.node_type` and `node_search.tombstone_at` equal `node`'s for every uid
  after every committed transaction.
- I5. rs's top `limit` for `/retrieve text` and `hybrid` is the same set and order as with
  k = 1000 whenever k = 1000 did not itself lose rows to filters.

## Acceptance tests

- A1 (engine, property): random corpora, random OR queries and filters; filtered top-k
  equals the exhaustive path on rows, order and scores (I1), including ties, dangling
  postings and a filter that rejects everything.
- A2 (engine): k rows come back when k pass; a filter passing fewer than k returns all
  of them (I2).
- A3 (engine): a query whose match vector exceeds a small memory budget fails with the
  memory error.
- A4 (engine, timing): the `fts_topk` harness with a filter rejecting 30% of documents:
  filtered top-k within 1.5× of unfiltered top-k at the same k.
- A5 (rs): on the owner's-graph copy, the 40 rank-eval queries in all four forms return
  identical uids, order and scores before and after D2/D3 (I5).
- A6 (rs): `node_search` consistency after tombstone, restore, cascade, merge and retype;
  the repair backfill fixes a seeded mismatch and is idempotent (I4).
- A7 (rs, timing on the copy): keyword p50 ≤ 8 ms, sentence (stop words dropped) p50
  ≤ 15 ms, every form p90 ≤ 30 ms.
- A8 (rs): the D3 migration's time and peak memory on the copy, recorded before Batch 2
  merges.
- A9 (production, after the owner deploys): every form p50 < 25 ms on the B1 script.

## Layering ruling

Per `docs/strategy/LAYERING.md`, mechanism in the engine, meaning in MindGraph. D1 is
generic engine mechanism: any host with a filtered FTS atom benefits, and no MindGraph
type or field reaches the engine. Which filters, which columns to denormalize, and the
stop-word list (rs #304) are MindGraph's. D5 and D6 are engine mechanism.

## Rejected alternatives

- **Smaller k in rs without engine filtering.** Measured inexact (1,930 of 2,000 rows at
  k = 10).
- **Over-fetch in rs (k = 4 × limit) with a re-query when too few survive.** rs cannot
  tell which atom lost rows after the max-combine without per-atom queries; two round
  trips on the miss path; still a guess at the factor.
- **An engine filter that looks up another relation (join inside the atom).** New
  semantics in the engine for one host's schema; D3's denormalization costs one row write
  per tombstone (S10).
- **D5 and D6 first.** O2 shows per-hit work, not posting scans, dominates keyword
  queries at k = 1000, and that the floor is reachable without a format change. They
  remain in this specification, gated on measurement.
- **Stop-word removal in the engine or index.** Meaning (which words are noise) is the
  host's; rs #304 does it at query time and keeps the index complete for phrases.

## Batches

1. **D1** — mnestic PR: filtered top-k, A1–A4. No format change; no release needed for
   production (the deploy builds mnestic `main`).
2. **D3, then D2 + D4** — rs PRs: the `node_search` migration and write paths with A6 and
   A8; then the atom filters and k = limit with A5 and A7.
3. **Measure** — after the owner deploys Batches 1–2: B1 script on production (A9).
   **Gate for D5:** keyword p50 above 8 ms, any form's p50 above 25 ms, or the public
   hybrid-recall benchmark's FTS p50 above SQLite FTS5's (5.5 ms, E7 row).
4. **D5** — if the gate opens: persisted per-term statistics and MaxScore.
5. **D6** — its own specification, if D5's measurements leave medium-common terms above
   target.

## Open questions for the owner

- Q1. D3 changes `node_search`'s schema with a one-off migration on every tenant
  database. Acceptable, given its measured cost (A8)?
- Q2. D5 and D6 are gated on measurement rather than scheduled. The original request was
  one specification covering them; this draft keeps them in it, gated. Agree?
