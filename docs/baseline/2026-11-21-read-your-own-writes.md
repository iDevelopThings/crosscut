# Read your own writes on GameEngine (2026-11-21)

[ADR 0006, Acceptance](../decisions/0006-read-your-own-writes.md#acceptance), "Recorded on GameEngine": the barrier's p95 idle and during a build of the engine, the overflows that build causes, a search's p95 after a one-file edit, and the CPU the watch takes. **Result:** every number is inside its bound. The barrier's p95 is 0.32–0.34 ms idle and 0.46–0.50 ms during a cold build, against the 1 s timeout. The build caused no overflow. A search after a one-file edit has a p95 of 17–21 ms, against the 100 ms warm-lookup target ([plan §4](../../plan.md#4-resource-policy-and-release-targets)), and none of 80 was stale.

## Inputs

| | |
|---|---|
| Repository | GameEngine at `11bdfd7f6`, in a fresh detached `git worktree add` at `F:\global-agents\ge-ryow-record` (ReFS Dev Drive), so the cookie went in the root. 13,465 tracked files, 3,564 C# files under `src`. Removed afterwards. |
| Crosscut | `ae00b03` plus the test change in this commit, `cargo test --release` (cargo 1.100.0). |
| Build | `dotnet build GameEngine.slnx -m:4` (SDK 11.0.100), cold: `git clean -fdxq` in the worktree before each run. |
| Edited file | `src/Kiln.Editor/Assets/AssetPreviews.cs` (770 lines), with `internal static class Measure<i> { }` appended, and restored afterwards. |
| Store | The search test's database is under the NTFS temp directory (`CROSSCUT_TEST_ROOTS` unset). |
| Machine | Ryzen 9 9950X3D, 32 logical CPUs. Defender real-time protection on. Other Claude sessions were running; total CPU, sampled every 4 s, averaged 4–7% over the idle minutes and 30–41% during the builds (the build itself included). |

## Reproduce

From the Crosscut checkout, with a GameEngine worktree at `<root>`:

```
git -C <root> clean -fdxq
$env:CROSSCUT_MEASURE_ROOT = '<root>'
$env:CROSSCUT_MEASURE_BUILD = 'dotnet build GameEngine.slnx -m:4'
cargo test --release -p crosscutd freshness_tests::measure_the_watch_on_a_large_checkout -- --ignored --nocapture

$env:CROSSCUT_MEASURE_FILE = 'src/Kiln.Editor/Assets/AssetPreviews.cs'
$env:CROSSCUT_MEASURE_DEFINITION = "`ninternal static class {name} { }`n"
cargo test --release -p crosscutd freshness_tests::measure_a_search_after_a_one_file_edit_on_a_large_checkout -- --ignored --nocapture
cargo test --release -p crosscutd freshness_tests::measure_a_walk_of_one_path_on_a_large_checkout -- --ignored --nocapture
```

The watch test runs the real `DirectoryWatcher` with the plugins' rules: an idle minute, 200 barriers 20 ms apart, then barriers 100 ms apart for as long as the build runs. This commit makes it also print the CPU of the 200 idle barriers and the first 40 paths counted during the build. The search test opens the root through the composed service (cold pass), then 40 times appends a definition and searches for it at once.

## Results

**The watch.** Four runs, each with a cold build. Runs 1 and 2 predate the test change, so they lack the idle barriers' CPU.

| Run | Watch CPU, idle minute | Barrier idle p50 / p95 / max | Build | Barrier during build: n, p50 / p95 / max | Overflows | Counted | Process CPU over build | CPU of 200 idle barriers |
|---|---|---|---|---|---|---|---|---|
| 1 | 0 | 184 µs / 337 µs / 1.97 ms | 106.9 s | 1062, 300 µs / 500 µs / 12.0 ms | 0 | 12 | 1.89 s | |
| 2 | 0 | 184 µs / 324 µs / 0.70 ms | 103.4 s | 1027, 303 µs / 466 µs / 25.8 ms | 0 | 12 | 1.92 s | |
| 3 | 0 | 175 µs / 325 µs / 1.04 ms | 98.9 s | 983, 295 µs / 462 µs / 18.5 ms | 0 | 12 | 1.67 s | 31 ms |
| 4 | 0 | 229 µs / 322 µs / 0.35 ms | 101.1 s | 1004, 303 µs / 466 µs / 18.3 ms | 0 | 12 | 1.45 s | 94 ms |

- No barrier failed, no rescan was marked, and the checkout stayed watched in every run.
- "0" idle CPU is below `GetProcessTimes`' 15.6 ms granularity over 60 s.
- The process CPU over the build includes its own ~1,000 barriers. At the idle barriers' 0.16–0.47 ms each, those account for 0.2–0.5 s, which leaves about 1.0–1.7 s for the watch over a 100 s build, near 1.5% of one core.
- The 12 counted changes are the same in every run: a file named `$null` created in `src/Kiln.Runtime` (9 events) and `src/Kiln.Import` (3), which is gone when the build ends. Some build step redirects output to `$null` under `cmd`. No ignore rule covers it, so each event is a real counted change and would cost the daemon a path pass that finds the file gone. Everything under `bin` and `obj` was excluded.

**A search after a one-file edit.** Two runs.

| Run | Cold open and pass | p50 | p95 | max | Missed or stale |
|---|---|---|---|---|---|
| 1 | 15.4 s | 11.3 ms | 17.0 ms | 20.4 ms | 0 of 40 |
| 2 | 11.0 s | 12.3 ms | 21.1 ms | 21.1 ms | 0 of 40 |

Every answer carried the checkout's standing gaps, 16 `ParseError` and one `LimitReached`, and no freshness gap. The worktree's `git status --porcelain` was empty afterwards.

**A walk of one changed path,** two runs of 20: p50 5.07 / 5.08 ms, p95 7.50 / 7.28 ms, against a whole walk of 153 / 162 ms.

## What this does not prove

- The searches ran through the composed service in the test process, not through the daemon's MCP connection, so they omit transport and queueing. The 200-iteration loop through the shared MCP connection is in the ADR's own acceptance tests, on the public fixture.
- Only a linked worktree was measured, so only a cookie in the root. A main checkout's cookie in `.git` was not measured on GameEngine.
- The build ran with `-m:4` and cold. A larger `-m` or an incremental build writes differently; neither was measured. No build overflowed, so the cost of a full catch-up after an overflow on GameEngine is not recorded here.
- The barriers during the build were issued from one thread, 100 ms apart, with no search or pass running. They show the watch's latency under a build's writes, not a call's end-to-end latency during a build.
- One edited file, one size of edit, and nothing else changing. The search p95 does not cover an edit that moves `HEAD` or a rule file, which makes the catch-up a full pass.
- The machine was not quiet: other sessions ran throughout, at the load given above.
