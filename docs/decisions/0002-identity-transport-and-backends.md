# ADR 0002 — Checkout identity, transport, libraries and semantic sharing

**Accepted, with three experiment gates named below.** This fills the details [the plan](../../plan.md) and [ADR 0001](0001-service-boundaries.md) left open. It records what was observed on the development machine on 2026-11-19 and what was read from primary sources that day. Crosscut is a personal tool: use the installed toolchain versions and report them in results. Nothing here requires pinning.

## 1. Roots, repositories and incarnations

`open_workspace(path)` accepts any absolute path inside a directory tree. Resolution is:

| Path is inside | Repository | Workspace root |
|---|---|---|
| A Git checkout (primary or linked worktree) | The canonical Git common directory. | That checkout's top level. A subdirectory resolves upward; the response returns the resolved root. |
| A submodule checkout | Its own Git directory (`.git/modules/…`). The superproject repository is recorded as its parent. | The submodule's top level. |
| A nested independent repository | Its own common directory. The nearest enclosing repository wins. | The nested top level. |
| A directory with no Git repository | A `plain` repository identified by the directory itself. | The requested directory, or an already registered plain root that contains it. |
| A bare repository directory | Typed `no_checkout` error naming its linked worktrees. | — |

A plain root gets every operation. It has no base tree, so sibling sharing does not apply, and `doctor` says so.

**A workspace view covers its whole directory tree** minus ignored and excluded paths. Submodules and nested repositories under the root are included and each file is labelled with its owning checkout, because compilers and agents read across those boundaries. Status lists the nested checkouts. Opening a nested checkout directly yields a second workspace over the same files. File facts are content-addressed, so the overlap costs no parsing or storage. A change notification or an applied edit advances the revision of every registered workspace whose root contains the path.

**Incarnation.** A workspace is identified by its repository plus the filesystem identity of its root directory: volume serial number and 128-bit file ID from `FILE_ID_INFO`. The legacy 64-bit file index cannot represent ReFS IDs and must not be used. The directory creation time is stored as a secondary check and is the fallback on filesystems without stable IDs. Observed on NTFS (`C:`) and on the ReFS Dev Drive (`F:`):

| Event | Root file ID |
|---|---|
| Branch switch | unchanged |
| `git worktree move` | unchanged |
| `git worktree remove` then `add` at the same path (three cycles on ReFS) | different every time |

So the ID is stable through edits, branch switches and moves, and a recreated checkout is a new workspace. The registry compares the identity when a root is opened and when a handle is consumed. A mismatch or a missing root returns `workspace_replaced` or `workspace_gone` before any work. Reopening a moved checkout at its new path returns the original workspace ID with the path updated. The path is an attribute, never the key.

**IDs and persistence.** Repository and workspace IDs are random 128-bit values minted by the registry and stored in SQLite, so they survive a daemon restart. On the wire they are prefixed strings (`repo_…`, `ws_…`, `att_…`, `ctx_…`). Attachments are not durable. After a restart an old attachment is simply gone: releasing it reports that nothing was released, and reopening the root returns the same workspace ID with a new attachment. A scoped call needs a registered workspace whose root identity still matches. Attachments only decide how long it stays warm.

**Attachments.** Every current transport is a named-pipe connection, so a lease belongs to the pipe connection that acquired it and is released when that connection closes. MCP `2026-07-28` removed protocol sessions, so nothing may depend on an MCP session. A workspace stays warm for a grace period after its last attachment is released. A future connectionless transport would lease by idle expiry instead.

## 2. Transport and daemon lifecycle

- **One listener.** A current-user-only named pipe carries newline-delimited JSON-RPC 2.0. The first line from a client is a preamble naming the mode and client: `mcp` hands the stream to the MCP server, `direct` dispatches the same operations as plain JSON-RPC methods for the TypeScript client. The preamble carries one protocol number. A mismatch is a plain error telling the user to restart the daemon. No negotiation or compatibility layer is planned.
- **The stdio bridge is a byte proxy.** It starts the daemon if needed, writes the preamble and copies bytes both ways, propagating end-of-file. It contains no MCP code. Use threads or raw handles for stdin; Tokio's stdin read cannot be cancelled.
- **MCP.** `rmcp` serves directly on the pipe and answers both the `2026-07-28` stateless revision and the older `initialize` handshake. The workspace is always an explicit tool argument.
- **Loopback HTTP is deferred.** Claude Code and Codex, CLI and Desktop, all launch stdio servers. Add Streamable HTTP through `rmcp` only when a host needs it. No authentication work is planned.
- **One operation definition.** Request, response and error structs live in `crates/protocol` with `serde` and `schemars`. MCP tool schemas, the direct methods and the generated TypeScript types all derive from them.
- **Lifecycle.** Creating the pipe with the first-instance flag is the single-instance lock. A second daemon fails to create it and exits. Clients retry the connection with backoff. The daemon exits after a configurable idle period with no connections and no running work, and `crosscut daemon stop` ends it. Upgrade by stopping it and replacing the binaries. State lives under `%LOCALAPPDATA%\crosscut`. `CROSSCUT_HOME` selects a different state directory and pipe name, which is how tests run a disposable daemon.

## 3. Owners added to ADR 0001

| Location | Owns |
|---|---|
| `crates/host/` (`crosscut-host`) | The Windows and Git adapter: checkout discovery, root identity, ignore-aware walking, change watching, and Job Object process supervision and accounting. Implements interfaces from contracts. |
| `crates/lsp/` (`crosscut-lsp`) | The language-server client shared by plugins: framing, request correlation, cancellation, answering server-initiated requests, readiness tracking and UTF-16 position translation. |
| `plugins/csharp/worker/` | The .NET Roslyn worker, if gate A passes. Owned by the C# plugin. |

Plugins may depend on contracts and `crosscut-lsp`. `crosscut-lsp` and `crosscut-host` depend on contracts only. The daemon composes both. The service still depends on contracts alone, so Git, the filesystem and process control reach it through injected interfaces and are replaceable in tests. Plugins start processes through the injected process host and never spawn directly, which keeps every helper inside the accounted job. Assign a child to its job before it can start grandchildren.

## 4. What the contracts must cover

Milestone 1 defines these in `crates/contracts` even where no consumer exists yet. Each exists because a named consumer needs it.

| Module | Contents | Why now |
|---|---|---|
| `scope` | IDs, repository and checkout kinds, root identity. | Registry, every handle. |
| `source` | `ContentId` (BLAKE3 of on-disk bytes), normalized workspace path, half-open byte range, encoding and line-ending record, UTF-8/UTF-16 position mapping. | Roslyn and gopls accept UTF-16 only. Only TypeScript 7 negotiates UTF-8. |
| `revision` | Revision, file entry, delta between revisions, a snapshot reader that verifies bytes against the expected `ContentId`. | A provider must never read bytes newer than the revision it answers for. |
| `evidence` | `Answer<T>` carrying revision, provenance, confidence (inferred or resolved) and coverage (complete, or partial with reasons). | No language server marks a response as partial, so Crosscut stamps readiness itself. |
| `capability` | Operation capabilities, each available or unavailable with a reason. | `doctor`, and stubs for unshipped backends. |
| `project` | Project context, discovery interface, declared semantic inputs and their fingerprint, generated inputs and exclusions. | Invalidation keys differ per language; see section 6. |
| `graph` | Symbol handle, symbol and edge kinds, structural rules a plugin supplies as data (grammar entry point, query text, rules version), the graph provider interface. | Tree-sitter now, CBM as fallback, neither visible to callers. |
| `semantic` | Placement (sharing key, dedicated or shared, estimated cost), view lifecycle (`open`, `sync` with a delta, `close`), readiness, and definition, references, diagnostics and rename preparation. | One process per view and one worker hosting many views must both fit; see section 5. |
| `edit` | Edit plan bound to workspace, revision, project context and expected file contents; journal records. | Rename now, code actions later. |
| `store` | Registry, fact, view and edit-journal store interfaces. | SQLite adapter and in-memory test double. |
| `resource` | Process host, memory claims, work class (interactive or background), cancellation and deadline. | Machine-wide budget and fairness. |
| `error` | Typed failures: unknown, replaced or gone workspace, expired revision, wrong scope, invalid root, unavailable, ambiguous with alternatives, cancelled, deadline exceeded, busy. | Every transport maps the same set. |

**Language neutrality.** C#, TypeScript and Go are the first three plugins, chosen to prove the design is language-agnostic. More will follow. Outside `plugins/`, no code names or branches on a language.

- A language is an opaque identifier that its plugin declares. Contracts and protocol define no list of languages, and project-context kinds, backend names and configuration keys are plugin-declared values with display labels.
- A difference between languages is expressed as data the plugin returns: capabilities, placement, declared semantic inputs, position encoding, readiness. The core acts on that data uniformly.
- Backend quirks, such as custom protocol messages or a required client capability, are handled inside the plugin through hooks on the shared language-server client.
- The daemon's plugin registration list is the only place outside `plugins/` that names a plugin.
- Adding a language means adding a plugin crate and one registration line. A needed change elsewhere is a contract gap: fix the contract for every plugin.

Contracts stay free of operating-system, database, transport and compiler types. The grammar entry point is an opaque function pointer so the crate needs no Tree-sitter dependency.

## 5. Semantic sharing strategy

A language server per worktree does not fit the 4 GiB target for a large C# solution. Each plugin therefore chooses a placement, and the service only enforces the budget.

| Language | Strategy | Gate |
|---|---|---|
| **C#** | A Crosscut-owned Roslyn worker loads the solution once and represents each worktree as a forked immutable `Solution`. Unchanged syntax trees, metadata references and already-built compilations are shared between forks. Keep the base checkout's file paths inside Roslyn and translate at the worker boundary. A worktree whose project inputs differ from the base gets its own load. | **Gate A, milestone 2.** Warm the base, fork eight worktrees with realistic edits, run references and diagnostics in each. Pass if answers match a dedicated `roslyn-language-server` on the same checkout and the marginal private commit per fork is a small fraction of a full load. If it fails, use `roslyn-language-server --daemon-mode` with one session per worktree and accept the higher cost. |
| **Go** | One Crosscut-started `gopls serve -listen` daemon on a loopback port with one session per worktree and the shared on-disk cache. Do not use `-remote=auto` on Windows. | **Gate B, milestone 4.** Measure the daemon's growth for two, four and eight sessions. If each session costs about a standalone server, evict idle sessions instead. |
| **TypeScript** | `tsc --lsp` when the workspace's TypeScript is version 7 or later. Otherwise `typescript-language-server` with the workspace SDK. One process per worktree with idle eviction. | **Gate C, milestone 4.** Try one process serving several worktree roots. Keep it only if isolation holds and memory does not grow linearly. |

Readiness is part of every answer. Roslyn reports `workspace/projectInitializationComplete` per load batch, gopls ends its workspace-setup progress, and the TypeScript servers give little or nothing. Before readiness an answer is marked partial.

## 6. Inputs that determine a semantic answer

Beyond source bytes, a plugin fingerprints at least these. A change invalidates resolved facts and may change placement.

- **C#:** solution and project files, `Directory.Build.*`, `Directory.Packages.props`, `global.json` and the resolved SDK, `NuGet.config`, restore output and lock files, `.editorconfig` and global config, additional files, analyzer and generator identities, configuration and target framework.
- **Go:** `go.mod`, `go.sum`, `go.work`, vendored module list, toolchain version, `GOOS`, `GOARCH`, `GOFLAGS`, `CGO_ENABLED`, build tags, the `gopls` binary.
- **TypeScript:** the `tsconfig` chain and references, `package.json` resolution fields, lockfile and `node_modules`, the TypeScript version actually used, declaration outputs of referenced projects.

## 7. Index storage details

- A workspace's file map is a base plus an overlay. The base is keyed by the Git tree and the checkout's conversion settings. It maps paths to `ContentId`s learned by hashing working bytes, never assumed from blob IDs.
- Skip hashing a tracked file whose Git index stat data shows it clean and whose blob already has a known `ContentId` under the same conversion settings. Untracked and modified files use a per-workspace stat cache. This keeps opening the tenth worktree of a large repository cheap.
- A provider reads bytes through the snapshot reader. A hash mismatch means the file moved on; the request retries on a newer revision or fails as expired.
- One writer connection on its own thread, a pool of read-only connections, WAL mode. Schema version is `PRAGMA user_version` with hand-written migrations.

## 8. Libraries

Versions are those current on 2026-11-19. Take whatever is current when a crate is first added.

| Need | Choice | Notes |
|---|---|---|
| Runtime and pipes | `tokio` 1.54, `tokio::net::windows::named_pipe` | Pass the same current-user security descriptor on every pipe instance. |
| MCP | `rmcp` 3.11 | Releases weekly and has changed defaults. The repository has a named-pipe server example. Verify that a dropped pipe cancels in-flight handlers. |
| SQLite | `rusqlite` 0.43, bundled SQLite 3.54 | The migration helper crates lag this version. |
| Parsing | `tree-sitter` 0.27 with `tree-sitter-c-sharp` 0.24, `tree-sitter-go` 0.25, `tree-sitter-typescript` 0.23 | The TypeScript grammar has had no commits since January 2025. Expect error nodes on newer syntax and report them as coverage gaps. One parser per worker, shared compiled queries. |
| Language-server types | `gen-lsp-types` 0.11 with hand-written framing | Keep a raw JSON path for Roslyn's custom messages. |
| Watching and walking | `notify` 8, `ignore` 0.4 | One recursive watch per root. A rescan event means re-walk and re-hash that root. |
| Git | The `git` executable for checkout discovery. `gix` 0.90 for index and status reads when the index walk needs them. | Discovery through Git itself matches the user's configuration exactly. |
| Processes | `win32job` 2.1 plus `windows` | Live private commit is the sum over the job's process list. |
| Hashing | `blake3` 1.8 | |
| Wire types | `serde_json`, `schemars` 1.x | Generate the TypeScript client's types from the JSON Schema. |

## Consequences

The Cargo guard gains `crosscut-host` and `crosscut-lsp`. The plan's milestones, lifecycle operations and backend table are rewritten to match. The acceptance scenarios in the plan are unchanged except that loopback MCP is no longer a milestone requirement.
