/*
 * Copyright 2026, The Mnestic Authors.
 *
 * This Source Code Form is subject to the terms of the Mozilla Public License, v. 2.0.
 * If a copy of the MPL was not distributed with this file,
 * You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! Errors for HNSW index bytes the key decoder cannot decode.
//!
//! The memcmp key decoder (`DataValue::decode_from_key`) panics on malformed
//! bytes. Every place where stored index bytes (keys, neighbour entries,
//! canary entry points, `PENDING` tuple keys, v1 edge keys) enter decoding
//! checks them first with `memcmp::checked_key_value_len` and fails with
//! [`UndecodableIndexBytes`], which knows only the bytes. The operation's
//! entry point, which knows the index, turns it into [`HnswIndexDamaged`]
//! (via [`name_damaged_index`]), whose help points at `::hnsw verify` and
//! `::reindex`.

use miette::{Diagnostic, Report, Result};
use thiserror::Error;

use crate::data::memcmp::{checked_decode_from_key, checked_decode_values};
use crate::data::tuple::{Tuple, ENCODED_KEY_MIN_LEN};
use crate::data::value::DataValue;
use crate::runtime::relation::RelationHandle;

/// Stored HNSW index bytes that do not decode. Raised where the bytes are
/// decoded; [`name_damaged_index`] adds the index.
#[derive(Debug, Error, Diagnostic)]
#[error("undecodable HNSW index bytes: {0}")]
#[diagnostic(code(hnsw::undecodable_bytes))]
pub(crate) struct UndecodableIndexBytes(pub(crate) String);

/// [`UndecodableIndexBytes`] attributed to an index.
#[derive(Debug, Error, Diagnostic)]
#[error("HNSW index {index} is damaged: undecodable {detail}")]
#[diagnostic(
    code(hnsw::index_damaged),
    help("run `::hnsw verify {index}` to list the damage, then `::reindex {relation}` to rebuild the index")
)]
pub(crate) struct HnswIndexDamaged {
    pub(crate) index: String,
    pub(crate) relation: String,
    pub(crate) detail: String,
}

pub(crate) fn undecodable(what: impl Into<String>) -> Report {
    UndecodableIndexBytes(what.into()).into()
}

/// Name the index in an [`UndecodableIndexBytes`] error; other errors pass
/// through unchanged.
pub(crate) fn name_damaged_index(e: Report, index: &str) -> Report {
    match e.downcast_ref::<UndecodableIndexBytes>() {
        Some(UndecodableIndexBytes(detail)) => {
            let index = index.to_string();
            let relation = index
                .split_once(':')
                .map(|(rel, _)| rel.to_string())
                .unwrap_or_else(|| index.clone());
            HnswIndexDamaged {
                index,
                relation,
                detail: detail.clone(),
            }
            .into()
        }
        None => e,
    }
}

/// `res` with [`name_damaged_index`] applied to its error.
#[inline]
pub(crate) fn with_index<T>(res: Result<T>, idx_table: &RelationHandle) -> Result<T> {
    res.map_err(|e| name_damaged_index(e, &idx_table.name))
}

/// Decode the first value of possibly damaged index bytes; `what` names
/// them in the error.
#[inline]
pub(crate) fn decode_value<'a>(bs: &'a [u8], what: &str) -> Result<(DataValue, &'a [u8])> {
    checked_decode_from_key(bs).ok_or_else(|| undecodable(format!("{what} {bs:02x?}")))
}

/// Decode every value of possibly damaged index bytes.
pub(crate) fn decode_values(bs: &[u8], size_hint: usize, what: &str) -> Result<Tuple> {
    checked_decode_values(bs, size_hint).ok_or_else(|| undecodable(format!("{what} {bs:02x?}")))
}

/// Decode a full stored key (relation prefix and values) of an index
/// relation.
pub(crate) fn decode_index_key(key: &[u8], size_hint: usize) -> Result<Tuple> {
    match key.get(ENCODED_KEY_MIN_LEN..) {
        Some(rest) => decode_values(rest, size_hint, "index key"),
        None => Err(undecodable(format!("index key {key:02x?}"))),
    }
}
