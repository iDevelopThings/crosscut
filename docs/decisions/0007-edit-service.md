# ADR 0007 — The edit service

Status: **accepted**, 2026-11-22. Implements the `edit` contract of [ADR 0002 §4](0002-identity-transport-and-backends.md#4-what-the-contracts-must-cover) and [ADR 0006 §5](0006-read-your-own-writes.md#5-writes-crosscut-makes). Amends [ADR 0001](0001-service-boundaries.md#owners) (the host writes source for the edit service).

## Problem

`SemanticWorker::prepare_rename` returns file operations bound to a revision's bytes, and nothing turns them into a change on disk. ADR 0001 says the edit service alone writes workspace source, ADR 0006 §5 says it writes through the indexer, and the plan asks for a workspace-bound plan, staged multi-file replacement, a journal that survives a crash, preserved encoding and line endings, and preserved external edits. A rename touches many files of one worktree while agents in other worktrees and repositories share the daemon, so a plan must never reach a checkout it was not made for.

## Decision

### 1. Owner and parts

`crosscut_service::edit::Edits` owns edit plans, their verification, staging, the journal and recovery. It reads files through the indexer's `SourceReader` and writes them through `contracts::edit::SourceWriter`, which `crosscut_host::FileWriter` implements with `std::fs`. The journal is `contracts::store::EditJournalStore`, implemented in `crates/sqlite`. The registry validates the workspace and hands `Edits` its record, as it does for semantic calls.

`atomic-write-file` and `tempfile` were considered. Both stage under a random name and discard on drop, so after a crash recovery could not find what was staged. Staging here needs a name the journal can derive, so it uses `std::fs` directly: a write, `File::sync_all`, and `std::fs::rename`, which replaces the target atomically on one volume.

### 2. Preparing

`semantic.prepare_rename(workspace, path, position, new_name)` routes like every semantic call: freshness first (ADR 0006 §1), then the file's view. The answer becomes an `EditPlan`:

- its ID, its revision (the answer's), the project context and its inputs fingerprint, the provenance, and the answer's coverage;
- the file operations, each with the `ContentId` of the bytes it was computed against;
- the file the rename was asked at, which selects the view again at apply.

The preview lists, per file, each edit's byte range, lines, the text it replaces and the new text. Only `Modify` operations are applied so far. A plan with a create, delete or file rename is refused at prepare as unavailable, naming the operation. A plan whose edits overlap, fall outside the file, split a UTF-8 character or touch a byte-order mark is refused as internal: only a backend defect produces one.

Plans live in memory, at most 64 across the daemon, the least recently prepared evicted first. A plan is applied once. An unknown ID (applied, evicted, or from before a restart) is `unknown_plan`: prepare again.

### 3. Applying

`edit.apply(workspace, plan_id)` writes nothing until every check passes. In order:

1. The plan is known, and its workspace is the call's, else `wrong_scope`. This comes before the registry is asked anything, so another repository's ID never reaches the plan's checkout.
2. The registry resolves the workspace (unknown, gone or replaced fail as for every call).
3. Freshness is settled with `Indexer::current`.
4. Every affected file's bytes are read from disk and hashed. Any that differ from the plan's `expected` are listed and the plan is `plan_stale` with those paths. All files are read before any is written, so a conflict in the last file leaves the first untouched.
5. The latest revision is the plan's. Any other change in the workspace may add a use of the old name the plan does not cover, so it is `plan_stale` too.
6. The plan's view is built again: the same project context and inputs fingerprint, else `plan_stale`.
7. A plan whose answer was partial for a transient reason (`backend_loading`, `checkout_changed`) is `plan_stale`: prepare again once it is complete. Other gaps, such as `not_searched`, are structural and were in the preview, so the plan applies.

One apply runs per workspace at a time, so two plans for one checkout are verified and written in turn. Applies in different workspaces run independently.

**Bytes.** A file's new bytes are its expected bytes with each edit spliced in at its byte range. The ranges index the file's own bytes, so a byte-order mark and every byte outside the edits are kept as they were. A line break in an edit's new text is written as the file's line ending when the file uses one (`\r\n` or `\n`), and as given in a file with mixed or no line endings. The backends read only UTF-8, so no plan exists for a file in another encoding.

### 4. The journal

A plan's application is one journal record: the plan, the workspace, a state, and per file its path, the expected `ContentId` and the replacement's. A file absent before or after has none, so the shape covers creation and deletion when they land.

1. **Staged.** The record is written first. Then each replacement is written beside its target as `.<name>.<plan>.crosscut-staged` and flushed to disk. Nothing is visible yet.
2. **Applying.** Once every staged file is on disk. Then each file in turn: its target is hashed again; holding `expected`, the staged file is renamed over it; holding the replacement, it is already applied; holding anything else, an external editor changed it, so it is left as found, its staged file deleted and its path reported.
3. The record is removed, and the call answers the files it applied, the files it preserved, and the revision the indexer published (§5).

**Recovery** runs when the daemon starts, before it serves. For each record still staged or applying, the registry validates its workspace. A staged record's staged files are deleted and it is marked rolled back. An applying record runs step 2 again, which is safe to repeat because each file is told apart by its content: not yet applied, applied, or changed by someone else. It ends committed, or conflicted with the preserved paths. A record whose checkout is gone or replaced is marked conflicted with every path and nothing is touched. Recovered records are kept, and `workspace.status` reports them as `recovered_edits`, until the workspace's next apply removes them.

### 5. Through the indexer

After writing, `Indexer::wrote(workspace, paths)` counts the written paths on the checkout's watch, then catches up as a call does (ADR 0006 §4): an interactive path pass of those files, waited for under the call's deadline. Its revision is the answer's, so a `graph.search_symbols` right after the call finds the new name without waiting for the watch. The watch's own events for the writes arrive later and cost one path pass that publishes nothing. A checkout with no watch gets a full pass.

### 6. Wire

- `semantic.prepare_rename` is read-only: it writes nothing and its plan is held in memory.
- `edit.apply` is not read-only.
- New errors: `unknown_plan` with the plan ID, and `plan_stale` with the paths whose bytes changed (possibly none) and the reason.
- Plan IDs are `plan_` and 32 hex digits.

## Consequences

- A plan is invalidated by any change to its workspace's revision. Agents editing one worktree concurrently will see `plan_stale` and prepare again; another worktree's edits never invalidate it.
- Staged files appear beside their targets for the length of an apply. Their extension matches no plugin, so the walk ignores them; `git status` may show one mid-apply.
- A file an editor holds open without sharing delete access cannot be replaced; the apply fails with `io` naming it and leaves the record applying, so the next daemon start finishes or preserves it.
- Not covered: create, delete and file-rename operations; paging a large preview; plans surviving a restart.

## Acceptance

Through the daemon's real parts with the real C# worker, on small fixtures: the scenarios `tests/scenarios/csharp/rename_in_each_worktree.json` and `rename_stale_or_conflicting.json`, and, for the stopped apply and the restart a scenario cannot express, `apps/daemon/src/edit_tests.rs`:

- A rename prepared and applied in two worktrees, each answered from its own bytes; the call's revision and an immediate symbol search include the new name.
- Unicode and a byte-order mark before the renamed symbol, in a CRLF file, keep every other byte.
- A plan refused after an edit to another file of the workspace.
- A conflict in the last file of a three-file plan, with no file written.
- A plan from another repository's workspace refused before any write.
- An apply stopped after its first file is put in place, then an external edit to a later file, then a restart: recovery completes the others, preserves the edited one and `workspace.status` reports it.

The scripted Claude and Codex sessions prepare and apply a rename through the real bridge and search for the new name.
