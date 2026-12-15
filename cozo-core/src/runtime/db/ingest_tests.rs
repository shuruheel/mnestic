// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

use super::*;
use crate::storage::rocks::new_cozo_rocksdb;

#[test]
fn failed_build_reclaims_only_definitely_unpublished_keys() -> Result<()> {
    use cozorocks::{RocksDbStatus, StatusCode};
    let dir = tempfile::tempdir().unwrap();
    let db = new_cozo_rocksdb(dir.path().join("store"))?;
    let failure = |code| {
        Err(crate::runtime::conflict::classify(
            miette::Report::new(RocksDbStatus {
                code,
                ..Default::default()
            }),
            false,
        ))
    };
    for (n, attempted, result, keep) in [
        (100, false, failure(StatusCode::kIOError), false),
        (101, true, failure(StatusCode::kBusy), false),
        (102, true, failure(StatusCode::kIOError), true),
        (103, true, Ok(()), true),
    ] {
        let id = RelationId::new(n);
        let key = vec![DataValue::from(1_i64)].encode_as_key(id);
        db.db
            .ingest_sorted(Box::new(std::iter::once(Ok((key.clone(), vec![1])))))?;
        let expected = result.as_ref().err().map(ToString::to_string);
        let got = db.finish_hnsw_build(id, attempted, result);
        assert_eq!(got.as_ref().err().map(ToString::to_string), expected);
        assert_eq!(db.transact()?.store_tx.exists(&key, false)?, keep);
    }
    Ok(())
}

/// Model the on-disk state after loss of a counter update with surviving SST
/// files. This is a deterministic state fixture, not a simulated power cut.
#[test]
fn surviving_unpublished_ranges_are_never_given_to_new_relations() -> Result<()> {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("store");
    let create = |db: &Db<crate::storage::rocks::RocksDbStorage>, name: &str| -> Result<_> {
        db.run_script(
            &format!(":create {name} {{id: Int}}"),
            BTreeMap::new(),
            ScriptMutability::Mutable,
        )?;
        let tx = db.transact()?;
        let handle = tx.get_relation(name, false)?;
        Ok(handle.id.0)
    };
    let db = new_cozo_rocksdb(&path)?;
    let first = create(&db, "base")?;
    let key =
        move |delta| vec![DataValue::from(77_i64)].encode_as_key(RelationId::new(first + delta));
    // Make both successive and non-contiguous prefixes unavailable.
    let rows = [1, 2, 4].map(|i| Ok((key(i), b"orphan".to_vec())));
    db.db.ingest_sorted(Box::new(rows.into_iter()))?;
    drop(db);
    let db = new_cozo_rocksdb(&path)?;
    let next = create(&db, "fresh")?;
    assert_eq!(next, first + 3, "reused a surviving SST range");
    let after = create(&db, "another")?;
    assert_eq!(after, first + 5);
    drop(db);
    let db = new_cozo_rocksdb(&path)?;
    let tx = db.transact()?;
    for delta in [1, 2, 4] {
        assert_eq!(
            tx.store_tx.get(&key(delta), false)?.as_deref(),
            Some(b"orphan".as_slice())
        );
    }
    assert_eq!(tx.get_relation("fresh", false)?.id.0, next);
    assert_eq!(tx.get_relation("another", false)?.id.0, after);
    Ok(())
}

/// Stream the losing range without touching either neighbor. Include an
/// exact prefix and its immediate successor at a page boundary.
#[test]
fn abandoned_index_cleanup_bounds_transactions_and_preserves_neighbors() -> Result<()> {
    let dir = tempfile::tempdir().unwrap();
    let db = new_cozo_rocksdb(dir.path().join("store"))?;
    let id = RelationId::new(103);
    let lower = id.raw_encode().to_vec();
    let upper = id.next().raw_encode().to_vec();
    let left = RelationId::new(102).raw_encode().to_vec();
    let mut keys = vec![left.clone()];
    for n in 0..300u32 {
        let mut key = lower.clone();
        key.extend(n.to_be_bytes());
        keys.push(key.clone());
        if n == 127 {
            key.push(0);
            keys.push(key);
        }
    }
    keys.push(upper.clone());
    db.db
        .ingest_sorted(Box::new(keys.into_iter().map(|k| Ok((k, vec![1])))))?;
    assert_eq!(db.reclaim_unpublished_index(id)?, 3);
    assert_eq!(db.reclaim_unpublished_index(id)?, 0);
    let tx = db.transact()?;
    assert!(tx.store_tx.exists(&left, false)?);
    assert!(tx.store_tx.exists(&upper, false)?);
    assert_eq!(tx.store_tx.range_count(&lower, &upper)?, 0);
    Ok(())
}

/// Full backups move unreferenced physical keys as well as named tables.
/// A destination without SST support must still protect the copied range.
#[cfg(feature = "storage-sqlite")]
#[test]
fn raw_backup_and_restore_preserve_occupied_ranges_across_backends() -> Result<()> {
    let dir = tempfile::tempdir().unwrap();
    let db = new_cozo_rocksdb(dir.path().join("store"))?;
    db.run_script(
        ":create base { id: Int }",
        BTreeMap::new(),
        ScriptMutability::Mutable,
    )?;
    let first = db.transact()?.get_relation("base", false)?.id;
    let orphan = first.next();
    let key = vec![DataValue::from(77_i64)].encode_as_key(orphan);
    db.db.ingest_sorted(Box::new(std::iter::once(Ok((
        key.clone(),
        b"orphan".to_vec(),
    )))))?;
    let image = dir.path().join("backup.sqlite");
    db.backup_db(&image)?;
    drop(db);
    let restored = crate::new_cozo_mem()?;
    restored.restore_backup(&image)?;
    restored.run_script(
        ":create fresh { id: Int }",
        BTreeMap::new(),
        ScriptMutability::Mutable,
    )?;
    let tx = restored.transact()?;
    assert_eq!(tx.get_relation("fresh", false)?.id.0, orphan.next().0);
    assert_eq!(
        tx.store_tx.get(&key, false)?.as_deref(),
        Some(b"orphan".as_slice())
    );
    drop(tx);
    let sqlite = crate::new_cozo_sqlite(&image)?;
    sqlite.run_script(
        ":create fresh { id: Int }",
        BTreeMap::new(),
        ScriptMutability::Mutable,
    )?;
    let tx = sqlite.transact()?;
    assert_eq!(tx.get_relation("fresh", false)?.id.0, orphan.next().0);
    assert_eq!(
        tx.store_tx.get(&key, false)?.as_deref(),
        Some(b"orphan".as_slice())
    );
    Ok(())
}
