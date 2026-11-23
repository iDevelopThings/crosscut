# ADR 0006 — Read your own writes

Status: **accepted**, 2026-11-21. Amends [ADR 0002 §8](0002-identity-transport-and-backends.md#8-libraries) (how a watch is synchronised) and [ADR 0003 §4](0003-semantic-workers.md#4-contracts) (what a base view's freshness rests on, and when `CheckoutActivity` clears).

## Problem

Agents edit a file with their own tools and query Crosscut in the next breath. A coordinator's subagent works in a fresh worktree, edits, and asks for references to what it just wrote. Today an answer is as fresh as the last pass, and passes run only on `workspace.open` and `workspace.index`. A watcher is planned, but a watcher alone does not close the gap: its events are processed asynchronously and its passes are debounced, so a query that follows an edit by milliseconds (a script, the coordinator, a test) is answered from the revision before it.

The answer does not say so either. A view on its own checkout marks answers partial with `GapReason::CheckoutChanged` when the disk ran ahead of its revision, but that leaves the agent to retry. A view on a base checkout carries no checkout activity at all, because the base never changes ([ADR 0003 §4](0003-semantic-workers.md#4-contracts)). Its overlay comes from the agent's checkout, though, and that does change. A shared C# view would answer from before the edit and call the answer complete.

## Decision

### 1. The promise

On a watched checkout (§3), the first answer of a checkout-scoped read reflects every change to the checkout completed before the daemon received the call. Checkout-scoped reads are symbol search, the graph operations, every semantic operation, and building an edit plan. A change is completed when its writer has closed the file. Writes through a handle still open, or through a mapped view, are not covered. The Windows filesystem may report them only at close, and agents' edit tools close their files.

When the answer cannot keep that promise, it says so:

- **Partial with `GapReason::CheckoutChanged`**: the answer may be older than a change. A retry can help.
- **Partial with `GapReason::CheckoutUnwatched`**: the checkout cannot be watched, so nothing about its freshness is known.

Each gap's `detail` names the cause. A change made while the call runs may or may not be in the answer. The answer still comes from one revision, and a view on its own checkout keeps marking reads from a disk that moved on during the call ([ADR 0003 §4](0003-semantic-workers.md#4-contracts)).

**Paging.** A later page continues at its first page's revision, and freshness is not applied again. A cursor's revision is held for a grace period, so paging survives the passes this ADR makes frequent: 5 minutes after the cursor's last use, at most 8 held cursor revisions per workspace. Past either limit, the oldest cursor's next page is `revision_expired`.

Holding a revision must not hold every revision after it. A pass therefore collects every revision that is neither held nor the latest, not only those below the oldest held one. An overlay version is kept while any retained revision holds it ([ADR 0002 §7](0002-identity-transport-and-backends.md#7-index-storage-details)). A workspace then retains at most its latest revision, the revisions calls are reading, and 8 cursor revisions.

The lifecycle operations and `workspace.status` report what is indexed and make no promise.

### 2. What counts and how it is classified

A change counts when it touches a file that the walk includes or that is one of the checkout's semantic inputs, as `CheckoutActivity` already defines. These do not count:

- changes under the Git directory;
- changes in trees the walk excludes, unless an input names them;
- changes inside a checkout that the walk skips: a nested worktree of the same repository, such as Claude Code's `.claude/worktrees/<name>`, which is its own workspace;
- Crosscut's own cookies (§3).

Changes inside a nested checkout of another repository do count, because the walk includes it.

The service hands the host a `WatchRules` value with the walk's own rules: the `crosscut.toml` walk patterns, the union of the plugins' `SemanticInputs` patterns and generated roots, and the nested checkouts the last walk found. The host combines it with `gix`'s ignore rules. Classification runs on a queue of its own, off the thread that reads the watch handle. That thread only copies events out, so slow classification cannot overflow the handle's buffer.

Some files change what the walk includes or how it reads bytes:

- `.gitignore`, `.gitattributes` and `crosscut.toml`, at any depth;
- the repository's `info/exclude`, `info/attributes`, `info/sparse-checkout` and `config`;
- `core.excludesFile`.

The last two groups may lie outside the watched root: in a linked worktree's common Git directory, or anywhere for `core.excludesFile`. An event for a file of the first group marks a rescan pending. While a rescan is pending, every event counts, since the rules that would classify it may be about to change.

**Repository state files.** The watch does not count changes under the Git directory, and a linked worktree's Git directory lies outside the watch anyway. Some of those files still change the walk or the base:

- the last two groups above;
- `HEAD`, the ref it names and `packed-refs`, which together give `HEAD`'s tree;
- the Git index, but only when the last walk found tracked files under an ignore rule, since only then does the index change what the walk includes.

`Indexer::current` stats these files after every barrier (§4). That is a handful of stats, compared with the sizes and times recorded at the last pass's capture. A changed rule file marks a rescan pending. A moved `HEAD` makes the catch-up a full pass, so the base is chosen again (§4). A call with no counted change therefore still notices a commit, a branch switch or an edit to `info/exclude`.

### 3. A watch and a barrier per checkout

**The watch.** `crates/host` keeps one recursive `ReadDirectoryChangesW` watch per open checkout root, reading the handle itself with overlapped I/O and a 64 KiB buffer ([ADR 0002 §8](0002-identity-transport-and-backends.md#8-libraries) says why not `notify`). The service owns the map from root identity to watch. Every client attached to a checkout shares its watch, which is dropped when the last attachment is released.

Each counted event:

- advances the workspace's **change sequence** at once, before any debouncing;
- adds its path to the next pass's pending paths;
- restarts the background timer. The background pass runs 200 ms after the last counted event, so a burst of saves costs one or two passes.

A timer that fires with no pending paths, no rescan pending and the sequence already indexed (§4) runs nothing.

**When events are lost.**

- **Overflow.** A lost-events signal marks a rescan pending and empties the pending paths. The watch stays live.
- **A watch error.** The host closes the handle, marks a rescan pending, and re-establishes the watch with backoff, up to three attempts. The first pass after that is full. Only a watch that cannot be re-established leaves the checkout unwatched.
- **The root deleted or renamed.** The handle is closed at once, so the watch never keeps a removed worktree's directory open and never blocks recreating a worktree at the same path. The checkout is unwatched, and the registry reports it gone or replaced as it does today. Opening the recreated worktree starts a new watch.

**Ordering.** A checkout's watch is established before its first pass's capture begins, so no edit falls between the two. At the start of every capture, the pass reads the change sequence and takes the pending paths in one atomic step, so an event lands either in this pass or in the next.

**The barrier.** When a call arrives, the service asks the checkout's watch for a barrier. The barrier resolves once every change completed before the call arrived has been delivered and counted. Events on one handle arrive in the order the filesystem reported them. The barrier therefore creates a cookie file and waits for the cookie's own event. This is [Watchman's cookie sync](https://facebook.github.io/watchman/docs/cookies).

- **Location.** The cookie goes in the checkout's Git directory when that lies under the watched root, as a main checkout's `.git` does. Otherwise it goes in the root itself: a linked worktree's `.git` is a file, and its Git directory is outside the watch.
- **Name and lifetime.** The name is `.crosscut-cookie-<daemon pid>-<sequence>`, with one sequence for the whole daemon. The file is created with `FILE_FLAG_DELETE_ON_CLOSE`, so it exists only between create and close and no crash leaves it behind.
- **Not a change.** The host recognises the prefix, so cookies are never classified or counted. A cookie resolves only the barrier that owns its name; another checkout's watch, such as an outer checkout's, ignores it.
- **Coalescing.** A barrier joins a cookie whose create was issued after the call arrived. Otherwise it issues the next one. Calls arriving together on one checkout share one cookie, and a cookie whose create began earlier never serves a later call.
- **Overflow.** A lost-events signal resolves every pending barrier at once, and the rescan it marks sends those calls to a full catch-up (§4).
- **Timeout.** A cookie whose event has not arrived within 1 s fails its barrier. The call answers partial with `CheckoutChanged`, and a rescan is marked pending. After three consecutive timeouts the checkout is unwatched, with that reason, until it is opened again.

**Unwatched checkouts.** A checkout is unwatched in these cases:

- no client has it open, such as a client that kept a workspace ID from an earlier connection and has not opened the checkout on this daemon;
- its watch could not be started or re-established;
- it is on a remote volume. That covers a UNC path, a mapped drive, or a `subst` drive whose target is either; `GetDriveType` reports `DRIVE_REMOTE` for the resolved root, and change notification over SMB is not trusted;
- a cookie cannot be created there.

A call there answers partial with `CheckoutUnwatched` and runs no pass. A full pass would cost a walk on every call (145 ms on GameEngine before any reading), which no read target allows. The gap's `detail` gives the reason and the call that fixes it: for a checkout no client has open, `workspace.open` with its root, which watches it again; otherwise `workspace.index`, which brings it up to date once. `workspace.status` reports it unwatched.

### 4. Catching up

The workspace keeps a **watermark**: the change sequence at which the capture of the last completed pass began. Every completed pass advances it, whether or not it published. A pass that finds nothing changed after a `touch` publishes nothing and still advances the watermark.

Once the barrier passes and the repository state files have been checked (§2), a call compares the change sequence at that moment, its **target**, with the watermark. A rescan or a `HEAD` move that is pending counts as a change past the watermark. When the watermark has reached the target, the call proceeds on the latest revision. Otherwise:

- The call requests a catch-up pass and waits for the watermark to reach its target. A running pass whose capture began before the target cannot satisfy it, so the catch-up starts as soon as that pass ends. Calls that arrive meanwhile join the queued catch-up.
- The catch-up skips the debounce and runs under the interactive class. Extraction slots (`Slots` in the indexer) go to interactive passes first, taking turns by repository. Background passes take the rest, with a guaranteed turn. A catch-up in one repository therefore never waits behind another repository's cold pass. Walking and reading are not yet bounded across passes; that stays with the follow-up "Passes are admitted per workspace, not per machine".
- A waiter that is cancelled or out of time leaves. The pass runs to the end for the others, or as background work when no one is left, since its result is needed anyway.
- **A pass given paths.** When no rescan is pending, a pass re-reads only the pending paths. For a path that is a directory, it walks that subtree, because the watch reports a directory's creation, deletion or rename as one event on the directory. It also stats the rule files of §2. Each path is included or excluded by the walk's own per-path rules. One changed file then costs its read, its extraction and one publication, not a walk of the checkout. Two things make it a full pass instead: a pending rescan, and a `HEAD` whose tree moved. After a commit or a branch switch, the full pass chooses the base again, so the overlay never grows by carrying old changes against an old tree.
- **What publishes.** A pass publishes when a file in the view's map changed bytes. A counted file outside the map changes no revision: under a generated root of a view on its own checkout, for example. When the pass that read it completes, the file reaches views on their own checkouts as a watched-file event. Bytes equal to what was last read cause nothing. The workspace's stat records hold the size, times and hash of such counted files, as they do for walked files. Writes by Crosscut's own processes, such as a server's design-time build writing generated sources, therefore settle instead of looping.
- **Semantic views.** A semantic call's view syncs to the latest revision before its request is sent. A call accepts any revision at or past the one its catch-up produced, and its answer reports the revision the view held when the request ran. Syncing a forked view is an in-memory edit. A view on its own checkout sends the change as a document edit or watched-file event, and may then report loading until its server has reloaded.
- **Bound.** The barrier and the catch-up together are bounded by the call's deadline and by 2 s, whichever is sooner. A call still waiting at the bound answers from the latest revision, partial with `CheckoutChanged`. A large `git checkout` or a new base can take longer, and those answers say so.

**`CheckoutActivity` under the watermark.** `changed_after(revision)` is true when `revision` is older than the latest, when the change sequence is past the watermark, or when a rescan is pending. The service no longer publishes a revision for each counted change. The documentation of `CheckoutActivity` replaces that clause with this rule.

### 5. Writes Crosscut makes

The edit service applies an edit through the indexer:

1. It writes the files.
2. It runs a path pass of them under the edit call.
3. It returns the revision that pass published.

The watch's events for those writes may arrive after the pass captured the files. The next call then runs one more path pass, which finds the same bytes and publishes nothing. An applied edit costs that small pass and never a full one. The edit service adds the written paths to the watch's pending paths, so the catch-up path pass of the call covers them ([ADR 0007 §5](0007-edit-service.md)).

## Contracts

- `host::ChangeWatcher::watch(root, rules: WatchRules, sink)`. `WatchRules` is data built by the service from the project's walk patterns, the plugins' `SemanticInputs`, and the nested checkouts of the last walk. `WatchGuard::set_rules` replaces it after each full walk.
- `host::WatchGuard::barrier(cx) -> Result<(), BarrierError>` resolves as §3 describes. `BarrierError` is one of:
  - `Timeout`;
  - `Lost` (overflow, which resolves the barrier into a rescan);
  - `Unwatched`, with its reason;
  - an interruption of `cx`.
- The guard also reports whether the watch is live.
- `host::ChangeSink::changed` receives classified paths, and `ChangeSink::rescan` receives a reason from §2 or §3.
- In `crates/service`:
  - `Watches` owns the map from root identity to watch, the change sequence and the pending paths.
  - The indexer takes a pass request with its paths (or full) and a class, and keeps the watermark.
  - `Indexer::current(workspace, cx)` returns a held snapshot that satisfies §1, or the latest one with the gap and its detail.
  - Every first page of a checkout-scoped read takes its snapshot from it, so no operation owns a freshness path of its own.
- `ViewSource::Base` still carries no `CheckoutActivity`. A base view's freshness is settled before routing, by `Indexer::current`, and a change during the call is outside the promise. The documentation of `ViewSource` says so.
- The documentation of `CheckoutActivity` (`crates/contracts/src/semantic.rs`) takes the clearing rule of §4.
- `GapReason::CheckoutUnwatched` is added beside `CheckoutChanged`, in the contracts, the wire schema and the TypeScript client's generated types. `CheckoutChanged`'s documentation says it covers every answer that may be older than a change, not only a backend reading the disk.
- `Revisions` collects by the rule of §1, Paging.
- Every gap carries its cause in `CoverageGap::detail`, as gaps already do.

## Consequences

- **Cookies.** A call writes one cookie unless a cookie issued after it arrived is already in flight. It exists for about a millisecond.
  - In a linked worktree, other watchers of the root see that create and delete: an IDE, a dev server.
  - A main checkout's cookie stays inside `.git`.
- **Cost of a query.** A query with nothing to catch up pays for the barrier. One that follows an edit pays for the barrier and a path pass of the changed files.
- **Follow-ups.** Three close with this ADR's step:
  - "Nothing watches a checkout";
  - "The service does not report checkout activity";
  - "A cursor lasts until the next pass that publishes".

  "A pass costs in proportion to the view" narrows: path passes do not walk, and full passes still do.
- **Warming a new worktree.** A coordinator warms a worktree before its first query by calling `workspace.open`, which starts its pass. Opening its semantic views ahead of a query is a management ability the client gains with the semantic service ([plan, milestone 5's Management](../../plan.md#5-delivery-order-and-acceptance-gates)).

## Acceptance

Through the daemon, on the public multi-worktree fixture unless named.

**The promise:**
- A scripted agent loop through the shared MCP connection writes a file defining a new name and searches for it at once, 200 times with no pause. It runs once in a main checkout (cookie in `.git`) and once in a linked worktree (cookie in the root). Every search finds the name and is complete. The run records the revisions collected and the store's growth.
- **Negative controls,** with no production seam.
  - In `crates/host`, a test sink delays each delivery by 50 ms. After a write and a barrier, the sink has seen the write. After the same write without a barrier, it has not.
  - In the daemon, the composition takes a `ChangeWatcher` that delays every delivery by 50 ms. The 200-iteration loop finds every name. In a disposable checkout with `Indexer::current`'s barrier call removed, it misses names.
- A definition through a shared C# view resolves to a method added to a worktree just before the call. This runs in the C# acceptance step on GameEngine.

**Cases:**
- **Touch.** Touching a counted file and then querying twice runs one path pass that publishes nothing. Neither query waits or is partial. The second query runs no pass.
- **Bursts.** 50 edits within 100 ms, then a query: one or two passes ran, and the query saw every edit.
- **Directories and rules.**
  - Renaming a directory of sources moves its definitions.
  - Un-ignoring a directory through `.gitignore` adds its definitions.
  - A `crosscut.toml` edit applies its new walk patterns.
  - Each of these is seen by the next query.
- **Overflow.** An overflow injected through the sink while a barrier is pending resolves the barrier at once. A full catch-up follows, and the answer is complete.
  - The same holds for an overflow injected between the barrier and the catch-up.
  - Afterwards the checkout is still reported as watched.
- **Repository state.** Each of these is seen by the next query. No pass runs before the query, and nothing in the checkout counts as changed:
  - an edit to `info/exclude`;
  - an edit to `core.excludesFile`;
  - a commit;
  - a branch switch.

  After the commit and after the switch, the base is chosen again and the overlay stays within its bound.
- **Worktree lifetime.** A worktree deleted while watched is reported gone. Recreating it at the same path succeeds, and the recreated worktree is watched once opened.
- **Generated files.** A view on its own checkout whose server rewrites a generated file with identical bytes triggers one pass. That pass publishes nothing and sends the view no event, and the rewrite does not repeat.
- **Cookies.** After 1,000 calls with no edits:
  - no pass ran;
  - the sink was handed no cookie path;
  - `git status --porcelain` is unchanged in the main checkout and in a linked worktree.
- **Bounds.**
  - A catch-up held past 2 s answers partial with `CheckoutChanged`.
  - A cancelled waiter leaves while the pass completes and publishes for the other waiter.
  - A dropped cookie event fails the barrier at 1 s and marks a rescan.
  - An unwatched checkout answers `CheckoutUnwatched` without a pass.
- **Isolation.** While eight cold passes run in one repository:
  - a catch-up in another repository finishes within its bound;
  - that repository's warm search stays within its target.

  Walking and reading are not yet bounded across passes, so this holds fully only once the follow-up "Passes are admitted per workspace, not per machine" closes. Until then, the test records the result instead of failing.
- **Paging.**
  - Page two after a publishing pass, within the grace period, continues page one.
  - During the 200-iteration loop, a held cursor keeps the workspace at no more than its latest revision, its held revisions and the cursor's revision. The test asserts the count.
- **Recorded on GameEngine:**
  - the barrier's p95, idle and during a build of the engine;
  - how many overflows that build causes;
  - a search's p95 after a one-file edit;
  - the CPU the watch takes over an idle minute and over the build.

## Risks

- **Overflow during builds.** If a build overflows the watch's 64 KiB buffer, as `obj` and `bin` writes can, every call during the build pays a full pass. A debug-build measurement on a GameEngine clone saw no overflows over a 209 s `dotnet build -m:4`, with a barrier p95 of 453 µs.
- **Undetected misses.** A local filesystem that drops events without reporting an overflow goes undetected.
- **Antivirus.** Scanning may lengthen the cookie's creation. The GameEngine measurement records it.
- **Root-change triggers.** A tool that treats any change in the root as a trigger would rebuild on every query in a linked worktree. If one does, the cookie moves to a Crosscut-owned directory listed in the repository's `info/exclude`. That costs one write to the Git directory.
