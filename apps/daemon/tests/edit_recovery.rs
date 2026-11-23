//! ADR 0007 §4's recovery through the real daemon binary on its real pipe, with the real
//! plugins, gopls, store and writer; nothing is a test double. An editor holds the second
//! file of a three-file Go rename open without sharing delete access, which is how an apply
//! stops part way on Windows (ADR 0007, Consequences): the first file is in place, the
//! others staged, the journal record applying. The daemon process is then killed, the
//! editor lets go, and another editor changes the third file. A new daemon on the same state
//! directory recovers before it serves: the second file is put in place, the third is left
//! as the editor left it, no staged file remains, and `workspace.status` reports the plan as
//! conflicted in the third file.

#[path = "../../../tests/support/git_scratch.rs"]
#[allow(dead_code)] // This includer has no use for the submodule fixture.
mod git_scratch;

#[path = "../../../tests/support/mcp_json.rs"]
#[allow(dead_code)] // Through `daemon`, which this includer may not call.
mod mcp_json;

#[path = "support/daemon.rs"]
#[allow(dead_code)] // This includer uses the direct client only.
mod daemon;

use std::os::windows::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use git_scratch::{for_each_root, git};
use serde_json::{Value, json};

use daemon::*;

/// `FILE_SHARE_READ | FILE_SHARE_WRITE`: readers and writers may open the file beside the
/// editor, but nobody may delete or replace it.
const SHARE_ALL_BUT_DELETE: u32 = 0x1 | 0x2;

const STAGED_EXTENSION: &str = ".crosscut-staged";

const FILES: [(&str, &str); 4] = [
    ("go.mod", "module example.com/recovery\n\ngo 1.22\n"),
    (
        "one.go",
        "package recovery\n\n// Target is renamed.\nfunc Target() int { return 1 }\n",
    ),
    ("two.go", "package recovery\n\nvar two = Target()\n"),
    (
        "three.go",
        "package recovery\n\nvar three = Target() + two\n",
    ),
];

fn repository(root: &Path) {
    std::fs::create_dir_all(root).unwrap();
    for (file, text) in FILES {
        std::fs::write(root.join(file), text).unwrap();
    }
    git(root, &["init", "-q"]);
    git(root, &["config", "core.autocrlf", "false"]);
    git(root, &["add", "-A"]);
    git(root, &["commit", "-q", "-m", "baseline"]);
}

fn original(file: &str) -> String {
    FILES
        .iter()
        .find(|(name, _)| *name == file)
        .unwrap()
        .1
        .to_owned()
}

fn renamed(file: &str) -> String {
    original(file).replace("Target", "Renamed")
}

fn read(root: &Path, file: &str) -> String {
    std::fs::read_to_string(root.join(file)).unwrap()
}

fn staged(root: &Path) -> Vec<PathBuf> {
    let mut found: Vec<PathBuf> = std::fs::read_dir(root)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| path.to_string_lossy().ends_with(STAGED_EXTENSION))
        .collect();
    found.sort();
    found
}

async fn open(client: &mut Client, id: i64, root: &Path) -> Value {
    let opened = client
        .request(id, "workspace.open", json!({"root": text(root)}))
        .await;
    opened["result"]["workspace_id"].clone()
}

#[test]
fn a_daemon_killed_mid_apply_is_recovered_by_the_next_one_on_its_state_directory() {
    for_each_root("edit-recovery-process", |scratch| {
        let root = scratch.join("repo");
        repository(&root);
        let mut daemon = Daemon::start(scratch, 600);
        let (plan, order) = block_on(async {
            let mut client = Client::connect(&daemon, "direct").await;
            let workspace = open(&mut client, 1, &root).await;
            // Retried while gopls loads.
            let deadline = Instant::now() + Duration::from_secs(120);
            let mut id = 2;
            let prepared = loop {
                let answer = client
                    .request(
                        id,
                        "semantic.prepare_rename",
                        json!({"workspace_id": workspace, "path": "one.go", "line": 4,
                            "column": 6, "new_name": "Renamed"}),
                    )
                    .await;
                id += 1;
                if answer["result"]["coverage"]["complete"] == true || Instant::now() > deadline {
                    break answer;
                }
                tokio::time::sleep(Duration::from_millis(500)).await;
            };
            let result = &prepared["result"];
            let order: Vec<String> = result["files"]
                .as_array()
                .unwrap_or_else(|| panic!("{prepared}\n{}", daemon.log()))
                .iter()
                .map(|file| file["path"].as_str().unwrap().to_owned())
                .collect();
            let mut sorted = order.clone();
            sorted.sort();
            assert_eq!(sorted, ["one.go", "three.go", "two.go"], "{prepared}");

            // The editor holds the plan's second file.
            let held = std::fs::OpenOptions::new()
                .read(true)
                .share_mode(SHARE_ALL_BUT_DELETE)
                .open(root.join(&order[1]))
                .unwrap();
            let applied = client
                .request(
                    id,
                    "edit.apply",
                    json!({"workspace_id": workspace, "plan_id": result["plan_id"]}),
                )
                .await;
            assert_eq!(applied["error"]["data"]["code"], "io", "{applied}");
            let detail = applied["error"]["data"]["detail"].as_str().unwrap();
            assert!(detail.contains(&order[1]), "{detail}");
            assert_eq!(read(&root, &order[0]), renamed(&order[0]));
            for file in &order[1..] {
                assert_eq!(read(&root, file), original(file), "{file}");
            }
            assert_eq!(staged(&root).len(), 2, "{:?}", staged(&root));
            drop(held);
            (result["plan_id"].clone(), order)
        });

        // Killed, not stopped: nothing after the failed replacement runs.
        daemon.child.kill().unwrap();
        daemon.child.wait().unwrap();
        drop(daemon);
        let edited = format!("{}// edited by hand\n", original(&order[2]));
        std::fs::write(root.join(&order[2]), &edited).unwrap();

        // The new daemon claims the pipe, then recovers, then serves: its first answer
        // comes after recovery.
        let daemon = Daemon::start(scratch, 600);
        let status = block_on(async {
            let mut client = Client::connect(&daemon, "direct").await;
            let workspace = open(&mut client, 1, &root).await;
            client
                .request(2, "workspace.status", json!({"workspace_id": workspace}))
                .await
        });
        assert_eq!(read(&root, &order[0]), renamed(&order[0]));
        assert_eq!(read(&root, &order[1]), renamed(&order[1]));
        assert_eq!(read(&root, &order[2]), edited);
        assert!(staged(&root).is_empty(), "{:?}", staged(&root));
        assert!(
            daemon
                .log()
                .contains("recovered 1 interrupted edit applications"),
            "{}",
            daemon.log()
        );
        let mut files = order.clone();
        files.sort();
        assert_eq!(
            status["result"]["recovered_edits"],
            json!([{
                "plan_id": plan,
                "state": "conflicted",
                "files": files,
                "conflicts": [order[2]],
            }]),
            "{status}"
        );
    });
}
