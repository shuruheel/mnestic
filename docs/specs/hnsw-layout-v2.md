# HNSW Graph Layout v2 (Packed Vertex Adjacency)

**Status:** DRAFT v2, 2026-12-01 (Pass 1 grounding, Pass 2 draft, Pass 3 adversarial review: 2 blockers, 4 majors, 4 minors — all folded; pending Pass 3 re-verification). Not approved — specs never self-approve.
**Tracks:** Mnestic W3 / D5 (`docs/plans/mnestic-write-path.md` §Decisions D5, §Targets, §Invariants, §Acceptance tests).
**Grounding commit:** `mnestic` `main` `cf26dce09854c374709ccd2b205ae605b9d27c6c` (`cf26dce0`). All `file:line` citations below are verified against this SHA.

---

## 1. Problem & Grounding

Today (`layout_version = 1`), an HNSW index stores one KV row per directed edge, one self-loop row per `(layer, vertex)`, one entry-point canary row, and keeps pruned edges indefinitely as `ignore_link = true` tombstone rows so reverse adjacency remains discoverable:

| Mechanism (v1) | Verified source (`cf26dce0`) | Cost / consequence |
|---|---|---|
| Index schema: keys `(layer, fr..., fr__field, fr__sub_idx, to..., to__field, to__sub_idx)`, values `(dist, hash, ignore_link)` | `cozo-core/src/runtime/relation.rs:1817-1886` | Every directed edge is a separate KV row with a 42-byte MessagePack value (`hnsw.rs:3061-3086`). |
| Manifest: 14 fields ending with `keep_pruned_connections: bool`, serialized inside `RelationHandle::hnsw_indices` | `cozo-core/src/runtime/hnsw.rs:34-49`, `relation.rs:87-88`, `:1889-1904`, `:1980` | No layout version field today; persisted-struct rule requires any new field to be trailing with `#[serde(default)]` (`relation.rs:100-106`). |
| Entry-point discovery: `scan_bounded_prefix(&[], &[i64::MIN], &[0/1]).next()` | `cozo-core/src/runtime/hnsw.rs:1078-1086`, `:2671-2679` | Works in 1 seek because `layer <= 0` sorts most-negative (topmost) first. |
| Neighbour reads: prefix scan on `(layer, src...)`, stepping over `ignore_link = true` rows and decoding each destination key | `cozo-core/src/runtime/hnsw.rs:1783-1880`, `:3094-3116` | W0 RocksDB plain insert: 102.9–111.7 `store.seek` (362–550 µs), 2,743–3,061 `store.step` (888–960 µs, 15–17% ignored rows), 1,192–1,212 key decodes (118–121 µs). |
| Back-link & shrink: put edge rows, point-get neighbour self-row, scan all neighbour edges on shrink, demote pruned edges to `ignore_link = true`, unconditionally rewrite self-row | `cozo-core/src/runtime/hnsw.rs:1202-1316`, `:1357-1635` | Self-row is the per-vertex conflict key on plain relations (`hnsw.rs:1311`); pruned edges never leave the store, inflating future scans. |
| Path-preserving shrink, bidirectional witness search & orphan guard: scan `v`'s rows (active + ignored) and point-get every opposite edge `(u, v)` to test liveness | `cozo-core/src/runtime/hnsw/repair.rs:187-552`, `:656-676`, `:714-900`, `:1078-1180`, `:1310-1398` | 22–26% of plain insert (1,018–1,353 µs/row) and 15–20% under `tt_commit_lock`; 78.8–104.6 `store.get` calls/row (186–299 µs/row). |
| Stale sub-vector scan on put: prefix scan `(0, tuple_key...)` across all rows of the vertex | `cozo-core/src/runtime/hnsw.rs:2396-2451` | Steps over all ~18.6 edge rows on replace (`w0_attribution_2026-12-01.log:74`) just to discover `(field, sub_idx)`. |
| Bulk build & SST ingest: `FlatHnswBuilder` builds in flat RAM, `hnsw_build_index` / `hnsw_serialise_graph_sorted` emits self + live + dead rows + canary | `cozo-core/src/runtime/hnsw_build.rs:110-136`, `:321-337`, `hnsw.rs:2052-2293`, `db.rs:3507-3609`, `txtime_build.rs:572-582` | Emits millions of edge rows + reconstructed dead tombstones for SST ingest. |
| Incomplete-mutation guard & commit funnel | `cozo-core/src/runtime/transact.rs:65`, `:346-348`, `hnsw.rs:1983-1999`, `:2027-2042`, `:2377-2392`, `repair.rs:563-596` | Non-zero `hnsw_mutations_incomplete` blocks commit; abort rolls back base + index atomically. |
| Transaction-time presearch & commit lock | `cozo-core/src/runtime/transact.rs:460-534`, `txtime_index.rs:104-122`, `:459-659`, `:661-840`, `rocks.rs:547-563` | Presearch runs on read snapshot outside `tt_commit_lock`; `put_externally_serialized` clears begin snapshot inside the lock. |
| `:as_of` vector search | `cozo-core/src/runtime/hnsw.rs:2652-2669` | Exact scan over `base_handle.skip_scan_all(self, as_of_tt)`; never reads `idx_handle`. |

**Goal of W3 (D5):** Replace per-edge rows, ignored tombstones, and the separate self-row with **one packed value per `(layer, vertex)`** plus **exact reverse edge rows**, eliminating iterator seeks/steps on search and shrink, eliminating ignored tombstones, eliminating reverse-edge liveness point-gets in path proofs, and cutting graph storage footprint 3–4× while preserving every transactional, repair, concurrency, and backward-compatibility invariant.

---

## 2. Design Decisions

### 2.1 Reverse-Adjacency Decision: Exact Reverse Edge Rows (Option R2) vs Packed Reverse List (Option R1)

In-links must remain enumerable on every layer for removal repair (`hnsw_repair_before_remove_with_pre`), 2-hop fast path (`hnsw_preserve_pruned_paths`, `repair.rs:232-253`), bidirectional witness search (`hnsw_pruning_witness`, `repair.rs:413-454`), and orphan guards (`has_other_live_in`, `repair.rs:764-786`).

| Dimension | Option R1: Packed reverse list per `(layer, vertex)` | Option R2 (Chosen): Separate exact reverse edge rows (`REV`) beside packed out-list (`OUT`) |
|---|---|---|
| **Writes per layer-0 insert (`m=16`, ~2.5 shrinks)** | 1 put for `REV(x)` + 16 RMW (`get` + decode + append + encode + `put`) for `REV(n_i)` + 2.5 RMW for `REV(v_drop)` = **+18.5 `get`s, +19.5 `put`s** (~85–110 µs/row on W0 RocksDB). | 16 blind `put(REV(n_i, x), &[])` + 16 blind `put(REV(x, n_i), &[])` + 2.5 blind `del(REV(v_drop, n_i))` = **0 extra `get`s, +34.5 tiny 0-byte blind ops** (~30–40 µs/row net over v1's 33 puts). |
| **Hub in-degree scaling** | **O(in_degree) RMW** per link. Out-degree is capped at `m_max0`, but in-degree in HNSW is unbounded (up to `MAX_ADJACENCY_ROWS = 4096`, `repair.rs:9`). Every link to a 500-in-degree hub reads/rewrites a ~15 KiB blob. | **O(1)** per link (one blind key-only `put`/`del`), independent of hub in-degree. |
| **Plain-relation conflict keys & deadlocks** | Introduces a **second mutable conflict key per vertex**. Shrinking `n_i -> v_drop` locks `REV(v_drop)` after `OUT(n_i)`, creating false conflicts with writers touching `v_drop` and AB-BA deadlock cycles between `OUT` and `REV`. | **Zero extra conflict keys, zero deadlock cycles.** Proof: `REV(layer, dst, src)` is mutated *exclusively* by the transaction modifying `OUT(layer, src)`. Two writers linking `x1 -> H` and `x2 -> H` write disjoint keys `REV(H, x1)` and `REV(H, x2)`. |
| **Witness search & 2-hop proof cost** | 1 point `get` per backward expansion; exact predecessors (0 liveness point-gets). | 1 prefix scan of `REV(layer, v)` per backward expansion (~16 tiny 0-byte rows, 0 ignored tombstones); **0 liveness point-gets** because `REV(layer, dst, src)` exists iff `dst ∈ OUT(layer, src)`. |
| **Orphan guard (`has_other_live_in`)** | 1 point `get` + decode whole hub reverse list. | Prefix scan of `REV(layer, y)` stopping after **at most 2 rows** (1 seek + 1–2 steps, 0 point-gets). |
| **TxTime `fast_drop` witness check** | 1 point `get` + decode `REV(dropped_v)` or `OUT(witness_u)`. | 1 point `idx_exists(REV(layer, dropped_v, witness_u))` — zero value decode. |

**Decision:** **Option R2 — separate exact reverse edge rows (`REV`) beside the packed out-list (`OUT`).**
Because `REV(layer, dst, src)` is maintained as an exact 1-to-1 mirror of `dst ∈ OUT(layer, src)` (deleted on prune/remove rather than tombstoned), Option R2 eliminates all ignored rows, eliminates all reverse-liveness point-gets in `repair.rs`, costs O(1) on high-in-degree hubs, and adds zero conflict keys or deadlock edges.

### 2.2 Integer Vertex IDs Decision: Keep Native Encoded Keys

Evaluated against W0's counters (`w0_attribution_2026-12-01.log`):
- `hnsw.adj_decode_ns` is **118 µs/row** at 384d (3.0%) and **121 µs/row** at 1,536d (2.0%).
- Assigning integer vertex IDs (`u32`/`u64`) would require:
  1. A durable monotonic ID allocator — a **single global write-write conflict key** serializing all concurrent plain-relation writers (or a non-transactional allocator with crash-recovery HWM and abort-gap management).
  2. Two persisted mapping tables (`key_to_id` and `id_to_key`). During search, every unvisited neighbour (~517/insert in W0) needs its base-relation key to fetch its vector (`ensure_keys`). Without an in-RAM resident `id_to_key` map, that adds **517 extra KV lookups per insert (+400–600 µs/row)** — more than 3× the 118–121 µs it tries to save.
- Keeping **native memcmp-encoded `CompoundKey` bytes** inside the packed `OUT` value:
  - Adds **zero** mapping lookups and **zero** allocator conflict keys.
  - Allows `hnsw_search_level` to track `visited` directly on raw encoded `CompoundKey` bytes and construct base-relation `get_current_batch` keys by slicing `key_bytes[..tuple_key_len]` and prepending `orig_table.id` — avoiding `DataValue` decode/re-encode on the search hot path and cutting `hnsw.adj_decode_ns` by >80% (to ~15–20 µs/row).
  - Keeps a 32-neighbour layer-0 `OUT` value at ~936 bytes (integer key) to ~1,256 bytes (UUID key), well inside a single 4 KiB RocksDB block.

**Decision:** **Keep native vertex keys (in raw memcmp-encoded byte form)** in Layout v2. Integer vertex IDs remain deferred to the backlog item *"Resident topology with a shared, weighted vector cache"* (`mnestic-write-path.md` §Evidence-gated backlog), which only activates if block-cache misses dominate 400k upserts after D5.

---

## 3. Packed On-Disk Layout v2

All keys inside `idx_table` begin with the 8-byte big-endian `RelationId` (`idx_table.id.0.to_be_bytes()`, `tuple.rs:32-33`), preserving `clear_index_relation` (`reindex.rs:86-106`), `del_range_from_persisted` (`db.rs:3590`), and `SortedKvArena` SST ingest (`hnsw.rs:2196-2293`).

### 3.1 Key Space & Encoding Rule

Following the 8-byte `RelationId`, the first memcmp-encoded `DataValue::Num(Int(_))` partitions the index relation into three strictly ordered disjoint subspaces:

| Record Kind | Key Layout (after 8-byte `RelationId`) | Sort Domain | Value |
|---|---|---|---|
| **Vertex (`OUT`)** | `[encode(layer: i64, <= 0)] [encode(tuple_key...)] [encode(field: i64)] [encode(sub_idx: i64)]` | `layer ∈ [i64::MIN, 0]` | Packed binary vertex record (§3.2) |
| **Canary** | `[encode(1i64)]` | `1` (strictly after all `OUT`) | Packed binary canary record (§3.3) |
| **Reverse Edge (`REV`)** | `[encode(2i64)] [encode(layer: i64, <= 0)] [encode(dst_key...)] [encode(dst_field: i64)] [encode(dst_sub_idx: i64)] [encode(src_key...)] [encode(src_field: i64)] [encode(src_sub_idx: i64)]` | `2` (strictly after `OUT` and Canary) | Empty `&[]` (0 bytes; same convention as B-tree secondary indexes at `txtime_index.rs:704`) |

**Mandatory key-encoding rule (never use `encode_key_for_store` for v2):**
`idx_handle.metadata.keys.len()` is `2 * key_len + 5` (`relation.rs:1817-1849`). Calling `idx_handle.encode_key_for_store` (`relation.rs:298-318`) fails with `StoredRelArityMismatch` on shorter v2 keys (`OUT`: `key_len + 3`, Canary: `1`) and **silently truncates** `REV` keys (`2 * key_len + 6`, dropping `src_sub_idx` at `relation.rs:314`). All v2 key builders MUST encode directly using `idx_handle.id.0.to_be_bytes()` followed by `MemCmpEncoder::encode_datavalue` (or raw pre-encoded `CompoundKey` slices). Likewise, `hnsw_serialise_graph_sorted` (`hnsw.rs:2196-2200`) MUST accept `manifest: &HnswIndexManifest` so it dispatches cleanly between v1 and v2 serialization.

Properties of this key ordering:
1. **Entry-point discovery:** A raw range scan over `[RelId, encode(i64::MIN)]..[RelId, encode(1i64))` taking the first entry finds the topmost layer (`bottom_level <= 0`) and entry-point `CompoundKey` in **1 seek**, never touching Canary or `REV` rows. Because v2 values are raw binary (not MessagePack), v2 entry-point discovery MUST use `StoreTx::range_visit` (not `RelationHandle::scan_bounded_prefix`, which calls `try_decode_val_only`).
2. **Stale sub-vector scan (`hnsw_remove_except`):** A raw prefix scan on `[RelId, encode(0i64), encode(tuple_key...)]` visits **only** the `OUT` vertex records for that base row (1 row for single-vector columns, `K` rows for `K`-element list columns), never stepping over edges or `REV` rows.
3. **Predecessor scan:** A raw prefix scan on `[RelId, encode(2i64), encode(layer), encode(dst_compound_key)]` yields all exact active predecessors `src` of `dst` on `layer`. The trailing suffix after the prefix is the exact memcmp-encoded `src` `CompoundKey` (`key_len + 2` values), decodable with `decode_edge_destination` (`hnsw.rs:3094-3116`).
4. **Existence check:** `idx_exists(REV(layer, dst, src))` tests whether `src -> dst` is active in a single point lookup.

### 3.2 Packed Vertex Value (`OUT`) Binary Encoding

All multi-byte integers and IEEE 754 `f64` values are **little-endian**:

```text
Offset  Size    Field            Description
------  ------  ---------------  ----------------------------------------------------------
0       1       version          Must be 0x02 (layout v2 vertex record).
1       1       flags            Bit 0 (0x01): diverse_prefix_valid.
                                 Bits 1..7: reserved, must be 0.
2       2       degree           u16: number of active out-neighbours N (0 <= N <= m_max0).
4       2       diverse_prefix   u16: length K (0 <= K <= N); must be 0 when flags & 0x01 == 0.
6       2       reserved         u16: must be 0.
8       32      vec_hash         SHA-256 of the vertex's vector (Vector::get_hash(), value.rs:345).
40      var     entries[0..N]    N neighbour entries, sorted ascending by (OrderedFloat(dist), key_bytes).
```

Each entry `entries[i]` has layout:

```text
Offset  Size            Field          Description
------  --------------  -------------  ----------------------------------------------------
+0      8               dist           IEEE 754 f64 (LE): stored distance from vertex to neighbour i.
+8      2               tuple_key_len  u16 (LE): byte length of memcmp-encoded base tuple_key.
+10     2               total_key_len  u16 (LE): byte length of memcmp-encoded CompoundKey
                                       (tuple_key || field || sub_idx); must satisfy tuple_key_len < total_key_len.
+12     total_key_len   key_bytes      Raw memcmp-encoded CompoundKey (no RelationId, no layer).
```

**Checked encode bounds:**
The encoder MUST use `u16::try_from(...)` for `degree`, `diverse_prefix`, `tuple_key_len`, and `total_key_len`, returning an explicit error (`bail!("HNSW v2 encoded key length {} exceeds u16::MAX", len)`) rather than truncating via `as u16`.

**Strict decode validation (fail-loud corruption contract):**
On every read, the decoder MUST verify:
- `buf.len() >= 40`, `buf[0] == 0x02`, `buf[1] & !0x01 == 0`, `reserved == 0`.
- `diverse_prefix <= degree`, and if `flags & 0x01 == 0`, `diverse_prefix == 0`.
- Every entry fits within `buf`, `tuple_key_len < total_key_len`, and `cursor == buf.len()` after `degree` entries.
- Any failure returns a corruption error (`miette!("corrupt HNSW v2 vertex record: ...")`), never silently truncating or panicking.

**Zero-decode search hot path:**
- `key_bytes` is directly usable as the key in `visited: FxHashSet<SmallKey>` (avoiding `DataValue` decoding for already-visited neighbours).
- For an unvisited neighbour, its base-relation lookup key is `[orig_table.id.0.to_be_bytes(), key_bytes[..tuple_key_len]]` (for plain `get_batch`) or `(lower, lower || DataValue::Bot)` (for txtime `get_current_batch`, `relation.rs:623-633`).
- Its `(field, sub_idx)` for `VectorCache::insert_from_tuple` (`hnsw.rs:553-574`) is decoded from the tiny tail `key_bytes[tuple_key_len..total_key_len]` (2 integers).
- Its next-hop `OUT` key on `layer` is `[idx_table.id.0.to_be_bytes(), encode(layer), key_bytes]`.

### 3.3 Entry-Point Canary Value Encoding

Key: `[RelId(8B)] [encode(1i64)]`.
Value:

```text
Offset  Size  Field         Description
------  ----  ------------  ----------------------------------------------------
0       1     version       Must be 0x02 (layout v2 canary record).
1       8     top_level     i64 (LE): topmost non-empty layer (<= 0).
9       var   ep_key_bytes  Raw memcmp-encoded CompoundKey of the entry point.
```

Written whenever a new vertex becomes the topmost entry point (`target_level < bottom_level`, `hnsw.rs:1118-1130`), on first insert (`hnsw.rs:1342-1352`), and on bulk build (`hnsw.rs:2155-2181`). On removal (§3.5), the canary is refreshed (by scanning `[RelId, encode(i64::MIN)]..[RelId, encode(1i64))` `.next()`) whenever `encountered_singletons` (`out.is_empty() && rev.is_empty()`) is true **or** the removed vertex's encoded key equals the canary's `ep_key_bytes` (deleting the canary if the index is now empty). This guarantees `canary.top_level` and `canary.ep_key_bytes` always reference a live vertex on the actual topmost layer.

### 3.4 `diverse_prefix` Semantics & Path-Preserving Shrink Invariant

- **Definition:** When `flags & 0x01 == 1`, entries `entries[0..diverse_prefix]` in the distance-sorted `OUT` list are guaranteed to have passed the plain HNSW diversity test (`hnsw_select_neighbours_heuristic`, `hnsw.rs:1691-1711`, breaking equal-distance ties deterministically by ascending `key_bytes` to match `OUT` sort order) against all strictly earlier entries in `0..diverse_prefix`, with no non-diverse (`keep_pruned_connections`) entry appearing before index `diverse_prefix`.
- **When the shortcut may be used:** During `hnsw_shrink_neighbour` when **all** of the following hold:
  1. `!manifest.extend_candidates` (when `extend_candidates == true`, `hnsw_select_neighbours_heuristic` at `hnsw.rs:1668-1680` adds neighbours-of-neighbours that may sort closer than `entries[0..min(p, diverse_prefix)]`, making the prefix shortcut unsound);
  2. adding a single back-link `x` (at distance `d_x`) into a full vertex `v` (`degree == cap`);
  3. `flags & 0x01 == 1` and `diverse_prefix > 0`.
  Let `p` be the sorted insertion index of `(OrderedFloat(d_x), key_x)` in `entries[0..degree]`. Entries `0..min(p, diverse_prefix)` are already mutually diverse and closer than `x`; the heuristic loop seeds `selected` with those entries directly without recomputing their pairwise distances, and runs the exact diversity check from `min(p, diverse_prefix)` onward (including `x`).
- **Hard invariant — NEVER bypasses path-preserving shrink:**
  The shortcut computes **only** the preferred heuristic set (`heuristic`, `hnsw.rs:1508-1518`). `hnsw_preserve_pruned_paths` (`hnsw.rs:1521-1530`) **always runs** on `(candidates, heuristic, cap, Some(inserted))`.
- **Exact maintenance rules on every mutation:**
  - **Shrinking insert (`degree == cap`):** If the final kept set returned by `hnsw_preserve_pruned_paths` equals `heuristic` (no path-preservation override), write `flags = 0x01` and set `diverse_prefix` to the length of the longest contiguous prefix of the distance-sorted kept list whose entries passed the diversity test (clearing `flags = 0x00` if 0). If path preservation overrode `heuristic`, or an orphan guard modified the list, write `flags = 0x00, diverse_prefix = 0`.
  - **Non-shrinking back-link append (`degree < cap`):** Inserting `(d_x, key_x)` at sorted index `p` without running the heuristic clamps `diverse_prefix = diverse_prefix.min(p)` (clearing `flags = 0x00` if the clamped value is 0).
  - **Edge removal (without bypass addition):** Removing the entry at sorted index `q` decrements `diverse_prefix -= 1` if `flags & 0x01 == 1 && q < diverse_prefix` (clearing `flags = 0x00` if 0), and leaves `diverse_prefix` unchanged if `q >= diverse_prefix`.
  - **Removal bypass repair / reconnection:** Adding any bypass edge to `OUT(layer, u)` clears `flags = 0x00, diverse_prefix = 0`.
  - **Bulk build (`FlatHnswBuilder`, `hnsw_build.rs:321-337`):** Because `FlatHnswBuilder` appends non-shrinking back-links without running the heuristic and `FlatHnswGraph` (`hnsw_build.rs:110-118`) drops the vector slab before serialization, bulk build emits `flags = 0x00, diverse_prefix = 0` (sound, zero extra build cost; populated lazily on first incremental shrink).

### 3.5 Removal & Repair Protocol (v2)

Unlike v1 (where `node`'s prefix held both active out-edges and ignored reverse rows), v2 stores outgoing edges in `OUT(layer, node)` and incoming edges in `REV(layer, node, *)`. An asymmetric incoming edge `u -> node` (where `node -> u` was previously pruned) exists **only** in `REV(layer, node, u)`. Furthermore, v1's two-phase removal (`hnsw_repair_before_remove_with_pre` writing bypasses before `hnsw_remove_vec` unlinks `node`) temporarily sets a predecessor's degree to `cap + 1` (`repair.rs:1386-1391`), which violates v2's `degree <= cap` invariant (§3.2).

v2 therefore fuses repair and unlink into one per-layer pass for `node` (iterating `layer = 0, -1, -2, ...` while `OUT(layer, node)` exists):

1. **Collect incident sets:**
   - Point-get `OUT(layer, node)` → outgoing set `O`.
   - Prefix-scan `REV(layer, node)` → exact active incoming set `I`.
   - `incident = O ∪ I` (sorted ascending by `key_bytes`).
2. **Compute bypass plan (read-only, all limits checked before any write):**
   - Run path-preserving removal repair over `(O, I)` using `OUT` point gets (forward) and `REV` prefix scans (backward), producing `added_edges: Vec<(u, v, dist)>` with `u ∈ I, v ∈ O`, where every `u`'s post-unlink degree `deg(u) - 1 + added_for(u) <= cap`.
   - On `RepairLimit`, emit `hnsw.repair_fallback` and compute the 0.19.1/0.19.2 bounded fallback reconnection (at most 1 replacement edge `u -> v` per `u ∈ I`, preserving `deg(u) <= cap` and orphan guards).
   - Non-limit errors (corruption, I/O) abort immediately before any write (`hnsw_mutations_incomplete` remains non-zero).
3. **Fused predecessor update in canonical ascending key order:**
   - Group `added_edges` by source `u ∈ I`.
   - For each `u ∈ I` in **ascending encoded `key_bytes` order**:
     - Point-get `OUT(layer, u)`. Verify `node ∈ OUT(layer, u)` (else fail as `"corrupt HNSW v2 index: missing forward edge for REV"`).
     - Remove `node` from `OUT(layer, u)` and insert all bypasses `(dist, v)` for `u` (skipping any `v` already in `OUT(layer, u)`), keeping entries sorted by `(OrderedFloat(dist), key_bytes)`.
     - Assert `new_degree <= cap` (no temporary `cap + 1` state is ever written).
     - Update `diverse_prefix` per §3.4 (`flags = 0x00, diverse_prefix = 0` if any bypass added; else decrement if removed index `< diverse_prefix`).
     - Write updated `OUT(layer, u)` in **one single `idx_put`**.
     - Delete `REV(layer, node, u)` and put `REV(layer, v, u)` (empty `&[]`) for each newly added bypass `u -> v`.
4. **Unlink outgoing edges & delete vertex:**
   - For each `w ∈ O`: delete `REV(layer, w, node)`.
   - Delete `OUT(layer, node)`.
5. **Canary check:**
   - Track `encountered_singletons |= O.is_empty() && I.is_empty()`. After the layer loop, if `encountered_singletons` or `node`'s encoded key matched `canary.ep_key_bytes`, refresh or delete the Canary (§3.3).

---

## 4. Storage & Backward Compatibility

### 4.1 Manifest Versioning (Persisted-Struct Rule)

Add a **trailing** field to `HnswIndexManifest` (`cozo-core/src/runtime/hnsw.rs:34-49`), strictly after `keep_pruned_connections: bool`:

```rust
pub(crate) const HNSW_LAYOUT_V1: u8 = 1;
pub(crate) const HNSW_LAYOUT_V2: u8 = 2;

fn default_hnsw_layout_v1() -> u8 {
    HNSW_LAYOUT_V1
}

#[derive(Debug, Clone, PartialEq, serde_derive::Serialize, serde_derive::Deserialize)]
pub(crate) struct HnswIndexManifest {
    // ... existing 14 fields unchanged, in exact order ...
    pub(crate) keep_pruned_connections: bool,
    /// On-disk graph layout version (1 = per-edge rows, 2 = packed vertex + exact REV rows).
    ///
    /// MUST stay the LAST field: legacy pre-`with_struct_map` catalogs serialize
    /// structs as positional MessagePack arrays, where `#[serde(default)]` only
    /// rescues a missing trailing element (see `RelationHandle::tt_gc_floor`,
    /// `relation.rs:100-106`).
    #[serde(default = "default_hnsw_layout_v1")]
    pub(crate) layout_version: u8,
}
```

Rules:
- Legacy 14-field manifests (positional array or 14-key struct map) deserialize with `layout_version = 1`.
- `layout_version == 0` is treated identically to `1` (defensive against zero-initialized structs); `layout_version == 2` selects v2; any `layout_version > 2` fails loudly with `bail!("unsupported HNSW layout version {}; upgrade mnestic", manifest.layout_version)` on read, write, and reindex.
- `::indices` (`cozo-core/src/runtime/db.rs:5048-5067`) adds `"layout_version": manifest.layout_version` to the JSON metadata object for HNSW indexes.

### 4.2 Indefinite v1 Coexistence & Explicit Migration

- **Zero auto-rebuild on open:** Opening a database with v1 indexes leaves them on v1. Every v1 index remains readable, writable, repairable, and verifiable indefinitely.
- **Dispatch:** All HNSW operations dispatch on `manifest.is_layout_v2()` (`manifest.layout_version == HNSW_LAYOUT_V2`):
  - Search: `hnsw_knn`, `hnsw_search_level`
  - Incremental write: `hnsw_put_vector`, `hnsw_put_fresh_at_levels`, `hnsw_shrink_neighbour`
  - Removal & repair: `hnsw_remove_except`, `hnsw_remove_vec`, fused v2 removal/repair (§3.5), `hnsw_preserve_pruned_paths`, `hnsw_pruning_witness`, `has_other_live_in`, `hnsw_protect_sole_in_edges`, `hnsw_restore_in_link`
  - Transaction-time presearch: `hnsw_presearch_and_warm`, `hnsw_find_fast_drop`, `hnsw_precompute_remove_layer`
  - Bulk build & SST ingest: `hnsw_build_index`, `hnsw_serialise_graph_sorted` (updated to take `manifest`)
- **Creation (`::hnsw create`):** New indexes use `HNSW_LAYOUT_V2` when the v2 rollout option is enabled (default v1 during initial rollout; flipped to v2 after the W3 benchmark gate passes). `prepare_hnsw_index` (`relation.rs:1889-1904`) sets `manifest.layout_version` accordingly.
- **Explicit upgrade (`::reindex <relation>`):**
  - **Plain relations** (`cozo-core/src/runtime/reindex.rs:111-199`): Today `reindex_relation` loops `update_in_hnsw` row-by-row (`reindex.rs:166-176`) and does not persist `RelationHandle` metadata. To upgrade v1 → v2 atomically within the existing single write transaction (holding the relation's exclusive write lock), `reindex_relation` clears the index relation (`clear_index_relation`), sets `manifest.layout_version = HNSW_LAYOUT_V2`, persists the updated `RelationHandle` metadata into `RelationId::SYSTEM` via `with_struct_map()`, and builds the v2 graph via `hnsw_build_index` with `idx_handle.is_temp = false` (writing final v2 `OUT`/`REV`/Canary rows directly into `store_tx` — never via non-transactional `ingest_sorted`). A crash or error mid-reindex rolls back the cleared rows, the new rows, and the manifest version change atomically.
  - **Transaction-time relations** (`cozo-core/src/runtime/txtime_build.rs:156-217`, `:572-582`): `prepare_tt_index_build` for `SysOp::Reindex` already reserves a detached `RelationId` generation for each HNSW index. Setting `manifest.layout_version = HNSW_LAYOUT_V2` on the detached generation builds the v2 graph off-lock via `FlatHnswBuilder` + `hnsw_serialise_graph_sorted` + `ingest_sorted`, maintains it via v2 shadow maintenance while the attached v1 index continues serving live traffic, and atomically swaps the v2 generation into catalog metadata on publish.

### 4.3 Compatibility with Repair, Verification, `:as_of`, Partial Indexes & Multi-Vector Lists

- **Repair & orphan guards:** All bounds (`MAX_NEIGHBOURS = 256`, `MAX_ADJACENCY_ROWS = 4096`, `MAX_VECTOR_COMPONENTS = 1_048_576`, `MAX_DISTANCE_COMPONENTS = 16_777_216`, `MAX_REACH_STEPS = 1_048_576`, `MAX_WITNESS_VERTICES = 1024`, `MAX_WITNESS_ROWS = 16_384`, `repair.rs:8-15`), fallback rules, orphan guards, and `hnsw.repair_fallback` warnings apply identically to v2.
  - Budget accounting on v2: each `OUT` point read counts as 1 adjacency row (and its `degree` entries count against `steps_left`); each `REV` row stepped counts as 1 row against `MAX_ADJACENCY_ROWS` and `MAX_WITNESS_ROWS`. Because v2 eliminates reverse-liveness point-gets and ignored rows, witness searches consume ~3–4× less of `MAX_WITNESS_ROWS` for the same graph topology.
- **Verification:** The structural verifier checks both v1 and v2:
  - v2 checks: every `OUT` record decodes cleanly with `degree <= cap`, sorted `(OrderedFloat(dist), key_bytes)`, no self-edges, valid `diverse_prefix <= degree`; exact bijection `dst ∈ OUT(layer, src) ⇔ REV(layer, dst, src)` exists; Canary `top_level` matches the actual topmost non-empty layer and `canary.ep_key_bytes` exists at `canary.top_level` (or Canary absent iff index empty); zero bottom-layer orphans; every filter-passing base vector is present and reachable from the entry point.
- **`:as_of` / transaction-time history:** `hnsw_knn` (`hnsw.rs:2652-2669`) routes `tx_valid_at.is_some()` to exact base-relation skip-scan (`skip_scan_all` + `hnsw_exact_scan_rows`) without reading `idx_handle`. Completely unaffected by v2.
- **Partial indexes (`manifest.index_filter`):** Filter evaluation occurs on base rows before index mutation (`hnsw.rs:2310-2315`, `txtime_index.rs:549-565`, `:718-733`) and on exact fallback (`hnsw.rs:2872-2876`). Rows entering or leaving the filter insert/remove identically on v2.
- **Multi-vector list columns:** `CompoundKey = (tuple_key, field_idx, sub_idx)` is preserved verbatim in `OUT` and `REV` keys; list reordering or truncation removes stale `(field_idx, sub_idx)` vertices via `hnsw_remove_except`'s `[0, tuple_key...]` prefix scan.

---

## 5. Concurrency, Crash Atomicity & Cost Projection

### 5.1 Plain-Relation Concurrency (RocksDB Pessimistic `TransactionDB`)

Writers of a plain relation hold its relation lock in shared mode (`db.rs:obtain_relation_locks`), relying on RocksDB per-key locks and begin-snapshot validation (`rocks.rs:500-563`) to detect conflicting writes:

1. **Unconditional conflict-key write on every selected neighbour `n_i`:**
   - Every back-link into neighbour `n_i` reads `OUT(layer, n_i)` (batched via `multi_get` across all `n_1..n_k`) and **unconditionally writes `OUT(layer, n_i)`**, even when `n_i` shrinks and declines the link to `x` (`kept_inserted == false`, re-putting unchanged bytes — matching v1's unconditional `target_self_key_bytes` put at `hnsw.rs:1311`).
   - Why unconditional: if `T1` skipped writing `OUT(layer, n_i)` when `n_i` declined `x`, `T1` would hold no write lock on `OUT(layer, n_i)` and would not conflict with a concurrent `T2` deleting `n_i` — allowing `T1` to commit `x -> n_i` + `REV(n_i, x)` pointing to a deleted vertex. Unconditional `put(OUT(layer, n_i), ...)` guarantees both write-write conflict with concurrent deletes of `n_i` and write-write conflict with concurrent back-links into `n_i` (no lost back-links, no degree-cap overflow).
2. **Canonical key-order locking (deadlock prevention) & back-link visibility:**
   - First write `OUT(layer, x)` and all `REV(layer, n_i, x)` (so all outgoing edges from `x` are visible before any neighbour shrinks).
   - Then sort the selected neighbours `n_1..n_k` in **ascending encoded `key_bytes` order** before the back-link/shrink loop that writes `OUT(layer, n_i)` (and updates `REV(layer, x, n_i)` / deletes `REV(layer, dropped, n_i)`). Likewise, removal repair (§3.5) writes `OUT(layer, u)` in ascending encoded `key_bytes` order. Two concurrent writers touching overlapping neighbour sets acquire RocksDB per-key locks in the same global order, eliminating AB-BA lock deadlocks.
   - Visibility note: because `n_j -> x` (`j > i`) is not yet written while `n_i` shrinks (whereas all `x -> n_k` are already written), `n_i`'s path proof sees a strictly smaller (more conservative) edge set than if all back-links were pre-written; it can never accept an invalid removal or break reachability.
3. **`REV` conflict-freedom:** Every `REV(layer, dst, src)` key is written/deleted exclusively by the transaction modifying `OUT(layer, src)`. Therefore `REV` never introduces a new conflict key or lock-order cycle.
4. **Canary conflict key:** Concurrent entry-point promotions (or removal of the last vertex) both write `[RelId, 1]`, preserving v1's disconnected-graph conflict guard (`hnsw.rs:1911-1920`).

### 5.2 Transaction-Time Commit-Lock Validation

Under `tt_commit_lock` (`transact.rs:483-530`), `put_externally_serialized` clears the begin snapshot (`rocks.rs:558`) and commits are strictly serialized:

1. **Presearch outside the lock (`prewarm_tt_hnsw_outside_lock`, `txtime_index.rs:459-659`):** Runs read-only v2 search (point `idx_get` of `OUT`) and computes `PrecomputedShrink` / `PrecomputedLayerRemoval` on the pre-commit snapshot.
2. **Exact `PrecomputedShrink` validation inside `tt_commit_lock` (closes `mutated_since` hazard):**
   - In v2, back-linking into `target_key` must read `OUT(layer, target_key)` anyway (1 point `get`, or batched via `multi_get` for all selected neighbours of the row).
   - Therefore, v2 **never** needs v1's `skip_rescan` shortcut (`hnsw.rs:1378-1444`). It compares `PrecomputedShrink::expected_existing` directly against the live `OUT(layer, target_key)` just read under `tt_commit_lock`, and verifies `fast_drop`'s 2-hop witness with a single `idx_exists(REV(layer, dropped_v, witness_u))`.
   - Even if a concurrent commit modified `target_key`'s adjacency via an unrelated base row (not in `mutated_since` for `target_key`'s base key — Write-Path Plan Invariant 8), the live `OUT(layer, target_key)` check catches it deterministically and re-runs the shrink against live state.
3. **Exact `PrecomputedLayerRemoval` validation inside `tt_commit_lock` (`repair.rs:1310-1393`):**
   - Read live `OUT(layer, node)` (set `O`) and scan live `REV(layer, node)` (set `I`); verify `O ∪ I` and `I` membership match `expected_incident` / `expected_incoming`.
   - Verify every `(u, v) ∈ proof_edges` is still live via `idx_exists(REV(layer, v, u))`.
   - Verify every `(from, to, _) ∈ added_edges` is still absent via `!idx_exists(REV(layer, to, from))`.
   - Verify every `(from, delta, inc) ∈ modified_sources` against live `OUT(layer, from)` (`deg.saturating_sub(usize::from(inc)) + delta <= cap`).
   - If any check fails, discard the precomputed plan and recompute against live v2 state; then apply via the fused §3.5 removal protocol (never writing an intermediate `cap + 1` degree).
4. **Shadow (in-build) indexes:** Maintained under `tt_commit_lock` through the same layout-dispatched `hnsw_put_with_cache_and_presearch` / `hnsw_remove_with_cache_and_pre` path.

### 5.3 Atomicity with `hnsw_mutations_incomplete` & Crash Recovery

- Every v2 mutation entry point increments `self.hnsw_mutations_incomplete` before its first write and decrements it only on `Ok(_)` (`hnsw.rs:1983-1999`, `:2027-2042`, `:2377-2392`, `repair.rs:563-596`). Any error mid-mutation (I/O, corruption, lock conflict) leaves `hnsw_mutations_incomplete > 0`, causing `commit_tx` (`transact.rs:346-348`) to refuse commit until the transaction is aborted.
- All base-row writes, `OUT` writes, `REV` puts/deletes, and canary writes share the same `StoreTx` (`WriteBatch`), so a process crash at any point before `store_tx.commit()` rolls back all of them together; after commit, all are visible together (Invariant 2).
- On bulk build / txtime `::reindex`, SST ingest (`ingest_sorted`) writes the v2 keys under a newly reserved `RelationId` strictly before the catalog metadata transaction commits (`db.rs:3504-3506`, `txtime_build.rs:572-582`). A crash before metadata commit leaves only unreachable keys at an unused `RelationId`.

### 5.4 W0-Grounded Cost Projection

Baseline counters from W0 (`w0_attribution_2026-12-01.log`, 20k rows, `m=16`, `ef_construction=50`, 100-row stmts, RocksDB) and W1 (`w1_ab_2026-12-01.log`, −7% at 384d, −18% at 1,536d):

| Component (µs/row, RocksDB) | 384d plain W0 | 384d plain W1+W3 (proj.) | 1,536d plain W0 | 1,536d plain W1+W3 (proj.) | 384d txtime W0 | 384d txtime W1+W3 (proj.) | 1,536d txtime W0 | 1,536d txtime W1+W3 (proj.) |
|---|---:|---:|---:|---:|---:|---:|---:|---:|
| `store.seek_ns` (103–145 seeks → 6–10) | 362 | ~30 | 550 | ~35 | 510 | ~35 | 642 | ~40 |
| `store.step_ns` (2,743–3,910 steps → ~85) | 888 | ~25 | 960 | ~30 | 987 | ~30 | 1,174 | ~35 |
| `hnsw.adj_decode_ns` (1,192–1,273 rows → raw) | 118 | ~20 | 121 | ~20 | 124 | ~20 | 128 | ~20 |
| `store.get_ns` (79–105 gets → ~47 `OUT` + batched 16 `OUT`) | 186 | ~130 | 299 | ~160 | 220 | ~130 | 285 | ~160 |
| `store.put_ns` + `del_ns` (33 → 17 `OUT` + 34.5 0B `REV`) | 70 | ~105 | 90 | ~125 | 47 | ~75 | 56 | ~85 |
| `hnsw.vec_fetch_ns` (plain: 517 keys; txtime: 74–80 keys) | 995 | ~880 *(~240†)* | 1,552 | ~1,260 *(~415†)* | 312 | ~270 | 415 | ~340 |
| Distance kernel + selection + PQ/CPU + commit | 1,261 | ~760 | 2,582 | ~1,850 | 1,543 | ~690 | 2,956 | ~1,670 |
| **Total per inserted row** | **3,880** | **~1,950 *(~1,310†)*** | **6,154** | **~3,480 *(~2,635†)*** | **3,743** | **~1,250** | **5,657** | **~2,350** |
| **TxTime `tt_commit_lock` hold (100-row commit)** | — | — | — | — | **116 ms** | **~38–48 ms** | **156 ms** | **~52–68 ms** |

*† With optional statement-scoped `VectorCache` on plain relations (Open Decision 1). Note: `384d txtime W0` `hnsw.vec_fetch_ns` is `311.8 µs` (`w0_attribution_2026-12-01.log:128`, of which `store.multi_get_ns` is `238.0 µs` at `:135`).*

**Single-row upsert projection (reference benchmark, 384d, `ef_construction: 128`):**
- **40k rows** (`7.2 ms` today): Eliminating ~200+ iterator seeks and ~5,500+ steps across RocksDB levels projects **~2.5–3.5 ms** (vs `≤ 2 ms` target that assumed W2).
- **400k rows** (`21–24 ms` today, target `≤ 5 ms`): Packing 32 neighbours into one ~1 KiB value shrinks graph index storage ~3–4× (removing 32× per-edge keys, 42B MessagePack wrappers, and all ignored tombstones) and replaces ~260 multi-level iterator seeks + ~7,000 steps with ~120 Bloom-filtered point gets. Projected **~4–6 ms** when the packed graph fits in the block cache (or **~6–10 ms** if vector fetches still miss a 128 MiB block cache — the unmeasured D0 1 GiB block-cache rerun isolates that split).
- **Vector query leg (`hnsw_knn`):** Every expanded vertex becomes 1 point `idx_get` instead of 1 iterator seek + ~32 steps + key decode, projecting a ~1.5–2× speedup on the graph-traversal portion of queries.

---

## 6. Implementation Batches, Invariants & Acceptance Tests

### 6.1 Implementation Batches (Review Units)

1. **Batch W3.1 — Manifest & v2 Codec:**
   - Add trailing `layout_version: u8` (`#[serde(default = "default_hnsw_layout_v1")]`) to `HnswIndexManifest` (`hnsw.rs:34-49`); surface in `::indices` (`db.rs:5048-5067`).
   - New module `cozo-core/src/runtime/hnsw/layout_v2.rs`: raw `RelationId` + `MemCmpEncoder` key builders (`OUT`, Canary, `REV` — never `encode_key_for_store`), checked `u16` packed vertex encode/decode/validator, canary encode/decode, `diverse_prefix` helper, unit tests for round-trip, `u16` overflow rejection, corruption rejection, and 14-field legacy catalog deserialization.
2. **Batch W3.2 — Read Path & Bulk Build / SST Ingest:**
   - v2 entry-point discovery (`range_visit`), `hnsw_search_level` / `hnsw_knn` v2 dispatch with raw-key `visited` set and direct base-key slicing for `get_current_batch`.
   - v2 `hnsw_build_index` and `hnsw_serialise_graph_sorted` (updated signature taking `manifest: &HnswIndexManifest`, emitting `OUT`, Canary, and `REV` in sorted order for `ingest_sorted`, with `flags = 0x00, diverse_prefix = 0`).
   - Rollout option (`HNSW_LAYOUT_V2` engine option / env flag, default v1 until W3 gate passes).
3. **Batch W3.3 — Incremental Write, Repair, Orphan Guard & TxTime Presearch:**
   - v2 `hnsw_put_vector`, `hnsw_put_fresh_at_levels`, `hnsw_shrink_neighbour` (with `!extend_candidates`-gated `diverse_prefix` heuristic acceleration + full path-preserving shrink), canonical key-order back-link locking with unconditional `OUT(layer, n_i)` writes, batched `multi_get` of neighbour `OUT` records.
   - Fused v2 removal & repair (§3.5), path-preservation proofs, bidirectional witness search, orphan guards, and bounded fallback (`repair.rs`).
   - v2 `hnsw_presearch_and_warm`, `hnsw_find_fast_drop`, `hnsw_precompute_remove_layer`, live `OUT`/`REV` validation for both `PrecomputedShrink` and `PrecomputedLayerRemoval` under `tt_commit_lock`, and shadow index maintenance.
4. **Batch W3.4 — `::reindex` Upgrade, Structural Verifier & Benchmark Gate:**
   - Plain `reindex_relation` (`reindex.rs`, with `is_temp = false` + `with_struct_map()` metadata update in one transaction) and txtime `prepare_tt_index_build` (`txtime_build.rs`) upgrading v1 → v2 atomically.
   - Dual-layout structural verifier, full acceptance test suite, `hnsw_ab` + `mnestic-benchmarks` gate runs; flip new-index default to v2 on gate pass.

### 6.2 Invariants

1. **Exact `OUT` ↔ `REV` bijection:** After every committed transaction, `dst ∈ OUT(layer, src)` iff `REV(layer, dst, src)` exists. Zero ignored/tombstone rows exist in v2.
2. **Degree & sort invariants:** Every `OUT` record written to storage has `degree == entries.len() <= cap` (`m_max0` at layer 0, `m_max` at `layer < 0`), strictly sorted by `(OrderedFloat(dist), key_bytes)`, with no self-edges and no transient `cap + 1` intermediate state.
3. **`diverse_prefix` soundness:** Whenever `flags & 0x01 == 1`, `entries[0..diverse_prefix]` is mutually diverse under the plain heuristic (with `key_bytes` tie-breaking); the shortcut is gated on `!manifest.extend_candidates`, maintained across appends/removals/bypasses (§3.4), and never bypasses `hnsw_preserve_pruned_paths`.
4. **Atomic commit, conflict safety & incomplete-mutation guard:** Base rows, `OUT`, `REV`, and Canary commit atomically; plain-relation back-links unconditionally write `OUT(layer, n_i)` in canonical key order; any error leaves `hnsw_mutations_incomplete > 0` and blocks `commit_tx`.
5. **Indefinite v1 coexistence:** Existing v1 indexes remain readable and writable with zero auto-rebuild on open; unknown `layout_version > 2` fails loudly.
6. **`:as_of` and partial-index invariance:** `:as_of` queries and filtered/partial index results are unchanged between v1 and v2.

### 6.3 Acceptance Tests

- **Legacy & coexistence:** Open a database containing a v1 index (and a 14-field legacy catalog without `layout_version`); verify search, insert, replace, delete, repair, and `::indices` (`layout_version: 1`) work without rebuild. Create a second HNSW index on the same relation with v2; verify v1 and v2 coexist cleanly. Run `::reindex` on both plain and transaction-time relations and verify atomic upgrade to `layout_version: 2`. Verify `layout_version: 3` fails loudly.
- **Oracle parity & structural verification:** On 384d and 1,536d (plain and txtime), compare v2 against v1 on recall@10 (`ef` 16, 32, 64, 128), zero bottom-layer orphans, 100% self-recall, exact `OUT` ↔ `REV` bijection, degree caps, Canary liveness, and `diverse_prefix` validity (including both `extend_candidates: false` and `extend_candidates: true`).
- **Repair & churn:** Port all `hnsw/repair.rs` deterministic fixtures (level-0 bridge, asymmetric incoming-edge deletion, duplicate/distinct replacement, multi-vector list reorder/truncate, upper-layer/entry deletion including non-singleton top-layer removal, wide-component witness search, sequential pruning, `sustained_clustered_churn_never_fails_a_write`, orphan guards) to run on both v1 and v2.
- **Concurrency:**
  - Plain relation: (a) two concurrent writers back-linking into the same full vertex (verify one commits, one conflicts cleanly, no cap overflow, no lost back-link, no AB-BA deadlock); (b) writer `T1` whose neighbour `n_i` declines `x` racing against `T2` deleting `n_i` (verify unconditional `OUT(layer, n_i)` write detects the conflict so `x` never points to deleted `n_i`).
  - Transaction-time relation: three concurrent committers where commit 1 modifies vertex `V`'s adjacency via an unrelated base row after commit 2's presearch (both shrink and removal precomputation cases), verifying commit 2 detects live `OUT(V)`/`REV(V)` mismatch under `tt_commit_lock` and preserves all links and caps.
  - Online txtime `::reindex` (v1 → v2) under concurrent writes and reads.
- **Crash & abort:** Inject error mid-insert, mid-remove, and mid-plain-`::reindex` (verify `hnsw_mutations_incomplete` blocks commit and abort leaves graph and manifest version intact); kill/reopen test confirming base + v2 index atomicity.
- **Partial indexes & `:as_of`:** Rows entering/leaving `index_filter`, filtered exact fallback, and `:as_of` historical queries match v1 identically.
- **Benchmark gate:** `hnsw_ab` (384d & 1,536d, plain & txtime, 100-row and 1-row statements, plus `tt_commit_lock` hold time) and `mnestic-benchmarks` (40k and 400k single-row upsert + query p50/p99).

---

## 7. Open Decisions for the Owner

1. **Include a minimal statement-scoped `VectorCache` on plain relations?**
   Because W2 is parked, plain 100-row statements still fetch ~517 vector keys/row (W0: `995 µs` at 384d, `1,552 µs` at 1,536d; post-W1 estimate: `~925 µs` / `~1,300 µs`). Sharing `VectorCache` across rows of one plain `:put` statement (evicting any key replaced within the statement, reusing `VectorCache::evict_row` from `txtime_index.rs:805-807`, ~30 LOC) recovers ~0.64 ms/row at 384d and ~0.85 ms/row at 1,536d with zero working-set complexity. *Recommendation: include in Batch W3.3 as a separate commit, gated by the same oracle-parity tests.*
2. **Re-base the W3 harness gate without W2?**
   The write-path plan's "After W3" harness targets (`≤ 0.8 ms` 384d, `≤ 1.2 ms` 1,536d) assumed W2 had landed first. Without W2, W3's W0-grounded projection is `~1.95 ms` / `~3.48 ms` standalone (`~1.31 ms` / `~2.64 ms` with Decision 1's statement-scoped `VectorCache`), and `~1.25 ms` / `~2.35 ms` on txtime (with `tt_commit_lock` hold cut ~2.5–3×). *Recommendation: re-base the harness gate to ≤ 1.5 ms (384d) / ≤ 2.8 ms (1,536d) with Decision 1, and keep the ≤ 5 ms single-row 400k reference target (paired with a 1 GiB block-cache check if 128 MiB cache misses dominate vector fetches).*
3. **Should `::reindex <relation>` automatically upgrade v1 HNSW indexes to v2?**
   *Recommendation: yes* — explicit `::reindex` is the documented migration path per D5, and leaves non-reindexed v1 indexes untouched. New `::hnsw create` indexes default to v2 once the W3 gate passes, with an engine option to force v1 for regression testing.
4. **v1 deprecation policy:**
   This spec maintains indefinite v1 read/write coexistence (write-path plan Invariant 4). Confirm whether indefinite coexistence stays permanent or adopts a future deprecation window.

---

## Status Log

- **2026-12-01, DRAFT v1 (`9659d7c9`):** Pass 1 grounding against `mnestic` `main` `cf26dce0` + Pass 2 draft.
- **2026-12-01, Pass 3 adversarial review (`@w3-spec-adversary`):** 2 blockers, 4 majors, 4 minors — all folded into DRAFT v2:
  - Blockers: (1) unconditional `OUT(layer, n_i)` write on plain relations even when `n_i` declines `x` to prevent concurrent-delete dangling edges; (2) explicit fused v2 removal & repair protocol (§3.5) handling asymmetric `REV` edges and eliminating transient `cap + 1` degree writes.
  - Majors: (3) `diverse_prefix` gated on `!manifest.extend_candidates`, exact maintenance on non-shrinking appends/removals/bypasses, bulk build emits `flags = 0x00, diverse_prefix = 0`; (4) plain `::reindex` uses `is_temp = false` + `with_struct_map()` metadata update inside one transaction (no non-transactional `ingest_sorted`); (5) direct `RelationId` + `MemCmpEncoder` for all v2 keys (never `encode_key_for_store`), plus `manifest` parameter on `hnsw_serialise_graph_sorted`; (6) `PrecomputedLayerRemoval` validation under `tt_commit_lock` specified.
  - Minors: (7) Canary refreshed on `encountered_singletons` or `removed_key == canary.ep_key_bytes`; (8) `384d txtime W0` `hnsw.vec_fetch_ns` corrected to `312 µs` (residual `1,543 µs`) and Decision 1 post-W1 estimates distinguished from W0; (9) checked `u16::try_from` encode bounds; (10) deterministic `key_bytes` tie-breaking and canonical back-link visibility note.
