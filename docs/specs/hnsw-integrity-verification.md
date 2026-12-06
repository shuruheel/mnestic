# HNSW Integrity Verification (issue #56, phase 1)

**Status:** DRAFT v1, 2026-12-06. Not approved. Nothing here is user-visible yet: no sysop, no public method, no syntax.
**Tracks:** GitHub `shuruheel/mnestic#56` (phase 1: failure corpus, pinned invariants, proposed read-only surface).
**Grounding commit:** `main` `7426043c` (0.21.0, layout v2 default) plus branch `feat/hnsw-integrity-verify`.
**Evidence:** `cozo-core/src/runtime/hnsw/verify/corpus.rs` (crate-internal tests; they need raw store access and the private verifier). Run with
`cargo test -p mnestic --features storage-rocksdb --lib hnsw::verify::corpus`.

---

## 1. What exists today

`SessionTx::verify_hnsw_index` (`cozo-core/src/runtime/hnsw/verify.rs`) is crate-internal, used only by tests, and dispatches on `manifest.layout_version`. It returns `Err` on the **first** violation (`bail!`), otherwise an `HnswVerifyReport` with counts. Two counts are reported, not errors: `bottom_layer_orphans` (layer-0 vertices with in-degree 0) and `unreachable_from_ep` (layer-0 vertices a BFS from the entry point does not reach).

### 1.1 Layout v2 (`verify_hnsw_index_v2`), before this branch

| Check | How |
|---|---|
| `OUT` key and value decode | `split_out_key`, `V2VertexRecord::decode` on every record |
| Degree cap per layer (`m_max0` / `m_max`) | per record |
| Entries sorted by `(dist, key_bytes)`, no self-edge, no duplicate neighbour | per record |
| `diverse_prefix` soundness when the flag is set | fetches the prefix's base vectors and recomputes pairwise distances |
| `REV` rows: empty value, decodable, no duplicates, exact bijection with `OUT` edges | full `REV` scan into a set |
| Canary: absent iff index empty; `top_level` equals the topmost `OUT` layer; `ep_key_bytes` has an `OUT` record on that layer | point get |
| Layer-0 vertex set equals the set of `(key, field, sub_idx)` vectors in base rows that pass the index filter | full base scan |
| Orphans and reachability (counts only) | in-memory BFS on layer 0 |

Not checked: that a neighbour entry names a vertex that exists (dangling neighbour); that a vertex on layer `L < 0` also exists on `L + 1 … 0`; that a vertex's `vec_hash` matches its base vector or is the same on every layer; that stored edge `dist` matches the vectors; anything outside the `OUT`, canary and `REV` key ranges.

### 1.2 Layout v1 (`verify_hnsw_index_v1`)

Walks **base rows**, not the index: for each expected vector it reads its layer-0 neighbours and checks the degree cap, then BFS from the entry point. It never looks at index vertices that have no base row, never checks that neighbours exist, never checks hashes or `ignore_link` symmetry. A base row missing from the index shows up only as orphan/unreachable counts.

### 1.3 Supplementary v2 checks added on this branch

`verify_hnsw_index_v2_supplementary` (additive; `verify_hnsw_index` now runs it before the existing v2 checks). Same error style (`bail!` on first violation). Read-only. Two sequential `OUT` scans and one base scan; memory is one map entry per `OUT` record (layer, key bytes, 32-byte hash).

1. **Dangling neighbour:** every `OUT` entry's destination has an `OUT` record on the same layer.
2. **Layer contiguity:** a vertex on layer `L < 0` has an `OUT` record on `L + 1`.
3. **Hash parity:** all `OUT` records of one vertex carry the same `vec_hash`; the layer-0 `vec_hash` equals `Vector::get_hash()` of the vector the base row holds now, unless the row's raw tuple-key bytes are in `exempt_tuple_keys` (the hook for W4 `PENDING` rows, §7). Presence of the vertex is left to the existing set-equality check.

v1 got no new checks: v1 is no longer the default, `::reindex` upgrades it to v2, and §2 shows `::reindex` clears every v1 class in the corpus.

---

## 2. Damage classes

Each row is a corpus test (`corpus.rs`, test name in the first column). Every case runs on mem, SQLite and RocksDB. "Old" is the verifier before this branch, "now" is `verify_hnsw_index` on this branch. "Local repair" says whether the intended state can be derived without guessing (phase 2 candidates); otherwise the fallback is `::reindex`. `::reindex` was run at the end of every case and cleared it (verifies without error; every vertex reachable on layer 0 is found by search).

| # / test | Damage | Old verifier | Now | User-visible today | Local repair derivable? |
|---|---|---|---|---|---|
| D1 `d1_base_row_missing_from_index` (cozo#231 shape; via `import_relations`) | Base row with a vector, no vertex | v2: **Err** (layer-0 set). v1: counts only (orphan + unreachable ≥ 1) | same | Search silently never returns the row. An identical `:put` is short-circuited (`stored.rs` `vectors_same && filter_same`) and does **not** heal it. | Yes: insert the vector (must bypass the short-circuit). |
| D2 `d2_stale_vector_under_index` (via `import_relations`) | Base vector changed, graph built for the old one | v2: **missed**, except when a neighbour's `diverse_prefix` recheck happens to read the new vector. v1: **missed** | v2: **Err** (hash parity) | Search runs and scores the new vector, but the vertex's edges were chosen for the old position (recall loss, silent). Identical `:put` does not heal. | Yes: remove + reinsert the vertex. |
| D3 `d3_index_vertex_without_base_row` (cozo#232 shape; via `import_relations` delete) | Vertex whose base row is gone | v2: **Err** (layer-0 set, or earlier "Cannot find compound key" from the prefix recheck). v1: **missed** | same | Every search that reaches it fails: `Cannot find compound key for HNSW v2` (v1: `… for HNSW: ([11], 1, -1)`). Inserts failed too in every run observed. `:rm` of the vanished row succeeds and leaves the vertex (pinned). | Yes: run the existing removal on the vertex; bypass planning needs only the neighbours' vectors (`hnsw_plan_remove_layer_v2` excludes the removed node). |
| D4 `d4_dangling_neighbour` | Vertex records and base row gone, in-edges (with consistent `REV`) remain (interrupted removal) | **missed** | **Err** (dangling neighbour) | Every search fails: `Cannot find compound key for HNSW v2`. | Yes: drop the dangling entries and their `REV` rows; then report orphans (dropping edges can strand vertices). |
| D4b `d4b_dangling_neighbour_base_row_present` | As D4, base row still present | **Err** (layer-0 set) | **Err** (dangling neighbour) | Every search fails: `corrupt HNSW v2 index: missing OUT record on layer 0`. | Yes: as D4, then insert the vector (D1). |
| D5 `d5_missing_rev_row_turns_fatal_after_rm` | One `REV` row missing for a live edge | **Err** (missing REV) | same | None at first. An ordinary `:rm` of the destination then **succeeds** and leaves the forward edge (removal finds predecessors through `REV`), producing D4; search then fails. | Yes: `REV` is a function of `OUT`; add the row. |
| D6 `d6_extra_rev_row_blocks_rm` | `REV` row with no forward edge | **Err** (REV count) | same | Search fine. `:rm` of the destination fails (`missing forward edge for REV`) and rolls back. | Yes: delete the row. |
| D7 `d7_canary_damage_is_invisible_to_search` (3 variants) | Canary names a missing vertex / wrong `top_level` / absent | **Err** | same | None: search and insert take the entry point from the first `OUT` key, never from the canary. | Yes: recompute from the first `OUT` key. |
| D8 `d8_undecodable_out_record` | `OUT` value bytes corrupt | **Err** (decode) | same | Search fails when it reaches the vertex; `:rm` of the row fails; a Datalog read of `pts:idx` fails. | Conditional: in-edges are known from `REV`, out-edges are lost. Remove (needs a scan of the `REV` subspace for rows with `src = v`) + reinsert. Otherwise `::reindex`. |
| D9 `d9_undecodable_canary_blocks_every_rm` | Canary bytes corrupt | **Err** | same | Search fine. **Every** `:rm` of an indexed row fails (removal re-reads the canary), and a full Datalog read of `pts:idx` fails. | Yes: recompute. |
| D10 `d10_undecodable_rev_key` | Truncated key in the `REV` range | **Err**, but only as `REV count` mismatch: the lenient key decoder accepts the truncated bytes | same | Search fine. | Yes: delete it, then re-derive missing `REV` rows from `OUT`. |
| D11 `d11_degree_over_cap` | Vertex degree > cap (with `REV` rows) | **Err** | same | Search fine. | Yes: run the existing shrink on that vertex. |
| D12 `d12_upper_layer_vertex_without_layer0_record` (cozo#232 shape) | Entry point lost its layer-0 record and base row; upper-layer records remain | **missed** (canary still names a top-layer vertex) | **Err** (layer contiguity) | **Every** search and **every** insert fails: `Cannot find compound key for HNSW v2`. | Yes: remove the stale upper-layer records (removal on those layers). |
| D13 `d13_unreachable_vertex_reported_as_counts` | Layer-0 vertex with no in-edges | counts (orphan 1, unreachable 1), no Err | same | Search can never return it. | Yes: remove + reinsert. Must stay a warning (§3, finding F1). |
| D14 `d14_stale_edge_distances_undetected` | Stored `dist` wrong (order kept, prefix flag cleared) | **missed** | **missed** | Search fine (scores vectors). Later shrink decisions read the wrong distances. | Yes: recompute from vectors. Detection needs the deep tier (§5). |
| D15 `d15_manifest_layout_mismatch` | Manifest layout disagrees with stored records (v2 data / v1 manifest, and the reverse) | **Err** (decode: `corrupt value blob` / `corrupt HNSW v2 vertex record`) | same | Search and Datalog reads fail with decode errors. | No: `::reindex` (verified: it rebuilds under the default layout and rewrites the manifest). |
| D16 `d16_unknown_subspace_record` | Record under an undefined key tag (7) | **missed** (verifier scans only `OUT`, canary, `REV` ranges) | **missed** | Search fine. A Datalog read of `pts:idx` fails (`corrupt HNSW v2 OUT key: layer 7 > 0`): the v1 view decodes every unknown tag as `OUT`. | No: may be state written by a newer engine. Report; do not delete. |
| I0 `healthy_index_verifies_clean_and_verification_is_read_only` | none | clean | clean | — | — |

Summary: of 16 damage classes, the old v2 verifier missed 4 outright (D4, D12, D14, D16) and one usually (D2); the v1 verifier missed D2 and D3 and reported D1 only as counts. The supplementary checks close D2, D4 and D12 on v2. D14 and D16 remain open (§5, §6). The two cozo#232 shapes (D3, D12) and the dangling case (D4) are the ones that make **every** search fail; D12 was invisible to the old verifier.

### 2.1 Invariants (each pinned by the tests above)

| ID | Invariant (layout v2) | Checked by | Pinned by |
|---|---|---|---|
| V1 | Every `OUT` key and value, canary value and `REV` key decodes | old (`REV` keys only leniently: a truncated key decodes to garbage) | D8, D9 |
| V2 | Degree ≤ cap; entries sorted; no self-edge or duplicate | old | D11 |
| V3 | `REV` ↔ `OUT` edge bijection | old | D5, D6, D10 |
| V4 | Canary present iff non-empty; names a vertex on the top layer; `top_level` is the top layer | old | D7 |
| V5 | Layer-0 vertex set = filtered base vectors (minus `PENDING` rows under W4) | old | D1, D3, D4b |
| V6 | Every neighbour entry names a vertex with an `OUT` record on the same layer | supplementary | D4, D5 |
| V7 | A vertex on layer `L < 0` exists on `L + 1` | supplementary | D12 |
| V8 | One `vec_hash` per vertex across layers; layer-0 `vec_hash` = hash of the base vector (minus `PENDING` rows) | supplementary | D2 |
| V9 | `diverse_prefix` (when flagged) is diverse under current vectors | old | (healthy runs; incidental hit in D2) |
| V10 | Stored `dist` = distance of current vectors | **none** | D14 |
| V11 | No records outside the defined key tags | **none** | D16 |
| V12 | Manifest layout matches stored records | indirect (decode errors) | D15 |
| W1 | No layer-0 orphans; every vertex reachable (warning, not error) | old (counts) | D13 |

Layout v1 invariants are the same graph properties over per-edge rows; the v1 verifier enforces only the degree cap and reports W1. Proposal: v1 indexes get a single finding, "layout v1: limited verification; `::reindex` upgrades to v2", plus the base-parity checks (V5) and nothing else. Not worth more code.

---

## 3. Findings outside the verifier

**F1. Bulk builds can leave vertices unreachable.** The flat bulk builder (`::hnsw create` over existing rows, and `::reindex`) has no path-preserving pruning, unlike the incremental insert path. Measured with `bulk_build_reachability_rate` (ignored test, mem backend, 48 rows of 8-d F32, L2): after `::reindex`, 8 of 100 rebuilds at `m = 4` had layer-0 vertices unreachable from the entry point (9 rows in total never returned by search at `ef = 64`, `k = 1`); 0 of 100 bulk creates at `m = 8` (Cosine). Incremental inserts of the same rows had 0 unreachable in every run. So:
- orphan/unreachable counts must stay warnings: a freshly rebuilt, undamaged index can have them;
- `::reindex` is the safe fallback for corruption, not a guarantee of full recall at small `m`.
This is an engine behaviour worth its own issue; it is not fixed here. Repro: `cargo test -p mnestic --lib hnsw::verify::corpus::bulk_build_reachability_rate -- --ignored --nocapture`.

**F2. `unreachable_from_ep` over-counts.** It is a layer-0 BFS from the entry point. Search descends the upper layers first and can enter layer 0 in another component, so some "unreachable" vertices are found (seen in D6 after `::reindex`: 1 unreachable, 48/48 self-recall). A precise count needs a BFS over the union of layers from the entry point.

**F3. Benign damage becomes fatal through normal writes.** D5: a missing `REV` row has no read symptom, but the next `:rm` of the destination leaves a dangling edge and every later search fails. D9: a corrupt canary blocks every `:rm`. Verification is therefore worth running before bulk deletes and after crashes, not only when search fails.

**F4. Identical re-put does not heal.** D1, D2: the write path skips index maintenance when vectors and filter outcome are unchanged, so re-putting the rows (a natural user reaction to #231) does nothing. Only `::reindex` (or a future repair) helps.

**F5. The v1 read view decodes unknown key tags as `OUT`.** D16: a Datalog read of the index relation fails on any record with tag ≥ 3. Branch `feat/hnsw-deferred-maintenance-0.21` (commit `72333ca1`) skips tag 3 (`PENDING`); other tags still fail. Acceptable (fail loudly) but the verifier should name the cause (§6 code `hnsw.unknown_subspace`).

No engine bug that corrupts an index through public operations was found. Every damage class above needed raw store writes or the documented bulk-import path that skips search indexes.

---

## 4. Read-only surface: options

All three options call one crate-internal function that returns structured findings (§6) from a single read transaction (RocksDB pinned snapshot; SQLite read transaction), takes no write lock, and honours `::kill` / the poison flag between scan chunks.

**Option A: sysop.** `::hnsw verify <rel>:<idx>` and `::hnsw verify <rel>` (all HNSW indexes of the relation), with an optional options map: `::hnsw verify pts:idx { deep: true, max_findings: 100 }`. Returns `NamedRows`, one row per finding. Fits the existing `vec_idx_op` grammar (`"hnsw" ~ (index_create_adv | index_drop)`) next to `::reindex` and `::repair_corrupt`; reachable from every binding (Python, CLI, HTTP) with no FFI change; read-only scripts already get a snapshot.
Cost: grammar + `SysOp` variant; spelling becomes public surface.

**Option B: Rust method.** `DbInstance::verify_hnsw_index(rel, idx, opts) -> Result<HnswIntegrityReport>` with typed findings. No grammar; easiest to evolve while the format settles; W4 already adds `DbInstance` methods for drain. Not reachable from Python or the CLI without binding work.

**Option C: fixed rule.** `?[code, layer, vertex, detail] <~ HnswVerify(relation: 'pts', index: 'idx')`. Composable in Datalog. But fixed rules receive input relations, not catalog handles or raw index ranges; this needs special-casing in the fixed-rule API for one diagnostic. Not recommended.

**Recommendation:** B first (crate-public method behind the shared function, used by tests and by mindgraph), then A once the finding codes have been stable for a release. If only one ships, A: it is the surface agents and operators can actually reach, and it matches `::reindex` granularity. Owner decision needed on: (1) A vs B for the first release; (2) spelling `::hnsw verify` (index-family grouping) vs `::verify_index` (relation-level, would later cover FTS/LSH).

---

## 5. Resource bounds

Measured with `verify_cost_measurement` (ignored test; `--release`; RocksDB; 384-d F32, `m = 16`, Cosine, bulk-built):

| Rows | `OUT` records | Edges | `::hnsw create` | Old v2 verifier | Supplementary | `::reindex` |
|---|---|---|---|---|---|---|
| 20,000 | 21,361 | 519,040 | 1.9 s | 0.97 s | 0.13 s | 8.1 s |
| 100,000 | 106,847 | 2,560,964 | 14.5 s | 5.4 s | 0.95 s | 58.5 s |
| 400,000 (linear extrapolation, not measured) | ~427k | ~10.2M | — | ~22 s | ~4 s | ≥ 4 min |

One machine (12 cores, shared with other builds), one run each; treat as order of magnitude. Verification is about 10× cheaper than `::reindex` at these sizes. Side observation, not investigated: `::reindex` took 4× as long as the initial `::hnsw create` of the same rows.

Memory today. The old v2 verifier holds every `OUT` edge (`FxHashMap<layer, FxHashMap<Vec<u8>, Vec<Vec<u8>>>>`) **and** every `REV` row as a set of owned `(i64, Vec<u8>, Vec<u8>)`, plus the base key set. Estimated (not measured) at ~200 bytes per edge with allocator overhead: ~0.5 GiB at 100k rows, ~2 GiB at 400k. Acceptable for a test helper, not for a user-facing command. The supplementary pass holds one entry per `OUT` record (~100 bytes): ~40 MB at 400k.

Proposed bounds for the shipped verifier:
- **Streaming base parity (V5, V8).** Layer-0 `OUT` keys and base keys are both memcmp-ordered by tuple key, so a merge join of the two scans checks presence and hashes in O(1) memory.
- **Multiset fingerprint for V3.** Sum (mod 2^64) of a 64-bit hash of `(layer, src, dst)` over `OUT` entries vs over `REV` rows. Equal fingerprints and counts: pass. Unequal: rerun a precise pass restricted to the mismatching layer, with a row budget. Memory O(1).
- **Vertex membership for V6/V7.** One set of `(layer, key bytes)`: about 400k × 1.07 × ~40 B ≈ 17 MB at 400k. Acceptable; offer `max_vertices` to refuse above a threshold.
- **Reachability (W1).** Needs the layer-0 adjacency in memory (CSR with `u32` ids: ~4 B per edge + ids ≈ 50–60 MB at 400k, `m = 16`). Make it opt-in (`reachability: true`), off by default.
- **Deep tier (V9, V10).** Recompute edge distances: one vector fetch per vertex in key order plus one per distinct neighbour, E distance computations. Opt-in (`deep: true`), with `sample: <fraction>` to check a deterministic sample of vertices.
- **Budgets.** `max_findings` (default 100; the summary row still counts all), and a wall-clock or row budget after which the result is marked `truncated` instead of erroring.

---

## 6. Findings format

One row per finding; columns:

| Column | Type | Meaning |
|---|---|---|
| `index` | String | `rel:idx` |
| `severity` | String | `error` (structure broken; some reads or writes will fail or return wrong results), `warning` (recall or maintenance degraded; reads correct), `info` |
| `code` | String | stable dotted id, below |
| `layer` | Int or Null | |
| `vertex` | List or Null | base key, field, sub-index |
| `other` | List or Null | second vertex (edge findings) |
| `detail` | String | human-readable |
| `repair` | String | `local` (phase 2 can fix it), `reindex`, `none` (report only) |

Plus one summary row (`code = hnsw.summary`, `severity = info`): layout, vertices per layer, edges, `REV` rows, pending records, findings by severity, elapsed ms, `truncated`.

Codes (class → code → severity → repair): D1 `hnsw.missing_vertex` error local · D2 `hnsw.stale_vector` error local · D3 `hnsw.vertex_without_row` error local · D4 `hnsw.dangling_neighbour` error local · D5 `hnsw.rev_missing` error local · D6 `hnsw.rev_extra` error local · D7 `hnsw.canary_invalid` warning local · D8/D9/D10 `hnsw.undecodable` error (`out`: reindex unless phase 2 handles it; canary, rev: local) · D11 `hnsw.degree_over_cap` warning local · D12 `hnsw.layer_gap` error local · D13 `hnsw.unreachable` / `hnsw.orphan` warning local · D14 `hnsw.stale_distance` warning local · D15 `hnsw.layout_mismatch` error reindex · D16 `hnsw.unknown_subspace` error none · W4 `hnsw.pending_invalid` / `hnsw.pending_over_cap` / `hnsw.pending_unexpected` error reindex.

Collecting findings instead of `bail!` on the first one is the main code change between today's verifier and the shipped one. Decode failures are per-record findings, not aborts; the scan continues past them.

---

## 7. Deferred maintenance (W4) `PENDING` records

Branch `feat/hnsw-deferred-maintenance(-0.21)` adds tag `3` records keyed by base tuple key; a pending row's graph vertices may legitimately disagree with its base row until the drain folds it in. Its `verify_hnsw_index_v2` already (a) rejects `PENDING` when `deferred_maintenance` is false, (b) rejects more than `pending_cap` records, (c) decodes each record and checks `Delete` ⇒ no live vectors and `Upsert` ⇒ payload equals the base row, (d) skips `diverse_prefix` checks that touch a pending row, and (e) compares only the non-pending part of the layer-0 set.

For the shipped verifier:
- **Exempt pending rows from base parity only** (V5, V8 base half, V9). The supplementary check already takes `exempt_tuple_keys`; on rebase, W4 passes its `pending_base_keys` (raw tuple-key bytes from `split_pending_key`), the same bytes `encode_compound_key` produces as the tuple-key prefix.
- **Do not exempt them from structure** (V1–V4, V6, V7, the cross-layer half of V8). The drain edits the graph as it stands, so a dangling edge to a pending-deleted vertex is still damage. Under W4 a pending-deleted row keeps its `OUT` records until the drain, so V6 holds for it.
- **Snapshot.** Verify in one read snapshot; a drain commits in its own transaction, so a verifier that spans transactions would see half-drained state.
- **Report** pending count and oldest `commit_tt` in the summary row.
- **Rebase note.** This branch changes `verify.rs` only by (1) a call in the `verify_hnsw_index` dispatcher, (2) a new struct and `impl` block after `verify_hnsw_index_v1`, (3) a `mod corpus;` line. W4's edits are inside `verify_hnsw_index_v2` and `expected_base_vectors`. Corpus D16 uses tag 7, not 3, so W4's "unexpected PENDING" check does not turn it into a failure.
- **Checked on 2026-12-06:** `git merge-tree` of this branch with `feat/hnsw-deferred-maintenance-0.21` has no textual conflict. As merged, two W4 tests fail (`deferred_multi_vector_partial_filter_and_in_tx_ryw`, `deferred_suppressed_ep_adjacent_deletes_and_cap_fallback_extend_candidates`: "vec_hash does not match the base row's vector"), because the dispatcher passes an empty exempt set. With this change in the dispatcher all 62 `hnsw` lib tests pass (W4 suite and this corpus):

  ```rust
  let mut pending = FxHashSet::default();
  let (lo, hi) = layout_v2::encode_all_pending_bounds(idx.id);
  self.idx_range_visit(idx, &lo, &hi, &mut |k, _| {
      pending.insert(layout_v2::split_pending_key(k)?.to_vec());
      Ok(true)
  })?;
  self.verify_hnsw_index_v2_supplementary(orig, idx, manifest, filter, &pending)?;
  ```

  Whichever branch lands second must include it.

---

## 8. Phase 2: bounded repair (scope proposal)

Repair only the classes marked "local" in §2, one index at a time, in one write transaction that commits only if a re-verification of the touched vertices passes. Order: decode-level (delete undecodable `REV` keys, recompute canary) → `REV` from `OUT` (D5, D6) → dangling entries (D4) → stale vertices: remove then reinsert through the normal paths (D2, D3, D12, D1) → shrink over-cap vertices (D11) → recompute distances (D14). Each step reports what it changed. Fall back to `::reindex` (loudly, with the finding that caused it) for D8 without a bounded `REV` scan, D15, any finding whose fix exceeds a vertex budget, and any re-verification failure. Leave D16 alone. Preserve the manifest. Measure against `::reindex` on the 400k fixture before shipping: targeted repair is only worth it if it is materially cheaper for small damage.

Repairs that need care: D1/D2 must bypass the identical-vector short-circuit; D3 removal must not fetch the removed vertex's vector (today's planner does not); D4's edge drop can strand vertices, so re-run reachability after it.

---

## 9. Not verified

- Behaviour on transaction-time relations (`TxTime` keys) and list-of-vectors fields. The supplementary checks handle both in code (`index_key_len`, `sub_idx`) but the corpus uses a plain `Int`-keyed relation with one vector column.
- Filtered indexes in the corpus (the verifier evaluates the filter; existing tests in `verify.rs` cover a filtered healthy index).
- The cozo#232 database itself; D3 and D12 reproduce its error message from synthetic damage only.
- Corruption below the KV layer (torn SST/page writes). The corpus damages values and keys through the store API.
- Cost at 400k rows is extrapolated from the measurement in §5, not measured.
