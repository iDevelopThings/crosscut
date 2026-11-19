# Crosscut contributor instructions

These rules apply throughout the checkout. Claude Code imports this file through the root `CLAUDE.md`. Keep durable instructions here so Claude and Codex receive the same contract.

## Start a session

Read the **Handoff and first assignment** in [plan.md](plan.md) and [ADR 0001](docs/decisions/0001-service-boundaries.md). For an assigned ticket, locate its milestone, owning crate, public operation and acceptance scenario. For an unassigned implementation session, start with the first open assignment in the plan. Distinguish scaffolded packages from shipped capabilities.

For structural exploration use the installed `codebase-memory` skill when available, bound to this checkout. If its index is stale, incomplete or unavailable, inspect the affected source directly. Compiler-backed references can verify semantic questions. Crosscut itself is under construction.

## Change the shared owner

- A ticket includes the shared refactor and migration of all affected callers needed to implement its behavior correctly. Trace sibling call paths and fix the owner. A harness exception, duplicated resolver or copied data model requires a documented reason that survives the next milestone.
- An accepted future requirement can justify a shared interface or schema before all consumers exist. Name the planned consumer and the observable behavior it needs. Represent unavailable capabilities explicitly. Add new tools through the existing operation, capability and edit contracts.
- Keep the domain and provider contracts independent of transport, SQLite and compiler implementations. Language rules and project discovery belong in the language plugin. The daemon composes concrete implementations. The CLI and stdio bridge stay cheap to start.
- If a boundary needs to change, amend the owning ADR and its acceptance fixture in the same change, then update all affected adapters. The Cargo dependency check encodes the accepted layer directions. Update it alongside an intentional architectural change.
- SQLite is the chosen store. Tree-sitter is the first graph provider. The CBM fallback is gated by the graph evaluation in the plan. Build/test pooling is deferred.

## Preserve identity and evidence

- Carry the explicit workspace through transports, queues, retries and providers. Validate the owner and revision of every returned handle, cursor and edit plan at consumption. Scope a workspace by its actual checkout, including external worktrees. Shared MCP connections can serve multiple agents and repositories concurrently.
- Cache a fact only under a key covering the inputs that determine it. Syntax from identical bytes can be shared. Semantic binding depends on project configuration and the workspace revision. Index unstaged edits, untracked source and deletions.
- Report revision, provenance and relevant coverage. Distinguish an inferred candidate, a resolved reference, an incomplete search and a complete empty result. Apply every source mutation through the edit service, including future code actions.
- Design concurrency at machine scope. Coalesce duplicate work, honor cancellation without abandoning other waiters, and keep active work in one repository from starving another. Include helper processes in resource measurements.

## Validate and hand off

Reproduce a reported bug through the public operation before fixing it. For routing, persistence, scheduling and edit changes, run the affected public multi-worktree or multi-repository fixture as it becomes available. If the change first enables an acceptance scenario, implement its executable check in that change. The C# compiler oracle only establishes fixture behavior.

Run `.\scripts\check.ps1` from the checkout root plus the relevant milestone checks. Record exact commands, observed outcomes and any checks unavailable in the current environment. Back performance claims with the same recorded workload before and after, including the cost to other repositories. When a milestone advances, update the handoff in `plan.md` with the evidence and next open assignment.

Review the shared owner, sibling callers and acceptance evidence. A passing crate-local test cannot establish routing correctness, edit recovery or performance through a real harness.
