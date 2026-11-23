# Review checklist

A change is accepted against the plan, the ADRs and [AGENTS.md](../AGENTS.md). Passing tests and a confident report are inputs to a review. They are not the review.

Claude Code runs this checklist through the `reviewer` agent in `.claude/agents/reviewer.md`. Other harnesses apply it directly. The reviewer reads code and runs commands. It does not edit.

## How to review

1. **Read every changed line, tests included.** Read the brief the author was given too. A brief that contradicts an ADR is a finding against the brief.
2. **Review the cheapest model's work hardest.** Scale attention inversely with the strength of the model that wrote the code.
3. **Trace requirements before judging style.** For each changed owner, list the clauses of [plan.md](../plan.md), the ADRs and AGENTS.md that it must satisfy. Cite the code that satisfies each one. A clause with no code is a finding, even when nothing is broken.
4. **Run the checks yourself.** Do not repeat a result from the author's report. Say what you ran and what you saw.
5. **State what you did not review.**

## What to look for

**Target scale.** Assume the plan's workload: sixteen agents, eight or more active worktrees, repositories with tens of thousands of files, and hundreds of workspace records accumulated over months. "Fine at this size" is not an acceptable reason. Flag:

- a linear scan, a full load or a full copy on a path that runs per request;
- an interface that can only return everything, where its consumer needs one item or a page;
- state that grows without a pruning rule;
- one transaction or one disk sync per item where the caller has many items;
- a query with no index behind it.

**Concurrency and fairness.** The daemon serves unrelated repositories at once.

- A lock held across file, process or database I/O.
- One global lock on a path every repository uses.
- A read that waits behind a write.
- A blocking call with no cancellation or deadline.
- Work in one repository that can starve another.

**Atomicity.** An operation that makes several writes must be one unit, or must be shown to recover from a stop between any two of them.

**Abstraction and duplication.** The next consumer should extend an owner, not copy it.

- The same boilerplate repeated per query, per record or per message, where one helper, trait or codec should own it.
- A copied data model, resolver or test helper.
- Hand-written mirrors of a type with nothing to keep them in step.
- Code with no caller and no named future consumer.
- validate via codebase-memory `trace_path`, `search_graph`, `query_graph` etc (**load the tools**)
  - You can execute the `/codebase-memory` skill for more information.

**Contracts and evidence.**

- An error flattened to a string where a caller needs to tell cases apart.
- Untyped data in a wire contract that clients generate types from.
- A result without its revision, provenance or coverage.
- A handle, cursor or plan consumed without checking its workspace and revision.
- A workspace identified by path, branch, name or connection.

**Stored state.** Lathe keeps state under Crosscut, so a new build opens what an older one wrote ([AGENTS.md](../AGENTS.md#change-the-shared-owner)). Each of these is blocking:

- **An edited migration step.** A diff touches SQL a shipped migration step runs: the `CREATE` and `ALTER` text that step 1 (`VERSION_1` in `crates/sqlite/src/lib.rs`) is built from, or an earlier step. A database already at that version never runs the step again, so it never gets the change and fails on it at runtime. Check where every changed SQL constant flows. A change belongs in a new step.
- **A missing migration.** A schema change with no new step, or a new step with no test that writes rows at the previous version, migrates and reads them back.
- **Lost durable state.** A step that drops or rewrites durable state (registry records, repository and workspace IDs, the edit journal) without carrying its values over.
- **An unreadable shipped format.** A format change that makes anchors, handles or fact bodies of a shipped version unreadable, rather than adding a version through the format's marker.
- **Tests bent to pass.** Tests or fixtures changed so that one of the above passes.

**Language neutrality.** Code outside `plugins/` names or branches on a language.

**Tests.**

- A test that would still pass if the behavior were removed.
- A fake, stub or ignored test standing in for a claim about a real provider.
- A new guard with no demonstration that it rejects a bad case.
- A required test missing from the list in `scripts/check.ps1`.

**Hygiene.** Stale comments, a panic on a production path, a lossy conversion, a suppressed lint.

**Scope.** Crosscut is a personal, local-only tool ([AGENTS.md](../AGENTS.md#own-the-whole-acceptance-case)). A guard against a failure that is unlikely for one user on one machine is not a finding to fix now: crafted or hostile repository content, a panic, a race in a window too short to test, a brief miscount, a clearer error type with no consumer. List these separately as **if it ever happens**, one line each with the case that would justify it. They never block and never reopen work.

## Report

Lead with the verdict: **accept**, **accept with changes** or **reject**. Then list findings, most severe first. Each finding has:

- a severity: **blocking** (violates a stated rule or will fail at target scale), **should fix**, or **note**; speculative robustness goes in the separate **if it ever happens** list, not under a severity;
- the file and line;
- the clause it violates, quoted or cited;
- a concrete failure: the input or state, and what goes wrong;
- the owner that should change.

End with the commands you ran and their results, and what you did not review. A blocking finding reopens the work.
