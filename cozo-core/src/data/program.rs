/*
 * Copyright 2022, The Cozo Project Authors.
 *
 * This Source Code Form is subject to the terms of the Mozilla Public License, v. 2.0.
 * If a copy of the MPL was not distributed with this file,
 * You can obtain one at https://mozilla.org/MPL/2.0/.
 */

use std::collections::btree_map::Entry;
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::{Debug, Display, Formatter};
use std::sync::Arc;

use miette::{bail, ensure, miette, Diagnostic, Result};
use rustc_hash::FxHashSet;
use smallvec::SmallVec;
use smartstring::{LazyCompact, SmartString};
use thiserror::Error;

use crate::data::aggr::Aggregation;
use crate::data::expr::Expr;
use crate::data::relation::StoredRelationMetadata;
use crate::data::symb::{Symbol, PROG_ENTRY};
use crate::data::tuple::Tuple;
use crate::data::value::{DataValue, ValidityTs};
use crate::fixed_rule::{FixedRule, FixedRuleHandle};
use crate::fts::FtsIndexManifest;
use crate::parse::SourceSpan;
use crate::query::compile::ContainedRuleMultiplicity;
use crate::query::logical::{Disjunction, NamedFieldNotFound};
use crate::runtime::hnsw::HnswIndexManifest;
use crate::runtime::minhash_lsh::{LshSearch, MinHashLshIndexManifest};
use crate::runtime::relation::{
    AccessLevel, InputRelationHandle, InsufficientAccessLevel, RelationHandle,
};
use crate::runtime::temp_store::EpochStore;
use crate::runtime::transact::SessionTx;

#[derive(Debug, Clone, Eq, PartialEq)]
pub(crate) enum QueryAssertion {
    AssertNone(SourceSpan),
    AssertSome(SourceSpan),
}

#[derive(Debug, Copy, Clone, Eq, PartialEq)]
pub(crate) enum ReturnMutation {
    NotReturning,
    Returning,
}

/// Join-reorder policy for a query (mnestic fork, 0.10.5). Default `Greedy`: a
/// deterministic, stat-free min-new-vars greedy reorder of eligible positive
/// conjunctions (see `query::reorder::greedy_reorder_conjunction`). `:reorder
/// written` selects `Written`, which leaves the authored atom order untouched.
#[derive(Debug, Copy, Clone, Eq, PartialEq, Default)]
pub enum ReorderMode {
    #[default]
    Greedy,
    Written,
}

#[derive(Clone, PartialEq, Default)]
pub struct QueryOutOptions {
    pub limit: Option<usize>,
    pub offset: Option<usize>,
    /// Terminate query with an error if it exceeds this many seconds.
    pub timeout: Option<f64>,
    /// Terminate query with an error if its materialization exceeds this many
    /// estimated bytes (mnestic fork, query memory budget; spec
    /// `docs/specs/memory-budget.md`). Combined via `min` with the per-call
    /// and Db-default limits — a block can only tighten the budget.
    pub mem_limit: Option<usize>,
    /// Join-reorder policy (mnestic fork, 0.10.5). Default `Greedy`; `:reorder
    /// written` opts out. A `:limit` without `:sort` also forces `Written` at
    /// normalization time to keep the returned row subset stable.
    pub reorder: ReorderMode,
    /// Sleep after performing the query for this number of seconds. Ignored in WASM.
    pub sleep: Option<f64>,
    /// Default transaction-time for every tt-stamped relation atom in this
    /// query that lacks an explicit `tt:` selector (mnestic fork,
    /// bitemporality §4 `:as_of`). Explicit per-atom selectors win; plain and
    /// vt-only relations are unaffected.
    pub as_of: Option<ValidityTs>,
    pub sorters: Vec<(Symbol, SortDir)>,
    pub store_relation: Option<(InputRelationHandle, RelationOp, ReturnMutation)>,
    pub assertion: Option<QueryAssertion>,
}

impl Debug for QueryOutOptions {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        write!(f, "{self}")
    }
}

impl Display for QueryOutOptions {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        if let Some(l) = self.limit {
            writeln!(f, ":limit {l};")?;
        }
        if let Some(l) = self.offset {
            writeln!(f, ":offset {l};")?;
        }
        if let Some(l) = self.mem_limit {
            writeln!(f, ":mem_limit {l};")?;
        }
        if let Some(l) = self.timeout {
            writeln!(f, ":timeout {l};")?;
        }
        if self.reorder == ReorderMode::Written {
            writeln!(f, ":reorder written;")?;
        }
        for (symb, dir) in &self.sorters {
            write!(f, ":order ")?;
            if *dir == SortDir::Dsc {
                write!(f, "-")?;
            }
            writeln!(f, "{symb};")?;
        }
        if let Some((
            InputRelationHandle {
                name,
                metadata: StoredRelationMetadata { keys, non_keys },
                key_bindings,
                dep_bindings,
                ..
            },
            op,
            return_mutation,
        )) = &self.store_relation
        {
            if *return_mutation == ReturnMutation::Returning {
                writeln!(f, ":returning")?;
            }
            match op {
                RelationOp::Create => {
                    write!(f, ":create ")?;
                }
                RelationOp::Replace => {
                    write!(f, ":replace ")?;
                }
                RelationOp::Reconcile => {
                    write!(f, ":reconcile ")?;
                }
                RelationOp::Insert => {
                    write!(f, ":insert ")?;
                }
                RelationOp::Put => {
                    write!(f, ":put ")?;
                }
                RelationOp::Update => {
                    write!(f, ":update ")?;
                }
                RelationOp::Rm => {
                    write!(f, ":rm ")?;
                }
                RelationOp::Delete => {
                    write!(f, ":delete ")?;
                }
                RelationOp::Ensure => {
                    write!(f, ":ensure ")?;
                }
                RelationOp::EnsureNot => {
                    write!(f, ":ensure_not ")?;
                }
            }
            write!(f, "{name} {{")?;
            let mut is_first = true;
            for (col, bind) in keys.iter().zip(key_bindings) {
                if is_first {
                    is_first = false
                } else {
                    write!(f, ", ")?;
                }
                write!(f, "{}: {}", col.name, col.typing)?;
                if let Some(gen) = &col.default_gen {
                    write!(f, " default {gen}")?;
                } else {
                    write!(f, " = {bind}")?;
                }
            }
            write!(f, " => ")?;
            let mut is_first = true;
            for (col, bind) in non_keys.iter().zip(dep_bindings) {
                if is_first {
                    is_first = false
                } else {
                    write!(f, ", ")?;
                }
                write!(f, "{}: {}", col.name, col.typing)?;
                if let Some(gen) = &col.default_gen {
                    write!(f, " default {gen}")?;
                } else {
                    write!(f, " = {bind}")?;
                }
            }
            writeln!(f, "}};")?;
        }

        if let Some(a) = &self.assertion {
            match a {
                QueryAssertion::AssertNone(_) => {
                    writeln!(f, ":assert none;")?;
                }
                QueryAssertion::AssertSome(_) => {
                    writeln!(f, ":assert some;")?;
                }
            }
        }

        Ok(())
    }
}

impl QueryOutOptions {
    pub(crate) fn num_to_take(&self) -> Option<usize> {
        match (self.limit, self.offset) {
            (None, _) => None,
            (Some(i), None) => Some(i),
            (Some(i), Some(j)) => Some(i + j),
        }
    }
}

#[derive(Debug, Copy, Clone, Eq, PartialEq)]
pub enum SortDir {
    Asc,
    Dsc,
}

#[derive(Debug, Copy, Clone, Eq, PartialEq)]
pub enum RelationOp {
    Create,
    Replace,
    /// `:reconcile` (mnestic fork, provenance semirings R3): declare the
    /// query output to BE a TxTime relation's new current belief — the
    /// engine diffs against the resolved current belief and buffers
    /// assertions + retractions as one belief event.
    Reconcile,
    Put,
    Insert,
    Update,
    Rm,
    Delete,
    Ensure,
    EnsureNot,
}

#[derive(Default)]
pub(crate) struct TempSymbGen {
    last_id: u32,
}

impl TempSymbGen {
    pub(crate) fn next(&mut self, span: SourceSpan) -> Symbol {
        self.last_id += 1;
        Symbol::new(&format!("*{}", self.last_id) as &str, span)
    }
    pub(crate) fn next_ignored(&mut self, span: SourceSpan) -> Symbol {
        self.last_id += 1;
        Symbol::new(&format!("~{}", self.last_id) as &str, span)
    }
}

#[derive(Debug, Clone)]
pub enum InputInlineRulesOrFixed {
    Rules { rules: Vec<InputInlineRule> },
    Fixed { fixed: FixedRuleApply },
}

impl InputInlineRulesOrFixed {
    pub(crate) fn first_span(&self) -> SourceSpan {
        match self {
            InputInlineRulesOrFixed::Rules { rules, .. } => rules[0].span,
            InputInlineRulesOrFixed::Fixed { fixed, .. } => fixed.span,
        }
    }
    // pub(crate) fn used_rule(&self, rule_name: &Symbol) -> bool {
    //     match self {
    //         InputInlineRulesOrFixed::Rules { rules, .. } => rules
    //             .iter()
    //             .any(|rule| rule.body.iter().any(|atom| atom.used_rule(rule_name))),
    //         InputInlineRulesOrFixed::Fixed { fixed, .. } => fixed.rule_args.iter().any(|arg| {
    //             if let FixedRuleArg::InMem { name, .. } = arg {
    //                 if name == rule_name {
    //                     return true;
    //                 }
    //             }
    //             false
    //         }),
    //     }
    // }
}

#[derive(Clone)]
pub struct FixedRuleApply {
    pub fixed_handle: FixedRuleHandle,
    pub rule_args: Vec<FixedRuleArg>,
    pub options: Arc<BTreeMap<SmartString<LazyCompact>, Expr>>,
    pub head: Vec<Symbol>,
    pub arity: usize,
    pub span: SourceSpan,
    pub fixed_impl: Arc<Box<dyn FixedRule>>,
    /// Query-level `:as_of` transaction-time selector propagated to graph projections (EA4 Batch 4.2).
    pub tx_valid_at: Option<ValidityTs>,
}

impl FixedRuleApply {
    pub(crate) fn arity(&self) -> Result<usize> {
        self.fixed_impl
            .as_ref()
            .arity(&self.options, &self.head, self.span)
    }
}

impl Debug for FixedRuleApply {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FixedRuleApply")
            .field("name", &self.fixed_handle.name)
            .field("rules", &self.rule_args)
            .field("options", &self.options)
            .finish()
    }
}

pub(crate) struct MagicFixedRuleApply {
    pub(crate) fixed_handle: FixedRuleHandle,
    pub(crate) rule_args: Vec<MagicFixedRuleRuleArg>,
    pub(crate) options: Arc<BTreeMap<SmartString<LazyCompact>, Expr>>,
    pub(crate) span: SourceSpan,
    pub(crate) arity: usize,
    pub(crate) fixed_impl: Arc<Box<dyn FixedRule>>,
    pub(crate) tx_valid_at: Option<ValidityTs>,
}

#[derive(Error, Diagnostic, Debug)]
#[error("Cannot find a required named option '{name}' for '{rule_name}'")]
#[diagnostic(code(fixed_rule::arg_not_found))]
pub(crate) struct FixedRuleOptionNotFoundError {
    pub(crate) name: String,
    #[label]
    pub(crate) span: SourceSpan,
    pub(crate) rule_name: String,
}

#[derive(Error, Diagnostic, Debug)]
#[error("Wrong value for option '{name}' of '{rule_name}'")]
#[diagnostic(code(fixed_rule::arg_wrong))]
pub(crate) struct WrongFixedRuleOptionError {
    pub(crate) name: String,
    #[label]
    pub(crate) span: SourceSpan,
    pub(crate) rule_name: String,
    #[help]
    pub(crate) help: String,
}

impl MagicFixedRuleApply {
    #[allow(dead_code)]
    pub(crate) fn relation_with_min_len(
        &self,
        idx: usize,
        len: usize,
        tx: &SessionTx<'_>,
        stores: &BTreeMap<MagicSymbol, EpochStore>,
    ) -> Result<&MagicFixedRuleRuleArg> {
        #[derive(Error, Diagnostic, Debug)]
        #[error("Input relation to fixed rule has insufficient arity")]
        #[diagnostic(help("Arity should be at least {0} but is {1}"))]
        #[diagnostic(code(fixed_rule::input_relation_bad_arity))]
        struct InputRelationArityError(usize, usize, #[label] SourceSpan);

        let rel = self.relation(idx)?;
        let arity = rel.arity(tx, stores)?;
        ensure!(
            arity >= len,
            InputRelationArityError(len, arity, rel.span())
        );
        Ok(rel)
    }
    pub(crate) fn relations_count(&self) -> usize {
        self.rule_args.len()
    }
    pub(crate) fn relation(&self, idx: usize) -> Result<&MagicFixedRuleRuleArg> {
        #[derive(Error, Diagnostic, Debug)]
        #[error("Cannot find a required positional argument at index {idx} for '{rule_name}'")]
        #[diagnostic(code(fixed_rule::not_enough_args))]
        pub(crate) struct FixedRuleNotEnoughRelationError {
            idx: usize,
            #[label]
            span: SourceSpan,
            rule_name: String,
        }

        Ok(self
            .rule_args
            .get(idx)
            .ok_or_else(|| FixedRuleNotEnoughRelationError {
                idx,
                span: self.span,
                rule_name: self.fixed_handle.name.to_string(),
            })?)
    }
}

impl Debug for MagicFixedRuleApply {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FixedRuleApply")
            .field("name", &self.fixed_handle.name)
            .field("rules", &self.rule_args)
            .field("options", &self.options)
            .finish()
    }
}

#[derive(Clone)]
pub enum FixedRuleArg {
    InMem {
        name: Symbol,
        bindings: Vec<Symbol>,
        span: SourceSpan,
    },
    Stored {
        name: Symbol,
        bindings: Vec<Symbol>,
        valid_at: Option<ValidityTs>,
        /// transaction-time selector (mnestic fork, bitemporality)
        tx_valid_at: Option<ValidityTs>,
        span: SourceSpan,
    },
    NamedStored {
        name: Symbol,
        bindings: BTreeMap<SmartString<LazyCompact>, Symbol>,
        valid_at: Option<ValidityTs>,
        /// transaction-time selector (mnestic fork, bitemporality)
        tx_valid_at: Option<ValidityTs>,
        span: SourceSpan,
    },
}

impl Debug for FixedRuleArg {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        write!(f, "{self}")
    }
}

impl Display for FixedRuleArg {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        match self {
            FixedRuleArg::InMem { name, bindings, .. } => {
                write!(f, "{name}")?;
                f.debug_list().entries(bindings).finish()?;
            }
            FixedRuleArg::Stored { name, bindings, .. } => {
                write!(f, ":{name}")?;
                f.debug_list().entries(bindings).finish()?;
            }
            FixedRuleArg::NamedStored { name, bindings, .. } => {
                write!(f, "*")?;
                let mut sf = f.debug_struct(name);
                for (k, v) in bindings {
                    sf.field(k, v);
                }
                sf.finish()?;
            }
        }
        Ok(())
    }
}

#[derive(Debug)]
pub(crate) enum MagicFixedRuleRuleArg {
    InMem {
        name: MagicSymbol,
        bindings: Vec<Symbol>,
        span: SourceSpan,
    },
    Stored {
        name: Symbol,
        bindings: Vec<Symbol>,
        valid_at: Option<ValidityTs>,
        /// transaction-time selector (mnestic fork, bitemporality)
        tx_valid_at: Option<ValidityTs>,
        span: SourceSpan,
    },
}

impl MagicFixedRuleRuleArg {
    #[allow(dead_code)]
    pub(crate) fn bindings(&self) -> &[Symbol] {
        match self {
            MagicFixedRuleRuleArg::InMem { bindings, .. }
            | MagicFixedRuleRuleArg::Stored { bindings, .. } => bindings,
        }
    }
    #[allow(dead_code)]
    pub(crate) fn span(&self) -> SourceSpan {
        match self {
            MagicFixedRuleRuleArg::InMem { span, .. }
            | MagicFixedRuleRuleArg::Stored { span, .. } => *span,
        }
    }
    pub(crate) fn get_binding_map(&self, starting: usize) -> BTreeMap<Symbol, usize> {
        let bindings = match self {
            MagicFixedRuleRuleArg::InMem { bindings, .. }
            | MagicFixedRuleRuleArg::Stored { bindings, .. } => bindings,
        };
        bindings
            .iter()
            .enumerate()
            .map(|(idx, symb)| (symb.clone(), idx + starting))
            .collect()
    }
}

/// This is a single query, as you'd find between `{}` in a chained query script or with no `{}` in a single query script.
#[derive(Debug, Clone)]
pub struct InputProgram {
    /// A mapping of names to rules.  The entry rule must be named `?`.
    ///
    /// Ex: `?` in `?[a, b] := ...`
    pub prog: BTreeMap<Symbol, InputInlineRulesOrFixed>,
    pub out_opts: QueryOutOptions,
    pub disable_magic_rewrite: bool,
    /// Invocation-wide parameters, retained for stored-query expansion after
    /// the caller has been parsed (mnestic fork, stored queries v1).
    pub param_pool: Arc<BTreeMap<String, DataValue>>,
}

impl Display for InputProgram {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        for (name, rules) in &self.prog {
            match rules {
                InputInlineRulesOrFixed::Rules { rules, .. } => {
                    for InputInlineRule {
                        head, aggr, body, ..
                    } in rules
                    {
                        write!(f, "{name}[")?;

                        for (i, (h, a)) in head.iter().zip(aggr).enumerate() {
                            if i > 0 {
                                write!(f, ", ")?;
                            }
                            if let Some((aggr, aggr_args)) = a {
                                write!(f, "{}({}", aggr.name, h)?;
                                for aga in aggr_args {
                                    write!(f, ", {aga}")?;
                                }
                                write!(f, ")")?;
                            } else {
                                write!(f, "{h}")?;
                            }
                        }
                        write!(f, "] := ")?;
                        for (i, atom) in body.iter().enumerate() {
                            if i > 0 {
                                write!(f, ", ")?;
                            }
                            write!(f, "{atom}")?;
                        }
                        writeln!(f, ";")?;
                    }
                }
                InputInlineRulesOrFixed::Fixed {
                    fixed:
                        FixedRuleApply {
                            fixed_handle: handle,
                            rule_args,
                            options,
                            head,
                            ..
                        },
                } => {
                    write!(f, "{name}")?;
                    f.debug_list().entries(head).finish()?;
                    write!(f, " <~ ")?;
                    write!(f, "{}(", handle.name)?;
                    let mut first = true;
                    for rule_arg in rule_args {
                        if first {
                            first = false;
                        } else {
                            write!(f, ", ")?;
                        }
                        write!(f, "{rule_arg}")?;
                    }
                    for (k, v) in options.as_ref() {
                        if first {
                            first = false;
                        } else {
                            write!(f, ", ")?;
                        }
                        write!(f, "{k}: {v}")?;
                    }
                    writeln!(f, ");")?;
                }
            }
        }
        write!(f, "{}", self.out_opts)?;
        Ok(())
    }
}

#[derive(Debug, Diagnostic, Error)]
#[error("Entry head not found")]
#[diagnostic(code(parser::no_entry_head))]
#[diagnostic(help("You need to explicitly name your entry arguments"))]
struct EntryHeadNotExplicitlyDefinedError(#[label] SourceSpan);

#[derive(Debug, Diagnostic, Error)]
#[error("Program has no entry")]
#[diagnostic(code(parser::no_entry))]
#[diagnostic(help("You need to have one rule named '?'"))]
pub(crate) struct NoEntryError;

impl InputProgram {
    pub(crate) fn needs_write_lock(&self) -> Option<SmartString<LazyCompact>> {
        if let Some((h, _, _)) = &self.out_opts.store_relation {
            if !h.name.name.starts_with('_') {
                Some(h.name.name.clone())
            } else {
                None
            }
        } else {
            None
        }
    }

    pub(crate) fn get_entry_arity(&self) -> Result<usize> {
        if let Some(entry) = self.prog.get(&Symbol::new(PROG_ENTRY, SourceSpan(0, 0))) {
            return match entry {
                InputInlineRulesOrFixed::Rules { rules } => Ok(rules.last().unwrap().head.len()),
                InputInlineRulesOrFixed::Fixed { fixed } => fixed.arity(),
            };
        }

        Err(NoEntryError.into())
    }
    pub(crate) fn get_entry_out_head_or_default(&self) -> Result<Vec<Symbol>> {
        match self.get_entry_out_head() {
            Ok(r) => Ok(r),
            Err(_) => {
                let arity = self.get_entry_arity()?;
                Ok((0..arity)
                    .map(|i| Symbol::new(format!("_{i}"), SourceSpan(0, 0)))
                    .collect())
            }
        }
    }
    pub(crate) fn get_entry_out_head(&self) -> Result<Vec<Symbol>> {
        if let Some(entry) = self.prog.get(&Symbol::new(PROG_ENTRY, SourceSpan(0, 0))) {
            return match entry {
                InputInlineRulesOrFixed::Rules { rules } => {
                    let head = &rules.last().unwrap().head;
                    let mut ret = Vec::with_capacity(head.len());
                    let aggrs = &rules.last().unwrap().aggr;
                    for (symb, aggr) in head.iter().zip(aggrs.iter()) {
                        if let Some((aggr, _)) = aggr {
                            ret.push(Symbol::new(
                                format!(
                                    "{}({})",
                                    // custom aggregates (mnestic fork, R0b)
                                    // carry their raw registered name
                                    aggr.name
                                        .strip_prefix("AGGR_")
                                        .map(|n| n.to_ascii_lowercase())
                                        .unwrap_or_else(|| aggr.name.to_string()),
                                    symb
                                ),
                                symb.span,
                            ))
                        } else {
                            ret.push(symb.clone())
                        }
                    }
                    Ok(ret)
                }
                InputInlineRulesOrFixed::Fixed { fixed } => {
                    if fixed.head.is_empty() {
                        Err(EntryHeadNotExplicitlyDefinedError(entry.first_span()).into())
                    } else {
                        Ok(fixed.head.to_vec())
                    }
                }
            };
        }

        Err(NoEntryError.into())
    }
    pub(crate) fn into_normalized_program(
        mut self,
        tx: &SessionTx<'_>,
    ) -> Result<(NormalFormProgram, QueryOutOptions)> {
        // `:as_of` (mnestic fork, bitemporality §4): inject the query-level
        // default tt into every tt-stamped relation atom lacking an explicit
        // selector. Kind-aware — plain and vt-only relations are untouched,
        // so mixed queries keep working (with only their tt-stamped atoms
        // pinned; the docs call out the partial-reproducibility caveat).
        let mut lookup_handles = BTreeMap::new();
        if let Some(t) = self.out_opts.as_of {
            let mut applied = false;
            for rules_or_fixed in self.prog.values_mut() {
                apply_as_of_default(rules_or_fixed, t, tx, &mut applied, &mut lookup_handles)?;
            }
            if !applied {
                bail!(
                    "`:as_of` given, but the query references no transaction-time-stamped relation"
                );
            }
        }
        // mnestic (join-reorder, 0.10.5): the per-query reorder policy. A
        // `:limit` without `:sort` forces `Written` regardless of the requested
        // mode — under a reordered plan an early-returning bare `:limit` could
        // yield a different (still-valid) row subset, so we keep the authored
        // order there. `key_arity_cache` memoizes primary-key arities across all
        // rules in this program (SessionTx has no relation-handle cache).
        let reorder_mode = if self.out_opts.limit.is_some() && self.out_opts.sorters.is_empty() {
            ReorderMode::Written
        } else {
            self.out_opts.reorder
        };
        let mut key_arity_cache: BTreeMap<Symbol, Option<usize>> = BTreeMap::new();

        let mut prog: BTreeMap<Symbol, _> = Default::default();
        for (k, rules_or_fixed) in self.prog {
            match rules_or_fixed {
                InputInlineRulesOrFixed::Rules { rules } => {
                    let mut collected_rules = vec![];
                    for rule in rules {
                        let mut counter = -1;
                        let mut gen_symb = |span| {
                            counter += 1;
                            Symbol::new(&format!("***{counter}") as &str, span)
                        };
                        let normalized_body = InputAtom::Conjunction {
                            inner: rule.body,
                            span: rule.span,
                        }
                        .disjunctive_normal_form(tx, &lookup_handles)?;
                        let mut new_head = Vec::with_capacity(rule.head.len());
                        let mut seen: BTreeMap<&Symbol, Vec<Symbol>> = BTreeMap::default();
                        for symb in rule.head.iter() {
                            match seen.entry(symb) {
                                Entry::Vacant(e) => {
                                    e.insert(vec![]);
                                    new_head.push(symb.clone());
                                }
                                Entry::Occupied(mut e) => {
                                    let new_symb = gen_symb(symb.span);
                                    e.get_mut().push(new_symb.clone());
                                    new_head.push(new_symb);
                                }
                            }
                        }
                        for conj in normalized_body.inner {
                            let mut body = conj.0;
                            for (old_symb, new_symbs) in seen.iter() {
                                for new_symb in new_symbs.iter() {
                                    body.push(NormalFormAtom::Unification(Unification {
                                        binding: new_symb.clone(),
                                        expr: Expr::Binding {
                                            var: (*old_symb).clone(),
                                            tuple_pos: None,
                                        },
                                        one_many_unif: false,
                                        span: new_symb.span,
                                    }))
                                }
                            }
                            let normalized_rule = NormalFormInlineRule {
                                head: new_head.clone(),
                                aggr: rule.aggr.clone(),
                                body,
                            };
                            collected_rules.push(normalized_rule.convert_to_well_ordered_rule(
                                tx,
                                reorder_mode,
                                &k,
                                &mut key_arity_cache,
                            )?);
                        }
                    }
                    prog.insert(
                        k.clone(),
                        NormalFormRulesOrFixed::Rules {
                            rules: collected_rules,
                        },
                    );
                }
                InputInlineRulesOrFixed::Fixed { fixed } => {
                    prog.insert(k.clone(), NormalFormRulesOrFixed::Fixed { fixed });
                }
            }
        }
        Ok((
            NormalFormProgram {
                prog,
                disable_magic_rewrite: self.disable_magic_rewrite,
            },
            self.out_opts,
        ))
    }
}

#[derive(Debug)]
pub(crate) struct StratifiedNormalFormProgram(pub(crate) Vec<NormalFormProgram>);

#[derive(Debug)]
pub(crate) enum NormalFormRulesOrFixed {
    Rules { rules: Vec<NormalFormInlineRule> },
    Fixed { fixed: FixedRuleApply },
}

impl NormalFormRulesOrFixed {
    pub(crate) fn rules(&self) -> Option<&[NormalFormInlineRule]> {
        match self {
            NormalFormRulesOrFixed::Rules { rules: r } => Some(r),
            NormalFormRulesOrFixed::Fixed { fixed: _ } => None,
        }
    }
}

#[derive(Debug, Default)]
pub(crate) struct NormalFormProgram {
    pub(crate) prog: BTreeMap<Symbol, NormalFormRulesOrFixed>,
    pub(crate) disable_magic_rewrite: bool,
}

#[derive(Debug)]
pub(crate) struct StratifiedMagicProgram(pub(crate) Vec<MagicProgram>);

#[derive(Debug)]
pub(crate) enum MagicRulesOrFixed {
    Rules { rules: Vec<MagicInlineRule> },
    Fixed { fixed: MagicFixedRuleApply },
}

impl Default for MagicRulesOrFixed {
    fn default() -> Self {
        Self::Rules { rules: vec![] }
    }
}

impl MagicRulesOrFixed {
    pub(crate) fn arity(&self) -> Result<usize> {
        Ok(match self {
            MagicRulesOrFixed::Rules { rules } => rules.first().unwrap().head.len(),
            MagicRulesOrFixed::Fixed { fixed } => fixed.arity,
        })
    }
    pub(crate) fn mut_rules(&mut self) -> Option<&mut Vec<MagicInlineRule>> {
        match self {
            MagicRulesOrFixed::Rules { rules } => Some(rules),
            MagicRulesOrFixed::Fixed { fixed: _ } => None,
        }
    }
}

#[derive(Debug)]
pub(crate) struct MagicProgram {
    pub(crate) prog: BTreeMap<MagicSymbol, MagicRulesOrFixed>,
}

#[derive(Clone, Ord, PartialOrd, Eq, PartialEq)]
pub(crate) enum MagicSymbol {
    Muggle {
        inner: Symbol,
    },
    Magic {
        inner: Symbol,
        adornment: SmallVec<[bool; 8]>,
    },
    Input {
        inner: Symbol,
        adornment: SmallVec<[bool; 8]>,
    },
    Sup {
        inner: Symbol,
        adornment: SmallVec<[bool; 8]>,
        rule_idx: u16,
        sup_idx: u16,
    },
}

impl MagicSymbol {
    pub(crate) fn symbol(&self) -> &Symbol {
        match self {
            MagicSymbol::Muggle { inner, .. }
            | MagicSymbol::Magic { inner, .. }
            | MagicSymbol::Input { inner, .. }
            | MagicSymbol::Sup { inner, .. } => inner,
        }
    }
}

impl Display for MagicSymbol {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        write!(f, "{self:?}")
    }
}

impl Debug for MagicSymbol {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        match self {
            MagicSymbol::Muggle { inner } => write!(f, "{}", inner.name),
            MagicSymbol::Magic { inner, adornment } => {
                write!(f, "{}|M", inner.name)?;
                for b in adornment {
                    if *b {
                        write!(f, "b")?
                    } else {
                        write!(f, "f")?
                    }
                }
                Ok(())
            }
            MagicSymbol::Input { inner, adornment } => {
                write!(f, "{}|I", inner.name)?;
                for b in adornment {
                    if *b {
                        write!(f, "b")?
                    } else {
                        write!(f, "f")?
                    }
                }
                Ok(())
            }
            MagicSymbol::Sup {
                inner,
                adornment,
                rule_idx,
                sup_idx,
            } => {
                write!(f, "{}|S.{}.{}", inner.name, rule_idx, sup_idx)?;
                for b in adornment {
                    if *b {
                        write!(f, "b")?
                    } else {
                        write!(f, "f")?
                    }
                }
                Ok(())
            }
        }
    }
}

impl MagicSymbol {
    pub(crate) fn as_plain_symbol(&self) -> &Symbol {
        match self {
            MagicSymbol::Muggle { inner, .. }
            | MagicSymbol::Magic { inner, .. }
            | MagicSymbol::Input { inner, .. }
            | MagicSymbol::Sup { inner, .. } => inner,
        }
    }
    pub(crate) fn magic_adornment(&self) -> &[bool] {
        match self {
            MagicSymbol::Muggle { .. } => &[],
            MagicSymbol::Magic { adornment, .. }
            | MagicSymbol::Input { adornment, .. }
            | MagicSymbol::Sup { adornment, .. } => adornment,
        }
    }
    pub(crate) fn has_bound_adornment(&self) -> bool {
        self.magic_adornment().iter().any(|b| *b)
    }
    pub(crate) fn is_prog_entry(&self) -> bool {
        if let MagicSymbol::Muggle { inner } = self {
            inner.is_prog_entry()
        } else {
            false
        }
    }
}

#[derive(Debug, Clone)]
pub struct InputInlineRule {
    pub head: Vec<Symbol>,
    pub aggr: Vec<Option<(Aggregation, Vec<DataValue>)>>,
    pub body: Vec<InputAtom>,
    pub span: SourceSpan,
}

#[derive(Debug)]
pub(crate) struct NormalFormInlineRule {
    pub(crate) head: Vec<Symbol>,
    pub(crate) aggr: Vec<Option<(Aggregation, Vec<DataValue>)>>,
    pub(crate) body: Vec<NormalFormAtom>,
}

#[derive(Debug)]
pub(crate) struct MagicInlineRule {
    pub(crate) head: Vec<Symbol>,
    pub(crate) aggr: Vec<Option<(Aggregation, Vec<DataValue>)>>,
    pub(crate) body: Vec<MagicAtom>,
}

impl MagicInlineRule {
    pub(crate) fn contained_rules(&self) -> BTreeMap<MagicSymbol, ContainedRuleMultiplicity> {
        let mut coll = BTreeMap::new();
        for atom in self.body.iter() {
            match atom {
                MagicAtom::Rule(rule) | MagicAtom::NegatedRule(rule) => {
                    match coll.entry(rule.name.clone()) {
                        Entry::Vacant(ent) => {
                            ent.insert(ContainedRuleMultiplicity::One);
                        }
                        Entry::Occupied(mut ent) => {
                            *ent.get_mut() = ContainedRuleMultiplicity::Many;
                        }
                    }
                }
                _ => {}
            }
        }
        coll
    }
}

/// Apply the `:as_of` default tt to every tt-stamped relation atom lacking an
/// explicit selector (mnestic fork, bitemporality §4). Kind-aware via `tx`;
/// sets `applied` when at least one atom is (or already was) pinned.
fn apply_as_of_default(
    rules_or_fixed: &mut InputInlineRulesOrFixed,
    t: ValidityTs,
    tx: &SessionTx<'_>,
    applied: &mut bool,
    lookup_handles: &mut FtsLookupHandles,
) -> Result<()> {
    fn is_tt_stamped(name: &Symbol, tx: &SessionTx<'_>) -> bool {
        tx.get_relation(name, false)
            .map(|h| h.has_txtime())
            .unwrap_or(false)
    }
    fn unsupported(name: &str) -> miette::Report {
        #[derive(Debug, Error, Diagnostic)]
        #[error("historical search on transaction-time index {0} is not supported")]
        #[diagnostic(code(search::as_of_unsupported))]
        struct HistoricalSearchUnsupported(String);
        HistoricalSearchUnsupported(name.to_string()).into()
    }
    fn reject_index(name: &Symbol, tx: &SessionTx<'_>, applied: &mut bool) -> Result<()> {
        if let Some((base, _)) = name.name.split_once(':') {
            if tx.get_relation(base, false).is_ok_and(|h| h.has_txtime())
                && tx.get_relation(name, false).is_ok() {
                *applied = true;
                return Err(unsupported(&name.name));
            }
        }
        Ok(())
    }
    fn walk(
        atom: &mut InputAtom,
        t: ValidityTs,
        tx: &SessionTx<'_>,
        applied: &mut bool,
        lookup_handles: &mut FtsLookupHandles,
    ) -> Result<()> {
        match atom {
            InputAtom::Relation { inner } => {
                reject_index(&inner.name, tx, applied)?;
                if is_tt_stamped(&inner.name, tx) {
                    *applied = true;
                    if inner.tx_valid_at.is_none() {
                        inner.tx_valid_at = Some(t);
                    }
                }
            }
            InputAtom::NamedFieldRelation { inner } => {
                reject_index(&inner.name, tx, applied)?;
                if is_tt_stamped(&inner.name, tx) {
                    *applied = true;
                    if inner.tx_valid_at.is_none() {
                        inner.tx_valid_at = Some(t);
                    }
                }
            }
            InputAtom::Negation { inner, .. } => walk(inner, t, tx, applied, lookup_handles)?,
            InputAtom::Conjunction { inner, .. } | InputAtom::Disjunction { inner, .. } => {
                for a in inner {
                    walk(a, t, tx, applied, lookup_handles)?;
                }
            }
            InputAtom::Search { inner } => {
                if let Ok(handle) = tx.get_relation(&inner.relation, false) {
                    if handle.fts_indices.contains_key(&inner.index.name) {
                        if let Some(target) = inner.resolve_fts_lookup(tx, lookup_handles)? {
                            if target.has_txtime() {
                                return Err(unsupported(&target.name));
                            }
                            // Preserve the single evaluated target through normalization.
                            inner.parameters.insert(
                                "lookup".into(),
                                Expr::Const {
                                    val: DataValue::Str(target.name.clone()),
                                    span: inner.span,
                                },
                            );
                            lookup_handles.insert(target.name.clone(), target);
                        }
                    }
                    if handle.has_txtime() {
                        *applied = true;
                        if handle.is_tt_only() && handle.hnsw_indices.contains_key(&inner.index.name)
                        {
                            if inner.tx_valid_at.is_none() {
                                inner.tx_valid_at = Some(t);
                            }
                        } else {
                            return Err(unsupported(&inner.relation.name));
                        }
                    }
                }
            }
            InputAtom::Rule { .. } | InputAtom::Predicate { .. } | InputAtom::Unification { .. } => {}
        }
        Ok(())
    }
    match rules_or_fixed {
        InputInlineRulesOrFixed::Rules { rules } => {
            for rule in rules {
                for atom in rule.body.iter_mut() {
                    walk(atom, t, tx, applied, lookup_handles)?;
                }
            }
        }
        InputInlineRulesOrFixed::Fixed { fixed } => {
            #[cfg(feature = "graph-algo")]
            if let Some(graph_expr) = fixed.options.get("graph") {
                let proj_name = match graph_expr {
                    Expr::Binding { var, .. } => Some(var.name.to_string()),
                    Expr::Const {
                        val: DataValue::Str(s),
                        ..
                    } => Some(s.to_string()),
                    other => match other.clone().eval_to_const() {
                        Ok(DataValue::Str(s)) => Some(s.to_string()),
                        _ => None,
                    },
                };
                if let Some(proj_name) = proj_name {
                    if let Ok((_, edges_name, nodes_name)) = tx.projections.definition(&proj_name) {
                        let edges_tt = tx
                            .get_relation(&edges_name, false)
                            .is_ok_and(|h| h.has_txtime());
                        let nodes_tt = nodes_name
                            .as_deref()
                            .is_some_and(|n| tx.get_relation(n, false).is_ok_and(|h| h.has_txtime()));
                        if edges_tt || nodes_tt {
                            *applied = true;
                            if fixed.tx_valid_at.is_none() {
                                fixed.tx_valid_at = Some(t);
                            }
                        }
                    }
                }
            }
            for arg in fixed.rule_args.iter_mut() {
                match arg {
                    FixedRuleArg::Stored {
                        name, tx_valid_at, ..
                    }
                    | FixedRuleArg::NamedStored {
                        name, tx_valid_at, ..
                    } => {
                        reject_index(name, tx, applied)?;
                        if is_tt_stamped(name, tx) {
                            *applied = true;
                            if tx_valid_at.is_none() {
                                *tx_valid_at = Some(t);
                            }
                        }
                    }
                    FixedRuleArg::InMem { .. } => {}
                }
            }
        }
    }
    Ok(())
}

#[derive(Clone)]
pub enum InputAtom {
    Rule {
        inner: InputRuleApplyAtom,
    },
    NamedFieldRelation {
        inner: InputNamedFieldRelationApplyAtom,
    },
    Relation {
        inner: InputRelationApplyAtom,
    },
    Predicate {
        inner: Expr,
    },
    Negation {
        inner: Box<InputAtom>,
        span: SourceSpan,
    },
    Conjunction {
        inner: Vec<InputAtom>,
        span: SourceSpan,
    },
    Disjunction {
        inner: Vec<InputAtom>,
        span: SourceSpan,
    },
    /// `x = y` or `x in y`
    Unification {
        inner: Unification,
    },
    Search {
        inner: SearchInput,
    },
}

#[derive(Clone)]
pub struct SearchInput {
    pub relation: Symbol,
    pub index: Symbol,
    pub bindings: BTreeMap<SmartString<LazyCompact>, Expr>,
    pub parameters: BTreeMap<SmartString<LazyCompact>, Expr>,
    pub span: SourceSpan,
    pub tx_valid_at: Option<ValidityTs>,
}

#[derive(Clone, Debug)]
pub(crate) struct HnswSearch {
    pub(crate) base_handle: RelationHandle,
    pub(crate) idx_handle: RelationHandle,
    pub(crate) manifest: HnswIndexManifest,
    pub(crate) bindings: Vec<Symbol>,
    pub(crate) k: usize,
    pub(crate) ef: usize,
    pub(crate) query: Symbol,
    pub(crate) bind_field: Option<Symbol>,
    pub(crate) bind_field_idx: Option<Symbol>,
    pub(crate) bind_distance: Option<Symbol>,
    pub(crate) bind_vector: Option<Symbol>,
    pub(crate) radius: Option<f64>,
    pub(crate) filter: Option<Expr>,
    pub(crate) tx_valid_at: Option<ValidityTs>,
    pub(crate) span: SourceSpan,
}

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub(crate) enum FtsScoreKind {
    /// Okapi BM25 (mnestic fork default): `tf` saturation via `k1` + document-length
    /// normalization via `b`, and `OR` sums per-term contributions. See `fts/indexing.rs`.
    Bm25,
    /// Upstream `tf * idf` (no length normalization; `OR` takes max). Kept for compatibility.
    TfIdf,
    /// Raw term frequency (× booster).
    Tf,
}

#[derive(Clone, Debug)]
pub(crate) struct FtsSearch {
    pub(crate) lookup: Option<Arc<FtsLookup>>,
    pub(crate) base_handle: RelationHandle,
    pub(crate) idx_handle: RelationHandle,
    pub(crate) manifest: FtsIndexManifest,
    pub(crate) bindings: Vec<Symbol>,
    pub(crate) k: usize,
    /// BM25 term-frequency saturation parameter (only used when `score_kind == Bm25`).
    pub(crate) k1: f64,
    /// BM25 document-length normalization parameter, 0..=1 (only used when `score_kind == Bm25`).
    pub(crate) b: f64,
    pub(crate) query: Symbol,
    pub(crate) score_kind: FtsScoreKind,
    pub(crate) bind_score: Option<Symbol>,
    /// Binds, per returned document, the list of `[from, to]` byte offsets
    /// (into the original indexed text) of the occurrences that evidence the
    /// match — for a term, each occurrence's own span; for a phrase, first
    /// token's `from` to last matched token's `to` at each anchor. The offsets
    /// come straight off the postings (recorded by the analyzer that built the
    /// index), so they are index-consistent under stemming with no
    /// re-tokenization. Spec: docs/specs/fts-phrase-and-snippets.md §6.1.
    pub(crate) bind_spans: Option<Symbol>,
    /// Optional base-relation primary keys eligible for this search. The set is
    /// built once while normalizing the search atom and shared by every parent
    /// tuple through `Arc`; scoring still uses corpus-global BM25 statistics.
    pub(crate) candidates: Option<Arc<FxHashSet<Tuple>>>,
    // pub(crate) lax_mode: bool,
    pub(crate) filter: Option<Expr>,
    pub(crate) span: SourceSpan,
}

pub(crate) type FtsLookupHandles = BTreeMap<SmartString<LazyCompact>, RelationHandle>;

#[derive(Clone, Debug)]
pub(crate) struct FtsLookup {
    pub(crate) handle: RelationHandle,
    pub(crate) columns: Vec<(Symbol, usize)>,
}

impl HnswSearch {
    pub(crate) fn all_bindings(&self) -> impl Iterator<Item = &Symbol> {
        self.bindings
            .iter()
            .chain(self.bind_field.iter())
            .chain(self.bind_field_idx.iter())
            .chain(self.bind_distance.iter())
            .chain(self.bind_vector.iter())
    }
}

impl FtsSearch {
    pub(crate) fn all_bindings(&self) -> impl Iterator<Item = &Symbol> {
        self.bindings
            .iter()
            .chain(self.bind_score.iter())
            .chain(self.bind_spans.iter())
    }
}

impl SearchInput {
    fn normalize_lsh(
        mut self,
        base_handle: RelationHandle,
        idx_handle: RelationHandle,
        manifest: MinHashLshIndexManifest,
        gen: &mut TempSymbGen,
    ) -> Result<Disjunction> {
        let mut conj = Vec::with_capacity(self.bindings.len() + 8);
        let mut bindings = Vec::with_capacity(self.bindings.len());
        let mut seen_variables = BTreeSet::new();

        for col in base_handle
            .metadata
            .keys
            .iter()
            .chain(base_handle.metadata.non_keys.iter())
        {
            if let Some(arg) = self.bindings.remove(&col.name) {
                match arg {
                    Expr::Binding { var, .. } => {
                        if var.is_ignored_symbol() {
                            bindings.push(gen.next_ignored(var.span));
                        } else if seen_variables.insert(var.clone()) {
                            bindings.push(var);
                        } else {
                            let span = var.span;
                            let dup = gen.next(span);
                            let unif = NormalFormAtom::Unification(Unification {
                                binding: dup.clone(),
                                expr: Expr::Binding {
                                    var,
                                    tuple_pos: None,
                                },
                                one_many_unif: false,
                                span,
                            });
                            conj.push(unif);
                            bindings.push(dup);
                        }
                    }
                    expr => {
                        let span = expr.span();
                        let kw = gen.next(span);
                        bindings.push(kw.clone());
                        let unif = NormalFormAtom::Unification(Unification {
                            binding: kw,
                            expr,
                            one_many_unif: false,
                            span,
                        });
                        conj.push(unif)
                    }
                }
            } else {
                bindings.push(gen.next_ignored(self.span));
            }
        }

        if let Some((name, _)) = self.bindings.pop_first() {
            bail!(NamedFieldNotFound(
                self.relation.name.to_string(),
                name.to_string(),
                self.span
            ));
        }

        #[derive(Debug, Error, Diagnostic)]
        #[error("Field `{0}` is required for LSH search")]
        #[diagnostic(code(parser::lsh_query_required))]
        struct LshRequiredMissing(String, #[label] SourceSpan);

        #[derive(Debug, Error, Diagnostic)]
        #[error("Expected a list of keys for LSH search")]
        #[diagnostic(code(parser::expected_list_for_lsh_keys))]
        struct ExpectedListForLshKeys(#[label] SourceSpan);

        #[derive(Debug, Error, Diagnostic)]
        #[error("Wrong arity for LSH keys, expected {1}, got {2}")]
        #[diagnostic(code(parser::wrong_arity_for_lsh_keys))]
        struct WrongArityForKeys(#[label] SourceSpan, usize, usize);

        let query = match self
            .parameters
            .remove("query")
            .ok_or_else(|| miette!(LshRequiredMissing("query".to_string(), self.span)))?
        {
            Expr::Binding { var, .. } => var,
            expr => {
                let span = expr.span();
                let kw = gen.next(span);
                let unif = NormalFormAtom::Unification(Unification {
                    binding: kw.clone(),
                    expr,
                    one_many_unif: false,
                    span,
                });
                conj.push(unif);
                kw
            }
        };

        let k = match self.parameters.remove("k") {
            None => None,
            Some(k_expr) => {
                let k = k_expr.eval_to_const()?;
                let k = k.get_int().ok_or(ExpectedPosIntForLshK(self.span))?;

                #[derive(Debug, Error, Diagnostic)]
                #[error("Expected positive integer for `k`")]
                #[diagnostic(code(parser::expected_int_for_lsh_k))]
                struct ExpectedPosIntForLshK(#[label] SourceSpan);

                ensure!(k > 0, ExpectedPosIntForLshK(self.span));
                Some(k as usize)
            }
        };

        let filter = self.parameters.remove("filter");

        #[derive(Debug, Error, Diagnostic)]
        #[error("Extra parameters for LSH search: {0:?}")]
        #[diagnostic(code(parser::extra_parameters_for_lsh_search))]
        struct ExtraParametersForLshSearch(Vec<String>, #[label] SourceSpan);

        if !self.parameters.is_empty() {
            bail!(ExtraParametersForLshSearch(
                self.parameters.keys().map(|s| s.to_string()).collect(),
                self.span
            ));
        }

        conj.push(NormalFormAtom::LshSearch(LshSearch {
            base_handle,
            idx_handle,
            manifest,
            bindings,
            k,
            query,
            span: self.span,
            filter,
        }));

        Ok(Disjunction::conj(conj))
    }
    /// Consume the option once. An as-of walk keeps this same authorized
    /// handle for normalization and execution, even for a computed name.
    fn resolve_fts_lookup(
        &mut self,
        tx: &SessionTx<'_>,
        handles: &FtsLookupHandles,
    ) -> Result<Option<RelationHandle>> {
        let Some(expr) = self.parameters.remove("lookup") else {
            return Ok(None);
        };
        let value = match expr {
            Expr::Const { val, .. } => val,
            other => other.eval_to_const()?,
        };
        let name = value
            .get_str()
            .ok_or_else(|| miette!("FTS lookup must name a stored relation"))?;
        ensure!(
            !name.contains(':') && !name.starts_with('_'),
            "FTS lookup requires a stored base relation"
        );
        match handles.get(name) {
            Some(handle) => Ok(Some(handle.clone())),
            None => {
                crate::counters::add(crate::counters::Counter::FtsLookupResolution, 1);
                Ok(Some(tx.get_relation_for_read(name, "FTS lookup")?))
            }
        }
    }

    fn normalize_fts_lookup(
        &mut self,
        tx: &SessionTx<'_>,
        base: &RelationHandle,
        handles: &FtsLookupHandles,
    ) -> Result<Option<Arc<FtsLookup>>> {
        let handle = self.resolve_fts_lookup(tx, handles)?;
        let names = self.parameters.remove("lookup_bind");
        let (handle, names) = match (handle, names) {
            (None, None) => return Ok(None),
            (Some(handle), Some(names)) if self.parameters.contains_key("filter") => {
                (handle, names)
            }
            _ => bail!("FTS lookup requires lookup, lookup_bind and filter together"),
        };
        let keys = &handle.metadata.keys[..handle.index_key_len()];
        ensure!(
            keys.iter()
                .all(|c| c.typing.coltype != crate::data::relation::ColType::Validity),
            "FTS lookup does not support a Validity key"
        );
        ensure!(
            keys.iter()
                .map(|c| &c.typing)
                .eq(base.metadata.keys[..base.index_key_len()]
                    .iter()
                    .map(|c| &c.typing)),
            "FTS lookup logical key types must match the base relation"
        );
        let value = names.eval_to_const()?;
        let names = value
            .get_slice()
            .filter(|v| !v.is_empty())
            .ok_or_else(|| miette!("FTS lookup_bind must be a non-empty list"))?;
        let mut used: BTreeSet<_> = self
            .bindings
            .values()
            .chain(self.parameters.get("bind_score"))
            .chain(self.parameters.get("bind_spans"))
            .filter_map(|expr| match expr {
                Expr::Binding { var, .. } => Some(var.name.as_str()),
                _ => None,
            })
            .collect();
        let mut columns = Vec::new();
        for name in names {
            let name = name
                .get_str()
                .ok_or_else(|| miette!("FTS lookup_bind entries must be column names"))?;
            ensure!(used.insert(name), "duplicate FTS lookup binding: {name}");
            let index = handle
                .metadata
                .keys
                .iter()
                .chain(&handle.metadata.non_keys)
                .position(|c| c.name == name)
                .ok_or_else(|| miette!("unknown FTS lookup column: {name}"))?;
            columns.push((Symbol::new(name, self.span), index));
        }
        Ok(Some(Arc::new(FtsLookup { handle, columns })))
    }

    fn normalize_fts(
        mut self,
        base_handle: RelationHandle,
        idx_handle: RelationHandle,
        manifest: FtsIndexManifest,
        gen: &mut TempSymbGen,
        tx: &SessionTx<'_>,
        handles: &FtsLookupHandles,
    ) -> Result<Disjunction> {
        let lookup = self.normalize_fts_lookup(tx, &base_handle, handles)?;
        let mut conj = Vec::with_capacity(self.bindings.len() + 8);
        let mut bindings = Vec::with_capacity(self.bindings.len());
        let mut seen_variables = BTreeSet::new();

        for col in base_handle
            .metadata
            .keys
            .iter()
            .chain(base_handle.metadata.non_keys.iter())
        {
            if let Some(arg) = self.bindings.remove(&col.name) {
                match arg {
                    Expr::Binding { var, .. } => {
                        if var.is_ignored_symbol() {
                            bindings.push(gen.next_ignored(var.span));
                        } else if seen_variables.insert(var.clone()) {
                            bindings.push(var);
                        } else {
                            let span = var.span;
                            let dup = gen.next(span);
                            let unif = NormalFormAtom::Unification(Unification {
                                binding: dup.clone(),
                                expr: Expr::Binding {
                                    var,
                                    tuple_pos: None,
                                },
                                one_many_unif: false,
                                span,
                            });
                            conj.push(unif);
                            bindings.push(dup);
                        }
                    }
                    expr => {
                        let span = expr.span();
                        let kw = gen.next(span);
                        bindings.push(kw.clone());
                        let unif = NormalFormAtom::Unification(Unification {
                            binding: kw,
                            expr,
                            one_many_unif: false,
                            span,
                        });
                        conj.push(unif)
                    }
                }
            } else {
                bindings.push(gen.next_ignored(self.span));
            }
        }

        if let Some((name, _)) = self.bindings.pop_first() {
            bail!(NamedFieldNotFound(
                self.relation.name.to_string(),
                name.to_string(),
                self.span
            ));
        }

        #[derive(Debug, Error, Diagnostic)]
        #[error("Field `{0}` is required for FTS search")]
        #[diagnostic(code(parser::fts_query_required))]
        struct FtsRequiredMissing(String, #[label] SourceSpan);

        let query = match self
            .parameters
            .remove("query")
            .ok_or_else(|| miette!(FtsRequiredMissing("query".to_string(), self.span)))?
        {
            Expr::Binding { var, .. } => var,
            expr => {
                let span = expr.span();
                let kw = gen.next(span);
                let unif = NormalFormAtom::Unification(Unification {
                    binding: kw.clone(),
                    expr,
                    one_many_unif: false,
                    span,
                });
                conj.push(unif);
                kw
            }
        };

        let k_expr = self
            .parameters
            .remove("k")
            .ok_or_else(|| miette!(FtsRequiredMissing("k".to_string(), self.span)))?;
        let k = k_expr.eval_to_const()?;
        let k = k.get_int().ok_or(ExpectedPosIntForFtsK(self.span))?;

        #[derive(Debug, Error, Diagnostic)]
        #[error("Expected positive integer for `k`")]
        #[diagnostic(code(parser::expected_int_for_fts_k))]
        struct ExpectedPosIntForFtsK(#[label] SourceSpan);

        ensure!(k > 0, ExpectedPosIntForFtsK(self.span));

        let score_kind_expr = self.parameters.remove("score_kind");
        let score_kind = match score_kind_expr {
            Some(expr) => {
                let r = expr.eval_to_const()?;
                let r = r
                    .get_str()
                    .ok_or_else(|| miette!("Score kind for FTS must be a string"))?;

                match r {
                    "bm25" => FtsScoreKind::Bm25,
                    "tf_idf" => FtsScoreKind::TfIdf,
                    "tf" => FtsScoreKind::Tf,
                    s => bail!("Unknown score kind for FTS: {}", s),
                }
            }
            None => FtsScoreKind::Bm25,
        };

        // BM25 parameters (standard defaults k1=1.2, b=0.75); ignored for tf/tf_idf.
        let k1 = match self.parameters.remove("k1") {
            None => 1.2,
            Some(expr) => expr
                .eval_to_const()?
                .get_float()
                .ok_or_else(|| miette!("`k1` for FTS must be a number"))?,
        };
        let b = match self.parameters.remove("b") {
            None => 0.75,
            Some(expr) => {
                let b = expr
                    .eval_to_const()?
                    .get_float()
                    .ok_or_else(|| miette!("`b` for FTS must be a number"))?;
                ensure!(
                    (0.0..=1.0).contains(&b),
                    "`b` for FTS must be in [0, 1], got {b}"
                );
                b
            }
        };

        let filter = self.parameters.remove("filter");

        let candidates = match self.parameters.remove("candidates") {
            None => None,
            Some(expr) => {
                let value = expr.eval_to_const()?;
                let values = match value {
                    DataValue::List(values) => values,
                    value => bail!("`candidates` for FTS must be a list, got {value:?}"),
                };
                // Postings carry the search-index identity, which omits the
                // engine-assigned TxTime column of a tt-only relation; match
                // candidates against that logical key, not the stored key.
                let key_columns = &base_handle.metadata.keys[..base_handle.index_key_len()];
                let mut set = FxHashSet::default();
                for value in values {
                    let raw_key = if key_columns.len() == 1 {
                        vec![value]
                    } else {
                        match value {
                            DataValue::List(key) if key.len() == key_columns.len() => key,
                            DataValue::List(key) => bail!(
                                "FTS candidate key arity mismatch: expected {}, got {}",
                                key_columns.len(),
                                key.len()
                            ),
                            value => bail!(
                                "FTS candidates for a composite-key relation must be lists; got {value:?}"
                            ),
                        }
                    };
                    let key = raw_key
                        .into_iter()
                        .zip(key_columns)
                        .map(|(value, column)| {
                            column
                                .typing
                                .coerce(value, crate::data::functions::MAX_VALIDITY_TS)
                        })
                        .collect::<Result<Tuple>>()?;
                    set.insert(key);
                }
                Some(Arc::new(set))
            }
        };

        let bind_score = match self.parameters.remove("bind_score") {
            None => None,
            Some(Expr::Binding { var, .. }) => Some(var),
            Some(expr) => {
                let span = expr.span();
                let kw = gen.next(span);
                let unif = NormalFormAtom::Unification(Unification {
                    binding: kw.clone(),
                    expr,
                    one_many_unif: false,
                    span,
                });
                conj.push(unif);
                Some(kw)
            }
        };

        let bind_spans = match self.parameters.remove("bind_spans") {
            None => None,
            Some(Expr::Binding { var, .. }) => Some(var),
            Some(expr) => {
                let span = expr.span();
                let kw = gen.next(span);
                let unif = NormalFormAtom::Unification(Unification {
                    binding: kw.clone(),
                    expr,
                    one_many_unif: false,
                    span,
                });
                conj.push(unif);
                Some(kw)
            }
        };

        if !self.parameters.is_empty() {
            bail!("Unknown parameters for FTS: {:?}", self.parameters.keys());
        }

        conj.push(NormalFormAtom::FtsSearch(FtsSearch {
            base_handle,
            idx_handle,
            manifest,
            bindings,
            lookup,
            k: usize::try_from(k).unwrap_or(usize::MAX),
            k1,
            b,
            query,
            score_kind,
            bind_score,
            bind_spans,
            candidates,
            // lax_mode,
            filter,
            span: self.span,
        }));

        Ok(Disjunction::conj(conj))
    }
    fn normalize_hnsw(
        mut self,
        base_handle: RelationHandle,
        idx_handle: RelationHandle,
        manifest: HnswIndexManifest,
        gen: &mut TempSymbGen,
    ) -> Result<Disjunction> {
        let mut conj = Vec::with_capacity(self.bindings.len() + 8);
        let mut bindings = Vec::with_capacity(self.bindings.len());
        let mut seen_variables = BTreeSet::new();

        for col in base_handle
            .metadata
            .keys
            .iter()
            .chain(base_handle.metadata.non_keys.iter())
        {
            if let Some(arg) = self.bindings.remove(&col.name) {
                match arg {
                    Expr::Binding { var, .. } => {
                        if var.is_ignored_symbol() {
                            bindings.push(gen.next_ignored(var.span));
                        } else if seen_variables.insert(var.clone()) {
                            bindings.push(var);
                        } else {
                            let span = var.span;
                            let dup = gen.next(span);
                            let unif = NormalFormAtom::Unification(Unification {
                                binding: dup.clone(),
                                expr: Expr::Binding {
                                    var,
                                    tuple_pos: None,
                                },
                                one_many_unif: false,
                                span,
                            });
                            conj.push(unif);
                            bindings.push(dup);
                        }
                    }
                    expr => {
                        let span = expr.span();
                        let kw = gen.next(span);
                        bindings.push(kw.clone());
                        let unif = NormalFormAtom::Unification(Unification {
                            binding: kw,
                            expr,
                            one_many_unif: false,
                            span,
                        });
                        conj.push(unif)
                    }
                }
            } else {
                bindings.push(gen.next_ignored(self.span));
            }
        }

        if let Some((name, _)) = self.bindings.pop_first() {
            bail!(NamedFieldNotFound(
                self.relation.name.to_string(),
                name.to_string(),
                self.span
            ));
        }

        #[derive(Debug, Error, Diagnostic)]
        #[error("Field `{0}` is required for HNSW search")]
        #[diagnostic(code(parser::hnsw_query_required))]
        struct HnswRequiredMissing(String, #[label] SourceSpan);

        let query = match self
            .parameters
            .remove("query")
            .ok_or_else(|| miette!(HnswRequiredMissing("query".to_string(), self.span)))?
        {
            Expr::Binding { var, .. } => var,
            expr => {
                let span = expr.span();
                let kw = gen.next(span);
                let unif = NormalFormAtom::Unification(Unification {
                    binding: kw.clone(),
                    expr,
                    one_many_unif: false,
                    span,
                });
                conj.push(unif);
                kw
            }
        };

        let k_expr = self
            .parameters
            .remove("k")
            .ok_or_else(|| miette!(HnswRequiredMissing("k".to_string(), self.span)))?;
        let k = k_expr.eval_to_const()?;
        let k = k.get_int().ok_or(ExpectedPosIntForHnswK(self.span))?;

        #[derive(Debug, Error, Diagnostic)]
        #[error("Expected positive integer for `k`")]
        #[diagnostic(code(parser::expected_int_for_hnsw_k))]
        struct ExpectedPosIntForHnswK(#[label] SourceSpan);

        ensure!(k > 0, ExpectedPosIntForHnswK(self.span));

        let ef_expr = self
            .parameters
            .remove("ef")
            .ok_or_else(|| miette!(HnswRequiredMissing("ef".to_string(), self.span)))?;
        let ef = ef_expr.eval_to_const()?;
        let ef = ef.get_int().ok_or(ExpectedPosIntForHnswEf(self.span))?;

        #[derive(Debug, Error, Diagnostic)]
        #[error("Expected positive integer for `ef`")]
        #[diagnostic(code(parser::expected_int_for_hnsw_ef))]
        struct ExpectedPosIntForHnswEf(#[label] SourceSpan);

        ensure!(ef > 0, ExpectedPosIntForHnswEf(self.span));

        let radius_expr = self.parameters.remove("radius");
        let radius = match radius_expr {
            Some(expr) => {
                let r = expr.eval_to_const()?;
                let r = r.get_float().ok_or(ExpectedFloatForHnswRadius(self.span))?;

                #[derive(Debug, Error, Diagnostic)]
                #[error("Expected positive float for `radius`")]
                #[diagnostic(code(parser::expected_float_for_hnsw_radius))]
                struct ExpectedFloatForHnswRadius(#[label] SourceSpan);

                ensure!(r > 0.0, ExpectedFloatForHnswRadius(self.span));
                Some(r)
            }
            None => None,
        };

        let filter = self.parameters.remove("filter");

        let bind_field = match self.parameters.remove("bind_field") {
            None => None,
            Some(Expr::Binding { var, .. }) => Some(var),
            Some(expr) => {
                let span = expr.span();
                let kw = gen.next(span);
                let unif = NormalFormAtom::Unification(Unification {
                    binding: kw.clone(),
                    expr,
                    one_many_unif: false,
                    span,
                });
                conj.push(unif);
                Some(kw)
            }
        };

        let bind_field_idx = match self.parameters.remove("bind_field_idx") {
            None => None,
            Some(Expr::Binding { var, .. }) => Some(var),
            Some(expr) => {
                let span = expr.span();
                let kw = gen.next(span);
                let unif = NormalFormAtom::Unification(Unification {
                    binding: kw.clone(),
                    expr,
                    one_many_unif: false,
                    span,
                });
                conj.push(unif);
                Some(kw)
            }
        };

        let bind_distance = match self.parameters.remove("bind_distance") {
            None => None,
            Some(Expr::Binding { var, .. }) => Some(var),
            Some(expr) => {
                let span = expr.span();
                let kw = gen.next(span);
                let unif = NormalFormAtom::Unification(Unification {
                    binding: kw.clone(),
                    expr,
                    one_many_unif: false,
                    span,
                });
                conj.push(unif);
                Some(kw)
            }
        };

        let bind_vector = match self.parameters.remove("bind_vector") {
            None => None,
            Some(Expr::Binding { var, .. }) => Some(var),
            Some(expr) => {
                let span = expr.span();
                let kw = gen.next(span);
                let unif = NormalFormAtom::Unification(Unification {
                    binding: kw.clone(),
                    expr,
                    one_many_unif: false,
                    span,
                });
                conj.push(unif);
                Some(kw)
            }
        };

        if !self.parameters.is_empty() {
            bail!("Unexpected parameters for HNSW: {:?}", self.parameters);
        }

        conj.push(NormalFormAtom::HnswSearch(HnswSearch {
            base_handle,
            idx_handle,
            manifest,
            bindings,
            k: k as usize,
            ef: ef as usize,
            query,
            bind_field,
            bind_field_idx,
            bind_distance,
            bind_vector,
            radius,
            filter,
            tx_valid_at: self.tx_valid_at,
            span: self.span,
        }));

        Ok(Disjunction::conj(conj))
    }
    pub(crate) fn normalize(
        self,
        gen: &mut TempSymbGen,
        tx: &SessionTx<'_>,
        handles: &FtsLookupHandles,
    ) -> Result<Disjunction> {
        let base_handle = tx.get_relation(&self.relation, false)?;
        if base_handle.access_level < AccessLevel::ReadOnly {
            bail!(InsufficientAccessLevel(
                base_handle.name.to_string(),
                "reading rows".to_string(),
                base_handle.access_level
            ));
        }
        if let Some((idx_handle, manifest)) =
            base_handle.hnsw_indices.get(&self.index.name).cloned()
        {
            return self.normalize_hnsw(base_handle, idx_handle, manifest, gen);
        }
        if let Some((idx_handle, manifest)) = base_handle.fts_indices.get(&self.index.name).cloned()
        {
            return self.normalize_fts(base_handle, idx_handle, manifest, gen, tx, handles);
        }
        if let Some((idx_handle, _, manifest)) =
            base_handle.lsh_indices.get(&self.index.name).cloned()
        {
            return self.normalize_lsh(base_handle, idx_handle, manifest, gen);
        }
        #[derive(Debug, Error, Diagnostic)]
        #[error("Index {name} not found on relation {relation}")]
        #[diagnostic(code(eval::index_not_found))]
        struct IndexNotFound {
            relation: String,
            name: String,
            #[label]
            span: SourceSpan,
        }
        bail!(IndexNotFound {
            relation: self.relation.to_string(),
            name: self.index.to_string(),
            span: self.span,
        })
    }
}

impl Debug for InputAtom {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        write!(f, "{self}")
    }
}

impl Display for InputAtom {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        match self {
            InputAtom::Rule {
                inner: InputRuleApplyAtom { name, args, .. },
            } => {
                write!(f, "{name}")?;
                f.debug_list().entries(args).finish()?;
            }
            InputAtom::NamedFieldRelation {
                inner: InputNamedFieldRelationApplyAtom { name, args, .. },
            } => {
                f.write_str("*")?;
                let mut sf = f.debug_struct(name);
                for (k, v) in args {
                    sf.field(k, v);
                }
                sf.finish()?;
            }
            InputAtom::Relation {
                inner: InputRelationApplyAtom { name, args, .. },
            } => {
                write!(f, ":{name}")?;
                f.debug_list().entries(args).finish()?;
            }
            InputAtom::Search { inner } => {
                write!(f, "~{}:{}{{", inner.relation, inner.index)?;
                for (binding, expr) in &inner.bindings {
                    write!(f, "{binding}: {expr}, ")?;
                }
                write!(f, "| ")?;
                for (k, v) in inner.parameters.iter() {
                    write!(f, "{k}: {v}, ")?;
                }
                write!(f, "}}")?;
            }
            InputAtom::Predicate { inner } => {
                write!(f, "{inner}")?;
            }
            InputAtom::Negation { inner, .. } => {
                write!(f, "not {inner}")?;
            }
            InputAtom::Conjunction { inner, .. } => {
                for (i, a) in inner.iter().enumerate() {
                    if i > 0 {
                        write!(f, " and ")?;
                    }
                    write!(f, "({a})")?;
                }
            }
            InputAtom::Disjunction { inner, .. } => {
                for (i, a) in inner.iter().enumerate() {
                    if i > 0 {
                        write!(f, " or ")?;
                    }
                    write!(f, "({a})")?;
                }
            }
            InputAtom::Unification {
                inner:
                    Unification {
                        binding,
                        expr,
                        one_many_unif,
                        ..
                    },
            } => {
                write!(f, "{binding}")?;
                if *one_many_unif {
                    write!(f, " in ")?;
                } else {
                    write!(f, " = ")?;
                }
                write!(f, "{expr}")?;
            }
        }
        Ok(())
    }
}

impl InputAtom {
    // pub(crate) fn used_rule(&self, rule_name: &Symbol) -> bool {
    //     match self {
    //         InputAtom::Rule { inner } => inner.name == *rule_name,
    //         InputAtom::Negation { inner, .. } => inner.used_rule(rule_name),
    //         InputAtom::Conjunction { inner, .. } | InputAtom::Disjunction { inner, .. } => {
    //             inner.iter().any(|a| a.used_rule(rule_name))
    //         }
    //         _ => false,
    //     }
    // }
    pub(crate) fn span(&self) -> SourceSpan {
        match self {
            InputAtom::Negation { span, .. }
            | InputAtom::Conjunction { span, .. }
            | InputAtom::Disjunction { span, .. } => *span,
            InputAtom::Rule { inner, .. } => inner.span,
            InputAtom::NamedFieldRelation { inner, .. } => inner.span,
            InputAtom::Relation { inner, .. } => inner.span,
            InputAtom::Predicate { inner, .. } => inner.span(),
            InputAtom::Unification { inner, .. } => inner.span,
            InputAtom::Search { inner, .. } => inner.span,
        }
    }
}

#[derive(Debug, Clone)]
pub(crate) enum NormalFormAtom {
    Rule(NormalFormRuleApplyAtom),
    Relation(NormalFormRelationApplyAtom),
    NegatedRule(NormalFormRuleApplyAtom),
    NegatedRelation(NormalFormRelationApplyAtom),
    Predicate(Expr),
    Unification(Unification),
    HnswSearch(HnswSearch),
    FtsSearch(FtsSearch),
    LshSearch(LshSearch),
}

#[derive(Debug, Clone)]
pub(crate) enum MagicAtom {
    Rule(MagicRuleApplyAtom),
    Relation(MagicRelationApplyAtom),
    Predicate(Expr),
    NegatedRule(MagicRuleApplyAtom),
    NegatedRelation(MagicRelationApplyAtom),
    Unification(Unification),
    HnswSearch(HnswSearch),
    FtsSearch(FtsSearch),
    LshSearch(LshSearch),
}

#[derive(Clone, Debug)]
pub struct InputRuleApplyAtom {
    pub name: Symbol,
    pub args: Vec<Expr>,
    pub span: SourceSpan,
}

#[derive(Clone, Debug)]
pub struct InputNamedFieldRelationApplyAtom {
    pub name: Symbol,
    pub args: BTreeMap<SmartString<LazyCompact>, Expr>,
    pub valid_at: Option<ValidityTs>,
    /// transaction-time selector (mnestic fork, bitemporality)
    pub tx_valid_at: Option<ValidityTs>,
    pub span: SourceSpan,
}

#[derive(Clone, Debug)]
pub struct InputRelationApplyAtom {
    pub name: Symbol,
    pub args: Vec<Expr>,
    pub valid_at: Option<ValidityTs>,
    /// transaction-time selector (mnestic fork, bitemporality)
    pub tx_valid_at: Option<ValidityTs>,
    pub span: SourceSpan,
}

#[derive(Clone, Debug)]
pub(crate) struct NormalFormRuleApplyAtom {
    pub(crate) name: Symbol,
    pub(crate) args: Vec<Symbol>,
    pub(crate) span: SourceSpan,
}

#[derive(Clone, Debug)]
pub(crate) struct NormalFormRelationApplyAtom {
    pub(crate) name: Symbol,
    pub(crate) args: Vec<Symbol>,
    pub(crate) valid_at: Option<ValidityTs>,
    /// transaction-time selector (mnestic fork, bitemporality)
    pub(crate) tx_valid_at: Option<ValidityTs>,
    pub(crate) span: SourceSpan,
}

#[derive(Clone, Debug)]
pub(crate) struct MagicRuleApplyAtom {
    pub(crate) name: MagicSymbol,
    pub(crate) args: Vec<Symbol>,
    pub(crate) span: SourceSpan,
}

#[derive(Clone, Debug)]
pub(crate) struct MagicRelationApplyAtom {
    pub(crate) name: Symbol,
    pub(crate) args: Vec<Symbol>,
    pub(crate) valid_at: Option<ValidityTs>,
    /// transaction-time selector (mnestic fork, bitemporality)
    pub(crate) tx_valid_at: Option<ValidityTs>,
    pub(crate) span: SourceSpan,
}

#[derive(Clone, Debug)]
pub struct Unification {
    /// Symbol to bind expression to.
    pub binding: Symbol,
    pub expr: Expr,
    /// If false, `=`, if true, `in`. If true, one row is created for each value in the list in `expr`.
    pub one_many_unif: bool,
    pub span: SourceSpan,
}

impl Unification {
    pub(crate) fn is_const(&self) -> bool {
        matches!(self.expr, Expr::Const { .. })
    }
    pub(crate) fn bindings_in_expr(&self) -> Result<BTreeSet<Symbol>> {
        self.expr.bindings()
    }
}
