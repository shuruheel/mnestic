/*
 * Copyright 2026, Shan Rizvi (mnestic fork).
 *
 * This Source Code Form is subject to the terms of the Mozilla Public License, v. 2.0.
 * If a copy of the MPL was not distributed with this file,
 * You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! One retryable error for every failure a concurrent writer causes.
//!
//! On a backend with concurrent writers (RocksDB), a write transaction can
//! fail because another transaction committed first. RocksDB reports that as
//! `Busy` (the key changed after this transaction's snapshot, or a deadlock),
//! `TimedOut` (waiting for another transaction's lock) or `TryAgain`. Index
//! maintenance can also fail first with a message that one index record
//! refers to another that is not there, when its reads mixed states from
//! before and after another transaction's commit. Both roll back cleanly and
//! succeed on retry, yet the second reads like damage.
//!
//! [`classify`] turns them into [`TxConflict`] (code [`TX_CONFLICT_CODE`]) at
//! the script and transaction boundaries. A dangling-reference error becomes a
//! conflict only when another transaction committed while this one ran and
//! this one's reads were not pinned to its snapshot. On a quiescent database
//! it keeps its own message, since then nothing but real damage can cause it.
//! The engine never retries by itself: a script can have side effects.

use std::fmt::Write;

use miette::{Diagnostic, Report};
use thiserror::Error;

/// Diagnostic code of [`TxConflict`].
pub const TX_CONFLICT_CODE: &str = "tx::conflict";

/// A write transaction lost a race with a concurrent writer and was rolled
/// back without writing anything. Retry the whole script or transaction, a
/// bounded number of times: in a busy database, real index damage met by a
/// multi-statement or governed transaction is reported this way too (the
/// damage stays in the cause). The cause is kept as text only; the original
/// error value is not.
#[derive(Debug, Error, Diagnostic)]
#[error("transaction conflict with a concurrent writer; retry ({cause})")]
#[diagnostic(
    code(tx::conflict),
    help(
        "Another transaction committed a change that overlaps this one, so this \
         transaction was rolled back and wrote nothing. Retry it. The engine does not \
         retry by itself because a script can have side effects."
    )
)]
pub struct TxConflict {
    cause: String,
}

impl TxConflict {
    /// The underlying error, rendered as one line.
    pub fn cause(&self) -> &str {
        &self.cause
    }
}

/// Whether `err` is a [`TxConflict`], at the top or anywhere in its chain.
pub fn is_tx_conflict(err: &Report) -> bool {
    err.chain()
        .any(|e| e.downcast_ref::<TxConflict>().is_some())
}

/// An index record refers to another record that is absent, or that does not
/// refer back. On a quiescent database this is damage; inside a write
/// transaction whose reads were not pinned to its snapshot it can also be a
/// concurrent commit seen halfway (see the module docs).
#[derive(Debug, Error, Diagnostic)]
#[error("{0}")]
#[diagnostic(code(index::dangling_record))]
pub(crate) struct DanglingIndexRecord(pub(crate) String);

/// A [`DanglingIndexRecord`] report.
pub(crate) fn dangling(msg: impl Into<String>) -> Report {
    Report::new(DanglingIndexRecord(msg.into()))
}

/// `return Err(dangling(format!(..)))`: like `bail!`, for a
/// [`DanglingIndexRecord`].
macro_rules! bail_dangling {
    ($($arg:tt)*) => {
        return Err($crate::runtime::conflict::dangling(format!($($arg)*)))
    };
}
pub(crate) use bail_dangling;

/// A storage backend reported that another transaction got in the way
/// (a write conflict, deadlock or lock wait). Backends whose errors reach
/// miette through `into_diagnostic` (which hides the original type) mark
/// them with this; see [`IntoStorageDiagnostic`].
#[derive(Debug, Error, Diagnostic)]
#[error("{0}")]
#[diagnostic(code(storage::conflict))]
pub(crate) struct StorageConflict(pub(crate) String);

/// `into_diagnostic` for a storage backend's own error type, except that an
/// error meaning "another transaction got in the way" becomes a
/// [`StorageConflict`] that [`classify`] can recognise.
#[allow(dead_code)]
pub(crate) trait IntoStorageDiagnostic<T> {
    fn into_storage_diagnostic(self) -> miette::Result<T>;
}

#[cfg(feature = "storage-new-rocksdb")]
impl<T> IntoStorageDiagnostic<T> for Result<T, rocksdb::Error> {
    fn into_storage_diagnostic(self) -> miette::Result<T> {
        use miette::IntoDiagnostic;
        match self {
            Err(e)
                if matches!(
                    e.kind(),
                    rocksdb::ErrorKind::Busy
                        | rocksdb::ErrorKind::TimedOut
                        | rocksdb::ErrorKind::TryAgain
                ) =>
            {
                Err(Report::new(StorageConflict(e.to_string())))
            }
            other => other.into_diagnostic(),
        }
    }
}

/// Whether a TiKV error means another transaction got in the way: a write
/// conflict, a deadlock, a key error TiKV marks retryable, or a lock it
/// could not resolve. An undetermined commit is not one: it may have
/// committed.
#[cfg(feature = "storage-tikv")]
fn is_tikv_conflict(e: &tikv_client::Error) -> bool {
    use tikv_client::Error as E;
    match e {
        E::KeyError(k) => k.conflict.is_some() || k.deadlock.is_some() || !k.retryable.is_empty(),
        E::MultipleKeyErrors(errors) | E::ExtractedErrors(errors) => {
            errors.iter().any(is_tikv_conflict)
        }
        E::ResolveLockError(_) => true,
        _ => false,
    }
}

#[cfg(feature = "storage-tikv")]
impl<T> IntoStorageDiagnostic<T> for Result<T, tikv_client::Error> {
    fn into_storage_diagnostic(self) -> miette::Result<T> {
        use miette::IntoDiagnostic;
        match self {
            Err(e) if is_tikv_conflict(&e) => Err(Report::new(StorageConflict(e.to_string()))),
            other => other.into_diagnostic(),
        }
    }
}

/// Whether a storage status in `e` means another transaction got in the way.
fn is_conflict_status(e: &(dyn std::error::Error + 'static)) -> bool {
    if e.downcast_ref::<StorageConflict>().is_some() {
        return true;
    }
    #[cfg(feature = "storage-rocksdb")]
    if let Some(status) = e.downcast_ref::<cozorocks::RocksDbStatus>() {
        use cozorocks::{StatusCode, StatusSubCode};
        return match status.code {
            // Validation against the snapshot failed, or a deadlock. A full
            // lock table (`kLockLimit`) is a resource limit, not a conflict.
            StatusCode::kBusy => status.subcode != StatusSubCode::kLockLimit,
            // Waiting on another transaction's lock timed out.
            StatusCode::kTimedOut | StatusCode::kTryAgain => true,
            _ => false,
        };
    }
    false
}

/// Whether `err` is, or would [`classify`] as, a [`TxConflict`], without
/// consuming it.
pub(crate) fn is_conflict_error(err: &Report, read_skew_possible: bool) -> bool {
    err.chain().any(|e| {
        e.downcast_ref::<TxConflict>().is_some()
            || is_conflict_status(e)
            || (read_skew_possible && e.downcast_ref::<DanglingIndexRecord>().is_some())
    })
}

/// Turn a failed write transaction's error into a [`TxConflict`] when a
/// concurrent writer caused it. `read_skew_possible`: another transaction
/// committed while this one ran and this one's reads were not pinned to its
/// snapshot, so a dangling index reference may be a half-seen commit.
pub(crate) fn classify(err: Report, read_skew_possible: bool) -> Report {
    if is_tx_conflict(&err) || !is_conflict_error(&err, read_skew_possible) {
        return err;
    }
    let mut cause = String::new();
    for (i, e) in err.chain().enumerate() {
        if i > 0 {
            cause.push_str(": ");
        }
        let _ = write!(cause, "{e}");
    }
    Report::new(TxConflict { cause })
}

#[cfg(test)]
mod tests {
    use super::*;
    use miette::{miette, WrapErr};

    #[test]
    fn dangling_reference_is_a_conflict_only_under_possible_read_skew() {
        let err = || Err::<(), _>(dangling("missing OUT record")).wrap_err("when executing");
        let quiet = classify(err().unwrap_err(), false);
        assert!(!is_tx_conflict(&quiet));
        assert_eq!(quiet.to_string(), "when executing");
        let busy = classify(err().unwrap_err(), true);
        assert!(is_tx_conflict(&busy));
        assert_eq!(busy.code().unwrap().to_string(), TX_CONFLICT_CODE);
        assert!(
            busy.to_string()
                .contains("when executing: missing OUT record"),
            "{busy}"
        );
    }

    #[test]
    fn other_errors_pass_through() {
        let err = classify(miette!("corrupt HNSW v2 vertex record: bad version"), true);
        assert!(!is_tx_conflict(&err));
        let once = classify(dangling("x"), true);
        let twice = classify(once, true);
        assert_eq!(twice.to_string().matches("transaction conflict").count(), 1);
    }

    /// What the deferred-HNSW drain absorbs (`Db::is_hnsw_drain_conflict`):
    /// storage conflicts only, never a dangling record and never an error
    /// that merely mentions a conflict.
    #[test]
    fn drain_conflicts_are_storage_conflicts_only() {
        let storage = Err::<(), _>(Report::new(StorageConflict("Resource busy".into())))
            .wrap_err("draining")
            .unwrap_err();
        assert!(is_conflict_error(&storage, false));
        assert!(is_tx_conflict(&classify(storage, false)));
        assert!(!is_conflict_error(&dangling("missing OUT record"), false));
        assert!(!is_conflict_error(
            &miette!("a conflict of opinions"),
            false
        ));
    }

    #[cfg(feature = "storage-rocksdb")]
    #[test]
    fn rocksdb_conflict_statuses() {
        use cozorocks::{RocksDbStatus, StatusCode, StatusSubCode};
        let status = |code, subcode| RocksDbStatus {
            code,
            subcode,
            ..Default::default()
        };
        for (code, sub, expected) in [
            (StatusCode::kBusy, StatusSubCode::kNone, true),
            (StatusCode::kBusy, StatusSubCode::kDeadlock, true),
            (StatusCode::kBusy, StatusSubCode::kLockLimit, false),
            (StatusCode::kTimedOut, StatusSubCode::kLockTimeout, true),
            (StatusCode::kTryAgain, StatusSubCode::kNone, true),
            (StatusCode::kCorruption, StatusSubCode::kNone, false),
            (StatusCode::kIOError, StatusSubCode::kNone, false),
        ] {
            let err = Err::<(), _>(Report::new(status(code, sub)))
                .wrap_err("when executing")
                .unwrap_err();
            assert_eq!(
                is_tx_conflict(&classify(err, false)),
                expected,
                "{code:?} {sub:?}"
            );
        }
    }
}
