//! Milestone 4's second item, for the part about positions and project configuration, with
//! the real C# worker, gopls and typescript-language-server over the daemon's parts
//! (`shipped_tests::World`; its `Recording` wrapper is the one double), each call made through
//! the wire dispatcher as a transport makes it:
//!
//! - **Unicode positions.** In each language a declaration on the first line of a file with a
//!   byte-order mark, after a surrogate pair and a combining mark, in CRLF, and its uses after
//!   the same text on one line of another file. Definition, references, a diagnostic and a
//!   rename answer each location as the right byte range and as 1-based lines and character
//!   columns, a request's line and column name the right symbol, and the rename splices only
//!   the name's bytes.
//! - **Configuration-only edits.** An edit that touches no source but changes what the
//!   compiler says changes the next answer in that worktree only: a C# `.editorconfig`
//!   severity (the view staying on the shared base) and a `.csproj` property, a Go `go.mod`
//!   version and a `crosscut.toml` build tag, a TypeScript `tsconfig.json` `strict` flip.
//!
//! Each test holds `edit_tests::serial`, so the file adds one server load to the suite's
//! machine at a time.
//!
//! The fixtures are `tests/fixtures/overload`, `go-module` and `typescript-project`, copied
//! with a few files of each test's own and committed.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use crosscut_contracts::scope::WorkspaceId;
use crosscut_contracts::semantic::CheckoutChoice;
use crosscut_protocol::{
    METHOD_APPLY_EDIT, METHOD_DEFINITION, METHOD_DIAGNOSTICS, METHOD_PREPARE_RENAME,
    METHOD_REFERENCES, WorkspaceIdStr, dispatch,
};
use serde_json::{Value, json};

use crate::edit_tests::serial;
use crate::indexing_tests::cx;
use crate::indexing_tests::git_scratch::{Scratch, add_worktree, for_each_root, git};
use crate::shipped_servers_tests::{copy_tree, fixture, go_world, install, typescript_world};
use crate::shipped_tests::{CONNECTION, World, overload_fixture, write};

/// A first load on a cold machine; a warm one answers in seconds.
const LOAD: Duration = Duration::from_secs(180);

/// A combining mark after `e`, then a surrogate pair: one character each, two UTF-16 units
/// each, three and four bytes.
const NON_ASCII: &str = "/* e\u{301}😀 */";
const BOM: &str = "\u{feff}";

/// A repository of the fixture's `baseline/` and `extra` files, committed, and a worktree
/// of it beside it.
fn repository(scratch: &Scratch, from: &Path, extra: &[(&str, &str)]) -> (PathBuf, PathBuf) {
    let main = scratch.join("a");
    copy_tree(from, &main);
    for (file, text) in extra {
        write(&main, file, text);
    }
    git(&main, &["init", "-q"]);
    git(&main, &["config", "core.autocrlf", "false"]);
    git(&main, &["add", "-A"]);
    git(&main, &["commit", "-q", "-m", "baseline"]);
    let other = scratch.join("b");
    add_worktree(&main, &other, "b");
    (main, other)
}

/// One call through the dispatcher, retried while its worker loads.
fn call(world: &World, method: &str, params: Value) -> Value {
    let deadline = Instant::now() + LOAD;
    loop {
        let answer = dispatch(&*world.registry, &cx(), CONNECTION, method, params.clone())
            .unwrap_or_else(|e| panic!("{method} {params}: {e:?}"));
        let loading = answer["coverage"]["gaps"]
            .as_array()
            .is_some_and(|gaps| gaps.iter().any(|gap| gap["reason"] == "backend_loading"));
        if !loading || Instant::now() > deadline {
            return answer;
        }
        std::thread::sleep(Duration::from_millis(500));
    }
}

fn id(workspace: WorkspaceId) -> WorkspaceIdStr {
    WorkspaceIdStr(workspace)
}

/// Where the `nth` (from 0) `needle` in `text` starts, worked out apart from the service: its
/// byte offset, and its 1-based line and character column, a byte-order mark not counted.
fn at(text: &str, needle: &str, nth: usize) -> (u32, u32, u32) {
    let byte = text
        .match_indices(needle)
        .nth(nth)
        .unwrap_or_else(|| panic!("no {nth}th {needle}"))
        .0;
    let before = &text[..byte];
    let line_start = before.rfind('\n').map_or(0, |i| i + 1);
    let mut column = before[line_start..].chars().count();
    if line_start == 0 && text.starts_with(BOM) {
        column -= 1;
    }
    (
        byte as u32,
        before.matches('\n').count() as u32 + 1,
        column as u32 + 1,
    )
}

/// What a wire location must say for `needle` at `(byte, line, column)` in `file`.
fn located(file: &str, (byte, line, column): (u32, u32, u32), needle: &str) -> Value {
    let length = needle.len() as u32;
    let characters = needle.chars().count() as u32;
    json!({
        "kind": "workspace",
        "path": file,
        "range": {"start": byte, "end": byte + length},
        "lines": {"first": line, "last": line},
        "span": {
            "start": {"line": line, "column": column},
            "end": {"line": line, "column": column + characters},
        },
    })
}

/// A language's two files: `declaring` with a byte-order mark and the declaration of `name`
/// on its first line after [`NON_ASCII`]; `using` with two uses of it on one line, each after
/// that text, and an undefined `missing` after it on the next. Both in CRLF. Every `name` in
/// `using` is a reference.
struct Case {
    declaring: (&'static str, String),
    using: (&'static str, String),
    name: &'static str,
    new_name: &'static str,
    /// The diagnostic code an undefined name gets.
    undefined: &'static str,
}

impl Case {
    fn extra(&self) -> [(&str, &str); 2] {
        [
            (self.declaring.0, self.declaring.1.as_str()),
            (self.using.0, self.using.1.as_str()),
        ]
    }

    /// Definition, references, a diagnostic and a rename in `root`, each through the wire.
    fn check(&self, world: &World, workspace: WorkspaceId, root: &Path) {
        let (declaring, declaring_text) = (&self.declaring.0, &self.declaring.1);
        let (using, using_text) = (&self.using.0, &self.using.1);
        let declaration = at(declaring_text, self.name, 0);
        let uses: Vec<_> = (0..using_text.matches(self.name).count())
            .map(|nth| at(using_text, self.name, nth))
            .collect();

        // A definition asked by line and character column inside the last use, which has
        // the most non-ASCII text before it on its line.
        let (_, line, column) = *uses.last().unwrap();
        let answer = call(
            world,
            METHOD_DEFINITION,
            json!({"workspace_id": id(workspace), "path": using, "line": line,
                "column": column + 1}),
        );
        assert_eq!(answer["coverage"]["complete"], true, "{answer}");
        assert_eq!(
            answer["definitions"],
            json!([located(declaring, declaration, self.name)]),
            "definition of {}",
            self.name
        );

        // References, declaration included, asked at the declaration on the line after
        // the byte-order mark.
        let (_, line, column) = declaration;
        let answer = call(
            world,
            METHOD_REFERENCES,
            json!({"workspace_id": id(workspace), "path": declaring, "line": line,
                "column": column, "include_declaration": true}),
        );
        let mut found = answer["references"].as_array().unwrap().clone();
        found.sort_by_key(|location| {
            (
                location["path"].as_str().unwrap().to_owned(),
                location["range"]["start"].as_u64(),
            )
        });
        let mut expected = vec![located(declaring, declaration, self.name)];
        expected.extend(uses.iter().map(|&u| located(using, u, self.name)));
        expected.sort_by_key(|location| {
            (
                location["path"].as_str().unwrap().to_owned(),
                location["range"]["start"].as_u64(),
            )
        });
        assert_eq!(found, expected, "references of {}", self.name);

        // The undefined name's diagnostic, after the same text.
        let answer = call(
            world,
            METHOD_DIAGNOSTICS,
            json!({"workspace_id": id(workspace), "path": using}),
        );
        let undefined: Vec<_> = answer["diagnostics"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|d| d["code"] == self.undefined)
            .map(|d| d["location"].clone())
            .collect();
        assert_eq!(
            undefined,
            [located(using, at(using_text, "missing", 0), "missing")],
            "{answer}"
        );

        // A rename asked at the declaration: each edit located as the others are, and the
        // files' bytes changed in the name alone.
        let answer = call(
            world,
            METHOD_PREPARE_RENAME,
            json!({"workspace_id": id(workspace), "path": declaring, "line": line,
                "column": column, "new_name": self.new_name}),
        );
        let mut edits = Vec::new();
        for file in answer["files"].as_array().unwrap() {
            for edit in file["edits"].as_array().unwrap() {
                let mut location = json!({"kind": "workspace", "path": file["path"]});
                for key in ["range", "lines", "span"] {
                    location[key] = edit[key].clone();
                }
                assert_eq!(edit["old_text"], self.name, "{edit}");
                edits.push(location);
            }
        }
        assert_eq!(edits, expected, "the rename's edits: {answer}");
        let applied = call(
            world,
            METHOD_APPLY_EDIT,
            json!({"workspace_id": id(workspace), "plan_id": answer["plan_id"]}),
        );
        assert_eq!(applied["conflicts"], json!([]), "{applied}");
        for (file, text) in [(declaring, declaring_text), (using, using_text)] {
            assert_eq!(
                std::fs::read(root.join(file)).unwrap(),
                text.replace(self.name, self.new_name).as_bytes(),
                "{file}"
            );
        }
    }
}

/// Go has no declaration on a package clause's line but after a semicolon.
fn go_case() -> Case {
    Case {
        declaring: (
            "uni/decl.go",
            format!("{BOM}package uni; {NON_ASCII} func Target() int {{ return 1 }}\r\n"),
        ),
        using: (
            "uni/use.go",
            format!(
                "package uni\r\n\r\nvar _ = {NON_ASCII} Target() + {NON_ASCII} Target()\r\n\
                 var _ = {NON_ASCII} missing\r\n"
            ),
        ),
        name: "Target",
        new_name: "Größe",
        undefined: "UndeclaredName",
    }
}

#[test]
fn go_positions_after_non_ascii_text_are_characters_on_the_wire_and_splice_the_right_bytes() {
    let _serial = serial();
    for_each_root("unicode-go", |scratch| {
        let world = go_world(scratch);
        let case = go_case();
        let (main, _) = repository(
            scratch,
            &fixture("go-module").join("baseline"),
            &case.extra(),
        );
        let workspace = world.open(&main);
        case.check(&world, workspace, &main);
    });
}

fn typescript_case() -> Case {
    Case {
        declaring: (
            "src/decl.ts",
            format!("{BOM}{NON_ASCII} export function target(): number {{ return 1; }}\r\n"),
        ),
        using: (
            "src/use.ts",
            format!(
                "import {{ target }} from \"./decl\";\r\n\r\n\
                 export const n = {NON_ASCII} target() + {NON_ASCII} target();\r\n\
                 export const m = {NON_ASCII} missing;\r\n"
            ),
        ),
        name: "target",
        new_name: "größe",
        undefined: "2304",
    }
}

#[test]
fn typescript_positions_after_non_ascii_text_are_characters_on_the_wire_and_splice_the_right_bytes()
{
    let _serial = serial();
    for_each_root("unicode-typescript", |scratch| {
        let world = typescript_world(scratch);
        let case = typescript_case();
        let (main, _) = repository(
            scratch,
            &fixture("typescript-project").join("baseline"),
            &case.extra(),
        );
        install(&main);
        let workspace = world.open(&main);
        case.check(&world, workspace, &main);
    });
}

fn csharp_case() -> Case {
    Case {
        declaring: (
            "Decl.cs",
            format!(
                "{BOM}{NON_ASCII} internal static class Decl {{ public static int Target() => 1; }}\r\n"
            ),
        ),
        using: (
            "Use.cs",
            format!(
                "internal static class Use\r\n{{\r\n    \
                 public static int N = {NON_ASCII} Decl.Target() + {NON_ASCII} Decl.Target();\r\n    \
                 public static int M = {NON_ASCII} missing;\r\n}}\r\n"
            ),
        ),
        name: "Target",
        new_name: "Größe",
        undefined: "CS0103",
    }
}

#[test]
fn csharp_positions_after_non_ascii_text_are_characters_on_the_wire_and_splice_the_right_bytes() {
    let _serial = serial();
    for_each_root("unicode-csharp", |scratch| {
        let world = World::new(&scratch.path, true);
        let case = csharp_case();
        let (main, _) = repository(scratch, &overload_fixture().join("baseline"), &case.extra());
        let workspace = world.open(&main);
        case.check(&world, workspace, &main);
    });
}

/// The errors and warnings of `file`, through the wire, as `code severity`, sorted.
///
/// A definition is asked first and waited for: Roslyn registers pull diagnostics only once
/// it has loaded, and a diagnostics call before that is refused as unavailable instead of
/// answering as loading (reported to the lead; the worker lifecycle is another session's).
fn diagnostics(world: &World, workspace: WorkspaceId, file: &str) -> Vec<String> {
    call(
        world,
        METHOD_DEFINITION,
        json!({"workspace_id": id(workspace), "path": file, "line": 1}),
    );
    let answer = call(
        world,
        METHOD_DIAGNOSTICS,
        json!({"workspace_id": id(workspace), "path": file}),
    );
    assert_eq!(answer["coverage"]["complete"], true, "{file}: {answer}");
    let mut found: Vec<String> = answer["diagnostics"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|d| d["severity"] == "error" || d["severity"] == "warning")
        .map(|d| {
            format!(
                "{} {}",
                d["code"].as_str().unwrap_or("-"),
                d["severity"].as_str().unwrap()
            )
        })
        .collect();
    found.sort();
    found.dedup();
    found
}

/// Whether `workspace`'s last view is on a shared base, and its key.
fn placement(world: &World, workspace: WorkspaceId) -> (bool, String) {
    let (_, placed) = world.placed(workspace);
    (
        matches!(placed.checkout, CheckoutChoice::SharedBase(_)),
        placed.sharing_key.0,
    )
}

const LINT: &str = "internal static class Lint\n{\n    public static void M()\n    {\n        int unused;\n    }\n}\n";

/// C#: an `.editorconfig` severity raises a warning to an error and then hides it, in B
/// alone, with B's view on the shared base under A's key throughout, as the plan's C# plugin
/// entry says; deleting it restores the warning; then, B restored, a `.csproj` property makes
/// the warning an error, from B's own checkout. A answers the warning every time.
#[test]
fn csharp_configuration_only_edits_change_the_next_answer_in_that_worktree_only() {
    let _serial = serial();
    for_each_root("configuration-csharp", |scratch| {
        let world = World::new(&scratch.path, true);
        let (main, other) = repository(
            scratch,
            &overload_fixture().join("baseline"),
            &[("Lint.cs", LINT)],
        );
        let a = world.open(&main);
        let b = world.open(&other);
        let warning = ["CS0168 warning"];
        assert_eq!(diagnostics(&world, a, "Lint.cs"), warning);
        assert_eq!(diagnostics(&world, b, "Lint.cs"), warning);
        let shared = placement(&world, a);
        assert!(shared.0, "{shared:?}");

        let severity = |level: &str| {
            write(
                &other,
                ".editorconfig",
                &format!("root = true\n\n[*.cs]\ndotnet_diagnostic.CS0168.severity = {level}\n"),
            );
        };
        severity("error");
        assert_eq!(diagnostics(&world, b, "Lint.cs"), ["CS0168 error"]);
        assert_eq!(
            placement(&world, b),
            shared,
            "an .editorconfig keeps the base"
        );
        assert_eq!(diagnostics(&world, a, "Lint.cs"), warning);
        severity("none");
        assert_eq!(diagnostics(&world, b, "Lint.cs"), Vec::<String>::new());
        assert_eq!(placement(&world, b), shared);
        assert_eq!(diagnostics(&world, a, "Lint.cs"), warning);
        std::fs::remove_file(other.join(".editorconfig")).unwrap();
        assert_eq!(diagnostics(&world, b, "Lint.cs"), warning);

        // The dedicated server loads B as it is on disk, and Crosscut never restores a
        // user's checkout (ADR 0005 §2), so B is restored as its owner would. Unrestored, the
        // server answers no diagnostics at all, complete (a follow-up).
        let restored = std::process::Command::new("dotnet")
            .args(["restore", "--verbosity", "quiet"])
            .current_dir(&other)
            .status()
            .unwrap();
        assert!(restored.success());
        let project = std::fs::read_to_string(other.join("Probe.csproj")).unwrap();
        write(
            &other,
            "Probe.csproj",
            &project.replace(
                "</TargetFramework>",
                "</TargetFramework>\n    <WarningsAsErrors>CS0168</WarningsAsErrors>",
            ),
        );
        assert_eq!(diagnostics(&world, b, "Lint.cs"), ["CS0168 error"]);
        let own = placement(&world, b);
        assert!(!own.0 && own.1 != shared.1, "{own:?}");
        assert_eq!(diagnostics(&world, a, "Lint.cs"), warning);
    });
}

const RANGE_OVER_INT: &str =
    "package main\n\nfunc count() {\n\tfor i := range 3 {\n\t\t_ = i\n\t}\n}\n";
const MODE_DEFAULT: &str =
    "//go:build !extra\n\npackage main\n\nfunc mode() string { return \"default\" }\n";
const MODE_EXTRA: &str = "//go:build extra\n\npackage main\n\nfunc mode() int { return 1 }\n";
const USES_MODE: &str = "package main\n\nvar _ string = mode()\n";

/// Go: lowering `go.mod`'s version makes a range over an integer an error in B alone, and a
/// `crosscut.toml` server setting that adds a build tag makes the next call type-check the
/// tagged file instead of the untagged one, in B alone.
#[test]
fn go_configuration_only_edits_change_the_next_answer_in_that_worktree_only() {
    let _serial = serial();
    for_each_root("configuration-go", |scratch| {
        let world = go_world(scratch);
        let (main, other) = repository(
            scratch,
            &fixture("go-module").join("baseline"),
            &[
                ("app/count.go", RANGE_OVER_INT),
                ("app/mode_default.go", MODE_DEFAULT),
                ("app/mode_extra.go", MODE_EXTRA),
                ("app/uses_mode.go", USES_MODE),
            ],
        );
        let a = world.open(&main);
        let b = world.open(&other);
        let none = Vec::<String>::new();
        for workspace in [a, b] {
            assert_eq!(diagnostics(&world, workspace, "app/count.go"), none);
            assert_eq!(diagnostics(&world, workspace, "app/uses_mode.go"), none);
        }

        let module = std::fs::read_to_string(other.join("go.mod")).unwrap();
        write(&other, "go.mod", &module.replace("go 1.22", "go 1.21"));
        assert_eq!(
            diagnostics(&world, b, "app/count.go"),
            ["InvalidRangeExpr error"]
        );
        assert_eq!(diagnostics(&world, a, "app/count.go"), none);
        write(&other, "go.mod", &module);
        assert_eq!(diagnostics(&world, b, "app/count.go"), none);

        write(
            &other,
            "crosscut.toml",
            "[languages.go.server]\n\
             settings = { gopls = { buildFlags = [\"-tags=extra\"], diagnosticsTrigger = \"Save\" } }\n",
        );
        assert_eq!(
            diagnostics(&world, b, "app/uses_mode.go"),
            ["IncompatibleAssign error"]
        );
        assert_eq!(diagnostics(&world, a, "app/uses_mode.go"), none);
    });
}

const LOOSE: &str = "export function identity(x) {\n  return x;\n}\n";

/// TypeScript: turning `strict` off in B's `tsconfig.json` takes the implicit-any error away
/// from B's next answer, and turning it back on brings it back; A keeps it throughout.
#[test]
fn typescript_configuration_only_edits_change_the_next_answer_in_that_worktree_only() {
    let _serial = serial();
    for_each_root("configuration-typescript", |scratch| {
        let world = typescript_world(scratch);
        let (main, other) = repository(
            scratch,
            &fixture("typescript-project").join("baseline"),
            &[("src/loose.ts", LOOSE)],
        );
        install(&main);
        install(&other);
        let a = world.open(&main);
        let b = world.open(&other);
        let implicit_any = ["7006 error"];
        assert_eq!(diagnostics(&world, a, "src/loose.ts"), implicit_any);
        assert_eq!(diagnostics(&world, b, "src/loose.ts"), implicit_any);

        let config = std::fs::read_to_string(other.join("tsconfig.json")).unwrap();
        write(
            &other,
            "tsconfig.json",
            &config.replace("\"strict\": true", "\"strict\": false"),
        );
        assert_eq!(diagnostics(&world, b, "src/loose.ts"), Vec::<String>::new());
        assert_eq!(diagnostics(&world, a, "src/loose.ts"), implicit_any);
        write(&other, "tsconfig.json", &config);
        assert_eq!(diagnostics(&world, b, "src/loose.ts"), implicit_any);
    });
}
