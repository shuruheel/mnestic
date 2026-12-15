/*
 * Copyright 2022, The Cozo Project Authors.
 *
 * This Source Code Form is subject to the terms of the Mozilla Public License, v. 2.0.
 * If a copy of the MPL was not distributed with this file,
 * You can obtain one at https://mozilla.org/MPL/2.0/.
 */

use std::collections::BTreeMap;
use std::fmt::{Debug, Display, Formatter};
use std::sync::atomic::Ordering;

use itertools::Itertools;
use log::error;
use miette::{bail, ensure, Diagnostic, IntoDiagnostic, Result};
use pest::Parser;
use rmp_serde::Serializer;
use serde::Serialize;
use smartstring::{LazyCompact, SmartString};
use thiserror::Error;

use crate::data::expr::Bytecode;
use crate::data::memcmp::MemCmpEncoder;
use crate::data::relation::{ColType, ColumnDef, NullableColType, StoredRelationMetadata};
use crate::data::symb::Symbol;
use crate::data::tuple::{decode_tuple_from_key, Tuple, TupleT, ENCODED_KEY_MIN_LEN};
use crate::data::value::{DataValue, ValidityTs};
use crate::fts::indexing::encode_fts_rows_for_tuple;
use crate::fts::FtsIndexManifest;
use crate::parse::expr::build_expr;
use crate::parse::sys::{FtsIndexConfig, HnswIndexConfig, MinHashLshConfig};
use crate::parse::{CozoScriptParser, Rule, SourceSpan};
use crate::query::compile::IndexPositionUse;
use crate::runtime::hnsw::HnswIndexManifest;
use crate::runtime::minhash_lsh::{HashPermutations, LshParams, MinHashLshIndexManifest, Weights};
use crate::runtime::transact::SessionTx;
use crate::utils::TempCollector;
use crate::{NamedRows, StoreTx};

#[derive(
    Copy,
    Clone,
    Eq,
    PartialEq,
    Debug,
    Hash,
    serde_derive::Serialize,
    serde_derive::Deserialize,
    PartialOrd,
    Ord,
)]
pub(crate) struct RelationId(pub(crate) u64);

impl RelationId {
    pub(crate) fn new(u: u64) -> Self {
        if u > 2u64.pow(6 * 8) {
            panic!("StoredRelId overflow: {u}")
        } else {
            Self(u)
        }
    }
    pub(crate) fn next(&self) -> Self {
        Self::new(self.0 + 1)
    }
    pub(crate) const SYSTEM: Self = Self(0);
    pub(crate) fn raw_encode(&self) -> [u8; 8] {
        self.0.to_be_bytes()
    }
    pub(crate) fn raw_decode(src: &[u8]) -> Self {
        let u = u64::from_be_bytes([
            src[0], src[1], src[2], src[3], src[4], src[5], src[6], src[7],
        ]);
        Self::new(u)
    }
}

#[derive(Clone, PartialEq, serde_derive::Serialize, serde_derive::Deserialize)]
pub(crate) struct RelationHandle {
    pub(crate) name: SmartString<LazyCompact>,
    pub(crate) id: RelationId,
    pub(crate) metadata: StoredRelationMetadata,
    pub(crate) put_triggers: Vec<String>,
    pub(crate) rm_triggers: Vec<String>,
    pub(crate) replace_triggers: Vec<String>,
    pub(crate) access_level: AccessLevel,
    pub(crate) is_temp: bool,
    pub(crate) indices: BTreeMap<SmartString<LazyCompact>, (RelationHandle, Vec<usize>)>,
    pub(crate) hnsw_indices:
        BTreeMap<SmartString<LazyCompact>, (RelationHandle, HnswIndexManifest)>,
    pub(crate) fts_indices: BTreeMap<SmartString<LazyCompact>, (RelationHandle, FtsIndexManifest)>,
    pub(crate) lsh_indices: BTreeMap<
        SmartString<LazyCompact>,
        (RelationHandle, RelationHandle, MinHashLshIndexManifest),
    >,
    pub(crate) description: SmartString<LazyCompact>,
    /// mnestic fork, bitemporality step 5: after `::history_gc rel cutoff`,
    /// as-of reads below the cutoff would silently return a post-hoc
    /// reconstruction, so they error instead. `None` = never garbage
    /// collected.
    ///
    /// MUST stay the LAST serialized field (only `#[serde(skip)]` fields may
    /// follow it). rmp_serde encodes structs as positional
    /// arrays on the pre-`with_struct_map` catalog-write paths, and
    /// `#[serde(default)]` only rescues a *missing trailing* element. A
    /// mid-struct position here bricks every legacy (13-field) catalog on
    /// upgrade — see the `legacy_catalog_without_tt_gc_floor` regression test.
    #[serde(default)]
    pub(crate) tt_gc_floor: Option<i64>,
    /// Set only on a handle returned by `get_relation_for_read` for an HNSW
    /// index relation: its scans then serve the documented v1 row shape
    /// (`runtime/hnsw/v1_view.rs`). Never persisted; skipped
    /// fields take no position in the positional catalog encoding.
    #[serde(skip)]
    pub(crate) hnsw_view: Option<crate::runtime::hnsw::v1_view::HnswReadView>,
}

impl RelationHandle {
    pub(crate) fn has_index(&self, index_name: &str) -> bool {
        self.indices.contains_key(index_name)
            || self.hnsw_indices.contains_key(index_name)
            || self.fts_indices.contains_key(index_name)
            || self.lsh_indices.contains_key(index_name)
    }
    pub(crate) fn has_no_index(&self) -> bool {
        self.indices.is_empty()
            && self.hnsw_indices.is_empty()
            && self.fts_indices.is_empty()
            && self.lsh_indices.is_empty()
    }
}

impl<'a> SessionTx<'a> {
    /// Return the effective access level for a relation read. Ordinary
    /// indexes are stored as independent `base:index` relations, but they
    /// must never grant more access than their base relation.
    pub(crate) fn effective_read_access_level(
        &self,
        handle: &RelationHandle,
    ) -> Result<AccessLevel> {
        if let Some((base_name, _)) = handle.name.split_once(':') {
            let base = self.get_relation(base_name, false)?;
            Ok(handle.access_level.min(base.access_level))
        } else {
            Ok(handle.access_level)
        }
    }

    /// Resolve a stored relation for a read and enforce its effective ACL.
    /// Every read surface must use this method so an index can never expose a
    /// base relation that is hidden.
    pub(crate) fn get_relation_for_read(
        &self,
        name: &str,
        operation: &str,
    ) -> Result<RelationHandle> {
        let mut handle = self.get_relation(name, false)?;
        // An index never grants more access than its base relation (the same
        // rule as `effective_read_access_level`, with the base read once).
        let base = match handle.name.split_once(':') {
            Some((base_name, index_name)) => {
                Some((self.get_relation(base_name, false)?, index_name.to_string()))
            }
            None => None,
        };
        let access_level = match &base {
            Some((base, _)) => handle.access_level.min(base.access_level),
            None => handle.access_level,
        };
        if access_level < AccessLevel::ReadOnly {
            bail!(InsufficientAccessLevel(
                handle.name.to_string(),
                operation.to_string(),
                access_level
            ));
        }
        // An HNSW index relation is read through the v1-shaped view, which
        // checks the stored bytes before decoding them (a layout-v2 index
        // stores no v1 rows at all).
        if let Some((base, index_name)) = &base {
            if let Some((_, manifest)) = base.hnsw_indices.get(index_name.as_str()) {
                handle.hnsw_view = Some(crate::runtime::hnsw::v1_view::HnswReadView {
                    base_key_len: base.index_key_len(),
                    layout_v2: manifest.is_layout_v2()?,
                });
            }
        }
        Ok(handle)
    }
}

#[derive(
    Copy,
    Clone,
    Debug,
    Eq,
    PartialEq,
    serde_derive::Serialize,
    serde_derive::Deserialize,
    Default,
    Ord,
    PartialOrd,
)]
pub enum AccessLevel {
    Hidden,
    ReadOnly,
    Protected,
    #[default]
    Normal,
}

impl Display for AccessLevel {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        match self {
            AccessLevel::Normal => f.write_str("normal"),
            AccessLevel::Protected => f.write_str("protected"),
            AccessLevel::ReadOnly => f.write_str("read_only"),
            AccessLevel::Hidden => f.write_str("hidden"),
        }
    }
}

#[derive(Debug, Error, Diagnostic)]
#[error("Arity mismatch for stored relation {name}: expect {expect_arity}, got {actual_arity}")]
#[diagnostic(code(eval::stored_rel_arity_mismatch))]
struct StoredRelArityMismatch {
    name: String,
    expect_arity: usize,
    actual_arity: usize,
    #[label]
    span: SourceSpan,
}

impl RelationHandle {
    pub(crate) fn raw_binding_map(&self) -> BTreeMap<Symbol, usize> {
        let mut ret = BTreeMap::new();
        for (i, col) in self.metadata.keys.iter().enumerate() {
            ret.insert(Symbol::new(col.name.clone(), Default::default()), i);
        }
        for (i, col) in self.metadata.non_keys.iter().enumerate() {
            ret.insert(
                Symbol::new(col.name.clone(), Default::default()),
                i + self.metadata.keys.len(),
            );
        }
        ret
    }
    pub(crate) fn has_triggers(&self) -> bool {
        !self.put_triggers.is_empty() || !self.rm_triggers.is_empty()
    }
    fn encode_key_prefix(&self, len: usize) -> Vec<u8> {
        let mut ret = Vec::with_capacity(4 + 4 * len + 10 * len);
        let prefix_bytes = self.id.0.to_be_bytes();
        ret.extend(prefix_bytes);
        ret
    }
    pub(crate) fn as_named_rows(&self, tx: &SessionTx<'_>) -> Result<NamedRows> {
        let rows: Vec<_> = self.scan_all(tx).try_collect()?;
        let mut headers = self
            .metadata
            .keys
            .iter()
            .map(|col| col.name.to_string())
            .collect_vec();
        headers.extend(
            self.metadata
                .non_keys
                .iter()
                .map(|col| col.name.to_string()),
        );
        Ok(NamedRows::new(headers, rows))
    }
    #[allow(dead_code)]
    pub(crate) fn amend_key_prefix(&self, data: &mut [u8]) {
        let prefix_bytes = self.id.0.to_be_bytes();
        data[0..8].copy_from_slice(&prefix_bytes);
    }
    pub(crate) fn choose_index(
        &self,
        arg_uses: &[IndexPositionUse],
        validity_query: bool,
    ) -> Option<(RelationHandle, Vec<usize>, bool)> {
        if self.indices.is_empty() {
            return None;
        }
        if *arg_uses.first().unwrap() == IndexPositionUse::Join {
            return None;
        }
        let mut max_prefix_len = 0;
        let required_positions = arg_uses
            .iter()
            .enumerate()
            .filter_map(|(i, pos_use)| {
                if *pos_use != IndexPositionUse::Ignored {
                    Some(i)
                } else {
                    None
                }
            })
            .collect_vec();
        let mut chosen = None;
        for (manifest, mapper) in self.indices.values() {
            if validity_query && *mapper.last().unwrap() != self.metadata.keys.len() - 1 {
                continue;
            }

            let mut cur_prefix_len = 0;
            for i in mapper {
                if arg_uses[*i] == IndexPositionUse::Join {
                    cur_prefix_len += 1;
                } else {
                    break;
                }
            }
            if cur_prefix_len > max_prefix_len {
                max_prefix_len = cur_prefix_len;
                let mut need_join = false;
                for need_pos in required_positions.iter() {
                    if !mapper.contains(need_pos) {
                        need_join = true;
                        break;
                    }
                }
                chosen = Some((manifest.clone(), mapper.clone(), need_join))
            }
        }
        chosen
    }
    pub(crate) fn encode_key_for_store(
        &self,
        tuple: &[DataValue],
        span: SourceSpan,
    ) -> Result<Vec<u8>> {
        let len = self.metadata.keys.len();
        ensure!(
            tuple.len() >= len,
            StoredRelArityMismatch {
                name: self.name.to_string(),
                expect_arity: self.arity(),
                actual_arity: tuple.len(),
                span
            }
        );
        let mut ret = self.encode_key_prefix(len);
        for val in &tuple[0..len] {
            ret.encode_datavalue(val);
        }
        Ok(ret)
    }
    pub(crate) fn encode_partial_key_for_store(&self, tuple: &[DataValue]) -> Vec<u8> {
        let mut ret = self.encode_key_prefix(tuple.len());
        for val in tuple {
            ret.encode_datavalue(val);
        }
        ret
    }
    pub(crate) fn encode_val_for_store(
        &self,
        tuple: &[DataValue],
        _span: SourceSpan,
    ) -> Result<Vec<u8>> {
        let start = self.metadata.keys.len();
        let len = self.metadata.non_keys.len();
        let mut ret = self.encode_key_prefix(len);
        tuple[start..]
            .serialize(&mut Serializer::new(&mut ret))
            .unwrap();
        Ok(ret)
    }
    pub(crate) fn encode_val_only_for_store(
        &self,
        tuple: &[DataValue],
        _span: SourceSpan,
    ) -> Result<Vec<u8>> {
        let mut ret = self.encode_key_prefix(tuple.len());
        tuple.serialize(&mut Serializer::new(&mut ret)).unwrap();
        Ok(ret)
    }
    pub(crate) fn ensure_compatible(
        &self,
        inp: &InputRelationHandle,
        op: crate::data::program::RelationOp,
    ) -> Result<()> {
        use crate::data::program::RelationOp;
        let is_remove_or_update =
            matches!(op, RelationOp::Rm | RelationOp::Delete | RelationOp::Update);
        let InputRelationHandle { metadata, .. } = inp;
        // check that every given key is found and compatible
        for col in metadata.keys.iter().chain(self.metadata.non_keys.iter()) {
            self.metadata.compatible_with_col(col)?
        }
        // check that every key is provided or has default
        let n = self.metadata.keys.len();
        for (i, col) in self.metadata.keys.iter().enumerate() {
            // mnestic fork, bitemporality 4c: on a bitemporal relation the
            // ops that target the CURRENT belief (:update, :ensure,
            // :ensure_not) must not bind the vt column — the engine resolves
            // it — so it is not required of their input.
            if self.has_txtime()
                && !self.is_tt_only()
                && i == n - 2
                && matches!(
                    op,
                    RelationOp::Update | RelationOp::Ensure | RelationOp::EnsureNot
                )
            {
                continue;
            }
            metadata.satisfied_by_required_col(col)?;
        }
        if !is_remove_or_update {
            for col in &self.metadata.non_keys {
                metadata.satisfied_by_required_col(col)?;
            }
        }
        Ok(())
    }
}

/// Enforce the temporal-axis rule at `:create` time (mnestic fork,
/// bitemporality step 3; `docs/specs/bitemporality.md` §4/§13.1): temporal
/// axes are the trailing key columns in the fixed order vt-then-tt, at most
/// one of each. `TxTime` is new (no shipped uses), so malformed declarations
/// fail HERE, loudly, with the corrected declaration in the message —
/// deliberately stricter than `Validity`'s shipped query-time-only check.
fn validate_temporal_axes(input_meta: &InputRelationHandle) -> Result<()> {
    use crate::data::relation::{ColType, ColumnDef};

    let keys = &input_meta.metadata.keys;
    let non_keys = &input_meta.metadata.non_keys;
    let is_tt = |c: &&ColumnDef| matches!(c.typing.coltype, ColType::TxTime);
    let is_vt = |c: &&ColumnDef| matches!(c.typing.coltype, ColType::Validity);

    let tt_in_keys = keys.iter().filter(is_tt).count();
    let tt_in_vals = non_keys.iter().filter(is_tt).count();
    if tt_in_keys == 0 && tt_in_vals == 0 {
        return Ok(());
    }

    // The copy-pasteable corrected declaration: non-temporal keys in declared
    // order, then the (single) Validity, then the (single) TxTime, then the
    // non-temporal value columns. Defaults are omitted from the rendering.
    let corrected = {
        let plain_keys = keys
            .iter()
            .filter(|c| !is_tt(c) && !is_vt(c))
            .map(|c| format!("{}: {}", c.name, c.typing))
            .collect::<Vec<_>>();
        let vt = keys
            .iter()
            .chain(non_keys.iter())
            .find(|c| is_vt(c))
            .map(|c| format!("{}: {}", c.name, c.typing));
        let tt = keys
            .iter()
            .chain(non_keys.iter())
            .find(|c| is_tt(c))
            .map(|c| format!("{}: TxTime", c.name));
        let mut key_parts = plain_keys;
        key_parts.extend(vt);
        key_parts.extend(tt);
        let val_parts = non_keys
            .iter()
            .filter(|c| !is_tt(c))
            .map(|c| format!("{}: {}", c.name, c.typing))
            .collect::<Vec<_>>();
        if val_parts.is_empty() {
            format!(
                ":create {} {{{}}}",
                input_meta.name.name,
                key_parts.join(", ")
            )
        } else {
            format!(
                ":create {} {{{} => {}}}",
                input_meta.name.name,
                key_parts.join(", "),
                val_parts.join(", ")
            )
        }
    };

    #[derive(Debug, Error, Diagnostic)]
    #[error("invalid temporal-axis declaration: {reason}")]
    #[diagnostic(
        code(eval::invalid_temporal_axes),
        help("temporal axes must be the trailing key columns, in the order vt (Validity) then tt (TxTime), at most one of each; corrected declaration: `{corrected}`")
    )]
    struct InvalidTemporalAxes {
        reason: String,
        corrected: String,
        #[label]
        span: SourceSpan,
    }
    let err = |reason: &str| InvalidTemporalAxes {
        reason: reason.to_string(),
        corrected: corrected.clone(),
        span: input_meta.span,
    };

    if input_meta.name.is_temp_store_name() {
        bail!(err("TxTime is not supported on transaction-temp (`_`-prefixed) relations — temp stores have no commit clock"));
    }
    if tt_in_vals > 0 {
        bail!(err("TxTime must be a key column, not a value column"));
    }
    if tt_in_keys > 1 {
        bail!(err("at most one TxTime column is allowed"));
    }
    if keys
        .iter()
        .find(is_tt)
        .expect("tt_in_keys == 1")
        .typing
        .nullable
    {
        bail!(err(
            "TxTime cannot be nullable (it is engine-assigned at every commit)"
        ));
    }
    let vt_in_keys = keys.iter().filter(is_vt).count();
    if vt_in_keys > 1 {
        bail!(err(
            "at most one Validity column is allowed when TxTime is declared"
        ));
    }
    if keys.iter().any(|c| is_vt(&&c.clone()) && c.typing.nullable) {
        bail!(err(
            "the Validity axis cannot be nullable when TxTime is declared (the two-level resolution has no semantics for a null vt)"
        ));
    }
    let n = keys.len();
    if !matches!(keys[n - 1].typing.coltype, ColType::TxTime) {
        bail!(err("TxTime must be the last key column"));
    }
    if vt_in_keys == 1 && (n < 2 || !matches!(keys[n - 2].typing.coltype, ColType::Validity)) {
        bail!(err(
            "Validity must immediately precede TxTime (the vt-then-tt trailing pair)"
        ));
    }
    Ok(())
}

/// How a read resolves against a relation's temporal axes (mnestic fork).
#[derive(Debug, Clone, Copy)]
pub(crate) enum TemporalRead {
    /// no temporal machinery: plain scan
    Plain,
    /// single trailing-axis skip-scan at the point (vt relations with `@`,
    /// and tt-only relations — where the point is on the tt axis)
    AsOf(ValidityTs),
    /// two-level (vt, tt) resolution on a bitemporal relation
    Bitemporal {
        vt: Option<ValidityTs>,
        tt: ValidityTs,
    },
}

#[derive(Debug, Clone, Eq, PartialEq, serde_derive::Serialize, serde_derive::Deserialize)]
pub(crate) struct InputRelationHandle {
    pub(crate) name: Symbol,
    pub(crate) metadata: StoredRelationMetadata,
    pub(crate) key_bindings: Vec<Symbol>,
    pub(crate) dep_bindings: Vec<Symbol>,
    pub(crate) span: SourceSpan,
}

impl Debug for RelationHandle {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        write!(f, "Relation<{}>", self.name)
    }
}

#[derive(thiserror::Error, miette::Diagnostic, Debug)]
#[error("Cannot deserialize relation")]
#[diagnostic(code(deser::relation))]
#[diagnostic(help(
    "This could indicate a bug, or you are using an incompatible DB version. \
Consider file a bug report."
))]
pub(crate) struct RelationDeserError;

impl RelationHandle {
    /// Whether this relation is tt-stamped (its last key column is `TxTime`;
    /// mnestic fork, bitemporality). Guaranteed by `validate_temporal_axes`
    /// to be the only possible TxTime position.
    #[inline]
    pub(crate) fn has_txtime(&self) -> bool {
        matches!(
            self.metadata.keys.last().map(|c| &c.typing.coltype),
            Some(crate::data::relation::ColType::TxTime)
        )
    }

    /// tt-only (system-versioned): tt-stamped with no vt axis.
    #[inline]
    pub(crate) fn is_tt_only(&self) -> bool {
        self.has_txtime() && {
            let n = self.metadata.keys.len();
            n < 2
                || !matches!(
                    self.metadata.keys[n - 2].typing.coltype,
                    crate::data::relation::ColType::Validity
                )
        }
    }

    /// Search-index identity omits the engine-assigned TxTime axis. Physical
    /// row offsets and base storage encoding still use the complete key schema.
    #[inline]
    pub(crate) fn index_key_len(&self) -> usize {
        self.metadata.keys.len() - usize::from(self.is_tt_only())
    }

    /// Resolve a search hit's logical identity to its current asserted row.
    /// Plain relations retain their existing point-read path.
    #[inline]
    pub(crate) fn get_current(&self, tx: &SessionTx<'_>, key: &[DataValue]) -> Result<Option<Tuple>> {
        if self.is_tt_only() {
            use crate::data::memcmp::MemCmpEncoder;
            let prefix_len = key.len().min(self.metadata.keys.len());
            let prefix_encoded = (&key[..prefix_len]).encode_as_key(self.id);
            let mut upper_encoded = Vec::with_capacity(prefix_encoded.len() + 1);
            upper_encoded.extend_from_slice(&prefix_encoded);
            upper_encoded.encode_datavalue(&DataValue::Bot);
            let valid_at = crate::data::functions::MAX_VALIDITY_TS;
            if self.is_temp {
                tx.temp_store_tx
                    .range_skip_scan_tuple(&prefix_encoded, &upper_encoded, valid_at)
                    .next()
                    .transpose()
            } else {
                tx.store_tx
                    .range_skip_scan_tuple(&prefix_encoded, &upper_encoded, valid_at)
                    .next()
                    .transpose()
            }
        } else {
            self.get(tx, key)
        }
    }

    #[inline]
    pub(crate) fn get_current_batch(&self, tx: &SessionTx<'_>, keys: &[&[DataValue]]) -> Result<Vec<Option<Tuple>>> {
        if !self.is_tt_only() {
            return self.get_batch(tx, keys);
        }
        if keys.len() <= 1 {
            return keys.iter().map(|key| self.get_current(tx, key)).collect();
        }
        // One storage iterator serves every probe instead of one per key
        // (mnestic fork). Bounds match `get_current` exactly.
        use crate::data::memcmp::MemCmpEncoder;
        let bounds: Vec<(Vec<u8>, Vec<u8>)> = keys
            .iter()
            .map(|key| {
                let prefix_len = key.len().min(self.metadata.keys.len());
                let lower = (&key[..prefix_len]).encode_as_key(self.id);
                let mut upper = Vec::with_capacity(lower.len() + 1);
                upper.extend_from_slice(&lower);
                upper.encode_datavalue(&DataValue::Bot);
                (lower, upper)
            })
            .collect();
        let rel_upper = Tuple::default().encode_as_key(self.id.next());
        let valid_at = crate::data::functions::MAX_VALIDITY_TS;
        if self.is_temp {
            tx.temp_store_tx.multi_skip_first(&rel_upper, &bounds, valid_at)
        } else {
            tx.store_tx.multi_skip_first(&rel_upper, &bounds, valid_at)
        }
    }

    /// Raw-key variant of `get_current_batch` for HNSW layout v2: accepts
    /// pre-encoded memcmp base tuple keys (without `RelationId`), avoiding
    /// `DataValue` decode/re-encode on the search hot path.
    #[inline]
    pub(crate) fn get_current_batch_raw(
        &self,
        tx: &SessionTx<'_>,
        raw_tuple_keys: &[&[u8]],
    ) -> Result<Vec<Option<Tuple>>> {
        if raw_tuple_keys.is_empty() {
            return Ok(Vec::new());
        }
        if !self.is_tt_only() {
            if raw_tuple_keys.len() == 1 {
                let mut key_data =
                    Vec::with_capacity(ENCODED_KEY_MIN_LEN + raw_tuple_keys[0].len());
                key_data.extend_from_slice(&self.id.0.to_be_bytes());
                key_data.extend_from_slice(raw_tuple_keys[0]);
                let v = if self.is_temp {
                    tx.temp_store_tx.get(&key_data, false)?
                } else {
                    tx.store_tx.get(&key_data, false)?
                };
                let t = v
                    .map(|val| try_decode_tuple_from_kv(&key_data, &val, Some(self.arity())))
                    .transpose()?;
                return Ok(vec![t]);
            }
            let encoded: Vec<Vec<u8>> = raw_tuple_keys
                .iter()
                .map(|raw| {
                    let mut buf = Vec::with_capacity(ENCODED_KEY_MIN_LEN + raw.len());
                    buf.extend_from_slice(&self.id.0.to_be_bytes());
                    buf.extend_from_slice(raw);
                    buf
                })
                .collect();
            let raw = if self.is_temp {
                tx.temp_store_tx.multi_get(&encoded, false)?
            } else {
                tx.store_tx.multi_get(&encoded, false)?
            };
            return raw
                .into_iter()
                .zip(encoded.iter())
                .map(|(v, k)| {
                    v.map(|val| try_decode_tuple_from_kv(k, &val, Some(self.arity())))
                        .transpose()
                })
                .collect();
        }
        use crate::data::memcmp::MemCmpEncoder;
        let valid_at = crate::data::functions::MAX_VALIDITY_TS;
        if raw_tuple_keys.len() == 1 {
            let mut lower = Vec::with_capacity(ENCODED_KEY_MIN_LEN + raw_tuple_keys[0].len());
            lower.extend_from_slice(&self.id.0.to_be_bytes());
            lower.extend_from_slice(raw_tuple_keys[0]);
            let mut upper = Vec::with_capacity(lower.len() + 1);
            upper.extend_from_slice(&lower);
            upper.encode_datavalue(&DataValue::Bot);
            let t = if self.is_temp {
                tx.temp_store_tx
                    .range_skip_scan_tuple(&lower, &upper, valid_at)
                    .next()
                    .transpose()?
            } else {
                tx.store_tx
                    .range_skip_scan_tuple(&lower, &upper, valid_at)
                    .next()
                    .transpose()?
            };
            return Ok(vec![t]);
        }
        let bounds: Vec<(Vec<u8>, Vec<u8>)> = raw_tuple_keys
            .iter()
            .map(|raw| {
                let mut lower = Vec::with_capacity(ENCODED_KEY_MIN_LEN + raw.len());
                lower.extend_from_slice(&self.id.0.to_be_bytes());
                lower.extend_from_slice(raw);
                let mut upper = Vec::with_capacity(lower.len() + 1);
                upper.extend_from_slice(&lower);
                upper.encode_datavalue(&DataValue::Bot);
                (lower, upper)
            })
            .collect();
        let rel_upper = Tuple::default().encode_as_key(self.id.next());
        if self.is_temp {
            tx.temp_store_tx
                .multi_skip_first(&rel_upper, &bounds, valid_at)
        } else {
            tx.store_tx.multi_skip_first(&rel_upper, &bounds, valid_at)
        }
    }

    /// Current-belief corpus for search builds and exact-search fallback.
    pub(crate) fn scan_current<'a>(&self, tx: &'a SessionTx<'_>) -> Box<dyn Iterator<Item = Result<Tuple>> + 'a> {
        if self.is_tt_only() {
            Box::new(self.skip_scan_all(tx, crate::data::functions::MAX_VALIDITY_TS))
        } else {
            Box::new(self.scan_all(tx))
        }
    }

    /// `scan_current` for one-pass index backfills: block-cached backends do
    /// not keep the scanned blocks, so a backfill does not evict the working
    /// set of concurrent readers and writers (mnestic fork).
    pub(crate) fn scan_current_uncached<'a>(
        &self,
        tx: &'a SessionTx<'_>,
    ) -> Box<dyn Iterator<Item = Result<Tuple>> + 'a> {
        let lower = Tuple::default().encode_as_key(self.id);
        let upper = Tuple::default().encode_as_key(self.id.next());
        let valid_at = crate::data::functions::MAX_VALIDITY_TS;
        match (self.is_temp, self.is_tt_only()) {
            (true, true) => tx.temp_store_tx.range_skip_scan_tuple_uncached(&lower, &upper, valid_at),
            (true, false) => tx.temp_store_tx.range_scan_tuple_uncached(&lower, &upper),
            (false, true) => tx.store_tx.range_skip_scan_tuple_uncached(&lower, &upper, valid_at),
            (false, false) => tx.store_tx.range_scan_tuple_uncached(&lower, &upper),
        }
    }

    /// After `::history_gc`, an as-of read below the persisted floor would
    /// silently return a post-hoc reconstruction as if it were the historical
    /// belief — error instead (mnestic fork, bitemporality step 5).
    pub(crate) fn check_tt_gc_floor(&self, tt: Option<ValidityTs>, span: SourceSpan) -> Result<()> {
        if let (Some(t), Some(floor)) = (tt, self.tt_gc_floor) {
            if t.0 .0 < floor {
                #[derive(Debug, Error, Diagnostic)]
                #[error("as-of read below the ::history_gc floor of relation {0} ({1} < {2})")]
                #[diagnostic(
                    code(eval::txtime_below_gc_floor),
                    help("records below the floor were garbage-collected; the belief at that time is no longer reconstructible")
                )]
                struct BelowGcFloor(String, i64, i64, #[label] SourceSpan);
                bail!(BelowGcFloor(self.name.to_string(), t.0 .0, floor, span));
            }
        }
        Ok(())
    }

    /// Resolve a read's temporal selectors against this relation's axes
    /// (mnestic fork, bitemporality steps 4a/4b; spec §4 semantics table).
    /// On tt-only relations the tt axis DEFAULTS to end-of-tt-time — the
    /// default read is the current state, so adding a `tt: TxTime` column
    /// changes no existing query's results (the migration invariant); only an
    /// explicit `@ (tt: …)` reaches history. On bitemporal relations the vt
    /// axis keeps its shipped semantics (no selector = every vt record,
    /// resolved to the belief at T) and the tt axis defaults to current
    /// belief — the same invariant, two axes.
    pub(crate) fn resolve_temporal_read(
        &self,
        vt: Option<ValidityTs>,
        tt: Option<ValidityTs>,
        span: SourceSpan,
    ) -> Result<TemporalRead> {
        use crate::data::functions::MAX_VALIDITY_TS;
        if self.has_txtime() {
            if self.is_tt_only() {
                if vt.is_some() {
                    #[derive(Debug, Error, Diagnostic)]
                    #[error("relation {0} is system-versioned: it has no valid-time axis")]
                    #[diagnostic(
                        code(eval::txtime_no_vt_axis),
                        help("select transaction time with `@ (tt: …)`; bare `@ E` always means valid time")
                    )]
                    struct NoVtAxis(String, #[label] SourceSpan);
                    bail!(NoVtAxis(self.name.to_string(), span));
                }
                self.check_tt_gc_floor(tt, span)?;
                Ok(TemporalRead::AsOf(tt.unwrap_or(MAX_VALIDITY_TS)))
            } else {
                // Bitemporal (step 4b): the two-level resolution. No vt
                // selector = every vt record (resolve-groups); a vt selector
                // = the single belief per key (resolve-key). tt defaults to
                // current belief.
                self.check_tt_gc_floor(tt, span)?;
                Ok(TemporalRead::Bitemporal {
                    vt,
                    tt: tt.unwrap_or(MAX_VALIDITY_TS),
                })
            }
        } else {
            if tt.is_some() {
                #[derive(Debug, Error, Diagnostic)]
                #[error("relation {0} has no transaction-time axis")]
                #[diagnostic(
                    code(eval::txtime_no_tt_axis),
                    help("declare a trailing `tt: TxTime` key column to make the relation transaction-time-stamped")
                )]
                struct NoTtAxis(String, #[label] SourceSpan);
                bail!(NoTtAxis(self.name.to_string(), span));
            }
            match vt {
                None => Ok(TemporalRead::Plain),
                Some(v) => {
                    if self.metadata.keys.last().map(|c| &c.typing.coltype)
                        != Some(&crate::data::relation::ColType::Validity)
                        || self.metadata.keys.last().unwrap().typing.nullable
                    {
                        bail!(crate::query::ra::InvalidTimeTravelScanning(
                            self.name.to_string(),
                            span
                        ));
                    }
                    Ok(TemporalRead::AsOf(v))
                }
            }
        }
    }

    pub(crate) fn arity(&self) -> usize {
        self.metadata.non_keys.len() + self.metadata.keys.len()
    }
    pub(crate) fn decode(data: &[u8]) -> Result<Self> {
        Ok(rmp_serde::from_slice(data).map_err(|e| {
            error!(
                "Cannot deserialize relation metadata from bytes: {:x?}, {:?}",
                data, e
            );
            RelationDeserError
        })?)
    }
    pub(crate) fn scan_all<'a>(
        &self,
        tx: &'a SessionTx<'_>,
    ) -> impl Iterator<Item = Result<Tuple>> + 'a {
        if let Some(view) = &self.hnsw_view {
            return itertools::Either::Left(crate::runtime::hnsw::v1_view::view_range(
                self,
                view,
                tx,
                &[],
                &[DataValue::Bot],
            ));
        }
        let lower = Tuple::default().encode_as_key(self.id);
        let upper = Tuple::default().encode_as_key(self.id.next());
        itertools::Either::Right(if self.is_temp {
            tx.temp_store_tx.range_scan_tuple(&lower, &upper)
        } else {
            tx.store_tx.range_scan_tuple(&lower, &upper)
        })
    }

    pub(crate) fn skip_scan_all<'a>(
        &self,
        tx: &'a SessionTx<'_>,
        valid_at: ValidityTs,
    ) -> impl Iterator<Item = Result<Tuple>> + 'a {
        if self.hnsw_view.is_some() {
            // An index relation has no validity column.
            return itertools::Either::Left(self.scan_all(tx));
        }
        let lower = Tuple::default().encode_as_key(self.id);
        let upper = Tuple::default().encode_as_key(self.id.next());
        itertools::Either::Right(if self.is_temp {
            tx.temp_store_tx
                .range_skip_scan_tuple(&lower, &upper, valid_at)
        } else {
            tx.store_tx.range_skip_scan_tuple(&lower, &upper, valid_at)
        })
    }

    pub(crate) fn get(&self, tx: &SessionTx<'_>, key: &[DataValue]) -> Result<Option<Tuple>> {
        if let Some(view) = &self.hnsw_view {
            return crate::runtime::hnsw::v1_view::view_get(self, view, tx, key);
        }
        let key_data = key.encode_as_key(self.id);
        if self.is_temp {
            tx.temp_store_tx
                .get(&key_data, false)?
                .map(|val_data| try_decode_tuple_from_kv(&key_data, &val_data, Some(self.arity())))
                .transpose()
        } else {
            tx.store_tx
                .get(&key_data, false)?
                .map(|val_data| try_decode_tuple_from_kv(&key_data, &val_data, Some(self.arity())))
                .transpose()
        }
    }

    /// Batched point lookups (mnestic fork): encode all keys and serve them
    /// through one `StoreTx::multi_get` — a true RocksDB `MultiGet` on the
    /// snapshot read path (shared filter probes, batched block reads).
    /// Returns one entry per key, in order.
    pub(crate) fn get_batch(
        &self,
        tx: &SessionTx<'_>,
        keys: &[&[DataValue]],
    ) -> Result<Vec<Option<Tuple>>> {
        if self.hnsw_view.is_some() {
            return keys.iter().map(|k| self.get(tx, k)).collect();
        }
        let encoded: Vec<Vec<u8>> = keys.iter().map(|k| k.encode_as_key(self.id)).collect();
        let raw = if self.is_temp {
            tx.temp_store_tx.multi_get(&encoded, false)?
        } else {
            tx.store_tx.multi_get(&encoded, false)?
        };
        raw.into_iter()
            .zip(encoded.iter())
            .map(|(v, k)| {
                v.map(|val| try_decode_tuple_from_kv(k, &val, Some(self.arity())))
                    .transpose()
            })
            .collect()
    }

    pub(crate) fn get_val_only(
        &self,
        tx: &SessionTx<'_>,
        key: &[DataValue],
    ) -> Result<Option<Tuple>> {
        if self.hnsw_view.is_some() {
            let nkeys = self.metadata.keys.len();
            return Ok(self.get(tx, key)?.map(|row| row[nkeys..].to_vec()));
        }
        let key_data = key.encode_as_key(self.id);
        if self.is_temp {
            tx.temp_store_tx
                .get(&key_data, false)?
                .map(|val_data| try_decode_val_only(&key_data, &val_data))
                .transpose()
        } else {
            tx.store_tx
                .get(&key_data, false)?
                .map(|val_data| try_decode_val_only(&key_data, &val_data))
                .transpose()
        }
    }

    pub(crate) fn exists(&self, tx: &SessionTx<'_>, key: &[DataValue]) -> Result<bool> {
        if self.hnsw_view.is_some() {
            return Ok(self.get(tx, key)?.is_some());
        }
        let key_data = key.encode_as_key(self.id);
        if self.is_temp {
            tx.temp_store_tx.exists(&key_data, false)
        } else {
            tx.store_tx.exists(&key_data, false)
        }
    }

    pub(crate) fn scan_prefix<'a>(
        &self,
        tx: &'a SessionTx<'_>,
        prefix: &Tuple,
    ) -> impl Iterator<Item = Result<Tuple>> + 'a {
        let mut lower = prefix.clone();
        lower.truncate(self.metadata.keys.len());
        let mut upper = lower.clone();
        upper.push(DataValue::Bot);
        if let Some(view) = &self.hnsw_view {
            return itertools::Either::Left(crate::runtime::hnsw::v1_view::view_range(
                self, view, tx, &lower, &upper,
            ));
        }
        let prefix_encoded = lower.encode_as_key(self.id);
        let upper_encoded = upper.encode_as_key(self.id);
        itertools::Either::Right(if self.is_temp {
            tx.temp_store_tx
                .range_scan_tuple(&prefix_encoded, &upper_encoded)
        } else {
            tx.store_tx
                .range_scan_tuple(&prefix_encoded, &upper_encoded)
        })
    }

    pub(crate) fn scan_prefix_raw<'a>(
        &self,
        tx: &'a SessionTx<'_>,
        prefix: &Tuple,
    ) -> Box<dyn Iterator<Item = Result<(Vec<u8>, Vec<u8>)>> + 'a> {
        let mut lower = prefix.clone();
        lower.truncate(self.metadata.keys.len());
        let mut upper = lower.clone();
        upper.push(DataValue::Bot);
        let prefix_encoded = lower.encode_as_key(self.id);
        let upper_encoded = upper.encode_as_key(self.id);
        if self.is_temp {
            tx.temp_store_tx.range_scan(&prefix_encoded, &upper_encoded)
        } else {
            tx.store_tx.range_scan(&prefix_encoded, &upper_encoded)
        }
    }

    /// [`Self::scan_prefix_raw`] without copying each row (mnestic fork;
    /// write-path plan, D3). `visit` gets each row's full key, the part of
    /// that key after the encoded `prefix`, and its value, as borrowed slices,
    /// and stops the scan by returning `Ok(false)`.
    pub(crate) fn scan_prefix_raw_visit(
        &self,
        tx: &SessionTx<'_>,
        prefix: &Tuple,
        visit: &mut dyn FnMut(&[u8], &[u8], &[u8]) -> Result<bool>,
    ) -> Result<()> {
        let mut lower = prefix.clone();
        lower.truncate(self.metadata.keys.len());
        let mut upper = lower.clone();
        upper.push(DataValue::Bot);
        let prefix_encoded = lower.encode_as_key(self.id);
        let upper_encoded = upper.encode_as_key(self.id);
        let skip = prefix_encoded.len();
        // Every key in [encode(p), encode(p ++ [Bot])) starts with encode(p):
        // a key that differs earlier sorts below the lower bound or at or
        // above the upper one.
        let mut lend = |k: &[u8], v: &[u8]| -> Result<bool> {
            match k.get(skip..) {
                Some(suffix) if k.starts_with(&prefix_encoded) => visit(k, suffix, v),
                _ => bail!("corrupt key in prefix scan of {}", self.name),
            }
        };
        if self.is_temp {
            tx.temp_store_tx
                .range_visit(&prefix_encoded, &upper_encoded, &mut lend)
        } else {
            tx.store_tx
                .range_visit(&prefix_encoded, &upper_encoded, &mut lend)
        }
    }

    /// Two-level bitemporal scans (mnestic fork, step 4b): whole relation.
    pub(crate) fn bitemporal_scan_all<'a>(
        &self,
        tx: &'a SessionTx<'_>,
        vt_at: Option<ValidityTs>,
        tt_at: ValidityTs,
    ) -> impl Iterator<Item = Result<Tuple>> + 'a {
        let lower = Tuple::default().encode_as_key(self.id);
        let upper = Tuple::default().encode_as_key(self.id.next());
        tx.store_tx
            .range_bitemporal_scan_tuple(&lower, &upper, vt_at, tt_at)
    }

    /// Two-level bitemporal scan narrowed to a key prefix (step 4b).
    pub(crate) fn bitemporal_scan_prefix<'a>(
        &self,
        tx: &'a SessionTx<'_>,
        prefix: &Tuple,
        vt_at: Option<ValidityTs>,
        tt_at: ValidityTs,
    ) -> impl Iterator<Item = Result<Tuple>> + 'a {
        let mut lower = prefix.clone();
        lower.truncate(self.metadata.keys.len());
        let mut upper = lower.clone();
        upper.push(DataValue::Bot);
        let prefix_encoded = lower.encode_as_key(self.id);
        let upper_encoded = upper.encode_as_key(self.id);
        tx.store_tx
            .range_bitemporal_scan_tuple(&prefix_encoded, &upper_encoded, vt_at, tt_at)
    }

    pub(crate) fn skip_scan_prefix<'a>(
        &self,
        tx: &'a SessionTx<'_>,
        prefix: &Tuple,
        valid_at: ValidityTs,
    ) -> impl Iterator<Item = Result<Tuple>> + 'a {
        if self.hnsw_view.is_some() {
            return itertools::Either::Left(self.scan_prefix(tx, prefix));
        }
        let mut lower = prefix.clone();
        lower.truncate(self.metadata.keys.len());
        let mut upper = lower.clone();
        upper.push(DataValue::Bot);
        let prefix_encoded = lower.encode_as_key(self.id);
        let upper_encoded = upper.encode_as_key(self.id);
        itertools::Either::Right(if self.is_temp {
            tx.temp_store_tx
                .range_skip_scan_tuple(&prefix_encoded, &upper_encoded, valid_at)
        } else {
            tx.store_tx
                .range_skip_scan_tuple(&prefix_encoded, &upper_encoded, valid_at)
        })
    }

    pub(crate) fn scan_bounded_prefix<'a>(
        &self,
        tx: &'a SessionTx<'_>,
        prefix: &[DataValue],
        lower: &[DataValue],
        upper: &[DataValue],
    ) -> impl Iterator<Item = Result<Tuple>> + 'a {
        let mut lower_t = prefix.to_vec();
        lower_t.extend_from_slice(lower);
        let mut upper_t = prefix.to_vec();
        upper_t.extend_from_slice(upper);
        upper_t.push(DataValue::Bot);
        if let Some(view) = &self.hnsw_view {
            return itertools::Either::Left(crate::runtime::hnsw::v1_view::view_range(
                self, view, tx, &lower_t, &upper_t,
            ));
        }
        let lower_encoded = lower_t.encode_as_key(self.id);
        let upper_encoded = upper_t.encode_as_key(self.id);
        itertools::Either::Right(if self.is_temp {
            tx.temp_store_tx
                .range_scan_tuple(&lower_encoded, &upper_encoded)
        } else {
            tx.store_tx.range_scan_tuple(&lower_encoded, &upper_encoded)
        })
    }
    pub(crate) fn skip_scan_bounded_prefix<'a>(
        &self,
        tx: &'a SessionTx<'_>,
        prefix: &Tuple,
        lower: &[DataValue],
        upper: &[DataValue],
        valid_at: ValidityTs,
    ) -> impl Iterator<Item = Result<Tuple>> + 'a {
        if self.hnsw_view.is_some() {
            return itertools::Either::Left(self.scan_bounded_prefix(tx, prefix, lower, upper));
        }
        let mut lower_t = prefix.clone();
        lower_t.extend_from_slice(lower);
        let mut upper_t = prefix.clone();
        upper_t.extend_from_slice(upper);
        upper_t.push(DataValue::Bot);
        let lower_encoded = lower_t.encode_as_key(self.id);
        let upper_encoded = upper_t.encode_as_key(self.id);
        itertools::Either::Right(if self.is_temp {
            tx.temp_store_tx
                .range_skip_scan_tuple(&lower_encoded, &upper_encoded, valid_at)
        } else {
            tx.store_tx
                .range_skip_scan_tuple(&lower_encoded, &upper_encoded, valid_at)
        })
    }
}

const DEFAULT_SIZE_HINT: usize = 16;

#[derive(Debug, Error, Diagnostic)]
#[error("corrupt value blob for key {key}: {reason}")]
#[diagnostic(
    code(eval::corrupt_value_blob),
    help("run `::repair_corrupt <relation>` to remove unreadable rows, then `::reindex <relation>` for indexed relations; if startup logged a relation-id collision, do NOT repair those relations — restore the original backup into a fresh store")
)]
struct CorruptValueBlob {
    key: String,
    reason: String,
}

fn decode_val_blob(val: &[u8], key: impl FnOnce() -> String) -> Result<Vec<DataValue>> {
    let Some(encoded) = val.get(ENCODED_KEY_MIN_LEN..) else {
        return Err(CorruptValueBlob {
            key: key(),
            reason: format!(
                "value is {} bytes; expected at least {ENCODED_KEY_MIN_LEN}",
                val.len()
            ),
        }
        .into());
    };
    rmp_serde::from_slice(encoded).map_err(|error| {
        CorruptValueBlob {
            key: key(),
            reason: error.to_string(),
        }
        .into()
    })
}

fn encoded_key_label(key: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(key.len() * 2);
    for &b in key {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

/// Decode tuple from key-value pairs. Used for customizing storage
/// in trait [`StoreTx`](crate::StoreTx).
#[inline]
pub fn decode_tuple_from_kv(key: &[u8], val: &[u8], size_hint: Option<usize>) -> Tuple {
    try_decode_tuple_from_kv(key, val, size_hint).expect("stored value blob must decode")
}

/// Fallible decoder for storage implementations and engine read paths.
pub fn try_decode_tuple_from_kv(key: &[u8], val: &[u8], size_hint: Option<usize>) -> Result<Tuple> {
    let mut tup = decode_tuple_from_key(key, size_hint.unwrap_or(DEFAULT_SIZE_HINT));
    try_extend_tuple_from_v(&mut tup, val)?;
    Ok(tup)
}

pub fn extend_tuple_from_v(key: &mut Tuple, val: &[u8]) {
    try_extend_tuple_from_v(key, val).expect("stored value blob must decode");
}

pub(crate) fn try_extend_tuple_from_v(key: &mut Tuple, val: &[u8]) -> Result<()> {
    if !val.is_empty() {
        let vals = decode_val_blob(val, || format!("tuple {key:?}"))?;
        key.extend(vals);
    }
    Ok(())
}

pub(crate) fn try_decode_val_only(key: &[u8], val: &[u8]) -> Result<Tuple> {
    if val.is_empty() {
        Ok(Vec::new())
    } else {
        decode_val_blob(val, || encoded_key_label(key))
    }
}

#[derive(Debug, Error, Diagnostic)]
#[error("index {0} for relation {1} already exists")]
#[diagnostic(code(tx::index_already_exists))]
pub(crate) struct IndexAlreadyExists(String, String);

#[derive(Debug, Diagnostic, Error)]
#[error("Cannot create relation {0} as one with the same name already exists")]
#[diagnostic(code(eval::rel_name_conflict))]
struct RelNameConflictError(String);

impl<'a> SessionTx<'a> {
    pub(crate) fn relation_exists(&self, name: &str) -> Result<bool> {
        let key = DataValue::from(name);
        let encoded = vec![key].encode_as_key(RelationId::SYSTEM);
        if name.starts_with('_') {
            self.temp_store_tx.exists(&encoded, false)
        } else {
            self.store_tx.exists(&encoded, false)
        }
    }
    /// Bail if `rel` is tt-stamped: triggers and secondary/search indexes are
    /// not yet supported on TxTime relations (mnestic fork, bitemporality
    /// step 3 — buffered commit-time stamping is incompatible with
    /// statement-time trigger/index maintenance; B-tree index support is
    /// step 5, `docs/specs/bitemporality.md` §8).
    fn reject_txtime_relation(rel: &RelationHandle, what: &str) -> Result<()> {
        if rel.has_txtime() {
            #[derive(Debug, Error, Diagnostic)]
            #[error("{0} is not supported on TxTime (transaction-time) relations: {1} (statement-time index/trigger maintenance is incompatible with buffered commit-time stamping; revisit on real pull)")]
            #[diagnostic(code(eval::txtime_unsupported_op))]
            struct TxTimeUnsupported(String, String);
            bail!(TxTimeUnsupported(what.to_string(), rel.name.to_string()));
        }
        Ok(())
    }

    pub(crate) fn set_relation_triggers(
        &mut self,
        name: &Symbol,
        puts: &[String],
        rms: &[String],
        replaces: &[String],
    ) -> Result<()> {
        if name.name.starts_with('_') {
            bail!("Cannot set triggers for temp store")
        }
        let mut original = self.get_relation(name, true)?;
        if original.has_txtime() {
            if !original.is_tt_only() {
                Self::reject_txtime_relation(&original, "::set_triggers")?;
            }
            if !replaces.is_empty() {
                Self::reject_txtime_relation(&original, "::set_triggers on replace")?;
            }
        }
        if original.access_level < AccessLevel::Protected {
            bail!(InsufficientAccessLevel(
                original.name.to_string(),
                "set triggers".to_string(),
                original.access_level
            ))
        }
        original.put_triggers = puts.to_vec();
        original.rm_triggers = rms.to_vec();
        original.replace_triggers = replaces.to_vec();

        let name_key =
            vec![DataValue::Str(original.name.clone())].encode_as_key(RelationId::SYSTEM);

        let mut meta_val = vec![];
        original
            .serialize(&mut Serializer::new(&mut meta_val).with_struct_map())
            .unwrap();
        self.store_tx.put(&name_key, &meta_val)?;

        Ok(())
    }
    pub(crate) fn create_relation(
        &mut self,
        input_meta: InputRelationHandle,
    ) -> Result<RelationHandle> {
        self.create_relation_with_visibility(input_meta, true)
    }

    fn create_relation_with_visibility(
        &mut self,
        input_meta: InputRelationHandle,
        publish: bool,
    ) -> Result<RelationHandle> {
        validate_temporal_axes(&input_meta)?;
        let key = DataValue::Str(input_meta.name.name.clone());
        let encoded = vec![key].encode_as_key(RelationId::SYSTEM);

        let is_temp = input_meta.name.is_temp_store_name();

        // Check name conflicts in the store that owns this namespace, only
        // when publishing an addressable relation name (`publish == false`
        // reserves an internal id for a detached index rebuild whose name
        // intentionally mirrors the live index). Checking `temp_store_tx` for
        // `_`-prefixed ephemeral relations also avoids touching `store_tx`
        // with `for_update = true` on read-only RocksDB snapshot transactions.
        if publish {
            if is_temp {
                if self.temp_store_tx.exists(&encoded, true)? {
                    bail!(RelNameConflictError(input_meta.name.to_string()))
                };
            } else if self.store_tx.exists(&encoded, true)? {
                bail!(RelNameConflictError(input_meta.name.to_string()))
            }
        }

        let metadata = input_meta.metadata.clone();
        let tuple = vec![DataValue::Null];
        let t_encoded = tuple.encode_as_key(RelationId::SYSTEM);
        let last_id = if is_temp {
            self.temp_store_id.fetch_add(1, Ordering::Relaxed) as u64
        } else {
            // The persisted counter is the distributed serialization point for
            // relation IDs. In particular, a TiKV Db may have been opened before
            // another process created a relation, so its in-process counter can
            // be stale. Reading the counter for update makes concurrent allocators
            // conflict (optimistic TiKV) or lock it (pessimistic TiKV).
            let persisted = self
                .store_tx
                .get(&t_encoded, true)?
                .map(|value| RelationId::raw_decode(&value).0)
                .unwrap_or(0);
            loop {
                let local = self.relation_store_id.load(Ordering::SeqCst);
                let mut last_id = local.max(persisted);
                // A separately ingested SST may outlive its unsynced id
                // reservation. A raw backup carries these keys even to a
                // different backend. Check the first key in each candidate
                // prefix while holding the allocation counter lock.
                loop {
                    let id = RelationId::new(last_id + 1);
                    let mut occupied = false;
                    self.store_tx.range_visit(
                        &id.raw_encode(),
                        &id.next().raw_encode(),
                        &mut |_, _| {
                            occupied = true;
                            Ok(false)
                        },
                    )?;
                    if !occupied {
                        break;
                    }
                    last_id += 1;
                }
                if self
                    .relation_store_id
                    .compare_exchange(local, last_id + 1, Ordering::SeqCst, Ordering::SeqCst)
                    .is_ok()
                {
                    break last_id;
                }
            }
        };
        let meta = RelationHandle {
            name: input_meta.name.name,
            id: RelationId::new(last_id + 1),
            metadata,
            put_triggers: vec![],
            rm_triggers: vec![],
            replace_triggers: vec![],
            access_level: AccessLevel::Normal,
            is_temp,
            tt_gc_floor: None,
            hnsw_view: None,
            indices: Default::default(),
            hnsw_indices: Default::default(),
            fts_indices: Default::default(),
            lsh_indices: Default::default(),
            description: Default::default(),
        };

        let name_key = vec![DataValue::Str(meta.name.clone())].encode_as_key(RelationId::SYSTEM);
        let mut meta_val = vec![];
        meta.serialize(&mut Serializer::new(&mut meta_val).with_struct_map())
            .unwrap();
        if !publish {
            // Reserve the id durably without installing any addressable name.
            self.store_tx.put(&t_encoded, &meta.id.raw_encode())?;
        } else if is_temp {
            self.temp_store_tx.put(&encoded, &meta.id.raw_encode())?;
            self.temp_store_tx.put(&name_key, &meta_val)?;
            self.temp_store_tx.put(&t_encoded, &meta.id.raw_encode())?;
        } else {
            self.store_tx.put(&encoded, &meta.id.raw_encode())?;
            self.store_tx.put(&name_key, &meta_val)?;
            self.store_tx.put(&t_encoded, &meta.id.raw_encode())?;
        }

        Ok(meta)
    }
    pub(crate) fn get_relation(&self, name: &str, lock: bool) -> Result<RelationHandle> {
        #[derive(Error, Diagnostic, Debug)]
        #[error("Cannot find requested stored relation '{0}'")]
        #[diagnostic(code(query::relation_not_found))]
        struct StoredRelationNotFoundError(String);

        let key = DataValue::from(name);
        let encoded = vec![key].encode_as_key(RelationId::SYSTEM);

        let found = if name.starts_with('_') {
            self.temp_store_tx
                .get(&encoded, lock)?
                .ok_or_else(|| StoredRelationNotFoundError(name.to_string()))?
        } else {
            self.store_tx
                .get(&encoded, lock)?
                .ok_or_else(|| StoredRelationNotFoundError(name.to_string()))?
        };
        let metadata = RelationHandle::decode(&found)?;
        Ok(metadata)
    }
    pub(crate) fn describe_relation(&mut self, name: &str, description: &str) -> Result<()> {
        let mut meta = self.get_relation(name, true)?;

        meta.description = SmartString::from(description);
        let name_key = vec![DataValue::Str(meta.name.clone())].encode_as_key(RelationId::SYSTEM);
        let mut meta_val = vec![];
        meta.serialize(&mut Serializer::new(&mut meta_val).with_struct_map())
            .unwrap();
        if meta.is_temp {
            self.temp_store_tx.put(&name_key, &meta_val)?;
        } else {
            self.store_tx.put(&name_key, &meta_val)?;
        }

        Ok(())
    }
    pub(crate) fn destroy_relation(&mut self, name: &str) -> Result<Vec<(Vec<u8>, Vec<u8>)>> {
        if self
            .pending_tt_writes
            .iter()
            .any(|w| w.handle.name.as_str() == name as &str)
        {
            bail!(
                "relation {} has pending transaction-time writes in this transaction; \
                 commit them in their own transaction before removing the relation",
                name
            );
        }
        let is_temp = name.starts_with('_');
        let mut to_clean = vec![];

        // if name.starts_with('_') {
        //     bail!("Cannot destroy temp relation");
        // }
        let store = self.get_relation(name, true)?;
        if !store.has_no_index() {
            bail!(
                "Cannot remove stored relation `{}` with indices attached.",
                name
            );
        }
        if store.access_level < AccessLevel::Normal {
            bail!(InsufficientAccessLevel(
                store.name.to_string(),
                "relation removal".to_string(),
                store.access_level
            ))
        }

        // Graph-projection dirty-set hook (spec §3.4 rows 5 and 9). This is the
        // single funnel for relation destruction: `::remove`, `::index drop`,
        // and `:replace`'s destroy-then-recreate all land here. Destruction is
        // just a dirtying like any other: the id's freshness state is KEPT as
        // a permanent tombstone, because a transaction whose snapshot predates
        // the destroy still resolves this id, and only the tombstone's bumped
        // token denies it a cache exchange (Phase 3/4 review, 2026-07-10).
        self.tt_index_builds.lock().unwrap_or_else(std::sync::PoisonError::into_inner).invalidate(store.id.0, None);
        self.mark_dirty(&store);

        for k in store.indices.keys() {
            let more_to_clean = self.destroy_relation(&format!("{name}:{k}"))?;
            to_clean.extend(more_to_clean);
        }

        for k in store.hnsw_indices.keys() {
            let more_to_clean = self.destroy_relation(&format!("{name}:{k}"))?;
            to_clean.extend(more_to_clean);
        }

        let key = DataValue::from(name);
        let encoded = vec![key].encode_as_key(RelationId::SYSTEM);
        if is_temp {
            self.temp_store_tx.del(&encoded)?;
        } else {
            self.store_tx.del(&encoded)?;
        }
        let lower_bound = Tuple::default().encode_as_key(store.id);
        let upper_bound = Tuple::default().encode_as_key(store.id.next());
        to_clean.push((lower_bound, upper_bound));
        Ok(to_clean)
    }
    pub(crate) fn set_access_level(&mut self, rel: &Symbol, level: AccessLevel) -> Result<()> {
        let mut meta = self.get_relation(rel, true)?;
        meta.access_level = level;

        let name_key = vec![DataValue::Str(meta.name.clone())].encode_as_key(RelationId::SYSTEM);

        let mut meta_val = vec![];
        meta.serialize(&mut Serializer::new(&mut meta_val).with_struct_map())
            .unwrap();
        self.store_tx.put(&name_key, &meta_val)?;

        Ok(())
    }

    pub(crate) fn create_minhash_lsh_index(&mut self, config: &MinHashLshConfig) -> Result<()> {
        // Get relation handle
        let mut rel_handle = self.get_relation(&config.base_relation, true)?;
        if !self.preparing_tt_index || !rel_handle.is_tt_only() {
            Self::reject_txtime_relation(&rel_handle, "::lsh create")?;
        }

        // Check if index already exists
        if rel_handle.has_index(&config.index_name) {
            bail!(IndexAlreadyExists(
                config.index_name.to_string(),
                config.index_name.to_string()
            ));
        }

        let inv_idx_keys = rel_handle.metadata.keys[..rel_handle.index_key_len()].to_vec();
        let inv_idx_vals = vec![ColumnDef {
            name: SmartString::from("minhash"),
            typing: NullableColType {
                coltype: ColType::Bytes,
                nullable: false,
            },
            default_gen: None,
        }];

        let mut idx_keys = vec![ColumnDef {
            name: SmartString::from("hash"),
            typing: NullableColType {
                coltype: ColType::Bytes,
                nullable: false,
            },
            default_gen: None,
        }];
        for k in rel_handle.metadata.keys.iter().take(rel_handle.index_key_len()) {
            idx_keys.push(ColumnDef {
                name: format!("src_{}", k.name).into(),
                typing: k.typing.clone(),
                default_gen: None,
            });
        }
        let idx_vals = vec![];

        let idx_handle = self.write_idx_relation(
            &config.base_relation,
            &config.index_name,
            idx_keys,
            idx_vals,
        )?;

        let inv_idx_handle = self.write_idx_relation(
            &config.base_relation,
            &format!("{}:inv", config.index_name),
            inv_idx_keys,
            inv_idx_vals,
        )?;

        // add index to relation
        let params = LshParams::find_optimal_params(
            config.target_threshold.0,
            config.n_perm,
            &Weights(
                config.false_positive_weight.0,
                config.false_negative_weight.0,
            ),
        );
        let num_perm = params.b * params.r;
        let perms = HashPermutations::new(num_perm);
        let manifest = MinHashLshIndexManifest {
            base_relation: config.base_relation.clone(),
            index_name: config.index_name.clone(),
            extractor: config.extractor.clone(),
            n_gram: config.n_gram,
            tokenizer: config.tokenizer.clone(),
            filters: config.filters.clone(),
            num_perm,
            n_bands: params.b,
            n_rows_in_band: params.r,
            threshold: config.target_threshold.0,
            perms: perms.as_bytes().to_vec(),
        };

        if self.preparing_tt_index {
            rel_handle.lsh_indices.insert(manifest.index_name.clone(), (idx_handle, inv_idx_handle, manifest));
            self.prepared_tt_index = Some(rel_handle);
            return Ok(());
        }

        // populate index
        let tokenizer =
            self.tokenizers
                .get(&idx_handle.name, &manifest.tokenizer, &manifest.filters)?;
        let parsed = CozoScriptParser::parse(Rule::expr, &manifest.extractor)
            .into_diagnostic()?
            .next()
            .unwrap();
        let mut code_expr = build_expr(parsed, &Default::default())?;
        let binding_map = rel_handle.raw_binding_map();
        code_expr.fill_binding_indices(&binding_map)?;
        let extractor = code_expr.compile()?;

        let mut stack = vec![];

        let hash_perms = manifest.get_hash_perms();
        let mut existing = TempCollector::default();
        for tuple in rel_handle.scan_current_uncached(self) {
            existing.push(tuple?);
        }

        for tuple in existing.into_iter() {
            self.put_lsh_index_item(
                &tuple,
                &extractor,
                &mut stack,
                &tokenizer,
                &rel_handle,
                &idx_handle,
                &inv_idx_handle,
                &manifest,
                &hash_perms,
            )?;
        }

        rel_handle.lsh_indices.insert(
            manifest.index_name.clone(),
            (idx_handle, inv_idx_handle, manifest),
        );

        // update relation metadata
        let new_encoded =
            vec![DataValue::from(&rel_handle.name as &str)].encode_as_key(RelationId::SYSTEM);
        let mut meta_val = vec![];
        rel_handle
            .serialize(&mut Serializer::new(&mut meta_val).with_struct_map())
            .unwrap();
        self.store_tx.put(&new_encoded, &meta_val)?;

        Ok(())
    }

    pub(crate) fn create_fts_index(&mut self, config: &FtsIndexConfig) -> Result<()> {
        // Get relation handle
        let mut rel_handle = self.get_relation(&config.base_relation, true)?;
        if !self.preparing_tt_index || !rel_handle.is_tt_only() {
            Self::reject_txtime_relation(&rel_handle, "::fts create")?;
        }

        // Check if index already exists
        if rel_handle.has_index(&config.index_name) {
            bail!(IndexAlreadyExists(
                config.index_name.to_string(),
                config.index_name.to_string()
            ));
        }

        // Build key columns definitions
        let mut idx_keys: Vec<ColumnDef> = vec![ColumnDef {
            name: SmartString::from("word"),
            typing: NullableColType {
                coltype: ColType::String,
                nullable: false,
            },
            default_gen: None,
        }];

        for k in rel_handle.metadata.keys.iter().take(rel_handle.index_key_len()) {
            idx_keys.push(ColumnDef {
                name: format!("src_{}", k.name).into(),
                typing: k.typing.clone(),
                default_gen: None,
            });
        }

        let col_type = NullableColType {
            coltype: ColType::List {
                eltype: Box::new(NullableColType {
                    coltype: ColType::Int,
                    nullable: false,
                }),
                len: None,
            },
            nullable: false,
        };

        let non_idx_keys: Vec<ColumnDef> = vec![
            ColumnDef {
                name: SmartString::from("offset_from"),
                typing: col_type.clone(),
                default_gen: None,
            },
            ColumnDef {
                name: SmartString::from("offset_to"),
                typing: col_type.clone(),
                default_gen: None,
            },
            ColumnDef {
                name: SmartString::from("position"),
                typing: col_type,
                default_gen: None,
            },
            ColumnDef {
                name: SmartString::from("total_length"),
                typing: NullableColType {
                    coltype: ColType::Int,
                    nullable: false,
                },
                default_gen: None,
            },
        ];

        let idx_handle = self.write_idx_relation(
            &config.base_relation,
            &config.index_name,
            idx_keys,
            non_idx_keys,
        )?;

        // add index to relation
        let manifest = FtsIndexManifest {
            base_relation: config.base_relation.clone(),
            index_name: config.index_name.clone(),
            extractor: config.extractor.clone(),
            tokenizer: config.tokenizer.clone(),
            filters: config.filters.clone(),
        };

        if self.preparing_tt_index {
            rel_handle.fts_indices.insert(manifest.index_name.clone(), (idx_handle, manifest));
            self.prepared_tt_index = Some(rel_handle);
            return Ok(());
        }

        self.fts_stats.before_write(idx_handle.id);

        // populate index
        let tokenizer =
            self.tokenizers
                .get(&idx_handle.name, &manifest.tokenizer, &manifest.filters)?;

        let parsed = CozoScriptParser::parse(Rule::expr, &manifest.extractor)
            .into_diagnostic()?
            .next()
            .unwrap();
        let mut code_expr = build_expr(parsed, &Default::default())?;
        let binding_map = rel_handle.raw_binding_map();
        code_expr.fill_binding_indices(&binding_map)?;
        let extractor = code_expr.compile()?;

        let mut existing = TempCollector::default();
        for tuple in rel_handle.scan_current_uncached(self) {
            existing.push(tuple?);
        }
        let tuples: Vec<Tuple> = existing.into_iter().collect();

        // Bulk-populate (mnestic fork). The index relation above is freshly
        // created and empty, so no del pass is needed (the old code tokenised
        // every document a second time to delete postings that could not
        // exist). Tokenisation + row encoding are pure, so they fan out across
        // worker threads; writes and doc-stats stay on this thread.
        let threads = crate::runtime::hnsw_build::build_threads()
            .max(1)
            .min(tuples.len().max(1));
        let mut total_tokens: u64 = 0;
        let mut n_docs: u64 = 0;
        if threads <= 1 || tuples.len() < 64 {
            let mut stack = vec![];
            for tuple in &tuples {
                let (rows, count) = encode_fts_rows_for_tuple(
                    tuple,
                    &extractor,
                    &mut stack,
                    &tokenizer,
                    &rel_handle,
                    &idx_handle,
                )?;
                if count > 0 {
                    total_tokens += count as u64;
                    n_docs += 1;
                }
                for (key_bytes, val_bytes) in rows {
                    self.store_tx.put(&key_bytes, &val_bytes)?;
                }
            }
        } else {
            let chunk_size = tuples.len().div_ceil(threads);
            type EncodedChunk = (Vec<(Vec<u8>, Vec<u8>)>, u64, u64);
            let chunk_results: Vec<Result<EncodedChunk>> = std::thread::scope(|s| {
                let handles: Vec<_> = tuples
                    .chunks(chunk_size)
                    .map(|chunk| {
                        let extractor = &extractor;
                        let tokenizer = &tokenizer;
                        let rel_handle = &rel_handle;
                        let idx_handle = &idx_handle;
                        s.spawn(move || {
                            let mut stack = vec![];
                            let mut rows = vec![];
                            let mut total_tokens: u64 = 0;
                            let mut n_docs: u64 = 0;
                            for tuple in chunk {
                                let (tuple_rows, count) = encode_fts_rows_for_tuple(
                                    tuple, extractor, &mut stack, tokenizer, rel_handle, idx_handle,
                                )?;
                                if count > 0 {
                                    total_tokens += count as u64;
                                    n_docs += 1;
                                }
                                rows.extend(tuple_rows);
                            }
                            Ok((rows, total_tokens, n_docs))
                        })
                    })
                    .collect();
                handles
                    .into_iter()
                    .map(|h| h.join().expect("FTS index build worker panicked"))
                    .collect()
            });
            for result in chunk_results {
                let (rows, chunk_tokens, chunk_docs) = result?;
                total_tokens += chunk_tokens;
                n_docs += chunk_docs;
                for (key_bytes, val_bytes) in rows {
                    self.store_tx.put(&key_bytes, &val_bytes)?;
                }
            }
        }

        // Publish the authoritative corpus doc-stats counter for this freshly
        // built index (mnestic fork, Bet 1b) so `avgdl` is an O(1) read rather
        // than a per-query scan. Totals were counted exactly during the build,
        // so no index scan is needed.
        self.seed_fts_doc_stats(&idx_handle, total_tokens, n_docs)?;

        rel_handle
            .fts_indices
            .insert(manifest.index_name.clone(), (idx_handle, manifest));

        // update relation metadata
        let new_encoded =
            vec![DataValue::from(&rel_handle.name as &str)].encode_as_key(RelationId::SYSTEM);
        let mut meta_val = vec![];
        rel_handle
            .serialize(&mut Serializer::new(&mut meta_val).with_struct_map())
            .unwrap();
        self.store_tx.put(&new_encoded, &meta_val)?;

        Ok(())
    }

    /// Validate an HNSW index config, create its (empty) index relation, and
    /// build the manifest + compiled filter (mnestic fork). Shared by the
    /// in-transaction build (`create_hnsw_index`) and the non-blocking off-lock
    /// build orchestrated at the `Db` level. An off-lock build commits this
    /// preparation before ingestion, so only reserve its id in that case.
    pub(crate) fn prepare_hnsw_index(
        &mut self,
        config: &HnswIndexConfig,
        off_lock: bool,
    ) -> Result<(
        RelationHandle,
        RelationHandle,
        HnswIndexManifest,
        Vec<Bytecode>,
    )> {
        // Get relation handle
        let rel_handle = self.get_relation(&config.base_relation, true)?;
        if !self.preparing_tt_index || !rel_handle.is_tt_only() {
            Self::reject_txtime_relation(&rel_handle, "::hnsw create")?;
        }

        // Check if index already exists
        if rel_handle.has_index(&config.index_name) {
            bail!(IndexAlreadyExists(
                config.index_name.to_string(),
                config.index_name.to_string()
            ));
        }

        crate::runtime::txtime_index::reject_tt_index_columns(&rel_handle, config.vec_fields.iter().map(ToString::to_string))?;

        // Check that what we are indexing are really vectors
        if config.vec_fields.is_empty() {
            bail!("Cannot create HNSW index without vector fields");
        }
        let mut vec_field_indices = vec![];
        for field in config.vec_fields.iter() {
            let mut found = false;
            for (i, col) in rel_handle
                .metadata
                .keys
                .iter()
                .chain(rel_handle.metadata.non_keys.iter())
                .enumerate()
            {
                if col.name == *field {
                    let mut col_type = col.typing.coltype.clone();
                    if let ColType::List { eltype, .. } = &col_type {
                        col_type = eltype.coltype.clone();
                    }

                    if let ColType::Vec { eltype, len } = col_type {
                        if eltype != config.dtype {
                            bail!("Cannot create HNSW index with field {} of type {:?} (expected {:?})", field, eltype, config.dtype);
                        }
                        if len != config.vec_dim {
                            bail!("Cannot create HNSW index with field {} of dimension {} (expected {})", field, len, config.vec_dim);
                        }
                    } else {
                        bail!("Cannot create HNSW index with non-vector field {}", field)
                    }

                    found = true;
                    vec_field_indices.push(i);
                    break;
                }
            }
            if !found {
                bail!("Cannot create HNSW index with non-existent field {}", field);
            }
        }

        // Build key columns definitions
        let mut idx_keys: Vec<ColumnDef> = vec![ColumnDef {
            // layer -1 stores the self-loops
            name: SmartString::from("layer"),
            typing: NullableColType {
                coltype: ColType::Int,
                nullable: false,
            },
            default_gen: None,
        }];
        // for self-loops, fr and to are identical
        for prefix in ["fr", "to"] {
            for col in rel_handle.metadata.keys.iter().take(rel_handle.index_key_len()) {
                let mut col = col.clone();
                col.name = SmartString::from(format!("{}_{}", prefix, col.name));
                idx_keys.push(col);
            }
            idx_keys.push(ColumnDef {
                name: SmartString::from(format!("{}__field", prefix)),
                typing: NullableColType {
                    coltype: ColType::Int,
                    nullable: false,
                },
                default_gen: None,
            });
            idx_keys.push(ColumnDef {
                name: SmartString::from(format!("{}__sub_idx", prefix)),
                typing: NullableColType {
                    coltype: ColType::Int,
                    nullable: false,
                },
                default_gen: None,
            });
        }

        // Build non-key columns definitions
        let non_idx_keys = vec![
            // For self-loops, stores the number of neighbours
            ColumnDef {
                name: SmartString::from("dist"),
                typing: NullableColType {
                    coltype: ColType::Float,
                    nullable: false,
                },
                default_gen: None,
            },
            // For self-loops, stores a hash of the neighbours, for conflict detection
            ColumnDef {
                name: SmartString::from("hash"),
                typing: NullableColType {
                    coltype: ColType::Bytes,
                    nullable: true,
                },
                default_gen: None,
            },
            ColumnDef {
                name: SmartString::from("ignore_link"),
                typing: NullableColType {
                    coltype: ColType::Bool,
                    nullable: false,
                },
                default_gen: None,
            },
        ];
        let input = Self::index_relation_input(
            &config.base_relation,
            &config.index_name,
            idx_keys,
            non_idx_keys,
        );
        if off_lock {
            self.check_new_index_name(&input.name.name)?;
        }
        let idx_handle =
            self.create_relation_with_visibility(input, !off_lock && !self.preparing_tt_index)?;

        // add index to relation
        let (layout_version, pending_cap) = if config.deferred_maintenance {
            // An explicit `layout: 1` on the index, or an environment override
            // forcing v1 when the index names no layout, cannot defer.
            let requested = config
                .layout_version
                .or_else(crate::runtime::hnsw::explicit_new_hnsw_layout_version);
            if requested == Some(crate::runtime::hnsw::HNSW_LAYOUT_V1) {
                bail!("deferred_maintenance requires HNSW layout v2");
            }
            let cap = if config.pending_cap == 0 {
                crate::runtime::hnsw::HNSW_DEFAULT_PENDING_CAP
            } else {
                config.pending_cap
            };
            (crate::runtime::hnsw::HNSW_LAYOUT_V2, cap)
        } else {
            if config.pending_cap != 0 {
                bail!("pending_cap cannot be set unless deferred_maintenance is true");
            }
            (
                config
                    .layout_version
                    .unwrap_or_else(crate::runtime::hnsw::default_new_hnsw_layout_version),
                0,
            )
        };
        let manifest = HnswIndexManifest {
            base_relation: config.base_relation.clone(),
            index_name: config.index_name.clone(),
            vec_dim: config.vec_dim,
            dtype: config.dtype,
            vec_fields: vec_field_indices,
            distance: config.distance,
            ef_construction: config.ef_construction,
            m_neighbours: config.m_neighbours,
            m_max: config.m_neighbours,
            m_max0: config.m_neighbours * 2,
            level_multiplier: 1. / (config.m_neighbours as f64).ln(),
            index_filter: config.index_filter.clone(),
            extend_candidates: config.extend_candidates,
            keep_pruned_connections: config.keep_pruned_connections,
            layout_version,
            deferred_maintenance: config.deferred_maintenance,
            pending_cap,
        };
        manifest.validate_deferred_config()?;

        let filter = if let Some(f_code) = &manifest.index_filter {
            let parsed = CozoScriptParser::parse(Rule::expr, f_code)
                .into_diagnostic()?
                .next()
                .unwrap();
            let mut code_expr = build_expr(parsed, &Default::default())?;
            crate::runtime::txtime_index::reject_tt_index_columns(&rel_handle, code_expr.get_variables()?)?;
            let binding_map = rel_handle.raw_binding_map();
            code_expr.fill_binding_indices(&binding_map)?;
            code_expr.compile()?
        } else {
            vec![]
        };

        Ok((rel_handle, idx_handle, manifest, filter))
    }

    /// Build an HNSW index entirely within this transaction (mnestic fork): the
    /// graph is constructed in the in-RAM temp store, then the caller publishes
    /// the data (SST ingest, or the per-key flush). Used by non-RocksDB backends
    /// and the `skip_locking` import/restore path; RocksDB uses the non-blocking
    /// off-lock build orchestrated at the `Db` level.
    pub(crate) fn create_hnsw_index(&mut self, config: &HnswIndexConfig) -> Result<RelationId> {
        let (rel_handle, mut idx_handle, manifest, filter) = self.prepare_hnsw_index(config, false)?;
        if self.preparing_tt_index {
            let id = idx_handle.id;
            let mut rel_handle = rel_handle;
            rel_handle.hnsw_indices.insert(config.index_name.clone(), (idx_handle, manifest));
            self.prepared_tt_index = Some(rel_handle);
            return Ok(id);
        }

        // populate index
        let mut all_tuples = TempCollector::default();
        for tuple in rel_handle.scan_current_uncached(self) {
            all_tuples.push(tuple?);
        }
        let filter_ref = if filter.is_empty() {
            None
        } else {
            Some(&filter)
        };
        // Build the whole graph in the in-RAM temp store (mnestic fork): marking
        // the index handle `is_temp` routes every neighbour read/write to the
        // temp BTreeMap instead of the pessimistic transaction's RocksDB
        // `WriteBatchWithIndex` overlay, whose cost grows with the index and
        // made the build superlinear.
        idx_handle.is_temp = true;
        let tuples: Vec<_> = all_tuples.into_iter().collect();
        self.hnsw_build_index(&manifest, &rel_handle, &idx_handle, filter_ref, &tuples)?;
        idx_handle.is_temp = false;
        let idx_id = idx_handle.id;

        self.insert_hnsw_index_meta(rel_handle, idx_handle, manifest, &config.index_name)?;
        Ok(idx_id)
    }

    /// Publish a built HNSW index by registering it in the base relation's
    /// metadata, so reads and incremental maintenance pick it up (mnestic fork).
    /// Transactional: becomes visible at `commit`.
    pub(crate) fn insert_hnsw_index_meta(
        &mut self,
        mut rel_handle: RelationHandle,
        idx_handle: RelationHandle,
        manifest: HnswIndexManifest,
        index_name: &str,
    ) -> Result<()> {
        rel_handle
            .hnsw_indices
            .insert(SmartString::from(index_name), (idx_handle, manifest));
        let new_encoded =
            vec![DataValue::from(&rel_handle.name as &str)].encode_as_key(RelationId::SYSTEM);
        let mut meta_val = vec![];
        rel_handle
            .serialize(&mut Serializer::new(&mut meta_val).with_struct_map())
            .unwrap();
        self.store_tx.put(&new_encoded, &meta_val)?;
        Ok(())
    }

    /// Reconcile an off-lock-built HNSW index against base-relation mutations
    /// that committed during the unlocked build window (mnestic fork). `idx_table`
    /// must be the live (non-temp) handle; the bulk graph for `snapshot_tuples`
    /// has already been ingested. Diffs the current base against the snapshot and
    /// applies exactly the steady-state incremental maintenance for the delta:
    /// inserts for new rows, remove+insert for changed rows, removes for deleted
    /// rows. A no-op when nothing changed during the build.
    pub(crate) fn reconcile_hnsw_index(
        &mut self,
        manifest: &HnswIndexManifest,
        orig_table: &RelationHandle,
        idx_table: &RelationHandle,
        filter: Option<&Vec<Bytecode>>,
        snapshot_tuples: &[Tuple],
    ) -> Result<()> {
        let nkeys = orig_table.metadata.keys.len();
        let mut snap: BTreeMap<Vec<u8>, &Tuple> = BTreeMap::new();
        for t in snapshot_tuples {
            let k = orig_table.encode_key_for_store(&t[0..nkeys], Default::default())?;
            snap.insert(k, t);
        }
        let current: Vec<Tuple> = orig_table.scan_all(self).collect::<Result<Vec<_>>>()?;
        let mut remove = Vec::new();
        let mut insert = Vec::new();
        for cur in &current {
            let k = orig_table.encode_key_for_store(&cur[0..nkeys], Default::default())?;
            match snap.remove(&k) {
                None => insert.push(cur),
                Some(old) if old != cur => {
                    remove.push(old);
                    insert.push(cur);
                }
                Some(_) => {}
            }
        }
        remove.extend(snap.into_values());
        // Remove all stale graph nodes using their snapshot vectors before
        // inserting current rows. Current base rows may no longer contain them.
        crate::runtime::hnsw::damage::with_index(
            self.hnsw_remove_snapshot_rows(manifest, orig_table, idx_table, &remove),
            idx_table,
        )?;
        let mut stack = vec![];
        for cur in insert {
            self.hnsw_put(manifest, orig_table, idx_table, filter, &mut stack, cur)?;
        }
        Ok(())
    }

    /// Bulk-copy a freshly-built index relation from the in-RAM temp store to
    /// the persistent store (mnestic fork). The entries arrive in key-sorted
    /// order (the temp store is a `BTreeMap`). Used by engines that do not
    /// support SST ingest; the RocksDB path publishes via `ingest_sorted`.
    pub(crate) fn flush_temp_index_to_store(&mut self, idx_id: RelationId) -> Result<()> {
        let lower = Tuple::default().encode_as_key(idx_id);
        let upper = Tuple::default().encode_as_key(idx_id.next());
        let entries: Vec<(Vec<u8>, Vec<u8>)> = self
            .temp_store_tx
            .range_scan(&lower, &upper)
            .collect::<Result<Vec<_>>>()?;
        for (k, v) in entries {
            self.store_tx.put(&k, &v)?;
        }
        Ok(())
    }

    /// Detached rebuilds of existing indexes may intentionally reuse their
    /// names. A new off-lock index must respect any existing catalog entry,
    /// both at reservation and again at publication.
    pub(crate) fn check_new_index_name(&self, name: &str) -> Result<()> {
        if name.starts_with('_') {
            bail!("off-lock HNSW builds require a persistent relation");
        }
        let key = vec![DataValue::from(name)].encode_as_key(RelationId::SYSTEM);
        if self.store_tx.exists(&key, true)? {
            bail!(RelNameConflictError(name.to_string()));
        }
        Ok(())
    }

    fn write_idx_relation(
        &mut self,
        base_name: &str,
        idx_name: &str,
        idx_keys: Vec<ColumnDef>,
        non_idx_keys: Vec<ColumnDef>,
    ) -> Result<RelationHandle> {
        let input = Self::index_relation_input(base_name, idx_name, idx_keys, non_idx_keys);
        self.create_relation_with_visibility(input, !self.preparing_tt_index)
    }

    fn index_relation_input(
        base_name: &str,
        idx_name: &str,
        idx_keys: Vec<ColumnDef>,
        non_idx_keys: Vec<ColumnDef>,
    ) -> InputRelationHandle {
        let key_bindings = idx_keys
            .iter()
            .map(|col| Symbol::new(col.name.clone(), Default::default()))
            .collect();
        let dep_bindings = non_idx_keys
            .iter()
            .map(|col| Symbol::new(col.name.clone(), Default::default()))
            .collect();
        InputRelationHandle {
            name: Symbol::new(format!("{}:{}", base_name, idx_name), Default::default()),
            metadata: StoredRelationMetadata {
                keys: idx_keys,
                non_keys: non_idx_keys,
            },
            key_bindings,
            dep_bindings,
            span: Default::default(),
        }
    }

    pub(crate) fn reserve_detached_index(&mut self, old: &RelationHandle) -> Result<RelationHandle> {
        let input = InputRelationHandle {
            name: Symbol::new(old.name.clone(), Default::default()),
            metadata: old.metadata.clone(),
            key_bindings: Vec::new(), dep_bindings: Vec::new(), span: Default::default(),
        };
        self.create_relation_with_visibility(input, false)
    }

    pub(crate) fn publish_relation_metadata(&mut self, handle: &RelationHandle) -> Result<()> {
        let key = vec![DataValue::from(handle.name.as_str())].encode_as_key(RelationId::SYSTEM);
        let mut value = Vec::new();
        handle.serialize(&mut Serializer::new(&mut value).with_struct_map()).unwrap();
        self.store_tx.put(&key, &value)
    }

    pub(crate) fn create_index(
        &mut self,
        rel_name: &Symbol,
        idx_name: &Symbol,
        cols: &[Symbol],
    ) -> Result<()> {
        // Get relation handle
        let mut rel_handle = self.get_relation(rel_name, true)?;
        if rel_handle.access_level < AccessLevel::Normal {
            bail!(InsufficientAccessLevel(
                rel_handle.name.to_string(),
                "creating index".to_string(),
                rel_handle.access_level
            ));
        }
        if !self.preparing_tt_index || !rel_handle.is_tt_only() {
            Self::reject_txtime_relation(&rel_handle, "::index create")?;
        }

        // Check if index already exists
        if rel_handle.has_index(&idx_name.name) {
            bail!(IndexAlreadyExists(
                idx_name.name.to_string(),
                rel_name.name.to_string()
            ));
        }

        crate::runtime::txtime_index::reject_tt_index_columns(
            &rel_handle,
            cols.iter().map(|c| c.name.to_string()),
        )?;

        // Build column definitions
        let mut col_defs = vec![];
        'outer: for col in cols.iter() {
            for orig_col in rel_handle
                .metadata
                .keys
                .iter()
                .chain(rel_handle.metadata.non_keys.iter())
            {
                if orig_col.name == col.name {
                    col_defs.push(orig_col.clone());
                    continue 'outer;
                }
            }

            #[derive(Debug, Error, Diagnostic)]
            #[error("column {0} in index {1} for relation {2} not found")]
            #[diagnostic(code(tx::col_in_idx_not_found))]
            pub(crate) struct ColInIndexNotFound(String, String, String);

            bail!(ColInIndexNotFound(
                col.name.to_string(),
                idx_name.name.to_string(),
                rel_name.name.to_string()
            ));
        }

        let logical_key_len = rel_handle.index_key_len();
        'outer: for key in rel_handle.metadata.keys[..logical_key_len].iter() {
            for col in cols.iter() {
                if col.name == key.name {
                    continue 'outer;
                }
            }
            col_defs.push(key.clone());
        }

        let key_bindings = col_defs
            .iter()
            .map(|col| Symbol::new(col.name.clone(), Default::default()))
            .collect_vec();
        let idx_meta = StoredRelationMetadata {
            keys: col_defs,
            non_keys: vec![],
        };

        // create index relation
        let idx_handle = InputRelationHandle {
            name: Symbol::new(
                format!("{}:{}", rel_name.name, idx_name.name),
                Default::default(),
            ),
            metadata: idx_meta,
            key_bindings,
            dep_bindings: vec![],
            span: Default::default(),
        };

        let idx_handle =
            self.create_relation_with_visibility(idx_handle, !self.preparing_tt_index)?;

        // populate index
        let extraction_indices = idx_handle
            .metadata
            .keys
            .iter()
            .map(|col| {
                for (i, kc) in rel_handle.metadata.keys.iter().enumerate() {
                    if kc.name == col.name {
                        return i;
                    }
                }
                for (i, kc) in rel_handle.metadata.non_keys.iter().enumerate() {
                    if kc.name == col.name {
                        return i + rel_handle.metadata.keys.len();
                    }
                }
                unreachable!()
            })
            .collect_vec();

        if self.preparing_tt_index {
            rel_handle
                .indices
                .insert(idx_name.name.clone(), (idx_handle, extraction_indices));
            self.prepared_tt_index = Some(rel_handle);
            return Ok(());
        }

        // A corrupt/truncated stored tuple (e.g. from an interrupted write)
        // must degrade to "left out of this index" with a loud error — not
        // panic the whole index build. Index builds run inside `::index
        // create`, which applications may execute while (re)initializing a
        // database: a panic here turns one bad row into an unopenable
        // database (observed in production 2026-06-12: a 3-element tuple in
        // a relation whose index needed column 5 made every open attempt
        // panic until the tenant was blacklisted).
        let mut skipped_corrupt = 0usize;
        let mut check_tuple = |tuple: &Tuple| -> bool {
            match extraction_indices.iter().find(|idx| **idx >= tuple.len()) {
                None => true,
                Some(&bad) => {
                    skipped_corrupt += 1;
                    error!(
                        "skipping corrupt tuple in '{}' while building index '{}': \
                         tuple has {} values, index needs column {}",
                        rel_handle.name,
                        idx_handle.name,
                        tuple.len(),
                        bad + 1
                    );
                    false
                }
            }
        };
        if self.store_tx.supports_par_put() {
            for tuple in rel_handle.scan_all(self) {
                let tuple = tuple?;
                if !check_tuple(&tuple) {
                    continue;
                }
                let extracted = extraction_indices
                    .iter()
                    .map(|idx| tuple[*idx].clone())
                    .collect_vec();
                let key = idx_handle.encode_key_for_store(&extracted, Default::default())?;
                self.store_tx.par_put(&key, &[])?;
            }
        } else {
            let mut existing = TempCollector::default();
            for tuple in rel_handle.scan_all(self) {
                existing.push(tuple?);
            }
            for tuple in existing.into_iter() {
                if !check_tuple(&tuple) {
                    continue;
                }
                let extracted = extraction_indices
                    .iter()
                    .map(|idx| tuple[*idx].clone())
                    .collect_vec();
                let key = idx_handle.encode_key_for_store(&extracted, Default::default())?;
                self.store_tx.put(&key, &[])?;
            }
        }
        if skipped_corrupt > 0 {
            error!(
                "index '{}' built with {} corrupt tuple(s) skipped — the base \
                 relation '{}' needs repair",
                idx_handle.name, skipped_corrupt, rel_handle.name
            );
        }

        // add index to relation
        rel_handle
            .indices
            .insert(idx_name.name.clone(), (idx_handle, extraction_indices));

        // update relation metadata
        let new_encoded =
            vec![DataValue::from(&rel_name.name as &str)].encode_as_key(RelationId::SYSTEM);
        let mut meta_val = vec![];
        rel_handle
            .serialize(&mut Serializer::new(&mut meta_val).with_struct_map())
            .unwrap();
        self.store_tx.put(&new_encoded, &meta_val)?;

        Ok(())
    }

    pub(crate) fn remove_index(
        &mut self,
        rel_name: &Symbol,
        idx_name: &Symbol,
    ) -> Result<Vec<(Vec<u8>, Vec<u8>)>> {
        let mut rel = self.get_relation(rel_name, true)?;
        ensure!(rel.access_level >= AccessLevel::Normal, "insufficient access to drop index");
        let cancelled = self.tt_index_builds.lock().unwrap_or_else(std::sync::PoisonError::into_inner).invalidate(rel.id.0, Some(&idx_name.name));
        if cancelled && !rel.has_index(&idx_name.name) { return Ok(Vec::new()); }

        let is_lsh = rel.lsh_indices.contains_key(&idx_name.name);
        let is_fts = rel.fts_indices.contains_key(&idx_name.name);
        let fts_index_id = rel
            .fts_indices
            .get(&idx_name.name)
            .map(|(index, _)| index.id);
        if let Some(id) = fts_index_id {
            self.fts_stats.before_write(id);
        }
        if is_lsh || is_fts {
            self.tokenizers.named_cache.write().unwrap().clear();
            self.tokenizers.hashed_cache.write().unwrap().clear();
        }
        if rel.indices.remove(&idx_name.name).is_none()
            && rel.hnsw_indices.remove(&idx_name.name).is_none()
            && rel.lsh_indices.remove(&idx_name.name).is_none()
            && rel.fts_indices.remove(&idx_name.name).is_none()
        {
            #[derive(Debug, Error, Diagnostic)]
            #[error("index {0} for relation {1} not found")]
            #[diagnostic(code(tx::idx_not_found))]
            pub(crate) struct IndexNotFound(String, String);

            bail!(IndexNotFound(idx_name.to_string(), rel_name.to_string()));
        }

        let mut to_clean =
            self.destroy_relation(&format!("{}:{}", rel_name.name, idx_name.name))?;
        if is_lsh {
            to_clean.extend(
                self.destroy_relation(&format!("{}:{}:inv", rel_name.name, idx_name.name))?,
            );
        }

        let new_encoded =
            vec![DataValue::from(&rel_name.name as &str)].encode_as_key(RelationId::SYSTEM);
        let mut meta_val = vec![];
        rel.serialize(&mut Serializer::new(&mut meta_val).with_struct_map())
            .unwrap();
        self.store_tx.put(&new_encoded, &meta_val)?;

        if let Some(id) = fts_index_id {
            self.fts_stats.removed(id);
        }
        Ok(to_clean)
    }

    pub(crate) fn rename_relation(&mut self, old: &Symbol, new: &Symbol) -> Result<()> {
        if old.name.starts_with('_') || new.name.starts_with('_') {
            bail!("Bad name given");
        }
        let new_key = DataValue::Str(new.name.clone());
        let new_encoded = vec![new_key].encode_as_key(RelationId::SYSTEM);

        if self.store_tx.exists(&new_encoded, true)? {
            bail!(RelNameConflictError(new.name.to_string()))
        };

        let old_key = DataValue::Str(old.name.clone());
        let old_encoded = vec![old_key].encode_as_key(RelationId::SYSTEM);

        let mut rel = self.get_relation(old, true)?;
        if rel.access_level < AccessLevel::Normal {
            bail!(InsufficientAccessLevel(
                rel.name.to_string(),
                "renaming relation".to_string(),
                rel.access_level
            ));
        }
        self.tt_index_builds.lock().unwrap_or_else(std::sync::PoisonError::into_inner).invalidate(rel.id.0, None);
        if rel.is_tt_only() {
            // The public catalog and embedded handles must move together. The
            // standalone metadata wrapper already locked both sets of names.
            let prefix = format!("{}:", old.name);
            for index in rel
                .indices
                .values_mut()
                .map(|(i, _)| i)
                .chain(rel.fts_indices.values_mut().map(|(i, _)| i))
                .chain(rel.hnsw_indices.values_mut().map(|(i, _)| i))
                .chain(rel.lsh_indices.values_mut().flat_map(|(i, j, _)| [i, j]))
            {
                let suffix = index.name.strip_prefix(&prefix).ok_or_else(||
                    miette::miette!("index name does not belong to transaction-time base: {}", index.name))?;
                let renamed = format!("{}:{}", new.name, suffix);
                let key = vec![DataValue::from(renamed.as_str())].encode_as_key(RelationId::SYSTEM);
                if self.store_tx.exists(&key, false)? {
                    bail!(RelNameConflictError(renamed));
                }
                let old_key = vec![DataValue::Str(index.name.clone())].encode_as_key(RelationId::SYSTEM);
                self.store_tx.del(&old_key)?;
                index.name = renamed.into();
                self.publish_relation_metadata(index)?;
            }
            for (_, manifest) in rel.fts_indices.values_mut() { manifest.base_relation = new.name.clone(); }
            for (_, manifest) in rel.hnsw_indices.values_mut() { manifest.base_relation = new.name.clone(); }
            for (_, _, manifest) in rel.lsh_indices.values_mut() { manifest.base_relation = new.name.clone(); }
            self.tokenizers.named_cache.write().unwrap().clear();
        }
        rel.name = new.name.clone();

        let mut meta_val = vec![];
        rel.serialize(&mut Serializer::new(&mut meta_val).with_struct_map())
            .unwrap();
        self.store_tx.del(&old_encoded)?;
        self.store_tx.put(&new_encoded, &meta_val)?;

        Ok(())
    }
    pub(crate) fn rename_temp_relation(&mut self, old: Symbol, new: Symbol) -> Result<()> {
        let new_key = DataValue::Str(new.name.clone());
        let new_encoded = vec![new_key].encode_as_key(RelationId::SYSTEM);

        if self.temp_store_tx.exists(&new_encoded, true)? {
            bail!(RelNameConflictError(new.name.to_string()))
        };

        let old_key = DataValue::Str(old.name.clone());
        let old_encoded = vec![old_key].encode_as_key(RelationId::SYSTEM);

        let mut rel = self.get_relation(&old, true)?;
        rel.name = new.name;

        let mut meta_val = vec![];
        rel.serialize(&mut Serializer::new(&mut meta_val).with_struct_map())
            .unwrap();
        self.temp_store_tx.del(&old_encoded)?;
        self.temp_store_tx.put(&new_encoded, &meta_val)?;

        Ok(())
    }
}

#[derive(Debug, Error, Diagnostic)]
#[error("Insufficient access level {2} for {1} on stored relation '{0}'")]
#[diagnostic(code(tx::insufficient_access_level))]
pub(crate) struct InsufficientAccessLevel(
    pub(crate) String,
    pub(crate) String,
    pub(crate) AccessLevel,
);

#[cfg(test)]
mod catalog_compat_tests {
    use super::RelationHandle;
    use rmp_serde::Serializer;
    use serde::Serialize;

    /// Real, on-disk `edge` relation catalog captured from a production
    /// mindgraph graph created before mnestic 0.10.0. It is a **13-field
    /// positional msgpack array** (rmp_serde struct-as-array, written by an
    /// index-creation path predating `with_struct_map`) — i.e. it has NO
    /// `tt_gc_floor` element.
    ///
    /// Regression guard for the 0.10.0 outage: `tt_gc_floor` was added
    /// mid-struct, so positional decode misread the `indices` map as
    /// `Option<i64>` and every legacy graph failed to open with
    /// "Cannot deserialize relation metadata from bytes". Keeping the field
    /// last (with `#[serde(default)]`) makes the trailing element optional.
    const LEGACY_EDGE_CATALOG: &[u8] = &[
        157, 164, 101, 100, 103, 101, 2, 146, 145, 147, 163, 117, 105, 100, 146, 166, 83, 116, 114,
        105, 110, 103, 194, 192, 155, 147, 168, 102, 114, 111, 109, 95, 117, 105, 100, 146, 166,
        83, 116, 114, 105, 110, 103, 194, 192, 147, 166, 116, 111, 95, 117, 105, 100, 146, 166, 83,
        116, 114, 105, 110, 103, 194, 192, 147, 169, 101, 100, 103, 101, 95, 116, 121, 112, 101,
        146, 166, 83, 116, 114, 105, 110, 103, 194, 192, 147, 165, 108, 97, 121, 101, 114, 146,
        166, 83, 116, 114, 105, 110, 103, 194, 192, 147, 170, 99, 114, 101, 97, 116, 101, 100, 95,
        97, 116, 146, 165, 70, 108, 111, 97, 116, 194, 192, 147, 170, 117, 112, 100, 97, 116, 101,
        100, 95, 97, 116, 146, 165, 70, 108, 111, 97, 116, 194, 192, 147, 167, 118, 101, 114, 115,
        105, 111, 110, 146, 163, 73, 110, 116, 194, 129, 165, 67, 111, 110, 115, 116, 145, 129,
        163, 78, 117, 109, 129, 163, 73, 110, 116, 1, 147, 170, 99, 111, 110, 102, 105, 100, 101,
        110, 99, 101, 146, 165, 70, 108, 111, 97, 116, 194, 129, 165, 67, 111, 110, 115, 116, 145,
        129, 163, 78, 117, 109, 129, 165, 70, 108, 111, 97, 116, 203, 63, 240, 0, 0, 0, 0, 0, 0,
        147, 166, 119, 101, 105, 103, 104, 116, 146, 165, 70, 108, 111, 97, 116, 194, 129, 165, 67,
        111, 110, 115, 116, 145, 129, 163, 78, 117, 109, 129, 165, 70, 108, 111, 97, 116, 203, 63,
        224, 0, 0, 0, 0, 0, 0, 147, 172, 116, 111, 109, 98, 115, 116, 111, 110, 101, 95, 97, 116,
        146, 165, 70, 108, 111, 97, 116, 194, 129, 165, 67, 111, 110, 115, 116, 145, 129, 163, 78,
        117, 109, 129, 165, 70, 108, 111, 97, 116, 203, 0, 0, 0, 0, 0, 0, 0, 0, 147, 165, 112, 114,
        111, 112, 115, 146, 164, 74, 115, 111, 110, 194, 129, 165, 65, 112, 112, 108, 121, 146,
        174, 79, 80, 95, 74, 83, 79, 78, 95, 79, 66, 74, 69, 67, 84, 144, 144, 144, 144, 166, 78,
        111, 114, 109, 97, 108, 194, 133, 168, 102, 114, 111, 109, 95, 105, 100, 120, 146, 157,
        173, 101, 100, 103, 101, 58, 102, 114, 111, 109, 95, 105, 100, 120, 8, 146, 147, 147, 168,
        102, 114, 111, 109, 95, 117, 105, 100, 146, 166, 83, 116, 114, 105, 110, 103, 194, 192,
        147, 169, 101, 100, 103, 101, 95, 116, 121, 112, 101, 146, 166, 83, 116, 114, 105, 110,
        103, 194, 192, 147, 163, 117, 105, 100, 146, 166, 83, 116, 114, 105, 110, 103, 194, 192,
        144, 144, 144, 144, 166, 78, 111, 114, 109, 97, 108, 194, 128, 128, 128, 128, 160, 147, 1,
        3, 0, 171, 102, 114, 111, 109, 95, 116, 111, 95, 105, 100, 120, 146, 157, 176, 101, 100,
        103, 101, 58, 102, 114, 111, 109, 95, 116, 111, 95, 105, 100, 120, 25, 146, 147, 147, 168,
        102, 114, 111, 109, 95, 117, 105, 100, 146, 166, 83, 116, 114, 105, 110, 103, 194, 192,
        147, 166, 116, 111, 95, 117, 105, 100, 146, 166, 83, 116, 114, 105, 110, 103, 194, 192,
        147, 163, 117, 105, 100, 146, 166, 83, 116, 114, 105, 110, 103, 194, 192, 144, 144, 144,
        144, 166, 78, 111, 114, 109, 97, 108, 194, 128, 128, 128, 128, 160, 147, 1, 2, 0, 166, 116,
        111, 95, 105, 100, 120, 146, 157, 171, 101, 100, 103, 101, 58, 116, 111, 95, 105, 100, 120,
        9, 146, 147, 147, 166, 116, 111, 95, 117, 105, 100, 146, 166, 83, 116, 114, 105, 110, 103,
        194, 192, 147, 169, 101, 100, 103, 101, 95, 116, 121, 112, 101, 146, 166, 83, 116, 114,
        105, 110, 103, 194, 192, 147, 163, 117, 105, 100, 146, 166, 83, 116, 114, 105, 110, 103,
        194, 192, 144, 144, 144, 144, 166, 78, 111, 114, 109, 97, 108, 194, 128, 128, 128, 128,
        160, 147, 2, 3, 0, 173, 116, 111, 109, 98, 115, 116, 111, 110, 101, 95, 105, 100, 120, 146,
        157, 178, 101, 100, 103, 101, 58, 116, 111, 109, 98, 115, 116, 111, 110, 101, 95, 105, 100,
        120, 23, 146, 146, 147, 172, 116, 111, 109, 98, 115, 116, 111, 110, 101, 95, 97, 116, 146,
        165, 70, 108, 111, 97, 116, 194, 129, 165, 67, 111, 110, 115, 116, 145, 129, 163, 78, 117,
        109, 129, 165, 70, 108, 111, 97, 116, 203, 0, 0, 0, 0, 0, 0, 0, 0, 147, 163, 117, 105, 100,
        146, 166, 83, 116, 114, 105, 110, 103, 194, 192, 144, 144, 144, 144, 166, 78, 111, 114,
        109, 97, 108, 194, 128, 128, 128, 128, 160, 146, 10, 0, 168, 116, 121, 112, 101, 95, 105,
        100, 120, 146, 157, 173, 101, 100, 103, 101, 58, 116, 121, 112, 101, 95, 105, 100, 120, 10,
        146, 146, 147, 169, 101, 100, 103, 101, 95, 116, 121, 112, 101, 146, 166, 83, 116, 114,
        105, 110, 103, 194, 192, 147, 163, 117, 105, 100, 146, 166, 83, 116, 114, 105, 110, 103,
        194, 192, 144, 144, 144, 144, 166, 78, 111, 114, 109, 97, 108, 194, 128, 128, 128, 128,
        160, 146, 3, 0, 128, 128, 128, 160,
    ];

    #[test]
    fn legacy_catalog_without_tt_gc_floor() {
        // The exact failure mode from prod: this MUST decode.
        let handle = RelationHandle::decode(LEGACY_EDGE_CATALOG)
            .expect("legacy 13-field catalog must still decode after the field move");
        assert_eq!(handle.name, "edge");
        assert!(
            handle.tt_gc_floor.is_none(),
            "missing trailing field must default to None"
        );
        // full nested decode really happened (secondary index survived)
        assert!(handle.indices.contains_key("from_idx"));

        // And the current write format (self-describing map via with_struct_map)
        // round-trips too, so both on-disk encodings are readable.
        let mut buf = Vec::new();
        handle
            .serialize(&mut Serializer::new(&mut buf).with_struct_map())
            .unwrap();
        let reread = RelationHandle::decode(&buf).expect("map-encoded catalog must decode");
        assert_eq!(reread.name, "edge");
        assert!(reread.indices.contains_key("from_idx"));
    }
}
