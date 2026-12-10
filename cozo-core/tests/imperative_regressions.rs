/*
 * Copyright 2026, Shan Rizvi (mnestic fork).
 *
 * This Source Code Form is subject to the terms of the Mozilla Public License, v. 2.0.
 * If a copy of the MPL was not distributed with this file,
 * You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! Regression tests for imperative script execution:
//! 1. `%swap _a _b` must not abort the enclosing statement list or loop.
//! 2. Duplicate `:create _tmp` must be rejected by `temp_store_tx` conflict detection.
//! 3. Ephemeral-only imperative programs (`:create _tmp`, `:replace _tmp`, `as _tmp`,
//!    `%loop`, `%swap`) must succeed under `ScriptMutability::Immutable`.

use cozo::{DataValue, DbInstance, ScriptMutability};
use std::collections::BTreeMap;

#[test]
fn imperative_swap_continues_executing_following_statements() {
    let db = DbInstance::new("mem", "", "").unwrap();
    let res = db
        .run_script(
            r#"
            { ?[x] <- [[1], [2]]; :replace _a {x} }
            { ?[x] <- [[99]]; :replace _b {x} }
            %swap _a _b
            { ?[x] := *_a[x] :order x }
            "#,
            BTreeMap::new(),
            ScriptMutability::Immutable,
        )
        .unwrap();
    assert_eq!(res.rows, vec![vec![DataValue::from(99)]]);
}

#[test]
fn imperative_swap_works_across_loop_iterations_with_trailing_statements() {
    let db = DbInstance::new("mem", "", "").unwrap();
    let res = db
        .run_script(
            r#"
            { ?[x] <- [[0]]; :create _cur {x} }
            { ?[x] <- [[0]]; :create _next {x} }
            { ?[x] <- []; :create _log {x} }
            %loop
                %if { ?[x] := *_cur[x], x >= 3 }
                %then
                    %break
                %end
                { ?[y] := *_cur[x], y = x + 1; :replace _next {y} }
                %swap _cur _next
                { ?[x] := *_cur[x]; :put _log {x} }
            %end
            { ?[x] := *_log[x] :order x }
            "#,
            BTreeMap::new(),
            ScriptMutability::Immutable,
        )
        .unwrap();
    assert_eq!(
        res.rows,
        vec![
            vec![DataValue::from(1)],
            vec![DataValue::from(2)],
            vec![DataValue::from(3)],
        ]
    );
}

#[test]
fn imperative_self_swap_is_noop_when_relation_exists_and_errors_when_missing() {
    let db = DbInstance::new("mem", "", "").unwrap();
    let res = db
        .run_script(
            r#"
            { ?[x] <- [[7]]; :create _a {x} }
            %swap _a _a
            %return _a
            "#,
            BTreeMap::new(),
            ScriptMutability::Immutable,
        )
        .unwrap();
    assert_eq!(res.rows, vec![vec![DataValue::from(7)]]);

    let err = db.run_script(
        "%swap _missing _missing",
        BTreeMap::new(),
        ScriptMutability::Immutable,
    );
    assert!(
        err.is_err(),
        "self-swap of missing temp relation must error"
    );
}

#[test]
fn duplicate_create_of_temp_relation_is_rejected() {
    let db = DbInstance::new("mem", "", "").unwrap();
    let err = db.run_script(
        r#"
        { ?[x] <- [[1]]; :create _dup {x} }
        { ?[x] <- [[2]]; :create _dup {x} }
        "#,
        BTreeMap::new(),
        ScriptMutability::Immutable,
    );
    assert!(
        err.is_err(),
        "second :create of an existing _temp relation must fail with conflict"
    );
}

#[test]
fn imperative_swap_rejects_persistent_relations() {
    let db = DbInstance::new("mem", "", "").unwrap();
    db.run_script(
        ":create pers { k: Int }",
        BTreeMap::new(),
        ScriptMutability::Mutable,
    )
    .unwrap();
    let self_err = db.run_script(
        "%swap pers pers",
        BTreeMap::new(),
        ScriptMutability::Immutable,
    );
    assert!(
        self_err.is_err(),
        "%swap on persistent relation must be rejected"
    );
    let mixed_err = db.run_script(
        r#"
        { ?[x] <- [[1]]; :create _tmp {x} }
        %swap pers _tmp
        "#,
        BTreeMap::new(),
        ScriptMutability::Immutable,
    );
    assert!(
        mixed_err.is_err(),
        "%swap mixing persistent and temp relation must be rejected"
    );
}
