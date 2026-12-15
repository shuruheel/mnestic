// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Local process recovery of three separate RocksDB write paths. SIGKILL
//! leaves the host page cache intact. These tests make no power-loss claim.
#![cfg(all(
    target_os = "linux",
    feature = "storage-rocksdb",
    feature = "storage-sqlite",
    feature = "test-hooks"
))]

use cozo::{DataValue, DbInstance, NamedRows, ScriptMutability};
use std::collections::BTreeMap;
use std::io::{self, BufRead, Write};
use std::os::unix::process::ExitStatusExt;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::{mpsc, Arc};
use std::time::Duration;

const CREATE: &str = ":create pts { id: Int => emb: <F32; 2> }";
const INDEX: &str = "::hnsw create pts:idx {dim: 2, m: 16, dtype: F32, fields: [emb], distance: L2, ef_construction: 50}";
const N: i64 = 64;

fn run(db: &DbInstance, script: &str) -> NamedRows {
    db.run_script(script, BTreeMap::new(), ScriptMutability::Mutable)
        .unwrap()
}

fn open(path: &Path) -> DbInstance {
    DbInstance::new("rocksdb", path.to_str().unwrap(), "").unwrap()
}

// Allow an optional syscall trace to distinguish setup and recovery from
// the actual operation, including writes from a RocksDB helper thread.
fn identity(pid: u32, case: &str, sync: bool, root: &Path) -> String {
    let store = root.file_name().unwrap().to_str().unwrap();
    format!("{pid}:{case}:{}:{store}", u8::from(sync))
}

fn signal(phase: &str) {
    let id = identity(
        std::process::id(),
        &std::env::var("MNESTIC_TEST_RECOVERY_CASE").unwrap(),
        std::env::var("MNESTIC_TEST_SYNC").unwrap() == "1",
        &std::env::current_dir().unwrap(),
    );
    let mut pipe = io::stdout().lock();
    writeln!(pipe, "\nrecovery-channel:{phase}:{id}").unwrap();
    pipe.flush().unwrap();
}

fn park(phase: &str) -> ! {
    signal(phase);
    // Keep the database, open transaction and builder on the stack. A
    // missing parent must not strand this helper indefinitely.
    std::thread::sleep(Duration::from_secs(90));
    panic!("process was not interrupted");
}

#[test]
#[ignore = "spawned only by the recovery test with a disposable store"]
fn recovery_child() {
    let case = std::env::var("MNESTIC_TEST_RECOVERY_CASE").unwrap();
    let root = std::env::current_dir().unwrap();
    let backup = root.join("source.sqlite");
    let db = open(&root.join("target"));
    assert!(db.set_durable_writes(std::env::var("MNESTIC_TEST_SYNC").unwrap() == "1"));
    let DbInstance::RocksDb(inner) = &db else {
        unreachable!()
    };
    match case.as_str() {
        "relations" | "committed" => {
            let input = DbInstance::new("sqlite", backup.to_str().unwrap(), "")
                .unwrap()
                .export_relations(["pts"].into_iter())
                .unwrap();
            if case == "committed" {
                inner.set_commit_fence_for_tests(Some(Arc::new(|| park("post-commit"))));
            }
            signal("begin");
            db.import_relations(input).unwrap();
        }
        "selected" => {
            signal("begin");
            db.import_from_backup(&backup, &["pts".to_owned()]).unwrap();
        }
        "restore" => {
            signal("begin");
            db.restore_backup(&backup).unwrap();
        }
        "ingested" | "published" => {
            if case == "ingested" {
                inner.set_tt_index_build_fence_for_tests(Some(Arc::new(|phase| {
                    if phase == "hnsw_before_reconcile" {
                        park("pre-publish");
                    }
                })));
            }
            signal("begin");
            run(&db, INDEX);
        }
        _ => panic!("unknown test case"),
    }
    park("ack");
}

fn interrupt(root: &Path, case: &str, sync: bool) {
    let mut child = Command::new(std::env::current_exe().unwrap())
        .args([
            "--ignored",
            "--exact",
            "recovery_child",
            "--nocapture",
            "--test-threads=1",
        ])
        .env_clear()
        .env("MNESTIC_TEST_RECOVERY_CASE", case)
        .env("MNESTIC_TEST_SYNC", if sync { "1" } else { "0" })
        .env("RAYON_NUM_THREADS", "2")
        .current_dir(root)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let id = identity(child.id(), case, sync, root);
    let out = child.stdout.take().unwrap();
    let (send, receive) = mpsc::channel();
    let reader = std::thread::spawn(move || {
        for line in io::BufReader::new(out).lines() {
            if let Some(marker) = line.unwrap().strip_prefix("recovery-channel:") {
                send.send(marker.to_owned()).unwrap();
            }
        }
    });
    let begin = receive.recv_timeout(Duration::from_secs(45));
    let end = if begin.is_ok() {
        receive.recv_timeout(Duration::from_secs(45))
    } else {
        begin.clone()
    };
    let killed = child.kill();
    let status = child.wait().unwrap();
    reader.join().unwrap();
    assert_eq!(
        begin.as_deref(),
        Ok(format!("begin:{id}").as_str()),
        "child failed to open: {case}"
    );
    let expected = match case {
        "committed" => "post-commit",
        "ingested" => "pre-publish",
        _ => "ack",
    };
    assert_eq!(
        end.as_deref(),
        Ok(format!("{expected}:{id}").as_str()),
        "missed {case} interruption"
    );
    killed.unwrap();
    assert_eq!(status.signal(), Some(9));
}

fn check_index(db: &DbInstance) {
    let result = run(
        db,
        "?[id] := ~pts:idx{id | query: vec([0.0,0.0]), k: 4096, ef: 4096}",
    );
    let mut ids: Vec<_> = result
        .rows
        .iter()
        .map(|r| r[0].get_int().unwrap())
        .collect();
    ids.sort_unstable();
    assert_eq!(ids, (0..N).collect::<Vec<_>>());
}

#[test]
fn bulk_restore_and_sst_recover_separately() {
    let source = DbInstance::new("mem", "", "").unwrap();
    run(&source, CREATE);
    let points = (0..N)
        .map(|id| format!("[{id},[{id}.0,0.0]]"))
        .collect::<Vec<_>>();
    run(
        &source,
        &format!(
            "?[id, emb] <- [{}] :put pts {{ id => emb }}",
            points.join(",")
        ),
    );
    run(&source, "?[id] <- [[17]] :create extra {id: Int}");
    let rows = source.export_relations(["pts"].into_iter()).unwrap();
    assert_eq!(rows["pts"].rows.len(), N as usize);
    for sync in [false, true] {
        for case in [
            "relations",
            "committed",
            "selected",
            "restore",
            "ingested",
            "published",
        ] {
            let dir = tempfile::tempdir().unwrap();
            let root = dir.path();
            let store = root.join("target");
            source.backup_db(root.join("source.sqlite")).unwrap();
            let hnsw = matches!(case, "ingested" | "published");
            if case != "restore" {
                let db = open(&store);
                run(&db, CREATE);
                if hnsw {
                    db.import_relations(source.export_relations(["pts"].into_iter()).unwrap())
                        .unwrap();
                }
            }
            interrupt(root, case, sync);
            for reopen in 0..2 {
                let db = open(&store);
                let actual = db.export_relations(["pts"].into_iter()).unwrap();
                assert_eq!(actual["pts"].headers, rows["pts"].headers);
                assert_eq!(
                    actual["pts"].rows, rows["pts"].rows,
                    "case={case}, sync={sync}"
                );
                let names = run(&db, "::relations");
                let has = |name: &str| names.rows.iter().any(|r| r[0] == DataValue::from(name));
                assert!(has("pts"));
                assert_eq!(has("extra"), case == "restore");
                if case == "restore" {
                    assert_eq!(
                        run(&db, "?[id] := *extra{id}").rows,
                        vec![vec![DataValue::from(17_i64)]]
                    );
                }
                if case == "ingested" && reopen == 0 {
                    // The parent handle and standalone catalog entry must
                    // agree. Try the same name even if a stray entry was
                    // observed to distinguish visibility from retry safety.
                    let published = !run(&db, "::indices pts").rows.is_empty();
                    let visible = has("pts:idx");
                    let retry = db.run_script(INDEX, BTreeMap::new(), ScriptMutability::Mutable);
                    assert!(!published && !visible && retry.is_ok(),
                        "interrupted build: published={published} visible={visible} retry={retry:?}");
                }
                if hnsw {
                    assert!(run(&db, "::relations")
                        .rows
                        .iter()
                        .any(|r| r[0] == DataValue::from("pts:idx")));
                    assert_eq!(run(&db, "::indices pts").rows.len(), 1);
                    check_index(&db);
                }
            }
            println!("recovered {case} sync={sync} rows={N} opens=2");
        }
    }
}
