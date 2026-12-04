# ADR 0001 — Crosscut ownership and dependency direction

**Accepted.** This decision establishes the Windows-first architecture before the first runtime slice. [The plan](../../plan.md) defines the product behaviors, workload and provider decision gate.

## Owners

| Location | Owns |
|---|---|
| `src/` in the root `crosscut` package | CLI, stdio bridge startup, daemon discovery and the agent hook ([ADR 0008](0008-agent-hooks.md)). |
| `apps/daemon/` (`crosscutd`) | One per-user instance, the named-pipe listener, process lifetime and construction of concrete adapters. |
| `crates/contracts/` | Domain identities, snapshot-scoped values and the interfaces the service consumes for storage, extraction and semantic providers. |
| `crates/protocol/` | Versioned wire requests, responses, errors, framing and mapping to domain values. Publish protocol fixtures here when introducing wire operations. |
| `crates/mcp/` | Translation between MCP tools and protocol operations for both MCP hosts. |
| `crates/service/` | Application operations. Keep workspace/attachment lifecycle, revision publication, query routing, resource scheduling and edit application under this owner. Create internal modules as their first operations land. |
| `crates/sqlite/` | SQLite schema, transactions, indexes and migration of service metadata. Regenerable extraction data can be rebuilt by version. Preserve workspace identity and edit-recovery records across a rebuild. |
| `crates/host/` | Windows and Git adapter: checkout discovery, root identity, walking, watching, process supervision, and the file writer the edit service stages and replaces source through ([ADR 0007](0007-edit-service.md)). Added by [ADR 0002](0002-identity-transport-and-backends.md). |
| `crates/lsp/` | Language-server client shared by the plugins. Added by [ADR 0002](0002-identity-transport-and-backends.md#3-owners-added-to-adr-0001). |
| `crates/graph-tree-sitter/` | Structural query implementation, extraction pipeline and coverage. Parse and publish through domain contracts. Language plugins supply their grammar-specific rules. |
| `plugins/csharp/`, `plugins/typescript/`, `plugins/go/` | One compiled-in crate per language. Own syntax rules, project selection, backend configuration and language-specific fixtures. |
| `clients/typescript/` | Direct application client for the named-pipe protocol. Keep wire compatibility with the Rust protocol fixtures. |
| `tests/` | Public acceptance fixtures and repository architecture checks. Unit tests live with their owners. |

The composition root injects the store and providers into the application. Dependencies point inward to the contracts. The client links to the protocol and MCP translation only. Graph and language crates neither open the database nor choose a workspace. Language plugins may also use the shared language-server client. The exact allowed Cargo edges are checked by [the workspace guard](../../scripts/check-boundaries.ps1), exercised by `cargo test --workspace --locked`. It checks workspace dependencies, including target-specific, build and dev edges. External crate choice and code-level ownership still require review.

## Contracts the first slice must make observable

- Register an absolute root obtained from the agent or coordinator. Git's common directory groups related checkouts. A separate workspace incarnation identifies the registered checkout. Branch name, repository name and connection do not identify a workspace.
- Separate the durable workspace ID from a client attachment. Acquire a distinct lease on open and release that lease on close. Repeated release is safe. Disconnect releases only leases actually owned by that pipe connection, never an MCP session. Two subagents on the same connection may hold overlapping leases.
- Publish immutable revisions atomically. Keep a reader's revision alive through the request. Bind returned cursors, symbols and edit plans to the scope that produced them. For a removed/replaced checkout or expired revision, return a typed failure before doing work in another scope.
- Store source ranges as half-open byte offsets in the UTF-8 parser input. Keep enough source mapping to convert negotiated LSP positions and preserve the original on-disk encoding and line endings during edits. Include non-ASCII input in conformance tests.
- The daemon owns SQLite writes, subscriptions and process-tree accounting. Query providers return evidence with revision and coverage. A cheap structural answer and a compiler-resolved answer have different guarantees. The edit service alone decides what workspace source is written; it writes through the host's file writer ([ADR 0007](0007-edit-service.md)).

Scaffold packages declare dependencies when a real operation uses them. The allowlist already covers the full design and rejects forbidden edges even in the first implementation ticket.

## Evolution

When a requirement breaks a boundary, update this decision or add a superseding ADR with the reason, affected consumers and a discriminating acceptance case. Add the optional CBM adapter only at the recorded graph gate. Keep all clients on the same public operations through that change.
