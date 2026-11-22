//! The shipped Go and TypeScript plugins over the daemon's real parts, with the real gopls and
//! typescript-language-server found on `PATH`: Git checkouts, the walk, the indexer, the
//! SQLite store, the directory watch, the base checkout store and semantic routing. Like
//! `plugins.rs`, this file names the plugins it composes, which is why the language scan
//! exempts it.
//!
//! The one test double is `shipped_tests::Recording`, which wraps the real plugin to record
//! every view it placed and count the workers it started; it returns the real placement and
//! starts the real worker.
//!
//! The fixtures are `tests/fixtures/go-module` and `tests/fixtures/typescript-project`, each
//! copied and committed per test, with its `change/` left unstaged in a second worktree.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use crosscut_contracts::capability::Operation;
use crosscut_contracts::edit::{EditOperations, RenameQuery};
use crosscut_contracts::error::DomainError;
use crosscut_contracts::evidence::{Answer, Coverage, CoverageGap, PageRequest};
use crosscut_contracts::scope::WorkspaceId;
use crosscut_contracts::semantic::{
    AnsweredDiagnostic, AnsweredLocation, CheckoutChoice, DiagnosticsQuery, QueryPosition,
    ReferencesQuery, ResolvedFile, SemanticQueries,
};
use crosscut_lang_go::GoPlugin;
use crosscut_lang_typescript::TypeScriptPlugin;

use crate::edit_tests::{apply, files_of, prepare, previewed, search, staged};
use crate::indexing_tests::git_scratch::{Scratch, add_worktree, for_each_root, git};
use crate::indexing_tests::{cx, path};
use crate::shipped_tests::{World, settled, write};

/// A first load on a cold machine; a warm one answers in seconds.
const LOAD: Duration = Duration::from_secs(120);

pub(crate) fn fixture(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../tests/fixtures")
        .join(name)
}

/// Copies every file beneath `from` into `to`, keeping relative paths.
pub(crate) fn copy_tree(from: &Path, to: &Path) {
    for entry in std::fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        let target = to.join(entry.file_name());
        if entry.file_type().unwrap().is_dir() {
            std::fs::create_dir_all(&target).unwrap();
            copy_tree(&entry.path(), &target);
        } else {
            std::fs::create_dir_all(to).unwrap();
            std::fs::copy(entry.path(), &target).unwrap();
        }
    }
}

/// A repository of the fixture's `baseline/`, committed, with a worktree beside it holding
/// its `change/` unstaged.
pub(crate) fn repository_and_changed_worktree(scratch: &Scratch, name: &str) -> (PathBuf, PathBuf) {
    let main = scratch.join("a");
    copy_tree(&fixture(name).join("baseline"), &main);
    git(&main, &["init", "-q"]);
    git(&main, &["config", "core.autocrlf", "false"]);
    git(&main, &["add", "-A"]);
    git(&main, &["commit", "-q", "-m", "baseline"]);
    let changed = scratch.join("b");
    add_worktree(&main, &changed, "b");
    copy_tree(&fixture(name).join("change"), &changed);
    (main, changed)
}

/// The 0-based line and character column of `needle` in `file`, plus `offset` characters.
pub(crate) fn position_of(root: &Path, file: &str, needle: &str, offset: u32) -> (u32, u32) {
    let text = std::fs::read_to_string(root.join(file)).unwrap();
    for (line, content) in text.lines().enumerate() {
        if let Some(byte) = content.find(needle) {
            return (line as u32, content[..byte].chars().count() as u32 + offset);
        }
    }
    panic!("{needle} is not in {file}");
}

/// A workspace location as `path:first line`, 0-based.
pub(crate) fn at_line(location: &AnsweredLocation) -> String {
    let file = match &location.file {
        ResolvedFile::Workspace(path) => path.as_str().to_owned(),
        other => format!("{other:?}"),
    };
    format!(
        "{file}:{}",
        location.lines.map_or(u32::MAX, |lines| lines.first)
    )
}

impl World {
    pub(crate) fn definition_at(
        &self,
        workspace: WorkspaceId,
        file: &str,
        (line, column): (u32, u32),
    ) -> Answer<Vec<AnsweredLocation>> {
        settled("definition", LOAD, || {
            self.definition(workspace, file, line, column)
        })
    }

    /// Every reference's `path:line`, declaration included, sorted, with the coverage.
    pub(crate) fn references_at(
        &self,
        workspace: WorkspaceId,
        file: &str,
        (line, column): (u32, u32),
    ) -> (Vec<String>, Coverage) {
        let answer = settled("references", LOAD, || {
            self.registry.references(
                &cx(),
                workspace,
                ReferencesQuery {
                    path: path(file),
                    at: QueryPosition::Line { line, column },
                    include_declaration: true,
                    page: PageRequest {
                        limit: 1024,
                        after: None,
                    },
                },
            )
        });
        assert!(answer.value.next.is_none(), "more than a page");
        let mut found: Vec<String> = answer.value.items.iter().map(at_line).collect();
        found.sort();
        found.dedup();
        (found, answer.coverage)
    }

    pub(crate) fn diagnostics_of(
        &self,
        workspace: WorkspaceId,
        file: &str,
    ) -> Answer<Vec<AnsweredDiagnostic>> {
        let answer = settled("diagnostics", LOAD, || {
            self.registry.diagnostics(
                &cx(),
                workspace,
                DiagnosticsQuery {
                    path: path(file),
                    whole_project: false,
                    page: PageRequest {
                        limit: 1024,
                        after: None,
                    },
                },
            )
        });
        Answer {
            revision: answer.revision,
            provenance: answer.provenance,
            coverage: answer.coverage,
            value: answer.value.diagnostics.items,
        }
    }
}

pub(crate) fn messages(diagnostics: &[AnsweredDiagnostic]) -> Vec<String> {
    diagnostics
        .iter()
        .map(|d| {
            format!(
                "{}:{} {}",
                at_line(&d.location),
                d.code.as_deref().unwrap_or("-"),
                d.message
            )
        })
        .collect()
}

pub(crate) fn go_world(scratch: &Scratch) -> World {
    let plugin = Arc::new(GoPlugin::new(scratch.path.join("logs")));
    World::with_primary(&scratch.path, true, plugin, Vec::new())
}

/// The plan's milestone 4 first item for Go, and the follow-up "A save takes a base-checkout
/// overlay away from gopls": two worktrees of the Go fixture, one moving `Unit` into an added
/// file and adding a caller of `Scale` in the other package, ask the same definition at once.
/// Both are sessions of one gopls daemon on one shared base checkout, each answered from its
/// own bytes at its own revision. In the changed one, references after diagnostics still
/// include the added file, and an unstaged signature change reports errors in its callers in
/// the other package, in that worktree alone.
#[test]
fn the_go_fixture_answers_each_worktree_from_its_own_bytes_in_one_gopls_daemon() {
    for_each_root("shipped-go-module", |scratch| {
        let world = go_world(scratch);
        let (main, changed) = repository_and_changed_worktree(scratch, "go-module");
        let a = world.open(&main);
        let b = world.open(&changed);
        let unit = position_of(&main, "app/main.go", "shapes.Unit()", 7);
        let (answer_a, answer_b) = std::thread::scope(|scope| {
            let first = scope.spawn(|| world.definition_at(a, "app/main.go", unit));
            let second = scope.spawn(|| world.definition_at(b, "app/main.go", unit));
            (first.join().unwrap(), second.join().unwrap())
        });
        for (answer, workspace, expected) in [
            (&answer_a, a, "shapes/shapes.go:3"),
            (&answer_b, b, "shapes/unit.go:3"),
        ] {
            assert_eq!(answer.revision.workspace_id, workspace, "{answer:?}");
            assert_eq!(answer.coverage, Coverage::Complete, "{answer:?}");
            let found: Vec<String> = answer.value.iter().map(at_line).collect();
            assert_eq!(found, [expected], "{answer:?}");
        }
        let (spec_a, placed_a) = world.placed(a);
        let (spec_b, placed_b) = world.placed(b);
        for (spec, placed) in [(&spec_a, &placed_a), (&spec_b, &placed_b)] {
            assert!(
                matches!(placed.checkout, CheckoutChoice::SharedBase(_)),
                "{placed:?} {:?}",
                spec.base
            );
        }
        assert_eq!(placed_a.sharing_key, placed_b.sharing_key, "one daemon");
        assert_eq!(spec_a.project.anchor, Some(path("go.mod")));

        // Diagnostics of the added files first: asking them must not take them away from
        // gopls, as a save would. A save shows only once `go list` runs again, so the added
        // file then gains an import, which reloads its package.
        for file in ["app/report.go", "shapes/unit.go", "app/main.go"] {
            let clean = world.diagnostics_of(b, file);
            assert_eq!(clean.coverage, Coverage::Complete, "{file}: {clean:?}");
            assert_eq!(messages(&clean.value), Vec::<String>::new(), "{file}");
        }
        write(
            &changed,
            "app/report.go",
            "package main\n\nimport (\n\t\"fmt\"\n\n\t\"example.com/fixture/shapes\"\n)\n\n// Report scales a square of side 3.\nfunc Report() float64 { fmt.Print(); return shapes.Scale(shapes.Square{Side: 3}, 1) }\n",
        );
        let reloaded = world.diagnostics_of(b, "app/report.go");
        assert_eq!(reloaded.coverage, Coverage::Complete, "{reloaded:?}");
        assert_eq!(messages(&reloaded.value), Vec::<String>::new());
        let scale = position_of(&main, "shapes/shapes.go", "func Scale", 5);
        let scale_b = position_of(&changed, "shapes/shapes.go", "func Scale", 5);
        let (references_a, coverage) = world.references_at(a, "shapes/shapes.go", scale);
        assert_eq!(coverage, Coverage::Complete);
        assert_eq!(references_a, ["app/main.go:13", "shapes/shapes.go:12"]);
        let (references_b, coverage) = world.references_at(b, "shapes/shapes.go", scale_b);
        assert_eq!(coverage, Coverage::Complete);
        assert_eq!(
            references_b,
            ["app/main.go:13", "app/report.go:9", "shapes/shapes.go:9"]
        );

        // An unstaged signature change after the view opened: its callers in `app` break, in
        // this worktree alone.
        let shapes = std::fs::read_to_string(changed.join("shapes/shapes.go")).unwrap();
        write(
            &changed,
            "shapes/shapes.go",
            &shapes.replace(
                "func Scale(s Square, k float64) float64 { return s.Area() * k }",
                "func Scale(s Square, k, offset float64) float64 { return s.Area()*k + offset }",
            ),
        );
        for file in ["app/main.go", "app/report.go"] {
            let broken = world.diagnostics_of(b, file);
            assert_eq!(broken.coverage, Coverage::Complete, "{broken:?}");
            let found = messages(&broken.value);
            assert!(
                found.len() == 1
                    && found[0].contains("not enough arguments in call to shapes.Scale"),
                "{file}: {found:?}"
            );
        }
        let still = world.diagnostics_of(a, "app/main.go");
        assert_eq!(still.coverage, Coverage::Complete, "{still:?}");
        assert_eq!(messages(&still.value), Vec::<String>::new());
        assert_eq!(world.plugin.starts.load(Ordering::SeqCst), 1, "one daemon");
    });
}

/// ADR 0003 §1 and the follow-up "Disk-read files are not classified", for Go: an overlay
/// that edits `go.mod`, adds a `go.work` or edits a file a `//go:embed` names reads its own
/// checkout, a session of the same daemon that answers from that checkout's paths; one that
/// edits a Go source or a README stays on the shared base.
#[test]
fn an_edited_go_mod_or_embedded_file_moves_a_go_view_to_its_own_checkout_in_the_same_daemon() {
    for_each_root("shipped-go-inputs", |scratch| {
        let world = go_world(scratch);
        let (main, _) = repository_and_changed_worktree(scratch, "go-module");
        write(&main, "README.md", "readme\n");
        git(&main, &["add", "-A"]);
        git(&main, &["commit", "-q", "-m", "readme"]);
        let unit = position_of(&main, "app/main.go", "shapes.Unit()", 7);
        let primary = world.open(&main);
        let answer = world.definition_at(primary, "app/main.go", unit);
        assert_eq!(answer.coverage, Coverage::Complete, "{answer:?}");
        let (_, shared) = world.placed(primary);

        type Change = Box<dyn Fn(&Path)>;
        let cases: Vec<(&str, Change, bool)> = vec![
            (
                "edit go.mod",
                Box::new(|root| {
                    write(
                        root,
                        "go.mod",
                        "module example.com/fixture\n\ngo 1.22\n\n// edited\n",
                    )
                }),
                true,
            ),
            (
                "add go.work",
                Box::new(|root| write(root, "go.work", "go 1.22\n\nuse .\n")),
                true,
            ),
            (
                "edit an embedded file",
                Box::new(|root| write(root, "app/greeting.txt", "goodbye\n")),
                true,
            ),
            (
                "edit a Go source",
                Box::new(|root| {
                    write(
                        root,
                        "shapes/square.go",
                        "package shapes\n\nfunc Side(s Square) float64 { return s.Side }\n",
                    )
                }),
                false,
            ),
            (
                "edit the README",
                Box::new(|root| write(root, "README.md", "changed\n")),
                false,
            ),
        ];
        for (n, (case, change, own)) in cases.iter().enumerate() {
            let worktree = scratch.join(&format!("wt{n}"));
            add_worktree(&main, &worktree, &format!("case-{n}"));
            change(&worktree);
            let workspace = world.open(&worktree);
            let answer = world.definition_at(workspace, "app/main.go", unit);
            assert_eq!(answer.coverage, Coverage::Complete, "{case}: {answer:?}");
            let found: Vec<String> = answer.value.iter().map(at_line).collect();
            assert_eq!(
                found,
                ["shapes/shapes.go:3"],
                "{case}: answered from the view's paths"
            );
            let (spec, placed) = world.placed(workspace);
            assert_eq!(placed.sharing_key, shared.sharing_key, "{case}: one daemon");
            assert_eq!(
                spec.base.as_ref().map(|b| b.inputs_changed),
                Some(*own),
                "{case}"
            );
            if *own {
                assert_eq!(placed.checkout, CheckoutChoice::Own, "{case}");
            } else {
                assert!(
                    matches!(placed.checkout, CheckoutChoice::SharedBase(_)),
                    "{case}: {placed:?}"
                );
            }
        }
        assert_eq!(world.plugin.starts.load(Ordering::SeqCst), 1, "one daemon");
    });
}

pub(crate) fn typescript_world(scratch: &Scratch) -> World {
    let plugin = Arc::new(TypeScriptPlugin::new(scratch.path.join("logs")));
    World::with_primary(&scratch.path, true, plugin, Vec::new())
}

/// What an install puts in a checkout: the fixture's `node_modules`.
pub(crate) fn install(root: &Path) {
    copy_tree(
        &fixture("typescript-project").join("node_modules"),
        &root.join("node_modules"),
    );
}

fn gap_details(coverage: &Coverage) -> Vec<&CoverageGap> {
    match coverage {
        Coverage::Complete => Vec::new(),
        Coverage::Partial(gaps) => gaps.iter().collect(),
    }
}

/// The plan's milestone 4 first item for TypeScript, and the follow-ups
/// "typescript-language-server has not run through `LspWorker`" and "TypeScript diagnostics
/// are only ever last published": two worktrees of the TypeScript fixture, one moving `add`
/// down a line and adding a caller, ask the same definition at once, each from a process of
/// its own on its own checkout and `node_modules`. References differ by the added file;
/// diagnostics are complete for the revision and, after an unstaged signature change, name
/// the new error in the changed worktree alone.
#[test]
fn the_typescript_fixture_answers_each_worktree_from_its_own_process_and_checkout() {
    for_each_root("shipped-typescript-project", |scratch| {
        let world = typescript_world(scratch);
        let (main, changed) = repository_and_changed_worktree(scratch, "typescript-project");
        install(&main);
        install(&changed);
        let a = world.open(&main);
        let b = world.open(&changed);
        let add = position_of(&main, "src/main.ts", "add(data", 0);
        let (answer_a, answer_b) = std::thread::scope(|scope| {
            let first = scope.spawn(|| world.definition_at(a, "src/main.ts", add));
            let second = scope.spawn(|| world.definition_at(b, "src/main.ts", add));
            (first.join().unwrap(), second.join().unwrap())
        });
        for (answer, workspace, expected) in [
            (&answer_a, a, "src/math.ts:0"),
            (&answer_b, b, "src/math.ts:1"),
        ] {
            assert_eq!(answer.revision.workspace_id, workspace, "{answer:?}");
            assert_eq!(answer.coverage, Coverage::Complete, "{answer:?}");
            let found: Vec<String> = answer.value.iter().map(at_line).collect();
            assert_eq!(found, [expected], "{answer:?}");
        }
        let (spec_a, placed_a) = world.placed(a);
        let (_, placed_b) = world.placed(b);
        assert_eq!(placed_a.checkout, CheckoutChoice::Own);
        assert_eq!(placed_b.checkout, CheckoutChoice::Own);
        assert_ne!(
            placed_a.sharing_key, placed_b.sharing_key,
            "a process per view"
        );
        assert_eq!(spec_a.project.anchor, Some(path("tsconfig.json")));

        // A package's type, from each checkout's own node_modules.
        let greet = position_of(&main, "src/main.ts", "greet(\"fixture\")", 0);
        let found: Vec<String> = world
            .definition_at(a, "src/main.ts", greet)
            .value
            .iter()
            .map(|l| format!("{:?}", l.file))
            .collect();
        assert!(
            found.len() == 1
                && found[0].contains("node_modules")
                && found[0].contains("index.d.ts"),
            "{found:?}"
        );

        let (references_a, coverage) = world.references_at(a, "src/math.ts", (0, 16));
        assert_eq!(coverage, Coverage::Complete);
        assert_eq!(
            references_a,
            ["src/main.ts:0", "src/main.ts:4", "src/math.ts:0"]
        );
        let (references_b, coverage) = world.references_at(b, "src/math.ts", (1, 16));
        assert_eq!(coverage, Coverage::Complete);
        assert_eq!(
            references_b,
            [
                "src/extra.ts:0",
                "src/extra.ts:2",
                "src/main.ts:0",
                "src/main.ts:4",
                "src/math.ts:1"
            ]
        );

        for workspace in [a, b] {
            let clean = world.diagnostics_of(workspace, "src/main.ts");
            assert_eq!(clean.coverage, Coverage::Complete, "{clean:?}");
            assert_eq!(messages(&clean.value), Vec::<String>::new());
        }
        let math = std::fs::read_to_string(changed.join("src/math.ts")).unwrap();
        write(
            &changed,
            "src/math.ts",
            &math.replace("b: number)", "b: number, c: number)"),
        );
        let broken = world.diagnostics_of(b, "src/main.ts");
        assert_eq!(broken.coverage, Coverage::Complete, "{broken:?}");
        let found = messages(&broken.value);
        assert!(
            found.len() == 1 && found[0].starts_with("src/main.ts:4:2554 Expected 3 arguments"),
            "{found:?}"
        );
        let still = world.diagnostics_of(a, "src/main.ts");
        assert_eq!(messages(&still.value), Vec::<String>::new());
        assert_eq!(
            world.plugin.starts.load(Ordering::SeqCst),
            2,
            "a process per worktree"
        );
    });
}

/// The follow-ups "Disk-read files are not classified" and "A checkout without
/// `node_modules` resolves no packages", for TypeScript: an edited imported JSON module and an
/// edited `tsconfig.json` are inputs that differ from the base, and the view reads its own
/// checkout's JSON; a checkout without `node_modules` names the missing package as a gap on
/// its answers.
#[test]
fn a_typescript_view_reads_its_own_json_and_reports_packages_its_checkout_lacks() {
    for_each_root("shipped-typescript-inputs", |scratch| {
        let world = typescript_world(scratch);
        let (main, _) = repository_and_changed_worktree(scratch, "typescript-project");
        install(&main);
        let add = position_of(&main, "src/main.ts", "add(data", 0);
        let primary = world.open(&main);
        let answer = world.definition_at(primary, "src/main.ts", add);
        assert_eq!(answer.coverage, Coverage::Complete, "{answer:?}");
        let (primary_spec, _) = world.placed(primary);
        assert_eq!(
            primary_spec.base.as_ref().map(|b| b.inputs_changed),
            Some(false)
        );

        let json = scratch.join("json");
        add_worktree(&main, &json, "json");
        install(&json);
        write(&json, "src/data.json", "{ \"count\": \"two\" }\n");
        let workspace = world.open(&json);
        let found = messages(&world.diagnostics_of(workspace, "src/main.ts").value);
        assert!(
            found.len() == 1 && found[0].starts_with("src/main.ts:4:2345 "),
            "the JSON module is read from this checkout: {found:?}"
        );
        let (spec, placed) = world.placed(workspace);
        assert_eq!(placed.checkout, CheckoutChoice::Own);
        assert_eq!(
            spec.base.as_ref().map(|b| b.inputs_changed),
            Some(true),
            "a JSON module is read from disk"
        );
        assert_eq!(
            spec.inputs, primary_spec.inputs,
            "a JSON module is not fingerprinted"
        );

        let config = scratch.join("config");
        add_worktree(&main, &config, "config");
        install(&config);
        let tsconfig = std::fs::read_to_string(config.join("tsconfig.json")).unwrap();
        write(
            &config,
            "tsconfig.json",
            &tsconfig.replace("\"strict\": true", "\"strict\": false"),
        );
        let workspace = world.open(&config);
        let answer = world.definition_at(workspace, "src/main.ts", add);
        assert_eq!(answer.coverage, Coverage::Complete, "{answer:?}");
        let (spec, _) = world.placed(workspace);
        assert_eq!(spec.base.as_ref().map(|b| b.inputs_changed), Some(true));
        assert_ne!(
            spec.inputs, primary_spec.inputs,
            "tsconfig.json is fingerprinted"
        );

        let bare = scratch.join("bare");
        add_worktree(&main, &bare, "bare");
        let workspace = world.open(&bare);
        let answer = world.definition_at(workspace, "src/main.ts", add);
        let found: Vec<String> = answer.value.iter().map(at_line).collect();
        assert_eq!(found, ["src/math.ts:0"], "{answer:?}");
        let gaps = gap_details(&answer.coverage);
        assert!(
            gaps.iter().any(|gap| gap.path == Some(path("package.json"))
                && gap.detail.contains("node_modules lacks greet")),
            "{answer:?}"
        );
        let diagnostics = world.diagnostics_of(workspace, "src/main.ts");
        assert!(
            messages(&diagnostics.value)
                .iter()
                .any(|m| m.contains(":2307 ")),
            "{diagnostics:?}"
        );
        assert!(
            gap_details(&diagnostics.coverage)
                .iter()
                .any(|gap| gap.detail.contains("greet"))
        );
    });
}

/// Every file named `name` beneath `root` that is not beneath one of `outside`.
fn copies_of(root: &Path, name: &str, outside: &[&Path]) -> Vec<PathBuf> {
    let mut found = Vec::new();
    let mut pending = vec![root.to_path_buf()];
    while let Some(dir) = pending.pop() {
        if outside.iter().any(|skip| dir.starts_with(skip)) {
            continue;
        }
        for entry in std::fs::read_dir(&dir).unwrap() {
            let entry = entry.unwrap();
            if entry.file_type().unwrap().is_dir() {
                pending.push(entry.path());
            } else if entry.path().ends_with(name) {
                found.push(entry.path());
            }
        }
    }
    found
}

/// Milestone 4's first item and ADR 0007 for Go: `Scale` is renamed across packages in two
/// worktrees that are sessions on one shared base checkout. Each plan names its worktree's
/// files and bytes, including `app/report.go`, which only the changed worktree has; applying
/// writes that worktree alone, never the base, and the call's revision and the next search
/// hold the new name. A name gopls refuses is `invalid_argument`.
#[test]
fn a_go_rename_across_packages_applies_in_each_worktree_and_never_touches_the_base() {
    for_each_root("rename-go-module", |scratch| {
        let world = go_world(scratch);
        let (main, changed) = repository_and_changed_worktree(scratch, "go-module");
        let a = world.open(&main);
        let b = world.open(&changed);
        let scale_a = position_of(&main, "shapes/shapes.go", "func Scale", 5);
        let scale_b = position_of(&changed, "shapes/shapes.go", "func Scale", 5);
        world.references_at(a, "shapes/shapes.go", scale_a);
        world.references_at(b, "shapes/shapes.go", scale_b);

        let refused = world.registry.prepare_rename(
            &cx(),
            a,
            RenameQuery {
                path: path("shapes/shapes.go"),
                at: QueryPosition::Line {
                    line: scale_a.0,
                    column: scale_a.1,
                },
                new_name: "not a name".into(),
            },
        );
        assert!(
            matches!(refused, Err(DomainError::InvalidArgument(_))),
            "{refused:?}"
        );

        let plan_a = prepare(&world, a, "shapes/shapes.go", scale_a, "Multiply");
        let plan_b = prepare(&world, b, "shapes/shapes.go", scale_b, "Multiply");
        for (plan, workspace) in [(&plan_a, a), (&plan_b, b)] {
            assert_eq!(plan.coverage, Coverage::Complete, "{plan:?}");
            assert_eq!(plan.revision.workspace_id, workspace);
            assert!(
                matches!(
                    world.placed(workspace).1.checkout,
                    CheckoutChoice::SharedBase(_)
                ),
                "the view reads the shared base"
            );
        }
        // gopls renames the doc comment's mention too.
        let scale = |n: usize| vec!["Scale".to_owned(); n];
        assert_eq!(
            previewed(&plan_a),
            [
                ("app/main.go".into(), scale(1)),
                ("shapes/shapes.go".into(), scale(2)),
            ]
        );
        assert_eq!(
            previewed(&plan_b),
            [
                ("app/main.go".into(), scale(1)),
                ("app/report.go".into(), scale(1)),
                ("shapes/shapes.go".into(), scale(2)),
            ]
        );

        let before_b = std::fs::read_to_string(changed.join("shapes/shapes.go")).unwrap();
        let applied = apply(&world, a, plan_a.value.plan).unwrap();
        assert_eq!(
            applied.applied,
            [path("app/main.go"), path("shapes/shapes.go")]
        );
        let revision = applied.revision.expect("the call's revision");
        let found = search(&world, a, "Multiply");
        assert_eq!(
            found.revision, revision,
            "answered from the call's revision"
        );
        assert_eq!(files_of(&found), ["shapes/shapes.go"]);
        assert!(files_of(&search(&world, a, "Scale")).is_empty());
        let main_go = std::fs::read_to_string(main.join("app/main.go")).unwrap();
        assert!(
            main_go.contains("shapes.Multiply(shapes.Unit(), 2)"),
            "{main_go}"
        );
        assert_eq!(
            std::fs::read_to_string(changed.join("shapes/shapes.go")).unwrap(),
            before_b,
            "B is untouched"
        );

        let applied = apply(&world, b, plan_b.value.plan).unwrap();
        assert_eq!(
            applied.applied,
            [
                path("app/main.go"),
                path("app/report.go"),
                path("shapes/shapes.go")
            ]
        );
        let found = search(&world, b, "Multiply");
        assert_eq!(Some(found.revision), applied.revision);
        assert_eq!(files_of(&found), ["shapes/shapes.go"]);
        let report = std::fs::read_to_string(changed.join("app/report.go")).unwrap();
        assert!(
            report.contains("shapes.Multiply(shapes.Square{Side: 3}, 1)"),
            "{report}"
        );

        // The base checkout is the one copy of the module outside the two worktrees, and it
        // still holds the old name.
        let bases = copies_of(&scratch.path, "shapes.go", &[&main, &changed]);
        assert!(!bases.is_empty(), "no base checkout found");
        for base in bases {
            let text = std::fs::read_to_string(&base).unwrap();
            assert!(
                text.contains("func Scale") && !text.contains("Multiply"),
                "{base:?}"
            );
        }
        assert!(staged(&main).is_empty() && staged(&changed).is_empty());
        // Both views are now on edited bytes, and gopls answers from them.
        let diagnostics = world.diagnostics_of(b, "app/report.go");
        assert_eq!(messages(&diagnostics.value), Vec::<String>::new());
    });
}

/// Milestone 4's first item and ADR 0007 for TypeScript: `add` is renamed across files in
/// two worktrees, each a process of its own on its own checkout. Each plan follows its own
/// bytes, the changed worktree's including the added `src/extra.ts`; applying writes that
/// worktree alone, and the call's revision and the next search hold the new name. A new name
/// that is not an identifier is `invalid_argument` with nothing written, and a rename at an
/// import path, which tsserver makes by moving the module's file, is unavailable.
#[test]
fn a_typescript_rename_across_files_applies_in_each_worktree_from_its_own_bytes() {
    for_each_root("rename-typescript-project", |scratch| {
        let world = typescript_world(scratch);
        let (main, changed) = repository_and_changed_worktree(scratch, "typescript-project");
        install(&main);
        install(&changed);
        let a = world.open(&main);
        let b = world.open(&changed);
        let add = position_of(&main, "src/main.ts", "add(data", 0);
        world.definition_at(a, "src/main.ts", add);
        world.definition_at(b, "src/main.ts", add);

        // At the declaration: from an import, tsserver renames only the local binding.
        let declared_a = position_of(&main, "src/math.ts", "function add", 9);
        let declared_b = position_of(&changed, "src/math.ts", "function add", 9);
        // typescript-language-server would rename to any text; a name that is not an
        // identifier is refused before it is asked, and nothing is written.
        let before_a: Vec<Vec<u8>> = ["src/main.ts", "src/math.ts"]
            .iter()
            .map(|file| std::fs::read(main.join(file)).unwrap())
            .collect();
        let refused = world.registry.prepare_rename(
            &cx(),
            a,
            RenameQuery {
                path: path("src/math.ts"),
                at: QueryPosition::Line {
                    line: declared_a.0,
                    column: declared_a.1,
                },
                new_name: "not a name".into(),
            },
        );
        assert!(
            matches!(&refused, Err(DomainError::InvalidArgument(why)) if why.contains("identifier")),
            "{refused:?}"
        );
        let after_a: Vec<Vec<u8>> = ["src/main.ts", "src/math.ts"]
            .iter()
            .map(|file| std::fs::read(main.join(file)).unwrap())
            .collect();
        assert_eq!(after_a, before_a, "nothing written");
        assert!(staged(&main).is_empty());
        let plan_a = prepare(&world, a, "src/math.ts", declared_a, "sum");
        let plan_b = prepare(&world, b, "src/math.ts", declared_b, "sum");
        for (plan, workspace) in [(&plan_a, a), (&plan_b, b)] {
            assert_eq!(plan.coverage, Coverage::Complete, "{plan:?}");
            assert_eq!(plan.revision.workspace_id, workspace);
        }
        let add_ = |n: usize| vec!["add".to_owned(); n];
        assert_eq!(
            previewed(&plan_a),
            [
                ("src/main.ts".into(), add_(2)),
                ("src/math.ts".into(), add_(1)),
            ]
        );
        assert_eq!(
            previewed(&plan_b),
            [
                ("src/extra.ts".into(), add_(2)),
                ("src/main.ts".into(), add_(2)),
                ("src/math.ts".into(), add_(1)),
            ]
        );

        let before_b = std::fs::read(changed.join("src/math.ts")).unwrap();
        let applied = apply(&world, a, plan_a.value.plan).unwrap();
        assert_eq!(applied.applied, [path("src/main.ts"), path("src/math.ts")]);
        let revision = applied.revision.expect("the call's revision");
        let found = search(&world, a, "sum");
        assert_eq!(
            found.revision, revision,
            "answered from the call's revision"
        );
        assert_eq!(files_of(&found), ["src/math.ts"]);
        assert!(files_of(&search(&world, a, "add")).is_empty());
        assert_eq!(
            std::fs::read_to_string(main.join("src/main.ts")).unwrap(),
            std::fs::read_to_string(fixture("typescript-project").join("baseline/src/main.ts"))
                .unwrap()
                .replace("add", "sum")
        );
        assert_eq!(
            std::fs::read(changed.join("src/math.ts")).unwrap(),
            before_b
        );

        let applied = apply(&world, b, plan_b.value.plan).unwrap();
        assert_eq!(
            applied.applied,
            [
                path("src/extra.ts"),
                path("src/main.ts"),
                path("src/math.ts")
            ]
        );
        let found = search(&world, b, "sum");
        assert_eq!(Some(found.revision), applied.revision);
        assert_eq!(files_of(&found), ["src/math.ts"]);
        assert!(staged(&main).is_empty() && staged(&changed).is_empty());
        let diagnostics = world.diagnostics_of(b, "src/extra.ts");
        assert_eq!(messages(&diagnostics.value), Vec::<String>::new());

        // At an import path tsserver renames the module by moving its file, which
        // typescript-language-server's answer leaves out; the plan names the move, and moving
        // files is not yet applied (ADR 0007 §2), so the rename is unavailable.
        let import = position_of(&main, "src/main.ts", "./math", 2);
        let moved = world.registry.prepare_rename(
            &cx(),
            a,
            RenameQuery {
                path: path("src/main.ts"),
                at: QueryPosition::Line {
                    line: import.0,
                    column: import.1,
                },
                new_name: "calc".into(),
            },
        );
        assert!(
            matches!(
                &moved,
                Err(DomainError::Unavailable { operation: Operation::PrepareRename, reason })
                    if reason.contains("src/math.ts") && reason.contains("src/calc.ts")
            ),
            "{moved:?}"
        );
    });
}
