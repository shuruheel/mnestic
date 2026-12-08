# HNSW Integrity Verification (issue #56, phase 1)

**Status:** v3, 2026-12-07. Phase 1 surface decided (§4.1) and implemented on branch `feat/hnsw-integrity-verify` (PR #133): `::hnsw verify <relation>:<index>` (§6). v3 folds in the PR review: two decoder panics (D17, D18), malformed defined-tag keys (D19), the summary action under `limit`, the `limit` cap. Phase 2 (repair, §8) not started.
**Tracks:** GitHub `shuruheel/mnestic#56` (phase 1: failure corpus, pinned invariants, read-only surface).
**Grounding commit:** `main` `7426043c` (0.21.0, layout v2 default) plus branch `feat/hnsw-integrity-verify`.
**Code:** `cozo-core/src/runtime/hnsw/verify/integrity.rs` (the check), `verify.rs` (test wrapper and the pre-#56 verifiers, kept test-only as the corpus baseline), `parse/sys.rs` + `cozoscript.pest` (`index_verify`), `runtime/db.rs` (`SysOp::VerifyVectorIndex`, `Db::verify_hnsw_index`).
**Evidence:** `cozo-core/src/runtime/hnsw/verify/corpus.rs` (crate-internal tests; they need raw store access). Run with
`cargo test -p mnestic --features storage-rocksdb,test-hooks --lib hnsw::verify`.

---

## 1. The verifier before `::hnsw verify`

*This section describes the verifier as it was before the shipped check (§6); those functions are now test-only and serve as the corpus's "old" column.*

`SessionTx::verify_hnsw_index` (`cozo-core/src/runtime/hnsw/verify.rs`) was crate-internal, used only by tests, and dispatched on `manifest.layout_version`. It returns `Err` on the **first** violation (`bail!`), otherwise an `HnswVerifyReport` with counts. Two counts are reported, not errors: `bottom_layer_orphans` (layer-0 vertices with in-degree 0) and `unreachable_from_ep` (layer-0 vertices a BFS from the entry point does not reach).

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

"Checked by" is the phase-1 state. `::hnsw verify` (§6) checks V1–V9, V11, V12 and W1 on layout v2; V10 remains unchecked.

Layout v1 invariants are the same graph properties over per-edge rows; the old v1 verifier enforced only the degree cap and reported W1. Proposal (draft v1): v1 indexes get a single finding, "layout v1: limited verification; `::reindex` upgrades to v2", plus the base-parity checks (V5) and nothing else. Shipped: that finding (`hnsw.limited_verification`), V5 both ways, the base-row hash (V8 base half), the degree cap, dangling edges, layer contiguity and W1, all from one scan of the index rows (§6.3).

### 2.2 What `::hnsw verify` reports for each class

Pinned by `expect_codes` in every corpus case (mem, SQLite, RocksDB): the listed code is reported, no other error-severity code is, and the store is byte-identical before and after.

| Class | Code(s) | Notes |
|---|---|---|
| I0 healthy | none (`clean`) | v1 also gets the info finding `hnsw.limited_verification` |
| D1 | `hnsw.missing_vertex` | both layouts (v1 now checks presence, not only counts) |
| D2 | `hnsw.stale_vector` | both layouts (v1 vertex rows carry the hash); may add the warning `hnsw.diverse_prefix_invalid` when a neighbour's prefix reads the new vector |
| D3 | `hnsw.vertex_without_row` | both layouts (v1 was missed before) |
| D4 | `hnsw.dangling_neighbour` | one finding per in-edge |
| D4b | `hnsw.dangling_neighbour`, `hnsw.missing_vertex` | |
| D5 | `hnsw.rev_missing`; after the `:rm`, `hnsw.dangling_neighbour` | a dangling edge is not also reported as `rev_missing` |
| D6 | `hnsw.rev_extra` | |
| D7 (3 variants) | `hnsw.canary_invalid` (warning) | |
| D8, D9 | `hnsw.undecodable` | the scan continues past the record; REV rows from an undecodable vertex are not reported |
| D10 | `hnsw.undecodable` | the key bytes are now validated, so the truncated key is named instead of surfacing as a count mismatch |
| D11 | `hnsw.degree_over_cap` (warning) | |
| D12 | `hnsw.layer_gap` | |
| D13 | `hnsw.orphan` (warning) | |
| D14 | none | not detected (§5 deep tier) |
| D15 (both directions) | `hnsw.layout_mismatch` | replaces every other finding |
| D16 | `hnsw.unknown_subspace` (action `inspect`) | |
| D17 damaged suffix of a `diverse_prefix` neighbour entry (PR #133 review) | `hnsw.undecodable`, `hnsw.rev_extra` | used to panic the check in the vector fetch; entries are now validated before any decode |
| D18 truncated key in a layout-v1 index (review) | `hnsw.undecodable` | used to panic the v1 scan; v1 now uses a raw visit and continues |
| D19 malformed keys under defined tags: `OUT` key with no vertex part, canary-tag key with trailing bytes, undecodable leading value (review) | `hnsw.undecodable` (action `reindex`) | were reported as `unknown_subspace` / `inspect` |

User operations over undecodable bytes (`corpus/panics.rs`, one test per damage class, mem, SQLite and RocksDB). The verifier was not the only reader that panicked: search (plain, filtered, hybrid), `:put`, `:rm`, the deferred drain, a Datalog read of the index relation and export all decoded stored index bytes with the panicking key decoder. Before the fix 16 of 22 classes panicked at least one of these operations (D10, D17, D18, D19's undecodable leading value, a damaged entry tuple key, a damaged `OUT`, `REV` source, `PENDING` or canary entry-point key, damaged v1 source and destination keys). Every reader now checks the bytes with `checked_key_value_len` where they enter decoding (`layout_v2` key and entry decoders, `decode_edge_destination`, the search's batched vector fetch, the v1-shaped read view, which now also serves layout-v1 index relations, and the v1 entry-point and self-row scans) and fails with `hnsw::index_damaged`: `HNSW index pts:idx is damaged: undecodable …`, help `run ::hnsw verify pts:idx …, then ::reindex pts`. `backup`, `::hnsw verify`, `::index drop` and `::reindex` never panicked; `::reindex` heals every class.

Healthy workloads (`corpus/workloads.rs`, from the review's probes; SQLite and RocksDB): random puts, replaces and deletes on both layouts and every distance, list-of-vector, filtered, composite-key, `Validity` and transaction-time relations, concurrent writers, builds during writes, delete-heavy runs and tiny or emptied indexes report no error finding (orphan and unreachable warnings are tolerated, F1).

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

**Recommendation (draft v1):** B first (crate-public method behind the shared function, used by tests and by mindgraph), then A once the finding codes have been stable for a release. If only one ships, A: it is the surface agents and operators can actually reach, and it matches `::reindex` granularity. Owner decision needed on: (1) A vs B for the first release; (2) spelling `::hnsw verify` (index-family grouping) vs `::verify_index` (relation-level, would later cover FTS/LSH).

### 4.1 Decision (owner, 2026-12-07)

The user-facing surface is **option A, spelled `::hnsw verify <relation>:<index>`**. Implemented as specified in §6. The Rust method of option B comes along as a thin wrapper (`Db::verify_hnsw_index` / `DbInstance::verify_hnsw_index`, returning the same `NamedRows`); there is no typed public report. Not implemented: the relation-wide form `::hnsw verify <relation>`, and `deep`.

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

**As shipped (2026-12-07):** the check keeps one map entry per `OUT` record with its neighbour keys (about the old verifier's adjacency, without its `REV` set: `REV` rows are matched against the adjacency as they stream past, since they sort after every `OUT` record). Every entry is charged to the query memory budget (`:mem_limit` analogue: the per-call option or the Db default), so a budget stops it with `eval::mem_budget_exceeded` instead of exhausting memory. The `diverse_prefix` vector cache is dropped every 8,192 vectors. The time budget and cancellation are checked every 1,024 records. Reachability (W1) is always on and uses the union of all layers from the entry point (closes F2's over-count). The streaming and fingerprint designs below remain proposals.

Proposed bounds (not implemented):
- **Streaming base parity (V5, V8).** Layer-0 `OUT` keys and base keys are both memcmp-ordered by tuple key, so a merge join of the two scans checks presence and hashes in O(1) memory.
- **Multiset fingerprint for V3.** Sum (mod 2^64) of a 64-bit hash of `(layer, src, dst)` over `OUT` entries vs over `REV` rows. Equal fingerprints and counts: pass. Unequal: rerun a precise pass restricted to the mismatching layer, with a row budget. Memory O(1).
- **Vertex membership for V6/V7.** One set of `(layer, key bytes)`: about 400k × 1.07 × ~40 B ≈ 17 MB at 400k. Acceptable; offer `max_vertices` to refuse above a threshold.
- **Reachability (W1).** Needs the layer-0 adjacency in memory (CSR with `u32` ids: ~4 B per edge + ids ≈ 50–60 MB at 400k, `m = 16`). Make it opt-in (`reachability: true`), off by default.
- **Deep tier (V9, V10).** Recompute edge distances: one vector fetch per vertex in key order plus one per distinct neighbour, E distance computations. Opt-in (`deep: true`), with `sample: <fraction>` to check a deterministic sample of vertices.
- **Budgets.** `max_findings` (default 100; the summary row still counts all), and a wall-clock or row budget after which the result is marked `truncated` instead of erroring.

---

## 6. `::hnsw verify` (as shipped)

### 6.1 Syntax

```
::hnsw verify <relation>:<index>
::hnsw verify <relation>:<index> { limit: <int> }
```

`limit` (default 100, `$param` allowed, 0 to 100,000; the cap bounds the findings held in memory) caps the finding rows returned; the summary still counts all findings. No other option is accepted. It also works as an imperative statement (`{::hnsw verify pts:idx}`). Rust: `DbInstance::verify_hnsw_index(relation, index, limit: Option<usize>) -> Result<NamedRows>`.

Execution: standalone, it always runs on a read transaction (RocksDB: pinned snapshot) with no writer admission and no relation locks, whatever the script's mutability, so it works under `ScriptMutability::Immutable`. Inside an imperative script it runs on that script's transaction and sees its uncommitted writes. It never writes. Access: the same rule as reading `<relation>:<index>` (`get_relation_for_read`: the lower of the base relation's and the index's access levels must be at least `read_only`). Errors: unknown relation → `Cannot find requested stored relation`; no HNSW index of that name (including FTS, LSH and B-tree index names) → `eval::hnsw_index_not_found`, whose help lists the relation's HNSW indexes; `hidden` → `tx::insufficient_access_level`. Budgets: the per-call timeout, the Db default timeout and memory budget, and cancellation abort it with the usual `eval::timeout` / `eval::mem_budget_exceeded` (no partial result). `::kill` cannot reach it: sysops are not registered in `::running`.

### 6.2 Output

Fixed columns, in order:

| Column | Type | Finding row | Summary row |
|---|---|---|---|
| `index` | String | `rel:idx` | `rel:idx` |
| `severity` | String | `error` (structure broken: some reads or writes fail or return wrong results), `warning` (recall or maintenance degraded; reads correct), `info` | `info` |
| `code` | String | stable code, §6.3 | `hnsw.summary` |
| `layer` | Int or Null | layer of the record (0 = bottom, negative = upper) | Null |
| `vertex` | List or Null | `[[key…], field_name, sub_index]` of the vertex (`sub_index` −1 for a plain vector column); raw `Bytes` when the stored key does not decode | Null |
| `other` | List or Null | second vertex (destination of an edge finding), same shape | Null |
| `detail` | String | one sentence | `clean`, or `N error(s), M warning(s)`, plus `; showing K of T findings (raise `limit` to see more)` when truncated |
| `action` | String | `reindex` (run `::reindex <relation>`), `inspect` (needs a human decision), `none` | the strongest action over all error and warning findings, including those cut by `limit`: `inspect` over `reindex` over `none` |
| `stats` | Json or Null | Null | object below |

The summary row is always first; finding rows follow, errors first, then warnings, then info, each ordered by code, layer and vertex key (deterministic).

Summary `stats` keys: `status` (`clean` \| `warnings` \| `errors`), `layout_version`, `layer0_vertices`, `vertex_records` (`OUT` records; v1: vertex rows), `edges`, `rev_rows` (v1: 0), `top_layer`, `entry_point` (the vertex search starts from, as in `vertex`), `unreachable` (layer-0 vertices no path from the entry point reaches, over all layers), `orphans` (layer-0 vertices with no layer-0 in-edge), `base_rows_checked`, `index_records_checked`, `pending_records` (deferred-maintenance `PENDING` records, §7; 0 otherwise), `diverse_prefix_checked`, `errors`, `warnings`, `infos`, `findings_total`, `findings_returned`, `limit`, `truncated`, `elapsed_ms`.

### 6.3 Codes

| Code | Severity | Action | Meaning | Class |
|---|---|---|---|---|
| `hnsw.missing_vertex` | error | reindex | a base row (passing the filter) holds a vector with no layer-0 vertex | D1, D4b |
| `hnsw.stale_vector` | error | reindex | layer-0 `vec_hash` ≠ hash of the base vector, or a vertex's `vec_hash` differs between layers | D2 |
| `hnsw.vertex_without_row` | error | reindex | layer-0 vertex with no current base row passing the filter | D3 |
| `hnsw.dangling_neighbour` | error | reindex | neighbour entry names a vertex with no record on that layer (v1: also edge rows from a vertex without a vertex row) | D4, D4b, D5 |
| `hnsw.layer_gap` | error | reindex | vertex on layer `L < 0` with no record on `L + 1` | D12 |
| `hnsw.rev_missing` | error | reindex | forward edge with no `REV` row | D5 |
| `hnsw.rev_extra` | error | reindex | `REV` row with no forward edge | D6 |
| `hnsw.undecodable` | error | reindex | `OUT` key or value, canary, or `REV` key/value does not decode; v1: an index row | D8, D9, D10 |
| `hnsw.layout_mismatch` | error | reindex | manifest layout disagrees with the stored records; reported alone | D15 |
| `hnsw.unknown_subspace` | error | inspect | record under an undefined key tag (possibly a newer engine) | D16 |
| `hnsw.canary_invalid` | warning | reindex | canary absent, present in an empty index, wrong top layer, or names a vertex not on the top layer | D7 |
| `hnsw.degree_over_cap` | warning | reindex | degree > `m_max0` / `m_max` | D11 |
| `hnsw.malformed_adjacency` | warning | reindex | entries unsorted, self-edge, or duplicate neighbour | (V2) |
| `hnsw.diverse_prefix_invalid` | warning | reindex | `diverse_prefix` flagged valid but not diverse under current vectors | (V9) |
| `hnsw.orphan` | warning | reindex | layer-0 vertex with no layer-0 in-edge | D13 |
| `hnsw.unreachable` | warning | reindex | layer-0 vertex no path from the entry point reaches (and not an orphan) | (W1, F1) |
| `hnsw.limited_verification` | info | reindex | layout v1: reduced check; `::reindex` upgrades to v2 | — |
| `hnsw.pending_in_graph` | error | reindex | deferred index: a row has a graph vertex (any layer) and a `PENDING` record | P1 |
| `hnsw.pending_stale` | error | reindex | deferred index: a `PENDING` record's vectors differ from its current base row's indexed vectors | P2 |
| `hnsw.pending_without_row` | error | reindex | deferred index: a `PENDING` record whose base row no longer exists | P3 |
| `hnsw.pending_unexpected` | error | reindex | a `PENDING` record on an index without deferred maintenance (searches ignore it) | P5 |
| `hnsw.pending_over_cap` | warning | reindex | more `PENDING` records than `pending_cap` (results stay right; searches scan more) | P6 |

An undecodable `PENDING` key or value is `hnsw.undecodable` (P4).

Changes from the draft (v1 of this doc): the `repair` column became `action` with today's remedies (phase 2's `local` does not exist yet); `stats` carries the summary; `hnsw.malformed_adjacency`, `hnsw.diverse_prefix_invalid` and `hnsw.limited_verification` were added; `hnsw.stale_distance` (D14) is not emitted (deep tier not built); `hnsw.unreachable` is reported only for vertices that are not orphans; the W4 `pending_*` codes were added with deferred maintenance (§7).

Layout v1 checks: v2 records under a v1 manifest (the v2 canary key or any `REV` row → `layout_mismatch`), then one raw visit of the index rows: vertex rows (`from = to`) and live edges; degree cap; dangling edges; layer contiguity; base parity (presence both ways and the stored hash); reachability. A row whose key or value does not decode is one `hnsw.undecodable` and the visit continues.

Decode failures are per-record findings, not aborts. Every key byte string, including each neighbour entry inside an `OUT` record, is checked with `memcmp::checked_key_value_len` before decoding, because the engine's key decoder panics on malformed bytes (found with D10, and by the PR #133 review with D17 and D18). The checker also rejects string values that are not UTF-8 (the decoder builds them with `from_utf8_unchecked`) and JSON or regex values that do not parse. Only a key whose leading tag decodes to a value no layout defines is `hnsw.unknown_subspace`; a malformed key under a defined tag is `hnsw.undecodable` (D19).

Memory: the vertex map, every kept finding (debited when `limit` truncation drops it) and the reachability sets are charged to the query memory budget.

## 7. Deferred maintenance (W4) `PENDING` records

Deferred maintenance (`docs/specs/hnsw-deferred-maintenance.md`, v3) keeps rows whose index insert is deferred as `PENDING` records under key tag 3, one per base row, holding every indexed vector of the row. Its invariant: a row is in the graph, in `PENDING`, or in neither, never in both. `::hnsw verify` checks it as follows (layout v2 only; deferred maintenance requires v2):

- **Read `PENDING` first.** `hnsw_integrity_v2` scans the tag-3 range before the main scan (the graph checks need to know which rows are pending) and decodes each record. A key that does not decode to a base-row key, or a value that does not decode, is `hnsw.undecodable`. In the main scan tag 3 is `PENDING`, not `hnsw.unknown_subspace`.
- **Exempt pending rows from base parity only** (missing vertex, base-row hash, vertex without row, `diverse_prefix` checks touching the row), by adding their tuple keys to `exempt_tuple_keys`. A pending row has a base row and no vertex, so it is not `hnsw.missing_vertex`. Structure is not exempt (V1–V4, V6, V7, the cross-layer half of V8).
- **Disjointness.** A vertex on any layer whose row has a `PENDING` record is `hnsw.pending_in_graph` (one finding per vertex). Search would return the row from both, with the graph's old vector.
- **Record contents, only what stored state decides.** For each decodable record: no current base row is `hnsw.pending_without_row`; a current row whose indexed vectors (every vector of the manifest's dtype and dimension, by field and sub-index) differ from the record's is `hnsw.pending_stale`. The index filter is **not** re-evaluated: it may depend on the time (`exp > now()`), so a pending row whose filter fails now is not a finding (the write path likewise decides removals from what is stored, not from the filter).
- **Configuration.** `PENDING` records on an index without deferred maintenance are `hnsw.pending_unexpected` (searches ignore them; the rows they name are then also checked as ordinary rows, so a missing vertex shows up too). More records than `pending_cap` is `hnsw.pending_over_cap`, a warning: results stay right, searches scan more.
- **Summary.** `pending_records` counts the records. (The draft also proposed the oldest `commit_tt`; it is not reported, since `commit_tt` is 0 on plain relations.)
- **Snapshot.** The check runs in one read transaction; a drain commits in its own transaction, so the check never sees a half-drained sub-batch.
- The pre-#56 verifiers (`verify_hnsw_index_v2`, `_v1`, `_v2_supplementary`) are test-only baselines and know nothing of `PENDING`; deferred-index tests reach the shipped check through `verify_hnsw_index`.

Corpus cases (`verify/corpus.rs`, mem, SQLite and RocksDB): P0 a healthy deferred index with 8 pending rows verifies clean and reports `pending_records: 8`; P1 a `PENDING` record written for a graph row; P2 a record holding another vector; P3 a bulk delete of a pending row's base row; P4 an undecodable record value; P5 a record on a synchronous index; P6 one record over `pending_cap`.

---

## 8. Phase 2: bounded repair (scope proposal)

Repair only the classes marked "local" in §2, one index at a time, in one write transaction that commits only if a re-verification of the touched vertices passes. Order: decode-level (delete undecodable `REV` keys, recompute canary) → `REV` from `OUT` (D5, D6) → dangling entries (D4) → stale vertices: remove then reinsert through the normal paths (D2, D3, D12, D1) → shrink over-cap vertices (D11) → recompute distances (D14). Each step reports what it changed. Fall back to `::reindex` (loudly, with the finding that caused it) for D8 without a bounded `REV` scan, D15, any finding whose fix exceeds a vertex budget, and any re-verification failure. Leave D16 alone. Preserve the manifest. Measure against `::reindex` on the 400k fixture before shipping: targeted repair is only worth it if it is materially cheaper for small damage.

Repairs that need care: D1/D2 must bypass the identical-vector short-circuit; D3 removal must not fetch the removed vertex's vector (today's planner does not); D4's edge drop can strand vertices, so re-run reachability after it.

---

## 9. Not verified
- `::hnsw verify` on transaction-time relations is exercised only through the existing `verify.rs` tests that call the wrapper (`v2_structural_verification_and_diverse_prefix_soundness` with `TxTime` keys); there is no corpus damage case on a transaction-time relation, and an in-flight transaction-time index build (`tt_index_builds`) is not considered.
- Behaviour at scale: the shipped check was not re-measured against §5's 20k/100k fixtures; its passes are the old verifier's minus the `REV` set plus the base scan and a union-of-layers BFS.
- Layout v1 damage beyond D1, D2, D3 and D15 (e.g. dangling v1 edge rows) has no corpus case; those v1 checks are covered only by healthy-index runs.

- Behaviour on transaction-time relations (`TxTime` keys) and list-of-vectors fields. The supplementary checks handle both in code (`index_key_len`, `sub_idx`) but the corpus uses a plain `Int`-keyed relation with one vector column.
- Filtered indexes in the corpus (the verifier evaluates the filter; existing tests in `verify.rs` cover a filtered healthy index).
- The cozo#232 database itself; D3 and D12 reproduce its error message from synthetic damage only.
- Corruption below the KV layer (torn SST/page writes). The corpus damages values and keys through the store API.
- Cost at 400k rows is extrapolated from the measurement in §5, not measured.
