# Crosscut

Crosscut is a planned Windows code-intelligence service for coding agents. One per-user daemon serves independent repositories and their Git worktrees. MCP clients and a direct TypeScript client address the checkout explicitly. The intended workflows are structural exploration, compiler-backed navigation, diagnostics and rename.

## Start here

- Read [AGENTS.md](AGENTS.md) for contribution rules and [the implementation plan](plan.md) for current status and the next assignment. Claude Code loads the shared rules through [CLAUDE.md](CLAUDE.md).
- The [MCP tool reference](docs/mcp-tools.md) lists every tool a model sees, with its parameters, output and errors. It is generated from the catalog; rerun `CROSSCUT_BLESS=1 cargo test -p crosscut-mcp --test tools_doc` after changing a tool.
- Use [ADR 0001](docs/decisions/0001-service-boundaries.md) to find the owner of a change. Use the [overload fixture](tests/fixtures/overload/README.md) to understand the first isolation failure the service must detect.

## Check the scaffold

From the checkout root in PowerShell 7 on Windows, run:

```powershell
.\scripts\check.ps1
```

Install stable Rust for Windows MSVC with the C++ build tools, rustfmt and Clippy. The check formats in check mode, lints all workspace targets and runs the tests. It also verifies that the architecture and workspace-revision tests each ran and passed once. The Cargo workspace uses edition 2024. The C# oracle has its own .NET prerequisite and instructions in the fixture guide.

The two binaries are entry-point scaffolds. Running them prints the implementation status and exits unsuccessfully. No harness registration or background service is needed to contribute to the scaffold.

For Claude/Codex CLI integration work, run `.\scripts\check.ps1 -Harness`. The [scripted model harness](tests/fake-model/README.md) drives both installed CLIs through a local MCP fixture without live model calls.
