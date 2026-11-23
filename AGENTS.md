# Crosscut contributor instructions

These rules apply throughout the checkout. Claude Code imports this file through the root `CLAUDE.md`. Keep durable instructions here so Claude and Codex receive the same contract.


## Available tools and mcps that should be used during your work:
- `docs-rs` - for searching crates and their documentation.
- `crates` - for searching crates, info, versions, deps & docs.
- `codebase-memory` - for structural exploration/navigation/queries of the codebase. (**Note:** this is usually prefered over grepping the codebase directly)
  - You can execute the `/codebase-memory` skill for more information.

Do not decide to not use them just because they're not loaded, load them and then decide.

## Start a session

Read the **Handoff** in [plan.md](plan.md) and the ADRs in [docs/decisions](docs/decisions). For an assigned ticket, locate its milestone, owning crate, public operation and acceptance scenario. For an unassigned implementation session, start with the first unticked item of the current milestone in section 5 of the plan. Only what is under **Shipped** is a shipped capability; the rest is scaffolding.

For structural exploration/navigation/queries use the installed `/codebase-memory` skill(**you need to load its tools**), bound to this checkout. If its index is stale, incomplete or unavailable, inspect the affected source directly. You may need to index the code first. Compiler-backed references can verify semantic questions. Crosscut itself is under construction.

## Dependencies & Crates
- Before hand-rolling parsers, protocol clients, CLI helpers, or standard utilities (this list is not exhaustive), search for crates using the `docs-rs` or `crates` mcp(you probably need to load the tools first). Don't always assume that a crate is not the right choice, ask the project owner before deciding one doesn't apply. It is preferred to use them where possible, because it means less code in this project to maintain and review.
- Always check the crate's README, latest version, and docs.rs item signatures before adding it to `Cargo.toml` or writing code against it.

## Own the whole acceptance case

Before coding, identify each promised behavior and the observable result that would prove it. Use the user's request and the accepted milestone as the source. Record these briefly in the task or session handoff. Reuse existing fixtures. Keep deliberately later milestones in their agreed scope.

The lead owns the original acceptance criteria through integration. When delegating, give each worker the target checkout, its behavior and shared owner, and the evidence to return. Assign cross-component verification to a named owner, defaulting to the lead. A worker who finds a gap outside its edit area reports the affected caller and consequence to the lead. The lead coordinates the shared fix and reruns the public case on the combined checkout. A solo agent carries both responsibilities.

Fix in-scope gaps discovered during implementation or review. An unresolved requirement stays open even if the code compiles, a subagent finishes, or a follow-up ticket exists. At a handoff record the missing behavior, user-visible consequence, next owner(validate via codebase-memory `trace_path`, `search_graph`, `query_graph` etc (**load the tools**)) and the test that would close it. Surface a genuine change to the user's promised outcome for a scope decision. Routine shared refactors are already authorized. Record unrelated debt separately only when it is concrete and actionable.

Crosscut is a personal, local-only tool, so effort goes to what makes it usable. Fix as found: a defect in behavior the plan or an ADR promises, a promised behavior with no test that fails when it breaks, and anything that shapes a contract, schema or identity (design real usage shapes such as submodules, nested repositories and worktrees in up front). Do not build guards against failures that are unlikely for one user on one machine: crafted or hostile repository content, panics, races in windows too short to test, double-counting in a moment, clearer error types with no consumer yet. File each as one line under **If it ever happens** in the plan's Follow-ups, with the case that would justify it, and pick it up only when that case occurs. The same applies to review findings: the lead sorts them before forwarding, and only the first kind reopens work.

## Change the shared owner

- A ticket includes the shared refactor and migration of all affected callers needed to implement its behavior correctly. Trace sibling call paths and fix the owner. A harness exception, duplicated resolver or copied data model requires a documented reason that survives the next milestone.
  - validate via codebase-memory `trace_path`, `search_graph`, `query_graph` etc (**load the tools**)
- An accepted future requirement can justify a shared interface or schema before all consumers exist. Name the planned consumer and the observable behavior it needs. Represent unavailable capabilities explicitly. Add new tools through the existing operation, capability and edit contracts.
- Keep the domain and provider contracts independent of transport, SQLite and compiler implementations. Language rules and project discovery belong in the language plugin. Code outside `plugins/` never names or branches on a language. A plugin expresses a difference as data through the contracts. The daemon composes concrete implementations. The CLI and stdio bridge stay cheap to start.
- If a boundary needs to change, amend the owning ADR and its acceptance fixture in the same change, then update all affected adapters. The Cargo dependency check encodes the accepted layer directions. Update it alongside an intentional architectural change.
- Crosscut has users (Lathe), so stored state survives an upgrade. A new build opens the state directory an earlier build left and carries it forward; nobody deletes it to upgrade.
  - **Schema.** The SQLite schema as of commit `f6d3b1d` is version 1, and a shipped step is never edited. A schema change is a new step in the migration runner (`crates/sqlite/src/migrate.rs`), with a test that writes rows at the previous version, migrates and reads them back.
  - **Durable versus derived.** Durable state keeps its values through a migration: registry records, repository and workspace IDs (clients and their anchors hold them), and the edit journal. Derived state (facts, bases, postings, views, stat records, name lookups) may instead be dropped by a step and rebuilt by the next pass. This is a deliberate choice for cached data, not a way around writing a migration.
  - **Data clients keep.** Anchors and handles a client stores keep resolving after an upgrade. A change to their format adds a version through the format's own marker (the `blake3:` prefix, a fact body's version), and the reader accepts every version that was shipped.
  - **Code.** Inside the repository nothing is kept for compatibility: no legacy shims, deprecated aliases or fallbacks in code, and every caller of a contract changes in the same change. A change to the wire or client API that Lathe uses is announced to it with what to change.
- SQLite is the chosen store. Tree-sitter is the first graph provider. The CBM fallback is gated by the graph evaluation in the plan. Build/test pooling is deferred.

## Preserve identity and evidence

- Carry the explicit workspace through transports, queues, retries and providers. Validate the owner and revision of every returned handle, cursor and edit plan at consumption. Scope a workspace by its actual checkout, including external worktrees. Shared MCP connections can serve multiple agents and repositories concurrently.
- Cache a fact only under a key covering the inputs that determine it. Syntax from identical bytes can be shared. Semantic binding depends on project configuration and the workspace revision. Index unstaged edits, untracked source and deletions.
- Report revision, provenance and relevant coverage. Distinguish an inferred candidate, a resolved reference, an incomplete search and a complete empty result. Apply every source mutation through the edit service, including future code actions.
- Design concurrency at machine scope. Coalesce duplicate work, honor cancellation without abandoning other waiters, and keep active work in one repository from starving another. Include helper processes in resource measurements.

## Keep plan.md current, not historical

`plan.md` is read at the start of every session, so it holds the current state and nothing else:

- **Handoff:** the state, the next item, the check command and its last result.
- **Shipped:** one `###` entry per shipped capability, giving what exists and where, the tests that prove it, and what they do not prove.
- **Section 5:** each milestone's deliverables as a checklist.
- **Follow-ups:** deferred gaps and concrete debt, filed by milestone and area. Each item gives the consequence and the closing test. Speculative robustness goes under **If it ever happens**, one line each with the case that would justify it.

Find open work by searching for `- [ ]` lines. Update entries in place. When shipped work changes, rewrite its entry instead of adding a dated paragraph. Keep each entry as short as its facts allow.

Leave out anything an ADR already states; link the section instead. Leave out history too: earlier versions, review findings and how they were fixed, and negative-control runs. That evidence belongs in the commit message and the review report. Design decisions belong in the owning ADR, not the plan.

## Write tests as scenarios

- Prove behaviour through the daemon with a scenario file: the JSON-RPC calls a client makes, through `crosscut_protocol::dispatch` on the daemon's real parts, each with its expected result, plus the file edits, Git commands and server kills between them. One runner plays every scenario of a language on one daemon. A new end-to-end behaviour is a new scenario file or step, not a new Rust test. A scenario that starts failing after a change points at that change; the crates' unit tests narrow down the layer.
- Write a Rust test only for what a scenario cannot express: concurrency (held or overlapping calls), fault injection (a writer that stops, a fresh daemon over its state), how a checkout is walked, watched or identified on each filesystem, and a crate's own logic.
- Check each behaviour once, at the strongest boundary. A second test of the same contract at another layer needs a failure mode the first cannot reach. The scripted Claude and Codex harness covers the CLIs and the shared connection, not each operation.
- A test whose outcome cannot depend on the filesystem runs on one scratch root (`on_one_root`), not on each.
- A slow test that proved a feature when it was built is an acceptance gate: it is ignored in the ordinary run and listed in `scripts/check.ps1 -Acceptance`. Run that when its area changes.
- An ADR's acceptance list says what must be proven, not how many tests prove it. Merge or move its checks freely, and update the file it names.

## Validate and hand off

For changes to the Claude or Codex integration, extend the [scripted harness](tests/fake-model/README.md) and run `.\scripts\check.ps1 -Harness`. Assert the tool result returned to the client. Use the real Crosscut bridge for product acceptance and identify any test double in the evidence.

Reproduce a reported bug through the public operation before fixing it. For routing, persistence, scheduling and edit changes, run the affected public multi-worktree or multi-repository fixture as it becomes available. If the change first enables an acceptance scenario, implement its executable check in that change. The C# compiler oracle only establishes fixture behavior.

Prove behavior on small fixtures that `check.ps1` runs. A large real repository such as GameEngine is for manual comparison and measurement only. Build it once, in one persistent scratch location inside your worktree that every run reuses. Never build it per worktree or per run; when another tree needs build output, copy it from the existing build. Find and fix a defect it reveals on a small fixture, then rerun the large repository once to confirm.

Run `.\scripts\check.ps1` from the checkout root plus the relevant milestone checks. Record exact commands, observed outcomes and any checks unavailable in the current environment. Back performance claims with the same recorded workload before and after, including the cost to other repositories. When a milestone advances, update the handoff in `plan.md` with the evidence and next open assignment.

For each acceptance criterion, report the observed result and its reproducer, or mark it **open** with the reason. Verify the intended tests actually executed. A stub, ignored fixture, mocked provider or empty-success fallback cannot substantiate a claim about a real provider. For example, the C# oracle proves overload selection. Proving Crosscut routing also requires concurrent calls through the shared MCP connection.

Review changes to tests, lint suppressions, Cargo dependency allowances and performance thresholds alongside production changes. Preserve the original defect as a discriminating case. If a guard legitimately changes, explain the new contract and demonstrate that its replacement still rejects a known bad case. For a new isolation or edit-safety guard, show a red-before-fix run or a safe negative control in a disposable checkout.

Accept code against [the review checklist](docs/review.md). Passing tests and a confident report are inputs to a review. They are not the review. Before accepting delegated code the lead reads every changed line, tests included, and traces each plan and ADR clause the change must satisfy to the code that satisfies it. Review the cheapest model's work hardest. "Fine at this size" is not a reason. Judge against the plan's target workload. A brief that tells a worker to do less than an ADR requires is a defect in the brief.

For a delegated change, or any change to a shared contract, also have a separate reviewer inspect the integrated diff. In Claude Code use the `reviewer` agent in `.claude/agents/reviewer.md`. Elsewhere apply the checklist in a fresh session. Give the reviewer the commit range, the worker's brief and the acceptance criteria. They check sibling paths and challenge the weakest evidence. For a solo run with no independent reviewer available, perform that review as a second pass and label it self-review. A blocking finding or a missed criterion reopens the work.
