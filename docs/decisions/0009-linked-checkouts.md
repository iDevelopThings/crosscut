# ADR 0009 — Linked checkouts: a workspace's graph reaches the source it depends on

Status: **accepted**, 2026-12-27. Extends [ADR 0002](0002-identity-transport-and-backends.md) (what a workspace is, what an edge is) and [ADR 0004](0004-project-configuration.md) (`crosscut.toml`).

## Problem

A project's own checkout is rarely all of its source. A game built on an engine beside it (`../Luma`) names the engine's types in every file, and a CMake project compiles packages fetched into a build directory. A workspace is one checkout, so a search there for an engine type answers a complete nothing, a call into the engine leads nowhere, and the engine's callers in the game cannot be asked for. An agent can open the other checkout as a second workspace, but must know to, and no edge crosses the two.

## Decision

### 1. A link names a checkout

```toml
[links]
# Directories, relative to this checkout's root. Forward slashes; `../` and absolute paths allowed.
checkouts = ["../Luma"]
# Whether to link what the project's build says it uses (§6). True unless set.
detect = true
```

- A link is to a **workspace of its own**: its own repository, revisions, base and watch, shared with every session that opens it and with every project that links it. Nothing of it is copied into the project's view.
- A path that is not there from the checkout's root is looked for from the repository's main checkout, so a worktree elsewhere (`.claude/worktrees/x`) finds the same `../Luma`.
- A path inside a checkout links that checkout. A link to the workspace itself, or to a checkout nested in it, which its view already holds, is dropped.
- Links are followed through: what a linked checkout links is linked too. Each checkout is linked once.
- The daemon opens the links of a workspace when it is first asked something, and lets them go when the workspace's last client does.

### 2. A linked file's path

A linked file is named by its real path relative to the workspace's root, `../Luma/UI/Node.cppm`, or absolute when it is on another drive. It is what a client would open, so an answer needs no other label, and every operation that takes a path of the graph takes it. A handle carries the asking workspace and that path. `WorkspacePath::new` still refuses to leave the root; only the graph's reads accept `WorkspacePath::reaching`, so an edit, a semantic query or an anchor cannot name a linked file.

### 3. What reads links

| Reads links | Reads the workspace alone |
|---|---|
| symbol search and ranked search (its own first), outline, neighbors, traces, a symbol's source, change impact's callers | fan, unreferenced, architecture, index coverage, anchors, every compiler-backed operation, edits |

Text search and a search beneath a directory read a link only when asked for a directory in it.

The links are two adapters over the existing interfaces, `LinkedIndex` over `SymbolIndex` and `LinkedSnapshot` over `Snapshot`, which route a path to its checkout and join what each answers. The edges, the resolver and the readers do not know of links but for one rule:

**A site means only what its checkout can see**: its own definitions and those of the checkouts it links, never those of one that links it. So the engine's calls never lead to the game, whatever the names. Its call of a virtual the game overrides is still among the override's callers ([ADR 0002 §4](0002-identity-transport-and-backends.md#4-what-the-contracts-must-cover)), as that is what it can run.

A **package** (§6) is seen more strictly, since its names are not the project's. It is asked only where no checkout defines the name, or where the site is reached through a type or namespace of one, which also spares most lookups their cost; and a site means one of its definitions only when the scope or the type written there leads to it, or it is outside every type and the name stands alone. A site that says nothing of what it is made through keeps the candidates of checkouts, not of packages.

### 4. Freshness and coverage

- A linked checkout is watched and caught up as the workspace is, under the same bound ([ADR 0006](0006-read-your-own-writes.md)). A package is not watched, as nobody edits it: it is indexed when it is linked, after the checkouts, and again when what named it changes.
- A page after the first reads the links the first page read, each at its revision then. A cursor older than the last 64 first pages is refused, and the call is made again.
- An answer never waits for a link's first index. Until there is one, and while a link's path is missing, the answer carries a gap naming the link.
- Files of a linked checkout with parse errors are one gap per link, with their number.
- `workspace.status` lists the links: path, workspace, whether it is a package, and why one is not read.

### 5. Settings

`[links]` belongs to the core. An unknown key or an empty path fails the pass, as any mistake in a core section does. A path that does not exist does not: a checkout may be cloned before what it depends on.

### 6. Detection

`LanguagePlugin::links` answers, from files of a build beneath the root, the directories the project is built from: each a checkout, or a package its build fetched. What it read is returned too, and nothing is read again until one of those files changes. The C++ plugin reads the newest `CMakeCache.txt`: `<name>_SOURCE_DIR` outside the root is a checkout; one a `FETCHCONTENT_SOURCE_DIR_<name>` names, or beneath `FETCHCONTENT_BASE_DIR`, is a package. A path both declared and detected is what it is declared. A package fetched as an archive has no `.git`; it is linked as a plain directory of its own, though a checkout that ignores it encloses it. A detected path that is missing is left out and said so in status.

## Consequences

- No request or answer changes shape, but for `links` in `workspace.status`.
- A graph call costs a lookup per link beside its own. The callers of a workspace's own definition are looked for only in it, since no link can name it, unless it overrides a link's.
- A linked workspace is registered like an opened one, so its index stays on disk under the same retention.

## Acceptance

`tests/scenarios/cpp/linked_checkouts.json` and `linked_packages.json`, through the daemon:

- a type of the linked checkout is found, outlined and read from the workspace, by name, by path and by handle;
- a call into it leads there; its callers include the workspace's; a trace and an override cross;
- a definition of the workspace is never what the linked checkout's call means;
- an edit in the linked checkout is seen by the next call;
- a link that is missing is a gap, and is read once it is there;
- a worktree elsewhere finds the link from the main checkout;
- a package's member is not what an untyped call means, and is what a typed one does.
