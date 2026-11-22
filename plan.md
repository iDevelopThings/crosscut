# Crosscut implementation plan

Crosscut is a standalone Windows service for personal use. One per-user daemon serves independent Git repositories and their worktrees under one machine-wide resource budget. Each checkout-scoped call explicitly identifies its target. GameEngine and Tracker must run concurrently, with their own Claude or coordinator sessions and subagents. The coordinator is an optional TypeScript client.

Support Claude Code CLI/Desktop and Codex CLI/Desktop. The initial language plugins are **C#, TypeScript/TSX and Go**. They are the proving set for a language-agnostic core, and more plugins will follow. SQLite is the selected persistent store. Tree-sitter versus CBM is a graph-provider decision.

## Handoff

**State.** Branch `milestone-1`. Milestone 1 is checked. In milestone 2, the transport, the direct client, the language-server worker, the index walk, Tree-sitter extraction, the indexer, `graph.search_symbols`, the maintenance scheduler and the walk half of project configuration are shipped, and gate A passed: the C# backend is a worker that forks one base solution per worktree ([Gate A](#gate-a)). Opening a workspace indexes and watches it under its `crosscut.toml`, symbol search reads the index and reflects every edit made before the call ([Read your own writes](#read-your-own-writes)), the daemon keeps the store collected, semantic calls route to workers ([Semantic routing](#semantic-routing)), and the C# plugin answers definition, references, diagnostics and generated text through the C# worker on a prepared base checkout, accepted on GameEngine ([C# plugin](#c-plugin)). Calls are admitted machine-wide by repository, and the isolation cases pass on small fixtures ([Transport and fairness](#transport-and-fairness)). The milestone 2 gate passes for Claude and Codex on divergent worktrees and on two repositories. Milestone 2 is done. In milestone 3 the initial graph operations, the recorded corpus and the navigation replay are done ([Graph operations](#graph-operations), [Graph corpus and replay](#graph-corpus-and-replay)). Milestone 3 is done: Tree-sitter stays the graph provider after one focused revision ([Graph corpus and replay](#graph-corpus-and-replay)). In milestone 4, the first item is done: C#, Go and TypeScript answer definition, references, diagnostics and rename preview and apply through the daemon ([Go and TypeScript plugins](#go-and-typescript-plugins), [Edit service](#edit-service)). The second item is done too: restart, cancellation, stale diagnostics, configuration-only edits, Unicode positions and edit recovery ([Restart, positions and configuration](#restart-positions-and-configuration)). **Next:** milestone 5's four groups, in parallel, then milestone 4's eight-client benchmark ([section 5](#5-delivery-order-and-acceptance-gates)). Entry-point acceptance for the CLIs and Desktop apps, and the coordinator's own workload, belong to the coordinator, not this repository. Gates B and C ran ([Gate B](#gate-b), [Gate C](#gate-c)).

Read [AGENTS.md](AGENTS.md), [the review checklist](docs/review.md) and ADRs [0001](docs/decisions/0001-service-boundaries.md), [0002](docs/decisions/0002-identity-transport-and-backends.md), [0003](docs/decisions/0003-semantic-workers.md), [0004](docs/decisions/0004-project-configuration.md), [0005](docs/decisions/0005-csharp-worker.md) and [0006](docs/decisions/0006-read-your-own-writes.md). Open work is every `- [ ]` line in this file: deliverables in section 5, the rest under [Follow-ups](#follow-ups).

**Check.** `.\scripts\check.ps1 -Harness`; add `-Acceptance` for the slow gates that proved a feature when it was built, when their area changes. To cover both filesystems, first set `CROSSCUT_TEST_ROOTS` to a semicolon-separated list of scratch directories, for example one under `target\` on the ReFS Dev Drive and the NTFS temp directory; tests whose outcome cannot depend on the filesystem run on the first only. Last run (2026-11-22, `-Harness -Acceptance`): exit 0 in 305 s, of which the two acceptance gates took 40 s; 622 Rust tests and both gates passed, with the gates and nine others ignored in the ordinary run; the scenarios passed, one daemon per language; each required test passed once; the C# worker's 19 tests passed, each required by name; 13 scripted-client cases and 20 TypeScript client cases passed. The check needs `gopls`, `go` and `typescript-language-server` on `PATH`. `scripts/check.ps1` lists the required tests by name, and a missing or ignored one fails the check.

## Shipped

Each entry gives what exists and where, the tests that prove it, and what those tests do not prove. The design is in the linked ADR, and open gaps are under [Follow-ups](#follow-ups).

### Contracts and language neutrality

`crates/contracts` covers [ADR 0002 §4](docs/decisions/0002-identity-transport-and-backends.md#4-what-the-contracts-must-cover) and [ADR 0003 §4](docs/decisions/0003-semantic-workers.md#4-contracts). `crates/lsp` holds the `LspServer` description. Every call that can wait takes the request context. Store reads are keyed or paged, writes and key lists are bounded, and every kind of state names what collects it.

- **Evidence:**
  - `one_worker_per_view_and_one_shared_worker_fit_the_same_contract` and `two_languages_returning_the_same_sharing_key_get_separate_workers` drive both backend shapes through one router.
  - `views_on_one_base_share_a_checkout_and_a_view_whose_inputs_changed_reads_its_own` and `a_path_map_returns_view_paths_beneath_its_root_and_external_files_elsewhere` cover the semantic shapes.
  - `tests::validate_accepts_both_session_shapes_and_rejects_each_inconsistency` and each plugin's `server::tests::*` check the server descriptions.
  - Language neutrality:
    - `core_crates_do_not_name_a_language` scans everything outside `plugins/` for language names, extensions and manifest names, with two negative controls.
    - `an_unknown_language_is_usable_through_the_plugin_interface_alone` and `an_unknown_toy_language_appears_in_status_with_its_capabilities` use a language defined only in the tests.
- **Not proven:** the fakes are test doubles, so they show that the shapes fit, not that a backend behaves this way. The three plugins report every operation unavailable; each only describes its first server, in `server.rs`. The edit journal is a contract with no implementation.

### Protocol

`crates/protocol` holds the wire types and the operation list both modes derive from (`visit_operations`). From these it generates `contract/wire.schema.json` and the per-message schemas, and `fixtures/` checks them. Errors follow [ADR 0002 §2](docs/decisions/0002-identity-transport-and-backends.md#2-transport-and-daemon-lifecycle).

- **Evidence:**
  - Every fixture validates against its schema.
  - `every_error_code_has_a_fixture`
  - `deserialization_rejects_a_mismatched_integer_or_data_for_another_code`
  - `the_checked_in_wire_schema_is_current_and_lists_every_operation`
  - `every_listed_operation_names_its_scope_and_malformed_params_name_none`

### Workspace registry

The registry in `crates/service`, the Git probe in `crates/host`, and the registry store in `crates/sqlite`. The design is [ADR 0002 §1](docs/decisions/0002-identity-transport-and-backends.md#1-roots-repositories-and-incarnations).

- **Evidence:**
  - `crates/service/tests/registry.rs` runs on a fake probe and an in-memory store, using gates instead of sleeps. It covers:
    - no lock held across Git or the store;
    - one transaction per registration, queued per repository;
    - a stale probe answer discarded;
    - disconnect during an open;
    - cancellation at each wait;
    - maintenance bounded and kept off the request path.
  - The registry-store conformance suite (`tests/support/registry_store_conformance.rs`) holds the in-memory store to SQLite, because it runs against both.
  - The `real_*` tests in `apps/daemon/tests/workspace_registry.rs` compose real Git, SQLite and the registry on NTFS and ReFS. They cover:
    - the same leaf names in two repositories;
    - external worktrees, subdirectories, submodules and nested repositories;
    - plain directories and bare repositories;
    - removal and recreation at the same path, and `git worktree move`;
    - restarting on the same database;
    - retirement, pruning and revival;
    - sixteen concurrent opens;
    - disconnect and cancellation while Git runs, with no process surviving.
  - The replaced inputs are the clock, the cancellation signal, and a wrapper that holds the real `git.exe` behind a gate file.

### Index walk

`crosscut_host::CheckoutWalker` implements `walk::TreeWalker` (`crates/contracts/src/walk.rs`). It lists every file of a workspace view with its stat, owning checkout and plugin, and a per-checkout summary: HEAD's tree and the conversion-settings hash. It traverses with `walkdir` and asks `gix` whether a path is ignored and whether the index tracks it, matching case as `core.ignorecase` says. It takes no content from Git's index. Submodules and nested repositories are walked under their own rules; one that cannot be read is a gap. The design is [ADR 0002 §1](docs/decisions/0002-identity-transport-and-backends.md#1-roots-repositories-and-incarnations), [§7](docs/decisions/0002-identity-transport-and-backends.md#7-index-storage-details) and [§8](docs/decisions/0002-identity-transport-and-backends.md#8-libraries).

- **Evidence:** `crates/host/tests/walk.rs` uses real Git on NTFS and ReFS, with toy plugins. It covers:
  - modified, untracked, staged and deleted files, with their stat;
  - files that are ignored, beneath an ignored directory (tracked or untracked), excluded by one plugin, excluded by every plugin, or beneath a tree one plugin declares;
  - a root that is missing, removed or replaced before or during the walk, not a directory or impossible to list, reported as an error;
  - an in-tree `.gitignore`, `info/exclude` or `core.excludesFile` that is denied or locked, reported as a gap;
  - tracked files whose directory differs in case from the index, matched with `core.ignorecase` and not matched without it;
  - a conflict;
  - a submodule, a nested repository with its own ignore rules, one inside a directory the parent tracks, an ignored one, two broken ones and one that cannot be listed, and linked worktrees of the root inside the checkout and inside a nested repository, neither entered;
  - a plain directory containing a repository;
  - junctions and non-Unicode names reported as gaps, in both kinds of directory;
  - conversion hashes, including `core.symlinks`, an ignored attributes file and one only in the index;
  - cancellation, in both kinds of directory.

  `plugins::tests::the_shipped_plugins_skip_dependency_and_build_trees` in `apps/daemon` walks with the shipped plugins: `bin`, `obj`, `node_modules` and `dist` are skipped for every file, and `vendor` only for Go files.
- **Measured:** the ignored `walk_a_named_checkout` on GameEngine (clean, 13,465 tracked files), release mode: the walk lists 13,465 files in about 145 ms warm; reading and hashing all of them (1.11 GB) takes about 0.5 s warm and 2.8 s on the first run. `CheckoutWalker::new` runs the two Git lookups `gix` makes once per process to locate the installation, so a walker built at daemon start keeps them off every walk.
- **Not proven:** the walk is called only by the indexer, whose evidence is under [Indexer](#indexer).

### Tree-sitter extraction

`crosscut_graph_tree_sitter::TreeSitterExtractor` implements `graph::FactExtractor` (`crates/contracts/src/graph.rs`). It turns a file's bytes into `FileFacts` under the plugin's `StructuralRules`, written in the capture vocabulary documented on `StructuralRules::tags_query`. Each plugin ships its own query in `plugins/<plugin>/queries/`. Given the content the path held before, it parses incrementally from that content's cached tree. A parse with errors neither starts from a tree nor leaves one to start from, so the facts never depend on history. The design is [ADR 0002 §7](docs/decisions/0002-identity-transport-and-backends.md#7-index-storage-details).

- **Evidence:** `apps/daemon/src/structural_tests.rs` runs the shipped plugins through the real extractor, without naming a language:
  - every dialect compiles, and each fixture in `tests/fixtures/structural/<plugin>/` yields its recorded `.facts`, including non-ASCII names, syntax errors, a missing token the grammar hides and a file-scoped namespace, which holds the rest of its file;
  - each dialect's rules version is pinned to a hash of its query in `<dialect>.rules`, so a changed query cannot keep the version its facts are stored under;
  - 1,153 fuzzed versions across the eight fixtures yield exactly what a fresh parse does; 395 of them start from the previous version's tree, and 337 keep it;
  - a tree with errors is not kept; under a budget that holds any two of the clean fixtures' large trees, the kept trees stay within Tree-sitter's measured heap plus their source after every extraction, the newest is reused, and the evicted oldest means a fresh parse with the same facts;
  - a cancellation lands mid-parse, and the next parse of another file is unaffected;
  - rules with an unknown capture, an unsupported predicate or a query that does not compile are unavailable with the reason, while other plugins' rules still apply.

  `edits::tests` replays each computed edit against the text, checking every position. `facts::tests` covers nesting, enclosing and the dropped duplicate references. Each plugin checks that its reported grammar version is the locked one.
- **Measured:** the ignored `measure_incremental_extraction`, release mode, a one-byte edit (medians):

  | File | Size | Fresh extraction (parse) | Incremental extraction (parse) |
  |---|---|---|---|
  | `XAudio2Output.cs` | 45 KB | 7.0 ms (5.2 ms) | 1.5 ms (0.07 ms) |
  | a Go file | 211 KB | 14.0 ms (9.0 ms) | 4.5 ms (0.11 ms) |
  | a TypeScript file | 71 KB | 9.9 ms (6.1 ms) | 3.4 ms (0.07 ms) |

  After an edit, the query over the whole tree is most of the cost.
- **Not proven:** the queries are checked against the fixtures only. The allocator hook aborts when memory runs out, which no test reaches.

### SQLite stores

`crates/sqlite` implements the registry, fact, hash-cache, view and name-lookup stores over one schema. The storage model is in [schema.rs](crates/sqlite/src/schema.rs) and [ADR 0002 §7](docs/decisions/0002-identity-transport-and-backends.md#7-index-storage-details).

- **Evidence:**
  - `tests::every_statement_of_every_store_is_served_by_an_index_with_and_without_statistics` checks that every statement uses an index and no sort, with negative controls. Its statement lists are hand-kept.
  - `view_tests::a_lookup_in_one_repository_examines_only_its_own_candidates_whatever_another_holds` examines 3 candidates while the other repository holds 50,000 postings of the name.
  - `tests/stores/view_store.rs` and `symbol_index.rs` compare every paged read against a brute-force model across amendments, reverts, removals and a change of base.
  - The cursor tests in `symbol_index`, `view_store`, `hash_cache_store` and `view_collection` refuse a cursor from another call, revision or sweep.
- **Scale:** the ignored test `cargo test -p crosscut-sqlite --release -- --ignored scale_ --nocapture` takes about five minutes. It builds a 50,000-file base (2.3 million definitions, 8.7 million references), eight 300-file overlays and a second 5,000-file repository.
  - Lookups in the second repository: p95 0.39 to 0.65 ms idle, and 0.61 to 0.90 ms while the first is written.
  - Longest writer hold: 281 ms (`index_names`).
  - Database size: 847 MiB.
- **Not proven:** the data is synthetic (see Follow-ups); its definitions are not nested, so the size of the `containers` column is not measured. `forget_workspace` and `collect_bases` were not measured at scale.

### Baseline

[docs/baseline/2026-11-19.md](docs/baseline/2026-11-19.md) holds the inputs, every number and the command that reproduces it ([scripts/baseline](scripts/baseline/baseline.py), about three minutes). [queries.json](scripts/baseline/queries.json) is provider-neutral, so a Crosscut graph adapter can run it unchanged. The numbers come from one machine with 7 GiB free and other work running.

What it sets for the gates:
- A byte-identical sibling costs CBM a second full index (99.5%, against the 5% target).
- Each Roslyn worktree costs 0.65 to 0.74 GiB at load, so eight would need 5.6 to 8.8 GiB against the 4 GiB semantic budget. Gate A's marginal cost per fork must be a small fraction of 0.7 GiB.
- Roslyn's references take about 515 ms whatever their size.

### Gate A

[docs/baseline/2026-11-20-gate-a.md](docs/baseline/2026-11-20-gate-a.md) holds the run, its inputs and how to reproduce it with [scripts/gate-a](scripts/gate-a), whose worker is a measurement harness, not the product worker. The C# backend is a worker that loads one base solution and forks it per worktree; what it must do to answer as the server does is in [ADR 0003 §2](docs/decisions/0003-semantic-workers.md#2-per-language).

- **Evidence:**
  - References and diagnostics equal a dedicated `roslyn-language-server` and `--daemon-mode` sessions in GameEngine's base, in eight forks of five edits each and in the base after them. A `Kiln.Foundation` signature change gives the same errors in three dependent files on both sides, in its fork alone.
  - Each fork adds 83 to 249 MiB of private commit; the base and eight forks hold 2.8 GiB, daemon sessions 6.9 GiB.
  - One load or two concurrent loads of the base change no file under `obj`.
- **Not proven:** fork memory after wider queries; added or removed documents; the worker's idle CPU; one run on one busy machine.

### Gate B

[docs/baseline/2026-11-21-gate-b.md](docs/baseline/2026-11-21-gate-b.md) holds the run, its inputs and how to reproduce it with [scripts/gate-b](scripts/gate-b), which speaks LSP to gopls directly. The Go backend is one `gopls serve` daemon with a session per view; what it must do on a base checkout is in [ADR 0003 §2](docs/decisions/0003-semantic-workers.md#2-per-language).

- **Evidence:**
  - Definitions, references and diagnostics are equal between eight sessions rooted at Tracker's base with overlays and eight rooted at worktrees with the same edits, and in the base after them. A signature change gives errors in its callers in another package, in its session alone. The same run asking diagnostics by `didSave` loses every added file (17 differences).
  - With eight sessions open, each after the first adds 54 MiB of live heap, 54 MiB of commit and 80 MiB of job peak on average; the second alone adds 148 MiB of heap, a step that follows its overlay. Worktree-rooted sessions in one daemon cost about the same.
  - Once quiet, a daemon spends no CPU, with or without watch registration; the first minute after a load costs 2.7 to 4.7 s.
- **Not proven:** wider queries, build tags; a cold Go build cache; concurrent sessions; one run on one busy machine.

### Gate C

[docs/baseline/2026-11-21-gate-c.md](docs/baseline/2026-11-21-gate-c.md) holds the run on the coordinator, its inputs and how to reproduce it with [scripts/gate-c](scripts/gate-c). typescript-language-server cannot serve a worktree from a base checkout, so the TypeScript plugin declares its own checkout ([ADR 0003 §2](docs/decisions/0003-semantic-workers.md#2-per-language)).

- **Evidence:**
  - A process rooted at the base with an overlay answers as one rooted at the worktree for edits of existing files, including a signature change whose error reaches its caller in that process alone, and as the base once the overlay closes.
  - Of four added files, only one in an existing directory with a project importer joins the configured project, and only if it opens first or after a project reload; the others stay inferred, with `TS2307`. A deleted file shown empty gives `TS2305` where the worktree gives `TS2307`. Leaving one file out of a passing overlay makes the comparison fail.
  - The passthrough's synchronous diagnostics answer for the last change sent in every round, and for an unopened file as tsc does.
  - A coordinator checkout needs `node_modules` and `.hutch/devkit`; with both, tsc reports the main checkout's 84 errors.
- **Not proven:** `tsc --lsp`; projects with references or several `tsconfig` files; installing `node_modules` per worktree; CPU with background analysis off, which 4.4.0 cannot do; one run on one machine.

### Language-server worker

`crosscut_lsp::LspWorker` runs any `LspServer` description as a `SemanticWorker`. Its behaviour is in [ADR 0003 §4](docs/decisions/0003-semantic-workers.md#4-contracts). A server whose `Extensions` say so gets the Crosscut extensions of [ADR 0005 §8](docs/decisions/0005-csharp-worker.md#8-crosscut-extensions-to-the-protocol): `$/crosscut/coverage` notes join their request's answer by ID (dropped with a failed, cancelled or abandoned request), `crosscut-generated:` locations become `ResolvedFile::Generated` with their text from `crosscut/generatedText` once per document per revision (also `SemanticWorker::generated_text`), and `crosscut/failed` fails the views and resolves `stopped`.

- **Evidence:**
  - `crates/lsp/tests/worker.rs` runs against a scripted fake server (`crates/lsp/tests/support`). The fake speaks real framing over operating-system pipes and loopback TCP, run in-process by a fake process host.
  - Unit tests cover framing, URIs and byte-order marks.
  - The real-server test `cargo test -p crosscut-lang-go --test gopls_worker -- --ignored` drove gopls v0.24.0. One daemon served two checkouts, which resolved the same call to different files with complete coverage, and save-triggered diagnostics came back complete.
  - The extensions, against the scripted fake: a cancelled request's coverage never reaches a later answer, a generated URI round-trips and its text is fetched once per call, and a reported failure stops the worker with its reason; each with extensions off as before.
- **Not proven:** the real C# worker has run through `LspWorker` for definition, references, diagnostics and generated text on GameEngine ([C# plugin](#c-plugin)), by hand only; in the check, coverage notes and generated documents are exercised against the scripted fake. The revision re-check after `crosscut/generatedText` answers has no test. The gopls run covers own-checkout views only. typescript-language-server runs through the worker in the daemon tests; Roslyn's dedicated server has not. Its process host is a `std::process` test double, with no job object, memory claim or CPU class.

### Transport and fairness

`crosscutd` (`apps/daemon`), MCP through `rmcp` (`crates/mcp`), and the CLI's byte-proxy bridge and `daemon start|stop` (`src/`) serve the workspace lifecycle. `apps/daemon/src/admission.rs` admits every connection's calls machine-wide under the repository each names (its anchor, read from disk for a path or from the registry for a workspace), through the one fair queue the store also uses (`crates/contracts/src/fair.rs`); once resolved, operations carry the repository in `cx.for_repository`. Read-only tools carry MCP's `readOnlyHint` (`reads_only` in `crates/protocol/src/dispatch.rs`), so Claude Code and Codex run them side by side. The design is [ADR 0002 §2](docs/decisions/0002-identity-transport-and-backends.md#2-transport-and-daemon-lifecycle).

| Behaviour | Evidence |
|---|---|
| Real Claude Code and Codex get the workspace and the structured error through the real bridge | `tests/fake-model/crosscut.test.ts` under `-Harness`: Claude Code 2.1.327 and Codex CLI 0.147.0 launch `crosscut.exe mcp` against a disposable `CROSSCUT_HOME`. Codex shows its model the structured content only. |
| One daemon, however many start at once | `only_one_of_several_concurrent_daemons_claims_the_pipe`, `concurrent_first_bridges_start_one_daemon_and_each_gets_its_own_answer` |
| Only the current user can open the pipe | `the_pipe_grants_access_to_the_current_user_alone`. Rejection of remote clients is configured but untested, since it needs a second machine. |
| A preamble mismatch is a plain error | `a_preamble_of_another_version_or_shape_is_refused_with_a_plain_message_and_closed`, `a_refused_preamble_is_the_bridges_plain_error` |
| Direct mode serves the lifecycle and every error class | `direct_mode_serves_the_lifecycle_and_answers_each_malformed_line_with_its_json_rpc_error`, `a_cancelled_direct_request_answers_cancelled_while_its_git_is_still_held` |
| Closing a connection cancels its calls and releases only its own attachments | `closing_a_direct_connection_with_a_call_in_flight_releases_at_once`, `closing_an_mcp_connection_with_a_call_in_flight_releases_at_once`, `closing_a_connection_releases_only_its_own_attachments` |
| One MCP connection serves two repositories at once | `one_mcp_connection_serves_two_repositories_at_once_each_with_its_own_answer` |
| Admission by repository, and a connection's limits | `a_burst_from_one_repository_fills_its_own_queue_while_another_repositorys_calls_succeed`, `two_worktrees_and_two_spellings_of_one_repository_share_its_share`, `an_mcp_connection_refuses_a_call_past_its_places`, `a_direct_client_that_never_reads_is_no_longer_read_and_others_are_still_served`, `admission::tests`, `fair::tests` |
| Isolation across repositories and lifetimes | `apps/daemon/src/isolation_tests.rs`, through the pipe with the real C# and Go plugins: two repositories sharing a symbol and file names answer each session from its own workspace; two C# repositories on one tree get a worker each; a lead disconnected mid-call leaves its reviewer and the other repository served; a worktree recreated at its path refuses the old handle, cursors and revision. Each red under a mutation. |
| Idle exit, stop, and end of file for the host | `the_daemon_exits_after_its_idle_period_and_never_while_a_client_is_connected`, `daemon_stop_answers_then_ends_the_daemon_and_every_connection`, `daemon_start_and_stop_manage_the_daemon_of_the_state_directory`, `the_host_sees_end_of_file_when_stdin_closes_although_the_daemon_lives_on`, `the_bridge_tries_again_when_a_daemon_closes_without_answering` |
| Both MCP handshakes | `a_stateless_request_is_served_without_initialize` (tested on the translation only, since neither CLI sends it yet) and every daemon MCP test (`initialize`) |

**Untested** (each checked by reading): the listener preferring a waiting client over an idle exit; the retry of a failed pipe instance; request-ID generations; the daemon holding its pipe name until its process ends.

### Direct client and daemon usage

`clients/typescript` (`@crosscut/client`, Bun only). `CrosscutClient` manages one daemon: `status`, `usage`, `start`, `stop` and `connect`. `CrosscutConnection` calls the operations. Its types are generated from the wire schema. `daemon.usage` is measured by `crates/host/src/usage.rs` (the daemon's job object, read through `sysinfo`) on the measuring thread in `apps/daemon/src/usage.rs`. The design is [ADR 0002 §2](docs/decisions/0002-identity-transport-and-backends.md#2-transport-and-daemon-lifecycle) and the [client README](clients/typescript/README.md).

- **Evidence:**
  - The 19 client cases under `-Harness` run against the real daemon and against stand-ins built from the protocol fixtures. Their names are in `check.ps1`.
  - `the_direct_clients_generated_types_match_the_schema`
  - `state_dirs_match_the_shared_fixture` and `pipe_names_match_the_shared_fixture`
  - `daemon_status_reports_the_daemon_and_is_answered_while_every_thread_is_held`
  - `daemon_usage_counts_the_daemon_and_every_helper_it_started`
  - `the_meter_measures_its_job_holds_nothing_open_and_keeps_exited_processes_in_its_totals`
  - `usage::tests` in `crosscut-host` and in the daemon

### Indexer

`crosscut_service::indexer::Indexer` ([indexer.rs](crates/service/src/indexer.rs)) drives the stores from the walk, one pass per workspace at a time. A pass walks the checkout and records the nested checkouts it found, so status lists nested repositories. It learns each file's content from the stat cache or by reading it (`GitSourceReader::read` in `crates/host`). It publishes an amendment when the changes fit the overlay. Otherwise it picks, from the previous base, its sibling workspaces' bases and the base of `HEAD`'s trees, the sealed one that leaves the smallest overlay, and builds the `HEAD` base when none fits. That base holds the trees' bytes as a fresh checkout writes them (`GitSourceReader::tree`, the `gix` filter pipeline), keyed by the trees, their conversion hashes and how files are assigned to profiles. A checkout that differs from every tree by more than one batch gets a base of its own listing. The pass then stores the facts the view lacks, after their entries, naming each changed path's previous content; posts names for the base and the overlay; records stats; and collects the revisions before the new one. A base being collected is collected to the end and rebuilt. Each base keeps its origin (`BaseOrigin`): the one Git tree whose checkout writes every file it holds, if one does, and the conversion hash. A snapshot names its revision's base with that origin (`ViewStore::revision_base`), and its differences are the revision's overlay. Extraction shares one set of worker slots across every pass. `workspace.open` starts a pass without waiting, `workspace.index` waits for one that starts after the call, and `workspace.status` reports the last pass, the latest revision and its counts. The design is [ADR 0002 §7](docs/decisions/0002-identity-transport-and-backends.md#7-index-storage-details).

- **Evidence:**
  - `apps/daemon/tests/indexing.rs` runs the real daemon over its pipe as an MCP client. Two worktrees of one repository and a second repository are opened and indexed by concurrent calls on one connection. After an edit, only the edited worktree publishes and parses one file. The worktrees share a base and the repositories do not. Each workspace's lookup finds its own definitions and examines only its own view's candidates.
  - `apps/daemon/src/indexing_tests.rs` uses the daemon's real parts: Git, the walk, `gix`, the extractor with the shipped plugins, and SQLite. It shows that:
    - a sibling worktree on the same commit shares the base and parses nothing;
    - a base built while a worktree has unstaged edits holds the tree's bytes, and the overlay holds the edit;
    - a reindex reads only changed files and parses the edit incrementally, and a removed file's stat is forgotten;
    - superseded revisions are collected;
    - lookups examine only their own view's candidates, across repositories and worktrees;
    - status lists a nested repository after a pass and keeps it on reopen;
    - an overlay that would pass 1,024 files moves the view to a listing base and back;
    - a base left `Deleting` is collected and rebuilt;
    - concurrent passes build one base once;
    - a requester that gives up stops waiting while the pass publishes, and another waiting alongside it gets its answer;
    - an amendment the overlay cannot hold (600 files, then 600 more) moves the view to another base;
    - status answers for the latest revision when a pass collects the one it read, using a hook between status's two reads;
    - a submodule that is not checked out stays listed after a pass;
    - a snapshot on a tree base names `HEAD`'s tree and a non-zero conversion hash, a clean sibling names the same base, and the edited view's differences are its one edit (red with differences paging the whole view).
  - The sources are data in `tests/fixtures/indexing`. Six controls each failed the test that guards them: dropping the previous content, building on a `Deleting` base, not recording nested checkouts, not collecting revisions, status not asking again, and the walk replacing the probe's submodules.
  - `crates/host/tests/source.rs` checks the tree's bytes against a fresh clone under three `core.autocrlf` settings and against the tree's own attributes. It also checks submodules, a prefix, a linked worktree, cancellation, and reads of working files.
- **Not proven:**
  - Measured on fixtures of a few files only, never on a large repository.
  - No test reaches splitting a fact batch at `FACT_ROW_LIMIT`, a file whose facts pass it, or a tree base larger than one write batch.

### Symbol search

`graph.search_symbols` (MCP tool `graph_search_symbols`) finds definitions by exact name or case-insensitive prefix, optionally of some kinds and beneath one directory, in a workspace's latest revision, in pages. `Registry` implements `StructuralQueries` ([registry.rs](crates/service/src/registry.rs)): it resolves the workspace, checks a cursor's workspace, holds the revision through `Indexer::snapshot` and asks the `GraphProvider`. `StoredGraph` ([graph.rs](crates/service/src/graph.rs)) answers from `SymbolIndex::definitions`. It reports the revision, the provider (`tree-sitter` with the daemon's and extractor's versions) and coverage: complete, or the store's gaps beneath the directory searched (up to 16 files, each a parse error or not yet indexed, then one `limit_reached` gap pointing at `graph.index_coverage`), plus one gap per language and extension whose files the workspace's last pass found but no rules index, because the plugin has none for them or they cannot be used (`Indexer::uncovered`; `backend_loading` until this daemon's first pass of the workspace ends). Files no plugin owns are not gaps. A kind no language defines is refused, and a cursor this search did not issue is `invalid_argument` (`StoreError::ForeignCursor`). A held revision is never collected ([snapshot.rs](crates/service/src/snapshot.rs)). A cursor holds its revision for 5 minutes after its last use, at most 8 per workspace, and a pass collects every revision neither held nor latest. A revision that may already have been collected is refused, so a cursor past its grace is `revision_expired`. The first page reflects every change completed before the call ([Read your own writes](#read-your-own-writes)). A workspace with no revision yet waits for the pass running or queued (`Indexer::indexed`), else starts one. Status reports `search_symbols` available for each language whose rules can be used, whatever the plugin's own capabilities say. A symbol kind's word (`SymbolKind::word`) is the one vocabulary for plugin queries, the store and the wire; the schema lists the built-in words, so the TypeScript client offers them and still accepts a language's own. Each symbol carries a handle and gives its qualified name (the names of the definitions it is inside, outermost first, then its own, joined by `.`), the line of its name and the lines of its body, numbered from 1, beside its byte ranges. The extractor counts lines as language servers do (`LineIndex`), and the store writes each definition's containers into its `defs` row, so a hit costs no further read.

- **Evidence:**
  - `two_worktrees_and_a_second_repository_index_and_search_through_one_mcp_connection`: through the real daemon over MCP, the three workspaces are searched by concurrent `tools/call` on one connection. Each answer holds only its own workspace's definitions, at the revision its pass published, from `tree-sitter`, complete.
  - The scripted Claude and Codex cases run a search through the real bridge, and the model receives the workspace's definitions with revision, provenance and coverage.
  - `apps/daemon/src/search_tests.rs`, over the daemon's real parts: a search waits for the first pass, and one made while it walks starts no other; exact, prefix, kinds and directory; pages by cursor; a declared kind is searched and an unknown one refused; a cursor of another search is `invalid_argument` and a sibling worktree's `wrong_scope`; a cursor survives a publishing pass, and the least recently used past eight expires; a file that does not parse makes the answer partial and names it; files a language has no rules for, or whose rules cannot be used, make the answer partial in a workspace that has them only, and the latter are unavailable in status; an answer before this daemon's first pass of the workspace says coverage is not known.
  - `snapshot::tests` cover holding: a held revision bounds collection, a revision collected between reading the latest and holding it is refused, and a workspace first seen holds nothing older than its latest.
  - Qualified names and lines: `a_symbol_carries_its_qualified_name_and_lines` and the MCP test check repo-a's members against `cases.json`, through the operation and on the wire; `a_definition_hit_carries_its_lines_and_containers` stores names holding `:` and non-ASCII text; `a_span_is_the_lines_of_its_first_and_last_bytes` covers every line terminator; the structural fixtures record each definition's body lines, and the render checks each name's line.
  - The wire: request and response fixtures, the schema, `dispatch_runs_a_symbol_search_with_every_parameter`, `a_malformed_search_is_refused_before_it_reaches_the_operation`, and the client's `searchSymbols` against the fixtures. The client's generated types hold one type per schema definition, and `WireSymbolKind` keeps its words, which the TypeScript compiler checks.
- **Not proven:**
  - Only on fixtures of a few files; the store's lookup cost is proven in `crates/sqlite`, not through the operation.
  - A reader holding a revision while a pass collects is shown on `Revisions` alone, not with a pass running during a search.
  - The first search of a cold workspace waits for its whole first pass, which at the target size may outlast a client's timeout.
  - No fixture holds a lone carriage return, so that the extractor's lines follow `LineIndex` rather than Tree-sitter's rows is shown on `LineIndex` alone.

### Graph operations

`graph.file_outline`, `graph.index_coverage`, `graph.neighbors` and `graph.trace_paths` (MCP `graph_file_outline`, `graph_index_coverage`, `graph_neighbors`, `graph_trace_paths`, all read-only) answer from the stored index beside symbol search. Every structural query goes through `Registry::structural` ([registry.rs](crates/service/src/registry.rs)): resolve, its own argument check, the cursor's workspace, `Indexer::current` for a first page, a held revision, the provider, then the uncovered-language and freshness gaps. Each operation's cursor starts with its own word (`outline.`, `gaps.`, `edges.`; a search's is bare hex), so one is never read as another's.

- **Outline** (`StoredGraph::outline`, [graph.rs](crates/service/src/graph.rs)): one file's definitions in fact order with kinds, ranges and containers. A file with parse errors keeps its definitions and is a `parse_error` gap; a file no rules index, or not yet indexed, is a gap, never an empty complete outline; a path the revision lacks is `invalid_argument`. Its cursor carries the file's content hash.
- **Coverage report**: the view's files, files indexed and files with parse errors, and a page of gaps beneath `under` in path order.
- **Neighbors and traces** ([edges.rs](crates/service/src/edges.rs)): a reference's candidates are the definitions of its name in the view, in the referring file's language, up to 8; each is its own `Inferred` edge carrying the candidate count, so same-named definitions give ambiguous candidates. Only containment is `Resolved`. A trace follows outgoing edges breadth first, each path visiting a symbol once, and is partial with `limit_reached` when depth, path count or its budget (512 symbols, 4,096 open paths) cuts it. A handle carries its qualified name, so a handle from before an edit in the same file still finds its symbol; one that names nothing is `invalid_argument`, and another workspace's handle is `wrong_scope`.
- `FactStore::get_all` asks `get_many` again for the keys a bounded answer left out; nothing calls it yet.
- **Evidence:**
  - `apps/daemon/src/outline_tests.rs`: every structural fixture's outline matches its `.facts` at the latest revision; an unstaged edit made just before the call is in the outline; a parse-error file and an unindexed file are gaps; coverage totals, gaps, `under`, paging and an edit fixing a broken file; another worktree's cursor is `wrong_scope`, another file's or operation's `invalid_argument`.
  - `apps/daemon/src/edge_tests.rs`, over `tests/fixtures/edges/cases.json`: callers and callees with their sites in C#, Go and TypeScript; an edit just before the call; same-named definitions as ambiguous candidates; traces within their depth and partial when cut, complete when none exists; a deleted declaration's edges gone and its handle refused; another workspace's handle or cursor refused.
  - `fact_store::get_all_returns_every_files_facts_when_together_they_pass_the_row_limit`; the dispatch tests, wire fixtures, TypeScript client cases and MCP tool and read-only lists for all four. The scripted Claude and Codex cases call every graph tool through the real bridge; for neighbors and traces they receive a resolved `contains` edge, two candidate `calls` edges with `candidates: 2`, and a complete traced path. Each new test went red under a mutation.
- **Not proven:**
  - Fixture-sized only: the cost of an outline, a coverage report and an incoming neighbors page (one keyed read per distinct referring file) at the target size is unmeasured.
  - Edges match by name alone, with no receiver or import resolution, and their sites have byte ranges but no line numbers.

### Graph corpus and replay

Milestone 3's provider decision: **Tree-sitter stays the graph provider**, and the CBM adapter is not built. The graph answers structure fast and marks what it cannot resolve as `candidate`; a compiler-exact answer comes from the language servers' `references` and `definition` ([Semantic routing](#semantic-routing)). Against the gates: the corpus gives every recorded answer or its recorded miss, the replay finds every expected answer, warm latency is far inside 100 ms, and a byte-identical sibling parses nothing ([Indexer](#indexer)). One focused revision ran on the measured misses: error recovery, the C# grammar's main branch, field references, implementation edges, Go receivers and summarised trace gaps.

- **Corpus:** `tests/fixtures/corpus/<language>/<case>/` (format in its [README](tests/fixtures/corpus/README.md)), 20 cases in C#, Go and TypeScript: basics, a malformed file mid-edit, a deleted declaration, an ambiguous receiver, interface dispatch and implementations, struct members through a value, `ref`, `in`, a pointer and `this`, and for C# explicit interface implementations and extension methods. Each records the correct outline, search hits, edges, traces and gaps; where Tree-sitter differs, a known miss with its reason and actual answer. `corpus_tests::every_corpus_case_gives_its_recorded_answer_or_its_recorded_miss` fails, naming case and field, on an answer that matches neither, or on a known miss that starts passing. Tree-sitter passes 104 of 134 fields (C# 37 of 52, Go 35 of 43, TypeScript 32 of 39).
- **Replay:** [the 2026-11-22 record](docs/baseline/2026-11-22-graph-replay.md), `scripts/graph-replay`: 16 everyday tasks through the real bridge on clones of GameEngine, Tracker and the coordinator at the baseline commits. Every expected answer is found and none missed; coverage is honest. After the revision, GameEngine's callers of `OperationException.InvalidParams` have 449 sites: the 407 Roslyn finds, 41 `KilnException.InvalidParams` candidates and one extra not yet identified. Warm p95 through MCP: search at most 1.2 ms, neighbors at most 8.6 ms (target 100 ms), traces 77–220 ms.
- **What Tree-sitter still misses** (30 corpus fields): name-only matching ignores the receiver and qualifier, so ambiguous receivers, interface dispatch, explicit implementations and extension methods get extra candidates (on GameEngine, 41 of 449 callers and 32 of 39 callees); a Go receiver type is matched by name, not within its package; a TypeScript constructor parameter property is outlined in the constructor; a half-typed TypeScript declaration is dropped. Wrong candidates are always marked `candidate`.
- **Evidence:** the corpus test, red under every edge marked resolved and under a known miss given its correct answer; the replay record.
- **Not proven:** the corpus is small and judged by hand, not by a compiler oracle; the replay's expected sites are counts from the baseline's compiler run, not a site-by-site list; warm latency is one idle connection.

### Read your own writes

[ADR 0006](docs/decisions/0006-read-your-own-writes.md). `crosscut_host::watch::DirectoryWatcher` ([watch.rs](crates/host/src/watch.rs)) keeps one overlapped `ReadDirectoryChangesW` reader per checkout root, with a 64 KiB buffer and a classification thread that counts a change by the walk's rules and Git's, and answers barriers with a delete-on-close cookie. `crosscut_service::watches` ([watches.rs](crates/service/src/watches.rs)) shares one watch per root identity among the clients attached to it, keeps the change sequence, the pending paths and the watermark, stats the repository state files and debounces background passes by 200 ms. `Indexer::current` settles the first page of a symbol search: barrier, state files, then a catch-up pass within 2 s, or a `checkout_changed` or `checkout_unwatched` gap. A pass given paths re-reads only them (`TreeWalker::walk_paths`, listing each path as the disk spells it), and a rescan, a moved `HEAD` or more than one batch of paths makes a full pass that chooses the base again. Extraction slots go to interactive passes first, taking turns by repository, with a guaranteed background turn. A cursor holds its revision for 5 minutes after its last use, at most 8 per workspace, and a pass collects every revision neither held nor latest. `workspace.status` reports an unwatched checkout. `Watches::Activity` implements `CheckoutActivity` for the views to come.

- **Evidence:**
  - `apps/daemon/tests/freshness.rs`, through the real daemon over MCP: 200 rounds of write-then-search on a main checkout and on a linked worktree, each answered with the name just written, complete, with at most 2 revisions retained.
  - `apps/daemon/src/freshness_tests.rs`, over the daemon's real parts:
    - a touch runs one pass and publishes nothing;
    - bursts, including one past the path limit;
    - directories, rule files, renames, case-only renames of a file and a directory, and walk-pattern edits;
    - an overflow while a barrier waits, in both cookie placements, with the checkout still watched;
    - commits, branch switches, `info/exclude` and `core.excludesFile` seen without a counted change;
    - a worktree's lifetime;
    - 1,000 calls leaving `git status` unchanged;
    - the 2 s bound, a cancelled waiter, a late cookie, three timeouts and a reopen, and an unwatched checkout;
    - an isolation record.
  - `crates/host/tests/watch.rs` and `walk.rs`:
    - classification, a delayed sink (the negative control), never joining an earlier cookie, a deterministic overflow and a deleted root;
    - state files and walks of paths.
  - `snapshot::tests`, `search_tests::a_cursor_survives_a_publishing_pass_and_the_least_recently_used_past_eight_expires`, the new `view_collection` tests and the three `slot_tests`.
  - [GameEngine record](docs/baseline/2026-11-21-read-your-own-writes.md), through the three ignored measurement tests with `CROSSCUT_MEASURE_ROOT`: barrier p95 0.32–0.34 ms idle and 0.46–0.50 ms during a cold build, against the 1 s timeout; no overflow; a search after a one-file edit at p95 17–21 ms, none stale of 80; the watch about 1.5% of one core over a 100 s build.
  - Mutations that went red: no barrier in `Indexer::settle`, a no-op `check_state`, no `resolve_all` on overflow, no lookup of the disk's spelling, and no re-tally in passes given paths.
- **Not proven:**
  - The GameEngine record covers a linked worktree only, a cold `-m:4` build with no overflow, and searches through the composed service rather than over MCP ([its limits](docs/baseline/2026-11-21-read-your-own-writes.md#what-this-does-not-prove)).
  - Mapped and `subst` drive roots are untested; only UNC strings are.
  - A failed watch's re-establishment with backoff, a failed cookie, and the last detach dropping the watch have no test of their own.
  - Every harness except the timeout tests uses a 10 to 30 s barrier timeout, so the harnesses cannot catch a barrier that is slow in practice.

### Base checkouts

`crosscut_host::BaseCheckoutStore` ([base.rs](crates/host/src/base.rs)) implements `BaseCheckouts` ([ADR 0003 §1](docs/decisions/0003-semantic-workers.md#1-one-base-many-overlays)): one checkout per repository, tree, conversion hash and spec, under the state directory's `base-checkouts`, written through the same `gix` pipeline as the base map (`source::with_tree_files`) and limited by the spec's non-cone sparse patterns. Concurrent acquisitions share one preparation, which ends only when its last waiter leaves; a marker written last makes a checkout trusted, so failed, cancelled or panicked preparations leave nothing reused, and a restarted daemon keeps marked checkouts as idle. A request with a stale conversion hash or a tree name Windows cannot write as itself is refused. Idle checkouts are deleted after the grace period, and every checkout counts against a disk budget (32 GiB, `CROSSCUT_BASE_CHECKOUT_DISK_GIB`) that evicts idle ones oldest first; `daemon.usage` reports it as `base_checkouts`. Prepare steps run through `crosscut_host::JobProcessHost` ([spawn.rs](crates/host/src/spawn.rs)), each started suspended in a kill-on-close job nested in the daemon's, with CPU classes as the job's priority class.

- **Evidence:**
  - `crates/host/tests/base_checkout.rs`, real Git and real `cmd.exe` steps: coalescing, a cancelled waiter, the last waiter ending a running step, a stale and a different conversion hash, the grace period and `grace_at_least`, the disk budget and eviction order, bytes equal to the base map under two `core.autocrlf` settings with sparse patterns, a failed step, a panicking preparation, refused names, and a reopened store. Each went red under a mutation.
  - `crates/host/tests/process_host.rs`: a tree of a shell, a second shell and two pings is measured, counted in its starter's job, moved between CPU classes and ended whole by `kill` and by drop.
  - `daemon_usage_counts_the_daemon_and_every_helper_it_started` reports `base_checkouts` through the pipe.
- **Not proven:**
  - Only toy views acquire a checkout so far ([Semantic routing](#semantic-routing)); no shipped plugin places one.
  - An abandoned preparation's bytes staying counted until deletion has no test.
  - Prepare steps make no memory claim; no memory budget exists.

### Semantic routing

[ADR 0003 §4](docs/decisions/0003-semantic-workers.md#4-contracts). `crosscut_service::semantic::Semantic` ([semantic.rs](crates/service/src/semantic.rs)) answers `SemanticQueries::definition`, which `Operations` now includes: it validates the workspace, settles freshness with `Indexer::current`, builds the view from the plugin's `ProjectDiscovery` and fingerprinted inputs, computes `inputs_changed` from the snapshot's differences, and lets the backend place it on a base checkout or the worktree's own (with its `CheckoutActivity`). One worker per `WorkerKey` starts at its first call and holds its policy's views (least recently used idle view closed) and concurrent requests (`Slots`, moved out of the indexer into [slots.rs](crates/service/src/slots.rs): interactive first, repositories in turn). A newer revision on the same base and inputs syncs; any other change closes and reopens. A stopped worker restarts with doubling backoff and reopens its views; after three consecutive failures it is given up, and its views, calls and workspace status carry the reason. Idle workers stop, and the base store's grace is raised to their idle stop. An operation the file's plugin marks unavailable is refused before routing. References (paged, with `include_declaration`), diagnostics (a file or its whole project, paged) and a generated document's text at a named revision take the same path; a cursor or revision of another workspace is refused before routing. `semantic.definition`, `semantic.references`, `semantic.diagnostics` and `semantic.generated_text` are on the wire, in the TypeScript client and as MCP tools, with generated locations and `NotSearched` gaps.

- **Evidence:**
  - `apps/daemon/src/semantic_tests.rs`, the composed service over a toy plugin and the scripted fake server through the real `LspWorker`: sixteen views over eight worktrees and two repositories on a policy of eight; placement on the shared base or the worktree's own checkout by inputs; a changed input reopening a view on its own checkout; a shared-base view syncing in the same session; one repository's burst not holding up another's call; a server crashing on every start given up after three spawns; a stopped server restarted with its views reopened; a base checkout kept across an idle stop; an edit during a call making it partial with `checkout_changed` and the next one complete through MCP. Each went red under a mutation.
  - `references_and_diagnostics_answer_each_worktree_from_its_own_bytes_as_they_stand` and `a_generated_locations_text_is_readable_at_its_revision_and_expires_after_a_sync` in the same file, each red under its mutations (no freshness settle, no owner check, no lines, wrong revision).
  - `dispatch_runs_a_definition_by_line_or_by_offset`, `dispatch_runs_references_diagnostics_and_generated_text`, the wire fixtures and the TypeScript client tests round-trip a generated location and a `not_searched` gap.
  - The scripted Claude and Codex sessions call `semantic_definition` through the real bridge and receive a typed `Unavailable` for a language with no backend.
- **Not proven:**
  - Each plugin's answers are proven on its own fixtures ([C# plugin](#c-plugin), [Go and TypeScript plugins](#go-and-typescript-plugins)).
  - Interactive-first ordering is tested in `slots::slot_tests` only, not through the service.
  - Memory claims and eviction (`first_view_bytes`, `later_view_bytes`) wait for a memory budget, and EcoQoS and job CPU weights are not built.

### C# plugin

[ADR 0005 §2–4](docs/decisions/0005-csharp-worker.md#2-one-process-per-base-solution), in `plugins/csharp/src`. `discovery.rs` finds solutions, else project files, in one pass kept per revision, honours `solution`, and gives the fixed input kinds plus the table's `inputs` as both `SemanticInputs::files` and `read_from_disk`, so editing, adding or deleting one sends the view to its own checkout; `.editorconfig`, sources and `crosscut.toml` do not (the table reaches the fingerprint as settings). `backend.rs` places a view on an unchanged base under the key repository + tree + conversion + solution + table without `server.settings` and `server.unset`, with prepare steps `dotnet restore` of the solution, then `dotnet build` for each `build` entry and `dotnet restore` for each `restore` entry ([ADR 0005 §4](docs/decisions/0005-csharp-worker.md#4-the-base-checkout-and-its-build) says why); a glob entry becomes `PrepareStep::each`, run per matching written file in path order (`crates/host/src/base.rs`). A base on the tree of its repository's `HEAD` is an unregistered linked worktree of it (`link_repository` in `crates/host/src/base.rs`), so GameEngine's build finds ISPC. A fork key starts the bundled C# worker (`worker.rs`, extensions on, its log in `worker.log`); an own key starts `roslyn-language-server`, found on `PATH` through its `.cmd` shim (`crates/host/src/spawn.rs`). The plugin offers definition, references and diagnostics. `settings.rs` checks `solution`, `build`, `restore` and `inputs`. `scripts/check.ps1` publishes the worker to `target\debug\csharp-worker`.

- **Evidence:**
  - `tests/scenarios/csharp/load_inputs_choose_the_checkout.json`, `solution_setting_selects_the_load.json` (a daemon whose plugin starts no server) and `overload_in_one_worker.json`, the real plugin over the daemon's parts (a recording wrapper is the only double): every fixed input kind edited, a deleted props file, an added targets file and an `inputs` match go to their own checkouts under distinct keys, while `.editorconfig`, sources, a README and a walk-and-comment edit to `crosscut.toml` keep the primary's key and fingerprint; `solution` selects the anchor, a changed table gives a new key and fingerprint, and a missing solution is refused naming the setting; the overload fixture is answered in two worktrees at once by one real worker, each from its own fork.
  - `backend::tests` (sharing key, prepare order, which server each key starts), `worker::tests` and `a_step_for_each_matching_file_runs_once_per_written_file_in_path_order`. Each went red under a mutation.
  - The scripted Claude and Codex sessions, through the real bridge on one connection: two worktrees with `Caller.cs` byte-identical and an unstaged overload in B only are registered, searched and asked for the definition concurrently (both requests in flight, recorded by `tests/fake-model/record-mcp.ts`), each answer at its own workspace and revision; a reviewer session attached to B gets B's answer, and `daemon.usage` shows one C# worker with one PID throughout.
  - `a_prepare_step_sees_the_repository_of_its_tree_without_touching_the_source`, `a_bare_program_name_starts_a_cmd_shim_on_the_processes_path`, and the `crates/lsp` readiness case (a reload ends when its progress ends), each red under its mutation.
  - GameEngine, by hand on a disposable clone with its `crosscut.toml` committed (both ignored tests in `shipped_tests.rs`): `a_gameengine_base_prepared_from_its_crosscut_toml_loads_without_errors` loads 68 projects with exactly gate A's four warnings and no declaration errors, `ISPC` unset. `gameengine_acceptance_through_the_daemon` (595 s) gives references and diagnostics on `OperationException.InvalidParams` equal to a dedicated `roslyn-language-server` on the same base (408, 409 and 408 references in the base and two edited worktrees, one making every `throw` in `Kiln.Editor` an error); `HueCry.Game.csproj` as `NotSearched` for `StableId`; `FixedList4.g.cs` readable at its revision; a definition of a method added just before the call; a `.csproj` edit served by the dedicated server; two trees over 1,024 files apart on two workers, 2.2 GiB committed together; the BuildHost in the worker's measured tree while it loads.
- **Not proven:**
  - The oracle runs behind the same `LspWorker` overlay sync, so a bug there shows on both sides. Diagnostics are compared as distinct sets without hints, since the dedicated server reports each IDE diagnostic twice.
  - "Within the budget" and "under GameEngine" in `daemon.usage`: no memory budget exists and usage has no per-repository attribution (milestone 5, Management).

### Go and TypeScript plugins

[ADR 0003 §2, §4](docs/decisions/0003-semantic-workers.md#2-per-language). Both answer definition, references, diagnostics and rename through the daemon ([Edit service](#edit-service)). gopls refuses an invalid name, which is `invalid_argument`; for TypeScript, which renames to any text, `LspServer::check_new_name` requires a JavaScript identifier (`unicode-ident`). A TypeScript rename at an import path moves the module's file, which typescript-language-server's answer leaves out, so the plugin asks tsserver's `rename` (`file_moved_by_rename_request`) and the plan names the move, which the edit service refuses as unavailable.

- **Go** (`plugins/go/src`): `discovery.rs` gives one project per checkout, anchored at the outermost `go.work`, else `go.mod`; its inputs are every `go.mod`, `go.sum`, `go.work` and `go.work.sum`, and it reads from disk those, `vendor/modules.txt`, cgo and assembly sources and every `//go:embed` target (parsed per file content). `backend.rs` runs one `gopls serve` daemon per process table (`crosscut_lsp::settings::process_table`), across repositories; a view with unchanged inputs is a session on the shared base (the whole tree, nothing prepared), any other a session on its own checkout. Diagnostics are asked by `gopls.diagnose_files` (`Diagnostics::PublishedBeforeAnswer`), never `didSave`.
- **TypeScript** (`plugins/typescript/src`): one project per checkout at its outermost `tsconfig.json`; inputs `tsconfig*.json`, `jsconfig*.json`, `package.json` and lockfiles, and every JSON file read from disk. Each view is a process of its own on its own checkout. Diagnostics are tsserver's `syntacticDiagnosticsSync` and `semanticDiagnosticsSync` through `typescript.tsserverRequest` (`Diagnostics::InAnswer`). `LspServer::missing_from_checkout` names the packages `package.json` declares that `node_modules` lacks, as a gap on every answer.
- **Evidence:**
  - the scenarios in `tests/scenarios/go` (`two_worktrees_in_one_daemon`, `inputs_move_a_view_to_its_own_checkout`) and `tests/scenarios/typescript` (`two_worktrees_in_their_own_processes`, `json_inputs_and_missing_packages`), with the real gopls and typescript-language-server over the daemon's parts (`shipped_tests::Recording` the only double), on `tests/fixtures/go-module` and `tests/fixtures/typescript-project`. Go: two worktrees asking at once are sessions of one daemon on one base, each answered from its own bytes; references after diagnostics keep an added file, even after it gains an import; an unstaged signature change reports errors in its callers in the other package, in that worktree alone; editing `go.mod`, adding `go.work` or editing an embedded file moves a view to its own checkout in the same daemon, and a source or README edit does not. TypeScript: two worktrees get a process each; package types resolve from each checkout's `node_modules`; diagnostics are complete for the revision and name TS2554 after an unstaged signature change in an unopened file; an edited JSON module gives TS2345 from its own checkout; an edited `tsconfig.json` changes the fingerprint; a checkout without `node_modules` names `greet` as a gap.
  - `crates/lsp`: `diagnostics_asked_by_a_request_come_from_its_answer_or_the_publications_before_it`, `what_a_checkout_lacks_is_a_gap_on_each_answer_until_it_is_installed`; the plugins' unit tests for embed parsing, inputs, daemon keys and tsserver decoding; the isolation case's Go agent now gets gopls's answers. Each new test went red under a mutation. `scripts/check.ps1` needs `gopls`, `go` and `typescript-language-server` on `PATH`.
- **Not proven:** a TypeScript view sees edits to unopened files only through tsserver's own watchers; the Go base is a full checkout, not sparse; no Tracker or coordinator measurement, cold cache, nested packages or multi-module `go.work`; the missing-package gap is `GapReason::Other`.

### Edit service

[ADR 0007](docs/decisions/0007-edit-service.md), `crates/service/src/edit.rs`. `semantic.prepare_rename` routes like every semantic call and holds a one-shot plan (at most 64 in the daemon) bound to its workspace, revision, project binding and each file's content; it writes nothing. `edit.apply` refuses another workspace's plan before resolving anything, then reads every file before any write and refuses changed bytes, a moved revision or binding, or a plan from a still-loading answer as `plan_stale`. It stages each file beside its target, journals the apply in SQLite (`crates/sqlite/src/journal.rs`), places each file by content, keeps the byte-order mark and line endings, and writes through the indexer (`Indexer::wrote`), so the answer's revision and the next search see the new name. Daemon start recovers an interrupted apply before serving; a file changed meanwhile is preserved and listed in `workspace.status` `recovered_edits`. On the wire, in the TypeScript client and as MCP tools (prepare read-only). The C# worker renames with Roslyn's `Renamer` and refuses a non-identifier as `invalid_argument`.

- **Evidence:** `tests/scenarios/csharp/rename_in_each_worktree.json` and `rename_stale_or_conflicting.json`, with the real C# worker: a rename in two worktrees of the overload fixture, each from its own bytes, with the call's revision and an immediate search holding the new name; a plan refused after another file changed, and after its last of three files changed, with nothing written; a rename after a byte-order mark, non-ASCII text and a surrogate pair in CRLF files changing no other byte; previews interleaved across two repositories and a plan with the other's workspace refused as `wrong_scope` before any write; and `apps/daemon/src/edit_tests.rs` (a writer that fails one replacement is the only double): an apply stopped after its first file, an external edit to its last, then recovery placing the rest, preserving the edited file and reporting it. The journal and splice unit tests, `dispatch_prepares_a_rename_and_applies_a_plan`, the wire fixtures and the scripted Claude and Codex case, which prepares, applies and searches through the real bridge. Each went red under a mutation.
- **Go and TypeScript:** `tests/scenarios/go/rename_across_packages.json` (two worktrees on one shared base, a file only one worktree has in its plan, the base untouched) and `tests/scenarios/typescript/rename_across_files.json` (an added file in its plan, a non-identifier refused with nothing written, an import-path rename unavailable); `crates/lsp` `a_file_a_rename_moves_that_the_answer_leaves_out_joins_its_operations` and `a_new_name_the_plugin_refuses_is_invalid_argument_and_never_sent`; the harness case also renames in Go. Each went red under a mutation.
- **Not proven:** creating, deleting or renaming files; plans surviving a restart; a preview too large for one answer.

### Maintenance scheduler

`Maintenance` ([maintenance.rs](crates/service/src/maintenance.rs)) runs the cycles [ADR 0002 §7](docs/decisions/0002-identity-transport-and-backends.md#7-index-storage-details) describes on a thread of its own, which the daemon starts after composition and stops, and waits for, before it releases the pipe. `Registry::maintain` drains retired workspaces through `Indexer::drain` (both `forget_workspace`s, bounded by `maintenance_drain_limit` and `maintenance_drains`) and prunes, inside its transaction, the leading run of those the prune would take that are drained, so one reopened since it was listed is skipped. A constraint failure while draining counts as a reopening only when the record is live again. The sweeps are `Indexer::sweep_bases` and `sweep_facts`, within `IndexerOptions::sweep_grace`. A pruned workspace's in-memory indexer state is dropped.

- **Evidence:** in `apps/daemon/src/maintenance_tests.rs`, over the daemon's real parts:
  - `the_scheduler_drains_a_retired_workspace_and_a_stopped_drain_resumes`: a workspace is indexed and its checkout deleted. The scheduler retires it and is stopped between two drain batches, leaving the retired record, a stat record and no revision. A refused drain step then fails the cycle and keeps the record. A scheduler started afresh prunes it and deletes its stat records, keeping the base and facts younger than its grace; one with no grace collects them.
  - `a_pass_whose_base_is_collected_before_it_publishes_chooses_again`: the base is collected between a pass's choice and its publication, and the same pass publishes.
- **Not proven:**
  - A workspace reopened between being listed and the prune is handled by re-listing inside the prune's transaction; no test reopens one at that moment.
  - A retired workspace whose drain keeps failing blocks the pruning of every workspace retired after it, since the store prunes oldest first; the cycle reports the failure each time.
  - The cost of a cycle at the target size, and its effect on interactive calls, is not measured.

### Restart, positions and configuration

Milestone 4's second item, with the real C# worker, gopls and typescript-language-server on the small fixtures.

- **Restart and stale diagnostics** (`apps/daemon/src/restart_tests.rs`, one test per language): a server killed from outside while an unstaged edit is broken and then mended restarts at the next call, which answers complete at the current revision with no old error; another repository's process keeps its PID; a TypeScript call made as its server dies is still answered. A given-up worker key is tried again after 30 s, doubling per give-up up to sixteen times ([ADR 0003 §4](docs/decisions/0003-semantic-workers.md#4-contracts); `semantic_tests::a_given_up_server_is_tried_again_after_a_wait_and_serves_once_installed`). Server log directories are numbered across the daemon, so two workers of one server never share one (`every_process_of_a_daemon_gets_a_log_directory_of_its_own`).
- **Cancellation** (through MCP, typescript-language-server): cancelling the call that owns a coalesced request sends `$/cancelRequest` and frees its slot, the sharing call sends its own and is answered, and cancelling a call only waiting sends nothing. `apps/daemon/src/spawned.rs` records processes around the real host and can hold back their output.
- **Positions** (`tests/scenarios/<language>/configuration_and_positions.json`, played through `crosscut_protocol::dispatch` by `apps/daemon/src/scenario_tests.rs`): per language, a declaration on a byte-order-mark line after a combining mark and a surrogate pair, in CRLF, and its uses: definition, references, a diagnostic and a rename give the right bytes, lines and 1-based character columns, and the rename changes only the name's bytes. Locations and preview edits carry `span` (`LineIndex::char_position`, `char_span`, `char_offset`); a request's column no longer counts a byte-order mark; `LspServer::byte_order_mark` is `Counted` for gopls, which counts the mark in files it reads.
- **Configuration-only edits** (the same scenarios, before the positions): a C# `.editorconfig` severity on the shared base and a `.csproj` `WarningsAsErrors` on its own checkout, a Go `go.mod` version and a build tag through `crosscut.toml` server settings, and TypeScript `strict`, each changing the next answer in that worktree only.
- **Edit recovery against a real process** (`apps/daemon/tests/edit_recovery.rs`): the daemon binary applies a three-file Go rename with the second file held open without delete sharing, is killed with the record applying, the third file is edited, and the next daemon places the second, keeps the third and reports it in `workspace.status`.
- Each new test went red under a mutation.
- **Not proven:** positions in UTF-8, which no shipped server negotiates; a kill between two file placements rather than after a failed one.

### Project configuration

A workspace's `crosscut.toml` ([ADR 0004](docs/decisions/0004-project-configuration.md)) is read at the start of every pass by `crosscut_host::FileSettings` (`settings::SettingsReader`), parsed with `toml` into `ProjectSettings`. The indexer checks each `[languages.<id>]` table with its plugin's `LanguagePlugin::check_settings` and fails the pass on any problem. `[walk]` patterns are compiled with `gix-ignore` into the walk's `Rules` (`crates/host/src/walk.rs`), which the walk and the tree reader share, and the tree base's key covers them. `crosscut_lsp::settings` checks the shared `server` block; the C# plugin also takes `solution`, `build`, `restore` and `inputs` ([C# plugin](#c-plugin)).

- **Evidence:**
  - `crates/host`: `walk_settings_force_files_in_and_out_past_git_and_the_plugins` (a file under a declared tree, an own-files exclusion and a Git-ignored directory included; an excluded directory, a case-differing pattern, a `!` re-include, an any-depth pattern, and the settings file listed though ignored and excluded; Git and plain directories); `a_tree_lists_what_the_walk_lists_under_the_same_settings`; the parser's tests in `settings.rs`.
  - `apps/daemon/src/indexing_tests.rs`: `walk_settings_choose_a_revisions_files_and_key_its_tree_base` (1,100 tracked files excluded and brought back; equal settings share the tree base) and `a_wrong_settings_file_fails_the_pass_and_the_previous_revision_keeps_serving` (syntax, unknown core key, unknown language, plugin-rejected values; status and a query on a workspace with no revision report it).
  - `crosscut-lsp` and `crosscut-lang-csharp` unit tests for the server block and `solution`.
- **Not proven:**
  - The file is read before the walk lists it, so an edit between the two publishes the new bytes under the old settings until the next pass.
  - A pattern gitignore matches at any depth makes the walk enter every skipped directory, `node_modules` included. Each listed file is matched against every pattern for itself and each directory above it. Neither cost is measured on a large checkout.
  - Walk and tree agreement is tested in a single checkout only, not with patterns that reach into a submodule or nested repository.

## Follow-ups

This section is for work that is not a deliverable in [section 5](#5-delivery-order-and-acceptance-gates) but still has to be done: gaps found in implementation or review, and concrete debt. Each item gives its area, the gap and its consequence, and the test that closes it. Tick an item in the change that closes it. Delete ticked items once their milestone is checked.

### Milestone 2

- [x] indexer **Status does not list nested independent repositories.** The walk finds them (`WalkSummary::checkouts`), but status lists only the submodules the probe read from `.gitmodules` until the indexer records what the walk found. Closes with the indexer. Test: status of a workspace that contains a nested repository lists it.
- [x] indexer, `crates/host` **Nothing produces a base's contents.** A base keyed by a Git tree must hold the tree's bytes as Git checks them out under its conversion settings ([ADR 0002 §7](docs/decisions/0002-identity-transport-and-backends.md#7-index-storage-details)), and the walk reports only working files. Closes with the indexer, through an in-process `gix` filter pipeline in `crates/host` or a hashed fresh checkout. Test: a base built while a worktree has unstaged edits holds the tree's bytes, and that worktree's overlay lists the edited files.
- [ ] `crates/host` **There is no `ProcessHost` for long-lived processes, so CPU classes do nothing.** `set_cpu_class` has no implementation. Test: after a tree moves to `Background`, a child started later has below-normal priority.
- [ ] `crates/host` **Nothing the daemon starts may break away from its job.** Neither the daemon's job nor the Git jobs allow breakaway, so a helper started with `CREATE_BREAKAWAY_FROM_JOB` fails to start. Test: a `ProcessHost` helper and its children appear in `daemon.usage`.
- [ ] `crates/host` **Base checkouts are written with no cap across the machine.** Each new key starts its own whole-tree writer at normal priority, and an acquisition that does not fit the budget fails `Busy` instead of waiting. Eight worktrees on eight trees write eight trees at once. Test: eight concurrent acquisitions of distinct keys write at most the cap at once, and one over budget waits for a release instead of failing.
- [ ] `crates/host` **Links and executable files are not in the byte-equality test.** The checkout writes links as files holding their target and the base map skips them; neither case is checked. Test: a tree with a link and a `100755` file checks out what Git writes with `core.symlinks=false`, and the base map's files are a subset with equal bytes.
- [ ] `crates/service` **Each semantic call rebuilds its view spec.** It reads the settings, discovers the project, looks up every input file and scans the differences. For a solution with hundreds of project files that is that many lookups per call, and the C# plugin's discovery lists the whole revision again for each new revision. Test: on GameEngine, definition p95 with and without a spec cached by workspace, revision and project.
- [ ] `crates/lsp` **A pulled diagnostics report repeats a server's coverage per identifier.** Each registered identifier's pull adds its notes again, so a server with several identifiers lists one gap several times. Test: two identifiers whose pulls report the same gap yield it once.
- [ ] contracts **Generated text has no operation of its own.** `semantic.generated_text` routes as `Operation::Definition`, so a refusal names definition and a capability set cannot offer it apart. Test: a plugin offering references alone refuses generated text naming it.
- [ ] `crates/lsp` **Generated texts are fetched one after another.** A result naming many generated documents waits for each `crosscut/generatedText` in turn. Test: on GameEngine, a references answer over generated documents within its target.
- [ ] `crates/service` **A server that fails to start reports `Internal`.** It should report `Unavailable` for the operation and keep the reason in the view's readiness. Test: a view whose server program does not exist answers definition with `Unavailable` and the spawn error.
- [ ] `crates/service` **When a listening server ends one view's session, nothing reports it.** The view reads `Failed`, but `stopped` fires only when the process exits, so the service must poll readiness before routing. Test: after a session closes, the next request on that view is `Unavailable` and the view is reopened.
- [ ] tests **`search_tests::files_no_rules_index_are_counted_by_a_walk_of_changed_paths` failed once under load** (a deleted file still counted), transport and Git-probe deadline tests failed when three checks ran at once, and `a_job_process_tree_is_measured_moved_and_ended_as_one_inside_its_starters_job` once saw a tree member at above-normal priority (perhaps a reused process ID). `transport::daemon_usage_counts_the_daemon_and_every_helper_it_started` once saw a `conhost.exe` beside a daemon 33 ms old, and `probe_stops_git_and_its_descendants_when_the_deadline_passes_mid_call` failed once on a loaded machine. Test: the check passes three runs in a row beside another check.
- [ ] project configuration **A language server is found on `PATH` only.** The file cannot name a program ([ADR 0004 §2](docs/decisions/0004-project-configuration.md#2-shape)), so two projects needing different installations of one server, or one outside `PATH`, cannot be served. Investigate whether a per-machine setting is needed. Test: a project whose server is not on `PATH` reports `Unavailable` with the program's name.
- [ ] C# worker **A fork's memory is measured only after narrow queries.** Gate A asked two reference searches and ten files' diagnostics per fork. Wider queries realise more of a fork's dependent compilations. Test: a `Kiln.Foundation` fork after references of ten symbols across all tiers stays under 300 MiB, or the worker reports and evicts it.
- [ ] C# worker **The gate A worker spends 6.2 CPU-seconds in its first idle minute after warming**, against 1.6 to 1.7 s for an idle server. Background tiered compilation is the likely cause. Test: CPU over the first and second idle minutes, with the runtime's tiered-compilation events counted.
- [ ] C# fallback **Roslyn's references are slow for reasons not established.** The baseline measured about 0.5 s whatever the size with no document open; in gate A, with a fork's ten documents open, the same search took 1.2 to 3.1 s, against 0.12 to 1.0 s in the worker. Whether a setting removes the delay is unknown. Test: server references latency with zero, one and ten documents open, and with each analysis scope, against the worker's on the same probe.
- [ ] C# fallback **Roslyn has not run through `LspWorker`.** Test: definition on the overload fixture, with the plugin's declared readiness signal and diagnostics mode.
- [ ] C# fallback **Opening the requested file may trigger analysis.** Each request opens its file as a document, and Roslyn's `openFiles` scope then analyses it. Test: CPU time per definition, with and without that document open.
- [ ] `crates/lsp` **Unrelated progress may drop readiness.** Any work-done progress moves a notification-ready view to `Reloading`. Test: progress that is not a project load leaves the view `Ready`.
- [ ] `crates/lsp` **Requests retry while edits stream in.** A request whose state a sync replaced runs again, up to three times, so frequent syncs multiply server work. Test: retries per request under an editing workload.
- [ ] Go plugin **The daemon's claims and commit ceiling are unset.** A later Go view averaged 54 MiB of commit and 80 MiB of job peak at eight sessions, but one overlay added 301 MiB of commit, and a Go process commits about twice its live heap. `GOMEMLIMIT=1GiB` held nine sessions in 1.17 GiB of commit; it used the most CPU in both runs, but by how much is within the runs' spread. Test: a daemon launched with a limit derived from the budget stays within the sum of its views' claims with eight views open, with its CPU against an unlimited daemon over repeated runs.
- [ ] Go plugin **A cold first view is unmeasured.** Gate B ran with a warm Go build cache; the baseline's one cold load took 15.5 s and 1.16 GiB. The first Go view's claim and load time rest on that one run. Test: a load through `LspWorker` with an empty `GOCACHE` and `GOPLSCACHE`, recording time, CPU and job peak, with the cache state.
- [ ] `crates/graph-tree-sitter` **The tree cache takes no share of the memory budget.** It is bounded by a byte count the daemon passes, because no `MemoryBudget` is implemented. The count it evicts against is the whole process's Tree-sitter heap, so a parse in flight or another repository's trees push out this cache's. Tests share that heap too, so a test that expects an incremental parse can lose its tree to tests running beside it. Test: with the budget nearly claimed, the cache keeps fewer trees, and its share appears in the budget's claimed bytes.
- [ ] `crates/graph-tree-sitter` **After an edit, the query runs over the whole tree.** That is 1.4 of 1.5 ms on a 45 KB file. Restricting it to `Tree::changed_ranges` and shifting the old facts needs proof that no match outside those ranges can change, which a pattern over siblings can break. Test: the fuzzed incremental equivalence test, with the restricted query, on every shipped dialect.
- [ ] `crates/graph-tree-sitter` **`EXTRACTOR_VERSION` is bumped by hand.** Facts are stored under it, and nothing refuses a change to how captures become facts that keeps the version, as the rules pin does for queries. Harmless until stored facts must survive an upgrade; then derive it, for example from a build-script hash of the extractor's source. Test: a change to the extractor's output on the fixtures without a new `EXTRACTOR_VERSION` fails the check.
- [ ] plugins **Source that is not UTF-8 parses as errors.** Tree-sitter reads UTF-8, so a UTF-16 file yields error ranges and few facts. Test: a UTF-16 file is reported as a coverage gap naming its encoding, or decoded before parsing with ranges mapped back.
- [ ] indexer **A pass's trees and conversion settings can differ from the files it read.** The walk records `HEAD`'s trees and conversion hash before the files are read, so a commit or checkout during a pass publishes working bytes against the earlier tree's base. The next pass corrects it. Test: a pass during which `HEAD` moves publishes either the old tree with every file read before the move, or the new one.
- [ ] indexer **A filter driver cannot be interrupted mid-file.** `GitSourceReader::tree` checks cancellation between blobs, and an LFS or custom smudge filter runs as a process the pipeline waits on. Test: a pass cancelled during a slow filter driver stops within a bound.
- [ ] indexer **Passes are admitted per workspace, not per machine.** Every workspace's pass runs on its own thread at once. Only extraction shares worker slots, first come, first served. Walking, reading, hashing and the bytes a pass holds (up to 256 MiB, plus 64 MiB per base build) are not bounded across passes. Eight cold worktrees can hold about 2 GiB, and one repository's cold pass can starve another's edit. This closes with the memory budget and origin scoping. Test: an edit in one repository is indexed within its target while eight cold passes run in another, with held bytes within the budget.
- [x] indexer **Every revision before the newest is collected.** A pass now collects below the oldest revision a reader holds. Test: `snapshot::tests::a_held_revision_bounds_collection_until_it_is_released`.
- [ ] symbol search **A cold workspace's first search waits for the whole first pass.** `Indexer::snapshot` waits for the pass to end, though a revision is published before its facts are stored and posted. At 50,000 files that is minutes on a blocking thread, past MCP client timeouts. Answer from the published revision with its unposted files as `backend_loading` gaps instead. Test: a search during a cold pass, held after it publishes, answers partial at once.
- [ ] symbol search **Parse-error gaps say nothing about the name searched.** Coverage lists the first 16 parse-error files beneath the directory, so a large repository with a few hundred such files gets the same partial answer, with `limit_reached`, for every search. Test: on GameEngine and Tracker, the share of searches answered partial, and whether a gap could have held the name.
- [ ] MCP, symbol search **A model reads every answer as pretty-printed JSON.** An MCP tool result's text content is the structured answer serialized in full, so each symbol repeats every key, its byte ranges and its language, and an agent that searches all day spends its tokens on syntax. Give MCP text content a compact rendering of its own, for example one line per symbol (`Shop.Widget.Size  method  src/Widget.cs:5-5`), with revision, coverage and the cursor in a short header. `structuredContent`, the direct client and the TypeScript types keep the full shape. Test: through the scripted Claude and Codex harness, the text a model receives for a search is the compact form, holds every symbol's qualified name, kind, path and lines, and is a fraction of the JSON's size.
- [x] symbol search **Symbols carry byte ranges only.** Symbols now give their qualified name and lines. Test: `search_tests::a_symbol_carries_its_qualified_name_and_lines`.
- [ ] `plugins/csharp` **`using` directives above a file-scoped namespace are inside it.** The query makes the namespace's body the whole file so that what follows nests in it, so its lines start at line 1 and an import above it has the namespace as its enclosing definition, where C# puts it outside. `graph_neighbors` would report the namespace importing it. Test: in `Scoped.cs`, the `using` has no enclosing definition and the namespace's lines start at its declaration.
- [ ] `store`, graph operations **References carry byte ranges only.** `ReferenceFact` has no line, so `graph_neighbors` and `trace_paths` could not place a call site without reading the file. Store the reference's line as definitions do when the first operation that returns references lands. Test: a reference hit gives the line of its site.
- [ ] indexer **A full pass costs in proportion to the view, not to its changes.** A pass given paths re-reads only those; a full pass (the first, a rescan, a moved `HEAD`) does not. Besides the walk and the stat reads, every pass asks `present` for every extractable file, about 49 calls at 50,000 files, and diffs the previous revision again to find removals. A worktree's first pass parses its overlay files from scratch, though the base holds each path's previous content. Test: a no-change pass over a 50,000-file worktree, timed, against the target.
- [ ] watch **Semantic inputs and generated roots do not count.** `Indexer::watch_rules` leaves `WatchRules::inputs` and `generated_roots` empty until the semantic service discovers them. A change to a file only a backend reads, such as a project file or a generated file, therefore marks nothing ([ADR 0006 §2](docs/decisions/0006-read-your-own-writes.md#2-what-counts-and-how-it-is-classified)). Test: an edit to a plugin's `SemanticInputs` file outside the walk's listing counts, and the next semantic answer reflects it; also ADR 0006's generated-files acceptance case.
- [ ] watch **Each watch holds a Git repository and its index.** The classification thread opens them at the first change it must classify and again after each full walk. Eight watched worktrees hold eight indexes, and a slow index load delays a cookie toward the 1 s timeout. Test: on GameEngine, memory per watched worktree and the barrier p95 after a full walk, against reusing the walk's own index load.
- [ ] watch **A build's throwaway files each count.** A GameEngine build creates and deletes a file named `$null` under two project directories (a redirect under `cmd`), which no ignore rule covers, so the watch counts 12 changes and the daemon runs a path pass that finds the file gone ([record](docs/baseline/2026-11-21-read-your-own-writes.md#results)). Test: on GameEngine, a cold build schedules no pass whose changed paths are all gone when it runs, or the passes it does schedule are recorded as cheap.
- [ ] watch **`git add -f` into a directory the last walk found untracked is not seen.** The index is a state file only when the walk found tracked files under an ignore rule ([ADR 0006 §2](docs/decisions/0006-read-your-own-writes.md#2-what-counts-and-how-it-is-classified)). Forcing a first file into an ignored directory therefore changes nothing the watch checks. Test: after `git add -f ignored/x`, the next search finds what `ignored/x` defines.
- [ ] indexer **A base holding nested checkouts names no tree.** A tree base's origin names the root's tree only when the root is the one checkout contributing a tree (`tree_origin`), since no single tree reproduces a submodule's files. A repository with checked-out submodules therefore gets no shared base checkout, and its views read their own checkouts. Test: a base built from a root and a checked-out submodule names both trees, and a base checkout made from them holds the submodule's files.
- [ ] indexer **A tree base is built before the indexer knows it fits.** A checkout that differs from `HEAD`'s trees by more than one batch gets the tree base built and sealed, facts included, then a listing base as well. A local `.gitattributes` edit changes the conversion hash, so it also gets a tree base of its own. Test: a checkout with 1,100 line-ending differences builds one base, not two.
- [ ] indexer **Some in-memory state is never pruned.** The per-base build gates, the set of facts that cannot be extracted, the per-workspace slots, uncovered-file tallies and revision holds grow with every base and workspace the process sees. Test: memory after indexing and pruning many workspaces returns to its level after the first.
- [ ] indexer **A worktree whose working bytes differ from Git's checkout bytes shares nothing.** With `core.autocrlf=true`, files written with LF by an editor or a copy differ from the base's CRLF bytes, so past 1,024 such files every worktree gets a listing base of its own. Test: the share of overlay entries that differ only in line endings, measured on GameEngine and Tracker.
- [ ] indexer **The stat cache trusts an unchanged size and times.** A file rewritten within the timestamp's resolution with the same size keeps its stored content until it changes again. Test: two same-size writes within one tick are both indexed.
- [ ] measurement **The direct client's overhead is unmeasured.** Test: eight Bun clients attached to one active checkout, recording their private commit, with no added index, watcher or worker.

### Milestone 3

- [ ] graph operations **An edge's site has no line number.** `ReferenceFact` stores no line, so a model cannot cite where a call is. Test: an edge's site line equals the fixture's.
- [ ] graph operations **An incoming neighbors page reads one file's facts per distinct referring file.** Test: a recorded neighbors workload on a large repository, before and after batching the reads through `FactStore::get_all`.
- [ ] graph provider **Valid files still report parse errors.** 25 GameEngine and 27 Tracker files hit grammar limits named in `tests/fixtures/structural/*/limits.*` and `Limits.cs`; recovery keeps their declarations, but they stay `parse_error` gaps, so no edge answer in those repositories is complete. Test: the limits fixtures parse without errors under a newer grammar.
- [ ] C# plugin **The C# grammar is built from git** (tree-sitter-c-sharp e3971fc) for `required`, `with` and `partial` as names. Test: the published crate after 0.24.0 passes `ContextualNames.cs`, and the plugin moves back to it.
- [ ] graph provider **One GameEngine caller site of `OperationException.InvalidParams` is extra** (449 against 407 plus 41 candidates) since the revision. Test: the replay lists it, and a corpus case records it as right or as a miss.
- [ ] graph provider **A Go receiver type is matched by name, not within its package** (`go/receiver_files`). Test: that case's misses pass.
- [ ] graph provider **An inherited or embedded interface's implementation is not derived;** only a type's direct interfaces and Go method sets are. Test: a corpus case with an interface reached through a base class or an embedded interface.
- [ ] graph provider **A C# bare PascalCase name is a member reference candidate even where it names a local or a type.** Test: a corpus case with a local and a property of one name.
- [ ] `store` **The store's size and timing figures are synthetic.** Measure disk size, posting time and writer holds on real extraction output from the largest repository, against the disk budget. `POSTING_ROW_BATCH` trades first-index time against writer hold: posting a 50,000-file base took 250 s at 8,192 rows and 134 s at 65,536.

### Milestone 4

- [ ] `crates/lsp` **A diagnostics call before Roslyn registers pull diagnostics is refused as `unavailable`** instead of answering as loading, on the first call of a fresh C# view. Test: diagnostics as the first call of a fresh C# view settles to the answer.
- [ ] C# plugin **A dedicated `roslyn-language-server` on an unrestored own checkout answers diagnostics complete and empty,** where ADR 0005 §2 promises a gap. Test: that answer carries a gap naming the project.
- [ ] `crates/lsp` **The dedicated Roslyn server's diagnostics list each diagnostic twice.** On a C# view moved to its own checkout, `semantic.diagnostics` answers the same code, location and message twice; the earlier test deduplicated what it compared and hid it. Likely the same cause as a pulled report repeating its coverage per registered identifier. Test: the `known_bug` step of `tests/scenarios/csharp/configuration_and_positions.json`, whose marker is removed with the fix.
- [ ] `crates/lsp` **A gopls refusal ("no identifier found") reaches the client as `unavailable: the language server stopped`.** Test: a definition on no identifier is `invalid_argument` or empty.
- [ ] tests **A real-server daemon test times out under the full check's load:** `isolation_tests::two_csharp_repositories_on_one_tree_each_get_their_own_worker_and_answers` missed a 10 s wait once in a full run and passes alone. Test: three `check.ps1 -Harness` runs in a row pass.
- [ ] TypeScript plugin **Own-checkout edits reach tsserver only through its watchers.** typescript-language-server 4.4.0 ignores client watch events, so an edit to an unopened file can race the answer. Test: an edit followed at once by diagnostics on its importer, repeated, never answers from the old bytes.
- [ ] Go plugin **The base is a full checkout.** A sparse one needs the base tree's embed patterns in its spec. Test: a sparse Go base answers as a full one on the fixture.
- [ ] TypeScript plugin **A rename at an import binding renames only the local alias** (`import { add as sum }`), as tsserver does. Test: a rename asked at an import binding either renames the declaration or answers that it is local, as decided.
- [ ] C# plugin **Its own copy of `process_table`.** Switch it to `crosscut_lsp::settings::process_table`. Test: the C# sharing-key test unchanged.
- [ ] `crates/lsp`, TypeScript plugin **Workspace folder per view.** A package whose `node_modules` is not at the checkout root cannot be described. Test: a nested package resolves its own TypeScript.
- [ ] `crates/lsp` **Project diagnostics in pull mode cover open documents only,** because `workspace/diagnostic` is unused. Test: a file with no open document is included or reported as a gap.
- [ ] bridge, client **Both clients trust whoever owns the pipe name.** Another local user who creates the name first gets the traffic. Check the server's process owner with `GetNamedPipeServerProcessId` before daily use. Test: a pipe created under another account is refused.

### Unscheduled

- [ ] `crates/host` **The identity fallback is untested on a real volume.** It applies only to errors 1, 50 and 87, and no FAT, exFAT or SMB volume was tried. On such a volume two directories differ only by creation time. Closes when one is first used.
- [ ] semantic overlay **No design yet for persisting compiler-resolved edges.**
- [ ] `crates/lsp` **Pushed diagnostics can take a publication made just before a change.** Only a version on every publication fixes this, and only `PushAfterChange` exposes one. Owner: the first plugin to declare `PushAfterChange`. Test: a delayed publication for a file the sync left unchanged is not taken as the new revision's.
- [ ] `crates/host` **The walk skips symbolic links and junctions.** Each one is reported as a coverage gap, so a junctioned `node_modules` or a linked source directory is not indexed. Decide whether to follow a link whose target is inside the same checkout, which brings cycle and duplicate handling. Test: a junction to a directory inside the checkout lists its files once under the junction's path, or stays a reported gap.
- [ ] `crates/host` **A Git run costs about 23 ms; a bare spawn costs 12.5 ms.** The cause is unknown. The walk reads Git through `gix` and starts no process, so this costs only registration. Test: the same measurement before and after a fix, with the cause named.
- [ ] daemon **`daemon.log` grows without bound.** Closes when the log carries more than start and stop lines.
- [ ] registry **A retired record's `current` hint can be stale.** `resolve` names whatever record is live at the root without checking its directory against the disk.
- [ ] protocol **Paths in the `no_checkout` worktree list are converted lossily onto the wire.**
- [ ] tests **The repository-change case (`git init` in an opened plain directory) runs on the fake probe only.**
- [ ] tests **There is no real-store test of two repositories with one held inside Git.**
- [ ] tests **The query-plan test checks a hand-kept statement list.**
- [ ] tests **The daemon and host tests duplicate scratch helpers.**

### If it ever happens

Speculative robustness: each item waits for the case named, and is not scheduled ([AGENTS.md](AGENTS.md#own-the-whole-acceptance-case)).

- [ ] C# plugin **A `solution` differing from the tree's path only in case is refused as missing.** When: a hand-written setting's case mismatches.
- [ ] C# plugin **A `build` or `restore` glob matching nothing runs nothing, silently, and an entry holding `[` is read as a glob.** When: a base loads unbuilt because a pattern was mistyped.
- [ ] C# plugin **Two concurrent discovery scans of one revision are not combined.** When: first-call latency on a large checkout shows it.
- [ ] C# plugin **An own-checkout server outlives a view whose inputs reverted until its idle stop.** When: memory pressure from such servers is seen.
- [ ] graph operations **A handle whose qualified name several moved definitions share (overloads) is refused.** When: an agent's handles to overloads fail after an edit.
- [ ] `crates/host` **A base prepared while the repository's `HEAD` is on another tree has no `.git`**, so a step that asks Git about its repository finds none. When: a GameEngine base is prepared for a worktree whose tree differs from `HEAD`'s.
- [ ] `crates/host` **A base checkout under a long root can exceed `cmd`'s 8,191-character line in a native build step** (GameEngine's Box3D). When: the base directory moves somewhere deep.
- [ ] `crates/host` **A failed prepare step is an untyped error** (`DomainError::Io` with its output). When: a caller must tell a failed restore from a disk error.
- [ ] `crates/service` **`release` closes a view a call still holds,** so that call fails instead of finishing. When: a client detaches mid-call and minds.
- [ ] `crates/service` **An own view keeps a never-changing activity if its checkout becomes watched after it opened.** When: a checkout's watch is restored while its views stay open.
- [ ] `crates/lsp` **A request future dropped without its cancel branch leaves its pending entry until the connection closes.** When: callers abort tasks mid-request.
- [ ] `crates/lsp` **`generated_text`'s revision re-check after the server answers is untested.** When: a stale generated text is ever seen.
- [ ] `crates/host` **Opening the base checkout store measures leftover directories before the daemon listens.** When: a daemon start after a crash is noticeably slow.
- [ ] edit service **A rename whose edit creates, deletes or renames a file is refused as unavailable.** When: a language server does this for a real rename.
- [ ] edit service **A rename preview is one unpaged answer, and a plan of more than 1,024 files is refused by the journal.** When: a real rename's preview is too large for one answer.
- [ ] edit service **Plans do not survive a daemon restart.** When: an agent loses a prepared plan to a restart in practice.
- [ ] edit service **Recovered-edit records of a pruned workspace stay in the journal.** When: such records pile up.
- [ ] TypeScript plugin **A Yarn Plug'n'Play checkout (no `node_modules`) is reported as missing every package.** When: a PnP repository is opened.

### Accepted limitations

- Opening a subdirectory of a plain directory before its parent creates two workspaces.
- `CrosscutClient.stop` waits on the daemon's process ID, since Bun has no process handle. If Windows reuses the ID during the wait, the call throws at its deadline.
- `rmcp` ignores an MCP line it cannot parse. Both CLIs send well-formed JSON.
- A `daemon.usage` request cannot be cancelled. Summed working sets count shared pages more than once.
- A new worktree reads every one of its files once, since Git's index cannot prove a file's bytes ([ADR 0002 §7](docs/decisions/0002-identity-transport-and-backends.md#7-index-storage-details)). For GameEngine that is 1.11 GB, about 0.5 s warm (the `walk_a_named_checkout` measurement with `CROSSCUT_WALK_READ`); parsing is shared by content.
- A declared tree drops every file beneath a directory of its name, tracked source included, such as a TypeScript `bin/cli.ts`, unless the workspace's settings `include` it.
- `gix` locates the Git installation through the `git` on `PATH`, which may differ from `CROSSCUT_GIT`. The configuration paths could be taken from `CROSSCUT_GIT` (`gix::open::Options`); the system attributes path could not.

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
| Run one language server per language against the base checkout. Temporarily overlay a worktree’s changed files with `didOpen`, issue the query, then `didClose`. Pool servers and evict the least recently used when memory is tight. | **Keep lazy pooling and idle eviction. Share through the backend’s own model.** LSP document synchronization does not switch an entire project’s dependencies, deleted files, or generated sources, so an overlay on a stock server is rejected. The saving the proposal wanted is still the goal. Each plugin shares natively where its backend allows it: forked Roslyn solutions for C#, a shared `gopls` daemon for Go. Each strategy has a measured gate in [ADR 0002](docs/decisions/0002-identity-transport-and-backends.md#5-semantic-sharing-strategy). [LSP document synchronization](https://github.com/microsoft/language-server-protocol/blob/gh-pages/_specifications/lsp/3.17/textDocument/didOpen.md) |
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

**Transport and setup.** One current-user-only Windows named pipe carries every client. The stdio bridge that Claude and Codex launch is a byte proxy to that pipe and holds no MCP code, indexes, file watches, parsers or language servers. The daemon serves MCP on the pipe through `rmcp`, for both the stateless `2026-07-28` revision and older clients. A small TypeScript client uses the same pipe in direct mode so the coordinator can register roots, query status and call the same operations. Loopback HTTP is deferred until a host needs it. The first client starts the daemon, and concurrent first connections must end with one daemon. It exits when idle. [ADR 0002 section 2](docs/decisions/0002-identity-transport-and-backends.md#2-transport-and-daemon-lifecycle) has the details. [MCP transports](https://modelcontextprotocol.io/specification/2026-07-28/basic/transports) · [Windows named-pipe access](https://learn.microsoft.com/en-us/windows/win32/ipc/named-pipe-security-and-access-rights)

## 3. Intelligence, storage, and public operations

**Index design.** Begin with a local SQLite database in WAL mode, batched writes, and indexed reads. Store immutable file-level extraction results once. Represent each checkout using a shared base file map plus additions, replacements, and deletions. Keep source paths and project-resolved edges in the workspace view. An unchanged C# caller can bind to a new overload after another file changes. Its syntax remains reusable while its resolved relationship needs invalidation. Maintain reverse edge lookups so incoming-call exploration avoids a repository scan. Use Git’s index to skip hashing clean tracked files, so opening another worktree of a large repository reads only what differs. [SQLite WAL](https://sqlite.org/wal.html)

**Language plugins.** Use one in-repo Rust crate per language, registered at build time. Each owns file recognition, extraction queries, project discovery, semantic backend setup, and capability fixtures. The service core owns scheduling, persistence, workspace identity, and edit application. The graph provider is a separate interface, allowing a switch to CBM without rewriting language-server integration or either client.

| Plugin | Initial backend and required evidence |
|---|---|
| **C#** | A Crosscut-owned Roslyn worker that loads the selected `.sln`, `.slnx` or project once and serves each worktree as a forked solution, as [gate A](#gate-a) chose; a view whose project inputs differ from every base gets a dedicated `roslyn-language-server`. Use `GameEngine.slnx` as the large-repository benchmark. Cover overload resolution, interface and struct-member references, modern syntax, and project-configuration changes. [Roslyn language server](https://github.com/dotnet/roslyn/blob/main/src/LanguageServer/roslyn-language-server/README.md) |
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

Each milestone's deliverables are a checklist. Tick an item in the change that delivers it, and give it an entry under [Shipped](#shipped). Work found along the way that is not a deliverable goes to [Follow-ups](#follow-ups).

**Milestone 1 — Establish the contracts and baseline.** Part A defines the shared types and provider interfaces for the whole design, the workspace protocol, the registry and its store, each with executable fixtures. Part B measures CBM and one-server-per-worktree semantics on disposable checkouts of GameEngine, Tracker and the TypeScript coordinator, then cleans up. Keep the existing installations and caches available for comparison.

- [x] Part A: contracts, workspace protocol, registry and its store, with executable fixtures ([Contracts](#contracts-and-language-neutrality), [Protocol](#protocol), [Workspace registry](#workspace-registry)).
- [x] The fact, hash-cache, view and name-lookup stores in SQLite, built ahead of the baseline ([SQLite stores](#sqlite-stores)).
- [x] Part B: the baseline ([Baseline](#baseline)).

**Milestone 2 — Prove routing and isolation end to end.** Deliver the daemon, the pipe, the byte-proxy bridge, MCP through `rmcp`, the direct TypeScript client, one Tree-sitter query and one C# semantic query. Run gate A from [ADR 0003 §5](docs/decisions/0003-semantic-workers.md#5-gates-moved-earlier) before building the C# query, because it decides which backend that query uses, and gates B and C from the same section. Exercise the scenarios below as their operations land. Gate milestone 2 on registration, structural query and definition. Run the cross-project edit and diagnostics assertions at milestone 4.

- [x] The daemon, the pipe, direct mode, MCP through `rmcp` and the byte-proxy bridge, serving the workspace lifecycle with each connection shared fairly across the scopes its calls name ([Transport and fairness](#transport-and-fairness)).
- [x] The direct TypeScript client: `CrosscutClient` manages the daemon (`daemon.status`, `daemon.usage`, start, stop) and `CrosscutConnection` calls the operations ([Direct client and daemon usage](#direct-client-and-daemon-usage)).
- [x] Semantic worker contracts ([ADR 0003](docs/decisions/0003-semantic-workers.md#4-contracts)) and `LspWorker`, driven through gopls ([Contracts](#contracts-and-language-neutrality), [Language-server worker](#language-server-worker)).
- [x] The scripted CLI launchers point at the real Crosscut bridge, and the fixture-only smoke test is kept.
- [x] The index walk in `crates/host`: a workspace's files, with unstaged edits, untracked source and deletions, excluding ordinary dependency and build-output trees ([Index walk](#index-walk)).
- [x] Tree-sitter extraction in `crates/graph-tree-sitter`, with each plugin's rules and incremental parsing from the path's previous content ([Tree-sitter extraction](#tree-sitter-extraction)).
- [x] The indexer drives the stores: extract through `FactExtractor`, naming each changed path's previous content so it parses incrementally, store facts, publish revisions and run `index_names`, keeping each store's obligations: store file entries before asking `FactStore::present`; run `collect_revisions` after every publication; build a new base before an overlay reaches 1024 files; on `BaseMapState::Deleting`, drive `collect_bases` until the base is gone, then rebuild it. Test: the public multi-worktree fixture indexes two worktrees of one repository and a second repository through the daemon, and a lookup in one examines none of the other's candidates ([Indexer](#indexer)).
- [x] One Tree-sitter structural query through the shared MCP connection, reporting revision, provenance and coverage ([Symbol search](#symbol-search)).
- [x] The maintenance scheduler: the daemon runs `maintain` off the request path, with the fact and base sweeps, and drains retired workspaces by calling both `forget_workspace`s for the IDs `retired_workspaces_before` lists (until it does, `maintain` fails on a retired record that still has an overlay map or stat rows). Test: a maintenance pass run by the scheduler over a retired workspace with revisions and stat rows, stopped between two batches and resumed.
- [x] Origin scoping: every store, budget and process call of a scoped operation uses `cx.for_repository`, and one owner admits requests. Test: a burst from one repository fills its own queue while another repository's calls succeed, through the pipe. ([Transport and fairness](#transport-and-fairness)).
- [x] Project configuration, designed before gate A, which needs it to choose the C# solution: the file and the walk ([Project configuration](#project-configuration)); its semantic half is a follow-up.
- [x] Gate A from [ADR 0003 §5](docs/decisions/0003-semantic-workers.md#5-gates-moved-earlier), against the Roslyn baseline: the C# backend is the forked-solution worker, and the fallback a dedicated server, not `--daemon-mode` ([Gate A](#gate-a)).
- [x] Gate B (Go) from [ADR 0003 §5](docs/decisions/0003-semantic-workers.md#5-gates-moved-earlier) ([Gate B](#gate-b)).
- [x] Gate C (TypeScript) from [ADR 0003 §5](docs/decisions/0003-semantic-workers.md#5-gates-moved-earlier): TypeScript below 7 runs on each worktree's own checkout ([Gate C](#gate-c)).
- [x] One C# semantic query (definition) through the C# worker of [ADR 0005](docs/decisions/0005-csharp-worker.md), closing its acceptance list. In order:
  - [x] Contracts ([ADR 0005, Contracts](docs/decisions/0005-csharp-worker.md#contracts)): `ResolvedFile::Generated(GeneratedDocument)`; `SemanticWorker::generated_text`, which `LspWorker` refuses as `RevisionExpired` once the view moved past the revision; `GapReason::NotSearched` and `CheckoutUnwatched` on the wire and in the TypeScript types; `ProcessHost::bundled_program`; `crates/lsp`'s `Program::{OnPath, Bundled}` and `LspServer::extensions` (`Extensions`, all `false` for today's servers); the plugin's table as `ViewSpec::settings` and a `ProjectDiscovery` argument, with `SettingValue` now `Eq` (floats by bits); `LspWorker` applies a view's `server` block (`settings::ServerBlock`): `args` and `environment` at process start, `settings` and `unset` in its configuration answers; `crosscut_service::inputs::fingerprint` hashes inputs, their contents and the table, for semantic routing to use. Narrows the follow-up "A plugin's settings reach no view yet". Tests: `a_views_server_block_reaches_its_process_and_its_configuration_answers`, `a_bundled_server_is_started_from_beside_the_daemon_or_reported_missing`, `generated_text_for_a_revision_the_view_moved_past_is_expired` (all against the scripted fake server; the first and third red with the feature removed), `inputs::tests::a_changed_table_input_or_tool_changes_the_fingerprint_and_equal_ones_do_not`, `settings::tests::equality_agrees_with_the_hash_even_for_floats`, `a_listening_server_starts_with_the_first_views_block_and_answers_each_view_its_own`, `inputs::tests::framing_keeps_adjacent_values_apart`.
  - [x] Base checkouts and stored base trees: each base keeps its tree and conversion hash, and a snapshot reports them ([Indexer](#indexer)); base checkouts are made, budgeted and prepared ([Base checkouts](#base-checkouts)). Acquiring them from semantic views is the follow-up "Nothing acquires a base checkout or raises its grace".
  - [x] Read your own writes ([ADR 0006](docs/decisions/0006-read-your-own-writes.md)): shipped for symbol search and recorded on GameEngine ([Read your own writes](#read-your-own-writes)). The edit service's path pass and the semantic inputs are follow-ups ("Writes Crosscut makes run no path pass", "Semantic inputs and generated roots do not count"). Each semantic call uses `Indexer::current` as it lands, and the C# case is in the acceptance step below. The isolation case stays open with the follow-up "Passes are admitted per workspace, not per machine".
  - [x] Semantic routing in the service, with `inputs_changed` computed from a plugin's `SemanticInputs` ([Semantic routing](#semantic-routing)). The two-worktree CLI definition case is the follow-up "No CLI case asks the same definition in two worktrees", which closes with the C# plugin step; the follow-up "Disk-read files are not classified" stays open for the plugins' `read_from_disk` patterns.
  - [x] The extensions in `LspWorker` ([Language-server worker](#language-server-worker)).
  - [x] The worker in `plugins/csharp/worker` ([ADR 0005 §1–8](docs/decisions/0005-csharp-worker.md#decision)), built in Release and tested by `scripts/check.ps1`, which now requires the .NET SDK; its wire contract is in [its README](plugins/csharp/worker/README.md). Its 19 xUnit tests start the built worker and speak LSP to it over TCP, on copies of the overload fixture, and `scripts/check.ps1` requires each by name. They cover: two sessions on one process answering definition from their own forks; added, deleted and restored files; `.editorconfig` and `.globalconfig` edits, creation and deletion per session; a suppressor and the host analyzers; coverage before its response, with `not_searched`, load failures and changes that could not be applied as gaps; generated locations and their text; `crosscut/failed`; messages before the load; a request answered while slow ones are in flight; warming (every project, at most four at once, none started during a request); UTF-16 positions and clamping; linked files. Each scheduling and warming test was red under its mutation. **Not proven:** the worker through `LspWorker` and the daemon (the extensions and plugin steps); GameEngine scale; a closed connection ending the session's handlers, which no test covers.
  - [x] The C# plugin: `place` and its sharing key, `SemanticInputs`, the `build`, `restore` and `inputs` settings and the prepare steps, and the two servers. Tests: an overlay editing each fixed input kind, or a file matching `inputs`, is placed on its own checkout and one editing `.editorconfig` is not; a GameEngine base prepared from its `crosscut.toml` (which also caps the worker's threads and GC through `[languages.csharp.server] environment`, as its cclsp configuration did) loads with no declaration errors ([C# plugin](#c-plugin)).
  - [x] C# acceptance on GameEngine, through the daemon: references and diagnostics equal a dedicated server's on `OperationException.InvalidParams` in the base and in two edited worktrees, one breaking a dependent project; references of a symbol a sample uses name the sample's project as `NotSearched`; a generated location's text is readable at its revision; a definition on a method added to a worktree just before the call resolves to it ([ADR 0006](docs/decisions/0006-read-your-own-writes.md)); a `.csproj` edit goes to the dedicated server; worktrees on two trees get two processes within the budget; the worker's tree, BuildHost included, appears in `daemon.usage` under GameEngine ([C# plugin](#c-plugin); the budget and the per-repository attribution are open under milestone 5's Management).
- [x] **Same connection, divergent worktrees.** Keep a C# caller byte-identical in A and B. Add an unstaged overload only in B. Concurrent queries through one MCP connection resolve differently. A reviewer attaching to B sees B’s result and creates no additional worker.
- [x] **Different sessions, different repositories.** Run GameEngine and Tracker concurrently with a lead and subagents in each. Give fixtures in both repositories the same symbol name and relative file path. Interleave searches, diagnostics, and rename previews. Each answer contains only evidence from its requested workspace. Applying a GameEngine edit plan with a Tracker ID fails before any write. Searches, definitions and diagnostics are covered on small repositories ([Transport and fairness](#transport-and-fairness)); rename previews interleaved across two repositories, and a plan presented with the other repository's workspace refused before any write, in `tests/scenarios/csharp/rename_in_each_worktree.json` ([Edit service](#edit-service)).
- [x] **Independent lifetimes.** Disconnect the GameEngine lead during shared work. Its reviewer and the Tracker session continue. Delete and recreate a worktree at the same path and verify that old handles cannot access the replacement.
- [x] **Same language across repositories.** Repeat the isolation test with two small C# repositories. This catches accidental worker reuse keyed only by language, which a C# GameEngine versus Go Tracker test could miss.
- [x] The milestone gate: registration, structural query and definition through the shared MCP connection, on the public multi-worktree and multi-repository fixtures, with the scripted CLI launchers verifying the result each model receives for each checkout. Both pass for Claude and Codex through the real bridge: two divergent worktrees ([C# plugin](#c-plugin)) and a C# and a Go repository on one connection, each answered from its own workspace (`tests/fake-model/crosscut.test.ts`).

**Milestone 3 — Decide the graph provider.** Implement the initial graph operations for all baseline languages. Build a recorded corpus with expected definitions, candidate edges, source ranges, and coverage gaps. Include malformed files mid-edit, deleted declarations, ambiguous receivers, and the real C# interface and struct-member cases that motivated using cclsp. Replay everyday navigation tasks from each benchmark repository.

Keep Tree-sitter if it passes the correctness fixtures, yields the expected navigational evidence, and meets the latency and worktree-reuse gates. Allow one focused revision for measured failures and rerun the same workload. If it still fails, implement the CBM adapter against the same public contract and rerun the comparison. Bind CBM to each actual checkout and expose its coverage and storage cost. A CBM fallback can deliver useful navigation while the disk-deduplication goal remains open. Record that distinction in the release decision.

- [x] The initial graph operations (`search_symbols`, `file_outline`, `graph_neighbors`, `trace_paths`, `index_coverage`) for all baseline languages, and `FactStore::get_all` for reads past `FACT_ROW_LIMIT` ([Graph operations](#graph-operations)).
- [x] The recorded corpus, with the cases above ([Graph corpus and replay](#graph-corpus-and-replay)).
- [x] Everyday navigation tasks replayed from each benchmark repository ([Graph corpus and replay](#graph-corpus-and-replay)).
- [x] The provider decision, recorded with its evidence: Tree-sitter, with the language servers for exact answers ([Graph corpus and replay](#graph-corpus-and-replay)).

**Milestone 4 — Complete the language tools and ship.** Deliver definitions, references, on-demand diagnostics, and preview/apply rename across all baseline languages. Verify provider restart, stale diagnostics, configuration-only edits, Unicode positions, cancellation, and edit recovery. Complete the eight-client benchmark before switching daily use.

- [x] Definitions, references, on-demand diagnostics, and preview/apply rename across all baseline languages ([C# plugin](#c-plugin), [Go and TypeScript plugins](#go-and-typescript-plugins), [Edit service](#edit-service)).
- [x] Provider restart, stale diagnostics, configuration-only edits, Unicode positions, cancellation, and edit recovery ([Restart, positions and configuration](#restart-positions-and-configuration)).
- [ ] The eight-client benchmark.

**Milestone 5 — What agents ask after definition and references.** Each operation is a new entry in the operation list, through dispatch, MCP and the direct client, with its coverage and revision like every answer, and proven by scenarios ([AGENTS.md](AGENTS.md#write-tests-as-scenarios)). The four groups have different owners and can be built in parallel; the shared operation list, wire schema, MCP catalog and client types are merged by the lead. General graph queries wait until recorded agent tasks show which questions these cannot answer. Code actions come after, behind the edit contracts, once the edit service creates, deletes and renames files.

Graph reads (the graph store and index):

- [ ] A symbol's source by handle: its declaration's text at the workspace's revision, with its range, so an agent reads one symbol instead of its file.
- [ ] Text and regex search scoped to a workspace: the view's own files, unstaged edits and ignore rules included, each match with the symbol it falls in, paged and bounded.
- [ ] Ranked symbol search: a name that is not exact or a prefix (a substring, camel-case parts, a misspelling) returns the closest symbols first, with the ranking's basis stated.

Graph analysis (Git and the graph):

- [ ] Change impact: a workspace's changes against a base (unstaged, staged, or a commit or branch) as the symbols they touch and their callers to a bounded depth, each marked candidate or resolved.
- [ ] Architecture overview: a workspace's packages or projects, entry points, the most-connected symbols and dependency cycles between packages, bounded.
- [ ] Unreferenced symbols and fan-in and fan-out: symbols nothing in the workspace refers to, and those with the most callers or callees, with what the answer cannot see (reflection, other repositories) stated as coverage.

Language-server answers (the semantic service and plugins):

- [ ] Hover: a symbol's type, signature and documentation at a position.
- [ ] Implementations: the exact implementers of an interface, abstract or virtual member.
- [ ] Call hierarchy: the exact incoming and outgoing calls of a function, beside the graph's candidate `calls` edges.

Management, the direct client's surface. Every management ability is a direct-mode method on `CrosscutClient` with typed results, never a file or process the coordinator inspects. Each lands with its owner's work, tested through the real daemon from the client.

- [ ] Workspaces and their attachments by connection and client name, and releasing one for the user (the lifecycle, with `workspace.list`).
- [ ] Open connections with their client names (the daemon).
- [ ] Running and reporting maintenance, including retired workspaces awaiting draining (the scheduler).
- [ ] Index progress and coverage per workspace (the indexer).
- [ ] The memory budget and its grants, and each helper's `ProcessSpec` label in the usage report (`resource`, `crates/host`).
- [ ] Language-server and worker state per view, with a restart (the semantic service).
- [ ] Opening a workspace's semantic views ahead of its first query, so a coordinator's agent-start hook can warm a new worktree (the semantic service).
- [ ] The log's location and a bounded tail (the daemon).
- [ ] Configuration currently read from the environment, such as the idle period and budget (the daemon).
- [ ] State-change notifications, so the coordinator need not poll (the transport).
- [ ] Replacing a daemon of another protocol version after a refusal (the client).


## 6. Repository instructions and verification

[AGENTS.md](AGENTS.md) is the canonical contributor contract. [CLAUDE.md](CLAUDE.md) imports it for Claude Code. [ADR 0001](docs/decisions/0001-service-boundaries.md) assigns ownership and records shared invariants. [ADR 0002](docs/decisions/0002-identity-transport-and-backends.md) records identity, transport, library and backend decisions. The [workspace dependency test](tests/architecture.rs) runs through Cargo. The public integration scenarios above gate their respective implementation milestones.
