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
| A bare repository directory | `invalid_root` error with reason `no_checkout`, naming its linked worktrees. | — |

A plain root gets every operation. It has no base tree, so sibling sharing does not apply, and `doctor` says so.

**A workspace view covers its whole directory tree** minus ignored and excluded paths. Submodules and nested repositories under the root are included and each file is labelled with its owning checkout, because compilers and agents read across those boundaries. Status lists the nested checkouts. Opening a nested checkout directly yields a second workspace over the same files. File facts are content-addressed, so the overlap costs no parsing or storage. A change notification or an applied edit advances the revision of every registered workspace whose root contains the path.

**Incarnation.** A workspace is identified by its repository plus the filesystem identity of its root directory: volume serial number and 128-bit file ID from `FILE_ID_INFO`. The legacy 64-bit file index cannot represent ReFS IDs and must not be used. The directory creation time is stored as a secondary check and is the fallback on filesystems without stable IDs. Observed on NTFS (`C:`) and on the ReFS Dev Drive (`F:`):

| Event | Root file ID |
|---|---|
| Branch switch | unchanged |
| `git worktree move` | unchanged |
| `git worktree remove` then `add` at the same path (three cycles on ReFS) | different every time |

So the ID is stable through edits, branch switches and moves, and a recreated checkout is a new workspace. The registry compares the identity when a root is opened and when a handle is consumed. A mismatch or a missing root returns `workspace_replaced` or `workspace_gone` before any work. That check runs on every scoped call, so it takes no lock shared with other workspaces and costs one store read snapshot plus one filesystem query. Registration of a root is one transaction on the store's single writer, which is the only place registrations are serialized: the registry holds no lock of its own across store or Git work, so one repository's `open` never waits for another's. The directory and the store cannot change in one step, so a registration re-checks the root's identity on disk immediately before its transaction and probes again if the checkout was replaced while Git ran. Its transaction also refuses to displace a directory that was registered at the root after the registration read the store, and probes again instead. A checkout replaced faster than three probes can follow is reported as busy. What still slips through the last instant is caught by the identity check of the next call that uses the handle. A retired workspace whose own directory is back at its root is reported gone, since reopening it revives the same ID; replaced means another directory is there. An identity is only ever compared with one of the same form: the fallback form for filesystems without stable file IDs is used when the filesystem reports the query unsupported, and any other failure of the query is an I/O error that leaves the record as it is. A connection announces itself before its first request and an `open` that finishes after its connection closed acquires nothing. Reopening a moved checkout at its new path returns the original workspace ID with the path updated. The path is an attribute, never the key.

**IDs and persistence.** Repository and workspace IDs are random 128-bit values minted by the registry and stored in SQLite, so they survive a daemon restart. On the wire they are prefixed strings (`repo_…`, `ws_…`, `att_…`, `ctx_…`). Attachments are not durable. After a restart an old attachment is simply gone: releasing it reports that nothing was released, and reopening the root returns the same workspace ID with a new attachment. A scoped call needs a registered workspace whose root identity still matches. Attachments only decide how long it stays warm.

**Attachments.** Every current transport is a named-pipe connection, so a lease belongs to the pipe connection that acquired it and is released when that connection closes. MCP `2026-07-28` removed protocol sessions, so nothing may depend on an MCP session. A workspace stays warm for a grace period after its last attachment is released. A future connectionless transport would lease by idle expiry instead.

## 2. Transport and daemon lifecycle

- **One listener.** A current-user-only named pipe carries newline-delimited JSON-RPC 2.0. The first line from a client is a preamble naming the mode and client: `mcp` hands the stream to the MCP server, `direct` dispatches the same operations as plain JSON-RPC methods for the TypeScript client. The preamble carries one protocol number. A mismatch is a plain error telling the user to restart the daemon. No negotiation or compatibility layer is planned.
- **The stdio bridge is a byte proxy.** It starts the daemon if needed, writes the preamble and copies bytes both ways, propagating end-of-file. It contains no MCP code. Use threads or raw handles for stdin; Tokio's stdin read cannot be cancelled.
- **MCP.** `rmcp` serves directly on the pipe and answers both the `2026-07-28` stateless revision and the older `initialize` handshake. The workspace is always an explicit tool argument.
- **Loopback HTTP is deferred.** Claude Code and Codex, CLI and Desktop, all launch stdio servers. Add Streamable HTTP through `rmcp` only when a host needs it. No authentication work is planned.
- **Errors.** A failure is a JSON-RPC 2.0 error object. `code` is the integer the specification requires: `-32601` for an unknown method, `-32602` for malformed parameters, and `-32000` for every failure of the operation itself, including a well-formed request the service cannot satisfy such as one that needs more memory than the whole budget (`over_budget`). `data` is the typed Crosscut error: an object whose `code` string names the failure (`workspace_gone`, `wrong_scope`, ...) with that failure's fields beside it. In MCP mode the same object is the structured content of an error tool result. Clients branch on `data.code` and never on the message or the integer.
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
| `graph` | Symbol handle, symbol and edge kinds, structural rules a plugin supplies as data (grammar entry point and version, query text, rules version), the extraction profile that keys cached facts (language, dialect, grammar version, rules version, extractor version), the graph provider interface. | Tree-sitter now, CBM as fallback, neither visible to callers. |
| `semantic` | Placement (sharing key, dedicated or shared, estimated cost), view lifecycle (`open`, `sync` with a delta, `close`), readiness, and definition, references, diagnostics and rename preparation. | One process per view and one worker hosting many views must both fit; see section 5. |
| `edit` | Edit plan bound to workspace, revision, project context and expected file contents; journal records. | Rename now, code actions later. |
| `store` | Registry reads and transactions; facts by content and extraction profile; base-plus-overlay file maps; name lookups over one view (symbol search, reverse edges, batched exact names for outgoing edges) whose cost is bounded by the page and the overlay; a paged listing of the overlay itself; blob and stat hash caches; the edit journal, which records the content of each staged replacement; disk usage. Every call takes the request context, every read is a keyed lookup or bounded page, every key list and write batch is bounded, and every kind of state names what collects it. | SQLite adapter and in-memory test double. The graph provider may not open the database, so everything it needs at repository scale has to be an indexed store call. |
| `resource` | Request context (work class, deadline, cancellation, the repository a request works for), the memory budget and its grants, and the process host, which claims a process's expected memory before starting it. | Machine-wide budget and fairness. Anything that can wait takes the request context and leaves its queue when interrupted. |
| `error` | Typed failures: unknown, replaced or gone workspace, expired revision, wrong scope, invalid root, unavailable, ambiguous with alternatives, cancelled, deadline exceeded, busy, over budget, store failure, filesystem refusal, internal. An interruption or a full queue has one form wherever it was observed. | Every transport maps the same set. |

**Language neutrality.** C#, TypeScript and Go are the first three plugins, chosen to prove the design is language-agnostic. More will follow. Outside `plugins/`, no code names or branches on a language.

- A language is an opaque identifier that its plugin declares. Contracts and protocol define no list of languages, and project-context kinds, backend names and configuration keys are plugin-declared values with display labels.
- A difference between languages is expressed as data the plugin returns: capabilities, placement, declared semantic inputs, readiness. The core acts on that data uniformly. Positions cross the contracts as byte offsets into the revision's bytes. A backend that counts in UTF-16 converts inside its plugin with the shared line index, so the core never learns an encoding.
- Workers are keyed by language and sharing key together. A sharing key means nothing outside the backend that returned it.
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

- A workspace's file map is a base plus an overlay. The base is keyed by a hash over what determines it: the tree (a Git tree, or the listing of a directory without Git), the checkout's conversion settings, and which extraction profile applies to which files. It maps paths to `ContentId`s learned by hashing working bytes, never assumed from blob IDs. A base is built in batches and sealed before any revision uses it. An overlay holds at most one write batch of files. A publication that would exceed that is refused, and each published revision reports its overlay size, so the indexer builds a new base before it gets there. The bound keeps a sibling checkout's storage a small fraction of the first and bounds every lookup that merges an overlay with its base. The overlay can be listed on its own, which is the set of files a compiler worker shared between sibling checkouts must fork on.
- Facts are stored once per content and extraction profile. The profile names the language, the dialect, the grammar version, the rules version and the extractor version, so no two plugins and no two grammar builds share a record.
- Name lookups are served from postings: name, file and position. A base map's postings are shared by every checkout on that base. A workspace's overlay has its own. Overlay files are versioned by revision sequence: a publication closes the changed path's current version and adds a new one, so a revision costs one or two rows per changed file, and a version's postings are written once and serve every revision that holds it. Versions no retained revision holds are deleted with their postings in bounded batches. Until then they are read and skipped by that workspace's reads and lookups, so the indexer collects superseded revisions after each publication, not on a timer. Definitions are keyed by the lower-cased name and then the exact name: an exact lookup seeks one name and never reads its case variants, and a prefix lookup ignores case. A lookup seeks both in one order and merges them, dropping a base hit whose file the overlay replaces, so one call costs its page plus the candidates it examines, capped at one page of candidates. Neither the overlay's size nor the facts of another base, workspace or repository enter into it. One name index shared by all repositories and filtered by the view was rejected: every page would pay for every repository's matches, which breaks the rule that a cold scan of one repository leaves another's warm queries within target.
- Postings are never written as a side effect. Storing facts stores facts, and adding entries to a file map adds entries. The indexer then drives a bounded call that posts whole files, up to one posting batch of 8,192 rows, and returns where the pass continues, so the writer is never held in proportion to a file map or to the number of bases that share a file. The posting batch is smaller than the fact batch of 65,536 rows because posting 65,536 rows held the writer 1.6 seconds on the 50,000-file workload; at 8,192 the longest hold was 0.31 seconds, at the price of a bulk first post that takes about twice as long. A file that yields more rows than one fact batch is not indexed and is reported as a coverage gap; one between the two bounds is posted alone in one call. Lookups answer from what is posted; whole-view totals and a stored list of gaps report the rest without reading the view. There are no per-directory totals.
- A repository holds a handful of bases, not one per worktree or commit: the indexer publishes a checkout against a sealed base the repository already has and builds a new one only when no existing base leaves the overlay within its bound. That is what the disk price of per-base postings depends on: a synthetic base of 50,000 files with 2.3 million definitions and 8.7 million references, plus eight 300-file overlays and a second repository, is 826 MiB. The graph milestone measures real extraction output on the largest repository against the disk budget before it is accepted. There is no substring search: it needs an index of each base's distinct names by three-character pieces, and is added only if that measurement shows room for it. Hit lists continue from an opaque cursor, bound to the list and revision that issued it, so the store can order them by its index. Persisting compiler-resolved edges per project context is not designed yet; it is decided with the semantic overlay milestone.
- These fact, view and lookup interfaces are implemented in `crates/sqlite`, with a query-plan test over every statement, contract tests against a brute-force model, and an ignored scale run. Nothing consumes them yet. Building them changed the design in these ways: lookups and sweeps continue from caller-held cursors; a retired workspace's revisions are deleted oldest first, so a revival finds its newest revisions whole; a workspace's sequences are never reused, even after its revisions are collected; a base being collected is visibly `Deleting` and cannot be used or rebuilt until it is gone; a read of facts returns a prefix bounded in rows; unreadable ranges count toward the row limit; a record whose definition indexes are invalid is refused.
- Skip hashing a tracked file whose Git index stat data shows it clean and whose blob already has a known `ContentId` under the same conversion settings. Untracked and modified files use a per-workspace stat cache. This keeps opening the tenth worktree of a large repository cheap.
- A provider reads bytes through the snapshot reader. A hash mismatch means the file moved on; the request retries on a newer revision or fails as expired.
- One writer connection on its own thread and a pool of read-only connections, in WAL mode, so a read never waits behind a write. A caller with many items sends them as one job, which is one transaction, bounded in size so the writer is never held long.
- Both the writer queue and the reader pool are fair queues. Interactive work goes first, with a guaranteed turn for background work so it cannot starve. Within a class each repository takes turns, and each has its own queue bound, so one repository's backlog neither delays nor fills the queue of another. A request arrives knowing a path or a workspace ID, so at most the first short read of an operation, the lookup that finds its repository, queues as machine-wide work; a registration's write and every later call carry the repository.
- Every store call carries the request context. A caller cancelled or out of time while waiting for a reader or the writer leaves the queue and its work does not run.
- Store interfaces offer keyed lookups and bounded pages, each served by an index, and atomic batches of writes. No interface returns a whole table, and no consumer keeps a full copy in memory.
- The SQLite crate owns one connection layer, one set of column codecs and one row-mapping helper. Each store (registry, facts, views, journal) declares its queries on top of them and repeats none of that plumbing.
- Records carry creation, last-opened and retirement times. A workspace is retired when its checkout is found replaced, or by maintenance when its checkout is gone and it was not opened for the retention period, 30 days by default. Retired workspaces are pruned after the same period again. A workspace's record is deleted last: maintenance first deletes its revisions, overlays, postings and stat records in bounded batches, and the store refuses to delete a record that still has any. A stop at any point leaves the retired record naming what remains, and the writer is never held for a whole workspace's rows. After that an old ID is unknown. Maintenance is bounded background work the daemon schedules. No request runs it. Facts, base maps with their postings, superseded revisions with their overlay postings, and blob hash records nothing refers to are collected the same way, each by its own call bounded in rows as well as items.
- Store failures are typed: busy, interrupted, constraint, corrupt, incompatible schema, unrepresentable value, oversized batch, I/O, and internal for a defect in the store's own code, which is never reported as corruption. An interrupted call surfaces as the request's own cancellation or deadline, and a full queue as busy.
- Schema version is `PRAGMA user_version` with hand-written migrations. There is one version and no migration: until Crosscut has users, a schema change edits that version in place and an older database is deleted.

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
