# Crosscut implementation plan

Crosscut is a standalone Windows service for personal use. One per-user daemon serves independent Git repositories and their worktrees under one machine-wide resource budget. Each checkout-scoped call explicitly identifies its target. GameEngine and Tracker must run concurrently, with their own Claude or coordinator sessions and subagents. The coordinator is an optional TypeScript client.

Support Claude Code CLI/Desktop and Codex CLI/Desktop. The initial language plugins are **C#, TypeScript/TSX and Go**. They are the proving set for a language-agnostic core, and more plugins will follow. SQLite is the selected persistent store. Tree-sitter versus CBM is a graph-provider decision.

## Handoff and first assignment

**Current state.** Milestone 1 part A is verified on branch `milestone-1`. Part B, the baseline, is the next assignment. The daemon, pipe, bridge, MCP, index and language backends are still planned. The CLI and daemon entry points exit with a scaffold message until milestone 2.

Read [AGENTS.md](AGENTS.md), [ADR 0001](docs/decisions/0001-service-boundaries.md) and [ADR 0002](docs/decisions/0002-identity-transport-and-backends.md). Run `.\scripts\check.ps1` from the checkout root.

**Verified — milestone 1, part A (2026-11-19).** Reproduce with `.\scripts\check.ps1 -Harness`. To cover both filesystems set `CROSSCUT_TEST_ROOTS` to a semicolon-separated list of scratch directories first, for example a directory under `target\` on the ReFS Dev Drive plus the NTFS temp directory. Observed: exit 0, 83 tests passed with none ignored, every required test passed exactly once, and both CLI harness cases passed.

| Criterion | Evidence |
|---|---|
| Contracts cover the whole design | `crates/contracts` has the modules in ADR 0002 section 4. `one_worker_per_view_and_one_shared_worker_fit_the_same_contract` drives both backend shapes through one router. The fakes are test doubles and prove the interface shape, not a real backend. |
| Language neutrality | `an_unknown_language_is_usable_through_the_plugin_interface_alone` and `an_unknown_toy_language_appears_in_status_with_its_capabilities` use a language defined only in the tests. `core_crates_do_not_name_a_language` rejected a line naming a backend in the service crate. The three shipped plugins are stubs that report every operation unavailable. |
| Protocol | `crates/protocol` with 22 checked-in fixtures. `every_error_code_has_a_fixture` and `id::tests::revision_sequence_round_trips_u64_max_as_a_string`. |
| Registry on real Git | The 12 `real_*` tests in `apps/daemon/tests/workspace_registry.rs` compose the real Git probe, SQLite store and registry with no test double. They passed on NTFS and ReFS: same leaf names in two repositories, external linked worktree, reopen and subdirectory, double release and disconnect, removal and recreation at the same path, `git worktree move`, submodule, nested repository, plain directory and bare repository. One test goes through wire dispatch. |
| Store | `real_restart_on_the_same_database_keeps_ids_and_nested_and_forgets_attachments` drops the registry and store and reopens the database file. |
| Checks are mandatory | The acceptance tests are in the required list in `scripts/check.ps1`. Marking one `#[ignore]` made the check fail naming it. |

Decisions made during part A:

- The Git probe uses the `git` executable, not a library, so discovery matches the user's Git exactly.
- A workspace record retired because its old path was reused is revived when the same directory identity is opened again.
- Releasing an attachment for a workspace ID that was never issued is `unknown_workspace`. Releasing a stale attachment of a known workspace reports that nothing was released.

**Open after part A.**

- A nested independent repository is not listed under a workspace's nested checkouts. Only submodules are, from `.gitmodules`. Status therefore under-reports until the index walk finds them. Owner: the milestone 2 index walk in `crates/host`. Closing test: status of a workspace containing a nested repository lists it.
- Opening a subdirectory of a plain directory before its parent creates two workspaces. Opening the parent first reuses it. Accepted for now.
- The fallback for a filesystem without file IDs is untested. No such volume is in use.
- Not yet exercised because their transports do not exist: the named pipe, concurrent calls on a shared MCP connection, and the direct client. These gate milestone 2.

**Next assignment — milestone 1, part B: baseline.** Crosscut replaces Codebase Memory MCP and the language-server bridge, so measure what they cost and stop there. On disposable worktrees of GameEngine (C#), Tracker (Go) and the coordinator (TypeScript):

- For CBM, record index time, index size and daemon memory for one checkout, an identical sibling, a one-file change and a second repository, plus warm latency for a small fixed query script.
- For semantics, start one dedicated language server per worktree (`roslyn-language-server`, `gopls`, the workspace's TypeScript server) and record cold start, private commit across the process tree and warm definition and references latency. This is the number the sharing gates in ADR 0002 must beat. Install `gopls` and `roslyn-language-server` first.

Keep the query script reusable by both graph providers. Accept caller-supplied local roots. On the original machine they were `F:\GameDev\GameEngine`, `F:\Go\tracker` and `F:\Node\agent-coordinator-electrobun`. Record commands, Git revisions, tool versions, checkout dirtiness, cache state and sample counts. Remove every worktree and every CBM index the run created, and verify each repository's worktree list matches its state before the run. The synthetic fixtures run independently of these private repositories.

**Milestone handoff.** The lead reconciles each milestone claim with evidence on the combined checkout, following [the acceptance rules](AGENTS.md#own-the-whole-acceptance-case). Update this section with verified behaviors, their reproducible commands and any open criterion with its next owner. Advance the milestone once its required criteria have passed. Implement the first transport-to-provider slice in milestone 2.

## 1. Background and original Claude proposal

The current workflow combines Codebase Memory MCP (CBM) for structural exploration with a language-server bridge such as cclsp for compiler-backed references and refactoring. Both are valuable. The problems are repeated setup across harnesses, unreliable checkout selection, and resource use as sessions and worktrees accumulate.

Two observations from the development machine explain why the design must address both connections and indexes:

- With no subagents running, CBM 0.12.1 reported one daemon and eight connected client processes. Together, the clients used approximately **191 MiB of private committed memory**. A process count cannot be used as an agent count.
- The cache contained **29 GameEngine worktree databases totaling 16.05 GiB**. CBM documents that each indexed checkout root gets a separate persistent index. [CBM daemon architecture](https://github.com/DeusData/codebase-memory-mcp#session-coordination-daemon) · [CBM worktree configuration](https://github.com/DeusData/codebase-memory-mcp/blob/main/docs/CONFIGURATION.md#ignore_worktrees)

Claude’s original proposal is included here so the implementer understands what is being tested and which assumptions have already been examined.

| Original proposal | Decision for this implementation |
|---|---|
| Build a compiled Rust service using Tree-sitter to extract symbols, calls, imports, and file structure. Keep the coordinator in TypeScript and expose the service through MCP. | **Adopt and test.** Build a narrow but usable graph across all baseline languages. Keep CBM available as a replacement graph provider if the experiment falls short. Add a direct TypeScript client for application-initiated requests. |
| Index distinct file content once. Use Git blob hashes from `git ls-files -s` to represent the versions present in each worktree. | **Adopt content sharing; correct the identity model.** That Git command describes staged entries. An agent edits unstaged files and creates untracked ones. Key parse facts by the bytes actually parsed plus the language, grammar version, and extraction-rule version. Account for checkout filters and line endings. [Git index output](https://git-scm.com/docs/git-ls-files) · [Git checkout conversions](https://git-scm.com/docs/gitattributes) |
| Run one language server per language against the base checkout. Temporarily overlay a worktree’s changed files with `didOpen`, issue the query, then `didClose`. Pool servers and evict the least recently used when memory is tight. | **Keep lazy pooling and idle eviction. Share through the backend’s own model.** LSP document synchronization does not switch an entire project’s dependencies, deleted files, or generated sources, so an overlay on a stock server is rejected. The saving the proposal wanted is still the goal. Each plugin shares natively where its backend allows it: forked Roslyn solutions for C#, a shared `gopls` daemon for Go. Each strategy has a measured gate in ADR 0002. [LSP document synchronization](https://github.com/microsoft/language-server-protocol/blob/gh-pages/_specifications/lsp/3.17/textDocument/didOpen.md) |
| Use the graph first and consult LSP when the graph cannot give an exact answer. Implement each language as a grammar, extraction rules, and an optional server command. | **Route by the guarantee the operation needs.** Structural exploration uses the graph. A request for compiler-resolved references or rename goes directly to the semantic provider. Each plugin also owns project discovery, configuration, invalidation inputs, and capability tests. [Tree-sitter code navigation](https://tree-sitter.github.io/tree-sitter/4-code-navigation.html) |
| Start with the graph and content-addressed storage for the main languages, then add LSP once the graph earns its keep. | **Start with the graph experiment and one early semantic integration.** A real C# query through two diverging worktrees must exercise the architecture before the graph schema is accepted. Complete the language integrations after the graph decision. |
| Optionally add a language-agnostic build/test pool. Projects configure commands and redirect matching raw invocations through resource-limited jobs. | **Defer command execution and interception.** A future runner can reuse workspace identity, process supervision, and accounting. The intelligence service must already be useful on its own. |

## 2. Runtime architecture and project isolation

The service must distinguish the following identities. Collapsing them into a single `project` string would reintroduce the original routing problem.

| Identity | Meaning and owner |
|---|---|
| **Repository** | One local Git repository and its linked worktrees. Discover it through Git’s canonical common directory. GameEngine and Tracker receive separate repository IDs. Independent clones also receive separate IDs. A submodule and a nested repository are repositories of their own. A directory without Git is a plain repository with one workspace. [Git worktree internals](https://git-scm.com/docs/git-worktree#_details) |
| **Workspace** | One registered checkout, including its current working files and any nested checkouts beneath it. Its `workspace_id` remains stable through edits, branch switches and `git worktree move`. Removing and recreating the checkout invalidates the old ID. The root directory’s 128-bit file ID detects this on NTFS and ReFS. Linked worktrees may live outside the primary checkout. |
| **Revision** | A complete, published view of that workspace’s files and relevant configuration. Results identify the revision they describe. Publishing an update cannot expose half of the old graph and half of the new one. |
| **Semantic project context** | The solution, TypeScript project, or Go module/build configuration in which a symbol is interpreted. One workspace may contain several contexts. When selection affects the answer, expose the alternatives and accept an explicit context. |
| **Client attachment** | A session’s interest in a workspace. Multiple clients can attach to the same workspace, and one client can serve several workspaces. Releasing an attachment only releases that client’s interest. |

**How the GameEngine and Tracker scenario works**

1. Claude session A opens GameEngine. Its implementation subagent gets an external GameEngine worktree. The coordinator or checkout-creation integration registers that actual root and supplies its `workspace_id`. In standalone use, the subagent can call `open_workspace` with the absolute checkout root obtained from its own shell.
2. Claude or coordinator session B independently opens Tracker and registers its subagents’ Tracker worktrees. The same daemon accepts these registrations. Each session can use one MCP connection for several subagents.
3. Every checkout-scoped tool call carries `workspace_id`. A reviewer inspecting an implementer’s uncommitted changes attaches to that exact ID. A new worktree gets its own ID even when it has the same branch label or relative file paths as another workspace.
4. Closing GameEngine session A releases its attachments. Active Tracker queries and workers continue. A GameEngine reviewer still attached to the implementer’s checkout keeps that workspace active.

**Enforce isolation below the MCP layer.** Queued jobs, graph lookups, diagnostic caches, pagination cursors, and edit plans retain their workspace and revision. Identical immutable syntax facts can be reused because their keys identify their inputs. Search results and resolved relationships can only come from the requested workspace view. A missing or invalid ID returns a typed error. It must never fall back to the main checkout or whichever repository was most recently active.

**Transport and setup.** One current-user-only Windows named pipe carries every client. The stdio bridge that Claude and Codex launch is a byte proxy to that pipe and holds no MCP code, indexes, file watches, parsers or language servers. The daemon serves MCP on the pipe through `rmcp`, for both the stateless `2026-07-28` revision and older clients. A small TypeScript client uses the same pipe in direct mode so the coordinator can register roots, query status and call the same operations. Loopback HTTP is deferred until a host needs it. The first client starts the daemon, and concurrent first connections must end with one daemon. It exits when idle. ADR 0002 section 2 has the details. [MCP transports](https://modelcontextprotocol.io/specification/2026-07-28/basic/transports) · [Windows named-pipe access](https://learn.microsoft.com/en-us/windows/win32/ipc/named-pipe-security-and-access-rights)

## 3. Intelligence, storage, and public operations

**Index design.** Begin with a local SQLite database in WAL mode, batched writes, and indexed reads. Store immutable file-level extraction results once. Represent each checkout using a shared base file map plus additions, replacements, and deletions. Keep source paths and project-resolved edges in the workspace view. An unchanged C# caller can bind to a new overload after another file changes. Its syntax remains reusable while its resolved relationship needs invalidation. Maintain reverse edge lookups so incoming-call exploration avoids a repository scan. Use Git’s index to skip hashing clean tracked files, so opening another worktree of a large repository reads only what differs. [SQLite WAL](https://sqlite.org/wal.html)

**Language plugins.** Use one in-repo Rust crate per language, registered at build time. Each owns file recognition, extraction queries, project discovery, semantic backend setup, and capability fixtures. The service core owns scheduling, persistence, workspace identity, and edit application. The graph provider is a separate interface, allowing a switch to CBM without rewriting language-server integration or either client.

| Plugin | Initial backend and required evidence |
|---|---|
| **C#** | A Crosscut-owned Roslyn worker that loads the selected `.sln`, `.slnx` or project once and serves each worktree as a forked solution, falling back to `roslyn-language-server` sessions if gate A fails. Use `GameEngine.slnx` as the large-repository benchmark. Cover overload resolution, interface and struct-member references, modern syntax, and project-configuration changes. [Roslyn language server](https://github.com/dotnet/roslyn/blob/main/src/LanguageServer/roslyn-language-server/README.md) |
| **TypeScript/TSX** | Honor the workspace SDK and `tsconfig` project references. Use `tsc --lsp` when the workspace has TypeScript 7 or later, otherwise `typescript-language-server` with the workspace SDK. Cover aliases, re-exports, TSX, and rename across files. [TypeScript language server](https://github.com/typescript-language-server/typescript-language-server) · [Native TypeScript LSP](https://devblogs.microsoft.com/typescript/announcing-typescript-7-0/) |
| **Go** | A Crosscut-started `gopls` daemon with one session per worktree. Respect `go.work`, module selection, and build flags. Cover a package-spanning rename and different build tags over identical source. Measure what a second session really costs. [gopls workspace model](https://go.dev/gopls/workspace) · [gopls daemon](https://go.dev/gopls/daemon) |

Use the installed backend versions and report them in results and in `doctor`. Roslyn and `gopls` speak UTF-16 positions only, so the shared language-server client translates. No server marks a partial answer, so each worker tracks readiness and Crosscut labels answers given before it.

**Initial public operations**

| Workflow | Contract |
|---|---|
| Workspace lifecycle | `open_workspace(root)` accepts any absolute path inside the tree and returns the repository and workspace IDs, the resolved checkout root, its kind, nested checkouts and a client attachment ID. `workspace_status(workspace_id)` describes current state. `release_workspace(workspace_id, attachment_id)` releases that acquisition idempotently. An independent reviewer gets its own attachment to the same workspace. A closed pipe connection releases its attachments. Validate explicitly registered external roots without granting access to sibling directories. |
| Structural exploration | `search_symbols`, `file_outline`, `graph_neighbors`, `trace_paths`, and `index_coverage`. Support short-name discovery, incoming/outgoing edges, bounded traversal, and pagination. Label inferred candidates and report parse gaps. |
| Semantic navigation | `definition` and `references` accept a source location or a compatible symbol handle. Return the provider and semantic project context. Report ambiguity or incomplete coverage explicitly. |
| Diagnostics | `diagnostics` supports file and project scope. Reuse fresh results, start expensive analysis on demand, and identify what the provider analyzed. An empty report covering only open files cannot establish that a whole project is clean. |
| Refactoring | `prepare_rename` produces a preview and workspace-bound edit plan. `apply_edit` verifies the plan, relevant project revision, and affected file contents before writing. All future code actions use this same edit owner. |

Use half-open UTF-8 byte offsets in parser input and translate negotiated LSP positions at the provider boundary. Encode opaque IDs and 64-bit revision sequences as strings in JSON so TypeScript clients round-trip them without precision loss. Preserve encoding and line endings. Stage multi-file replacements and journal progress so an interrupted rename can be recovered. If an external editor changes a file during application or recovery, preserve that content and report the affected paths. Test Unicode before a renamed symbol and a conflict in the last file of a multi-file plan.

Provide a `doctor` command that reports daemon connectivity, registered workspaces grouped by repository, project selection, provider versions, and reasons for unavailable capabilities. It should answer the practical question *“Which checkout will this call inspect?”* without requiring debug logs.

## 4. Resource policy and release targets

Design for **eight agents across four active worktrees**, including worktrees divided between different repositories. Stress-test sixteen agents across eight. The development machine has 32 logical CPUs and approximately 31 GiB RAM. The following numbers are proposed targets to verify on that machine.

| Resource | Implementation and acceptance target |
|---|---|
| **Per-client overhead** | Attaching another client to an active checkout creates **zero additional indexes, service-owned watchers, or semantic workers**. Measure private commit for stdio bridges and direct TypeScript clients separately, including the incremental cost of eight clients. |
| **Disk and parsing** | For a verified byte-identical sibling checkout, require **zero repeated file parses** and additional persistent index storage **≤5%** of the first checkout’s index. Compile extraction queries once, reuse parsers, and retain full syntax trees only in a bounded hot-file cache. Use incremental parsing when a valid prior tree and edit range are available. [Tree-sitter incremental parsing](https://tree-sitter.github.io/tree-sitter/using-parsers/3-advanced-parsing.html) |
| **CPU and freshness** | Share watches per active checkout, coalesce save bursts, and reconcile after overflow, restart, or branch switch. Exclude ordinary dependency/build-output trees from graph walks. Plugins declare generated inputs relevant to semantic analysis. Detached workspaces release their watches and retain disk state only. [Windows directory-change behavior](https://learn.microsoft.com/en-us/windows/win32/api/winbase/nf-winbase-readdirectorychangesw) |
| **Semantic memory** | Graph-only traffic starts no language server. Plugins place worktrees of one repository in a shared worker where the backend allows it. Start with a configurable **4 GiB machine-wide soft budget** for semantic workers and measure peak private commit across complete process trees. Coalesce identical startups, evict idle workers first, and queue with cancellation and deadlines when active work occupies the budget. Record the actual cold peak of GameEngine before fixing the shipping default. [Windows Job Objects](https://learn.microsoft.com/en-us/windows/win32/procthread/job-objects) |
| **Responsiveness** | Through MCP, target warm symbol lookup and one-hop traversal at **p95 ≤100 ms**, and warm definition at **p95 ≤300 ms**. For large references, diagnostics, and rename, target **≤50 ms added service overhead at p95** against the same warmed backend and request. Report cold start, time in queue, and backend execution separately. |
| **Fairness and cleanup** | Use bounded queues with fair scheduling across repositories and workspaces. Interactive reads take priority over background indexing. A cold GameEngine scan must leave warm Tracker graph queries within the warm graph target. Cancelling one request preserves shared work with other waiters. Garbage-collect unreachable index generations and enforce a configurable disk budget. |

Instrument cache hits, files parsed, bytes added per checkout, watcher count, worker starts, evictions, queue time, and query latency. Record repository commits, tool versions, result limits, and cache state with every comparison. Report p95 separately for each repository so fast Tracker queries cannot hide slow GameEngine results.

## 5. Delivery order and acceptance gates

**Milestone 1 — Establish the contracts and baseline.** Part A defines the shared types and provider interfaces for the whole design, the workspace protocol, the registry and its store, each with executable fixtures. Part B measures CBM and one-server-per-worktree semantics on disposable checkouts of GameEngine, Tracker and the TypeScript coordinator, then cleans up. The handoff above lists the acceptance checks. Keep the existing installations and caches available for comparison.

**Milestone 2 — Prove routing and isolation end to end.** Deliver the daemon, the pipe, the byte-proxy bridge, MCP through `rmcp`, the direct TypeScript client, one Tree-sitter query and one C# semantic query. Run gate A from ADR 0002 before building the C# query, because it decides which backend that query uses. Exercise the scenarios below as their operations land. Gate milestone 2 on registration, structural query and definition. Run the cross-project edit and diagnostics assertions at milestone 4.

Point the existing scripted CLI launchers at the real Crosscut MCP bridge and verify the result received by the model for each checkout. Keep the fixture-only smoke test to distinguish CLI protocol regressions from Crosscut routing failures. Record Desktop acceptance separately at milestone 4.

- **Same connection, divergent worktrees.** Keep a C# caller byte-identical in A and B. Add an unstaged overload only in B. Concurrent queries through one MCP connection resolve differently. A reviewer attaching to B sees B’s result and creates no additional worker.
- **Different sessions, different repositories.** Run GameEngine and Tracker concurrently with a lead and subagents in each. Give fixtures in both repositories the same symbol name and relative file path. Interleave searches, diagnostics, and rename previews. Each answer contains only evidence from its requested workspace. Applying a GameEngine edit plan with a Tracker ID fails before any write.
- **Independent lifetimes.** Disconnect the GameEngine lead during shared work. Its reviewer and the Tracker session continue. Delete and recreate a worktree at the same path and verify that old handles cannot access the replacement.
- **Same language across repositories.** Repeat the isolation test with two small C# repositories. This catches accidental worker reuse keyed only by language, which a C# GameEngine versus Go Tracker test could miss.

**Milestone 3 — Decide the graph provider.** Implement the initial graph operations for all baseline languages. Build a recorded corpus with expected definitions, candidate edges, source ranges, and coverage gaps. Include malformed files mid-edit, deleted declarations, ambiguous receivers, and the real C# interface and struct-member cases that motivated using cclsp. Replay everyday navigation tasks from each benchmark repository.

Keep Tree-sitter if it passes the correctness fixtures, yields the expected navigational evidence, and meets the latency and worktree-reuse gates. Allow one focused revision for measured failures and rerun the same workload. If it still fails, implement the CBM adapter against the same public contract and rerun the comparison. Bind CBM to each actual checkout and expose its coverage and storage cost. A CBM fallback can deliver useful navigation while the disk-deduplication goal remains open. Record that distinction in the release decision.

**Milestone 4 — Complete the language tools and ship.** Deliver definitions, references, on-demand diagnostics, and preview/apply rename across all baseline languages. Verify provider restart, stale diagnostics, configuration-only edits, Unicode positions, cancellation, and edit recovery. Exercise Claude Code CLI/Desktop and Codex CLI/Desktop through their actual entry points, including standalone external worktree registration. Run the mixed-project workload through the coordinator’s direct TypeScript client as well. Run gates B and C from ADR 0002 for Go and TypeScript. Complete the eight-client benchmark before switching daily use.

Broader architecture and impact analysis can then build on the typed graph edges. Add general graph queries when recorded agent tasks show which questions the existing operations cannot answer. Keep future LSP actions behind the existing capability and edit contracts.

## 6. Repository instructions and verification

[AGENTS.md](AGENTS.md) is the canonical contributor contract. [CLAUDE.md](CLAUDE.md) imports it for Claude Code. [ADR 0001](docs/decisions/0001-service-boundaries.md) assigns ownership and records shared invariants. [ADR 0002](docs/decisions/0002-identity-transport-and-backends.md) records identity, transport, library and backend decisions. The [workspace dependency test](tests/architecture.rs) runs through Cargo. The public integration scenarios above gate their respective implementation milestones.
