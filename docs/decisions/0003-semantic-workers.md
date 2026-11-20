# ADR 0003 — Semantic workers: one base, many overlays

Status: **accepted**, 2026-11-19. Replaces the strategy table of ADR 0002 section 5. Inputs: the [baseline](../baseline/2026-11-19.md) and the backend research of 2026-11-19 (Roslyn, gopls, TypeScript; summarised under Evidence).

## Problem

One language server per worktree costs 0.5 to 1.1 GiB each and its own CPU: its own project load, its own file watcher over the whole tree, its own background analysis. Eight GameEngine worktrees on dedicated Roslyn servers need 5.6 to 8.8 GiB against a 4 GiB budget, and 10 to 12 s of load each. Sibling worktrees are nearly identical, and the store already describes every worktree as a shared base plus an overlay of at most 1,024 files ([ADR 0002 §7](0002-identity-transport-and-backends.md)). The semantic side should be built on the same fact.

## Decision

### 1. The unit of semantic work is a base, not a worktree

A semantic worker loads a **base**: one repository tree with one set of semantic inputs. Every worktree whose semantic inputs equal the base's is served as an **overlay** on that base: its differing files, from `Snapshot::differences`, applied as in-memory documents. The base is never the user's checkout. The service materialises it as a **Crosscut-owned, sparse checkout** of the base tree whose source files never change (sparse patterns the plugin declares: sources plus semantic inputs, no assets), prepared once by plugin-declared steps (restore, build where a project needs build output). It lives under the daemon's data directory, is keyed by what determines its bytes and preparation (repository, tree, conversion settings and the plugin's checkout spec), and is deleted a grace period after no view uses it. A backend may still write build state beneath it, as design-time builds write `obj` files.

Consequences:

- Every unchanged file has the same path in every view, so whatever a backend caches by path is shared: Roslyn syntax trees and compilations across forks, gopls's content-and-URI keyed packages, TypeScript's document registry.
- The base never changes on disk, so no server watches anything. All change arrives from Crosscut as overlay edits.
- Locations are translated at the worker boundary: a base path that the view's overlay does not replace maps to the same workspace path; an overlay document maps to itself.
- A worktree whose semantic inputs differ from every base (an edited `.csproj`, `go.mod`, `tsconfig`, lockfile) gets its own base. That is a full load, accounted as one.

### 2. Per language

| | Base load | Overlay per worktree | Fallback |
|---|---|---|---|
| **C#** | A Crosscut .NET worker on the Roslyn Workspaces API (`MSBuildWorkspace`) loads the base solution and warms compilations. | A forked immutable `Solution`: `WithDocumentText`, `AddDocument`, `RemoveDocument`. Unchanged trees and compilations are shared; an edit recompiles its project and dependents, lazily. | A `roslyn-language-server` per view on its own checkout. Whether `--daemon-mode` sessions could replace it is open: they share only the runtime and metadata, the daemon detaches from the process that starts it, which defeats per-view accounting, and its session handshake is internal. Gate A decides. |
| **Go** | One Crosscut-owned `gopls serve -listen=127.0.0.1:<port>` per machine, with a shared `GOPLSCACHE`. | One session per worktree, rooted at the base checkout, with the overlay sent as open documents (`didOpen`, including files absent from the base; a deleted file becomes a one-line `package` clause). Package keys hash URI and content, so unchanged packages hit the same memo and file cache in every session. | One session per worktree rooted at the worktree itself. |
| **TypeScript ≥ 7** | `tsc --lsp`, rooted at the base. | One process per worktree, overlay as open documents. Starting is cheap. | — |
| **TypeScript < 7** | `typescript-language-server` with the workspace's TypeScript, rooted at the base. | One process per worktree, overlay as open documents, `node_modules` from the base. | One process per worktree rooted at the worktree. |

Each row's sharing is a hypothesis until its gate passes (section 5). The contract supports all of them and the fallbacks, so a failed gate changes a plugin's placement data, not the service.

### 3. CPU

- **Servers do not watch files.** The base's sources never change, and every client declares `workspace/didChangeWatchedFiles` with dynamic registration, so servers that honour it (Roslyn, gopls) start no watcher of their own. Crosscut's one watcher per active checkout feeds the changes, as document edits and watched-file events. typescript-language-server 4.4.0 does not support client watch events, so its tsserver keeps its own watchers; gate C measures what they cost.
- **No background analysis.** Diagnostics are computed when asked, for the scope asked: Roslyn's analysis scopes set to `openFiles`, so only documents a request opened are analysed; gopls's diagnostics triggered by a save the worker sends only when diagnostics are asked for (its initial workspace load still diagnoses once); the TypeScript server's push diagnostics for the opened documents, which carry no version and arrive only when a file's diagnostics change, so they are always reported as partial (last published), never as current or clean. Gate C checks whether the server's `typescript.tsserverRequest` passthrough to tsserver's synchronous diagnostics commands gives exact results per revision instead.
- **Lazy start, idle stop.** Graph-only traffic starts no worker. A worker stops after an idle period and restarts from the base checkout, which is already prepared. Views close on detach.
- **Scheduling.** Workers run in their job at below-normal priority with Windows efficiency mode (EcoQoS) while loading or idle, and at normal priority while an interactive request is in flight. Thread counts are capped per worker (`DOTNET_PROCESSOR_COUNT`, `GOMAXPROCS`) from plugin data. A job CPU weight keeps one repository's load from starving another's queries.
- **Coalescing.** Identical requests (same view revision, operation and arguments) share one backend call, and answers are cached under that key, since a revision never changes.

### 4. Contracts

In `crates/contracts`, free of transport and operating-system types:

- `Snapshot::base` returns a `SnapshotBase`: the base map and the Git tree (`TreeId`) it was built from, when it was built from one.
- `ViewSpec::base` carries a `ViewBase`: the tree, and whether any of the view's differences is a semantic input.
- `SemanticBackend::place` returns a `Placement` with a `CheckoutChoice` (`Own`, or `SharedBase` with a `BaseCheckoutSpec` of sparse patterns and `PrepareStep`s) and two claims: `first_view_bytes` for a view whose checkout the worker has not loaded, `later_view_bytes` for a further view on one it has.
- `SnapshotBase` and `ViewBase` carry the base's conversion settings hash, the value `BlobKey::conversion` carries, and `ViewBase::inputs_changed` also covers files matching the new `SemanticInputs::read_from_disk` patterns (files a backend reads from disk rather than as documents). `host::BaseCheckouts::acquire` makes one checkout per (repository, tree, conversion settings, spec), coalescing concurrent requests, and keeps it for a grace period, at least the longest worker idle stop, after the last `BaseCheckout` reference drops. A `BaseCheckout` reports its repository, tree and conversion, and `open_view` refuses one that does not match the view.
- `SemanticWorker::open_view` receives a `ViewSource`: `Own`, holding the checkout's `CheckoutActivity`, or `Base` holding the checkout. A backend on its own checkout reads unopened files from disk, which can run ahead of the view's revision; only the service, which owns the watcher and the revisions, knows when it has. `CheckoutActivity::changed_after(revision)` reports it, and the worker marks every answer it makes while it holds partial with `GapReason::CheckoutChanged`. Its documentation fixes what the service implements: changes count for files the backend may read (indexed files, semantic inputs, generated roots, `read_from_disk` patterns) and not for the Git directory or excluded build output; they count from the start of the revision's capture and as soon as the raw watcher event arrives, before debouncing; the answer for a revision never clears except by a completed rescan that finds nothing changed; and the service publishes a revision after every counted change, so a synced view answers complete again. Base checkouts never change, so `Base` carries none. The worker translates every location it returns with a `PathMap` rooted where it pointed its backend, and drops locations in files the view deleted. `sync_view` stays on one base; a change of base or inputs is a close and reopen.
- `SemanticWorker::policy` returns a `WorkerPolicy` (views, concurrent requests, idle stop) that the service enforces with a fair queue per worker. `SemanticWorker::stopped` resolves when the worker can serve nothing more, so the service restarts it and reopens its views.
- `ProcessSpec::cpu` sets a `CpuClass` (`Interactive`, `Background`) and `ManagedProcess::set_cpu_class` moves the whole tree. Workers run `Background` and are raised only while they serve an interactive request.

In `crates/lsp`, which plugins may use: the `LspServer` trait a plugin implements to describe its server as data: `language`, `launch` (program, arguments built from `ArgPart`s, environment, expected commit, `threads`), `sessions` (`ProcessPerView` or `ListeningDaemon`), `policy`, `position_encoding`, `initialization_options` and `after_initialized` notifications per view, `configuration` answers per view, `ready_when`, `diagnostics` (`Pull`, `PushAfterChange`, `PushAfterSave` where the worker sends `didSave` only when diagnostics are asked for, or `PushUnversioned`, whose results are always reported as partial: what was last published once a settling time has passed), `deleted_file`, `accepts_base_checkout`, `language_id` (`None` for a file the server does not take as a document) and `shutdown_grace`. Per-view values receive a `ViewContext` holding the view's spec and its `PathMap`. Also `validate`, for a description's consistency, and `file_uri`. The generic worker that runs any description, `LspWorker`, is built: see the plan's **Language-server worker** section. The C#, Go and TypeScript plugins each describe their first server in `server.rs`: a dedicated `roslyn-language-server` (the gate A comparison and the fallback for changed inputs), a `gopls serve` daemon with a session per view, and `typescript-language-server` per view.

### 5. Gates, moved earlier

Each runs on GameEngine, Tracker or the coordinator with the [baseline harness](../../scripts/baseline/baseline.py), extended, against the baseline numbers.

- **Gate A (C#), before the C# query in milestone 2.** Base solution loaded once and warmed; eight forks, each with five edits at realistic depths (a leaf project, a mid-level project, `Kiln.Foundation`); references and diagnostics in each. Pass: answers equal a dedicated `roslyn-language-server` on the same checkout, and the marginal private commit per fork is under 300 MiB except for `Kiln.Foundation` edits, whose cost is recorded. Also measure `--daemon-mode` sessions as the fallback's cost.
- **Gate B (Go), milestone 2 rather than 4.** One daemon, 1, 2, 4 and 8 sessions all rooted at the base with small overlays, against the same sessions rooted at separate worktrees. Pass: each session after the first adds under a quarter of a standalone server (about 125 MiB).
- **Gate C (TypeScript), milestone 2 rather than 4.** One process per worktree rooted at the base with overlays, against processes rooted at the worktrees. This measures load time and correctness more than memory, since processes do not share.
- **CPU.** For each, CPU seconds during load and during a 60 s idle period after it, with and without watchers and background analysis.

### 6. Testing

- **Unit and contract tests** drive `crates/lsp` against a scripted fake language server: run in-process by a fake process host, speaking real framing over operating-system pipes or loopback TCP, answering requests from each test's script and letting the test send notifications and requests to the client. It is a test double and proves the client's framing, correlation, server requests, readiness and path translation, not a backend.
- **Acceptance** uses the real servers on the overload fixture and the public multi-worktree fixture, and the scripted Claude and Codex sessions of `tests/fake-model` against the real Crosscut bridge, asserting the workspace, revision and target each client receives. The harness gains only what those scenarios need: a scenario that registers two worktrees and asks the same definition in each.

## Evidence

- Baseline: dedicated servers per worktree as above; a second worktree costs about as much as the first for every server.
- Roslyn (5.13.0-1.26514.10): `--daemon-mode` runs one background process per user with an isolated workspace per session, sharing the runtime, JIT and metadata, not source or compilations. One dedicated server cannot isolate two worktrees: opening a second solution adds to the first. `workspace/projectInitializationComplete` ends every load batch. Diagnostics are pull-based and need dynamic registration. UTF-16 only. Roslyn compilation trackers fork incrementally from an already-built state, so compilations realised on the base are shared by forks.
- gopls (v0.24.0): sessions and views are per client; the process shares a memoize store and the on-disk file cache keyed by content and, it appears, URI. `-remote=auto` is unsafe on Windows. Push diagnostics by default; pull is opt-in. UTF-16 only. An experimental `memoryLimit` setting exists.
- TypeScript: 7.0 is stable (`tsc --lsp --stdio`), negotiates UTF-8, uses a workspace folder only when exactly one is sent. typescript-language-server remains for workspaces below 7 (6.1.0 was current per the research of 2026-11-19; 4.4.0 is installed and was measured); the coordinator uses TypeScript 5.9.3. typescript-language-server 4.4.0 starts loading a project only when a document opens, does not support client watch events, and finds the workspace TypeScript from its workspace root.

## Risks

- Path-sensitive behaviour: `CallerFilePath`, `go:embed`, generators and analyzers that read files by path see the base checkout's paths. Locations are translated; computed strings are not.
- Generators and analyzers load in the C# worker's process and cannot be unloaded; a base with different generator identities needs its own worker.
- A base checkout costs disk and preparation time once per (tree, inputs). Sparse patterns that miss an input give wrong answers; the plugin's input list is the source for both.
- An edit to a low-level project in every worktree degrades C# toward one compilation set per worktree, with trees and metadata still shared.
- Overlays beyond 1,024 files cannot happen: the indexer builds a new base first.
- Build state written beneath a base checkout by a backend (Roslyn design-time builds write `obj` files) is shared by every worker reading that checkout. Gate A checks that two workers on one base do not disturb each other.
- A server path built from the view's paths but with a different spelling of the root (a `\\?\` prefix, a drive letter's case) maps back only where `PathMap` normalises it: the drive or UNC prefix's case, not a verbatim prefix.
