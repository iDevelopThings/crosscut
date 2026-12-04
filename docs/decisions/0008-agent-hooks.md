# ADR 0008 — Steering agents: the hook and the Claude Code plugin

**Accepted.** Agents offered code intelligence still read whole files and search text. A gate that denies such a call and hands over what it was after changes that (Lathe's read and symbol gates). This gives the same to a Claude Code user without Lathe. Lathe keeps its own gates, which hold state for a whole run.

## 1. Owners

- `crosscut hook` (`src/hook/`), in the CLI: a `PreToolUse` command hook. It reads one call from stdin and prints a denial or nothing. It is a direct-mode client of the public operations: `workspace.open`, `graph.file_outline` and `graph.search_symbols`.
- `claude-plugin/`: the plugin. The installed bridge as its MCP server, `hooks/hooks.json` and a skill. `.claude-plugin/marketplace.json` offers it from this repository.

## 2. The gates

- **Read gate.** A `Read` taking all of a file's lines, or four fifths of them (one with neither offset nor limit is always whole; one with an offset alone takes 2000), or a shell command printing it whole (`cat`, `type`, `Get-Content`), is denied with the outline. Only for a file of 150 lines or more, in a Git checkout, unchanged there, whose outline is complete and has three types or callables. A `Read` with offset 1 and the file's length passes.
- **Symbol gate.** A `Grep`, or `rg`, `grep`, `git grep` or `Select-String` in a shell command, over a directory, for a word that looks like a name and that Crosscut has a definition of beneath that directory, is denied with the definitions. Only definitions of code count, not headings. A search of named files passes, as does one whose glob names extensions none of the definitions has, one filtering another command's output (`Select-String` over a listing searches that listing's directories), and a command ending `# not-symbol`. A `type` filter names no extension and is not read.
- A shell command's Each shell's Tree-sitter grammar reads the line, so quoting, redirections, heredocs and subshells mean what they do in the shell. `cd`, `pushd`, `popd` and `Set-Location` are followed. A line the grammar cannot parse passes.

The hook names no language and lists no file types: what Crosscut outlines and defines decides what is code.

## 3. It fails open

No running daemon, a path outside a Git checkout, an unreadable call or answer, or eight seconds without one: the call goes through. The hook starts no daemon (the session's MCP server does, and a denial points at its tools) and replaces none. It opens only Git checkouts, since opening another directory would register and index it.

Each call opens the file's own checkout, so a worktree is answered from itself.

## 4. Acceptance

`tests/fake-model/hook.test.ts`, with `-Harness`: the built binary against the real daemon for each gate and each way through, a linked worktree, and no daemon; and a real Claude Code session with the plugin, whose `Read` comes back as the denial. Codex is not covered: its hooks are not supported.
