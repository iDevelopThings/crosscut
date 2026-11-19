# ADR 0003 — Semantic workers: one base, many overlays (proposed)

Status: **proposed**, 2026-11-19. Amends ADR 0002 section 5 once accepted. Inputs: the [baseline](../baseline/2026-11-19.md) and the backend research of 2026-11-19 (Roslyn, gopls, TypeScript; summarised under Evidence).

## Problem

One language server per worktree costs 0.5 to 1.1 GiB each and its own CPU: its own project load, its own file watcher over the whole tree, its own background analysis. Eight GameEngine worktrees on dedicated Roslyn servers need 5.6 to 8.8 GiB against a 4 GiB budget, and 10 to 12 s of load each. Sibling worktrees are nearly identical, and the store already describes every worktree as a shared base plus an overlay of at most 1,024 files ([ADR 0002 §7](0002-identity-transport-and-backends.md)). The semantic side should be built on the same fact.

## Decision (proposed)

### 1. The unit of semantic work is a base, not a worktree

A semantic worker loads a **base**: one repository tree with one set of semantic inputs. Every worktree whose semantic inputs equal the base's is served as an **overlay** on that base: its differing files, from `Snapshot::differences`, applied as in-memory documents. The base is never the user's checkout. The service materialises it as a **Crosscut-owned, immutable, sparse checkout** of the base tree (`git worktree add --detach` with sparse patterns the plugin declares: sources plus semantic inputs, no assets), prepared once by a plugin-declared step (restore, build where a project needs build output). It lives under the daemon's data directory, is keyed by (base tree, input fingerprint), and is deleted when no view uses it.

Consequences:

- Every unchanged file has the same path in every view, so whatever a backend caches by path is shared: Roslyn syntax trees and compilations across forks, gopls's content-and-URI keyed packages, TypeScript's document registry.
- The base never changes on disk, so no server watches anything. All change arrives from Crosscut as overlay edits.
- Locations are translated at the worker boundary: a base path that the view's overlay does not replace maps to the same workspace path; an overlay document maps to itself.
- A worktree whose semantic inputs differ from every base (an edited `.csproj`, `go.mod`, `tsconfig`, lockfile) gets its own base. That is a full load, accounted as one.

### 2. Per language

| | Base load | Overlay per worktree | Fallback |
|---|---|---|---|
| **C#** | A Crosscut .NET worker on the Roslyn Workspaces API (`MSBuildWorkspace`) loads the base solution and warms compilations. | A forked immutable `Solution`: `WithDocumentText`, `AddDocument`, `RemoveDocument`. Unchanged trees and compilations are shared; an edit recompiles its project and dependents, lazily. | One `roslyn-language-server --daemon-mode` session per base, which shares the runtime and metadata only. |
| **Go** | One Crosscut-owned `gopls serve -listen=127.0.0.1:<port>` per machine, with a shared `GOPLSCACHE`. | One session per worktree, rooted at the base checkout, with the overlay sent as open documents (`didOpen`, including files absent from the base; a deleted file becomes a one-line `package` clause). Package keys hash URI and content, so unchanged packages hit the same memo and file cache in every session. | One session per worktree rooted at the worktree itself. |
| **TypeScript ≥ 7** | `tsc --lsp`, rooted at the base. | One process per worktree, overlay as open documents. Starting is cheap. | — |
| **TypeScript < 7** | `typescript-language-server` with the workspace's TypeScript, rooted at the base. | One process per worktree, overlay as open documents, `node_modules` from the base. | One process per worktree rooted at the worktree. |

Each row's sharing is a hypothesis until its gate passes (section 5). The contract supports all of them and the fallbacks, so a failed gate changes a plugin's placement data, not the service.

### 3. CPU

- **No server watches files.** The base is immutable, and every client declares `workspace/didChangeWatchedFiles` with dynamic registration, so servers that would otherwise start their own watcher (Roslyn) do not. Crosscut's one watcher per active checkout feeds overlay changes.
- **No background analysis.** Diagnostics are computed when asked, for the scope asked: Roslyn's analysis scopes `none`, gopls's pull diagnostics where usable, otherwise push diagnostics read from the documents that were opened for the request.
- **Lazy start, idle stop.** Graph-only traffic starts no worker. A worker stops after an idle period and restarts from the base checkout, which is already prepared. Views close on detach.
- **Scheduling.** Workers run in their job at below-normal priority with Windows efficiency mode (EcoQoS) while loading or idle, and at normal priority while an interactive request is in flight. Thread counts are capped per worker (`DOTNET_PROCESSOR_COUNT`, `GOMAXPROCS`) from plugin data. A job CPU weight keeps one repository's load from starving another's queries.
- **Coalescing.** Identical requests (same view revision, operation and arguments) share one backend call, and answers are cached under that key, since a revision never changes.

### 4. Contract changes

All within `crates/contracts`, expressed as data the plugin returns; nothing outside `plugins/` names a language.

1. **Bases.** `ViewSpec` carries the snapshot's `BaseMapKey` and whether the overlay touches a semantic input. `SemanticBackend::place` returns `Placement { worker: SharingKey, base: BaseRequirement, estimated_bytes }`, where `BaseRequirement` is `SharedBase { tree, inputs }` or `OwnCheckout` (the worktree itself).
2. **Base checkouts.** A `BaseCheckouts` service trait: `acquire(cx, repository, tree, spec) -> Arc<dyn BaseCheckout>` with `root()`, reference-counted, created once per key with coalescing. `BaseCheckoutSpec` comes from the plugin: sparse patterns, and preparation steps as `ProcessSpec`s.
3. **Overlays.** `SemanticWorker::open_view` and `sync_view` receive the overlay as changes against the base, plus the path map. `PathMap` (workspace path ↔ server path) lives in contracts; the service translates every `ResolvedLocation` through it.
4. **LSP backends as data.** `crates/lsp` gets a generic worker that implements `SemanticWorker` for any server described by an `LspProfile`: program and arguments, environment, initialization options, `workspace/configuration` answers, the readiness rule (a notification name, the end of a progress title, or none), project-open messages to send (Roslyn's `solution/open`), the diagnostics model (pull or push), how a deleted file is represented, the position encoding to request, and a sessions mode (one process per view, or one listening daemon with one session per view). Server-initiated requests are answered by the client; `workspace/applyEdit` is always refused, since edits go through the edit service.
5. **Worker policy.** `WorkerPolicy { idle_stop, max_views, max_concurrent_requests, threads }` from the plugin. `ProcessSpec` gains a `CpuClass` (`Interactive`, `Background`) and `ManagedProcess` gains `set_cpu_class`, implemented in `crates/host` with priority class and EcoQoS.
6. **Worker lifecycle.** `SemanticWorker::exited()` resolves when the worker's process ends, so the service can mark its views `Failed`, then restart and reopen them. `Readiness` stays per view.
7. **Fair queueing in a shared worker.** The service queues requests per worker, interactive first and fairly by `cx.origin`, up to the worker's `max_concurrent_requests`. No backend needs to know.

### 5. Gates, moved earlier

Each runs on GameEngine, Tracker or the coordinator with the [baseline harness](../../scripts/baseline/baseline.py), extended, against the baseline numbers.

- **Gate A (C#), before the C# query in milestone 2.** Base solution loaded once and warmed; eight forks, each with five edits at realistic depths (a leaf project, a mid-level project, `Kiln.Foundation`); references and diagnostics in each. Pass: answers equal a dedicated `roslyn-language-server` on the same checkout, and the marginal private commit per fork is under 300 MiB except for `Kiln.Foundation` edits, whose cost is recorded. Also measure `--daemon-mode` sessions as the fallback's cost.
- **Gate B (Go), milestone 2 rather than 4.** One daemon, 1, 2, 4 and 8 sessions all rooted at the base with small overlays, against the same sessions rooted at separate worktrees. Pass: each session after the first adds under a quarter of a standalone server (about 125 MiB).
- **Gate C (TypeScript), milestone 2 rather than 4.** One process per worktree rooted at the base with overlays, against processes rooted at the worktrees. This measures load time and correctness more than memory, since processes do not share.
- **CPU.** For each, CPU seconds during load and during a 60 s idle period after it, with and without watchers and background analysis.

### 6. Testing

- **Unit and contract tests** drive `crates/lsp` against a scripted fake language server: a small stdio program that replays a script of expected requests and canned answers, in the style of `tests/fake-model`. It is a test double and proves the client's framing, correlation, server requests, readiness and path translation, not a backend.
- **Acceptance** uses the real servers on the overload fixture and the public multi-worktree fixture, and the scripted Claude and Codex sessions of `tests/fake-model` against the real Crosscut bridge, asserting the workspace, revision and target each client receives. The harness gains only what those scenarios need: a scenario that registers two worktrees and asks the same definition in each.

## Evidence

- Baseline: dedicated servers per worktree as above; a second worktree costs about as much as the first for every server.
- Roslyn (5.13.0-1.26514.10): `--daemon-mode` runs one background process per user with an isolated workspace per session, sharing the runtime, JIT and metadata, not source or compilations. One dedicated server cannot isolate two worktrees: opening a second solution adds to the first. `workspace/projectInitializationComplete` ends every load batch. Diagnostics are pull-based and need dynamic registration. UTF-16 only. Roslyn compilation trackers fork incrementally from an already-built state, so compilations realised on the base are shared by forks.
- gopls (v0.24.0): sessions and views are per client; the process shares a memoize store and the on-disk file cache keyed by content and, it appears, URI. `-remote=auto` is unsafe on Windows. Push diagnostics by default; pull is opt-in. UTF-16 only. An experimental `memoryLimit` setting exists.
- TypeScript: 7.0 is stable (`tsc --lsp --stdio`), negotiates UTF-8, uses a workspace folder only when exactly one is sent. typescript-language-server 6.1.0 remains for workspaces below 7; the coordinator uses TypeScript 5.9.3.

## Risks

- Path-sensitive behaviour: `CallerFilePath`, `go:embed`, generators and analyzers that read files by path see the base checkout's paths. Locations are translated; computed strings are not.
- Generators and analyzers load in the C# worker's process and cannot be unloaded; a base with different generator identities needs its own worker.
- A base checkout costs disk and preparation time once per (tree, inputs). Sparse patterns that miss an input give wrong answers; the plugin's input list is the source for both.
- An edit to a low-level project in every worktree degrades C# toward one compilation set per worktree, with trees and metadata still shared.
- Overlays beyond 1,024 files cannot happen: the indexer builds a new base first.
