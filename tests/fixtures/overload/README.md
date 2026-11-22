# Same caller, different target

This is the compiler oracle for milestone 2. The caller passes an integer literal. In the baseline checkout the only overload takes a `long`. Adding the `int` overload in a sibling checkout changes the target without changing the caller's bytes.

From the repository root run `.\scripts\check-overload-fixture.ps1` with Git, the .NET 8 runtime and a compatible SDK. The script creates and cleans up disposable Git worktrees and checks the compiler results.

To reproduce manually, copy the contents of `baseline/` to a disposable Git repository root and commit them. Use `git worktree add --detach <external-path> HEAD` to create checkout B outside checkout A. Copy `change/IntegerOverload.cs` into B's root and leave it untracked.

From each root run `dotnet run --project Probe.csproj`. Expect `long` in A and `int` in B. Verify `Caller.cs` is byte-identical. In B, stage only the new file and verify the outcome again. Rename or remove the overload in B and verify the target changes back when appropriate.

Once Crosscut can answer semantic queries, register both checkouts through the same MCP connection. Ask for the definition at `Pick` in `Caller.cs` concurrently. Expect `Overloads.cs` in A and `IntegerOverload.cs` in B, each under its own root. Attach a reviewer to B and assert unchanged worker count. Capture revisions and provider identity in assertions. Crosscut runs this as `shipped_tests::the_overload_fixture_answers_each_worktree_from_its_own_fork_of_one_worker` (two worktrees at once, one worker), as `restart_tests::a_killed_csharp_worker_restarts_and_answers_its_views_at_the_current_revision` (the shared worker killed and restarted at the current revision, a second repository's worker untouched) and through the Claude and Codex scripted sessions in `tests/fake-model/crosscut.test.ts`, which ask both definitions concurrently on one connection, then attach a reviewer to B on another and assert one worker process throughout.
