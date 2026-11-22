# Graph replay: everyday navigation on the benchmark repositories (2026-11-22)

Milestone 3, "Everyday navigation tasks replayed from each benchmark repository" ([plan §5](../../plan.md)). Sixteen fixed tasks run through the real `crosscut mcp` bridge against a disposable clone of GameEngine, Tracker and the coordinator: find a type and outline its file, the callers and callees of a method, a trace from an entry point to a helper, and the repository's coverage. Each Tree-sitter answer is set beside the expected one. **Result:** every expected answer is found, nothing expected is missed, and coverage is honest in all three. Name matching adds wrong candidates in C#, all of them marked as candidates. They are 41 of 448 caller sites and 32 of 39 callee edges. Warm symbol lookup and one-hop traversal are at most 4.4 ms p95 through MCP in every repository, against the 100 ms target ([plan §4](../../plan.md#4-resource-policy-and-release-targets)). A multi-hop trace is the slowest call, at 164 ms p95 on GameEngine.

## Reproduce

```
cargo build --release -p crosscut -p crosscutd
bun scripts/graph-replay/replay.ts <worktree>\.scratch --samples 20
```

About a minute and a half once the clones exist. The tasks and their expected answers are in [tasks.json](../../scripts/graph-replay/tasks.json); the runner is [replay.ts](../../scripts/graph-replay/replay.ts). For each repository it makes `git clone --no-hardlinks <source> <scratch>\<name>`, reusing an existing clone, and checks out the commit below detached. It then calls `workspace_open` and `workspace_index` once and runs every task over the same MCP connection. Each task is answered once with every page, to judge correctness. Its main call is then repeated 2 times as warm-up and 20 times measured. The daemon lives in `<scratch>\home`, which was empty for the run recorded here. The user's checkouts are only read by `git clone`.

## Inputs

| | |
|---|---|
| Machine | Windows 11 10.0.26300, 32 logical CPUs, 30.6 GiB RAM. Clones on the worktree's drive. |
| Crosscut | Release build of `eed26c1`, whose provider code is unchanged since `3f29182`. Bridge `target\release\crosscut.exe mcp`, daemon beside it. Bun 1.4.4 as the MCP client, git 2.54.0. |
| GameEngine | `11bdfd7f` (the 2026-11-19 baseline's commit), 13,465 tracked files, 5,715 `.cs`. |
| Tracker | `2b7324dd` (the baseline's commit), 2,329 tracked files, 963 indexed sources (719 `.go`, the rest TypeScript in `tracker-app`). |
| Coordinator | `10966dd5` (the baseline's commit), 394 tracked files, 161 `.ts`. |
| Expected answers | Caller counts are the compiler-backed reference counts of the [2026-11-19 baseline](2026-11-19.md), less the declaration: Roslyn 408, gopls 104, typescript-language-server 23 and 41. The other answers come from reading the code at the commit, and `tasks.json` names the source of each. |
| Measured | Client-side round trip of one `tools/call` on one stdio connection: write the request, parse the response. Warm: the index pass finished and two warm-ups ran. Neighbors is timed at its default page size (100 sites), as an agent would call it. |
| Cold index | `workspace_open` plus `workspace_index` on an empty `CROSSCUT_HOME`: GameEngine 11.3 s, Tracker 0.64 s, coordinator 0.16 s. One run each, informational. |

## Tasks

"Right" means the expected answer is in Tree-sitter's answer and nothing expected is missing. Wrong candidates are listed apart, since they are candidates the answer marks as such.

| Repository | Task | Expected | Tree-sitter | Right | Wrong candidates | Coverage of the answer |
|---|---|---|---|---|---|---|
| GameEngine | Find `StableId`, outline `StableId.cs` | the file; `New`, `Derive` ×2, `DeriveMember`, `Parse`, `TryParse`, `ToString`, `AssetId` | the file; 21 declarations, none missing | yes | — | complete |
| GameEngine | Callers of `OperationException.InvalidParams` | 407 sites (Roslyn) | 448 sites, all with `candidates: 3`; 407 not qualified `KilnException.` | yes, none missed | 41 sites qualified `KilnException.`, the hidden base member | incomplete: 16 parse-error files + `limit_reached` (workspace-wide) |
| GameEngine | Callees of `EditorDocuments.CreateSceneAsync` | `RequireProject`, `Normalize`, `RequireSceneExtension`, `ResolvePath`, `EnsureSameProject`, `AddNewScene` | 10 call sites, 39 edges, all six found | yes | 32 edges: same-named definitions elsewhere, such as `Normalize` in 5 other types, `RequireProject` in `EditorSettings` | incomplete, as above |
| GameEngine | Trace `SceneEditing.CreateSceneAsync` → `OperationException.InvalidParams` | via `EditorDocuments.CreateSceneAsync`, `RequireSceneExtension` | that path, ranked first, the only one | yes | — | incomplete: 195 `limit_reached` + 16 parse-error |
| GameEngine | Coverage | 5,715 `.cs` | 5,715 indexed of 13,465; 31 with parse errors, each listed as a gap | yes | — | complete |
| Tracker | Find `ErrorReport`, outline `error_report.go` | the file; `ErrorIssue`, `Add`, `AddValidation`, `Required`, `NonBlank`, `Positive`, `HasIssues` | the file; 16 declarations, none missing | yes | — | complete |
| Tracker | Callers of `ErrorReport.AddValidation` | 103 sites (gopls) | 103 sites, `candidates: 1` | yes | 0 | incomplete: 16 parse-error + `limit_reached` |
| Tracker | Callees of `ErrorReport.AddValidation` | `Add`, `NewError` | 2 call sites, 3 edges, both found | yes | 1: `Add` in `anchors.go` | incomplete, as above |
| Tracker | Trace `main` → `Service.Bootstrap` | via `run` in `cmd/tracker/main.go` | that path, ranked first | yes | — | incomplete: 45 `limit_reached` + 16 parse-error |
| Tracker | Coverage | 963 sources in shipped languages | 963 indexed of 2,329; 27 with parse errors, each listed | yes | — | complete |
| Coordinator | Find `ProjectRuntime`, outline `project-runtime.ts` | the file; `answerPrompt`, `findRun`, `toolCall`, `runEvents` | the file; 108 declarations, none missing | yes | — | complete |
| Coordinator | Callers of `ProjectRuntime.findRun` | 22 sites (TS server) | 22 sites, `candidates: 1` | yes | 0 | complete |
| Coordinator | Callers of `Host.requireActive` | 40 sites (TS server) | 40 sites, `candidates: 1` | yes | 0 | complete |
| Coordinator | Callees of `ProjectRuntime.runEvents` | `forRun`, `findRun` | 2 sites, 2 edges | yes | 0 | complete |
| Coordinator | Trace `Host.runDetail` → `EventLog.forRun` | via `runDetail` in `run-detail.ts`, `runEvents` | that path, ranked first | yes | — | incomplete: 14 `limit_reached` |
| Coordinator | Coverage | 161 `.ts` | 161 indexed of 394; no parse errors | yes | — | complete |

The caller counts are compared as counts, not site by site. GameEngine's split comes from the 64 bytes before each site in the source. The 41 `KilnException.` sites against 42 such call texts in the repository is not explained here. Each outgoing answer also carries the method's other references (its receiver, return and parameter types), as `references` edges; the table counts only `calls`.

## Warm latency through MCP

20 samples per operation per repository (40 for the coordinator's incoming neighbors, two tasks). Milliseconds.

| Repository | search_symbols p95 | file_outline p95 | neighbors incoming p95 | neighbors outgoing p95 | index_coverage p95 | trace_paths p50 / p95 |
|---|---|---|---|---|---|---|
| GameEngine | 1.0 | 0.9 | 4.3 | 3.7 | 1.0 | 130 / 164 |
| Tracker | 0.9 | 0.8 | 4.1 | 1.4 | 0.8 | 78 / 93 |
| Coordinator | 0.9 | 1.7 | 1.9 | 1.0 | 0.7 | 58 / 62 |

Against plan §4, warm symbol lookup and one-hop traversal must be p95 ≤100 ms through MCP. Search is at most 1.0 ms and neighbors at most 4.3 ms, so both pass in every repository. CBM's 16 ms p50 for the same kinds of query ([2026-11-19](2026-11-19.md#codebase-memory-mcp)) included its front end's fixed cost. A trace is several hops, so the one-hop target does not bind it. It still exceeds 100 ms p95 on GameEngine. Every trace answered `limit_reached`, even when the path was found at depth 2 or 3. One of its bounds cut it: depth 4, 512 expanded symbols or 4,096 open paths.

## Defects and observations for the provider decision

- **C# name matching gives wrong candidates where a qualifier or the enclosing type would settle them.** 41 of 448 callers of `OperationException.InvalidParams` are calls written `KilnException.InvalidParams(…)`. 32 of `CreateSceneAsync`'s 39 callee edges are other types' same-named methods, including unqualified calls such as `Normalize(path)` that resolve to the enclosing class. All of them are marked `candidate` with the right count, so the answer is honest but noisy. Go and TypeScript had at most one wrong candidate.
- **Parse errors make every edge answer incomplete in two of the three repositories.** 31 GameEngine files and 27 Tracker files (Go and TypeScript, including `internal/mcpapi/server.go` and `internal/store/surreal/catalog.go`) do not parse throughout. They are product and test sources of projects that build, so they are presumably valid. Each neighbors and trace answer in those repositories therefore lists 16 parse-error gaps and `limit_reached`, so `complete: true` never appears there. The grammar constructs were not traced.
- **Every trace is cut by a bound and lists one `limit_reached` gap per cut**: 195 on GameEngine, 45 on Tracker, 14 on the coordinator. The answer is right, but the gap list is long and the call costs 60 to 164 ms.

## What this does not prove

- Sixteen tasks on three repositories, chosen by reading the code: a sample of everyday navigation, not a measure of recall over all symbols. The recorded corpus on small fixtures carries the site-by-site cases.
- Caller correctness is a count against the compiler's reference count, with a textual split of the C# qualifier. No site was compared position by position with Roslyn, gopls or the TypeScript server, since the baseline kept counts, not locations.
- Warm latency repeats one request on one idle connection with one repository being asked, so the latencies include no queueing, edits or concurrent agents. The clones were not watched while they changed.
- Cold indexing was timed once and is not compared with CBM's index under the same conditions.
- The direct pipe client, CLI tool approval and real-model use are outside it; the scripted CLI harness covers the MCP tool shapes for neighbors and traces.
