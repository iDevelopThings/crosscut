# Direct TypeScript client

The Bun client for the Crosscut daemon's named pipe. Application code such as the agent coordinator uses it both to call the operations and to manage Crosscut itself. It speaks direct mode ([ADR 0002, section 2](../../docs/decisions/0002-identity-transport-and-backends.md#2-transport-and-daemon-lifecycle)): a one-line preamble, then newline-delimited JSON-RPC 2.0. It opens the pipe with `Bun.connect`, starts a missing daemon by running `crosscut daemon start` with `Bun.spawn`, and runs only under Bun.

```ts
import { CrosscutClient, CrosscutError } from "@crosscut/client";

// One client per daemon, kept for the application's lifetime. It holds no connection between
// calls, so the daemon still exits when idle.
const crosscut = new CrosscutClient({
  name: "coordinator",
  crosscut: "C:\\tools\\crosscut.exe", // lets it start the daemon
  // stateDir: defaults to CROSSCUT_HOME, else %LOCALAPPDATA%\crosscut
});

// Managing the daemon.
const status = (await crosscut.status()) ?? (await crosscut.start());
console.log(status.pid, status.version, status.connections, status.calls_running, status.calls_waiting);
const usage = await crosscut.usage();
console.log(usage?.total.resident_bytes, usage?.total.cpu_time_ms, usage?.processes.length);

// Calling the operations.
await using connection = await crosscut.connect();
const workspace = await connection.open("F:\\work\\tracker");
await connection.status(workspace.workspace_id);
try {
  await connection.open("relative\\path");
} catch (error) {
  if (error instanceof CrosscutError && error.is("invalid_root")) console.log(error.data.reason);
}
// Leaving the block closes the connection, which releases its attachments.

await crosscut.stop(); // true once the daemon has exited; false when none was running
```

## Managing the daemon

A `CrosscutClient` names one daemon by its state directory (`stateDir`, and the `pipe` it names, resolved once by the same rules as the Rust crates). Each management call opens a short connection of its own, so the client keeps nothing open; a coordinator that polls more often than the daemon's idle period still keeps it running.

- `status()` resolves with the daemon's protocol, version, process ID, state directory, uptime, idle setting, open connections, calls running on a thread and calls waiting for one, or `undefined` when no daemon runs. The daemon answers it at once, even while a connection's calls hold every thread and every place.
- `usage()` resolves with what the daemon's process tree uses of the machine, or `undefined` when no daemon runs. The tree is every process the daemon started, directly or through others (Git runs, and later language servers and workers), as the job object the daemon runs in records them. Each live process has its ID, its parent when that still runs, its name, its cumulative CPU time in milliseconds, its working set (`resident_bytes`), its private commit (`committed_bytes`) and its I/O, which on Windows counts pipes too. `total` sums them, counting pages shared between processes more than once; `lifetime` keeps the CPU time and I/O of processes that have exited, and counts every process the tree has had, the daemon included. `cpu_count` is the number of logical processors. To show rates, take two samples and divide the growth of `lifetime` (or of one process's counters, by ID) by the growth of `uptime_ms`; requests made while a sample is being taken share the next one, so skip a pair with no growth in `uptime_ms`. `base_checkouts` reports the Crosscut-owned checkouts that semantic workers read, on disk under the state directory. `checkouts` are prepared ones, `held` the prepared ones some view holds and `preparing` those being written or built. `bytes` is what they count against `budget_bytes`: prepared checkouts as last measured (once prepared, again after their last view lets go), preparations by the size of the files they will write, and checkouts waiting to be deleted.
- `start()` starts the daemon unless one runs and resolves with its status. It needs the `crosscut` executable. Starts are safe to race: `crosscut daemon start` ends with one daemon.
- `stop()` asks the daemon to exit and resolves `true` once its process has exited, so its binaries can be replaced, or `false` when none was running. A successor that a bridge or another client starts meanwhile is not waited for. Every connection to it closes.
- `connections()` lists the open connections with each client's name, mode, age and calls running; the asking one is marked `this`.
- `workspaces({ limit, cursor })` lists a page of the live workspaces (50 by default, at most 256; pass `next_cursor` back as `cursor`), each with its identity, its index's revision and pass progress (phase, files walked, read and extracted), when it was last opened, and its attachments by connection and client name. `maintenance().retired_truncated` says when only the oldest retired workspaces are listed. `releaseAttachment(workspaceId, attachmentId)` releases any connection's attachment, for a session that left one behind.
- `maintenance()` reports the scheduler, its last cycle and the retired workspaces awaiting draining, each with when it drains; `runMaintenance()` runs a cycle now and resolves with the status after it.
- `workers(workspaceId?)` lists the language-server workers, of one workspace's views or all: state, failures, load, limits, and each view's project, revision, readiness and checkout. `restartWorker(worker)` restarts one, clearing its failures and reopening its views. `warm(workspaceId)` opens a workspace's semantic views before its first query.
- `usage().memory` is the machine-wide memory budget: its total, what is claimed, claims waiting, and each grant with its helper's label, repository and process. Each process in `usage().processes` that the daemon started as a helper carries its `label`.
- `log(lines?)` gives the log's path and its last lines (100 by default, at most 1000); `config()` gives the settings the daemon runs with and what its environment held for each one it reads.
- `connection.subscribe(onChange)` delivers `crosscut/changed` notifications on that connection: connections, a workspace, an index pass starting or ending with its revision, a worker, a maintenance cycle. Each is sent once what it names is visible to the method that reads it; `lagged` means some were missed. A subscribed connection is a connection, so the daemon does not exit idle while it is open.
- `replaceOtherVersion: true` makes `connect()` ask a daemon of another protocol version to stop, wait for its process to exit, and start or reach one of this client's version. Without it such a daemon refuses with `CrosscutRefusedError`.
- Every method that answers `undefined` when no daemon runs never starts one; the ones that act (`releaseAttachment`, `runMaintenance`, `restartWorker`, `warm`) reject with `DaemonUnavailableError` instead. The management methods are the direct client's alone: they are not MCP tools (`MANAGEMENT_METHODS` lists them).

## Calling the operations

- `connect()` resolves with a `CrosscutConnection` once the daemon accepts it, starting the daemon first when none is listening and the client has `crosscut`. Without it, a missing daemon is `DaemonUnavailableError` (`notRunning` set). A daemon of another protocol version is `CrosscutRefusedError`, carrying the daemon's sentence for the user.
- Calls on one connection run concurrently. A failure is a `CrosscutError`: branch on `error.data.code` or `error.is(code)`, never on the message.
- Aborting a call's `signal` asks the daemon to cancel it. The call then rejects with the daemon's `cancelled` error, or resolves with its result if the daemon had already finished it.
- An error with a null `id` means the daemon could not read a line, which this client never sends. The connection's state is then unknown, so every call fails with that error and the connection closes, releasing its attachments.
- Workspace, attachment and repository IDs are branded strings, so one kind cannot be passed as another. Pass the workspace explicitly to every scoped call.

## Anchors

`connection.createAnchor({ workspace_id, target })` anchors an item to a `file`, a `range` (bytes of a working file) or a `symbol` (`qualified_name` and `language`, a heading included) at the workspace's latest revision. Keep the returned `anchor` object as it is: it holds the repository it was made in, the commit `HEAD` named, `path`, and for a range or symbol the `hash` of its text, which Crosscut computes (`blake3:` and 64 hex digits, BLAKE3 over the bytes with each CR LF read as LF) so a client never hashes text. A range the commit also holds is kept in the commit's coordinates; one over uncommitted text carries `uncommitted`, its shape on its lines, and is found again by its text laid out that way. A name several definitions share is refused, naming each, unless `path` and `ordinal` (its place among those of the name in the file) pick one; `shared_by` says how many share it.

`connection.resolveAnchors({ workspace_id, anchors })` answers, for up to 256 anchors in order, where each is in that workspace now, its uncommitted edits included, so two worktrees answer for their own files:

- `live`: where the changes since its commit put it, its text unchanged, with its `location` now;
- `moved`: its text unchanged but elsewhere: a file renamed (a file added since the commit holding at least half the missing file's lines), a range whose lines were deleted found at another line of its file, a symbol now defined in another file;
- `changed`: its text differs from its hash, with where it is now (a range whose lines the diff still places is changed there, even when another line holds its old text);
- `gone`: its file, its lines or its symbol no longer exist;
- `ambiguous`: several `places` hold it;
- `unlocated`: nothing places it: it was made in another repository, its commit is unknown here and its text is not where it was, or a bound stopped the search. A gap in `coverage` names it, `anchor N` by its place in the request, with the reason.

A file anchor is live while its path exists. A symbol's `location.symbol` has a handle for the graph's other calls. Both are operations (`METHODS` lists them), so an agent calls the same two as the MCP tools `anchor_create` and `anchor_resolve`.
- Checkout discovery, index state and language servers stay in the daemon.

## Types

`src/wire.ts` is generated by `json-schema-to-typescript` from `crates/protocol/contract/wire.schema.json`, which the protocol crate writes from its Rust wire types. After changing those types:

```powershell
$env:CROSSCUT_BLESS = 1; cargo test -p crosscut-protocol --test wire; Remove-Item Env:CROSSCUT_BLESS
cd clients/typescript; bun run generate
```

The generated file states the schema's hash. The ordinary `scripts/check.ps1` fails, without needing Bun, while the schema is stale or `src/wire.ts` was generated from another schema. A hand edit to `src/wire.ts`, or a generator change not yet run, fails the client suite under `-Harness`.

## Checks

`bun install`, then `bun run typecheck` and `bun test`. The tests run the real daemon from `target\debug`, so build the workspace first. `scripts/check.ps1 -Harness` runs all three and requires each client test to pass exactly once. Run it for any change to the client.
