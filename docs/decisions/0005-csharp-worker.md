# ADR 0005 — The C# worker: one base solution, a fork per view

Status: **accepted**, 2026-11-21. Builds the C# backend that [gate A](../baseline/2026-11-20-gate-a.md) chose ([ADR 0003 §2](0003-semantic-workers.md#2-per-language)). Amends [ADR 0003](0003-semantic-workers.md): §1 (a C# base is a full checkout), §3 (a bounded warm after each load), §4 (a generated-document location, a not-searched gap, Crosscut extensions to the language-server protocol, a program shipped with the daemon). Amends [ADR 0004 §2](0004-project-configuration.md#2-shape) (`build`, `restore` and `inputs`).

## Problem

Gate A showed that one process holding a solution, warmed once and forked per worktree, answers as `roslyn-language-server` does at 83 to 249 MiB per worktree instead of a server each. The gate's worker was a measurement harness: it answered two hard-coded probes from a JSON plan. Milestone 2 needs a worker the daemon starts, keeps and talks to, behind the semantic contracts and without a second worker model beside `LspWorker`.

## Decision

### 1. A language server Crosscut ships, run by `LspWorker`

The worker is a .NET program in `plugins/csharp/worker`, built on `Microsoft.CodeAnalysis.Workspaces.MSBuild`. It speaks the language-server protocol, and the C# plugin describes it to the existing `LspWorker` as `Sessions::ListeningDaemon(Listen::LoopbackTcp)`: one process, one session per view, as gopls runs. `LspWorker` already does what a view needs: framing, cancellation, base-checkout overlays as open documents and watched-file events, revision-consistent states and retries, path mapping, pull diagnostics (the worker registers `textDocument/diagnostic` dynamically, as `LspWorker` expects), readiness and CPU classes. The worker implements only what Roslyn decides.

A purpose-built Rust worker speaking a private protocol was rejected: it would duplicate everything above, and the service would hold two worker models.

The protocol layer is a library, not hand-written: [OmniSharp.Extensions.LanguageServer](https://www.nuget.org/packages/OmniSharp.Extensions.LanguageServer/) (0.19.11, MIT). There is one server instance per accepted connection, over one shared workspace. The worker will answer more of the protocol as Crosscut adds operations, and OmniSharp already covers it.

Two of its defaults do not suit the worker, and configuration changes both:

- **Scheduling.** The scheduler makes requests wait, or cancels them with `ContentModified`, only when processing switches between `Serial` and `Parallel`. Before this setting, a `didChange` would have waited for a references search or cancelled it, where a fork keeps each request on its own snapshot. The worker:
  - sets `WithRequestProcessIdentifier` to classify every message as `Parallel`, so nothing waits and nothing is cancelled. With no switch left, `ContentModified` support has nothing to act on and stays at its default;
  - sets no `Concurrency` limit. A limit of n makes a message wait behind n requests in flight; OmniSharp takes 1 as no limit.

  Handlers still start in arrival order on the reader thread, so edits apply in order.
- **The request id.** Handlers do not see it, and `$/crosscut/coverage` must carry it (§8). The worker's `IActivityTracingStrategy`, which the router applies to each inbound request, stores the id where the handler reads it. Output goes through one channel, so a notification sent before the handler returns precedes the response.

Each of these choices has a worker test that fails when it is reverted: the identifier at OmniSharp's default, the concurrency at a limit of 2 or 3. If an upgrade, or a need configuration cannot meet, requires changing the library, Crosscut forks it into `plugins/csharp/worker/third_party` with its license and a `PATCHES.md`. Hand-writing the protocol over StreamJsonRpc was rejected: it would grow with every operation added.

The listener is on loopback, so any local process could connect and read the base, as with gopls ([ADR 0003 §2](0003-semantic-workers.md#2-per-language)); for a personal tool on one machine that is accepted.

### 2. One process per base solution

`CSharpPlugin::place` gives a view on a shared base the sharing key `fork` + repository + tree + conversion hash + the solution it loads + a hash of the canonical `[languages.csharp]` table without `server.settings` and `server.unset` (which are answered per session). The table holds `solution`, `build`, `restore`, `inputs`, and the `server` block's `args` and `environment`, which act on the process. The solution is in the key also when discovery chose it, since a process loads one. A view on its own checkout gets a key of its own. One process serves every view with that key. Two bases never share a process:

- generators and analyzers load into the process and cannot be unloaded, and two trees can carry different builds of the same generator;
- its private commit is then that base's cost, which the budget and `daemon.usage` report per repository.

The SDK is chosen by the tree's `global.json`, so the tree covers it. An SDK installed on the machine while a worker runs is picked up when the worker next starts.

`solution` names what the worker loads; when it is set it wins over the project anchor discovery would choose, and the dedicated fallback loads the same file.

A view whose semantic inputs changed is placed on its own checkout with the existing dedicated `roslyn-language-server` description, a process per view. That is the fallback; `--daemon-mode` is not used ([ADR 0003 §2](0003-semantic-workers.md#2-per-language)). The fallback loads the checkout as it is: Crosscut never builds or restores in a user's checkout, where it would race the agent's own builds and write their `obj`. A project that fails to load there is a gap in the answers it could have changed (§8). So is one whose `obj/project.assets.json` is missing or older than its project file or the package settings above it, which the dedicated server cannot report itself: a merge that adds a package or a project leaves such a checkout answering missing-type errors with complete coverage otherwise (`missing_from_checkout`, one `other` gap naming the projects). Preparing a worktree to load is the repository's own business; GameEngine's coordinator hook does it for each agent worktree (it copies the samples' plugin files and builds `Kiln.Generators`).

### 3. Semantic inputs

The plugin's `SemanticInputs` are the files that shape a load, matched without regard to case: `*.sln`, `*.slnx`, `*.slnf`, `*.csproj`, `*.shproj`, `*.projitems`, `*.props`, `*.targets`, `*.ruleset`, `*.rsp`, `global.json`, `nuget.config`, `packages.lock.json`, and every path the table's `inputs` patterns match. An overlay that changes, adds or deletes one makes `ViewBase::inputs_changed` true, and the view is placed on its own checkout: the plugin gives the same patterns as `read_from_disk`, so a deleted input, which the revision no longer lists, still counts. `crosscut.toml` is not an input: the table reaches the `InputFingerprint` as the view's settings ([ADR 0004 §3](0004-project-configuration.md#3-contracts)), what acts on the process is in the sharing key and the base's prepare steps (§2, §4), and `solution` chooses the anchor. An edit to its walk section or its comments, or an untracked copy with the same table, leaves the view on the shared base under the same key and fingerprint.

`[languages.csharp] inputs` (amends [ADR 0004 §2](0004-project-configuration.md#2-shape)) lists, in gitignore syntax, the further files a repository's MSBuild code or generators read from disk, which no fixed list can name: GameEngine's samples read `project.kiln.json` while their projects evaluate.

Files the loaded solution holds as documents are not inputs; the fork carries their changes (§6). The plugin's `language_id` takes `*.cs`, `.editorconfig` and `*.globalconfig`, so `LspWorker` sends those as documents. A repository's `AdditionalFiles` of other kinds, which generators read, are listed in `inputs` and so move a view that edits one to its own checkout; the plugin cannot know them before a load, and its description is static.

### 4. The base checkout and its build

The base is a `BaseCheckoutSpec` ([ADR 0003 §4](0003-semantic-workers.md#4-contracts)):

- `include` is the whole tree, which amends ADR 0003 §1's sparse checkout for C#. A C# build reads props, targets, `global.json`, `NuGet.config`, `.editorconfig` and repository files that no fixed list names. Each base costs a checkout of its tree plus its build output on disk; GameEngine's is measured when the first one is prepared. Sparse patterns are an optimisation for later.
- `prepare` runs `dotnet restore <solution>`, then `dotnet build <entry> -c Debug -m:<threads>` for each `build` entry, then `dotnet restore <entry>` for each `restore` entry, each list in the order written and each glob expanded in path order. A glob runs its step once for each file of the written tree it matches (`PrepareStep::each`), so the same tree and spec always run the same steps. Order matters. The solution is restored first because a restore rewrites the assets of every project in its graph: restored last, the solution re-restores in its own graph a project an entry already restored in its entry's graph, and GameEngine's `Coop.Game` then names engine projects beneath the plugin projects it references as built files, which the load reports as project references without metadata references. Restored first, it restores only what no entry covers, and each entry leaves its projects restored as its build saw them. GameEngine's samples bind to the engine's build output, and a sample's build runs the editor that build produced to generate the sample's plugin file. GameEngine's base builds the engine and then each sample: a sample only restored references plugin assemblies that were never built, and the load removes them as unresolved metadata references. The environment sets `MSBUILDDISABLENODEREUSE=1` and `UseSharedCompilation=false`, so no build node or compiler server outlives the step in the job.
- `copy` names untracked files that a slow build would generate and the load reads, such as a GameEngine sample's `.kiln/Kiln.Plugins.targets`, which a sample's build writes by running the editor. An entry is a relative path whose segments may hold `*` and `?`; a wildcard segment matches within itself without regard to case, a plain segment as the file system does, earlier segments name directories and the last a file, and `**` and `[` are refused, so a copy lists only the directories its segments name. When a view is planned, the service reads what the entries match in the view's own checkout (`BaseCheckouts::copies`) into the spec's `copied`. The base writes those bytes after the tree and before the first step, never over a path the tree wrote, and their path and bytes are in the base's key; their digest is appended to the sharing key, since one worker process serves one base. A checkout whose copies differ, or that has none yet, therefore gets its own base and worker, and one that gains the file moves to the base of a checkout with the same bytes, rather than every view on a tree keeping whatever the first checkout to ask had. The read happens on every semantic call that plans a view: on GameEngine, `samples/*/.kiln/Kiln.Plugins.targets` lists one directory, stats seven and reads six files of 13 KiB in all, about 230 µs, against calls of tens of milliseconds and more, so nothing is cached. A file that cannot be read fails the call with its path.
- The checkout is a linked worktree of its repository when the repository's `HEAD` commit has the checkout's tree: its `.git` holds that commit as a detached `HEAD` and a `commondir` naming the repository's common directory, and is not registered with the repository. A step that asks Git about its repository then gets the answer any worktree on that commit gets: GameEngine's build finds its ISPC compiler in the tool cache beneath `git rev-parse --git-common-dir`. Nothing Git does in the checkout changes the repository's worktree list, `HEAD` or index. When `HEAD` has moved to another tree the checkout has no `.git`, and such a step sees no repository rather than the wrong commit.

```toml
[languages.csharp]
solution = ".lsp/Kiln.All.slnx"
build = ["GameEngine.slnx", "samples/*/*.slnx"]
inputs = ["**/project.kiln.json"]
```

Or, without building the samples, copying the file their build would write from the worktree that asks:

```toml
[languages.csharp]
solution = ".lsp/Kiln.All.slnx"
build = ["src/Kiln.Editor/Kiln.Editor.csproj"]
inputs = ["**/project.kiln.json"]
copy = ["samples/*/.kiln/Kiln.Plugins.targets"]
```

The program stays fixed, consistent with the file never naming a program. The plugin checks that each `build` and `restore` entry is a relative path inside the workspace ending in a solution or project extension, or a glob that could match one; they may also name any MSBuild project (`.proj`), such as a repository's own layout step, since a prepare step only builds or restores it and no view loads it.

A base whose prepare step fails, such as the build of a commit that does not compile, is the tree's failure, not the worker's. The store remembers it for its key ([`DEFAULT_FAILED_KEPT`, ten minutes](../../crates/host/src/base.rs)) and answers it at once instead of building again, quoting the output's `: error ` lines with their paths relative to the checkout (its last 2 KiB when none). The service then places the view as one whose inputs changed, on the workspace's own checkout with the dedicated server, so answers keep coming from the workspace's files, each with an `other` gap naming the tree and quoting the failure; a failed base never counts toward giving the worker up. A commit that builds is a new tree and a new base, prepared on the next call, and its views move back to it. The cost is the own-checkout one: each worktree on a failing tree runs its own dedicated server, so eight such worktrees run eight, and each lapse of the failure pays the build again. A transient failure (a locked file, a network restore) also stands for the full period; nothing re-prepares the base in the background.

Trust: a build runs more of a repository's code than a design-time load does, namely its targets, `Exec` tasks, build events, analyzers and generators, on the tree of whichever commit a worktree is on. [ADR 0004 §6](0004-project-configuration.md#6-trust) already accepts that opening a repository runs its code, and Crosscut is a personal tool serving the user's own repositories, so a build needs no separate consent.

### 5. Loading and warming

The first session's `initialize` names the solution in `initializationOptions`. The process loads it once with `MSBuildWorkspace`, recording each `WorkspaceFailed` message. A session becomes ready when the load ends: the worker sends `crosscut/ready` to each session (`ReadyWhen::Notification`). A session that connects later receives it at once. A request that arrives before then waits for the load and is answered from it; `LspWorker` already marks an answer that straddles the end of loading as partial (`BackendLoading`). The load continues if the session that started it closes; it stops only with the process.

A load that fails sends `crosscut/failed` with the reason to every session (§8), which `LspWorker` maps to `Readiness::Failed`; the worker then closes the connections and exits, so `stopped` fires and the service's restart backoff applies. A project that fails to load, or an analyzer or generator that fails to load, fails nothing: it is a coverage gap in each answer it could have changed (§8).

After the load, the worker warms every project's compilation and declaration diagnostics, four projects at a time, once (amends [ADR 0003 §3](0003-semantic-workers.md#3-cpu), which otherwise allows no background work). Warming yields: it starts no further project while any request is in flight, so it does not run at a request's raised priority beyond the projects already started. It costs one load's compilations, 68 CPU-seconds for GameEngine in gate A, per worker start; the idle stop bounds how often. Unchanged projects share their compilation trackers across forks, so what warming or any session realises on the base is shared by every fork.

### 6. A session is a fork

Each session holds a `Solution` derived from the base and the session's current overlay; the base is never changed, and a change derives the session's next `Solution` from its previous one.

- `didOpen` and `didChange` of a base path: the new text on every document with that path (a linked file is in several projects), including additional and analyzer configuration documents.
- `didOpen` of a path absent from the base: `AddDocument` to each project whose directory is the deepest one containing the path, unless the path is beneath that project's `bin` or `obj`. A path no project contains is answered for as `OutsideProject`.
- A deleted base file arrives as a `workspace/didChangeWatchedFiles` deletion (`DeletedFile::WatchedFileDeleted`): `RemoveDocument`, without reading the disk. A creation event for a base path, which `LspWorker` sends when a view's change returns the file to its base bytes, restores the base document.
- A created or deleted `.editorconfig` or `*.globalconfig` adds or removes an analyzer-configuration document in every project at or beneath its directory.
- The `AdditionalFiles` a generator reads are documents of the session only for the extensions `[languages.csharp] additional_file_extensions` names (such as `[".hlsl", ".hlsli"]`); the plugin's `language_id` reads the view's table, and other non-source files stay semantic inputs read from the base. An edit of a base path changes its additional document. `didOpen` of one absent from the base adds an additional document to each project holding one of its extension in its directory, with a `is_global` analyzer configuration carrying that sibling's section of the project's MSBuild-generated `.editorconfig`, so `build_metadata` such as `KilnEngineShader` reaches the generator. The rule is the same directory and the same extension only, not the project's item globs: a new file in a subdirectory, or one whose only neighbours have another extension (an `.hlsl` beside only `.hlsli` files), is taken by no project. One no project takes is an `OutsideProject` gap, at most eight by path, in diagnostics and references.
- `didClose` returns the path to the base's text.
- A change to a document of a project whose build output another project loads as an analyzer or generator (a generator project of the solution, named in a `<Analyzer Include>` or a `ProjectReference` with `OutputItemType="Analyzer"`) compiles that project in the fork and emits it to memory; the consumers in that fork load the emitted image in place of the one built into the base from the base's source. Closing the change returns the base's. A generator project that does not compile in the fork leaves the base's build, and the answers carry an `OutsideProject` gap naming it. The base's build is not rebuilt, and another session is not affected.
- Messages arriving before the base has loaded are applied, in order, once it has.

A request runs on the session's `Solution` as it stood when the request arrived; `LspWorker` already orders a view's changes before its requests. Closing the session drops the fork.

### 7. Answers

Positions are UTF-16. The worker answers `textDocument/definition`, `textDocument/references` and `textDocument/diagnostic`, and further operations through the same contracts as they land. It answers as the language server does, as gate A required ([ADR 0003 §2](0003-semantic-workers.md#2-per-language)):

- diagnostics are the compiler's, with the project's diagnostic suppressors applied, plus the project's analyzers and the SDK's code-style analyzers where a project does not reference them; Hidden severity is not reported;
- references come from `SymbolFinder` over the session's solution, definitions and references alike, as `includeDeclaration` asks.

Cancellation stops the Roslyn call through its `CancellationToken`.

### 8. Crosscut extensions to the protocol

Standard LSP cannot say that a search was incomplete, that a location is in generated code, or that a load failed. `crosscut_lsp` gains extensions that a server Crosscut ships declares in its description (`LspServer::extensions`), so no language is named outside `plugins/`:

- **Coverage.** Before the response to a request, the server may send `$/crosscut/coverage` with the request's id and a list of gaps: reason, server path, detail. The server enqueues it before the response on the same connection, and the client's reader handles notifications in arrival order, so the gaps are recorded before the response is delivered. The session keeps them by request id only while that request is in flight: the entry is taken when the response arrives and dropped when the request is cancelled, times out or fails, and a notification for an id not in flight is ignored. The gaps join the answer's coverage, with paths translated by the view's `PathMap`.
- **Generated documents.** A location in a document a generator produced uses the URI `crosscut-generated:/<project>?generator=<type>&hint=<name>`: the project file's server path and the generator's assembly-qualified type and hint name, each percent-encoded. `LspWorker` returns it as `ResolvedFile::Generated` (below). To turn its range into a `ByteRange`, `LspWorker` asks `crosscut/generatedText` once per generated document per call, shares the text under the call's state key, and answers with a gap for a location whose text it cannot get.
- **Failure.** `crosscut/failed` with a reason marks every session `Readiness::Failed`.

The C# worker reports these gaps: a project that failed to load, or whose analyzer or generator failed to load, and could have held or changed results (`OutsideProject`, naming the project and the failure); a project that loaded without a core library reference, because its design-time build failed before resolving references (`OutsideProject`, with the load failures no project path names); a file no loaded project contains (`OutsideProject`); and a project that references the searched symbol's assembly as a built file outside the checkout, such as a package's or another repository's, so the search did not reach it (`NotSearched`). A built file beneath the checkout (the directory holding the solution and every loaded project) named for exactly one loaded project's assembly is that project's output, wherever it was copied: after the load the worker replaces the reference with a project reference, once per pair, unless that would close a cycle, and a link that fails leaves the load as built rather than failing it. The linked project compiles against the sibling's current source rather than the copy, so its diagnostics follow an edit of the sibling, as they would after a rebuild. GameEngine's samples reference the engine through copies in `Kiln.Editor`'s build output, which MSBuildWorkspace's own linking (a reference to a project's own output file) does not catch; linked, they bind to the engine's source, so an engine symbol's references, definitions and renames reach them. The build output must still exist for MSBuild to resolve the reference at all, which the base's `build` provides.

The fallback server declares no extensions; its generated locations (`roslyn-source-generated:`) are dropped with a gap, as today.

### 9. Launch and packaging

The worker is published by the Crosscut build into `csharp-worker/` beside `crosscutd`. `Launch::program` becomes a `Program`: `OnPath(name)`, found as today, or `Bundled(relative path)`. `ProcessHost::bundled_program(relative)` resolves a bundled path against the directory the daemon runs from, so `ProcessSpec` keeps an absolute `PathBuf` and contracts gain no operating-system type. A bundled program that is missing makes the view's operations `Unavailable`, naming the path. The worker appends its log to `worker.log` in the log directory `LspWorker` makes for each process (`--log-directory`), so a load's warnings outlive it. `scripts/check.ps1` requires the .NET SDK, and builds and tests the worker with the Rust workspace.

The worker runs on the .NET runtime it targets, with workstation non-concurrent GC, which its own runtime configuration sets, since the memory claims (§10) assume it. How much of the machine it may use is the project's choice, not the plugin's. A repository that runs many agents at once caps it in its `crosscut.toml`, under `[languages.csharp.server] environment` ([ADR 0004 §2](0004-project-configuration.md#2-shape)), as GameEngine's cclsp configuration did: `DOTNET_PROCESSOR_COUNT=4` and `DOTNET_GCConserveMemory=7`, plus `MSBUILDDISABLENODEREUSE=1` and `UseSharedCompilation=false` for the build processes a load starts. The plugin sets none of them. `MSBuildWorkspace`'s BuildHost runs the SDK the base's `global.json` selects. The worker ships the newest stable `Microsoft.CodeAnalysis` at least as new as the supported SDKs' compilers; an analyzer or generator built against a newer one fails to load and is reported as a gap (§8).

### 10. Resources

- `Launch::expected_bytes` is 256 MiB: the process and its BuildHost before loading.
- `first_view_bytes` is 1.75 GiB: GameEngine's 68-project solution held 1.6 GiB loaded, warmed and after its first answers.
- `later_view_bytes` is 256 MiB: gate A's forks cost 83 to 249 MiB.
- These are fixed estimates until a worker reports its measured cost per base.
- `WorkerPolicy`: 16 views, 4 concurrent requests, idle stop after 15 minutes. A restart loads from the prepared base without preparing again, and warms again.

Eight GameEngine worktrees on one tree claim 0.25 + 1.75 + 7 × 0.25 = 3.75 GiB of the 4 GiB semantic budget. A worktree on another tree shares a base while its overlay against it fits a batch, as the indexer chooses ([ADR 0002 §7](0002-identity-transport-and-backends.md#7-index-storage-details)); one further away gets the base of its own tree, with its own process and first-view claim. When claims exceed the budget, the service queues new views and stops idle workers as [ADR 0003](0003-semantic-workers.md#decision) decides; another repository's first C# view therefore waits for GameEngine's idle views to be evicted.

## Contracts

- `ResolvedFile::Generated(GeneratedDocument { project: WorkspacePath, generator: String, hint_name: String })`. Every consumer handles it:
  - `PathMap::resolve` and `LspWorker`'s `location_order`;
  - the service's answer stamping;
  - the wire schema and the TypeScript client's generated types;
  - MCP rendering.
- `SemanticWorker::generated_text(view, document, revision) -> SemanticResult<String>` returns the document's text at `revision`. It fails with `RevisionExpired` when the view has moved past that revision, as a cursor does, so a range from one revision is never read against another's text. A worker whose server declares no generated-document extension answers `Unavailable`.
- `GapReason::NotSearched`: a part of the view the search could have reached but, by the build's own structure, did not.
- `ProcessHost::bundled_program(relative) -> Option<PathBuf>`.
- `PrepareStep::each: Option<StepFiles { pattern, at }>`: the step runs once per file of the written checkout the pattern matches (whole path, case folded, `*` within a directory, `**/` across), in path order, with the file's path inserted into its arguments at `at`; part of the base checkout's identity.
- In `crates/lsp`:
  - `LspServer::extensions() -> Extensions { coverage, generated_documents, failure }`;
  - `Program::{OnPath, Bundled}` for `Launch::program`.
- The plugin's settings table travels with `ProjectDiscovery` and `ViewSpec`, and its canonical form is hashed into `InputFingerprint` ([ADR 0004 §3](0004-project-configuration.md#3-contracts)). `place` reads `solution`, `build`, `restore` and `inputs` from it.
- The C# plugin fills `SemanticInputs` (§3), and the service computes `ViewBase::inputs_changed` from them.

## Consequences

- The C# plugin describes two servers: the worker for views on a base, `roslyn-language-server` for views on their own checkout.
- GameEngine's eight worktrees fit the semantic budget on their own; a second repository's C# views compete with them (§10).
- A base costs a full checkout and a build on disk per tree.

## Acceptance

- The overload fixture: definition of the caller resolves to the base overload in one worktree and to an overload added only in the other, through one MCP connection, concurrently, with one worker process (plan scenario "Same connection, divergent worktrees").
- On GameEngine, prepared from its `crosscut.toml`: references and diagnostics equal a dedicated server's on a probe that samples do not use (`OperationException.InvalidParams`), in the base and in two worktrees with edits, one of which breaks a dependent project.
- References of an engine symbol that a sample uses reach the sample; a location in generated code is `Generated`, and its text at that revision is readable, and expired after a sync.
- A view that edits a `.csproj`, `Directory.Build.props` or a file matching `inputs` is served by the dedicated server on its own checkout; one that edits `.editorconfig` stays on the base and its diagnostics follow the edit.
- Two worktrees of one repository on trees more than a batch of files apart get two processes, and a second repository's view waits for or evicts the first's idle views within the budget.
- The worker's process tree, BuildHost included, appears in `daemon.usage` under its repository.
- A base whose load fails reports `Failed` with the reason, and the worker restarts under backoff.
- A project referencing a copy of a sibling project's built file beneath the checkout is searched by that project's references, completely (`tests/scenarios/csharp/built_file_references_reach_the_project.json`); one referencing a built file outside the checkout is reported `NotSearched` (`References_name_a_project_using_the_searched_one_as_a_built_file_outside_the_checkout_as_not_searched`).
- A project importing an untracked file that `copy` names loads with it on the shared base, and without `copy` the base lacks it (`tests/scenarios/csharp/copy_brings_untracked_files_into_the_base.json`).
- A committed tree whose base does not build answers from the workspace's own files with a gap quoting the compiler's error, the worker is not given up, and a commit that builds moves the view back to a prepared base (`tests/scenarios/csharp/a_base_that_does_not_build_answers_from_the_worktree.json`; the store's standing failure in `a_failed_prepare_step_leaves_nothing_and_stands_until_it_lapses`).
- A view's added `.hlsl`, of an extension `additional_file_extensions` names, feeds the project's generator with its sibling's metadata, its removal takes the generated name away, and one with no sibling is a gap (`An_added_additional_file_feeds_generators_with_its_siblings_metadata`); without the setting the file is never sent (`tests/scenarios/csharp/additional_file_extensions_send_generator_inputs.json`).
- A project's analyzers and generators load from shadow copies, so a build may overwrite the files a loaded project names, such as a game's generator in the engine's output (`A_loaded_projects_analyzer_and_built_file_outside_the_checkout_can_be_rebuilt`).

## Risks

- Forks are measured after narrow queries ([plan follow-up](../../plan.md#follow-ups)). Wide queries in many forks of a low-level edit approach a compilation set per fork; the service's claims then understate them until measured.
- The worker's first idle minute after warming took 6.2 CPU-seconds in gate A, unexplained.
- An added file joins the deepest containing project. A project with explicit `Compile` items, or linked files elsewhere, gets it wrong; the answer is still from a consistent fork, but may miss or misplace that file.
- A repository input that `inputs` does not list is answered from the base's bytes. The fixed list covers the files MSBuild itself reads to evaluate projects; resources (`*.resx`), Razor files and other files a project's targets or generators read are left to `inputs`.
- Generators that read files by path read the base checkout's paths ([ADR 0003 Risks](0003-semantic-workers.md#risks)).
