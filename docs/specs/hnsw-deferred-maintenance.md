# HNSW Optional Deferred Maintenance (W4 / D6)

**Status:** DRAFT v2, 2026-12-02 (Pass 1 grounding + Pass 2 draft + Pass 3 adversarial review: 4 Blockers, 3 Majors, 3 Minors all folded; awaiting Pass 3 re-verification). Not approved — specs never self-approve.
**Tracks:** Mnestic W4 / D6 (`docs/plans/mnestic-write-path.md` §Decisions D6, D8, §Targets, §Invariants, §Acceptance tests).
**Grounding commit:** `mnestic` `origin/main` `18a57b3a962001723eb29d0e69b987cabce18d17` (`18a57b3a`, includes W1 `#117`, W3 `#124`, W3b `#125`, and D8 persisted-FTS after-script upkeep). All `file:line` citations below are verified against this SHA.

---

## 1. Problem & Grounding

Even with Layout v2 (`HNSW_LAYOUT_V2`, W3/W3b) cutting storage calls and path-proof I/O severalfold, every synchronous HNSW insert still traverses the graph, fetches neighbour vectors, selects diverse neighbours, updates back-links, and runs path-preserving shrinks inside the writer's commit path. That leaves a floor of roughly 2–5 ms per single-row upsert at 40k–400k rows against the unindexed single-row upsert floor of **0.19 ms** (`docs/plans/mnestic-write-path.md:34`).

**Goal of W4 (D6):** Add **optional, per-index, off-by-default deferred HNSW maintenance** on top of Layout v2. A writer commits the base row and a single small on-disk `PENDING` record in O(1); reads score pending vectors exactly using W1's fused kernel and merge them with the HNSW graph search; an after-script upkeep hook (reusing D8's persisted-FTS pattern, no background threads by default) folds batches of pending rows into the v2 graph in short transactions of their own; and reaching `pending_cap` falls back synchronously so no row is ever hidden and query latency stays strictly bounded.

### Verified Current State (`mnestic` `18a57b3a`)

| Mechanism | Verified source (`18a57b3a`) | Role in W4 (D6) |
|---|---|---|
| `HnswIndexManifest` (15 fields, ending with `layout_version: u8`) | `cozo-core/src/runtime/hnsw.rs:99-122` | Persisted-struct rule (`relation.rs:100-106`, `hnsw.rs:117-121`): new fields MUST be trailing with `#[serde(default)]`. |
| `HnswIndexConfig` & `::hnsw create` parser | `cozo-core/src/parse/sys.rs:133-145`, `:800-853`; `cozo-core/src/runtime/relation.rs:1844-2016` | Accepts per-index `deferred_maintenance` and `pending_cap` options; `prepare_hnsw_index` validates and persists them. |
| Layout v2 disjoint key subspaces (`OUT <= 0`, `Canary = 1`, `REV = 2`) | `cozo-core/src/runtime/hnsw/layout_v2.rs:15-18`, `:34-35`, `:74-154` | `encode_all_rev_bounds` (`:145-154`) already uses `V2_REV_TAG + 1 = 3` as exclusive upper bound; tag `3i64` (`V2_PENDING_TAG`) is cleanly disjoint. |
| Plain relation write path (`update_in_hnsw_changed*`, `hnsw_remove`) | `cozo-core/src/query/stored.rs:558-677`, `:2243-2247`; `cozo-core/src/runtime/hnsw.rs:2334-2447` | Skips maintenance when `vectors_same && filter_same`; routes live writes/deletes to deferred pending records when enabled (with `index_filter` check on `:rm`). |
| TxTime commit funnel & presearch (`commit_tx_with_tt`, `prewarm_tt_hnsw_outside_lock`, `maintain_tt_indexes`, `tt_recent_mutations`) | `cozo-core/src/runtime/transact.rs:460-534`; `cozo-core/src/runtime/txtime_index.rs:89-123`, `:459-659`, `:661-840`; `cozo-core/src/storage/rocks.rs:369` | Deferred txtime indexes unconditionally skip `prewarm_tt_hnsw_outside_lock`; txtime drain acquires `tt_commit_queue` -> `tt_commit_lock`, opens `transact_write()` under the lock, and calls `tt_recent_mutations.invalidate_all()` after commit. |
| Shadow & off-lock build catchup paths (`maintain_shadow_pairs_with_prewarm`, `txtime_build.rs`, `relation.rs`) | `cozo-core/src/runtime/txtime_index.rs:964-1043`, `:1199`; `cozo-core/src/runtime/txtime_build.rs:1125`; `cozo-core/src/runtime/relation.rs:2122` | Call explicit sync-only entrypoints (`force_sync: true`) so shadow builds and off-lock catchup never write `PENDING` and publish with an empty `PENDING` subspace. |
| Incomplete-mutation guard (`hnsw_mutations_incomplete`) | `cozo-core/src/runtime/transact.rs:346-348`; `cozo-core/src/runtime/hnsw.rs:2387-2403`, `:2431-2446` | Non-zero counter blocks commit; deferred writes and drains bracket mutations identically. |
| Read path (`hnsw_knn`, `hnsw_search_level_v2`, `ensure_raw_keys`, `hnsw_exact_scan_rows`) | `cozo-core/src/runtime/hnsw.rs:737-843`, `:2112-2178`, `:3183-3391`, `:3420-3536` | `:as_of` (`:3204-3221`) already bypasses `idx_handle` via `base_handle.skip_scan_all`; current-belief search must handle suppressed vertices/entry points without `.peek().unwrap()` panics (`:2135`, `:2163`), `ensure_raw_keys` bails (`:839`), or early returns (`:3226`, `:3258`, `:3327`). |
| W1 fused distance kernels (`dot_f32`, `l2_sq_f32`, `dot_and_norm_f32`, `f64` variants) | `cozo-core/src/runtime/hnsw/kernels.rs:24-112`; `cozo-core/src/runtime/hnsw.rs:181-240` | Reused directly to score pending inline vectors with bit-identical arithmetic (~150 ns at 384d, ~550–600 ns at 1,536d). |
| Layout v2 insert, shrink, removal & repair (`hnsw_put_vector_v2`, `hnsw_select_neighbours_heuristic_v2`, `hnsw_shrink_neighbour_v2`, `hnsw_remove_vec_v2`, `hnsw_plan_remove_layer_v2`, `hnsw_plan_reconnect_fallback_v2`) | `cozo-core/src/runtime/hnsw/v2_ops.rs:27-77`, `:157-245`, `:511-652`, `:732-1049`; `cozo-core/src/runtime/hnsw/repair.rs:2373-2540`, `:2546-2670` | Both drain and synchronous cap-fallback must be suppressed-aware end-to-end across entry-point fetch, `extend_candidates`, `hnsw_shrink_neighbour_v2`, and removal bypass planning. |
| D8 after-script upkeep hook (`FtsPersist`, `Db::maintain_fts_stats`) | `cozo-core/src/fts/persist.rs:55-178`; `cozo-core/src/runtime/db.rs:593-635`, `:795`, `:859-862`, `:1014-1032`, `:1355-1417` | Runs after script/tx ends, outside commit locks, with thread-local re-entrancy guard and no background thread. |
| Structural verifier & rebuild (`verify_hnsw_index_v2`, `reindex_relation`, `clear_index_relation`) | `cozo-core/src/runtime/hnsw/verify.rs:30-309`; `cozo-core/src/runtime/reindex.rs:86-200` | `clear_index_relation` wipes `[idx.id, idx.id.next())` (clearing `PENDING` too); `verify_hnsw_index_v2` must validate `PENDING` records, skip `diverse_prefix` on pending-touched edges, and check exact non-pending vertex set equality. |

---

## 2. Per-Index Configuration & Manifest Persistence

### 2.1 Configuration Surface (`::hnsw create`)

Deferred maintenance is **opt-in, per HNSW index, and off by default**.

`HnswIndexConfig` (`cozo-core/src/parse/sys.rs:133-145`) gains two fields:

```rust
pub deferred_maintenance: bool,
pub pending_cap: u32,
```

`::hnsw create rel:idx { ... }` (`cozo-core/src/parse/sys.rs:800-853`) accepts two optional keys:

| Option | Type | Default | Validation |
|---|---|---|---|
| `deferred_maintenance` | `bool` (`true` / `false`) | `false` | Reject non-boolean literals. |
| `pending_cap` | positive integer (`u32`) | `512` when `deferred_maintenance: true`; `0` when `false` | When `deferred_maintenance == false`, specifying `pending_cap` is a parse/config error (prevents silent misconfiguration). When `deferred_maintenance == true`, must satisfy `1 <= pending_cap <= HNSW_MAX_PENDING_CAP` (`4096`). |

Constants:
- `pub(crate) const HNSW_DEFAULT_PENDING_CAP: u32 = 512;`
- `pub(crate) const HNSW_MAX_PENDING_CAP: u32 = 4096;`

### 2.2 Layout Version Requirement

Deferred maintenance **requires Layout v2 (`HNSW_LAYOUT_V2`)**:
1. When `config.deferred_maintenance == true`, `prepare_hnsw_index` (`cozo-core/src/runtime/relation.rs:1983-1999`) selects `layout_version = HNSW_LAYOUT_V2` unless the environment explicitly forces v1 (`MNESTIC_HNSW_LAYOUT_V2=0` / `MNESTIC_HNSW_LAYOUT_VERSION=1`), in which case `prepare_hnsw_index` fails loudly (`bail!("deferred_maintenance requires HNSW layout v2")`).
2. Layout v1 indexes never support deferred maintenance; existing v1 and v2 indexes continue working unchanged with `deferred_maintenance = false`.

### 2.3 Manifest Persistence (Persisted-Struct Rule)

Per the engine's persisted-struct rule (`cozo-core/src/runtime/relation.rs:100-106`, `cozo-core/src/runtime/hnsw.rs:117-121`), legacy pre-`with_struct_map` catalogs serialize structs as positional MessagePack arrays where `#[serde(default)]` only rescues missing **trailing** elements. Therefore, the new fields MUST be appended **after `layout_version`** in `HnswIndexManifest` (`cozo-core/src/runtime/hnsw.rs:100-122`):

```rust
#[derive(Debug, Clone, PartialEq, serde_derive::Serialize, serde_derive::Deserialize)]
pub(crate) struct HnswIndexManifest {
    // ... existing 15 fields through layout_version: u8 ...
    #[serde(default = "default_hnsw_layout_v1")]
    pub(crate) layout_version: u8,
    /// Opt-in deferred HNSW maintenance (W4 / D6). Off by default.
    /// MUST stay trailing after `layout_version`.
    #[serde(default)]
    pub(crate) deferred_maintenance: bool,
    /// Maximum pending base-row records before writers fall back synchronously.
    /// Ignored (treated as 0) when `deferred_maintenance == false`.
    #[serde(default)]
    pub(crate) pending_cap: u32,
}
```

Validation helper `HnswIndexManifest::validate_deferred_config(&self) -> Result<()>`:
- Called alongside `validate_layout_version()` on create, search, write, reindex, and verify.
- If `!self.deferred_maintenance`: returns `Ok(())` (zero breaking change to any existing 14-field or 15-field manifest).
- If `self.deferred_maintenance`: requires `self.layout_version == HNSW_LAYOUT_V2` and `1 <= self.pending_cap <= HNSW_MAX_PENDING_CAP`, otherwise returns a loud error.

---

## 3. On-Disk Pending Record Format & Write Path

### 3.1 Key Space Extension (Tag `3i64`)

Layout v2 (`cozo-core/src/runtime/hnsw/layout_v2.rs:15-18`) partitions `idx_table` by the first memcmp-encoded `i64` tag after the 8-byte `RelationId`. W4 adds a fourth strictly ordered disjoint subspace at `V2_PENDING_TAG = 3`:

| Record Kind | Key Layout (after 8-byte `RelationId`) | Sort Domain | Value |
|---|---|---|---|
| **Vertex (`OUT`)** | `[encode(layer <= 0)] [compound_bytes]` | `layer ∈ [i64::MIN, 0]` | Packed v2 vertex record |
| **Canary** | `[encode(1i64)]` | `1` | Packed v2 canary record |
| **Reverse Edge (`REV`)** | `[encode(2i64)] [encode(layer <= 0)] [dst_compound_bytes] [src_compound_bytes]` | `2` | Empty `&[]` |
| **Pending (`PENDING`)** | `[encode(3i64)] [encode(tuple_key...)]` | `3` | Packed binary pending record (§3.2) |

Key builders in `layout_v2.rs`:
- `pub(crate) const V2_PENDING_TAG: i64 = 3;`
- `encode_pending_key(idx_id: RelationId, tuple_key: &[DataValue]) -> Result<Vec<u8>>`
- `encode_pending_key_raw(idx_id: RelationId, raw_tuple_key: &[u8]) -> Vec<u8>`
- `encode_all_pending_bounds(idx_id: RelationId) -> (Vec<u8>, Vec<u8>)`: `[RelId, encode(3i64)] .. [RelId, encode(4i64))`

**Why keyed by base-row `tuple_key` (not `CompoundKey`):**
1. **O(1) blind overwrite on every mutation.** A base row with a list-of-vectors field `vecs` (e.g. 3 sub-vectors) can be replaced with a reordered or shortened list (1 sub-vector), fail `index_filter`, or be deleted — all by overwriting the **single** `PENDING(tuple_key)` key with zero prefix scan of old sub-vectors on the write path.
2. **Exact whole-row superseding.** On read, any `tuple_key` present in `PENDING` suppresses *all* stale graph vertices `(tuple_key, *, *)` in `OUT` (including removed sub-vectors from shortened lists) in a single `FxHashSet<&[u8]>` membership check.
3. **Zero interference with existing v2 bounds.** `encode_out_range_bounds` (`layout_v2.rs:74-81`) ends at `1i64`; `encode_all_rev_bounds` (`layout_v2.rs:145-154`) ends at `V2_REV_TAG + 1 = 3i64`. Neither scan ever touches `PENDING`.

### 3.2 Packed `PENDING` Binary Value Encoding

All multi-byte integers and IEEE 754 floats are **little-endian**. Vectors are stored inline so the read path scores all `P` pending rows in **one sequential RocksDB range scan** with zero random `orig_table` `MultiGet` lookups (except for the `≤ k` winning rows that enter the result set), and drain needs zero `orig_table` read for `K`.

```text
Offset  Size    Field        Description
------  ------  -----------  ---------------------------------------------------------------
0       1       version      Must be 0x01.
1       1       op           0x01 = Upsert (live row passing index_filter; vectors follow).
                             0x02 = Delete (row deleted/retracted or fails index_filter;
                             vec_count MUST be 0).
2       1       dtype        0x00 = F32, 0x01 = F64 (must match manifest.dtype when op == 0x01).
3       1       reserved     Must be 0.
4       2       vec_count    u16 (LE): number of inline vectors M (0 when op == 0x02).
6       2       vec_dim      u16 (LE): vector dimension D (0 when op == 0x02; must match
                             manifest.vec_dim when op == 0x01).
8       8       commit_tt    i64 (LE): 0 for plain relations; allocated commit tt for
                             transaction-time relations (audit/diagnostics metadata).
16      var     entries[M]   M inline vector entries (present iff op == 0x01).
```

Each entry `entries[i]` (when `op == 0x01`):

```text
Offset  Size        Field      Description
------  ----------  ---------  -------------------------------------------------------------
+0      2           field      u16 (LE): column index in base relation (matches CompoundKey.1).
+2      4           sub_idx    i32 (LE): -1 for single-vector column, >= 0 for list element
                               (matches CompoundKey.2).
+6      D * elem    vec_bytes  Raw little-endian f32 (4B) or f64 (8B) elements (no padding).
```

**Checked encode & strict decode (fail-loud contract):**
- Encoder validates `u16::try_from(vec_count)`, `u16::try_from(vec_dim)`, and `u16::try_from(field)` (no truncating `as` casts).
- Decoder verifies `buf.len() >= 16`, `version == 0x01`, `op ∈ {0x01, 0x02}`, `reserved == 0`, `op == 0x02 => vec_count == 0 && buf.len() == 16`, `op == 0x01 => dtype == manifest.dtype && vec_dim == manifest.vec_dim`, and exact byte length `16 + vec_count * (6 + vec_dim * elem_size) == buf.len()`. Any mismatch returns a loud corruption error (`miette!("corrupt HNSW pending record: ...")`).
- **Record sizes:** Single 384d `f32` vector = `16 + 6 + 1,536 = 1,558 B`; single 1,536d `f32` vector = `16 + 6 + 6,144 = 6,166 B`; `Delete` tombstone = `16 B`.

### 3.3 Write Path Semantics (Plain & Transaction-Time)

Live user writes to a relation with a `deferred_maintenance = true` HNSW index route through deferred maintenance, while internal maintenance callers (shadow builds at `txtime_index.rs:1199`, off-lock build catchup at `txtime_build.rs:1125` and `relation.rs:2122`, synchronous cap-fallback, and drain) call explicit sync-only entrypoints (or pass `force_sync: true`) so they **never** write `PENDING`:

- **Plain relations:** `update_in_hnsw_changed_with_cache` / `update_in_hnsw_changed` / `update_in_hnsw` (`cozo-core/src/query/stored.rs:558-677`) and `:rm`/`:delete` (`stored.rs:2243-2247`).
- **Transaction-time relations:** `maintain_tt_indexes` (`cozo-core/src/runtime/txtime_index.rs:708-826`).
- **Unconditional presearch skip on deferred txtime indexes:** `prewarm_tt_hnsw_outside_lock` (`txtime_index.rs:459`) **unconditionally skips** any attached HNSW index with `manifest.deferred_maintenance == true` (regardless of `approx_pending`). This guarantees unsuppressed `hnsw_presearch_and_warm_v2` (`v2_ops.rs:1052`) never runs against a graph containing active `PENDING` deletes or replacements, even when a writer hits `pending_cap`.

For a changed base row `K` (`old: Option<&[DataValue]>`, `new: Option<&[DataValue]>`):
1. **Unchanged vector & filter short-circuit (`stored.rs:572-586`, `txtime_index.rs:713-733`):** If `old` and `new` both exist and `vectors_same && filter_same`, do nothing. (Any existing `PENDING(K)` remains valid because the vectors and filter outcome did not change, and non-vector columns are read from `orig_table` on query.)
2. **Partial-index `:rm` short-circuit on plain relations (`stored.rs:2243-2247`):** When `new` is `None` and `old` (`tup`) is available, evaluate `index_filter` on `tup` if present. If `tup` did **not** pass `index_filter`, skip HNSW maintenance entirely — avoiding a wasted 16 B `PENDING(K) = Delete` tombstone and cap slot for a row that was never indexed.
3. **Evaluate `index_filter` on `new`:**
   - If `new` is `Some(row)` and (`index_filter` is `None` or `eval_bytecode_pred(index_filter, row)` is `true`):
     - Extract all valid `(field, sub_idx, vec)` pairs matching `(manifest.vec_dim, manifest.dtype)`.
     - If extracted list is non-empty -> target pending op is **`Upsert(entries)`**.
     - If extracted list is empty (e.g. null vector or empty vector list) -> target pending op is **`Delete`**.
   - Otherwise (`new` is `None` — delete/retract — or `index_filter` evaluates to `false`):
     - Target pending op is **`Delete`**.
4. **Delete-before-drain:**
   - If target op is `Delete` and `old` is `None` (brand-new row failing `index_filter`), do nothing.
   - Otherwise write `PENDING(K) = Delete` (16 B, O(1), no `OUT(0)` prefix scan on write); drain removes `OUT(0)` if present and deletes `PENDING(K)` in O(1).
5. **Multiple writes to the same key `K` within one statement or transaction:**
   - Because `PENDING(K)` is keyed by `tuple_key`, a second write to `K` in the same statement or transaction overwrites `PENDING(K)` in `self.store_tx` with the latest state (`Upsert` -> `Upsert'`, `Upsert` -> `Delete`, `Delete` -> `Upsert`).
6. **Atomicity & `hnsw_mutations_incomplete` (Invariant 2):**
   - Every deferred write increments `self.hnsw_mutations_incomplete += 1` before calling `idx_put` and decrements it on `Ok` (identical to `hnsw.rs:2387-2403`).
   - Because `PENDING(K)` is written into the same `self.store_tx` as the base row, a crash or rollback leaves either both or neither.

### 3.4 Cap Enforcement & Suppressed-Aware Synchronous Fallback (Invariant 3)

No single persisted `pending_count` key is stored on disk (which would create a global write-write conflict hotspot for concurrent plain-relation writers). Instead, `Db` maintains per-index in-process tracking in `HnswDeferredState` (modeled on `FtsPersist`, `cozo-core/src/fts/persist.rs:60-178`):

- **Serialized lazy initialization:** Per-index counter state (`PendingCounterEntry`) holds an `init_lock: Mutex<bool>` paired with `approx_pending: AtomicU32`. Before any writer reserves a slot on `idx.id` after `Db::open`, if not yet initialized, it acquires `init_lock`, performs one key-only scan of `[RelId, 3i64)..[RelId, 4i64)` to seed `approx_pending`, and marks initialized. Concurrent first-writers serialize briefly on `init_lock` and never race on seeding.
- **Strictly relative-delta updates (never absolute `store`):** To prevent any race between a drain committing and concurrent plain-relation writers reserving/aborting slots on disjoint keys, `approx_pending` is updated **exclusively via relative deltas**:
  - **Already-pending key:** If `self.idx_exists(idx_handle, &pending_key)?` is `true`, overwriting `PENDING(K)` does not grow the pending set -> write `PENDING(K)` immediately with `+0` delta.
  - **New pending key:** Atomically attempt `compare_exchange` `+1` while `cur < manifest.pending_cap`:
    - **Slot acquired:** Record `self.hnsw_deferred_reserved[idx_handle.id] += 1`, write `PENDING(K)`. If `cur + 1 >= drain_trigger` (`(manifest.pending_cap / 2).max(1)`), record `idx_handle.id` in `self.hnsw_deferred_mark_on_commit`.
    - **At cap (`cur >= manifest.pending_cap`):** Mark `idx_handle.id` in `HnswDeferredState::want(idx_handle.id)` and **fall back to synchronous suppressed-aware v2 maintenance** for row `K` (below).
  - **On transaction commit:** Keep the `+1` increments and forward `hnsw_deferred_mark_on_commit` to `HnswDeferredState::want(...)`.
  - **On transaction abort / `Drop` without commit:** `fetch_sub(reserved)` (or checked/saturating CAS loop) for every entry in `hnsw_deferred_reserved`.
  - **On drain commit:** Subtract `batch_drained` (the exact number of `PENDING` keys deleted by that committed drain sub-batch) via `fetch_sub(batch_drained)`.
  - **On `::reindex` commit:** Subtract `cleared_pending_count` (the exact number of `PENDING` keys deleted by `clear_index_relation` in that committed reindex tx) via `fetch_sub(cleared_pending_count)`.

**Suppressed-aware synchronous v2 maintenance (required for BOTH cap-fallback AND drain):**
Whenever `hnsw_put_vector_v2` or `hnsw_remove_except_v2` runs while `PENDING` is non-empty (either on cap-fallback or during drain), the caller scans `PENDING` first to build `suppressed_base_keys: FxHashSet<Vec<u8>>` (excluding `K` itself if `K` is being inserted) and passes it end-to-end through every v2 operation:
1. **Entry point (`v2_ops.rs:243`):** If `ep_bytes` is suppressed, skip `vec_cache.ensure_raw_keys(&[(ep_bytes, ep_tlen)])` and pass `seed_suppressed = Some(ep_bytes)` into `hnsw_search_level_v2` (§4.2).
2. **`extend_candidates == true` (`v2_ops.rs:39-60`):** In `hnsw_select_neighbours_heuristic_v2`, filter any 2-hop neighbour whose base key is in `suppressed_base_keys` out of `extra` before calling `ensure_raw_keys`.
3. **Neighbour shrink (`hnsw_shrink_neighbour_v2`, `v2_ops.rs:511-652` -> `hnsw_select_neighbours_heuristic_v2`, `v2_ops.rs:73-77`):**
   - Partition `nb_rec.entries` into live and suppressed entries (a neighbour `nb` may still hold an edge to a pending-deleted, shortened, or replaced vertex).
   - Exclude suppressed entries from heuristic `ensure_raw_keys` vector fetches and distance scoring, clamping `trusted_prefix` to the index before the first suppressed entry.
   - Still pass the full `sorted_cands` to `hnsw_preserve_pruned_paths_v2` (which reads only `OUT`/`REV`, never `orig_table`, so path preservation remains intact).
   - If any suppressed entry survives in `new_entries` (e.g. retained by path preservation), clear `diverse_prefix_valid` (`flags &= !V2_FLAG_DIVERSE_PREFIX_VALID`, `diverse_prefix = 0`) so `verify_hnsw_index_v2` and future shrinks never assume diversity over a suppressed entry.
4. **Removal repair (`hnsw_remove_except_v2` / `hnsw_remove_vec_v2` -> `hnsw_plan_remove_layer_v2` at `repair.rs:2373-2540` & `hnsw_plan_reconnect_fallback_v2` at `repair.rs:2546-2670`, called at `v2_ops.rs:866-930`):** Any incident neighbour `w` whose base key is in `suppressed_base_keys` is skipped during bypass-edge planning (never fetched from `orig_table`).

This guarantees:
- Pending count on disk **never exceeds `pending_cap`** under any concurrency interleaving.
- Cap-fallback and drain **never crash** on pending-deleted, shortened, or replaced graph vertices.

---

## 4. Exact Pending Scan & Merge on the Read Path (Invariants 1 & 6)

### 4.1 `:as_of` Reads on Transaction-Time Relations (Invariant 6)

In `cozo-core/src/runtime/hnsw.rs:3204-3221`, any `:as_of(t)` query (`config.tx_valid_at == Some(as_of_tt)`) **already bypasses `idx_handle` completely** and runs `hnsw_exact_scan_rows` (`hnsw.rs:3420-3536`) over `config.base_handle.skip_scan_all(self, as_of_tt)`, evaluating both `manifest.index_filter` and `filter_bytecode` on the historical base rows.

Because W4 commits base rows synchronously and atomically in `commit_tx_with_tt`, every row committed by `t` is present in `orig_table` at `t` (whether pending or drained) and every row retracted or superseded by `t` is absent/superseded at `t`. **Invariant 6 holds by construction with zero special-casing on `:as_of`.**

### 4.2 Current-Belief Reads (`config.tx_valid_at == None`)

When `config.manifest.deferred_maintenance == true` in `hnsw_knn` (`cozo-core/src/runtime/hnsw.rs:3183-3391`):

#### Step 1 — Scan `PENDING` & Exact Distance Scoring (Zero-Copy)
Scan `[RelId, encode(3i64)] .. [RelId, encode(4i64))` using `self.idx_range_visit` (borrowed RocksDB slices, zero vector allocation):
- If the range is **empty** (0 rows): take the **existing v2 graph search fast path unchanged** (overhead = 1 empty seek, ~1–2 µs).
- Otherwise:
  - Maintain `suppressed_base_keys: FxHashSet<Vec<u8>>` containing `k[pending_prefix_len..].to_vec()` for **every** `PENDING` record (`Upsert` AND `Delete`).
  - Precompute `q_norm_sq = vec_cache.vec_norm_sq(&q)`.
  - For each `Upsert` record, decode each inline `(field, sub_idx, raw_vec_slice)` and compute `distance` using W1's fused kernel (`kernels::dot_and_norm_f32` / `dot_f32` / `l2_sq_f32` / `f64` variants + `f64` overflow fallback, identical to `VectorCache::dist_with_norm` at `hnsw.rs:194-240`).
  - Apply `config.radius` immediately (`if let Some(r) = config.radius { if distance > r { continue; } }`).
  - Collect `(OrderedFloat(distance), raw_tuple_key, field, sub_idx)` into `pending_candidates` (bounded by a max-heap of size `config.k` when `filter_bytecode.is_none()`, or keeping all passing candidates — at most `pending_cap` rows — when `filter_bytecode.is_some()` so a selective query filter cannot starve behind `k` non-matching pending rows).

#### Step 2 — Suppressed-Aware HNSW v2 Graph Search
Run the v2 graph search (`hnsw_find_entry_point_v2` + `hnsw_search_level_v2`) passing `&suppressed_base_keys` and `seed_suppressed: Option<Vec<u8>>`:
- **Bypass all three early-return sites when `!pending_candidates.is_empty()`:**
  1. `hnsw.rs:3226-3227` (`hnsw_find_entry_point_v2` returns `None`, i.e., empty graph): proceed to Step 3 with empty `graph_nn`.
  2. `hnsw.rs:3258-3260` (`raw_nn.is_empty()` after layer-0 search, e.g., all graph vertices are pending-deleted while live rows sit in `PENDING`): proceed to Step 3 with empty `graph_nn`.
  3. `hnsw.rs:3327-3329` (`found_nn.is_empty()`): bypass when `!pending_candidates.is_empty()`.
- **Panic-free suppressed vertex & entry-point pass-through in `hnsw_search_level_v2` (`hnsw.rs:2112-2178`):**
  A vertex `(key_bytes, tuple_key_len)` in `OUT` is *suppressed* iff `&key_bytes[..tuple_key_len as usize]` is in `suppressed_base_keys`.
  1. **Never** pass a suppressed vertex (including `ep_bytes` at `hnsw.rs:3229`) to `vec_cache.ensure_raw_keys` (which would bail at `hnsw.rs:839` or `:761`), and **never** insert a suppressed vertex into `found_nn`.
  2. **Replace `.peek().unwrap()` panics (`hnsw.rs:2135`, `:2163`):** Because `found_nn` may start empty when `ep_bytes` is suppressed, replace `let (_, OrderedFloat(furthest_dist)) = found_nn.peek().unwrap();` with:
     - Loop stop check (`:2135`): `if found_nn.len() >= ef { if let Some((_, OrderedFloat(furthest_dist))) = found_nn.peek() { if distance_is_farther(candidate_dist, *furthest_dist) { break; } } }`.
     - Insert check (`:2163`): `let should_insert = found_nn.len() < ef || found_nn.peek().is_none_or(|(_, OrderedFloat(f))| distance_is_closer(neighbour_dist, *f));`.
  3. **Pass-through expansion:** Maintain a local `suppressed_expand: VecDeque<Vec<u8>>`. If `seed_suppressed` is `Some(ep)`, mark `ep` in `visited` and push it to `suppressed_expand` before the main loop. Whenever a popped candidate or `suppressed_expand` vertex reads `OUT(cur_level, u)`, any unvisited neighbour `nb` that is suppressed is marked in `visited` and pushed to `suppressed_expand`; non-suppressed unvisited neighbours go to `unvisited` for `ensure_raw_keys` + scoring. Each suppressed vertex is expanded at most once per level.
  4. **Upper-layer suppressed carry-down:** If an upper layer `cur_level < 0` finishes with `found_nn.is_empty()` (every vertex reachable on `cur_level` was suppressed), carry `seed_suppressed` down to `cur_level + 1` until layer 0. If layer 0 also yields zero live vertices, `graph_nn` is empty and Step 3 returns only `pending_candidates`.

#### Step 3 — Merge, Deduplicate, Filter & Filtered-Exact Fallback
- **Disjointness guarantee:** Because every base key in `pending_candidates` is in `suppressed_base_keys` and no suppressed vertex can enter `graph_nn`, `graph_nn` and `pending_candidates` are **disjoint by base `tuple_key`** — zero duplicates, zero stale sub-vectors from shortened lists, and exact latest vectors for all replaced rows.
- Decode `graph_nn` raw keys and `pending_candidates` raw tuple keys into `(CompoundKey, f64)` pairs, merge them, and sort ascending by `(OrderedFloat(distance), CompoundKey)` (deterministic tie-breaking matching `hnsw_exact_scan_rows` at `hnsw.rs:3509`).
- When `filter_bytecode.is_none()`, truncate to `config.k`.
- Batch-fetch base rows via `config.base_handle.get_current_batch(self, &key_slices)?` (`hnsw.rs:3351`), construct `hnsw_result_tuple`, and evaluate query-time `filter_bytecode` (`hnsw.rs:3358-3362`), taking up to `config.k` passing rows.
- If `filter_bytecode.is_some() && ret.len() < config.k`, run the existing `hnsw_filtered_exact` fallback (`hnsw.rs:3377-3388`), which scans `orig_table` directly and therefore covers all committed rows (pending and drained).

**In-transaction read-your-writes (plain relations):**
Because `PENDING(K)` is written inside `self.store_tx`, a search executed later in the *same* transaction reads its own uncommitted `PENDING(K)` through `store_tx.range_visit` and suppresses any superseded graph vertex immediately.

---

## 5. Drain Mechanism (Reusing D8's After-Script Hook)

### 5.1 Scheduling & No-Background-Thread Rule (D8 Reuse)

Following D8 (`cozo-core/src/fts/persist.rs:29-38`, `cozo-core/src/runtime/db.rs:859-862`, `:1355-1417`), W4 starts **no background threads by default** (so dropping the last `Db` handle closes the store immediately):

1. **`HnswDeferredState` on `Db`** (parallel to `FtsPersist`):
   - `manual: AtomicBool` — automatic after-script drain is on by default; hosts can turn it off via `Db::set_hnsw_deferred_upkeep(false)` and call `Db::drain_hnsw_pending(max_rows: Option<usize>) -> Result<usize>` on their own schedule.
   - `wanted: Mutex<BTreeSet<RelationId>>` + `any_wanted: AtomicBool` — indexes marked for drain (when `approx_pending` hits `drain_trigger = (pending_cap / 2).max(1)` or a writer hits `pending_cap`).
   - `draining: Mutex<FxHashSet<RelationId>>` — per-index in-process exclusion guard so two concurrent scripts do not waste CPU draining the same index simultaneously.
   - `counters: Mutex<FxHashMap<RelationId, Arc<PendingCounterEntry>>>` — per-index serialized-init `AtomicU32` cap tracker (§3.4).
   - `failed: Mutex<BTreeMap<RelationId, Instant>>` — 30 s backoff on unexpected drain failure (same `RETRY_AFTER` pattern as `FtsPersist` at `fts/persist.rs:78`), so a broken index never stalls every script.
2. **Hook call sites:**
   Call `self.maintain_hnsw_pending()` right after `self.maintain_fts_stats()` at:
   - `Db::run_script_ast_inner` (`cozo-core/src/runtime/db.rs:861`)
   - `Db::hybrid_search` (`cozo-core/src/runtime/db.rs:795`)
   - Multi-statement transaction commit worker (`cozo-core/src/runtime/db.rs:593-635`, after `drop(tx)` and `drop(writer_admission)`)
   - Governed transaction commit worker (`cozo-core/src/runtime/db.rs:1014-1032`, after `drop(tx)`, `drop(writer_admission)`, and `worker.reply(...)` so caller latency is unaffected)
3. **Re-entrancy & error isolation:**
   `Db::maintain_hnsw_pending` uses a `thread_local! { static RUNNING: Cell<bool> }` guard (identical to `maintain_fts_stats` at `db.rs:1364-1372`), runs **outside** any caller transaction or commit lock, and never fails the caller (errors are logged via `log::warn!("hnsw.deferred_upkeep: ...")` and backed off via `failed`).
4. **Sub-batching to keep tail latency & lock hold times short:**
   - Constant `DRAIN_BATCH_SIZE = 64` (plain relations) / `DRAIN_BATCH_SIZE_TT = 32` (transaction-time relations).
   - When triggered automatically at `drain_trigger = pending_cap / 2` (256 by default), `maintain_hnsw_pending` drains up to `drain_trigger` pending rows in short sub-batch transactions of `DRAIN_BATCH_SIZE` rows each (releasing all locks between sub-batches). Only **1 in 256 scripts (~0.39%)** pays automatic drain, keeping write **p50, p95, and p99** at the deferred floor.

### 5.2 Drain Transaction Protocol & `Delete`-First Ordering

Each drain sub-batch transaction for `(base_handle, idx_handle, manifest)`:

1. **Snapshot & plan (`Delete`-first across sub-batches):**
   - Scan `[RelId, encode(3i64)] .. [RelId, encode(4i64))` to collect:
     - `all_pending_base_keys: FxHashSet<Vec<u8>>` (every pending `tuple_key` currently in `PENDING`).
     - Up to `DRAIN_BATCH_SIZE` records to fold in this sub-batch, **prioritizing `Delete` records before `Upsert` records across sub-batches** (all pending deletes are drained in the earliest sub-batches before any `Upsert` sub-batches begin, minimizing suppressed-edge encounters during `Upsert` shrinks).
   - If `PENDING` is empty, return `Ok(0)` (do **not** `store(0)` into `approx_pending`; §3.4).
2. **Apply removals & inserts into Layout v2 graph (within one atomic storage transaction, sync-only entrypoints):**
   - Bracket with `self.hnsw_mutations_incomplete += 1` ... `-= 1`.
   - Maintain one transaction-scoped `VectorCache::new(manifest.distance)`.
   - **For each `Delete` record `K`:**
     - Decode `tuple_key` from the raw pending key suffix and call `hnsw_remove_except_v2` (with empty `keep` set and `&all_pending_base_keys` passed to `hnsw_plan_remove_layer_v2` / `hnsw_plan_reconnect_fallback_v2` per §3.4) to remove all `OUT`/`REV` entries for `K` and refresh the Canary if needed.
     - Delete `PENDING(K)` via `self.idx_del(idx_handle, &pending_key)?`.
   - **For each `Upsert` record `K`:**
     - Decode `tuple_key` from the raw pending key suffix and extract the inline `(field, sub_idx, vec)` entries directly from `PENDING(K)` (no `orig_table` read needed for `K`!).
     - Remove any stale sub-vectors via `hnsw_remove_except_v2` (passing `&all_pending_base_keys` for repair safety), then insert each `(field, sub_idx, vec)` via suppressed-aware `hnsw_put_vector_v2` (§3.4, passing `remaining_pending_base_keys` — i.e., `all_pending_base_keys` minus keys already drained in this sub-batch — so new vertices never link to pending-deleted or stale pending vertices).
     - Delete `PENDING(K)` via `self.idx_del(idx_handle, &pending_key)?`.
3. **Commit & relative counter update:**
   - Commit the transaction atomically.
   - On `Ok`: decrement `approx_pending` by `batch_drained` (`fetch_sub`, §3.4).

### 5.3 Concurrency Safety (Writers vs Drainers & Drain vs Drain)

| Scenario | Plain Relation (RocksDB pessimistic `TransactionDB`) | Transaction-Time Relation (`tt_commit_queue` -> `tt_commit_lock`) |
|---|---|---|
| **Concurrent writer updates/deletes `K` while drain is folding `K`** | Drain's transaction pinned a begin snapshot `S_d`. Writer overwrites `PENDING(K)` and commits. Drain's `idx_del(PENDING(K))` conflicts with writer's committed write on `PENDING(K)` -> **RocksDB aborts the drain transaction cleanly**. Writer's new `PENDING(K)` stays intact; drain retries on next batch. | Drain acquires **`tt_commit_queue` then `tt_commit_lock`** (identical lock order to `commit_tx_with_tt`, `transact.rs:483-491`), opens `self.transact_write()?` **after** holding `tt_commit_lock` (guaranteeing a strictly fresh RocksDB begin snapshot at `storage/rocks.rs:369`), scans and folds one `DRAIN_BATCH_SIZE_TT` sub-batch, commits, and **drops `tx` before releasing `tt_commit_lock`**. No concurrent txtime writer can mutate `orig_table`, `OUT`, `REV`, or `PENDING` during the sub-batch. |
| **Concurrent writer hits `pending_cap` and runs synchronous fallback while drain is running** | Standard RocksDB per-key conflict detection on `OUT(v)` (the v2 per-vertex conflict key) serializes conflicting graph edits cleanly; non-conflicting vertices commit in parallel. | Serialized by `tt_commit_queue` -> `tt_commit_lock`. Only **after `commit_tx()` succeeds**, drain calls `self.tt_recent_mutations.invalidate_all()` (`txtime_index.rs:91-99`) before releasing `tt_commit_lock`. |
| **Two scripts trigger drain simultaneously** | `HnswDeferredState::draining` per-index mutex guard prevents duplicate work in-process. Even if bypassed (e.g. concurrent manual `drain_hnsw_pending`), both drainers attempt `idx_del(PENDING(K_1))` -> RocksDB aborts the loser cleanly (same conflict-skip idiom as `fold_fts_index`, `db.rs:1291-1296`). | Same `draining` guard + `tt_commit_queue` -> `tt_commit_lock` serialization. |
| **Single-writer backends (SQLite, Mem)** | All write transactions serialize at the store level; zero write-write races. | All write transactions serialize at the store level + `tt_commit_lock`. |
| **Index dropped or reindexed while drain is queued** | Drain resolves `(base_handle, idx_handle)` against the current catalog in a fresh transaction (identical to `maintain_fts_stats` at `db.rs:1383-1388`) and verifies `idx_handle.id` matches; a dropped or reindexed index is skipped safely. | Same catalog re-resolution under the locked transaction. |

### 5.4 Interaction with `::reindex`, `verify_hnsw_index_v2`, and Shadow Builds

- **`::reindex` (`cozo-core/src/runtime/reindex.rs:86-200`):** `clear_index_relation` deletes `[idx.id, idx.id.next())`, counting how many deleted keys fell in `[RelId, 3i64)..[RelId, 4i64)` (`cleared_pending_count`); `hnsw_build_index` rebuilds the full v2 graph from `orig_table` with 0 pending rows; `manifest.deferred_maintenance` and `manifest.pending_cap` are preserved. On commit, `HnswDeferredState` subtracts `cleared_pending_count` from `approx_pending[idx.id]` via relative delta (§3.4).
- **`verify_hnsw_index_v2` (`cozo-core/src/runtime/hnsw/verify.rs:80-309`):**
  - When `manifest.deferred_maintenance == false`: any key in `[RelId, 3i64)..[RelId, 4i64)` is a verification failure.
  - When `manifest.deferred_maintenance == true`:
    1. **Scan `PENDING` first** to build `pending_base_keys: FxHashSet<Vec<u8>>`, validate strict binary decoding of every record, and assert `pending_count <= manifest.pending_cap`.
    2. **Skip `diverse_prefix` check (`verify.rs:136-161`)** whenever the vertex's base key OR any entry in `entries[..prefix_len]` has its base key in `pending_base_keys` (avoiding spurious `ensure_raw_keys` crashes/mismatches on pending-deleted/shortened/replaced neighbours).
    3. **Exact non-pending vertex set equality:** Assert exact equality (`==`, both `⊆` and `⊇`, catching both missing vertices and ghost vertices) between non-pending `OUT(0)` vertices and non-pending `expected_base_vectors`.
    4. **Pending payload verification:** Verify every `PENDING(Delete)` key has zero entries in `expected_base_vectors`, and every `PENDING(Upsert)` record's inline `(field, sub_idx, vec)` list matches the actual live base row in `orig` (exact set and vector equality).
    5. Expose `pending_records: usize` on `HnswVerifyReport`.
- **Shadow & off-lock index builds (`txtime_index.rs:1199`, `txtime_build.rs:1125`, `relation.rs:2122`):** Call explicit sync-only entrypoints (`force_sync: true`) so unpublished shadow builds and off-lock catchup never write `PENDING` and publish a complete v2 graph with `PENDING` empty; live writes after publication immediately use deferred maintenance.

---

## 6. Quantitative Target Projection & Four-Part Mixed-Phase Gate

### 6.1 Cost Projections (Grounded in W0/W1 Counters)

Baseline measurements (`docs/plans/mnestic-write-path.md:30-35`, `:95-115`, `:154-157`):
- Unindexed single-row upsert floor: **0.19 ms** (40k).
- RocksDB commit cost: **53 µs** (384d) / **68 µs** (1,536d).
- W1 fused distance kernel (`kernels::dot_and_norm_f32`): **~150 ns/vec** (384d), **~550–600 ns/vec** (1,536d).

#### Single-Row Upsert Latency (Deferred Path, Below `pending_cap`)

| Component | 384d (40k / 400k) | 1,536d (MindGraph) | Notes |
|---|---:|---:|---|
| Base row write + parse + commit (floor) | ~190–250 µs | ~210–270 µs | Independent of HNSW graph size |
| `index_filter` eval + `PENDING` binary encode | ~5 µs | ~12 µs | 1.56 KiB (384d) / 6.17 KiB (1,536d) |
| `idx_exists` check + 1 `store_tx.put(PENDING)` | ~10–25 µs | ~15–35 µs | 1 memtable/write-batch put |
| **Projected single-row upsert p50** | **~0.22–0.30 ms** (40k) / **~0.25–0.40 ms** (400k) | **~0.25–0.35 ms** | **Meets ≤ 0.5 ms (40k) and ≤ 1.0 ms (400k) targets** |

*(100-row txtime commit at 1,536d: ~10–18 ms under `tt_commit_lock` vs 156 ms in W0 — ~9–15× reduction in commit-lock hold time.)*

#### Read-Path Query Overhead at `pending_cap` (Exact Scan + W1 Fused Kernel)

Each pending record is read sequentially via `idx_range_visit` (borrowed RocksDB slice, zero copy) and scored inline with W1's fused kernel (~0.45 µs/row scan+decode + 0.15 µs kernel = ~0.60 µs/row at 384d; ~1.10 µs/row scan+decode + 0.60 µs kernel = ~1.70 µs/row at 1,536d):

| `pending_cap` (`P`) | 384d scan bytes | 384d exact-scan overhead | 1,536d scan bytes | 1,536d exact-scan overhead | Share of 85 ms 400k query p99 |
|---:|---:|---:|---:|---:|---:|
| **256** | 399 KiB | **~0.15 ms** | 1.58 MiB | **~0.44 ms** | 0.2% – 0.5% |
| **512 (default)** | 798 KiB | **~0.31 ms** | 3.16 MiB | **~0.87 ms** | 0.4% – 1.0% |
| **1,024** | 1.60 MiB | **~0.62 ms** | 6.31 MiB | **~1.74 ms** | 0.7% – 2.0% |

### 6.2 Four-Part Mixed-Phase Gate (Required Before Any Default Change)

Per `docs/plans/mnestic-write-path.md:469-471`, deferred maintenance remains **opt-in (default off)** until all four parts of the gate pass on the reference benchmark (`mnestic-benchmarks`) and engine harness (`hnsw_ab`):

1. **Write latency:** Single-row upsert p50 **≤ 0.5 ms** at 40k and **≤ 1.0 ms** at 400k; mixed-phase write p99 drops substantially relative to synchronous Layout v2.
2. **Query p99 at cap:** Under 20 writes/s at 400k, query p99 stays **≤ 2×** quiet query p99, and exact-scan overhead at `pending_cap = 512` measures **≤ 2 ms** (384d) / **≤ 4 ms** (1,536d).
3. **Read-your-writes 100% on every signal:** Zero missed rows across insert, replace, delete, partial-index filter enter/leave, cap-fallback, and concurrent drain transitions.
4. **Recall@10 parity:** Recall@10 stays within run-to-run noise of the synchronous v2 path at `ef` ∈ {16, 32, 64, 128}, both with active pending rows and after full drain, with zero bottom-layer orphans and 100% self-recall.

---

## 7. Implementation Batches

| Batch | Scope | Key Files |
|---|---|---|
| **W4.1** Config, Manifest & On-Disk Pending Codec | `HnswIndexConfig` / `::hnsw create` options, trailing manifest fields + serde round-trip tests, `V2_PENDING_TAG` key builders & strict binary `V2PendingRecord` codec in `layout_v2.rs`. | `parse/sys.rs`, `runtime/hnsw.rs`, `runtime/relation.rs`, `runtime/hnsw/layout_v2.rs` |
| **W4.2** Deferred Write Path, Relative Cap Tracker & Suppressed-Aware Sync Fallback | `HnswDeferredState` on `Db` (serialized lazy init + relative-delta `approx_pending`), `SessionTx` reservation/abort rollback, plain (`stored.rs`, incl. `:rm` filter check) and txtime (`txtime_index.rs`, unconditional prewarm skip) deferred write routing, `force_sync` sync-only entrypoints, end-to-end suppressed-aware `v2_ops.rs` / `repair.rs`, `hnsw_mutations_incomplete` bracketing. | `runtime/db.rs`, `runtime/transact.rs`, `query/stored.rs`, `runtime/txtime_index.rs`, `runtime/hnsw/v2_ops.rs`, `runtime/hnsw/repair.rs` |
| **W4.3** Exact Pending Scan & Suppressed-Aware Read Path | Zero-copy `PENDING` scan + W1 fused kernel scoring in `hnsw_knn`, panic-free suppressed-vertex / suppressed-entry-point pass-through in `hnsw_search_level_v2`, bypass of all 3 early-return sites, merge + filter + `hnsw_filtered_exact` integration. | `runtime/hnsw.rs`, `runtime/hnsw/v2_ops.rs` |
| **W4.4** Drain Engine, After-Script Hook, `verify` & `::reindex` | `Db::maintain_hnsw_pending` + `Db::drain_hnsw_pending` + `Db::set_hnsw_deferred_upkeep`, `Delete`-first cross-sub-batch drain using inline vectors, txtime `tt_commit_queue` -> `tt_commit_lock` fresh-tx drain + post-commit `invalidate_all`, `verify_hnsw_index_v2` pending + exact-set + `diverse_prefix`-skip validation, `reindex` relative-delta counter update. | `runtime/db.rs`, `runtime/hnsw/v2_ops.rs`, `runtime/hnsw/verify.rs`, `runtime/reindex.rs` |
| **W4.5** Acceptance Suite & Mixed-Phase Benchmark Gate | Full unit/integration/crash/concurrency acceptance suite (§8) + `hnsw_ab` / `mnestic-benchmarks` four-part gate verification. | `cozo-core/src/runtime/hnsw/`, `cozo-core/examples/hnsw_ab.rs`, `mnestic-benchmarks` |

---

## 8. Invariants & Acceptance Tests

### Invariants Preserved
- **Invariant 1 (Search completeness):** Every committed row is found by every search starting after its commit, regardless of whether it sits in `PENDING` or `OUT`.
- **Invariant 2 (Atomicity & crash safety):** Base rows and `PENDING` records commit atomically; failed mutations increment `hnsw_mutations_incomplete` and block commit; drain commits graph updates and `PENDING` deletions atomically.
- **Invariant 3 (No silent truncation):** `pending_cap` is enforced via synchronous fallback; reaching it changes write cost, never visibility or search results.
- **Invariant 4 (Backward compatibility):** Existing v1 and v2 manifests deserialize with `deferred_maintenance = false, pending_cap = 0` and behave identically without rebuild.
- **Invariant 5 (Bounded memory):** Read-path pending scan streams borrowed slices without buffering vectors; drain sub-batches bound in-RAM state to `DRAIN_BATCH_SIZE` records.
- **Invariant 6 (`:as_of` & txtime history):** `:as_of` scans `orig_table` directly; current-belief snapshots see atomic base + `PENDING` state.

### Required Acceptance Tests
1. **Manifest compatibility:** Deserialize legacy 14-field and 15-field positional MessagePack arrays and struct maps -> `deferred_maintenance == false, pending_cap == 0`; reject `deferred_maintenance: true` on v1 or with `pending_cap == 0` / `> 4096`.
2. **Lifecycle & edge cases (plain + txtime):**
   - Insert into an empty index (0 graph rows, all in `PENDING`) -> search returns exact top-k.
   - Delete **every** graph vertex while new live rows sit in `PENDING` -> search bypasses all 3 early-return sites and returns the pending rows cleanly (no panic, no empty result).
   - Replace vector before drain; replace vector of a graph-resident row (verify old vector is suppressed and new vector is returned with zero duplicates).
   - Delete/retract before drain; delete/retract a graph-resident row, including **deleting the entry point** and **deleting two adjacent neighbours before drain** -> search succeeds without panic or `ensure_raw_keys` error and omits deleted rows; subsequent cap-fallback insert (including `extend_candidates: true` and neighbour shrink!) and drain succeed cleanly and pass `verify_hnsw_index_v2`.
   - Multi-vector list fields: reorder, shorten (verify dropped sub-indices are suppressed on read and cleaned on drain), and empty a list.
   - Partial index (`index_filter`): row enters filter, row leaves filter before drain, row leaves filter after drain, `:rm` of a non-matching row consumes zero pending slots, query-time `filter:` combined with partial index + `hnsw_filtered_exact` fallback.
   - Same-key multiple mutations within one statement and across statements in one uncommitted multi-statement transaction (in-tx read-your-writes).
3. **Time travel (`:as_of`):** On a txtime relation with `deferred_maintenance: true`, commit `v1` at `t1`, replace with `v2` at `t2`, retract at `t3`, with drain both **disabled** and **triggered between `t2` and `t3`**: verify `:as_of(t1)` returns `v1`, `:as_of(t2)` returns `v2`, `:as_of(t3)` returns empty, and current-belief returns empty.
4. **Cap enforcement & fallback:** Set `pending_cap = 8`, disable automatic upkeep, insert 25 rows (including concurrent writers + deliberate transaction aborts + cap-fallback inserts/deletes while `PENDING` contains deletes!) -> verify `PENDING` count never exceeds 8, all live rows are searchable with 100% self-recall, and `drain_hnsw_pending` folds the remaining rows to 0 pending + passes `verify_hnsw_index_v2`.
5. **Concurrency:**
   - Plain relation: 4 writer threads inserting/replacing/deleting overlapping keys while `maintain_hnsw_pending` and manual `drain_hnsw_pending` run concurrently -> zero corruption, zero lost updates, `approx_pending` never drifts below on-disk count, `verify_hnsw_index_v2` passes after quiescence.
   - TxTime relation: 3 concurrent committers + concurrent drain under `tt_commit_queue` -> `tt_commit_lock` -> zero lost updates, zero stale presearch corruption, `verify_hnsw_index_v2` passes.
6. **Crash, shadow build & `::reindex`:**
   - Simulated rollback/error injected mid-deferred-write and mid-drain (`hnsw_mutations_incomplete`) -> commit refused, database remains consistent.
   - Reopen RocksDB with non-empty `PENDING` -> serialized lazy `approx_pending` seed matches on-disk count, searches find all pending rows immediately, drain folds them cleanly.
   - Online shadow txtime HNSW create with `deferred_maintenance: true` -> publishes with 0 pending rows; subsequent live writes defer cleanly.
   - `::reindex` on an index with active `PENDING` rows -> clears `PENDING`, builds full v2 graph, preserves `deferred_maintenance` and `pending_cap`, decrements `approx_pending` by `cleared_pending_count`.
7. **Oracle parity & benchmark gate:** Compare recall@10 (`ef` ∈ {16, 32, 64, 128}), zero bottom-layer orphans, and 100% self-recall against synchronous v2 on plain and txtime relations at 384d and 1,536d; run the four-part mixed-phase gate (§6.2).

---

## 9. Open Decisions for the Owner

1. **Default `pending_cap`:** Proposed `512` (exact-scan overhead ~0.31 ms at 384d, ~0.87 ms at 1,536d; automatic drain fires on ~0.39% of single-row scripts, staying outside p99). Alternative: `256` (half the read overhead, but automatic drain fires on ~0.78% of scripts) or `1024`.
2. **Create-time only vs online toggle (`::hnsw alter`):** W4 specifies `deferred_maintenance` and `pending_cap` at `::hnsw create` time only (preserved across `::reindex`). Should toggling `deferred_maintenance` on an existing v2 index without rebuilding be deferred to a follow-up (recommended to keep W4 lean) or included in W4?
3. **Inline vectors in `PENDING` vs base-row `MultiGet`:** This spec stores inline vectors in `PENDING` (1.56 KiB at 384d / 6.17 KiB at 1,536d per pending row) so reads pay 1 sequential scan (~0.3–0.9 ms) instead of up to 512 random `orig_table` `MultiGet` probes (2.5–7.5 ms on a 400k cold-cache store), and drain needs zero `orig_table` reads for `Upsert` keys. Trade-off: 2× WAL/memtable write volume for vector bytes while pending. Confirm inline storage is preferred.
4. **Automatic drain budget per script (`drain_trigger` vs single sub-batch):** Proposed draining up to `drain_trigger` (`pending_cap / 2 = 256`) rows in 64-row sub-batches when triggered so automatic drain hits < 0.4% of single-row scripts (outside p99), while still allowing hosts like `mindgraph-cloud` to disable automatic upkeep (`set_hnsw_deferred_upkeep(false)`) and call `drain_hnsw_pending` on a dedicated schedule. Confirm this default or prefer draining only 1 sub-batch (64 rows) per triggered script for a lower worst-case single-script spike (p99.9).

---

## Status Log

- **2026-12-02, DRAFT v1 (`5facbb6a`):** Initial Pass 1 grounding against `mnestic` `origin/main` `18a57b3a` and Pass 2 draft.
- **2026-12-02, Pass 3 adversarial review & DRAFT v2:** Folded all 10 findings (4 Blockers, 3 Majors, 3 Minors):
  - *Blockers folded:* (1) End-to-end suppressed-aware `hnsw_put_vector_v2` / `extend_candidates` / `hnsw_shrink_neighbour_v2` / cap-fallback `hnsw_remove_except_v2`; (2) Serialized lazy init + strictly relative-delta `approx_pending` updates (never absolute `store`); (3) Panic-free `hnsw_search_level_v2` on suppressed entry points (`seed_suppressed`, no `.peek().unwrap()`, upper-layer carry-down) + bypass all 3 `hnsw_knn` early returns when `!pending_candidates.is_empty()`; (4) `verify_hnsw_index_v2` scans `PENDING` first, skips `diverse_prefix` on pending-touched edges, asserts exact non-pending `OUT(0)` set equality, and verifies inline pending vectors against `orig`.
  - *Majors folded:* (5) Unconditional `prewarm_tt_hnsw_outside_lock` skip for deferred indexes; (6) TxTime drain acquires `tt_commit_queue` -> `tt_commit_lock`, opens `transact_write()` under lock, drops `tx` before unlocking, calls `invalidate_all()` only after commit; (7) Explicit sync-only entrypoints (`force_sync: true`) for shadow builds, off-lock catchup, cap-fallback, and drain.
  - *Minors folded:* (8) Verified `v2_ops.rs` / `repair.rs` / `verify.rs` citations and removed nonexistent `get_current_raw` (drain uses inline vectors directly); (9) `Delete`-first ordering across sub-batches; (10) Partial-index `index_filter` check on plain `:rm`.
