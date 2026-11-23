//! ADR 0006's promise through the real daemon binary on its real pipe, as an MCP client: an
//! agent loop writes a file defining a new name and searches for it at once, 200 times with
//! no pause, in a main checkout (cookie in `.git`) and in a linked worktree (cookie in the
//! root). Nothing is a test double. The database is read directly for the revisions it
//! retains, which no public operation reports.

#[path = "../../../tests/support/git_scratch.rs"]
#[allow(dead_code)] // This includer has no use for the submodule fixture.
mod git_scratch;

#[path = "../../../tests/support/mcp_json.rs"]
mod mcp_json;

#[path = "support/daemon.rs"]
#[allow(dead_code)] // This includer uses the MCP client only.
mod daemon;

use std::path::Path;
use std::time::{Duration, Instant};

use git_scratch::{add_worktree, for_each_root, git};
use serde_json::{Value, json};

use daemon::*;

/// How `tests/fixtures/indexing/cases.json` defines a new name: a file with its extension
/// holding its text with `{name}` replaced.
fn defined(key: &str) -> String {
    let path =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures/indexing/cases.json");
    let cases: Value = serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
    cases["definition"][key].as_str().unwrap().to_owned()
}

fn source(stem: &str) -> String {
    format!("{stem}.{}", defined("extension"))
}

fn definition(name: &str) -> String {
    defined("text").replace("{name}", name)
}

/// The store's size on disk: the database and its write-ahead log.
fn disk_bytes(home: &Path) -> (u64, u64) {
    let size = |name: &str| std::fs::metadata(home.join(name)).map_or(0, |meta| meta.len());
    (size("crosscut.db"), size("crosscut.db-wal"))
}

/// The revisions the store keeps of every workspace, read-only beside the daemon.
fn retained(home: &Path) -> i64 {
    let conn = rusqlite::Connection::open_with_flags(
        home.join("crosscut.db"),
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    )
    .unwrap();
    conn.query_row(
        "SELECT count(*) FROM revisions r JOIN maps m ON r.map = m.id \
         WHERE m.workspace IS NOT NULL",
        [],
        |row| row.get(0),
    )
    .unwrap()
}

async fn tool(client: &mut Client, id: i64, name: &str, arguments: Value) -> Value {
    client.call_tool(id, name, arguments).await;
    let answer = client.response(id).await;
    assert_ne!(answer["result"]["isError"], true, "{answer}");
    answer["result"]["structuredContent"].clone()
}

fn checkout(scratch: &git_scratch::Scratch, linked: bool) -> std::path::PathBuf {
    let main = scratch.join("main");
    std::fs::create_dir_all(main.join("web")).unwrap();
    std::fs::write(
        main.join(source("web/widget")),
        definition("Widget") + &definition("WidgetPart"),
    )
    .unwrap();
    git(&main, &["init", "-q"]);
    git(&main, &["config", "core.autocrlf", "false"]);
    git(&main, &["add", "-A"]);
    git(&main, &["commit", "-q", "-m", "fixture"]);
    if !linked {
        return main;
    }
    let feature = scratch.join("feature");
    add_worktree(&main, &feature, "feature");
    feature
}

/// The loop in one checkout. A cursor taken before it is held throughout: the workspace keeps
/// no more than its latest revision, the revisions calls read and the cursor's.
fn write_then_search(scenario: &str, linked: bool) {
    for_each_root(scenario, |scratch| {
        let root = checkout(scratch, linked);
        let daemon = Daemon::start(scratch, 600);
        block_on(async {
            let mut client = Client::mcp(&daemon).await;
            let opened = tool(
                &mut client,
                1,
                "workspace_open",
                json!({"root": text(&root)}),
            )
            .await;
            let id = opened["workspace_id"].clone();
            tool(
                &mut client,
                2,
                "workspace_index",
                json!({"workspace_id": id}),
            )
            .await;
            let first = tool(
                &mut client,
                3,
                "graph_search_symbols",
                json!({"workspace_id": id, "name": "Widget", "matching": "prefix", "limit": 1}),
            )
            .await;
            let cursor = first["next_cursor"].clone();
            assert!(cursor.is_string(), "{first}");
            let before = disk_bytes(&daemon.home);

            let started = Instant::now();
            let mut slowest = Duration::ZERO;
            let mut most = 0;
            for i in 0..200 {
                let name = format!("Fresh{i}");
                std::fs::write(
                    root.join(source(&format!("web/fresh{i}"))),
                    definition(&name),
                )
                .unwrap();
                let call = Instant::now();
                let answer = tool(
                    &mut client,
                    10 + i,
                    "graph_search_symbols",
                    json!({"workspace_id": id, "name": name}),
                )
                .await;
                slowest = slowest.max(call.elapsed());
                assert_eq!(
                    answer["coverage"],
                    json!({"complete": true, "gaps": []}),
                    "iteration {i}: {answer}"
                );
                let symbols = answer["symbols"].as_array().unwrap();
                assert_eq!(symbols.len(), 1, "iteration {i}: {answer}");
                assert_eq!(
                    symbols[0]["path"],
                    source(&format!("web/fresh{i}")).as_str()
                );
                let kept = retained(&daemon.home);
                most = most.max(kept);
                assert!(kept <= 2, "iteration {i}: {kept} revisions retained");
            }
            let took = started.elapsed();

            let second = tool(
                &mut client,
                1000,
                "graph_search_symbols",
                json!({"workspace_id": id, "name": "Widget", "matching": "prefix",
                    "limit": 1, "cursor": cursor}),
            )
            .await;
            assert_eq!(second["revision"], first["revision"], "{second}");
            assert_ne!(second["symbols"], first["symbols"]);
            eprintln!(
                "{scenario}: 200 write-then-search calls in {took:?} ({:?} each, slowest \
                 {slowest:?}); at most {most} revisions retained; store (database, log) {before:?} -> {:?} bytes",
                took / 200,
                disk_bytes(&daemon.home)
            );
        });
    });
}

#[test]
fn every_search_through_mcp_finds_the_name_written_just_before_it_in_a_main_checkout() {
    write_then_search("fresh-mcp-main", false);
}

#[test]
fn every_search_through_mcp_finds_the_name_written_just_before_it_in_a_linked_worktree() {
    write_then_search("fresh-mcp-linked", true);
}
