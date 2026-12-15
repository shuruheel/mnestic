// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. See https://mozilla.org/MPL/2.0/.
#![cfg(feature = "storage-rocksdb")]

use cozorocks::{DbBuilder, RocksDb, RocksMemoryConfig, RocksMemoryResources};

#[test]
fn observed_cache_scope_is_explicit_and_opt_in() {
    for mode in ["0", "1"] {
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "exercise_counters", "--ignored", "--nocapture"])
            .env("MNESTIC_ROCKSDB_COUNTERS", mode)
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            output.status.success() && stdout.contains("1 passed; 0 failed"),
            "mode={mode}\n{stdout}\n{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
}

fn populate(db: &RocksDb, keys: u32) {
    for n in 0..keys {
        db.raw_put(&n.to_be_bytes(), &[n as u8; 4096]).unwrap();
    }
    db.range_compact(&[0], &[255]).unwrap();
}

fn read_blocks(db: &RocksDb, keys: u32) {
    let reader = db.snapshot_read();
    for n in 0..keys {
        for _ in 0..2 {
            let value = reader.get(&n.to_be_bytes()).unwrap().unwrap();
            assert_eq!(value.as_ref(), &[n as u8; 4096]);
        }
    }
}

#[test]
#[ignore = "child of observed_cache_scope_is_explicit_and_opt_in"]
fn exercise_counters() {
    let observing = std::env::var("MNESTIC_ROCKSDB_COUNTERS").unwrap() == "1";
    let tmp = tempfile::tempdir().unwrap();
    let builder = |name: &str| {
        let mut builder = DbBuilder::default()
            .path(tmp.path().join(name))
            .create_if_missing(true);
        builder.opts.block_cache_size = 1 << 20;
        builder
    };
    let private = builder("private").build().unwrap();
    for size in [4_u32, 8] {
        let mut tx = private.transact().start();
        for n in 0..size {
            tx.put(&n.to_be_bytes(), &[42; 256]).unwrap();
        }
        tx.commit().unwrap();
    }
    let mut rolled_back = private.transact().start();
    rolled_back.put(b"uncommitted", &[1; 16_384]).unwrap();
    rolled_back.rollback().unwrap();
    drop(rolled_back);
    private.transact().start().commit().unwrap();
    populate(&private, 1024);
    read_blocks(&private, 1024);
    if let Some(stats) = private.database_activity() {
        assert_eq!((stats.tx_attempts, stats.tx_failures), (2, 0));
        assert_eq!(stats.tx_max_tracked_keys, 8);
        assert!(stats.tx_batch_bytes > stats.tx_max_batch_bytes);
        assert!((2048..4096).contains(&stats.tx_max_batch_bytes));
    }
    assert_eq!(private.private_cache_activity().is_some(), observing);
    assert_eq!(private.database_activity().is_some(), observing);

    // Two writable databases can exhaust a tiny shared cache with buffer
    // charges alone. Leave room for actual blocks and read a working set
    // larger than the total budget, so both hits and evictions must occur.
    // Build the large SST first. RocksDB retains transaction history in
    // flushed memtables, which can pin more than this test's entire LRU
    // if the initial write storm is charged to the observed cache.
    {
        let writer = builder("one").build().unwrap();
        populate(&writer, 8192);
    }
    let resources =
        RocksMemoryResources::new(RocksMemoryConfig::with_total_bytes(16 << 20)).unwrap();
    let (a, _) = builder("one").build_with_memory(&resources).unwrap();
    let (b, _) = builder("two").build_with_memory(&resources).unwrap();
    assert!(a.private_cache_activity().is_none() && b.private_cache_activity().is_none());
    let before = b.database_activity();
    a.raw_put(b"isolated-flush", b"value").unwrap();
    a.range_compact(&[0], &[255]).unwrap();
    read_blocks(&a, 8192);
    assert!(b
        .snapshot_read()
        .get(&1_u32.to_be_bytes())
        .unwrap()
        .is_none());
    assert_eq!(resources.cache_activity().is_some(), observing);
    if observing {
        for db in [&private, &a] {
            let snapshot = db.database_activity().unwrap();
            assert!(
                snapshot.cache_misses > 0 && snapshot.cache_hits > 0,
                "{snapshot:?}, pinned={}, charges={}",
                resources.cache_activity().unwrap().pinned_bytes,
                resources.dummy_entries_in_cache_usage()
            );
            assert!(snapshot.flush_bytes > 0, "{snapshot:?}");
        }
        let private_counts = private.private_cache_activity().unwrap();
        let shared = resources.cache_activity().unwrap();
        for observed in [private_counts, shared] {
            assert!(
                observed.evictions > 0 && observed.evictions_without_hit <= observed.evictions,
                "{observed:?}"
            );
        }
        assert_eq!(
            before.unwrap().cache_hits,
            b.database_activity().unwrap().cache_hits
        );
        assert_eq!(
            shared.evictions,
            resources.clone().cache_activity().unwrap().evictions
        );
    }
}
