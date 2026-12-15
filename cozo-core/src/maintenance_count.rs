// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. See https://mozilla.org/MPL/2.0/.

use crate::data::relation::ColType;
use crate::data::tuple::{Tuple, TupleT};
use crate::DbInstance;
use miette::{ensure, Result};
use std::ops::ControlFlow;

/// A resumable physical row count over one quiescent relation. The owner
/// must exclude logical writes and schema changes for the entire count.
/// Only the last key and an integer survive between steps. No iterator,
/// transaction or native snapshot is kept while the caller yields admission.
pub struct QuiescentRowCount<'db> {
    instance: &'db DbInstance,
    name: &'db str,
    resume: Option<Vec<u8>>,
    total: u64,
    watermark: Option<u64>,
    closed: bool,
}

impl QuiescentRowCount<'_> {
    /// Scan one page. A false callback yields after the current block of
    /// keys. The final count is available only on Break. An unsupported
    /// relation returns Break(None). Errors invalidate this cursor.
    pub fn step(&mut self, progress: &mut dyn FnMut() -> bool) -> Result<ControlFlow<Option<u64>>> {
        self.read_page(progress, false)
    }

    fn read_page(
        &mut self,
        progress: &mut dyn FnMut() -> bool,
        single_snapshot: bool,
    ) -> Result<ControlFlow<Option<u64>>> {
        ensure!(!self.closed, "maintenance count already finished");
        self.closed = true;
        let DbInstance::RocksDb(db) = self.instance else {
            return Ok(ControlFlow::Break(None));
        };
        let tx = db.transact()?;
        let rel = tx.get_relation_for_read(self.name, "row count")?;
        if rel.is_temp
            || rel.hnsw_view.is_some()
            || self.name.contains(':')
            || rel
                .metadata
                .keys
                .iter()
                .any(|key| matches!(key.typing.coltype, ColType::TxTime | ColType::Validity))
        {
            ensure!(self.resume.is_none(), "count relation changed");
            return Ok(ControlFlow::Break(None));
        }
        // A caller asking for the single-snapshot API can cancel before
        // the first key. Resolve support and read permission first, as in
        // the original API. A page may yield only after making progress.
        if single_snapshot {
            ensure!(progress(), "maintenance count cancelled");
        }
        let lower = Tuple::default().encode_as_key(rel.id);
        let upper = Tuple::default().encode_as_key(rel.id.next());
        let start = self.resume.as_deref().unwrap_or(&lower);
        ensure!(
            start >= &lower[..] && start < &upper[..],
            "count relation changed"
        );
        // A fresh snapshot cannot resume a count across a commit to the
        // source. Use the same pre-snapshot watermark as graph projections.
        // Another relation may change without invalidating this count.
        if let Some(first) = self.watermark {
            ensure!(
                tx.projections.is_fresh(rel.id, first),
                "count source changed"
            );
        }
        let mut next = None;
        let rows = tx.store_tx.count_keys_uncached(start, &upper, &mut |key| {
            if progress() {
                return true;
            }
            // The least byte string strictly greater than this key. An
            // increment-with-carry would skip keys with a common prefix.
            let mut resume = Vec::with_capacity(key.len() + 1);
            resume.extend_from_slice(key);
            resume.push(0);
            next = Some(resume);
            false
        })?;
        let Some(rows) = rows else {
            ensure!(self.resume.is_none(), "count backend changed");
            return Ok(ControlFlow::Break(None));
        };
        self.total = self
            .total
            .checked_add(rows)
            .ok_or_else(|| miette::miette!("row count overflow"))?;
        if next.is_none() {
            return Ok(ControlFlow::Break(Some(self.total)));
        }
        self.watermark.get_or_insert(tx.watermark);
        self.resume = next;
        self.closed = false;
        Ok(ControlFlow::Continue(()))
    }
}

impl DbInstance {
    /// Only for an exclusively drained relation. Each step opens a fresh
    /// snapshot and rechecks access. Keep the relation immutable until the
    /// final step. For ordinary reads use [Self::count_plain_rows_uncached].
    pub fn quiescent_row_count<'a>(&'a self, name: &'a str) -> QuiescentRowCount<'a> {
        QuiescentRowCount {
            instance: self,
            name,
            resume: None,
            total: 0,
            watermark: None,
            closed: false,
        }
    }

    /// Count all keys of a readable, ordinary persistent RocksDB relation in
    /// one snapshot. Does not populate the block cache or decode any values.
    /// This is a physical row count, not a validation of stored value bytes.
    /// Returns None for unsupported backends, views, indexes and temporal
    /// relations. Unknown names on RocksDB and denied reads return errors.
    /// The caller can cancel or pace work at each 64-key boundary. The
    /// callback must not reenter the database. No partial counts are returned.
    pub fn count_plain_rows_uncached(
        &self,
        name: &str,
        progress: &mut dyn FnMut() -> bool,
    ) -> Result<Option<u64>> {
        let mut count = self.quiescent_row_count(name);
        let ControlFlow::Break(result) = count.read_page(progress, true)? else {
            return Err(miette::miette!("maintenance count cancelled"));
        };
        if result.is_some() {
            ensure!(progress(), "maintenance count cancelled");
        }
        Ok(result)
    }
}

#[cfg(test)]
mod tests {
    use crate::{DbInstance, ScriptMutability};
    use miette::{IntoDiagnostic, Result};

    #[test]
    fn maintenance_resolves_permissions_and_support_before_cancellation() -> Result<()> {
        let tmp = tempfile::tempdir().into_diagnostic()?;
        let db = DbInstance::new("rocksdb", tmp.path(), "")?;
        let write = |script| db.run_script(script, Default::default(), ScriptMutability::Mutable);
        write(":create temporal {k: String, tt: TxTime => v: Int}")?;
        write(":create ordinary {k: String}")?;
        write(":create restricted {k: String}")?;
        write("::access_level hidden restricted")?;
        let mut calls = 0;
        let mut cancel = || {
            calls += 1;
            false
        };
        assert_eq!(
            DbInstance::default().count_plain_rows_uncached("absent", &mut cancel)?,
            None
        );
        assert_eq!(db.count_plain_rows_uncached("temporal", &mut cancel)?, None);
        for name in ["restricted", "missing"] {
            assert!(db.count_plain_rows_uncached(name, &mut cancel).is_err());
        }
        assert_eq!(calls, 0);
        let err = db
            .count_plain_rows_uncached("ordinary", &mut || false)
            .unwrap_err();
        assert!(err.to_string().contains("cancelled"));
        Ok(())
    }

    #[test]
    fn maintenance_pages_release_snapshots_and_refuse_changed_relations() -> Result<()> {
        use std::ops::ControlFlow::{Break, Continue};
        let tmp = tempfile::tempdir().into_diagnostic()?;
        let db = DbInstance::new("rocksdb", tmp.path(), "")?;
        let write = |script| db.run_script(script, Default::default(), ScriptMutability::Mutable);
        write(":create keys {k: String => v: Int}")?;
        write(":create peer {id: Int}")?;
        let rows = (0i64..128)
            .map(|i| crate::DataValue::List(vec![(format!("prefix-{i:03}")).into(), i.into()]))
            .collect();
        db.run_script(
            "?[k, v] <- $rows :put keys {k=>v}",
            std::collections::BTreeMap::from([("rows".into(), crate::DataValue::List(rows))]),
            ScriptMutability::Mutable,
        )?;
        let mut scan = db.quiescent_row_count("keys");
        assert_eq!(scan.step(&mut || false)?, Continue(()));
        write("?[id] <- [[1]] :put peer {id}")?;
        assert_eq!(scan.step(&mut || false)?, Continue(()));
        assert_eq!(scan.step(&mut || false)?, Break(Some(128)));
        assert!(scan.step(&mut || true).is_err());
        let mut changed = db.quiescent_row_count("keys");
        assert_eq!(changed.step(&mut || false)?, Continue(()));
        write("?[k, v] <- [['a', 8]] :put keys {k=>v}")?;
        assert!(changed.step(&mut || true).is_err());
        assert!(changed.step(&mut || true).is_err());
        let mut partial = db.quiescent_row_count("keys");
        assert_eq!(partial.step(&mut || false)?, Continue(()));
        assert_eq!(partial.step(&mut || false)?, Continue(()));
        assert_eq!(partial.step(&mut || false)?, Break(Some(129)));
        let mut renamed = db.quiescent_row_count("keys");
        assert_eq!(renamed.step(&mut || false)?, Continue(()));
        write("::rename keys -> save_keys, peer -> keys")?;
        assert!(renamed.step(&mut || true).is_err());
        let mut denied = db.quiescent_row_count("save_keys");
        assert_eq!(denied.step(&mut || false)?, Continue(()));
        write("::access_level hidden save_keys")?;
        assert!(denied.step(&mut || true).is_err());
        let memory = DbInstance::default();
        assert_eq!(
            memory.quiescent_row_count("absent").step(&mut || false)?,
            Break(None)
        );
        Ok(())
    }

    #[test]
    fn maintenance_keys_match_plain_counts_and_cancel_without_partial_results() -> Result<()> {
        let tmp = tempfile::tempdir().into_diagnostic()?;
        let db = DbInstance::new("rocksdb", tmp.path(), "")?;
        let write = |script| db.run_script(script, Default::default(), ScriptMutability::Mutable);
        write(":create versions {uid: Int, v: Int => body: String}")?;
        assert_eq!(
            db.count_plain_rows_uncached("versions", &mut || true)?,
            Some(0)
        );
        let rows = (0i64..2050)
            .map(|i| crate::DataValue::List(vec![(i / 2).into(), (i % 2).into(), "fixture".into()]))
            .collect();
        db.run_script(
            "?[uid, v, body] <- $rows :put versions {uid,v=>body}",
            std::collections::BTreeMap::from([("rows".into(), crate::DataValue::List(rows))]),
            ScriptMutability::Mutable,
        )?;
        write(":create adjacent {k: String}")?;
        write("?[k] <- [['outside']] :put adjacent {k}")?;
        let mut checks = 0;
        assert_eq!(
            db.count_plain_rows_uncached("versions", &mut || {
                checks += 1;
                true
            })?,
            Some(2050)
        );
        assert_eq!(checks, 2 + 2050 / 64);
        let mut budget = 1;
        assert!(db
            .count_plain_rows_uncached("versions", &mut || {
                budget -= 1;
                budget >= 0
            })
            .is_err());
        assert_eq!(
            db.count_plain_rows_uncached("adjacent", &mut || true)?,
            Some(1)
        );
        write(":create temporal {k: String, tt: TxTime => v: Int}")?;
        assert_eq!(
            db.count_plain_rows_uncached("temporal", &mut || true)?,
            None
        );
        assert!(db
            .count_plain_rows_uncached("missing", &mut || true)
            .is_err());
        write("::access_level hidden versions")?;
        assert!(db
            .count_plain_rows_uncached("versions", &mut || true)
            .is_err());
        Ok(())
    }
}
