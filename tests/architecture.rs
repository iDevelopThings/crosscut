//! Exercise the workspace dependency graph through the normal Cargo test entry point.

#[cfg(windows)]
#[test]
fn workspace_respects_architecture_boundaries() {
    let output = std::process::Command::new("pwsh")
        .current_dir(env!("CARGO_MANIFEST_DIR"))
        .args([
            "-NoProfile",
            "-NonInteractive",
            "-File",
            "scripts/check-boundaries.ps1",
        ])
        .output()
        .expect("PowerShell 7 (pwsh) is required to check the workspace dependency graph");

    assert!(
        output.status.success(),
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

/// Words that name a language or its backend.
const FORBIDDEN: &[&str] = &[
    "csharp",
    "c#",
    "roslyn",
    "dotnet",
    "typescript",
    "tsserver",
    "tsconfig",
    "gopls",
    "golang",
];

/// One offence per line of `text` that names a forbidden word, labelled with `relative`.
fn language_offences(relative: &str, text: &str) -> Vec<String> {
    let text = text.to_lowercase();
    let mut offences = Vec::new();
    for (number, line) in text.lines().enumerate() {
        if let Some(word) = FORBIDDEN.iter().find(|word| line.contains(**word)) {
            offences.push(format!("{relative}:{}: names `{word}`", number + 1));
        }
    }
    offences
}

/// File extensions that identify a language, each written with its leading dot.
const LANGUAGE_EXTENSIONS: &[&str] = &[
    ".cs", ".csproj", ".sln", ".slnx", ".ts", ".tsx", ".mts", ".cts", ".js", ".jsx", ".mjs",
    ".cjs", ".go", ".py", ".java",
];

/// Project and manifest file names that identify a language or its toolchain.
const LANGUAGE_MANIFESTS: &[&str] = &[
    "tsconfig.json",
    "package.json",
    "go.mod",
    "go.work",
    "global.json",
    "pom.xml",
    "pyproject.toml",
];

/// The string literals of `text` as `(line the literal starts on, content)`. Comments and
/// character literals are skipped. `toml` selects TOML syntax (`#` comments, `'...'` literal
/// strings) over Rust syntax (`//` and `/* */` comments, raw strings, lifetimes).
fn string_literals(text: &str, toml: bool) -> Vec<(usize, String)> {
    let chars: Vec<char> = text.chars().collect();
    let at = |i: usize| chars.get(i).copied().unwrap_or('\0');
    let is_ident = |c: char| c.is_alphanumeric() || c == '_';
    let mut found = Vec::new();
    let mut line = 1;
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        match c {
            '\n' => line += 1,
            '#' if toml => {
                while i + 1 < chars.len() && chars[i + 1] != '\n' {
                    i += 1;
                }
            }
            '/' if !toml && at(i + 1) == '/' => {
                while i + 1 < chars.len() && chars[i + 1] != '\n' {
                    i += 1;
                }
            }
            '/' if !toml && at(i + 1) == '*' => {
                i += 2;
                while i < chars.len() && !(chars[i] == '*' && at(i + 1) == '/') {
                    if chars[i] == '\n' {
                        line += 1;
                    }
                    i += 1;
                }
                i += 1;
            }
            '\'' if toml => {
                let start = i + 1;
                i = start;
                while i < chars.len() && chars[i] != '\'' && chars[i] != '\n' {
                    i += 1;
                }
                found.push((line, chars[start..i].iter().collect()));
            }
            '\'' => {
                // A character literal is skipped whole so a quote inside it opens nothing; a
                // lifetime has no closing quote and is left alone.
                if at(i + 1) == '\\' {
                    i += 2;
                    while i < chars.len() && chars[i] != '\'' {
                        i += 1;
                    }
                } else if at(i + 2) == '\'' {
                    i += 2;
                }
            }
            'r' if !toml && !is_ident(if i == 0 { ' ' } else { chars[i - 1] }) && {
                let mut j = i + 1;
                while at(j) == '#' {
                    j += 1;
                }
                at(j) == '"'
            } =>
            {
                let mut hashes = 0;
                i += 1;
                while chars[i] == '#' {
                    hashes += 1;
                    i += 1;
                }
                let (start, start_line) = (i + 1, line);
                i = start;
                while i < chars.len()
                    && !(chars[i] == '"' && (1..=hashes).all(|k| at(i + k) == '#'))
                {
                    if chars[i] == '\n' {
                        line += 1;
                    }
                    i += 1;
                }
                found.push((
                    start_line,
                    chars[start..i.min(chars.len())].iter().collect(),
                ));
                i += hashes;
            }
            '"' => {
                let (start, start_line) = (i + 1, line);
                i = start;
                while i < chars.len() && chars[i] != '"' {
                    if chars[i] == '\\' && !toml {
                        i += 1;
                    }
                    if at(i) == '\n' {
                        line += 1;
                    }
                    i += 1;
                }
                found.push((
                    start_line,
                    chars[start..i.min(chars.len())].iter().collect(),
                ));
            }
            _ => {}
        }
        i += 1;
    }
    found
}

/// What a literal names, if it is a language file type: the whole literal is a bare extension
/// (`"cs"`), or a path-like piece of it ends in a dotted extension (`"*.cs"`, `"app/x.csproj"`)
/// or is a manifest name (`"tsconfig.json"`, `"sub/go.mod"`). Ordinary words and prose are not.
fn literal_language_token(literal: &str) -> Option<String> {
    let literal = literal.to_lowercase();
    if LANGUAGE_EXTENSIONS.iter().any(|ext| literal == ext[1..]) {
        return Some(literal);
    }
    literal
        .split(|c: char| !(c.is_alphanumeric() || matches!(c, '.' | '_' | '-')))
        .find_map(|piece| {
            LANGUAGE_EXTENSIONS
                .iter()
                .find(|ext| piece.ends_with(**ext))
                .or_else(|| {
                    LANGUAGE_MANIFESTS
                        .iter()
                        .find(|manifest| piece == **manifest)
                })
                .map(|token| (*token).to_owned())
        })
}

/// One offence per string literal in `text` that names a language's file extension or project
/// file, labelled with `relative`. This is the likeliest way core code would branch on a
/// language without ever writing its name, so [`language_offences`] cannot see it.
fn literal_offences(relative: &str, text: &str) -> Vec<String> {
    string_literals(text, relative.ends_with(".toml"))
        .into_iter()
        .filter_map(|(line, literal)| {
            literal_language_token(&literal)
                .map(|token| format!("{relative}:{line}: literal names `{token}`"))
        })
        .collect()
}

/// Every offence in one file of first-party non-plugin code.
fn scan_offences(relative: &str, text: &str) -> Vec<String> {
    let mut offences = language_offences(relative, text);
    offences.extend(literal_offences(relative, text));
    offences
}

/// Code outside `plugins/` never names a language or its backend, nor a language's file
/// extension or project file.
///
/// Scanned: every `.rs` and `.toml` file under `crates/`, `apps/`, `src/`, `tests/` and
/// `clients/`, which together are all first-party code outside `plugins/`. `plugins/` is the
/// one place a language may be named. Not scanned: `scripts/` (PowerShell tooling around the
/// C# oracle fixture) and `docs/`, which are not shipped code; TypeScript under `tests/` and
/// `clients/`, because the scan reads Rust and TOML only; and the fixture projects under
/// `tests/fixtures/`, whose job is to be a project of some language.
#[test]
fn core_crates_do_not_name_a_language() {
    // Exempt by exact path, so a new file is scanned until someone names it here.
    const EXEMPT: &[&str] = &[
        // The daemon's plugin registration list and manifest compose the plugins by name.
        "apps/daemon/Cargo.toml",
        "apps/daemon/src/plugins.rs",
        // The shipped plugins over the daemon's real parts, which name what they compose.
        "apps/daemon/src/shipped_tests.rs",
        "apps/daemon/src/isolation_tests.rs",
        "apps/daemon/src/edit_tests.rs",
        "apps/daemon/src/restart_tests.rs",
        "apps/daemon/src/scenario_tests.rs",
        // Graph reads and analyses over the shipped plugins' real rules, naming their files.
        "apps/daemon/src/read_bounds_tests.rs",
        "apps/daemon/src/analysis_layer_tests.rs",
        "apps/daemon/src/analysis_scale_tests.rs",
        // The real daemon binary renaming in a Go fixture, whose server it names.
        "apps/daemon/tests/edit_recovery.rs",
        // This file defines the forbidden words and literals, and its controls contain them.
        "tests/architecture.rs",
    ];
    // Fixture projects are inputs written in a foreign language, not code of ours.
    const EXEMPT_DIRS: &[&str] = &["tests/fixtures/"];

    fn visit(dir: &std::path::Path, files: &mut Vec<std::path::PathBuf>) {
        for entry in std::fs::read_dir(dir).expect("readable source directory") {
            let path = entry.expect("directory entry").path();
            if path.is_dir() {
                if !matches!(
                    path.file_name().and_then(|n| n.to_str()),
                    Some("node_modules" | "target")
                ) {
                    visit(&path, files);
                }
            } else if matches!(
                path.extension().and_then(|e| e.to_str()),
                Some("rs" | "toml")
            ) {
                files.push(path);
            }
        }
    }

    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    let mut files = Vec::new();
    for dir in ["crates", "src", "apps", "tests", "clients"] {
        visit(&root.join(dir), &mut files);
    }
    assert!(files.len() > 10, "the scan found too few files to be real");

    let mut offences = Vec::new();
    for file in files {
        let relative = file
            .strip_prefix(root)
            .expect("file under the root")
            .to_string_lossy()
            .replace('\\', "/");
        if EXEMPT.contains(&relative.as_str())
            || EXEMPT_DIRS.iter().any(|dir| relative.starts_with(dir))
        {
            continue;
        }
        let text = std::fs::read_to_string(&file).expect("UTF-8 source");
        offences.extend(scan_offences(&relative, &text));
    }
    assert!(offences.is_empty(), "{}", offences.join("\n"));
}

/// Negative control for [`core_crates_do_not_name_a_language`]: the scan it runs rejects a
/// file that names a language, in any case and mid-line, and accepts one that does not.
/// (This file is exempt from the scan by path, so the words below are not offences.)
#[test]
fn the_language_scan_rejects_a_file_naming_a_language_and_accepts_a_neutral_one() {
    let named = "fn route() {}\n// start the RoslynHost here\nlet x = 1;\nlet y = \"C#\";\n";
    assert_eq!(
        language_offences("crates/x/src/lib.rs", named),
        vec![
            "crates/x/src/lib.rs:2: names `roslyn`".to_owned(),
            "crates/x/src/lib.rs:4: names `c#`".to_owned(),
        ]
    );

    let neutral = "fn route(plugin: &dyn LanguagePlugin) {}\n// the plugin decides\n";
    assert_eq!(
        language_offences("crates/x/src/lib.rs", neutral),
        Vec::<String>::new()
    );
}

/// Negative control for the literal half of the scan: each class of literal is rejected, and
/// near misses are not.
#[test]
fn the_literal_scan_rejects_extension_and_manifest_literals_and_accepts_near_misses() {
    let offending = [
        ("dotted extension", "let a = \".cs\";", "`.cs`"),
        ("dotted project", "p.ends_with(\".csproj\");", "`.csproj`"),
        ("dotted in a glob", "let a = \"src/**/*.tsx\";", "`.tsx`"),
        ("dotted, upper case", "let a = \".SLN\";", "`.sln`"),
        ("bare extension", "match e { \"cs\" => 1, _ => 0 }", "`cs`"),
        ("bare extension, ts", "let a = \"ts\";", "`ts`"),
        ("bare extension, go", "let a = \"go\";", "`go`"),
        (
            "manifest",
            "dir.join(\"tsconfig.json\");",
            "`tsconfig.json`",
        ),
        ("manifest, go", "let a = \"go.mod\";", "`go.mod`"),
        (
            "manifest in a path",
            "let a = \"web/package.json\";",
            "`package.json`",
        ),
        ("raw string", "let a = r#\".jsx\"#;", "`.jsx`"),
        ("TOML", "name = \"go.work\"", "`go.work`"),
    ];
    for (label, line, token) in offending {
        let file = if label == "TOML" {
            "x/Cargo.toml"
        } else {
            "x/lib.rs"
        };
        let found = literal_offences(file, &format!("fn f() {{}}\n{line}\n"));
        assert_eq!(
            found.len(),
            1,
            "{label} not rejected exactly once: {found:?}"
        );
        assert!(
            found[0].starts_with(&format!("{file}:2: literal names {token}")),
            "{label}: {found:?}"
        );
    }

    let neutral = [
        "let a = \"docs\";",
        "let a = \".git\";",
        "let a = \".github\";",
        "let a = \".gitmodules\";",
        "let a = \".json\";",
        "let a = \"Cargo.toml\";",
        "let a = \"go ahead\";",
        "let a = \"package\";",
        "let a = \"cargo test\";",
        "let ts_count = 3; let go = 4; let cs = 5;",
        "let a = 'c'; let b = '\"'; let c: &'static str = \"ok\";",
        "// the \".cs\" extension appears only in a comment\nlet a = 1;",
        "/* \"go.mod\" in a block comment */ let a = 1;",
        "let a = \"a sentence that ends.\";",
    ];
    for line in neutral {
        assert_eq!(
            literal_offences("x/lib.rs", line),
            Vec::<String>::new(),
            "accepted line was rejected: {line}"
        );
    }
    assert_eq!(
        literal_offences("x/Cargo.toml", "# \"go.mod\"\nname = \"crosscut\"\n"),
        Vec::<String>::new()
    );

    // A literal reports the line it starts on, and the line count survives escapes, a
    // multi-line string and a block comment before it.
    let text =
        "let a = \"x\\\"y\";\n/* a\nb */\nlet s = \"line one\nline two\";\nlet t = \".go\";\n";
    assert_eq!(
        literal_offences("x/lib.rs", text),
        vec!["x/lib.rs:6: literal names `.go`".to_owned()]
    );
}
