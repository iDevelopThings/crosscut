# Crosscut

Crosscut is a local code-intelligence service for coding agents, **for Windows only**. One per-user daemon serves independent repositories and their Git worktrees, and every call names the checkout it is about. Agents reach it over MCP; applications can use the [direct TypeScript client](clients/typescript/README.md).

It is built to keep many worktrees cheap. Instead of indexing and loading each one from scratch, Crosscut shares a **base** between worktrees and lays each worktree's differences, unstaged edits included, over it as an **overlay**:

- The syntax index stores a base once, plus what each worktree changes.
- C# uses a custom Roslyn worker that forks one loaded solution per worktree, and Go runs one `gopls` with a session per worktree. In measurements on two real repositories, a further worktree cost 83–249 MiB for C# (against about 0.7 GiB for another Roslyn server) and about 80 MiB for Go.
- TypeScript still runs one language server per worktree, and a C# worktree whose project setup differs from every base gets a server of its own.

It answers two kinds of question:

- **Structure** (Tree-sitter): symbol and text search, file outlines, callers and callees, change impact and architecture views, including unstaged and untracked files.
- **Compiler-backed answers** (language servers): definition, references, implementations, hover, call hierarchy, diagnostics and rename.

C#, TypeScript/TSX and Go have both; C++ (with modules) and C have structure only, and Markdown is indexed too. The [MCP tool reference](docs/mcp-tools.md) lists every tool.

It is a personal project: expect changes, and see [the implementation plan](plan.md) for what is shipped and what is not proven.

## Requirements

Windows is required; Crosscut does not build or run on macOS or Linux.

To build and install:

- Stable Rust for Windows MSVC, with the Visual Studio C++ build tools
- PowerShell 7
- Git on `PATH` (also needed at run time)
- .NET 10 SDK, for the C# worker. Without `dotnet` the install goes ahead and leaves the worker out.

For compiler-backed answers, install what your languages need and put it on `PATH`:

| Language | Needs |
|---|---|
| C# | The .NET SDK and the bundled worker. A checkout whose project inputs match no prepared base is served by `roslyn-language-server`, so install that too. |
| Go | `go` and `gopls` (`go install golang.org/x/tools/gopls@latest`) |
| TypeScript before 7 | `typescript-language-server` (`npm install -g typescript-language-server`), and `typescript` installed in the checkout |
| TypeScript 7 and later | Only the `typescript` package installed in the checkout |

## Install

Clone the repository:

```powershell
git clone https://github.com/iDevelopThings/crosscut.git
```

Run Crosscut from an install directory, never from `target\`: Windows will not let `cargo build` replace an executable that is running, and a daemon or bridge runs for as long as a session does. From the checkout root in PowerShell 7:

```powershell
.\scripts\install.ps1
```

It builds the release bundle (`crosscut.exe`, `crosscutd.exe` and, when `dotnet` is installed, the C# worker), then copies it into `%LOCALAPPDATA%\Crosscut\bin`. A file that is running is renamed aside as `<name>.old-<n>` and deleted by a later install once nothing runs it. `-Profile debug` installs the debug build, `-InstallDir <dir>` installs elsewhere, and `-NoBuild -From <dir>` installs a bundle already built in `<dir>` without running cargo, for an application that builds Crosscut itself.

Point every MCP configuration at the installed bridge, `%LOCALAPPDATA%\Crosscut\bin\crosscut.exe mcp`, and give the direct TypeScript client that `crosscut.exe`. Install as often as you like with sessions open: the next session's bridge, or the direct client's next connection, stops the daemon started from the replaced file and starts the new one, and open sessions reconnect to it with their workspaces still open; a call running at that moment is answered `cancelled` and can be repeated.

## Connect an agent

Register the installed bridge as a stdio MCP server, for Claude Code:

```powershell
claude mcp add --scope user crosscut -- "$env:LOCALAPPDATA\Crosscut\bin\crosscut.exe" mcp
```

or for Codex:

```powershell
codex mcp add crosscut -- "$env:LOCALAPPDATA\Crosscut\bin\crosscut.exe" mcp
```

The daemon starts when a client first connects and exits after 15 idle minutes. It keeps its state in `%LOCALAPPDATA%\crosscut`, or `CROSSCUT_HOME` if set. A project can adjust indexing and language servers with a `crosscut.toml` ([ADR 0004](docs/decisions/0004-project-configuration.md)), and link the checkouts it depends on, so its graph covers them (`[links] checkouts = ["../Engine"]`, [ADR 0009](docs/decisions/0009-linked-checkouts.md)); a CMake build's are found on their own.

### The plugin for Claude Code and Codex

Agents tend to keep reading whole files and grepping unless something steers them. The plugin in [claude-plugin](claude-plugin) does: it registers the MCP server, adds a short skill, and runs `crosscut hook`, which answers a whole read of a long code file with its outline, and a search for a known symbol with its definitions ([ADR 0008](docs/decisions/0008-agent-hooks.md)). It fails open: without a running daemon every call goes through. Use it instead of `claude mcp add` or `codex mcp add`, after installing Crosscut. From the checkout root, for Claude Code:

```powershell
claude plugin marketplace add .\
```

```powershell
claude plugin install crosscut@crosscut
```

It needs Git Bash, which Git for Windows installs.

For Codex:

```powershell
codex plugin marketplace add .\
```

```powershell
codex plugin add crosscut@crosscut
```

Codex skips a new or changed hook until you approve it: run `/hooks` in Codex and trust Crosscut's. Codex reads files with its shell, so only shell reads and searches are gated there.

### Let your agent set it up

Paste this to Claude Code or Codex from a clone of this repository:

```text
Set up Crosscut from this checkout. Read README.md first.
1. Check the requirements. Ask me which languages I need, and ask before installing anything.
2. Run .\scripts\install.ps1 in PowerShell 7.
3. Add the plugin for the agent you are, as README.md's "The plugin for Claude Code and
   Codex" section says. If a crosscut MCP server is already registered by hand, ask whether
   to remove it.
4. Tell me to restart the session and, in Codex, to review the hook with /hooks myself.
   Then check by opening this checkout and searching a symbol.
```

## Contributing

Read [AGENTS.md](AGENTS.md) for the contribution rules (Claude Code loads them through [CLAUDE.md](CLAUDE.md)), and [ADR 0001](docs/decisions/0001-service-boundaries.md) to find the owner of a change.

From the checkout root in PowerShell 7:

```powershell
.\scripts\check.ps1
```

It checks formatting, lints, builds and tests the workspace and the C# worker, and fails if a required test is missing or ignored. Besides the build requirements above it needs rustfmt, Clippy, `go`, `gopls`, `typescript-language-server` and [Bun](https://bun.sh). `-Harness` adds the [scripted Claude and Codex harness](tests/fake-model/README.md), which needs those CLIs, and the TypeScript client's tests.

After changing a tool, regenerate the tool reference:

```powershell
$env:CROSSCUT_BLESS=1; cargo test -p crosscut-mcp --test tools_doc; Remove-Item Env:CROSSCUT_BLESS
```

## License

[MIT](LICENSE). The patched grammars in [third_party](third_party) keep their own licenses.
