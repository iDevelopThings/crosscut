# Scripted Claude and Codex harness

Run real Windows CLI sessions against a local scripted model. Use this for MCP registration, tool names, arguments, returned results and client routing. Bun hosts the test model on an ephemeral IPv4 loopback port. Claude speaks the streamed Anthropic Messages protocol. Codex speaks the streamed Responses protocol. Each session gets a temporary workspace and private CLI configuration with a dummy provider key. No model subscription, package install or coordinator checkout is needed to run the tests.

## Run

Install Bun and the CLI executables you want to exercise. From the repository root:

```powershell
# Both CLI cases, the protocol fixture and the normal Rust checks
.\scripts\check.ps1 -Harness

# Just the scripted suite
bun test tests/fake-model

# Protocol fixture only, also works without the CLIs
bun test tests/fake-model/server.test.ts
```

For one installed CLI, run `bun test tests/fake-model/cli.test.ts -t 'claude CLI'` or substitute `codex CLI`. The full harness gate requires both positive CLI cases to execute. The ordinary Rust check stays independent of Bun. The launcher looks for native `claude.exe` and `codex.exe` on PATH. Set `CROSSCUT_CLAUDE_EXE` or `CROSSCUT_CODEX_EXE` to select an exact executable, including the native binary behind an npm shim. Verified on Windows with Bun 1.4.4, Claude Code 2.1.327, and Codex CLI 0.147.0 and 0.163.0.

## Add a scenario

Use [the probe script](scenarios/probe.json) and [its CLI test](cli.test.ts) as the starting point. Register an array of steps with `startFakeModel({name: steps})`. Pass that model, script name, an MCP server command/arguments and the allowed tool names to `runSession`. Supply `cwd` to select an existing disposable checkout. You can also construct the step array in TypeScript when arguments depend on setup, such as a registered workspace ID.

Each model request carries the conversation history. The server selects the script from the user prompt's `fake-script:name` marker and derives the next turn from the history; a retried request repeats its step. Concurrent clients can use the same server. Use `text` for an assistant message, `call` for a native tool call and `codex` for an override with a Responses tool name and optional namespace. A Claude batch can use `calls`. Finish with a text step. An unknown script or exhausted sequence is a test error. Unmarked auxiliary requests receive a neutral reply.

Assert on the observed tool call and the correlated result in the next request. The probe obtains a fresh receipt available only to the fixture tool and test runner. An unsupported tool or a denied call can still produce the scripted closing message. That message alone proves nothing about MCP execution. The Codex launcher approves the explicitly listed fixture tools in its temporary configuration. [Codex MCP tool configuration](https://developers.openai.com/codex/mcp/)

## Using it for Crosscut acceptance

The included stdio server is a **test double**. Its receipt proves actual CLI-to-MCP transport with both protocols, and keeps a CLI protocol regression distinguishable from a Crosscut one. [The Crosscut case](crosscut.test.ts) runs the real `target\debug\crosscut.exe mcp` bridge, which starts the real daemon in a disposable `CROSSCUT_HOME` (a server's `env` is passed to both CLIs). It asserts the workspace the model received from `workspace_open` and the typed error it received for a relative path: exactly `{"code": "invalid_root", "reason": "not_absolute"}` as the first JSON object of the result. Claude Code joins the result's text blocks with newlines and flags the error; Codex shows its model the structured content alone after a timing line, so the human sentence and the error flag do not reach a Codex model. Another case asks `graph_neighbors` and `graph_trace_paths` on the edge fixture (`tests/fixtures/edges`), with handles the direct client found first: the C# class's member arrives as a `resolved` containment edge, the call to the twice-defined Go `register` as two `candidate` edges each with `candidates: 2`, and the trace from `a` to `d` as the shortcut path before the longer one. Build the workspace first (`scripts/check.ps1` does). A second case is milestone 2's gate on the overload fixture (`tests/fixtures/overload`): the lead registers both worktrees, searches `Pick` in both in one turn, and asks `semantic_definition` at `Pick` in both in one turn, all on one connection. A step's `before` writes the untracked `int` overload into B while the model decides to search, so B's search and definition name it and A's do not, each at its own workspace and revision, with `Caller.cs` byte-identical. A [recorder](record-mcp.ts) in front of the real bridge logs each MCP message, and the test asserts both definition requests were in flight together; B's is asked first and syncs B's view, so the overlap does not depend on how many milliseconds the client puts between its calls. Read-only tools carry `readOnlyHint`, which Claude Code needs to run a batch concurrently, and the Codex launcher sets `supports_parallel_tool_calls`. A second session, the reviewer, then attaches to B on its own connection and receives B's answer, and `daemon.usage` shows the same single `crosscut-csharp-worker.exe` before the lead, after it and after the reviewer. It needs the C# worker published beside the daemon (`target\debug\csharp-worker`, which `scripts/check.ps1` does). The direct client prepares the base and waits for the first complete answer before the CLI session starts. A `calls` batch for Claude takes `codexCalls` for Codex. A rename case on the same fixture has the model call `semantic_prepare_rename` at `Pick`, then `edit_apply` with the `plan_id` that result returned (the step's `before` receives the request and fills the call from its history, as a model would), then `graph_search_symbols` for the new name: the preview lists `Caller.cs` and `Overloads.cs` with complete coverage, the application names both files written and a later revision, both files hold the new name and nothing else changed, and the search answers at the application's revision with the renamed overload. The subagent scenarios still need their own tests. CLI runs also leave Desktop launch, UI approval and real-model judgment unverified.

The streaming encoders and history-driven script approach originated in `agent-coordinator-electrobun/scripts/fake-model` (reference revision `10966dd`). Crosscut owns the standalone launchers and checks. Neither production binary depends on this directory.
