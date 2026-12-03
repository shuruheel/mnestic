# Filtered full-text retrieval acceptance

The Batch 1 engine tests target the D1 and D2 contracts in [mnestic #122](https://github.com/shuruheel/mnestic/pull/122). The generated data is synthetic.

Run the engine tests with `cargo test -p mnestic --features test-hooks --lib --test fts_filtered --test fts_topk`. The filtered acceptance tests cover independent scoring and admission, order-preserving key types, logical-key lookups, validation, predicate errors, memory limits, cancellation and deadlines. The downstream suite uses a sibling checkout named `mnestic` and runs `cargo test --workspace --all-features` in mindgraph-rs.

## Reproducing A4 and A5

Build the release example with `cargo build --release -p mnestic --features storage-rocksdb,test-hooks --example fts_topk`. Run each phase on a Linux host with local disk and record the commit, binary digest and host load. For each of 150000 and 1500000 documents use a fresh database directory. The baseline uses the same binary and configuration. Commands below assume `bin` points to the built example and `n` holds the corpus size.

```bash
mkdir -p "results/$n"
FTS_FILTERED=build "$bin" "db-$n" "$n" 6 3 > "results/$n/build.log"
FTS_FILTERED=timing "$bin" "db-$n" "$n" 6 3 > "results/$n/timing.log"
for arm in $(seq 0 10); do
  FTS_FILTERED=memory FTS_MEMORY_ARM="$arm" "$bin" "db-$n" "$n" 6 3 > "results/$n/memory-$arm.log"
done
if [ "$n" = 1500000 ]; then
  FTS_FILTERED=interrupt "$bin" "db-$n" "$n" 6 3 > "results/$n/interrupt.log"
fi
```

The example imports the stop-word corpus and sentence query generator from #120. Seeds 1234, 99 and 7 fix vocabulary, documents and queries. The input digest covers the generated IDs, text and selectivity buckets. Index maintenance runs in 2,000-document transactions at both sizes. All arms ask for 100 results per query. The five predicates admit 70%, 1%, 0.1% or 0% of the corpus, or reject every document scoring at or above the unfiltered 216th hit. The latter threshold is computed separately for each query. A bucket's share of matching documents can differ from its corpus share.

Each of the six queries warms every arm once. Three measured rounds rotate and reverse arm order. Each timed call includes query parsing, planning, ranking, fetching and output ordering. Hashing and output checks follow the timer. Every filtered result is compared to the full ranking by ordered ID and exact score bits. The harness also checks rank-path activation, literal scan counts and widening. A separate process for each arm reports startup RSS and peak RSS across its six queries.

For each query, take the median over its three recorded calls. Report the median of the six paired latency ratios for each filter and corpus size. A5 requires filtered/unfiltered at 70% to be at most 1.5 and filtered/exhaustive for each predicate to be at most 1.1.

The interruption probe arms a real kill or deadline after a successful checkpoint. Work continues to the next normal checkpoint. Each row records the phase, code, arm and return times, and longest recorded individual RocksDB read operation. A4 permits 50 ms from actual deadline to caller return on the 1.5M corpus.

Run `python3 cozo-core/examples/fts_topk/check_filtered.py results/150000` and
`python3 cozo-core/examples/fts_topk/check_filtered.py results/1500000 --interrupt`
to check sample counts, correctness, activation and the numeric thresholds.
The script emits one JSON record per case, including all six paired ratios.
