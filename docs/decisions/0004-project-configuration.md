# ADR 0004 — Project configuration: one file per checkout

Status: **accepted**, 2026-11-20. Closes the design half of the plan's project-configuration follow-up (per-project server settings: which solution or workspace to load, arguments, settings added or removed; paths forced in or out of the walk by glob; one file, read through the plugin and walk contracts as data, keying semantic answers); gate A ([ADR 0003 §5](0003-semantic-workers.md#5-gates-moved-earlier)) needs its solution choice.

## Problem

A project cannot configure Crosscut. GameEngine configures its language server through a tracked `cclsp.json`: the solution Roslyn loads (`.lsp/Kiln.All.slnx`), extra arguments (`--autoLoadProjects 100`), environment (`Platform=AnyCPU`) and `workspace/configuration` answers. CBM reads a `.cbmexclude`. Crosscut has neither. A C# view has no way to pick a solution when a checkout holds several, and the walk cannot be told to drop a large asset tree Git tracks, or to keep a source file beneath a directory a plugin excludes (a TypeScript `bin/cli.ts` beneath `bin`).

## Decision

### 1. One file at the workspace root

`crosscut.toml` at the root of a workspace (the checkout a `WorkspaceId` names). Absent means defaults.

- Each checkout reads its own copy. A tracked file is in every worktree, as `cclsp.json` is. An untracked or ignored one is still read.
- The walk reads it from disk at the start of every pass. It is always listed in the walk and cannot be excluded, so an edit to it makes a new revision like any other file.
- A nested checkout's own `crosscut.toml` is not read. Patterns are relative to the workspace root and reach into nested checkouts.

TOML, because the file is written by hand and needs comments. Parsed with the `toml` crate into serde types.

### 2. Shape

```toml
[walk]
# gitignore syntax, relative to the workspace root, matched without regard to case.
exclude = ["Assets/", "**/*.Designer.cs"]
include = ["tools/bin/"]

[languages.csharp]
solution = ".lsp/Kiln.All.slnx"
build = ["GameEngine.slnx", "samples/*/*.slnx"]
inputs = ["**/project.kiln.json"]

[languages.csharp.server]
args = ["--autoLoadProjects", "100"]
environment = { DOTNET_PROCESSOR_COUNT = "4", DOTNET_GCConserveMemory = "7", MSBUILDDISABLENODEREUSE = "1", UseSharedCompilation = "false" }
settings = { "csharp|background_analysis.dotnet_analyzer_diagnostics_scope" = "openFiles" }
unset = []

[languages.typescript]
# The typescript package directory that chooses the server, relative to the workspace root.
typescript = "node_modules/typescript7"
```

- **`[walk]` belongs to the core.** `exclude` drops matching files beyond Git's ignore rules and the plugins' exclusions. `include` forces matching files in, past Git's ignore rules and plugin exclusions. Include wins over exclude, and both win over Git and the plugins: the file is the most specific statement of intent.
- **`[languages.<id>]` belongs to the plugin whose `LanguageId` is `<id>`.** The core checks only that the key names a registered plugin and passes the table to it as data. The plugin defines and validates its schema, so no code outside `plugins/` names a language. Each plugin's table holds what decides its semantic project context: the solution or project file for C#, what to build before a base loads and which further files are semantic inputs ([ADR 0005 §3–4](0005-csharp-worker.md#3-semantic-inputs)); the module or `go.work` folder and build flags for Go; for TypeScript, `typescript`, the directory of the `typescript` package whose version chooses the server and whose compiler or tsserver it runs, over the installed one ([ADR 0003 §2](0003-semantic-workers.md#2-per-language)); a path outside the workspace fails the pass, and one holding no `typescript` package makes the workspace's TypeScript answers unavailable, naming it.
- **`[languages.<id>.server]` is defined once, in `crates/lsp`,** for every plugin that describes its server with `LspServer`. `args` are appended to the plugin's arguments. `environment` overrides or adds variables. `settings` override or add `workspace/configuration` answers by section. `unset` removes sections the plugin would answer. The program cannot be set: the plugin names it and the operating system finds it on `PATH`. Whether a machine needs a different installation per project (a pinned server version, a tool outside `PATH`) is open; such a setting would be per machine, not in a tracked file.

### 3. Contracts

- `crates/contracts` gains `settings.rs`: `SettingValue` (a TOML-shaped value tree), `WalkSettings` (the two pattern lists), `ProjectSettings` (the walk settings and each plugin's table by `LanguageId`), `SettingsProblem` (a key beneath a table and what is wrong with it) and `SettingsReader`, which the indexer calls at the start of each pass. Contracts stay free of `toml` and `serde`; `crates/host` parses the file into these types.
- `LanguagePlugin::check_settings(&SettingValue) -> Vec<SettingsProblem>` validates a plugin's table when the file is read, so a typo is reported by the pass that reads it, not by the first semantic query.
- `TreeWalker::walk` and `SourceReader::tree` take a `Selection`: the plugins and the `WalkSettings`, which together decide what a listing includes. A base built from a Git tree lists what the walk lists, so it is keyed by the walk settings as well as by the trees and conversion hash ([ADR 0002 §7](0002-identity-transport-and-backends.md#7-index-storage-details)); otherwise what one key holds would depend on which worktree built it first. A view is still served from whichever sealed base leaves the smallest overlay, so worktrees whose settings differ by less than an overlay holds share a base. A workspace's first pass, and one after its `HEAD` moved, builds its own tree's base before choosing: otherwise a worktree opened clean at a new commit would take a sibling's base, and a project input that commit changed would put its semantic views on its own, unbuilt checkout.
- `ProjectDiscovery` methods and `ViewSpec` carry the plugin's table. The service hashes the table's canonical form into the view's `InputFingerprint`, so a changed table keys a new semantic answer and a changed walk section does not.

### 4. Matching

Patterns are matched with `gix`'s gitignore matcher (`gix-ignore`), so one syntax means one thing. Matching ignores case, as plugin exclusions do. A file matches a list when it, or a directory above it, matches; the file's own match decides first, so a `!` pattern takes a file beneath a matched directory back out of either list.

- The walk enters a directory it would otherwise skip (ignored by Git or excluded by a plugin) only when an `include` pattern can match beneath it: its leading literal segments agree with the directory's. A pattern gitignore matches at any depth (no slash before its end, or a leading `**`) enters every skipped directory, which costs what listing them costs.
- `exclude` is tested on every listed file and on every directory before it is entered. An excluded directory is not entered unless an `include` pattern, or a `!` pattern of `exclude`, can match beneath it.
- The tree reader decides each file of a tree the same way, so a base built from a tree lists what the walk of a clean checkout lists.
- A pattern gitignore syntax would not read as written is refused (§5): one that is blank, starts with `#` (a comment; `\#` matches a leading `#`), holds a line break or ends with white space.

### 5. A file that is wrong

A file that does not parse, has an unknown key in a core section, names a language no plugin declares, or that a plugin's `check_settings` rejects fails the pass with `InvalidArgument`, naming the file and the line of a syntax or core-section mistake, or the key of a plugin's. The workspace keeps its previous revision, and `workspace.status` reports the error until a pass reads a valid file. A workspace opened with a wrong file has no revision, and every query reports that error. Silently using defaults could index a tree the user meant to exclude, at the cost of minutes and gigabytes.

### 6. Trust

The file passes arguments and environment to a language server. Opening a repository already lets MSBuild, `go list` and tsserver plugins run that repository's code, so the file adds no step to that trust, and Crosscut asks for none.

## Consequences

- GameEngine replaces its `cclsp.json` server block with a `[languages.csharp]` table; gate A reads its solution from it.
- The walk and the tree reader change signature, and every caller is updated in the same change. Stored bases are keyed differently; an existing database is deleted, not migrated.
- The plan's follow-up about a declared tree dropping `bin/cli.ts` closes with `include`.

## Acceptance

- A checkout's `exclude` drops a tracked file from the walk and from the next revision; removing the pattern brings it back.
- `include = ["bin/cli.ts"]` lists a file beneath a plugin's tree exclusion, and one beneath a Git-ignored directory.
- A worktree that excludes more than an overlay holds gets the tree's base under its own settings, not a base keyed by the tree alone; a worktree with equal settings shares it.
- A file with a parse error, an unknown core key, an unknown language or a table its plugin rejects fails the pass with the line or key named; the previous revision keeps serving, status reports the error, and a workspace with no revision reports it on query.
- A checkout's `[languages.typescript] typescript` names the TypeScript that chooses its server either way past what is installed, and the tsserver typescript-language-server runs below 7; a path holding no TypeScript package makes its answers unavailable, naming it, and a path outside the checkout fails the pass, which `workspace.status` reports with the key (`tests/scenarios/typescript/installed_by_alias_or_setting.json`).
- A checkout's `[languages.csharp] solution` selects the solution its C# view loads, its `build` and `restore` lists prepare the base, its `copy` list brings untracked files into it ([ADR 0005 §4](0005-csharp-worker.md#4-the-base-checkout-and-its-build)), its `inputs` move a view that edits one to its own checkout, and its `additional_file_extensions` send a view's changed generator inputs to the worker as documents ([ADR 0005 §6](0005-csharp-worker.md#6-a-session-is-a-fork)) (all land with the C# query); a changed table changes the view's `InputFingerprint`.
