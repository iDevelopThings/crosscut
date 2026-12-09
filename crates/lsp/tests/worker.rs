//! The generic language-server worker against a scripted fake server.
//!
//! The fake is a test double (see `support`): these tests establish what the worker sends,
//! what it does with replies, and what it reports, not how a real server behaves.

mod support;

use std::sync::Arc;
use std::time::{Duration, Instant};

use crosscut_contracts::capability::Operation;
use crosscut_contracts::edit::{FileOperation, TextEdit};
use crosscut_contracts::error::DomainError;
use crosscut_contracts::evidence::{Coverage, Cursor, GapReason, PageRequest};
use crosscut_contracts::resource::{CpuClass, RequestContext};
use crosscut_contracts::revision::{FileChange, RevisionDelta, Snapshot, TreeId};
use crosscut_contracts::scope::{WorkspaceId, WorkspaceRevision};
use crosscut_contracts::semantic::{
    CallDirection, DiagnosticScope, GeneratedDocument, Readiness, ResolvedFile, ResolvedLocation,
    SemanticWorker, Severity, ViewId, ViewSource,
};
use crosscut_contracts::settings::SettingValue;
use crosscut_contracts::source::{ByteRange, SourcePosition};
use crosscut_lsp::{
    DeletedFile, Diagnostics, Extensions, LspWorker, Program, ReadyWhen, WorkerConfig, file_uri,
};
use serde_json::{Value, json};
use support::*;

fn cx() -> RequestContext {
    RequestContext::interactive()
}

fn at(path: &str, offset: u32) -> SourcePosition {
    SourcePosition {
        path: wp(path),
        offset,
    }
}

fn all() -> PageRequest {
    PageRequest {
        limit: 100,
        after: None,
    }
}

fn unscripted(_: &FakeSession, _: &str, _: &Value) -> Reply {
    Reply::Error(-32601, "unscripted".into())
}

struct Rig {
    worker: Arc<LspWorker>,
    _logs: TempDir,
}

fn rig(fake: &Arc<Fake>, toy: Toy) -> Rig {
    let logs = TempDir::new("logs");
    let mut config = WorkerConfig::new(logs.0.clone());
    config.diagnostics_wait = Duration::from_secs(5);
    config.startup_timeout = Duration::from_secs(5);
    Rig {
        worker: LspWorker::new(Arc::new(toy), fake.host(), config),
        _logs: logs,
    }
}

async fn open_own(
    rig: &Rig,
    root: &TempDir,
    snapshot: FakeSnapshot,
    anchor: Option<&str>,
) -> ViewId {
    rig.worker
        .open_view(
            &cx(),
            spec(&root.0, anchor, false),
            Arc::new(snapshot),
            ViewSource::Own(quiet()),
        )
        .await
        .expect("the view opens")
}

fn files(dir: &TempDir, files: &[(&str, &str)]) {
    for (path, text) in files {
        dir.write(path, text);
    }
}

fn partial_reasons(coverage: &Coverage) -> Vec<GapReason> {
    match coverage {
        Coverage::Complete => Vec::new(),
        Coverage::Partial(gaps) => gaps.iter().map(|g| g.reason).collect(),
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn requests_correlate_out_of_order_and_an_interrupted_request_is_cancelled_at_the_server() {
    let root = TempDir::new("view");
    // Line 1: "second " is 7 bytes; "é" is 2 bytes and 1 UTF-16 unit; "😀" 4 bytes, 2 units.
    let text = "first\nsecond é😀 x\n";
    files(&root, &[("a.toy", text)]);
    let target = root.0.join("a.toy");
    let a_path = target.clone();
    let fake =
        Fake::new(
            move |_, method, params| match (method, params["position"]["line"].as_u64()) {
                ("textDocument/definition", Some(0)) => Reply::After(
                    Duration::from_millis(300),
                    json!({"uri": file_uri(&target), "range": range(0, 0, 0, 5)}),
                ),
                ("textDocument/definition", Some(1)) => {
                    Reply::Result(json!([{"uri": file_uri(&target), "range": range(1, 7, 1, 10)}]))
                }
                ("textDocument/references", _) => Reply::Never,
                _ => Reply::Error(-32601, "unscripted".into()),
            },
        );
    let rig = rig(&fake, Toy::per_view());
    let snapshot = FakeSnapshot::new(1, &root.0, &[("a.toy", text)]);
    let view = open_own(&rig, &root, snapshot, None).await;
    let server = fake.session(0);

    // Launch, handshake and the document opened so the server loads.
    let spawned = fake.spawns.lock().unwrap()[0].clone();
    assert_eq!(spawned.program, std::path::PathBuf::from("toy-server"));
    assert_eq!(
        spawned.args,
        vec!["--stdio".to_owned(), format!("--root={}", root.0.display())]
    );
    assert_eq!(spawned.cpu, CpuClass::Background);
    assert_eq!(spawned.working_directory.as_deref(), Some(root.0.as_path()));
    assert!(
        spawned
            .environment
            .contains(&("TOY_THREADS".into(), "2".into()))
    );
    let init = server.wait_method("initialize");
    assert_eq!(init["params"]["rootUri"], file_uri(&root.0));
    assert_eq!(
        init["params"]["initializationOptions"]["root"],
        json!(root.0)
    );
    assert_eq!(
        init["params"]["capabilities"]["general"]["positionEncodings"],
        json!(["utf-16"])
    );
    assert_eq!(
        init["params"]["capabilities"]["workspace"]["didChangeWatchedFiles"]["dynamicRegistration"],
        true
    );
    server.wait_method("textDocument/didOpen");
    let methods = server.methods();
    let order = |m: &str| {
        methods
            .iter()
            .position(|x| x == m)
            .unwrap_or_else(|| panic!("no {m}"))
    };
    assert!(order("initialize") < order("initialized"));
    assert!(order("initialized") < order("toy/load"));
    assert!(order("toy/load") < order("textDocument/didOpen"));
    assert_eq!(server.docs()[&file_uri(&a_path)].1, text);
    assert_eq!(rig.worker.readiness(view), Readiness::Ready);

    // Two requests in flight; the first is answered last.
    let x = text.find('x').unwrap() as u32;
    let (cx1, cx2) = (cx(), cx());
    let (slow, fast) = tokio::join!(
        rig.worker.definition(&cx1, view, at("a.toy", 0)),
        rig.worker.definition(&cx2, view, at("a.toy", x)),
    );
    let (slow, fast) = (slow.unwrap(), fast.unwrap());
    assert_eq!(slow.value[0].range, ByteRange::new(0, 5).unwrap());
    let emoji = text.find('é').unwrap() as u32;
    assert_eq!(
        fast.value[0].range,
        ByteRange::new(emoji, emoji + 6).unwrap()
    );
    assert_eq!(fast.value[0].file, ResolvedFile::Workspace(wp("a.toy")));
    assert_eq!(fast.coverage, Coverage::Complete);
    assert_eq!(fast.revision.sequence, 1);
    let asked = server.wait_for(0, |m| {
        m["method"] == "textDocument/definition" && m["params"]["position"]["line"] == 1
    });
    assert_eq!(
        asked["params"]["position"]["character"], 11,
        "UTF-16 columns"
    );

    // Cancellation reaches the server as $/cancelRequest for that request's ID.
    let trigger = Arc::new(Trigger::default());
    let cancelled = RequestContext {
        cancel: trigger.clone(),
        ..RequestContext::interactive()
    };
    let firing = trigger.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(50)).await;
        firing.fire();
    });
    let refs = rig
        .worker
        .references(&cancelled, view, at("a.toy", 0), true, all())
        .await;
    assert_eq!(refs, Err(DomainError::Cancelled));
    let request = server.wait_method("textDocument/references");
    let cancel = server.wait_method("$/cancelRequest");
    assert_eq!(cancel["params"]["id"], request["id"]);

    let late = RequestContext {
        deadline: Some(Instant::now() + Duration::from_millis(50)),
        ..RequestContext::interactive()
    };
    let refs = rig
        .worker
        .references(&late, view, at("a.toy", 0), true, all())
        .await;
    assert_eq!(refs, Err(DomainError::DeadlineExceeded));

    // The tree ran interactive only while interactive requests were in flight.
    let cpu = fake.cpu.lock().unwrap().clone();
    assert!(cpu.contains(&CpuClass::Interactive));
    assert_eq!(cpu.last(), Some(&CpuClass::Background));
    let raised = cpu.iter().filter(|c| **c == CpuClass::Interactive).count();
    let lowered = cpu.iter().filter(|c| **c == CpuClass::Background).count();
    assert_eq!(raised, lowered);

    // A process per view holds one view.
    let second = rig
        .worker
        .open_view(
            &cx(),
            spec(&root.0, None, false),
            Arc::new(FakeSnapshot::new(1, &root.0, &[("a.toy", text)])),
            ViewSource::Own(quiet()),
        )
        .await;
    assert!(matches!(second, Err(DomainError::Internal(_))));

    rig.worker.close_view(view).await;
    server.wait_method("shutdown");
    server.wait_method("exit");
    assert!(fake.process(0).exit_code().is_some());
}

/// Two workers of one server in one daemon, as two repositories' workers of one language
/// are, and a worker started again after a stop: each process gets a log directory no other
/// process of the daemon has, so none fails to start on a log file another holds open.
#[tokio::test(flavor = "multi_thread")]
async fn every_process_of_a_daemon_gets_a_log_directory_of_its_own() {
    let fake = Fake::new(unscripted);
    let logs = TempDir::new("logs");
    let toy = || Toy {
        logs: true,
        ..Toy::per_view()
    };
    let workers: Vec<Arc<LspWorker>> = (0..3)
        .map(|_| {
            LspWorker::new(
                Arc::new(toy()),
                fake.host(),
                WorkerConfig::new(logs.0.clone()),
            )
        })
        .collect();
    let roots: Vec<TempDir> = (0..3).map(|n| TempDir::new(&format!("r{n}"))).collect();
    for (worker, root) in workers.iter().zip(&roots) {
        files(root, &[("x.toy", "x")]);
        worker
            .open_view(
                &cx(),
                spec(&root.0, None, false),
                Arc::new(FakeSnapshot::new(1, &root.0, &[("x.toy", "x")])),
                ViewSource::Own(quiet()),
            )
            .await
            .expect("the view opens");
    }
    let directories: Vec<String> = fake
        .spawns
        .lock()
        .unwrap()
        .iter()
        .map(|spawn| {
            spawn
                .args
                .iter()
                .find_map(|arg| arg.strip_prefix("--logs="))
                .expect("a log directory")
                .to_owned()
        })
        .collect();
    assert_eq!(directories.len(), 3);
    let distinct: std::collections::HashSet<&String> = directories.iter().collect();
    assert_eq!(distinct.len(), 3, "{directories:?}");
    for directory in &directories {
        assert!(std::path::Path::new(directory).is_dir(), "{directory}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_daemon_serves_each_view_its_own_session_and_restarts_when_its_port_was_taken() {
    let fake = Fake::new(unscripted);
    fake.squat_next_port();
    let rig = rig(&fake, Toy::daemon());
    let (a, b) = (TempDir::new("a"), TempDir::new("b"));
    files(&a, &[("x.toy", "a")]);
    files(&b, &[("x.toy", "b")]);
    let va = open_own(
        &rig,
        &a,
        FakeSnapshot::new(1, &a.0, &[("x.toy", "a")]),
        None,
    )
    .await;
    let vb = open_own(
        &rig,
        &b,
        FakeSnapshot::new(1, &b.0, &[("x.toy", "b")]),
        None,
    )
    .await;

    // The first daemon found its port taken and exited; the second serves both views.
    assert_eq!(fake.spawns.lock().unwrap().len(), 2);
    assert_eq!(fake.process(0).exit_code(), Some(1));
    assert_eq!(fake.process(1).exit_code(), None);
    assert!(fake.spawns.lock().unwrap()[1].args[0].starts_with("--port="));
    assert_eq!(fake.session_count(), 2);
    let (sa, sb) = (fake.session(0), fake.session(1));
    assert_eq!(
        sa.wait_method("initialize")["params"]["rootUri"],
        file_uri(&a.0)
    );
    assert_eq!(
        sb.wait_method("initialize")["params"]["rootUri"],
        file_uri(&b.0)
    );

    // Server requests are answered per session.
    let items = json!({"items": [{"section": "toy"}, {"section": "other"}]});
    assert_eq!(
        sa.ask("workspace/configuration", items.clone())["result"],
        json!([{"root": a.0}, null])
    );
    assert_eq!(
        sb.ask("workspace/configuration", items)["result"],
        json!([{"root": b.0}, null])
    );
    assert_eq!(
        sa.ask("workspace/workspaceFolders", Value::Null)["result"][0]["uri"],
        file_uri(&a.0)
    );
    let registration = json!({"registrations": [{"id": "r", "method": "workspace/didChangeWatchedFiles",
        "registerOptions": {"watchers": [{"globPattern": "**/*.toy"}]}}]});
    assert_eq!(
        sa.ask("client/registerCapability", registration)["result"],
        Value::Null
    );
    assert_eq!(
        sa.ask("window/workDoneProgress/create", json!({"token": "t"}))["result"],
        Value::Null
    );
    let applied = sa.ask("workspace/applyEdit", json!({"edit": {"changes": {}}}));
    assert_eq!(applied["result"]["applied"], false);
    assert_eq!(sa.ask("toy/unknown", Value::Null)["error"]["code"], -32601);

    // Closing one view ends its session, not the daemon or the other view.
    rig.worker.close_view(va).await;
    sa.wait_method("exit");
    assert_eq!(fake.process(1).exit_code(), None);
    assert_eq!(rig.worker.readiness(vb), Readiness::Ready);
    rig.worker.shutdown().await;
    assert!(fake.process(1).exit_code().is_some());
}

#[tokio::test(flavor = "multi_thread")]
async fn readiness_follows_each_signal_and_answers_while_loading_are_partial() {
    // A notification, sent once per load batch.
    let fake = Fake::new(|_, _, _| Reply::Result(Value::Null));
    let rig1 = rig(
        &fake,
        Toy {
            ready: ReadyWhen::Notification("toy/ready".into()),
            ..Toy::per_view()
        },
    );
    let root = TempDir::new("ready");
    files(&root, &[("a.toy", "x")]);
    let view = open_own(
        &rig1,
        &root,
        FakeSnapshot::new(1, &root.0, &[("a.toy", "x")]),
        None,
    )
    .await;
    let server = fake.session(0);
    assert_eq!(rig1.worker.readiness(view), Readiness::Loading);
    let answer = rig1
        .worker
        .definition(&cx(), view, at("a.toy", 0))
        .await
        .unwrap();
    assert_eq!(
        partial_reasons(&answer.coverage),
        vec![GapReason::BackendLoading]
    );
    server.notify("toy/ready", Value::Null);
    eventually("ready", || rig1.worker.readiness(view) == Readiness::Ready).await;
    server.notify(
        "$/progress",
        json!({"token": 1, "value": {"kind": "begin", "title": "Batch"}}),
    );
    eventually("reloading", || {
        rig1.worker.readiness(view) == Readiness::Reloading
    })
    .await;
    server.notify("toy/ready", Value::Null);
    eventually("ready again", || {
        rig1.worker.readiness(view) == Readiness::Ready
    })
    .await;
    // Progress that is no load batch: the signal never comes, and the end of the last such
    // progress makes the session ready again.
    for token in [2, 3] {
        server.notify(
            "$/progress",
            json!({"token": token, "value": {"kind": "begin", "title": "Work"}}),
        );
    }
    eventually("reloading", || {
        rig1.worker.readiness(view) == Readiness::Reloading
    })
    .await;
    server.notify("$/progress", json!({"token": 2, "value": {"kind": "end"}}));
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(rig1.worker.readiness(view), Readiness::Reloading);
    server.notify("$/progress", json!({"token": 3, "value": {"kind": "end"}}));
    eventually("ready after its progress", || {
        rig1.worker.readiness(view) == Readiness::Ready
    })
    .await;

    // A progress that begins only once a document is open.
    let fake = Fake::new(unscripted);
    let rig2 = rig(
        &fake,
        Toy {
            ready: ReadyWhen::ProgressEnds("Loading toy".into()),
            ..Toy::per_view()
        },
    );
    let view = open_own(
        &rig2,
        &root,
        FakeSnapshot::new(1, &root.0, &[("a.toy", "x")]),
        None,
    )
    .await;
    let server = fake.session(0);
    server.wait_method("textDocument/didOpen");
    server.notify(
        "$/progress",
        json!({"token": "o", "value": {"kind": "begin", "title": "Indexing"}}),
    );
    server.notify(
        "$/progress",
        json!({"token": "o", "value": {"kind": "end"}}),
    );
    server.notify(
        "$/progress",
        json!({"token": "p", "value": {"kind": "begin", "title": "Loading toy project"}}),
    );
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(rig2.worker.readiness(view), Readiness::Loading);
    server.notify(
        "$/progress",
        json!({"token": "p", "value": {"kind": "end"}}),
    );
    eventually("ready", || rig2.worker.readiness(view) == Readiness::Ready).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_base_view_shows_its_overlay_as_documents_and_follows_its_revisions() {
    let checkout = FakeCheckout::new(&[
        ("a.toy", "base a"),
        ("b.toy", "base b"),
        ("gone.toy", "package gone\nrest"),
        ("notes.md", "notes"),
    ]);
    let target = checkout.dir.0.clone();
    let fake = Fake::new(move |_, method, _| match method {
        "textDocument/definition" => Reply::Result(json!([
            {"uri": odd_uri(&target.join("b.toy")), "range": range(0, 5, 0, 6)},
            {"uri": file_uri(&target.join("gone.toy")), "range": range(0, 0, 0, 1)},
        ])),
        _ => Reply::Error(-32601, "unscripted".into()),
    });
    let rig = rig(&fake, Toy::daemon());
    let root = TempDir::new("overlay");
    let first = FakeSnapshot::new(
        1,
        &root.0,
        &[
            ("a.toy", "view a"),
            ("b.toy", "base b"),
            ("new.toy", "new"),
            ("notes.md", "changed"),
        ],
    )
    .on_base(&["a.toy", "new.toy", "notes.md"], &["gone.toy"]);
    let view = rig
        .worker
        .open_view(
            &cx(),
            spec(&root.0, None, true),
            Arc::new(first),
            ViewSource::Base(checkout.clone()),
        )
        .await
        .unwrap();
    let server = fake.session(0);
    assert_eq!(
        server.wait_method("initialize")["params"]["rootUri"],
        file_uri(&checkout.dir.0)
    );
    let uri = |p: &str| file_uri(&checkout.dir.0.join(p));
    server.wait_for(0, |m| {
        m["method"] == "textDocument/didOpen"
            && m["params"]["textDocument"]["uri"] == uri("new.toy")
    });
    let docs = server.docs();
    let texts: Vec<(&str, &str)> = docs
        .iter()
        .map(|(u, (_, t))| (u.as_str(), t.as_str()))
        .collect();
    assert_eq!(
        texts,
        vec![
            (uri("a.toy").as_str(), "view a"),
            (uri("gone.toy").as_str(), ""),
            (uri("new.toy").as_str(), "new"),
        ],
        "added, changed and deleted documents; nothing for an unchanged or undocumented file"
    );

    // Locations in unchanged files read the base; one in a deleted file is dropped.
    let answer = rig
        .worker
        .definition(&cx(), view, at("new.toy", 0))
        .await
        .unwrap();
    assert_eq!(answer.value.len(), 1);
    assert_eq!(answer.value[0].file, ResolvedFile::Workspace(wp("b.toy")));
    assert_eq!(answer.value[0].range, ByteRange::new(5, 6).unwrap());

    // Revision 2 reverts a.toy to its base bytes and edits new.toy again.
    let new_version = docs[&uri("new.toy")].0;
    let mark = server.received().len();
    let second = FakeSnapshot::new(
        2,
        &root.0,
        &[
            ("a.toy", "base a"),
            ("b.toy", "base b"),
            ("new.toy", "newer"),
            ("notes.md", "changed"),
        ],
    )
    .on_base(&["new.toy", "notes.md"], &["gone.toy"]);
    let delta = RevisionDelta {
        from: first_revision(),
        to: second.revision(),
        changes: vec![
            FileChange::Upsert(second_entry(&second, "a.toy")),
            FileChange::Upsert(second_entry(&second, "new.toy")),
        ],
    };
    rig.worker
        .sync_view(&cx(), view, delta, Arc::new(second))
        .await
        .unwrap();
    server.wait_for(mark, |m| m["method"] == "textDocument/didClose");
    let docs = server.docs();
    assert!(
        !docs.contains_key(&uri("a.toy")),
        "a reverted file is read from the base again"
    );
    assert_eq!(docs[&uri("new.toy")].1, "newer");
    assert!(docs[&uri("new.toy")].0 > new_version);
    assert_eq!(docs[&uri("gone.toy")].1, "");
    let after: Vec<String> = server.methods().split_off(mark);
    assert_eq!(
        after,
        vec!["textDocument/didChange", "textDocument/didClose"]
    );

    // A delta that does not start at the view's revision is refused.
    let stale = RevisionDelta {
        from: first_revision(),
        to: WorkspaceRevision {
            workspace_id: WorkspaceId(1),
            sequence: 3,
        },
        changes: Vec::new(),
    };
    let mut third = FakeSnapshot::new(3, &root.0, &[]).on_base(&[], &[]);
    third.revision.sequence = 3;
    let refused = rig
        .worker
        .sync_view(&cx(), view, stale, Arc::new(third))
        .await;
    assert!(matches!(refused, Err(DomainError::Internal(_))));
}

fn first_revision() -> WorkspaceRevision {
    WorkspaceRevision {
        workspace_id: WorkspaceId(1),
        sequence: 1,
    }
}

fn second_entry(snapshot: &FakeSnapshot, path: &str) -> crosscut_contracts::revision::FileEntry {
    snapshot.entry(&cx(), &wp(path)).unwrap().unwrap()
}

#[tokio::test(flavor = "multi_thread")]
async fn deleted_base_files_are_shown_the_way_the_plugin_describes() {
    let checkout =
        FakeCheckout::new(&[("gone.toy", "package gone\nfunc f() {}\n"), ("a.toy", "a")]);
    let root = TempDir::new("deleted");
    let snapshot = || FakeSnapshot::new(1, &root.0, &[("a.toy", "a")]).on_base(&[], &["gone.toy"]);
    let uri = file_uri(&checkout.dir.0.join("gone.toy"));

    let fake = Fake::new(unscripted);
    let keep = rig(
        &fake,
        Toy {
            deleted: DeletedFile::KeepLinesMatching("^package ".into()),
            ..Toy::per_view()
        },
    );
    keep.worker
        .open_view(
            &cx(),
            spec(&root.0, None, true),
            Arc::new(snapshot()),
            ViewSource::Base(checkout.clone()),
        )
        .await
        .unwrap();
    let server = fake.session(0);
    server.wait_method("textDocument/didOpen");
    assert_eq!(server.docs()[&uri].1, "package gone");

    let fake = Fake::new(unscripted);
    let watched = rig(
        &fake,
        Toy {
            deleted: DeletedFile::WatchedFileDeleted,
            ..Toy::per_view()
        },
    );
    let view = watched
        .worker
        .open_view(
            &cx(),
            spec(&root.0, None, true),
            Arc::new(snapshot()),
            ViewSource::Base(checkout.clone()),
        )
        .await
        .unwrap();
    let server = fake.session(0);
    let event = server.wait_method("workspace/didChangeWatchedFiles");
    assert_eq!(event["params"]["changes"], json!([{"uri": uri, "type": 3}]));
    assert!(!server.docs().contains_key(&uri));
    // Restored: the server is told the base file exists again.
    let restored = FakeSnapshot::new(
        2,
        &root.0,
        &[("a.toy", "a"), ("gone.toy", "package gone\nfunc f() {}\n")],
    )
    .on_base(&[], &[]);
    let delta = RevisionDelta {
        from: first_revision(),
        to: restored.revision(),
        changes: vec![FileChange::Upsert(second_entry(&restored, "gone.toy"))],
    };
    let mark = server.received().len();
    watched
        .worker
        .sync_view(&cx(), view, delta, Arc::new(restored))
        .await
        .unwrap();
    let event = server.wait_for(mark, |m| m["method"] == "workspace/didChangeWatchedFiles");
    assert_eq!(event["params"]["changes"], json!([{"uri": uri, "type": 1}]));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_base_checkout_is_refused_before_anything_starts_when_it_cannot_serve_the_view() {
    let root = TempDir::new("refused");
    let snapshot = || Arc::new(FakeSnapshot::new(1, &root.0, &[("a.toy", "a")]).on_base(&[], &[]));
    let good = FakeCheckout::new(&[("a.toy", "a")]);

    let fake = Fake::new(unscripted);
    let own_only = rig(
        &fake,
        Toy {
            accepts_base: false,
            ..Toy::per_view()
        },
    );
    let refused = own_only
        .worker
        .open_view(
            &cx(),
            spec(&root.0, None, true),
            snapshot(),
            ViewSource::Base(good.clone()),
        )
        .await;
    assert!(
        matches!(refused, Err(DomainError::Internal(_))),
        "{refused:?}"
    );

    let other_tree = Arc::new(FakeCheckout {
        dir: TempDir::new("other"),
        repository: good.repository,
        tree: TreeId("0".repeat(40)),
        conversion: good.conversion,
    });
    let other_conversion = Arc::new(FakeCheckout {
        dir: TempDir::new("other"),
        repository: good.repository,
        tree: good.tree.clone(),
        conversion: [9; 32],
    });
    let other_repository = Arc::new(FakeCheckout {
        dir: TempDir::new("other"),
        repository: crosscut_contracts::scope::RepositoryId(2),
        tree: good.tree.clone(),
        conversion: good.conversion,
    });
    let rig = rig(&fake, Toy::per_view());
    for wrong in [other_tree, other_conversion, other_repository] {
        let refused = rig
            .worker
            .open_view(
                &cx(),
                spec(&root.0, None, true),
                snapshot(),
                ViewSource::Base(wrong),
            )
            .await;
        assert!(
            matches!(refused, Err(DomainError::Internal(_))),
            "{refused:?}"
        );
    }
    // A view without a base cannot be served from one.
    let refused = rig
        .worker
        .open_view(
            &cx(),
            spec(&root.0, None, false),
            snapshot(),
            ViewSource::Base(good.clone()),
        )
        .await;
    assert!(
        matches!(refused, Err(DomainError::Internal(_))),
        "{refused:?}"
    );
    // A base cannot serve a view whose semantic inputs differ from it.
    let mut changed_inputs = spec(&root.0, None, true);
    changed_inputs.base.as_mut().unwrap().inputs_changed = true;
    let refused = rig
        .worker
        .open_view(
            &cx(),
            changed_inputs,
            snapshot(),
            ViewSource::Base(good.clone()),
        )
        .await;
    assert!(
        matches!(refused, Err(DomainError::Internal(_))),
        "{refused:?}"
    );
    // A snapshot of another workspace, or of another checkout, is not this view's.
    let mut elsewhere = FakeSnapshot::new(1, &root.0, &[("a.toy", "a")]);
    elsewhere.revision.workspace_id = WorkspaceId(2);
    let other_root = TempDir::new("other-root");
    for wrong in [
        elsewhere,
        FakeSnapshot::new(1, &other_root.0, &[("a.toy", "a")]),
    ] {
        let refused = rig
            .worker
            .open_view(
                &cx(),
                spec(&root.0, None, false),
                Arc::new(wrong),
                ViewSource::Own(quiet()),
            )
            .await;
        assert!(
            matches!(refused, Err(DomainError::Internal(_))),
            "{refused:?}"
        );
    }
    assert!(
        fake.spawns.lock().unwrap().is_empty(),
        "nothing was started"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn pulled_diagnostics_are_complete_for_the_revision_and_unavailable_without_a_provider() {
    let fake = Fake::new(
        |_, method, params| match (method, params["identifier"].as_str()) {
            ("textDocument/diagnostic", None) => Reply::Result(json!({"kind": "full", "items": [
                {"range": range(0, 0, 0, 4), "severity": 2, "code": 7, "message": "careful"},
            ]})),
            ("textDocument/diagnostic", Some("extra")) => {
                Reply::Result(json!({"kind": "full", "items": [
                    {"range": range(0, 5, 0, 7), "severity": 1, "message": "extra"},
                ]}))
            }
            _ => Reply::Error(-32601, "unscripted".into()),
        },
    );
    *fake.initialize.lock().unwrap() =
        json!({"capabilities": {"diagnosticProvider": {"interFileDependencies": true}}});
    let rig = rig(
        &fake,
        Toy {
            diagnostics: Diagnostics::Pull,
            ..Toy::per_view()
        },
    );
    let root = TempDir::new("pull");
    files(&root, &[("a.toy", "warn me")]);
    let view = open_own(
        &rig,
        &root,
        FakeSnapshot::new(4, &root.0, &[("a.toy", "warn me")]),
        None,
    )
    .await;
    // A second provider, registered later, answers for its own identifier.
    let server = fake.session(0);
    server.ask(
        "client/registerCapability",
        json!({"registrations": [{"id": "extra", "method": "textDocument/diagnostic",
            "registerOptions": {"identifier": "extra"}}]}),
    );
    let report = rig
        .worker
        .diagnostics(&cx(), view, DiagnosticScope::File(wp("a.toy")), all())
        .await
        .unwrap();
    assert_eq!(report.coverage, Coverage::Complete);
    assert_eq!(report.revision.sequence, 4);
    let found = &report.value.diagnostics.items;
    assert_eq!(found.len(), 2, "{found:?}");
    assert_eq!(found[0].severity, Severity::Warning);
    assert_eq!(found[0].code.as_deref(), Some("7"));
    assert_eq!(found[0].location.range, ByteRange::new(0, 4).unwrap());
    assert_eq!(found[1].message, "extra");
    let asked: Vec<Value> = server
        .received()
        .into_iter()
        .filter(|m| m["method"] == "textDocument/diagnostic")
        .map(|m| m["params"]["identifier"].clone())
        .collect();
    assert_eq!(asked.len(), 2);
    assert!(asked.contains(&Value::Null) && asked.contains(&json!("extra")));

    let fake = Fake::new(unscripted);
    let bare = rig_with(
        &fake,
        Toy {
            diagnostics: Diagnostics::Pull,
            ..Toy::per_view()
        },
    );
    let view = open_own(
        &bare,
        &root,
        FakeSnapshot::new(1, &root.0, &[("a.toy", "warn me")]),
        None,
    )
    .await;
    let refused = bare
        .worker
        .diagnostics(&cx(), view, DiagnosticScope::File(wp("a.toy")), all())
        .await;
    assert!(
        matches!(refused, Err(DomainError::Unavailable { .. })),
        "{refused:?}"
    );
}

/// A server registers its pull diagnostics as it starts, which can come after a first call
/// (a worker process starting on a busy machine): while it loads, the call waits for the
/// registration rather than refusing.
#[tokio::test(flavor = "multi_thread")]
async fn a_diagnostics_call_while_loading_waits_for_the_servers_registration() {
    let fake = Fake::new(|_, method, _| match method {
        "textDocument/diagnostic" => Reply::Result(json!({"kind": "full", "items": [
            {"range": range(0, 0, 0, 4), "severity": 2, "message": "careful"},
        ]})),
        _ => Reply::Error(-32601, "unscripted".into()),
    });
    let rig = rig(
        &fake,
        Toy {
            diagnostics: Diagnostics::Pull,
            ready: ReadyWhen::Notification("toy/ready".into()),
            ..Toy::per_view()
        },
    );
    let root = TempDir::new("late-registration");
    files(&root, &[("a.toy", "warn me")]);
    let view = open_own(
        &rig,
        &root,
        FakeSnapshot::new(1, &root.0, &[("a.toy", "warn me")]),
        None,
    )
    .await;
    let server = fake.session(0);
    let worker = rig.worker.clone();
    let call = tokio::spawn(async move {
        worker
            .diagnostics(&cx(), view, DiagnosticScope::File(wp("a.toy")), all())
            .await
    });
    server.wait_method("textDocument/didOpen");
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(!call.is_finished(), "the call waits for the registration");
    server.ask(
        "client/registerCapability",
        json!({"registrations": [{"id": "d", "method": "textDocument/diagnostic",
            "registerOptions": {}}]}),
    );
    let report = call.await.unwrap().unwrap();
    assert_eq!(report.value.diagnostics.items.len(), 1, "{report:?}");
    assert_eq!(report.value.diagnostics.items[0].message, "careful");
}

fn rig_with(fake: &Arc<Fake>, toy: Toy) -> Rig {
    rig(fake, toy)
}

#[tokio::test(flavor = "multi_thread")]
async fn pushed_diagnostics_wait_for_the_opened_version() {
    let root = TempDir::new("push");
    let texts = [("a.toy", "alpha"), ("b.toy", "beta")];
    files(&root, &texts);
    let a = file_uri(&root.0.join("a.toy"));
    let b = file_uri(&root.0.join("b.toy"));

    let fake = Fake::new(unscripted);
    let rig1 = Arc::new(rig(&fake, Toy::per_view()));
    let view = open_own(
        &rig1,
        &root,
        FakeSnapshot::new(1, &root.0, &texts),
        Some("a.toy"),
    )
    .await;
    let server = fake.session(0);
    let opened = server.wait_method("textDocument/didOpen");
    assert_eq!(
        opened["params"]["textDocument"]["uri"], a,
        "the anchor is the document opened"
    );
    let version = opened["params"]["textDocument"]["version"]
        .as_i64()
        .unwrap();

    let worker = rig1.worker.clone();
    let pending = tokio::spawn(async move {
        worker
            .diagnostics(&cx(), view, DiagnosticScope::File(wp("a.toy")), all())
            .await
    });
    tokio::time::sleep(Duration::from_millis(50)).await;
    // A publication for another version is not this revision's.
    server.notify(
        "textDocument/publishDiagnostics",
        json!({"uri": a, "version": version + 50,
        "diagnostics": [{"range": range(0, 0, 0, 1), "message": "stale"}]}),
    );
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(!pending.is_finished());
    server.notify(
        "textDocument/publishDiagnostics",
        json!({"uri": odd_uri(&root.0.join("a.toy")),
        "version": version, "diagnostics": [{"range": range(0, 0, 0, 5), "message": "current"}]}),
    );
    let report = pending.await.unwrap().unwrap();
    assert_eq!(report.coverage, Coverage::Complete);
    assert_eq!(report.value.diagnostics.items[0].message, "current");

    // A file not open is opened for the request, then closed.
    let worker = rig1.worker.clone();
    let pending = tokio::spawn(async move {
        worker
            .diagnostics(&cx(), view, DiagnosticScope::File(wp("b.toy")), all())
            .await
    });
    let opened = server.wait_for(0, |m| {
        m["method"] == "textDocument/didOpen" && m["params"]["textDocument"]["uri"] == b
    });
    let version = opened["params"]["textDocument"]["version"].clone();
    server.notify(
        "textDocument/publishDiagnostics",
        json!({"uri": b, "version": version, "diagnostics": []}),
    );
    let report = pending.await.unwrap().unwrap();
    assert_eq!(
        report.coverage,
        Coverage::Complete,
        "an empty versioned publication is a clean file"
    );
    assert!(report.value.diagnostics.items.is_empty());
    server.wait_for(0, |m| {
        m["method"] == "textDocument/didClose" && m["params"]["textDocument"]["uri"] == b
    });

    // Project scope reports what was published, as partial.
    let report = rig1
        .worker
        .diagnostics(&cx(), view, DiagnosticScope::Project, all())
        .await
        .unwrap();
    assert!(partial_reasons(&report.coverage).contains(&GapReason::Other));
    assert_eq!(report.value.diagnostics.items.len(), 1);
}

/// `Diagnostics::PublishedBeforeAnswer`, a command that diagnoses and publishes: nothing is
/// analysed and no `didSave` is sent until diagnostics are asked; the plugin's request is
/// sent for the file, and the last publication before its answer is current whatever version
/// it carries, a file never published is clean, and the project's are every publication.
/// `Diagnostics::InAnswer`, synchronous diagnostics commands: the request's answer is the
/// diagnostics, and a publication is ignored.
#[tokio::test(flavor = "multi_thread")]
async fn diagnostics_asked_by_a_request_come_from_its_answer_or_the_publications_before_it() {
    let root = TempDir::new("requested");
    let texts = [("a.toy", "alpha"), ("b.toy", "beta")];
    files(&root, &texts);
    let a = file_uri(&root.0.join("a.toy"));
    let a_path = root.0.join("a.toy");
    let script_a = a.clone();
    // Publishes for `a.toy` while answering, at a version that is not the opened one, as a
    // server leaves an unchanged publication alone after an edit.
    let fake = Fake::new(move |session, method, params| match method {
        "toy/diagnose" => {
            if params["file"] == json!(a_path) {
                session.notify(
                    "textDocument/publishDiagnostics",
                    json!({"uri": script_a, "version": 99,
                    "diagnostics": [{"range": range(0, 0, 0, 5), "severity": 1, "message": "diagnosed"}]}),
                );
            }
            Reply::Result(Value::Null)
        }
        _ => Reply::Error(-32601, "unscripted".into()),
    });
    let rig1 = Arc::new(rig(
        &fake,
        Toy {
            diagnostics: Diagnostics::PublishedBeforeAnswer,
            ..Toy::per_view()
        },
    ));
    let view = open_own(
        &rig1,
        &root,
        FakeSnapshot::new(1, &root.0, &texts),
        Some("a.toy"),
    )
    .await;
    let server = fake.session(0);
    server.wait_method("textDocument/didOpen");
    let report = rig1
        .worker
        .diagnostics(&cx(), view, DiagnosticScope::File(wp("a.toy")), all())
        .await
        .unwrap();
    assert_eq!(report.coverage, Coverage::Complete);
    assert_eq!(report.value.diagnostics.items[0].message, "diagnosed");
    let asked = server.wait_method("toy/diagnose");
    assert_eq!(asked["params"]["file"], json!(root.0.join("a.toy")));
    assert!(
        !server.methods().iter().any(|m| m == "textDocument/didSave"),
        "a save would tell the server the text is on disk"
    );
    let report = rig1
        .worker
        .diagnostics(&cx(), view, DiagnosticScope::File(wp("b.toy")), all())
        .await
        .unwrap();
    assert_eq!(
        report.coverage,
        Coverage::Complete,
        "never published is clean"
    );
    assert!(report.value.diagnostics.items.is_empty());
    let report = rig1
        .worker
        .diagnostics(&cx(), view, DiagnosticScope::Project, all())
        .await
        .unwrap();
    let messages: Vec<&str> = report
        .value
        .diagnostics
        .items
        .iter()
        .map(|d| d.message.as_str())
        .collect();
    assert_eq!(messages, ["diagnosed"]);

    let fake = Fake::new(|session, method, params| match method {
        "toy/diagnose" => {
            session.notify(
                "textDocument/publishDiagnostics",
                json!({"uri": file_uri(std::path::Path::new(params["file"].as_str().unwrap())),
                "diagnostics": [{"range": range(0, 0, 0, 1), "message": "published"}]}),
            );
            Reply::Result(json!({"items": [
                {"range": range(0, 1, 0, 3), "severity": 2, "code": 2554, "message": "answered"}
            ]}))
        }
        _ => Reply::Error(-32601, "unscripted".into()),
    });
    let rig2 = Arc::new(rig(
        &fake,
        Toy {
            diagnostics: Diagnostics::InAnswer,
            ..Toy::per_view()
        },
    ));
    let view = open_own(
        &rig2,
        &root,
        FakeSnapshot::new(1, &root.0, &texts),
        Some("a.toy"),
    )
    .await;
    let report = rig2
        .worker
        .diagnostics(&cx(), view, DiagnosticScope::File(wp("b.toy")), all())
        .await
        .unwrap();
    assert_eq!(report.coverage, Coverage::Complete);
    let items = &report.value.diagnostics.items;
    assert_eq!(items.len(), 1, "{items:?}");
    assert_eq!(
        (
            items[0].message.as_str(),
            items[0].severity,
            items[0].code.as_deref()
        ),
        ("answered", Severity::Warning, Some("2554"))
    );
    assert_eq!(items[0].location.range, ByteRange::new(1, 3).unwrap());
}

/// `LspServer::missing_from_checkout`: what the checkout lacks is a gap on every answer, and
/// once installed, gone from the next.
#[tokio::test(flavor = "multi_thread")]
async fn what_a_checkout_lacks_is_a_gap_on_each_answer_until_it_is_installed() {
    let root = TempDir::new("missing");
    let texts = [("a.toy", "alpha")];
    files(&root, &texts);
    let fake = Fake::new(|_, method, _| match method {
        "textDocument/definition" => Reply::Result(json!([])),
        _ => Reply::Error(-32601, "unscripted".into()),
    });
    let rig = rig(
        &fake,
        Toy {
            needs_modules: true,
            ..Toy::per_view()
        },
    );
    let view = open_own(
        &rig,
        &root,
        FakeSnapshot::new(1, &root.0, &texts),
        Some("a.toy"),
    )
    .await;
    let answer = rig
        .worker
        .definition(&cx(), view, at("a.toy", 0))
        .await
        .unwrap();
    let Coverage::Partial(gaps) = &answer.coverage else {
        panic!("a checkout without its packages answers complete: {answer:?}");
    };
    assert!(
        gaps.iter()
            .any(|g| g.detail == "toy_modules is not installed"),
        "{gaps:?}"
    );
    std::fs::create_dir_all(root.0.join("toy_modules")).unwrap();
    let answer = rig
        .worker
        .definition(&cx(), view, at("a.toy", 0))
        .await
        .unwrap();
    assert_eq!(answer.coverage, Coverage::Complete);
}

#[tokio::test(flavor = "multi_thread")]
async fn unversioned_diagnostics_are_always_partial_whether_stale_or_silent() {
    let root = TempDir::new("unversioned");
    let texts = [("a.toy", "alpha"), ("b.toy", "beta")];
    files(&root, &texts);
    let a = file_uri(&root.0.join("a.toy"));
    let fake = Fake::new(unscripted);
    let rig = rig(
        &fake,
        Toy {
            diagnostics: Diagnostics::PushUnversioned {
                settle: Duration::from_millis(100),
            },
            ..Toy::per_view()
        },
    );
    let view = open_own(
        &rig,
        &root,
        FakeSnapshot::new(1, &root.0, &texts),
        Some("a.toy"),
    )
    .await;
    let server = fake.session(0);
    server.wait_method("textDocument/didOpen");
    // Published after the document opened, but nothing ties it to this text.
    server.notify(
        "textDocument/publishDiagnostics",
        json!({"uri": a,
        "diagnostics": [{"range": range(0, 0, 0, 1), "message": "maybe stale"}]}),
    );
    tokio::time::sleep(Duration::from_millis(20)).await;
    let report = rig
        .worker
        .diagnostics(&cx(), view, DiagnosticScope::File(wp("a.toy")), all())
        .await
        .unwrap();
    assert_ne!(report.coverage, Coverage::Complete);
    assert_eq!(report.value.diagnostics.items[0].message, "maybe stale");
    // Silence is not a clean file.
    let started = Instant::now();
    let report = rig
        .worker
        .diagnostics(&cx(), view, DiagnosticScope::File(wp("b.toy")), all())
        .await
        .unwrap();
    assert!(
        started.elapsed() >= Duration::from_millis(100),
        "the worker waits out the settling time"
    );
    assert_ne!(report.coverage, Coverage::Complete);
    assert!(report.value.diagnostics.items.is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn locations_decode_every_uri_form_and_external_unreadable_and_stale_files_are_reported() {
    let root = TempDir::new("locations");
    let outside = TempDir::new("outside");
    let text = "café x\n";
    files(
        &root,
        &[
            ("a.toy", text),
            ("c.toy", "changed on disk"),
            ("unindexed.toy", "not indexed\n"),
        ],
    );
    outside.write("ext.toy", "external\n");
    let (inside, ext, c) = (
        root.0.join("a.toy"),
        outside.0.join("ext.toy"),
        root.0.join("c.toy"),
    );
    let missing = root.0.join("missing.toy");
    let unindexed = root.0.join("unindexed.toy");
    let ext_path = ext.clone();
    let fake = Fake::new(move |_, method, _| match method {
        "textDocument/definition" => Reply::Result(json!([
            {"targetUri": odd_uri(&inside), "targetRange": range(0, 0, 0, 6), "targetSelectionRange": range(0, 3, 0, 4)},
            {"uri": file_uri(&ext), "range": range(0, 0, 0, 8)},
            {"uri": "untitled:scratch", "range": range(0, 0, 0, 1)},
            {"uri": file_uri(&missing), "range": range(0, 0, 0, 1)},
            {"uri": file_uri(&c), "range": range(0, 0, 0, 1)},
            {"uri": file_uri(&unindexed), "range": range(0, 4, 0, 11)},
        ])),
        _ => Reply::Error(-32601, "unscripted".into()),
    });
    let rig = rig(&fake, Toy::per_view());
    let mut snapshot = FakeSnapshot::new(1, &root.0, &[("a.toy", text), ("c.toy", "old")]);
    snapshot.superseded.insert(wp("c.toy"));
    let view = open_own(&rig, &root, snapshot, Some("a.toy")).await;
    let answer = rig
        .worker
        .definition(&cx(), view, at("a.toy", 0))
        .await
        .unwrap();
    let e = text.find('é').unwrap() as u32;
    assert_eq!(answer.value.len(), 3, "{:?}", answer.value);
    assert_eq!(answer.value[0].file, ResolvedFile::Workspace(wp("a.toy")));
    assert_eq!(answer.value[0].range, ByteRange::new(e, e + 2).unwrap());
    // A file the revision does not hold is read from disk, and said to be.
    assert_eq!(
        answer.value[1].file,
        ResolvedFile::Workspace(wp("unindexed.toy"))
    );
    assert_eq!(answer.value[1].range, ByteRange::new(4, 11).unwrap());
    assert_eq!(
        answer.value[2].file,
        ResolvedFile::External(ext_path.clone())
    );
    assert_eq!(answer.value[2].range, ByteRange::new(0, 8).unwrap());
    let Coverage::Partial(gaps) = &answer.coverage else {
        panic!("complete")
    };
    assert!(gaps.iter().any(|g| g.detail.contains("untitled:scratch")));
    assert!(
        gaps.iter()
            .any(|g| g.path == Some(wp("c.toy")) && g.detail.contains("changed on disk"))
    );
    assert!(
        gaps.iter().any(|g| g.path == Some(wp("unindexed.toy"))
            && g.detail.contains("not in the view's revision")),
        "{gaps:?}"
    );
    // One that cannot be read at all is a gap, never silently dropped.
    assert!(
        gaps.iter()
            .any(|g| g.path == Some(wp("missing.toy")) && g.reason == GapReason::FileUnreadable),
        "{gaps:?}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn an_own_checkout_view_sends_watched_file_events_for_the_registered_patterns() {
    let root = TempDir::new("watched");
    let first_files = [("notes.md", "n"), ("x.toy", "x1"), ("z.toy", "z")];
    files(&root, &first_files);
    let fake = Fake::new(unscripted);
    let rig = rig(&fake, Toy::per_view());
    let view = open_own(
        &rig,
        &root,
        FakeSnapshot::new(1, &root.0, &first_files),
        None,
    )
    .await;
    let server = fake.session(0);
    server.wait_method("textDocument/didOpen");
    let x = file_uri(&root.0.join("x.toy"));
    assert_eq!(
        server.docs()[&x].1,
        "x1",
        "the first file the server takes is opened"
    );
    let registration = json!({"registrations": [{"id": "w", "method": "workspace/didChangeWatchedFiles",
        "registerOptions": {"watchers": [{"globPattern": "**/*.toy"}]}}]});
    server.ask("client/registerCapability", registration);

    let second = FakeSnapshot::new(
        2,
        &root.0,
        &[("notes.md", "n2"), ("x.toy", "x2"), ("y.toy", "y")],
    );
    let delta = RevisionDelta {
        from: first_revision(),
        to: second.revision(),
        changes: vec![
            FileChange::Upsert(second_entry(&second, "notes.md")),
            FileChange::Upsert(second_entry(&second, "x.toy")),
            FileChange::Upsert(second_entry(&second, "y.toy")),
            FileChange::Remove(wp("z.toy")),
        ],
    };
    rig.worker
        .sync_view(&cx(), view, delta, Arc::new(second))
        .await
        .unwrap();
    let event = server.wait_method("workspace/didChangeWatchedFiles");
    assert_eq!(
        event["params"]["changes"],
        json!([
            {"uri": x, "type": 2},
            {"uri": file_uri(&root.0.join("y.toy")), "type": 1},
            {"uri": file_uri(&root.0.join("z.toy")), "type": 3},
        ])
    );
    assert_eq!(
        server.docs()[&x].1,
        "x2",
        "the open document follows the revision"
    );
}

/// A server that holds only what it is shown gets every file the plugin names, up to the
/// limit, kept in step with the revisions; a search past the limit says what it left out.
#[tokio::test(flavor = "multi_thread")]
async fn a_view_opening_every_file_follows_its_revisions_and_past_the_limit_searches_are_partial_and_renames_refused()
 {
    let root = TempDir::new("every");
    let first_files = [
        ("a.toy", "a1"),
        ("b.toy", "b1"),
        ("c.toy", "c1"),
        ("notes.md", "n"),
    ];
    files(&root, &first_files);
    let target = root.0.join("b.toy");
    let fake = Fake::new(move |_, method, _| {
        let at = json!({"uri": file_uri(&target), "range": range(0, 0, 0, 1)});
        let item = json!({"name": "b", "kind": 12, "uri": file_uri(&target),
            "range": range(0, 0, 0, 1), "selectionRange": range(0, 0, 0, 1)});
        match method {
            "textDocument/references" | "textDocument/implementation" => Reply::Result(json!([at])),
            "textDocument/prepareCallHierarchy" => Reply::Result(json!([item])),
            "callHierarchy/incomingCalls" | "callHierarchy/outgoingCalls" => {
                Reply::Result(json!([]))
            }
            "textDocument/rename" => Reply::Result(json!({"changes": {
                file_uri(&target): [{"range": range(0, 0, 0, 1), "newText": "fresh"}],
            }})),
            _ => Reply::Error(-32601, "unscripted".into()),
        }
    });
    *fake.initialize.lock().unwrap() = json!({"capabilities": {
        "implementationProvider": true, "callHierarchyProvider": true}});
    let rig = rig(
        &fake,
        Toy {
            open_every: Some(crosscut_lsp::OpenEvery {
                extensions: vec![".TOY".into()],
                limit: 2,
                advice: "toy advice".into(),
            }),
            ..Toy::per_view()
        },
    );
    let view = open_own(
        &rig,
        &root,
        FakeSnapshot::new(1, &root.0, &first_files),
        None,
    )
    .await;
    let server = fake.session(0);
    let uri = |path: &str| file_uri(&root.0.join(path));
    let references = || async {
        rig.worker
            .references(&cx(), view, at("b.toy", 0), false, all())
            .await
            .unwrap()
    };
    let shown = |server: &FakeSession| {
        server
            .docs()
            .into_iter()
            .map(|(uri, (_, text))| (uri, text))
            .collect::<Vec<_>>()
    };
    let answer = references().await;
    assert_eq!(
        shown(&server),
        [(uri("a.toy"), "a1".into()), (uri("b.toy"), "b1".into())],
        "the first two named files in path order, matched without case; never notes.md"
    );
    match &answer.coverage {
        Coverage::Partial(gaps) => {
            assert_eq!(gaps.len(), 1, "{gaps:?}");
            assert_eq!(gaps[0].reason, GapReason::LimitReached);
            assert!(gaps[0].detail.contains("first 2 of its 3"), "{gaps:?}");
        }
        Coverage::Complete => panic!("a search past the limit is complete"),
    }
    let implementations = rig
        .worker
        .implementations(&cx(), view, at("b.toy", 0), all())
        .await
        .unwrap();
    assert_eq!(
        partial_reasons(&implementations.coverage),
        [GapReason::LimitReached]
    );
    let worker = &rig.worker;
    let calls = |direction| async move {
        worker
            .call_hierarchy(&cx(), view, at("b.toy", 0), direction, all())
            .await
            .unwrap()
            .coverage
    };
    assert_eq!(
        partial_reasons(&calls(CallDirection::Incoming).await),
        [GapReason::LimitReached]
    );
    assert_eq!(
        calls(CallDirection::Outgoing).await,
        Coverage::Complete,
        "a function's own calls are in its file"
    );
    // A rename would change the files shown and leave the rest on the old name.
    match rig
        .worker
        .prepare_rename(&cx(), view, at("b.toy", 0), "fresh".into())
        .await
    {
        Err(DomainError::Unavailable { operation, reason }) => {
            assert_eq!(operation, Operation::PrepareRename);
            assert!(
                reason.contains("3 files") && reason.contains("toy advice"),
                "{reason}"
            );
        }
        other => panic!(
            "a rename past the limit was planned: {:?}",
            other.map(|_| ())
        ),
    }

    // a.toy deleted, b.toy edited, d.toy added: c.toy takes a.toy's place.
    let second_files = [("b.toy", "b2"), ("c.toy", "c1"), ("d.toy", "d1")];
    let second = FakeSnapshot::new(2, &root.0, &second_files);
    let delta = RevisionDelta {
        from: first_revision(),
        to: second.revision(),
        changes: vec![
            FileChange::Remove(wp("a.toy")),
            FileChange::Upsert(second_entry(&second, "b.toy")),
            FileChange::Upsert(second_entry(&second, "d.toy")),
        ],
    };
    rig.worker
        .sync_view(&cx(), view, delta, Arc::new(second))
        .await
        .unwrap();
    let answer = references().await;
    assert_eq!(
        shown(&server),
        [(uri("b.toy"), "b2".into()), (uri("c.toy"), "c1".into())]
    );
    assert_eq!(partial_reasons(&answer.coverage), [GapReason::LimitReached]);

    // a.toy added back before the last kept file takes c.toy's place; d.toy deleted.
    let third_files = [("a.toy", "a3"), ("b.toy", "b2"), ("c.toy", "c1")];
    let third = FakeSnapshot::new(3, &root.0, &third_files);
    let delta = RevisionDelta {
        from: answer.revision,
        to: third.revision(),
        changes: vec![
            FileChange::Upsert(second_entry(&third, "a.toy")),
            FileChange::Remove(wp("d.toy")),
        ],
    };
    rig.worker
        .sync_view(&cx(), view, delta, Arc::new(third))
        .await
        .unwrap();
    let answer = references().await;
    assert_eq!(
        shown(&server),
        [(uri("a.toy"), "a3".into()), (uri("b.toy"), "b2".into())]
    );
    assert_eq!(partial_reasons(&answer.coverage), [GapReason::LimitReached]);

    // c.toy deleted: within the limit, the search is complete and a rename is planned.
    let fourth = FakeSnapshot::new(4, &root.0, &[("a.toy", "a3"), ("b.toy", "b2")]);
    let delta = RevisionDelta {
        from: answer.revision,
        to: fourth.revision(),
        changes: vec![FileChange::Remove(wp("c.toy"))],
    };
    rig.worker
        .sync_view(&cx(), view, delta, Arc::new(fourth))
        .await
        .unwrap();
    let answer = references().await;
    assert_eq!(answer.coverage, Coverage::Complete);
    assert_eq!(answer.value.items.len(), 1);
    let renamed = rig
        .worker
        .prepare_rename(&cx(), view, at("b.toy", 0), "fresh".into())
        .await
        .expect("within the limit a rename is planned");
    assert_eq!(renamed.coverage, Coverage::Complete);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_server_that_exits_stops_the_worker_with_its_exit_code_and_stderr() {
    let root = TempDir::new("crash");
    files(&root, &[("a.toy", "a")]);
    let fake = Fake::new(unscripted);
    let rig = rig(&fake, Toy::per_view());
    let view = open_own(
        &rig,
        &root,
        FakeSnapshot::new(1, &root.0, &[("a.toy", "a")]),
        None,
    )
    .await;
    fake.process(0).write_stderr("fatal: out of toys\n");
    tokio::time::sleep(Duration::from_millis(50)).await;
    fake.process(0).exit(3);
    let reason = tokio::time::timeout(WAIT, rig.worker.stopped())
        .await
        .expect("stopped");
    assert!(reason.contains("exit code 3"), "{reason}");
    assert!(reason.contains("out of toys"), "{reason}");
    assert!(matches!(
        rig.worker.readiness(view),
        Readiness::Failed { .. }
    ));
    let refused = rig
        .worker
        .open_view(
            &cx(),
            spec(&root.0, None, false),
            Arc::new(FakeSnapshot::new(1, &root.0, &[])),
            ViewSource::Own(quiet()),
        )
        .await;
    assert!(refused.is_err());
}

/// A position the server refuses is the caller's mistake. A failure inside the server is not,
/// and as the server answered it, it is not reported as stopped.
#[tokio::test(flavor = "multi_thread")]
async fn a_refused_position_is_invalid_argument_and_a_server_error_is_not_a_stop() {
    let root = TempDir::new("refused");
    files(&root, &[("a.toy", "a")]);
    let fake = Fake::new(|_, method, _| match method {
        "textDocument/definition" => Reply::Error(0, "no identifier found".into()),
        "textDocument/references" => Reply::Error(-32603, "panic".into()),
        _ => Reply::Error(-32601, "unscripted".into()),
    });
    let rig = rig(&fake, Toy::per_view());
    let view = open_own(
        &rig,
        &root,
        FakeSnapshot::new(1, &root.0, &[("a.toy", "a")]),
        None,
    )
    .await;
    match rig.worker.definition(&cx(), view, at("a.toy", 0)).await {
        Err(DomainError::InvalidArgument(why)) => assert_eq!(why, "no identifier found"),
        other => panic!("{:?}", other.map(|_| ())),
    }
    match rig
        .worker
        .references(&cx(), view, at("a.toy", 0), true, all())
        .await
    {
        Err(DomainError::Unavailable { reason, .. }) => {
            assert_eq!(reason, "the server answered -32603: panic")
        }
        other => panic!("{:?}", other.map(|_| ())),
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_rename_becomes_file_operations_bound_to_the_revisions_content() {
    let root = TempDir::new("rename");
    let a_text = "let old = old;";
    files(&root, &[("a.toy", a_text), ("b.toy", "old")]);
    let (a, b) = (root.0.join("a.toy"), root.0.join("b.toy"));
    let outside = TempDir::new("outside").0.join("sdk.toy");
    let fake = Fake::new(
        move |_, method, params| match (method, params["newName"].as_str()) {
            ("textDocument/rename", Some("fresh")) => Reply::Result(json!({"changes": {
                file_uri(&a): [
                    {"range": range(0, 10, 0, 13), "newText": "fresh"},
                    {"range": range(0, 4, 0, 7), "newText": "fresh"},
                ],
            }})),
            ("textDocument/rename", Some("moved")) => Reply::Result(json!({"documentChanges": [
                {"textDocument": {"uri": file_uri(&b), "version": null}, "edits": [{"range": range(0, 0, 0, 3), "newText": "moved"}]},
                {"kind": "rename", "oldUri": file_uri(&b), "newUri": file_uri(&b.with_file_name("c.toy"))},
            ]})),
            ("textDocument/rename", Some("not a name")) => {
                Reply::Error(0, "invalid identifier to rename".into())
            }
            ("textDocument/rename", Some("invalid")) => Reply::Error(-32602, "no".into()),
            ("textDocument/rename", Some("crash")) => Reply::Error(-32603, "panic".into()),
            ("textDocument/rename", _) => Reply::Result(json!({"changes": {
                file_uri(&outside): [{"range": range(0, 0, 0, 1), "newText": "x"}],
            }})),
            _ => Reply::Error(-32601, "unscripted".into()),
        },
    );
    let rig = rig(&fake, Toy::per_view());
    let view = open_own(
        &rig,
        &root,
        FakeSnapshot::new(1, &root.0, &[("a.toy", a_text), ("b.toy", "old")]),
        None,
    )
    .await;
    let preview = rig
        .worker
        .prepare_rename(&cx(), view, at("a.toy", 4), "fresh".into())
        .await
        .unwrap();
    assert_eq!(
        preview.value.operations,
        vec![FileOperation::Modify {
            path: wp("a.toy"),
            expected: content(a_text.as_bytes()),
            edits: vec![
                TextEdit {
                    range: ByteRange::new(4, 7).unwrap(),
                    new_text: "fresh".into()
                },
                TextEdit {
                    range: ByteRange::new(10, 13).unwrap(),
                    new_text: "fresh".into()
                },
            ],
        }]
    );
    let preview = rig
        .worker
        .prepare_rename(&cx(), view, at("a.toy", 4), "moved".into())
        .await
        .unwrap();
    assert_eq!(
        preview.value.operations,
        vec![
            FileOperation::Modify {
                path: wp("b.toy"),
                expected: content(b"old"),
                edits: vec![TextEdit {
                    range: ByteRange::new(0, 3).unwrap(),
                    new_text: "moved".into()
                }],
            },
            FileOperation::Rename {
                from: wp("b.toy"),
                to: wp("c.toy"),
                expected: content(b"old")
            },
        ]
    );
    let refused = rig
        .worker
        .prepare_rename(&cx(), view, at("a.toy", 4), "elsewhere".into())
        .await;
    assert!(
        matches!(refused, Err(DomainError::InvalidArgument(_))),
        "{refused:?}"
    );
    // A server refusing the name is the caller's argument, whatever code it refuses with; a
    // failure inside the server is not.
    for name in ["not a name", "invalid"] {
        let refused = rig
            .worker
            .prepare_rename(&cx(), view, at("a.toy", 4), name.into())
            .await;
        assert!(
            matches!(refused, Err(DomainError::InvalidArgument(_))),
            "{name}: {refused:?}"
        );
    }
    let failed = rig
        .worker
        .prepare_rename(&cx(), view, at("a.toy", 4), "crash".into())
        .await;
    assert!(
        matches!(
            failed,
            Err(DomainError::Unavailable {
                operation: Operation::PrepareRename,
                ..
            })
        ),
        "{failed:?}"
    );
}

/// A server that renames to any name is guarded by its plugin's check, asked once the worker
/// knows whether the rename moves a file and before the rename is sent: a refused name is
/// `invalid_argument` and never reaches the server, and a file's new name is checked as one.
#[tokio::test(flavor = "multi_thread")]
async fn a_new_name_the_plugin_refuses_is_invalid_argument_and_never_sent() {
    let root = TempDir::new("names");
    let text = "import m";
    files(&root, &[("a.toy", text), ("m.toy", "x")]);
    let (a, m) = (root.0.join("a.toy"), root.0.join("m.toy"));
    let renamed = Arc::new(std::sync::Mutex::new(Vec::new()));
    let seen = renamed.clone();
    let (from, dir) = (m.clone(), root.0.clone());
    let fake = Fake::new(move |_, method, params| match method {
        "toy/moves" => match params["position"]["character"].as_u64() {
            Some(7) => {
                Reply::Result(json!({"from": from.to_string_lossy(), "to": dir.to_string_lossy()}))
            }
            _ => Reply::Result(Value::Null),
        },
        "textDocument/rename" => {
            seen.lock().unwrap().push(params["newName"].clone());
            Reply::Result(json!({"changes": {
                file_uri(&a): [{"range": range(0, 7, 0, 8), "newText": params["newName"]}],
            }}))
        }
        _ => Reply::Error(-32601, "unscripted".into()),
    });
    let rig = rig(
        &fake,
        Toy {
            asks_moves: true,
            checks_names: true,
            ..Toy::per_view()
        },
    );
    let view = open_own(
        &rig,
        &root,
        FakeSnapshot::new(1, &root.0, &[("a.toy", text), ("m.toy", "x")]),
        None,
    )
    .await;
    for (offset, name) in [(0, "n o"), (0, "n.toy"), (7, "lib/n")] {
        let refused = rig
            .worker
            .prepare_rename(&cx(), view, at("a.toy", offset), name.into())
            .await;
        assert!(
            matches!(&refused, Err(DomainError::InvalidArgument(why)) if why.contains(name)),
            "{name}: {refused:?}"
        );
    }
    let moved = rig
        .worker
        .prepare_rename(&cx(), view, at("a.toy", 7), "n.toy".into())
        .await
        .unwrap();
    assert_eq!(moved.value.operations.len(), 2, "{moved:?}");
    assert_eq!(
        *renamed.lock().unwrap(),
        [json!("n.toy")],
        "only the accepted name is sent"
    );
}

/// A server whose rename answer leaves out the file it moves (ADR 0007 §2): the plugin's
/// request names the move, asked at the rename's position, and the operations carry it
/// beside the text edits. A rename that moves nothing has the text edits alone.
#[tokio::test(flavor = "multi_thread")]
async fn a_file_a_rename_moves_that_the_answer_leaves_out_joins_its_operations() {
    let root = TempDir::new("moves");
    let text = "import m";
    files(&root, &[("a.toy", text), ("m.toy", "x")]);
    let (a, m) = (root.0.join("a.toy"), root.0.join("m.toy"));
    let asked = Arc::new(std::sync::Mutex::new(Vec::new()));
    let seen = asked.clone();
    let (from, dir) = (m.clone(), root.0.clone());
    let fake = Fake::new(move |_, method, params| match method {
        "toy/moves" => {
            seen.lock().unwrap().push(params["position"].clone());
            match params["position"]["character"].as_u64() {
                Some(7) => Reply::Result(
                    json!({"from": from.to_string_lossy(), "to": dir.to_string_lossy()}),
                ),
                _ => Reply::Result(Value::Null),
            }
        }
        "textDocument/rename" => Reply::Result(json!({"changes": {
            file_uri(&a): [{"range": range(0, 7, 0, 8), "newText": params["newName"]}],
        }})),
        _ => Reply::Error(-32601, "unscripted".into()),
    });
    let rig = rig(
        &fake,
        Toy {
            asks_moves: true,
            ..Toy::per_view()
        },
    );
    let view = open_own(
        &rig,
        &root,
        FakeSnapshot::new(1, &root.0, &[("a.toy", text), ("m.toy", "x")]),
        None,
    )
    .await;
    let modify = |new_text: &str| FileOperation::Modify {
        path: wp("a.toy"),
        expected: content(text.as_bytes()),
        edits: vec![TextEdit {
            range: ByteRange::new(7, 8).unwrap(),
            new_text: new_text.into(),
        }],
    };
    let preview = rig
        .worker
        .prepare_rename(&cx(), view, at("a.toy", 7), "n.toy".into())
        .await
        .unwrap();
    assert_eq!(
        preview.value.operations,
        vec![
            modify("n.toy"),
            FileOperation::Rename {
                from: wp("m.toy"),
                to: wp("n.toy"),
                expected: content(b"x"),
            },
        ]
    );
    let preview = rig
        .worker
        .prepare_rename(&cx(), view, at("a.toy", 0), "n".into())
        .await
        .unwrap();
    assert_eq!(preview.value.operations, vec![modify("n")]);
    assert_eq!(
        *asked.lock().unwrap(),
        [
            json!({"line": 0, "character": 7}),
            json!({"line": 0, "character": 0})
        ]
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn reference_pages_continue_only_with_a_cursor_from_the_same_call_and_revision() {
    let root = TempDir::new("pages");
    let text = "a\nb\nc\n";
    files(&root, &[("a.toy", text)]);
    let target = root.0.join("a.toy");
    let fake = Fake::new(move |_, method, _| match method {
        "textDocument/references" => Reply::Result(json!([
            {"uri": file_uri(&target), "range": range(2, 0, 2, 1)},
            {"uri": file_uri(&target), "range": range(0, 0, 0, 1)},
            {"uri": file_uri(&target), "range": range(1, 0, 1, 1)},
        ])),
        _ => Reply::Error(-32601, "unscripted".into()),
    });
    let rig = rig(&fake, Toy::per_view());
    let view = open_own(
        &rig,
        &root,
        FakeSnapshot::new(1, &root.0, &[("a.toy", text)]),
        None,
    )
    .await;
    let first = rig
        .worker
        .references(
            &cx(),
            view,
            at("a.toy", 0),
            true,
            PageRequest {
                limit: 2,
                after: None,
            },
        )
        .await
        .unwrap()
        .value;
    let starts: Vec<u32> = first.items.iter().map(|l| l.range.start).collect();
    assert_eq!(starts, vec![0, 2]);
    let cursor = first.next.clone().expect("a second page");
    let second = rig
        .worker
        .references(
            &cx(),
            view,
            at("a.toy", 0),
            true,
            PageRequest {
                limit: 2,
                after: Some(cursor.clone()),
            },
        )
        .await
        .unwrap()
        .value;
    assert_eq!(
        second
            .items
            .iter()
            .map(|l| l.range.start)
            .collect::<Vec<_>>(),
        vec![4]
    );
    assert!(second.next.is_none());
    let server = fake.session(0);
    let asked = server
        .methods()
        .iter()
        .filter(|m| *m == "textDocument/references")
        .count();
    assert_eq!(asked, 1, "both pages come from one call to the server");

    let other_call = rig
        .worker
        .references(
            &cx(),
            view,
            at("a.toy", 2),
            true,
            PageRequest {
                limit: 2,
                after: Some(cursor.clone()),
            },
        )
        .await;
    assert!(
        matches!(other_call, Err(DomainError::InvalidArgument(_))),
        "{other_call:?}"
    );
    let old = Cursor {
        revision: WorkspaceRevision {
            workspace_id: WorkspaceId(1),
            sequence: 9,
        },
        token: cursor.token,
    };
    let expired = rig
        .worker
        .references(
            &cx(),
            view,
            at("a.toy", 0),
            true,
            PageRequest {
                limit: 2,
                after: Some(old),
            },
        )
        .await;
    assert!(
        matches!(expired, Err(DomainError::RevisionExpired { .. })),
        "{expired:?}"
    );
}

fn count(messages: &[Value], method: &str) -> usize {
    messages.iter().filter(|m| m["method"] == method).count()
}

#[tokio::test(flavor = "multi_thread")]
async fn identical_requests_share_one_server_call_and_requests_on_a_file_share_one_document() {
    let root = TempDir::new("shared");
    let texts = [("a.toy", "anchor"), ("b.toy", "one two")];
    files(&root, &texts);
    let b = root.0.join("b.toy");
    let target = b.clone();
    let fake = Fake::new(move |_, method, _| match method {
        "textDocument/definition" => Reply::After(
            Duration::from_millis(200),
            json!([{"uri": file_uri(&target), "range": range(0, 0, 0, 3)}]),
        ),
        _ => Reply::Error(-32601, "unscripted".into()),
    });
    let rig = rig(&fake, Toy::per_view());
    let view = open_own(
        &rig,
        &root,
        FakeSnapshot::new(1, &root.0, &texts),
        Some("a.toy"),
    )
    .await;
    let server = fake.session(0);
    server.wait_method("textDocument/didOpen");
    let mark = server.received().len();

    // Four identical requests and one at another offset, all in a file not open.
    let contexts = [cx(), cx(), cx(), cx(), cx()];
    let (r1, r2, r3, r4, r5) = tokio::join!(
        rig.worker.definition(&contexts[0], view, at("b.toy", 0)),
        rig.worker.definition(&contexts[1], view, at("b.toy", 0)),
        rig.worker.definition(&contexts[2], view, at("b.toy", 0)),
        rig.worker.definition(&contexts[3], view, at("b.toy", 0)),
        rig.worker.definition(&contexts[4], view, at("b.toy", 4)),
    );
    for answer in [r1, r2, r3, r4, r5] {
        let answer = answer.unwrap();
        assert_eq!(answer.coverage, Coverage::Complete);
        assert_eq!(answer.value[0].range, ByteRange::new(0, 3).unwrap());
    }
    let b_uri = file_uri(&b);
    server.wait_for(mark, |m| {
        m["method"] == "textDocument/didClose" && m["params"]["textDocument"]["uri"] == b_uri
    });
    tokio::time::sleep(Duration::from_millis(50)).await;
    let after = server.received().split_off(mark);
    assert_eq!(
        count(&after, "textDocument/definition"),
        2,
        "identical requests share one call"
    );
    assert_eq!(
        count(&after, "textDocument/didOpen"),
        1,
        "one document for every request in the file"
    );
    assert_eq!(count(&after, "textDocument/didClose"), 1);
    assert!(!server.docs().contains_key(&b_uri));

    // A later identical request on the same revision is answered without the server.
    let mark = server.received().len();
    rig.worker
        .definition(&cx(), view, at("b.toy", 0))
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(server.received().len(), mark);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_sync_that_cannot_read_its_revision_changes_nothing_and_can_be_retried() {
    let checkout = FakeCheckout::new(&[("a.toy", "base a"), ("b.toy", "base b")]);
    let fake = Fake::new(unscripted);
    let rig = rig(&fake, Toy::daemon());
    let root = TempDir::new("failing");
    let first = FakeSnapshot::new(1, &root.0, &[("a.toy", "view a"), ("b.toy", "base b")])
        .on_base(&["a.toy"], &[]);
    let view = rig
        .worker
        .open_view(
            &cx(),
            spec(&root.0, None, true),
            Arc::new(first),
            ViewSource::Base(checkout.clone()),
        )
        .await
        .unwrap();
    let server = fake.session(0);
    server.wait_method("textDocument/didOpen");
    let uri = |p: &str| file_uri(&checkout.dir.0.join(p));
    let next = || {
        FakeSnapshot::new(2, &root.0, &[("a.toy", "view a2"), ("b.toy", "view b")])
            .on_base(&["a.toy", "b.toy"], &[])
    };
    let delta = |snapshot: &FakeSnapshot| RevisionDelta {
        from: first_revision(),
        to: snapshot.revision(),
        changes: vec![
            FileChange::Upsert(second_entry(snapshot, "a.toy")),
            FileChange::Upsert(second_entry(snapshot, "b.toy")),
        ],
    };

    // b.toy cannot be read, after a.toy could.
    let mut broken = next();
    broken.failing.insert(wp("b.toy"));
    let mark = server.received().len();
    let refused = rig
        .worker
        .sync_view(&cx(), view, delta(&broken), Arc::new(broken))
        .await;
    assert!(matches!(refused, Err(DomainError::Io(_))), "{refused:?}");
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(
        server.received().len(),
        mark,
        "the server was shown nothing"
    );
    assert_eq!(server.docs()[&uri("a.toy")].1, "view a");

    // The same delta applies once the revision can be read.
    let good = next();
    rig.worker
        .sync_view(&cx(), view, delta(&good), Arc::new(good))
        .await
        .unwrap();
    server.wait_for(mark, |m| {
        m["method"] == "textDocument/didOpen" && m["params"]["textDocument"]["uri"] == uri("b.toy")
    });
    let docs = server.docs();
    assert_eq!(docs[&uri("a.toy")].1, "view a2");
    assert_eq!(docs[&uri("b.toy")].1, "view b");
}

#[tokio::test(flavor = "multi_thread")]
async fn an_overlay_file_the_server_cannot_be_shown_stays_a_gap_after_later_syncs() {
    let checkout = FakeCheckout::new(&[("a.toy", "base a"), ("bin.toy", "base bin")]);
    let fake = Fake::new(|_, method, _| match method {
        "textDocument/definition" => Reply::Result(json!([])),
        _ => Reply::Error(-32601, "unscripted".into()),
    });
    let rig = rig(&fake, Toy::daemon());
    let root = TempDir::new("unsent");
    let revision = |sequence: u64, a: &str| {
        let mut snapshot = FakeSnapshot::new(sequence, &root.0, &[("a.toy", a)]);
        snapshot.files.insert(wp("bin.toy"), vec![0xff, 0xfe, 0x00]);
        snapshot.on_base(&["a.toy", "bin.toy"], &[])
    };
    let view = rig
        .worker
        .open_view(
            &cx(),
            spec(&root.0, None, true),
            Arc::new(revision(1, "view a")),
            ViewSource::Base(checkout.clone()),
        )
        .await
        .unwrap();
    let unsent = |coverage: &Coverage| match coverage {
        Coverage::Partial(gaps) => gaps
            .iter()
            .any(|g| g.path == Some(wp("bin.toy")) && g.reason == GapReason::FileUnreadable),
        Coverage::Complete => false,
    };
    let answer = rig
        .worker
        .definition(&cx(), view, at("a.toy", 0))
        .await
        .unwrap();
    assert!(unsent(&answer.coverage), "{:?}", answer.coverage);

    // Revision 2 changes only a.toy; bin.toy is still not shown.
    let second = revision(2, "view a2");
    let delta = RevisionDelta {
        from: first_revision(),
        to: second.revision(),
        changes: vec![FileChange::Upsert(second_entry(&second, "a.toy"))],
    };
    rig.worker
        .sync_view(&cx(), view, delta, Arc::new(second))
        .await
        .unwrap();
    let answer = rig
        .worker
        .definition(&cx(), view, at("a.toy", 0))
        .await
        .unwrap();
    assert_eq!(answer.revision.sequence, 2);
    assert!(unsent(&answer.coverage), "{:?}", answer.coverage);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_definition_and_a_sync_do_not_wait_for_a_diagnostics_request() {
    let root = TempDir::new("unblocked");
    let texts = [("a.toy", "alpha"), ("b.toy", "beta")];
    files(&root, &texts);
    let fake = Fake::new(|_, method, _| match method {
        "textDocument/definition" => Reply::Result(json!([])),
        _ => Reply::Error(-32601, "unscripted".into()),
    });
    let rig = Arc::new(rig(&fake, Toy::per_view()));
    let view = open_own(
        &rig,
        &root,
        FakeSnapshot::new(1, &root.0, &texts),
        Some("a.toy"),
    )
    .await;
    let server = fake.session(0);
    server.wait_method("textDocument/didOpen");

    // Nothing is ever published, so this waits for the diagnostics wait, five seconds.
    let worker = rig.worker.clone();
    let pending = tokio::spawn(async move {
        worker
            .diagnostics(&cx(), view, DiagnosticScope::File(wp("a.toy")), all())
            .await
    });
    tokio::time::sleep(Duration::from_millis(50)).await;
    let started = Instant::now();
    let second = FakeSnapshot::new(2, &root.0, &[("a.toy", "alpha"), ("b.toy", "beta 2")]);
    let delta = RevisionDelta {
        from: first_revision(),
        to: second.revision(),
        changes: vec![FileChange::Upsert(second_entry(&second, "b.toy"))],
    };
    rig.worker
        .sync_view(&cx(), view, delta, Arc::new(second))
        .await
        .unwrap();
    let answer = rig
        .worker
        .definition(&cx(), view, at("a.toy", 0))
        .await
        .unwrap();
    assert_eq!(answer.revision.sequence, 2);
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "took {:?}",
        started.elapsed()
    );
    assert!(!pending.is_finished());
    pending.abort();
}

#[tokio::test(flavor = "multi_thread")]
async fn pushed_diagnostics_after_a_sync_wait_for_a_publication_made_after_it() {
    let root = TempDir::new("republish");
    let texts = [("a.toy", "alpha"), ("b.toy", "beta")];
    files(&root, &texts);
    let a = file_uri(&root.0.join("a.toy"));
    let fake = Fake::new(unscripted);
    let rig = Arc::new(rig(&fake, Toy::per_view()));
    let view = open_own(
        &rig,
        &root,
        FakeSnapshot::new(1, &root.0, &texts),
        Some("a.toy"),
    )
    .await;
    let server = fake.session(0);
    let version =
        server.wait_method("textDocument/didOpen")["params"]["textDocument"]["version"].clone();
    server.notify(
        "textDocument/publishDiagnostics",
        json!({"uri": a, "version": version,
        "diagnostics": [{"range": range(0, 0, 0, 1), "message": "before"}]}),
    );
    let report = rig
        .worker
        .diagnostics(&cx(), view, DiagnosticScope::File(wp("a.toy")), all())
        .await
        .unwrap();
    assert_eq!(report.value.diagnostics.items[0].message, "before");

    // Revision 2 changes b.toy, which a.toy may depend on; a.toy's version is unchanged.
    let second = FakeSnapshot::new(2, &root.0, &[("a.toy", "alpha"), ("b.toy", "beta 2")]);
    let delta = RevisionDelta {
        from: first_revision(),
        to: second.revision(),
        changes: vec![FileChange::Upsert(second_entry(&second, "b.toy"))],
    };
    rig.worker
        .sync_view(&cx(), view, delta, Arc::new(second))
        .await
        .unwrap();
    let worker = rig.worker.clone();
    let pending = tokio::spawn(async move {
        worker
            .diagnostics(&cx(), view, DiagnosticScope::File(wp("a.toy")), all())
            .await
    });
    tokio::time::sleep(Duration::from_millis(150)).await;
    assert!(
        !pending.is_finished(),
        "the publication from before the sync is not this revision's"
    );
    server.notify(
        "textDocument/publishDiagnostics",
        json!({"uri": a, "version": version,
        "diagnostics": [{"range": range(0, 0, 0, 1), "message": "after"}]}),
    );
    let report = pending.await.unwrap().unwrap();
    assert_eq!(report.coverage, Coverage::Complete);
    assert_eq!(report.revision.sequence, 2);
    assert_eq!(report.value.diagnostics.items[0].message, "after");
}

#[tokio::test(flavor = "multi_thread")]
async fn shutdown_ends_every_view_at_once() {
    let fake = Fake::new(unscripted);
    fake.hang.lock().unwrap().insert("shutdown".into());
    let rig = rig(&fake, Toy::daemon());
    let dirs = [TempDir::new("s1"), TempDir::new("s2"), TempDir::new("s3")];
    for dir in &dirs {
        files(dir, &[("x.toy", "x")]);
        open_own(
            &rig,
            dir,
            FakeSnapshot::new(1, &dir.0, &[("x.toy", "x")]),
            None,
        )
        .await;
    }
    // Each server ignores `shutdown`, so each view takes its whole half-second grace.
    let started = Instant::now();
    rig.worker.shutdown().await;
    let took = started.elapsed();
    assert!(took < Duration::from_millis(1200), "took {took:?}");
    for n in 0..3 {
        fake.session(n).wait_method("exit");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn an_abandoned_open_ends_its_process_and_frees_its_place() {
    let root = TempDir::new("abandoned");
    files(&root, &[("a.toy", "a")]);
    let fake = Fake::new(unscripted);
    fake.hang.lock().unwrap().insert("initialize".into());
    let rig = rig(&fake, Toy::per_view());
    let context = cx();
    let open = rig.worker.open_view(
        &context,
        spec(&root.0, None, false),
        Arc::new(FakeSnapshot::new(1, &root.0, &[("a.toy", "a")])),
        ViewSource::Own(quiet()),
    );
    assert!(
        tokio::time::timeout(Duration::from_millis(300), open)
            .await
            .is_err()
    );
    eventually("the abandoned process is ended", || {
        fake.process(0).exit_code().is_some()
    })
    .await;
    // The worker holds one view; the abandoned open no longer counts against it.
    fake.hang.lock().unwrap().clear();
    open_own(
        &rig,
        &root,
        FakeSnapshot::new(1, &root.0, &[("a.toy", "a")]),
        None,
    )
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn an_own_checkout_answer_is_partial_while_the_disk_is_ahead_of_its_revision() {
    let root = TempDir::new("disk");
    let texts = [("a.toy", "call()"), ("b.toy", "fn call")];
    files(&root, &texts);
    let target = root.0.join("b.toy");
    let fake = Fake::new(move |_, method, _| match method {
        "textDocument/definition" => Reply::After(
            Duration::from_millis(200),
            json!([{"uri": file_uri(&target), "range": range(0, 3, 0, 7)}]),
        ),
        _ => Reply::Error(-32601, "unscripted".into()),
    });
    let rig = rig(&fake, Toy::per_view());
    let disk = quiet();
    let view = rig
        .worker
        .open_view(
            &cx(),
            spec(&root.0, Some("a.toy"), false),
            Arc::new(FakeSnapshot::new(1, &root.0, &texts)),
            ViewSource::Own(disk.clone()),
        )
        .await
        .unwrap();
    let changed =
        |coverage: &Coverage| partial_reasons(coverage).contains(&GapReason::CheckoutChanged);
    let answer = rig
        .worker
        .definition(&cx(), view, at("a.toy", 0))
        .await
        .unwrap();
    assert_eq!(answer.coverage, Coverage::Complete);

    // A change the watcher reports while the request runs counts: b.toy, which the answer
    // names, and any file it does not, may now differ from what revision 1 describes.
    let moving = disk.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(50)).await;
        moving.moved_to(2);
    });
    let answer = rig
        .worker
        .definition(&cx(), view, at("a.toy", 1))
        .await
        .unwrap();
    assert_eq!(answer.revision.sequence, 1);
    assert!(changed(&answer.coverage), "{:?}", answer.coverage);
    // A cached result is marked too: the mark belongs to the moment of answering.
    let answer = rig
        .worker
        .definition(&cx(), view, at("a.toy", 0))
        .await
        .unwrap();
    assert!(changed(&answer.coverage), "{:?}", answer.coverage);

    // Once the view is synced to the revision the disk reached, answers are complete again.
    let second = FakeSnapshot::new(2, &root.0, &[("a.toy", "call()"), ("b.toy", "fn call ")]);
    let delta = RevisionDelta {
        from: first_revision(),
        to: second.revision(),
        changes: vec![FileChange::Upsert(second_entry(&second, "b.toy"))],
    };
    rig.worker
        .sync_view(&cx(), view, delta, Arc::new(second))
        .await
        .unwrap();
    let answer = rig
        .worker
        .definition(&cx(), view, at("a.toy", 0))
        .await
        .unwrap();
    assert_eq!(answer.revision.sequence, 2);
    assert_eq!(answer.coverage, Coverage::Complete);
}

#[tokio::test(flavor = "multi_thread")]
async fn an_answer_that_straddles_the_end_of_loading_is_partial_and_not_reused() {
    let root = TempDir::new("straddle");
    files(&root, &[("a.toy", "call()")]);
    let target = root.0.join("a.toy");
    let fake = Fake::new(move |_, method, _| match method {
        "textDocument/definition" => Reply::After(
            Duration::from_millis(300),
            json!([{"uri": file_uri(&target), "range": range(0, 0, 0, 4)}]),
        ),
        _ => Reply::Error(-32601, "unscripted".into()),
    });
    let rig = rig(
        &fake,
        Toy {
            ready: ReadyWhen::Notification("toy/ready".into()),
            ..Toy::per_view()
        },
    );
    let view = open_own(
        &rig,
        &root,
        FakeSnapshot::new(1, &root.0, &[("a.toy", "call()")]),
        None,
    )
    .await;
    let server = fake.session(0);
    assert_eq!(rig.worker.readiness(view), Readiness::Loading);
    // The server finishes loading while it answers.
    let finishing = server.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(100)).await;
        finishing.notify("toy/ready", Value::Null);
    });
    let answer = rig
        .worker
        .definition(&cx(), view, at("a.toy", 0))
        .await
        .unwrap();
    assert_eq!(rig.worker.readiness(view), Readiness::Ready);
    assert!(
        partial_reasons(&answer.coverage).contains(&GapReason::BackendLoading),
        "{:?}",
        answer.coverage
    );
    // The same call is asked again, and answered complete now the server was ready
    // throughout.
    let answer = rig
        .worker
        .definition(&cx(), view, at("a.toy", 0))
        .await
        .unwrap();
    assert_eq!(answer.coverage, Coverage::Complete);
    assert_eq!(
        server
            .methods()
            .iter()
            .filter(|m| *m == "textDocument/definition")
            .count(),
        2
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn concurrent_requests_on_threads_keep_their_file_open_until_each_is_answered() {
    let root = TempDir::new("threads");
    // Large, so each open and change takes long enough on the wire for requests to overlap.
    let big: String = "x".repeat(256 * 1024);
    let texts = [("a.toy", "anchor"), ("b.toy", big.as_str())];
    files(&root, &texts);
    let b = root.0.join("b.toy");
    let target = b.clone();
    let fake = Fake::new(move |_, method, _| match method {
        "textDocument/definition" => {
            Reply::Result(json!([{"uri": file_uri(&target), "range": range(0, 0, 0, 1)}]))
        }
        _ => Reply::Error(-32601, "unscripted".into()),
    });
    let rig = Arc::new(rig(&fake, Toy::per_view()));
    let view = open_own(
        &rig,
        &root,
        FakeSnapshot::new(1, &root.0, &texts),
        Some("a.toy"),
    )
    .await;
    let server = fake.session(0);
    server.wait_method("textDocument/didOpen");
    let mark = server.received().len();
    // Distinct offsets, so no two requests share a result and each holds the document.
    let mut tasks = Vec::new();
    for offset in 0..64u32 {
        let worker = rig.worker.clone();
        tasks.push(tokio::spawn(async move {
            worker.definition(&cx(), view, at("b.toy", offset)).await
        }));
    }
    for task in tasks {
        assert_eq!(task.await.unwrap().unwrap().coverage, Coverage::Complete);
    }
    let b_uri = file_uri(&b);
    eventually("the last holder closes the document", || {
        !server.docs().contains_key(&b_uri)
            && server
                .received()
                .last()
                .is_some_and(|m| m["method"] == "textDocument/didClose")
    })
    .await;
    // Every request reached the server while its file was open, and opens and closes
    // alternate: no second open of an open document, no close of a closed one.
    let mut open = false;
    let mut opens = 0;
    for message in server.received().split_off(mark) {
        let about_b = message["params"]["textDocument"]["uri"] == b_uri;
        match message["method"].as_str() {
            Some("textDocument/didOpen") if about_b => {
                assert!(!open, "opened twice");
                open = true;
                opens += 1;
            }
            Some("textDocument/didClose") if about_b => {
                assert!(open, "closed while closed");
                open = false;
            }
            Some("textDocument/definition") => assert!(open, "asked about a closed file"),
            _ => {}
        }
    }
    assert!(!open);
    assert!(opens >= 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_request_on_a_replaced_revision_never_changes_a_document_a_newer_one_is_using() {
    let root = TempDir::new("stale");
    files(&root, &[("a.toy", "anchor"), ("b.toy", "two")]);
    let b = root.0.join("b.toy");
    let target = b.clone();
    let fake = Fake::new(move |_, method, _| match method {
        "textDocument/definition" => Reply::After(
            Duration::from_millis(300),
            json!([{"uri": file_uri(&target), "range": range(0, 0, 0, 1)}]),
        ),
        _ => Reply::Error(-32601, "unscripted".into()),
    });
    let rig = Arc::new(rig(&fake, Toy::per_view()));
    let (release, gate) = std::sync::mpsc::channel();
    let first = FakeSnapshot::new(1, &root.0, &[("a.toy", "anchor"), ("b.toy", "one")]);
    *first.gate.lock().unwrap() = Some((wp("b.toy"), gate));
    let view = open_own(&rig, &root, first, Some("a.toy")).await;
    let server = fake.session(0);
    server.wait_method("textDocument/didOpen");

    // X starts on revision 1 and is held while reading b.toy.
    let worker = rig.worker.clone();
    let x = tokio::spawn(async move { worker.definition(&cx(), view, at("b.toy", 0)).await });
    tokio::time::sleep(Duration::from_millis(50)).await;
    let second = FakeSnapshot::new(2, &root.0, &[("a.toy", "anchor"), ("b.toy", "two")]);
    let delta = RevisionDelta {
        from: first_revision(),
        to: second.revision(),
        changes: vec![FileChange::Upsert(second_entry(&second, "b.toy"))],
    };
    rig.worker
        .sync_view(&cx(), view, delta, Arc::new(second))
        .await
        .unwrap();
    // Y, on revision 2, opens b.toy with its text and waits for the server.
    let worker = rig.worker.clone();
    let y = tokio::spawn(async move { worker.definition(&cx(), view, at("b.toy", 1)).await });
    let b_uri = file_uri(&b);
    let mark = server.received().len();
    server.wait_for(0, |m| {
        m["method"] == "textDocument/didOpen" && m["params"]["textDocument"]["uri"] == b_uri
    });
    release.send(()).unwrap();

    let (x, y) = (x.await.unwrap().unwrap(), y.await.unwrap().unwrap());
    assert_eq!(y.revision.sequence, 2);
    assert_eq!(y.coverage, Coverage::Complete);
    assert_eq!(
        x.revision.sequence, 2,
        "X computed again on the current revision"
    );
    let changed_back = server.received().split_off(mark).into_iter().any(|m| {
        m["method"] == "textDocument/didChange"
            && m["params"]["textDocument"]["uri"] == b_uri
            && m["params"]["contentChanges"][0]["text"] == "one"
    });
    assert!(
        !changed_back,
        "revision 1's text replaced the document revision 2 is using"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_diagnostics_request_on_a_replaced_revision_retries_at_once() {
    let root = TempDir::new("stale-diagnostics");
    files(&root, &[("a.toy", "anchor"), ("b.toy", "two")]);
    let fake = Fake::new(unscripted);
    let rig = Arc::new(rig(&fake, Toy::per_view()));
    let (release, gate) = std::sync::mpsc::channel();
    let first = FakeSnapshot::new(1, &root.0, &[("a.toy", "anchor"), ("b.toy", "one")]);
    *first.gate.lock().unwrap() = Some((wp("b.toy"), gate));
    let view = open_own(&rig, &root, first, Some("a.toy")).await;
    let server = fake.session(0);
    server.wait_method("textDocument/didOpen");

    // Parked reading b.toy on revision 1 while the view moves to revision 2.
    let worker = rig.worker.clone();
    let pending = tokio::spawn(async move {
        worker
            .diagnostics(&cx(), view, DiagnosticScope::File(wp("b.toy")), all())
            .await
    });
    tokio::time::sleep(Duration::from_millis(50)).await;
    let second = FakeSnapshot::new(2, &root.0, &[("a.toy", "anchor"), ("b.toy", "two")]);
    let delta = RevisionDelta {
        from: first_revision(),
        to: second.revision(),
        changes: vec![FileChange::Upsert(second_entry(&second, "b.toy"))],
    };
    rig.worker
        .sync_view(&cx(), view, delta, Arc::new(second))
        .await
        .unwrap();
    let started = Instant::now();
    release.send(()).unwrap();

    // The retry opens b.toy with revision 2's text, not after the five-second wait.
    let b_uri = file_uri(&root.0.join("b.toy"));
    let opened = server.wait_for(0, |m| {
        m["method"] == "textDocument/didOpen" && m["params"]["textDocument"]["uri"] == b_uri
    });
    assert_eq!(opened["params"]["textDocument"]["text"], "two");
    server.notify(
        "textDocument/publishDiagnostics",
        json!({"uri": b_uri, "version": opened["params"]["textDocument"]["version"],
        "diagnostics": []}),
    );
    let report = pending.await.unwrap().unwrap();
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "took {:?}",
        started.elapsed()
    );
    assert_eq!(report.revision.sequence, 2);
    assert_eq!(report.coverage, Coverage::Complete);
}

fn table(entries: &[(&str, SettingValue)]) -> SettingValue {
    SettingValue::Table(
        entries
            .iter()
            .map(|(key, value)| ((*key).to_owned(), value.clone()))
            .collect(),
    )
}

fn text(value: &str) -> SettingValue {
    SettingValue::String(value.into())
}

/// A view's `server` block of `crosscut.toml` (ADR 0004 §2) reaches the process it starts
/// and its own configuration answers.
#[tokio::test(flavor = "multi_thread")]
async fn a_views_server_block_reaches_its_process_and_its_configuration_answers() {
    let root = TempDir::new("view");
    files(&root, &[("a.toy", "a")]);
    let fake = Fake::new(unscripted);
    let rig = rig(&fake, Toy::per_view());
    let mut spec = spec(&root.0, None, false);
    spec.settings = table(&[(
        "server",
        table(&[
            (
                "args",
                SettingValue::Array(vec![text("--verbose"), text("2")]),
            ),
            (
                "environment",
                // Windows compares variable names without regard to case.
                table(&[("toy_threads", text("4")), ("TOY_MODE", text("strict"))]),
            ),
            (
                "settings",
                table(&[("extra", table(&[("level", SettingValue::Integer(3))]))]),
            ),
            ("unset", SettingValue::Array(vec![text("toy")])),
        ]),
    )]);
    rig.worker
        .open_view(
            &cx(),
            spec,
            Arc::new(FakeSnapshot::new(1, &root.0, &[("a.toy", "a")])),
            ViewSource::Own(quiet()),
        )
        .await
        .expect("the view opens");

    let spawned = fake.spawns.lock().unwrap()[0].clone();
    assert_eq!(
        spawned.args,
        vec![
            "--stdio".to_owned(),
            format!("--root={}", root.0.display()),
            "--verbose".into(),
            "2".into()
        ],
        "the block's arguments follow the plugin's"
    );
    let mut environment = spawned.environment.clone();
    environment.sort();
    assert_eq!(
        environment,
        vec![
            ("TOY_MODE".to_owned(), "strict".to_owned()),
            ("toy_threads".into(), "4".into())
        ],
        "the block's variable replaces the plugin's of the same name and adds its own"
    );

    let server = fake.session(0);
    let items = json!({"items": [{"section": "toy"}, {"section": "extra"}, {"section": "other"}]});
    assert_eq!(
        server.ask("workspace/configuration", items)["result"],
        json!([null, {"level": 3}, null]),
        "unset silences the plugin's answer and settings add one"
    );
}

/// A bundled program is found beside the daemon; one that is not there makes the view
/// unavailable, naming it, and starts nothing.
#[tokio::test(flavor = "multi_thread")]
async fn a_bundled_server_is_started_from_beside_the_daemon_or_reported_missing() {
    let root = TempDir::new("view");
    files(&root, &[("a.toy", "a")]);
    let relative = std::path::PathBuf::from(r"workers\toy\toy-server.exe");
    let toy = Toy {
        program: Program::Bundled(relative.clone()),
        ..Toy::per_view()
    };

    let missing = Fake::new(unscripted);
    let refused = rig(&missing, toy.clone())
        .worker
        .open_view(
            &cx(),
            spec(&root.0, None, false),
            Arc::new(FakeSnapshot::new(1, &root.0, &[("a.toy", "a")])),
            ViewSource::Own(quiet()),
        )
        .await;
    match refused {
        Err(DomainError::Unavailable { reason, .. }) => {
            assert!(reason.contains("toy-server.exe"), "{reason}")
        }
        other => panic!("expected Unavailable, got {other:?}"),
    }
    assert!(missing.spawns.lock().unwrap().is_empty());

    let installed = Fake::new(unscripted);
    installed.installed.lock().unwrap().push(relative.clone());
    let rig = rig(&installed, toy);
    rig.worker
        .open_view(
            &cx(),
            spec(&root.0, None, false),
            Arc::new(FakeSnapshot::new(1, &root.0, &[("a.toy", "a")])),
            ViewSource::Own(quiet()),
        )
        .await
        .expect("the view opens");
    assert_eq!(
        installed.spawns.lock().unwrap()[0].program,
        std::path::Path::new(INSTALLED).join(&relative)
    );
}

/// A program the checkout installs is started from beneath the view's root; a checkout that
/// has not installed it makes the view unavailable, naming it, and starts nothing.
#[tokio::test(flavor = "multi_thread")]
async fn a_server_the_checkout_installs_is_started_from_it_or_reported_missing() {
    let relative = std::path::PathBuf::from("tools/toy/toy-server.exe");
    let toy = Toy {
        program: Program::InServerRoot(relative.clone()),
        ..Toy::per_view()
    };
    let open = |fake: &Arc<Fake>, root: &TempDir| {
        let rig = rig(fake, toy.clone());
        let root = root.0.clone();
        async move {
            rig.worker
                .open_view(
                    &cx(),
                    spec(&root, None, false),
                    Arc::new(FakeSnapshot::new(1, &root, &[("a.toy", "a")])),
                    ViewSource::Own(quiet()),
                )
                .await
        }
    };

    let bare = TempDir::new("view");
    files(&bare, &[("a.toy", "a")]);
    let missing = Fake::new(unscripted);
    match open(&missing, &bare).await {
        Err(DomainError::Unavailable { reason, .. }) => {
            assert!(reason.contains("toy-server.exe"), "{reason}")
        }
        other => panic!("expected Unavailable, got {other:?}"),
    }
    assert!(missing.spawns.lock().unwrap().is_empty());

    let installed = TempDir::new("view");
    files(
        &installed,
        &[("a.toy", "a"), ("tools/toy/toy-server.exe", "")],
    );
    let fake = Fake::new(unscripted);
    open(&fake, &installed).await.expect("the view opens");
    assert_eq!(
        fake.spawns.lock().unwrap()[0].program,
        installed.0.join(&relative)
    );
}

/// A generated document's text is bound to a revision: once the view has synced past it, the
/// request is refused as expired before anything else is asked.
#[tokio::test(flavor = "multi_thread")]
async fn generated_text_for_a_revision_the_view_moved_past_is_expired() {
    let root = TempDir::new("view");
    files(&root, &[("a.toy", "a")]);
    let fake = Fake::new(unscripted);
    let rig = rig(&fake, Toy::per_view());
    let view = open_own(
        &rig,
        &root,
        FakeSnapshot::new(1, &root.0, &[("a.toy", "a")]),
        None,
    )
    .await;
    let document = GeneratedDocument {
        project: wp("app.toyproj"),
        generator: "Toy.Generators.Ids".into(),
        hint_name: "Ids.g.toy".into(),
    };

    let current = rig
        .worker
        .generated_text(&cx(), view, &document, first_revision())
        .await;
    assert!(
        matches!(current, Err(DomainError::Unavailable { .. })),
        "a server without the extension produces no generated text: {current:?}"
    );

    let second = FakeSnapshot::new(2, &root.0, &[("a.toy", "a2")]);
    let delta = RevisionDelta {
        from: first_revision(),
        to: second.revision(),
        changes: vec![FileChange::Upsert(second_entry(&second, "a.toy"))],
    };
    let to = second.revision();
    rig.worker
        .sync_view(&cx(), view, delta, Arc::new(second))
        .await
        .unwrap();
    match rig
        .worker
        .generated_text(&cx(), view, &document, first_revision())
        .await
    {
        Err(DomainError::RevisionExpired { requested, current }) => {
            assert_eq!(requested, first_revision());
            assert_eq!(current, to);
        }
        other => panic!("expected RevisionExpired, got {other:?}"),
    }
}

/// A listening server is one process for many views, so its arguments and environment come
/// from the view that starts it. Each view keeps its own configuration answers. Views whose
/// `args` or `environment` differ must therefore never share a worker; the plugin's sharing
/// key ensures that (ADR 0005 §2).
#[tokio::test(flavor = "multi_thread")]
async fn a_listening_server_starts_with_the_first_views_block_and_answers_each_view_its_own() {
    let fake = Fake::new(unscripted);
    let rig = rig(&fake, Toy::daemon());
    let (a, b) = (TempDir::new("a"), TempDir::new("b"));
    files(&a, &[("x.toy", "a")]);
    files(&b, &[("x.toy", "b")]);
    let block = |arg: &str, level: i64| {
        table(&[(
            "server",
            table(&[
                ("args", SettingValue::Array(vec![text(arg)])),
                (
                    "settings",
                    table(&[("extra", table(&[("level", SettingValue::Integer(level))]))]),
                ),
            ]),
        )])
    };
    for (dir, arg, level) in [(&a, "--first", 1), (&b, "--second", 2)] {
        let mut spec = spec(&dir.0, None, false);
        spec.settings = block(arg, level);
        rig.worker
            .open_view(
                &cx(),
                spec,
                Arc::new(FakeSnapshot::new(1, &dir.0, &[("x.toy", "x")])),
                ViewSource::Own(quiet()),
            )
            .await
            .expect("the view opens");
    }

    let spawns = fake.spawns.lock().unwrap().clone();
    assert_eq!(spawns.len(), 1, "both views share one process");
    assert_eq!(spawns[0].args.last().map(String::as_str), Some("--first"));
    assert!(!spawns[0].args.iter().any(|arg| arg == "--second"));
    let items = json!({"items": [{"section": "extra"}]});
    assert_eq!(
        fake.session(0)
            .ask("workspace/configuration", items.clone())["result"],
        json!([{"level": 1}])
    );
    assert_eq!(
        fake.session(1).ask("workspace/configuration", items)["result"],
        json!([{"level": 2}])
    );
}

fn every_extension() -> Extensions {
    Extensions {
        coverage: true,
        generated_documents: true,
        failure: true,
    }
}

fn extended(toy: Toy, extensions: Extensions) -> Toy {
    Toy { extensions, ..toy }
}

/// The ID of the client's first request for `method`.
fn first_id(session: &FakeSession, method: &str) -> Value {
    session
        .received()
        .iter()
        .find(|m| m["method"] == method)
        .map(|m| m["id"].clone())
        .unwrap_or(Value::Null)
}

/// `$/crosscut/coverage` joins the answer to the request it names, its paths in the view.
/// A note for a request that was cancelled, sent before the cancellation or after it while
/// another request is in flight, reaches no other answer. A server without the extension
/// has its notes ignored.
#[tokio::test(flavor = "multi_thread")]
async fn coverage_joins_its_own_answer_and_a_cancelled_requests_never_reaches_a_later_one() {
    for extensions in [every_extension(), Extensions::default()] {
        let root = TempDir::new("coverage");
        files(&root, &[("a.toy", "abc\n")]);
        let target = root.0.join("a.toy");
        let stray = root.0.join("obj").join("Stray.toy");
        let lib = root.0.join("lib").join("lib.toyproj");
        let fake = Fake::new(move |session, method, params| {
            let own = session.received().last().unwrap()["id"].clone();
            match (method, params["position"]["character"].as_u64()) {
                ("textDocument/definition", Some(0)) => {
                    // Gaps for this request, which is then cancelled before its answer.
                    session.notify(
                        "$/crosscut/coverage",
                        json!({"id": own, "gaps": [{"reason": "outside_project", "path": stray, "detail": "early, cancelled"}]}),
                    );
                    Reply::Never
                }
                ("textDocument/definition", Some(1)) => {
                    let cancelled = first_id(session, "textDocument/definition");
                    session.notify(
                        "$/crosscut/coverage",
                        json!({"id": cancelled, "gaps": [{"reason": "outside_project", "path": stray, "detail": "late, cancelled"}]}),
                    );
                    session.notify(
                        "$/crosscut/coverage",
                        json!({"id": own, "gaps": [
                            {"reason": "not_searched", "path": lib, "detail": "references the assembly as a built file"},
                            {"reason": "other", "path": null, "detail": "analyzers did not load"},
                        ]}),
                    );
                    Reply::Result(json!({"uri": file_uri(&target), "range": range(0, 0, 0, 3)}))
                }
                _ => Reply::Error(-32601, "unscripted".into()),
            }
        });
        let rig = rig(&fake, extended(Toy::per_view(), extensions));
        let view = open_own(
            &rig,
            &root,
            FakeSnapshot::new(1, &root.0, &[("a.toy", "abc\n")]),
            Some("a.toy"),
        )
        .await;
        let server = fake.session(0);

        let trigger = Arc::new(Trigger::default());
        let cancelled = RequestContext {
            cancel: trigger.clone(),
            ..RequestContext::interactive()
        };
        let firing = trigger.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(100)).await;
            firing.fire();
        });
        let first = rig
            .worker
            .definition(&cancelled, view, at("a.toy", 0))
            .await;
        assert_eq!(first, Err(DomainError::Cancelled));
        server.wait_method("$/cancelRequest");

        let answer = rig
            .worker
            .definition(&cx(), view, at("a.toy", 1))
            .await
            .unwrap();
        assert_eq!(answer.value.len(), 1);
        if extensions.coverage {
            let Coverage::Partial(gaps) = &answer.coverage else {
                panic!("the server's gaps were lost")
            };
            let mut seen: Vec<(GapReason, Option<String>, String)> = gaps
                .iter()
                .map(|g| {
                    (
                        g.reason,
                        g.path.as_ref().map(|p| p.as_str().to_owned()),
                        g.detail.clone(),
                    )
                })
                .collect();
            seen.sort_by(|a, b| a.2.cmp(&b.2));
            assert_eq!(
                seen,
                vec![
                    (GapReason::Other, None, "analyzers did not load".into()),
                    (
                        GapReason::NotSearched,
                        Some("lib/lib.toyproj".into()),
                        "references the assembly as a built file".into()
                    ),
                ],
                "only this request's gaps, paths in the view"
            );
        } else {
            assert_eq!(answer.coverage, Coverage::Complete);
        }
    }
}

/// A `crosscut-generated:` location is a generated document, decoded from its URI, its range
/// read in the text the server gives through `crosscut/generatedText`: one request per
/// document per revision, at the URI the server spelled, which encoding the document again
/// reproduces. A server without the extension has such a location dropped as a non-file one.
#[tokio::test(flavor = "multi_thread")]
async fn a_generated_location_round_trips_its_uri_and_its_text_is_read_once_per_revision() {
    let root = TempDir::new("generated");
    files(&root, &[("a.toy", "use Ids\n")]);
    let project = root.0.join("app").join("app.toyproj");
    let path = file_uri(&project);
    let path = path.strip_prefix("file://").unwrap();
    // Spelled by hand from the wire contract: the path as a file URI's, the values keeping
    // only unreserved characters.
    let generated = format!(
        "crosscut-generated:{path}?generator=Toy.Generators.Ids%2C%20Toy%20Generators&hint=My%20Ids.g.toy"
    );
    let gone = format!("crosscut-generated:{path}?generator=Toy.Generators.Ids&hint=Gone.g.toy");
    let text = "class Ids\nlet one = 1\n";
    let target = root.0.join("a.toy");
    let (known, missing) = (generated.clone(), gone.clone());
    let script = move |_: &FakeSession, method: &str, params: &Value| match method {
        "textDocument/definition" => Reply::Result(json!([
            {"uri": known, "range": range(1, 4, 1, 7)},
            {"uri": known, "range": range(0, 0, 0, 5)},
            {"uri": missing, "range": range(0, 0, 0, 1)},
            {"uri": missing, "range": range(0, 1, 0, 2)},
            {"uri": file_uri(&target), "range": range(0, 0, 0, 3)},
        ])),
        "crosscut/generatedText" if params["uri"] == known => Reply::Result(json!({"text": text})),
        "crosscut/generatedText" => Reply::Error(-32602, "no such generated document".into()),
        _ => Reply::Error(-32601, "unscripted".into()),
    };
    let asked = |fake: &Fake, uri: &str| {
        fake.session(0)
            .received()
            .iter()
            .filter(|m| m["method"] == "crosscut/generatedText" && m["params"]["uri"] == uri)
            .count()
    };
    let document = GeneratedDocument {
        project: wp("app/app.toyproj"),
        generator: "Toy.Generators.Ids, Toy Generators".into(),
        hint_name: "My Ids.g.toy".into(),
    };

    let fake = Fake::new(script.clone());
    let rig = rig(&fake, extended(Toy::per_view(), every_extension()));
    let view = open_own(
        &rig,
        &root,
        FakeSnapshot::new(1, &root.0, &[("a.toy", "use Ids\n")]),
        Some("a.toy"),
    )
    .await;
    let answer = rig
        .worker
        .definition(&cx(), view, at("a.toy", 4))
        .await
        .unwrap();
    let files_of: Vec<&ResolvedFile> = answer.value.iter().map(|l| &l.file).collect();
    assert_eq!(
        files_of,
        vec![
            &ResolvedFile::Workspace(wp("a.toy")),
            &ResolvedFile::Generated(document.clone()),
            &ResolvedFile::Generated(document.clone()),
        ],
        "{:?}",
        answer.value
    );
    let mut ranges: Vec<ByteRange> = answer.value[1..].iter().map(|l| l.range).collect();
    ranges.sort_by_key(|r| r.start);
    let one = text.find("one").unwrap() as u32;
    assert_eq!(
        ranges,
        vec![
            ByteRange::new(0, 5).unwrap(),
            ByteRange::new(one, one + 3).unwrap()
        ]
    );
    let Coverage::Partial(gaps) = &answer.coverage else {
        panic!("the unreadable document was not reported")
    };
    assert_eq!(gaps.len(), 1, "{gaps:?}");
    assert_eq!(gaps[0].path, Some(wp("app/app.toyproj")));
    assert!(gaps[0].detail.contains("Gone.g.toy"), "{gaps:?}");
    assert_eq!(asked(&fake, &generated), 1, "one request per document");
    assert_eq!(asked(&fake, &gone), 1, "one request per document");

    // The text, at the answer's revision, shares the request the answer made.
    let read = rig
        .worker
        .generated_text(&cx(), view, &document, first_revision())
        .await
        .unwrap();
    assert_eq!(read.value, text);
    assert_eq!(asked(&fake, &generated), 1);

    // A new revision reads it again, at the URI encoded from the document.
    let second = FakeSnapshot::new(2, &root.0, &[("a.toy", "use Ids \n")]);
    let delta = RevisionDelta {
        from: first_revision(),
        to: second.revision(),
        changes: vec![FileChange::Upsert(second_entry(&second, "a.toy"))],
    };
    let to = second.revision();
    rig.worker
        .sync_view(&cx(), view, delta, Arc::new(second))
        .await
        .unwrap();
    let read = rig
        .worker
        .generated_text(&cx(), view, &document, to)
        .await
        .unwrap();
    assert_eq!(read.value, text);
    assert_eq!(
        asked(&fake, &generated),
        2,
        "the document's URI round-trips"
    );
    assert!(matches!(
        rig.worker
            .generated_text(&cx(), view, &document, first_revision())
            .await,
        Err(DomainError::RevisionExpired { .. })
    ));
    assert_eq!(asked(&fake, &generated), 2);

    // Without the extension the location is not a file, as for any other scheme.
    let plain = Fake::new(script);
    let rig = rig_with(&plain, Toy::per_view());
    let view = open_own(
        &rig,
        &root,
        FakeSnapshot::new(1, &root.0, &[("a.toy", "use Ids\n")]),
        Some("a.toy"),
    )
    .await;
    let answer = rig
        .worker
        .definition(&cx(), view, at("a.toy", 4))
        .await
        .unwrap();
    assert_eq!(answer.value.len(), 1);
    let Coverage::Partial(gaps) = &answer.coverage else {
        panic!("complete")
    };
    assert!(
        gaps.iter().all(|g| g.detail.contains("not a file")),
        "{gaps:?}"
    );
    assert!(
        !plain
            .session(0)
            .methods()
            .iter()
            .any(|m| m == "crosscut/generatedText")
    );
}

/// `crosscut/failed` fails every view with its reason, which outlasts the connections the
/// server then closes, and stops the worker with it, so the service restarts or gives up.
/// A server without the extension has the notification ignored.
#[tokio::test(flavor = "multi_thread")]
async fn a_reported_failure_fails_every_view_with_its_reason_and_stops_the_worker() {
    let root = TempDir::new("failed");
    files(&root, &[("a.toy", "a")]);
    let failure = json!({"reason": "the base solution did not load: boom"});

    let fake = Fake::new(unscripted);
    let rig = rig(&fake, extended(Toy::daemon(), every_extension()));
    let first = open_plain(&rig, &root).await.unwrap();
    let second = open_plain(&rig, &root).await.unwrap();
    assert_eq!(rig.worker.readiness(first), Readiness::Ready);
    for n in 0..2 {
        fake.session(n).notify("crosscut/failed", failure.clone());
    }
    let reason = tokio::time::timeout(WAIT, rig.worker.stopped())
        .await
        .expect("stopped");
    assert!(reason.contains("boom"), "{reason}");
    // The server exits after reporting, closing its connections; a request that finds the
    // connection closed shows the client has seen it.
    fake.process(0).exit(1);
    for view in [first, second] {
        let refused = rig.worker.definition(&cx(), view, at("a.toy", 0)).await;
        assert!(
            matches!(refused, Err(DomainError::Unavailable { .. })),
            "{refused:?}"
        );
        match rig.worker.readiness(view) {
            Readiness::Failed { reason } => assert!(reason.contains("boom"), "{reason}"),
            other => panic!("{other:?}"),
        }
    }
    assert!(
        open_plain(&rig, &root).await.is_err(),
        "a stopped worker opens nothing"
    );

    let plain = Fake::new(unscripted);
    let rig = rig_with(&plain, Toy::daemon());
    let view = open_plain(&rig, &root).await.unwrap();
    plain.session(0).notify("crosscut/failed", failure);
    // A request answered after it shows the notification was handled.
    let _ = rig.worker.definition(&cx(), view, at("a.toy", 0)).await;
    assert_eq!(rig.worker.readiness(view), Readiness::Ready);
    assert!(
        tokio::time::timeout(Duration::from_millis(100), rig.worker.stopped())
            .await
            .is_err()
    );
}

async fn open_plain(rig: &Rig, root: &TempDir) -> Result<ViewId, DomainError> {
    rig.worker
        .open_view(
            &cx(),
            spec(&root.0, None, false),
            Arc::new(FakeSnapshot::new(1, &root.0, &[("a.toy", "a")])),
            ViewSource::Own(quiet()),
        )
        .await
}

/// An operation the server neither declared in `initialize` nor registered since is refused
/// as unavailable before anything is sent, a provider declared `false` included; one it
/// registers later is asked.
#[tokio::test(flavor = "multi_thread")]
async fn an_operation_the_server_does_not_offer_is_unavailable_and_never_sent() {
    let root = TempDir::new("offers");
    files(&root, &[("a.toy", "call me")]);
    let target = root.0.join("a.toy");
    let fake = Fake::new(move |_, method, _| match method {
        "textDocument/implementation" => Reply::Result(json!([
            {"uri": file_uri(&target), "range": range(0, 5, 0, 7)},
        ])),
        "textDocument/hover" => Reply::Result(json!({"contents": "hover"})),
        "textDocument/prepareCallHierarchy" => Reply::Result(json!([])),
        _ => Reply::Error(-32601, "unscripted".into()),
    });
    *fake.initialize.lock().unwrap() = json!({"capabilities": {"hoverProvider": false}});
    let rig = rig(&fake, Toy::per_view());
    let view = open_own(
        &rig,
        &root,
        FakeSnapshot::new(1, &root.0, &[("a.toy", "call me")]),
        None,
    )
    .await;
    let unavailable = |error: DomainError, wanted: Operation, method: &str| match error {
        DomainError::Unavailable { operation, reason } => {
            assert_eq!(operation, wanted);
            assert!(reason.contains(method), "{reason}");
        }
        other => panic!("{other:?}"),
    };
    let worker = &rig.worker;
    unavailable(
        worker.hover(&cx(), view, at("a.toy", 0)).await.unwrap_err(),
        Operation::Hover,
        "textDocument/hover",
    );
    unavailable(
        worker
            .implementations(&cx(), view, at("a.toy", 0), all())
            .await
            .unwrap_err(),
        Operation::Implementations,
        "textDocument/implementation",
    );
    unavailable(
        worker
            .call_hierarchy(&cx(), view, at("a.toy", 0), CallDirection::Incoming, all())
            .await
            .unwrap_err(),
        Operation::CallHierarchy,
        "textDocument/prepareCallHierarchy",
    );
    let server = fake.session(0);
    let asked = |method: &str| server.methods().iter().any(|sent| sent == method);
    assert!(!asked("textDocument/hover") && !asked("textDocument/implementation"));
    assert!(!asked("textDocument/prepareCallHierarchy"));

    server.ask(
        "client/registerCapability",
        json!({"registrations": [{"id": "i", "method": "textDocument/implementation"}]}),
    );
    let found = worker
        .implementations(&cx(), view, at("a.toy", 0), all())
        .await
        .unwrap();
    assert_eq!(found.value.items.len(), 1);
    assert_eq!(found.value.items[0].range, ByteRange::new(5, 7).unwrap());
}

/// A server that declares a provider and then answers its method with method-not-found lacks
/// it after all: that is `unavailable`, not a refused position.
#[tokio::test]
async fn a_declared_method_the_server_then_lacks_is_unavailable() {
    let root = TempDir::new("lacks");
    files(&root, &[("a.toy", "call me")]);
    let fake = Fake::new(|_, _, _| Reply::Error(-32601, "no such method".into()));
    *fake.initialize.lock().unwrap() =
        json!({"capabilities": {"renameProvider": true, "hoverProvider": true}});
    let rig = rig(&fake, Toy::per_view());
    let view = open_own(
        &rig,
        &root,
        FakeSnapshot::new(1, &root.0, &[("a.toy", "call me")]),
        None,
    )
    .await;
    let renamed = rig
        .worker
        .prepare_rename(&cx(), view, at("a.toy", 0), "n".into())
        .await;
    assert!(
        matches!(
            &renamed,
            Err(DomainError::Unavailable {
                operation: Operation::PrepareRename,
                ..
            })
        ),
        "{renamed:?}"
    );
    let hover = rig.worker.hover(&cx(), view, at("a.toy", 0)).await;
    assert!(
        matches!(
            &hover,
            Err(DomainError::Unavailable {
                operation: Operation::Hover,
                ..
            })
        ),
        "{hover:?}"
    );
    let server = fake.session(0);
    assert!(
        server
            .methods()
            .iter()
            .any(|sent| sent == "textDocument/rename")
    );
    assert!(
        server
            .methods()
            .iter()
            .any(|sent| sent == "textDocument/hover")
    );
}

/// One server answer, located in one pass: a call whose other end cannot be located is left
/// out with its sites, the next call keeps its own, and a call's sites come de-duplicated in
/// order. Several functions prepared at one position answer for the first, with a gap.
#[tokio::test]
async fn calls_stay_aligned_when_one_end_cannot_be_located() {
    let root = TempDir::new("calls");
    let text = "main b c x";
    files(&root, &[("a.toy", text)]);
    let a = root.0.join("a.toy");
    let uri = file_uri(&a);
    let fake = Fake::new(move |_, method, _| {
        let item = |name: &str, uri: &str, start: u32, end: u32| {
            json!({"name": name, "kind": 12, "uri": uri,
                "range": range(0, start, 0, end), "selectionRange": range(0, start, 0, end)})
        };
        match method {
            "textDocument/prepareCallHierarchy" => {
                Reply::Result(json!(
                    [item("main", &uri, 0, 4), item("other", &uri, 0, 4),]
                ))
            }
            "callHierarchy/outgoingCalls" => Reply::Result(json!([
                {"to": item("far", "untitled:far", 0, 1), "fromRanges": [range(0, 9, 0, 10)]},
                {"to": item("c", &uri, 7, 8),
                    "fromRanges": [range(0, 7, 0, 8), range(0, 5, 0, 6), range(0, 7, 0, 8)]},
            ])),
            _ => Reply::Error(-32601, "unscripted".into()),
        }
    });
    *fake.initialize.lock().unwrap() = json!({"capabilities": {"callHierarchyProvider": true}});
    let rig = rig(&fake, Toy::per_view());
    let view = open_own(
        &rig,
        &root,
        FakeSnapshot::new(1, &root.0, &[("a.toy", text)]),
        None,
    )
    .await;
    let answer = rig
        .worker
        .call_hierarchy(&cx(), view, at("a.toy", 0), CallDirection::Outgoing, all())
        .await
        .unwrap();
    let span = |location: &ResolvedLocation| (location.range.start, location.range.end);
    let asked = answer.value.item.as_ref().expect("the prepared function");
    assert_eq!(
        (asked.name.as_str(), span(&asked.location)),
        ("main", (0, 4))
    );
    let calls: Vec<_> = answer
        .value
        .calls
        .items
        .iter()
        .map(|call| {
            (
                call.item.name.as_str(),
                span(&call.item.location),
                call.sites.iter().map(span).collect::<Vec<_>>(),
            )
        })
        .collect();
    assert_eq!(calls, [("c", (7, 8), vec![(5, 6), (7, 8)])]);
    let Coverage::Partial(gaps) = &answer.coverage else {
        panic!("{:?}", answer.coverage)
    };
    let details: Vec<&str> = gaps.iter().map(|gap| gap.detail.as_str()).collect();
    assert!(
        details
            .iter()
            .any(|detail| detail.contains("found 2 functions") && detail.contains("main")),
        "{details:?}"
    );
    assert!(
        details.iter().any(|detail| detail.contains("untitled:far")),
        "{details:?}"
    );
}
