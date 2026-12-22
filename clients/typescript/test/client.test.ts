// The client against the real daemon (`target\debug\crosscutd.exe`, started through the real
// `crosscut daemon start`), plus stand-in daemons for the wire fixtures, refusal and retry. Build the
// workspace first; `scripts/check.ps1` does.

import { afterEach, describe, expect, test } from "bun:test";
import { copyFile, mkdtemp, readdir, rename, rm, mkdir } from "node:fs/promises";
import { tmpdir } from "node:os";
import { dirname, join } from "node:path";

import {
  ConnectionClosedError,
  CrosscutError,
  CrosscutRefusedError,
  DaemonUnavailableError,
  CrosscutClient,
  isAttachmentIdStr,
  isRepositoryIdStr,
  isWorkspaceIdStr,
  type AttachmentIdStr,
  type ClientOptions,
  type DaemonUsage,
  type DefinitionRequest,
  type DiagnosticsRequest,
  type EditPlanIdStr,
  type GeneratedTextRequest,
  type PrepareRenameRequest,
  type HoverRequest,
  type ImplementationsRequest,
  type CallHierarchyRequest,
  type NeighborsRequest,
  type ReferencesRequest,
  type RankSymbolsRequest,
  type SearchSymbolsRequest,
  type SearchTextRequest,
  type SymbolSourceRequest,
  type FileOutlineRequest,
  type IndexCoverageRequest,
  type TracePathsRequest,
  type ChangeImpactRequest,
  type ArchitectureRequest,
  type FanRequest,
  type UnreferencedRequest,
  type WireSymbolKind,
  type WireChange,
  type WireError,
  type WorkspaceIdStr,
} from "../src/index.ts";
import { pipeName, stateDir } from "../src/endpoint.ts";
import { pipeOwner } from "../src/owner.ts";
import { generateWire, OUTPUT_PATH, SCHEMA_PATH } from "../scripts/generate.ts";

const ROOT = Bun.fileURLToPath(new URL("../../../", import.meta.url));
const CROSSCUT = join(ROOT, "target", "debug", "crosscut.exe");
const FIXTURES = join(ROOT, "crates", "protocol", "fixtures");
const SLOW = 60_000;

/** Disposable state directories, each with its daemon stopped after the test. */
const homes: string[] = [];
/** Copies of the build, each removed after the test, once the daemons run from them stopped. */
const installs: string[] = [];
const gates: string[] = [];

async function home(name: string): Promise<string> {
  if (!(await Bun.file(CROSSCUT).exists())) {
    throw new Error(`${CROSSCUT} is missing; build the workspace (cargo build --workspace)`);
  }
  const dir = await mkdtemp(join(tmpdir(), `cc-ts-${name}-`));
  homes.push(dir);
  return dir;
}

afterEach(async () => {
  for (const gate of gates.splice(0)) await Bun.write(gate, "");
  for (const dir of homes.splice(0)) {
    await Bun.$`${CROSSCUT} daemon stop`.env({ ...Bun.env, CROSSCUT_HOME: dir }).quiet().nothrow();
    await rm(dir, { recursive: true, force: true, maxRetries: 5 });
  }
  for (const dir of installs.splice(0)) await rm(dir, { recursive: true, force: true, maxRetries: 5 });
});

/** A daemon a failed test leaves behind ends by itself. */
Bun.env.CROSSCUT_IDLE_EXIT_SECS = "30";

async function repository(parent: string, name: string): Promise<string> {
  const dir = join(parent, name);
  await mkdir(dir, { recursive: true });
  await Bun.$`git init -q ${dir}`.quiet();
  return dir;
}

/**
 * The client of `dir`'s daemon, named `name`. It starts the daemon on demand unless `crosscut`
 * is overridden.
 */
function crosscutOf(dir: string, name = "ts-test", options: Partial<ClientOptions> = {}): CrosscutClient {
  return new CrosscutClient({ name, stateDir: dir, crosscut: CROSSCUT, ...options });
}

/** The client of `dir`'s daemon that never starts one. */
function attached(dir: string, name = "ts-test"): CrosscutClient {
  return new CrosscutClient({ name, stateDir: dir });
}

/** Windows compares paths without regard to case or separator style. */
function samePath(a: string, b: string): boolean {
  const norm = (path: string) => path.replaceAll("/", "\\").replace(/\\+$/, "").toLowerCase();
  return norm(a) === norm(b);
}

async function fixtureError(name: string): Promise<WireError> {
  return (await Bun.file(join(FIXTURES, `${name}.json`)).json()) as WireError;
}

async function rejection(promise: Promise<unknown>): Promise<unknown> {
  try {
    await promise;
  } catch (error) {
    return error;
  }
  throw new Error("the promise resolved");
}

/** A `git` wrapper that holds every run naming `held` until the gate file exists. */
async function gatedGit(dir: string, held: string) {
  const bin = join(dir, "gated-git");
  await mkdir(join(bin, "held"), { recursive: true });
  const real = Bun.which("git");
  if (!real) throw new Error("git is not on PATH");
  const gate = join(bin, "gate");
  gates.push(gate);
  await Bun.write(
    join(bin, "git.cmd"),
    [
      "@echo off",
      `echo %* | findstr /C:"${held}" >nul`,
      `if not errorlevel 1 if not exist "%~dp0gate" (`,
      `powershell.exe -NoProfile -NonInteractive -Command "New-Item -ItemType File -Path ('%~dp0held\\' + [guid]::NewGuid()) | Out-Null; while (-not (Test-Path -LiteralPath '%~dp0gate')) { Start-Sleep -Milliseconds 20 }"`,
      `)`,
      `"${real}" %*`,
      `exit /b %ERRORLEVEL%`,
      "",
    ].join("\r\n"),
  );
  return {
    script: join(bin, "git.cmd"),
    open: () => Bun.write(gate, ""),
    async waitHeld(count: number) {
      const deadline = Date.now() + 20_000;
      while ((await readdir(join(bin, "held"))).length < count) {
        if (Date.now() > deadline) throw new Error("the held Git never started");
        await Bun.sleep(10);
      }
    },
  };
}

/** Waits until the daemon has no call: every call's work, cancelled or not, has stopped. */
async function callsStopped(client: CrosscutClient) {
  const deadline = Date.now() + 20_000;
  for (;;) {
    const status = await client.status();
    if (status?.calls_running === 0 && status.calls_waiting === 0) return;
    if (Date.now() > deadline) throw new Error(`calls never stopped: ${JSON.stringify(status)}`);
    await Bun.sleep(20);
  }
}

/**
 * A stand-in daemon on the pipe of `dir`: accepts the preamble, records each request and
 * answers it with `answer`, or with nothing when that returns `undefined`. `answer` may call
 * `end` to close the connection after its reply.
 */
function standIn(dir: string, answer: (request: Record<string, unknown>, end: () => void) => unknown) {
  const requests: Record<string, unknown>[] = [];
  const connections = new WeakMap<object, { partial: string; accepted: boolean }>();
  const server = Bun.listen({
    unix: pipeName(dir),
    socket: {
      data(socket, bytes) {
        let state = connections.get(socket);
        if (!state) connections.set(socket, (state = { partial: "", accepted: false }));
        state.partial += new TextDecoder().decode(bytes);
        let newline: number;
        while ((newline = state.partial.indexOf("\n")) >= 0) {
          const line = state.partial.slice(0, newline);
          state.partial = state.partial.slice(newline + 1);
          if (!state.accepted) {
            state.accepted = true;
            socket.write(`${JSON.stringify({ crosscut: 1 })}\n`);
            continue;
          }
          const request = JSON.parse(line) as Record<string, unknown>;
          requests.push(request);
          let end = false;
          const reply = answer(request, () => (end = true));
          if (reply !== undefined) socket.write(`${JSON.stringify(reply)}\n`);
          if (end) socket.end();
        }
      },
    },
  });
  return { requests, stop: () => server.stop(true) };
}

async function fixture(name: string): Promise<unknown> {
  return Bun.file(join(FIXTURES, `${name}.json`)).json();
}

/** Waits until `done` holds, polling. */
async function until(what: string, done: () => boolean | Promise<boolean>, waitMs = 20_000) {
  const deadline = Date.now() + waitMs;
  while (!(await done())) {
    if (Date.now() > deadline) throw new Error(`timed out waiting for ${what}`);
    await Bun.sleep(20);
  }
}

/**
 * A copy of this build's `crosscut.exe` and `crosscutd.exe`, as an install the user runs,
 * inside the target directory; returns its `crosscut.exe`.
 */
async function install(name: string): Promise<string> {
  const dir = join(ROOT, "target", "client-installs", `${name}-${process.pid}`);
  installs.push(dir);
  await rm(dir, { recursive: true, force: true });
  await mkdir(dir, { recursive: true });
  for (const exe of ["crosscut.exe", "crosscutd.exe"]) {
    await copyFile(join(ROOT, "target", "debug", exe), join(dir, exe));
  }
  return join(dir, "crosscut.exe");
}

/**
 * A new build put in place of the install of `crosscut`, as `scripts/install.ps1` does:
 * Windows lets a running executable be renamed aside but not overwritten.
 */
async function reinstall(crosscut: string): Promise<void> {
  for (const exe of [crosscut, join(dirname(crosscut), "crosscutd.exe")]) {
    const bytes = await Bun.file(exe).bytes();
    await rename(exe, `${exe}.old`);
    await Bun.write(exe, bytes);
  }
}

/** Starts the daemon of `dir` through the real CLI, with extra environment. */
async function startWithEnv(dir: string, env: Record<string, string>) {
  await Bun.$`${CROSSCUT} daemon start`.env({ ...Bun.env, CROSSCUT_HOME: dir, ...env }).quiet();
}

describe("wire contract", () => {
  test("state directories match the protocol's fixture", async () => {
    const path = join(ROOT, "crates", "protocol", "contract", "state_dirs.json");
    const cases = (await Bun.file(path).json()) as {
      crosscut_home: string | null;
      local_app_data: string | null;
      state_dir: string | null;
    }[];
    expect(cases.length).toBeGreaterThan(0);
    for (const { crosscut_home, local_app_data, state_dir } of cases) {
      const env: Record<string, string> = {};
      if (crosscut_home !== null) env.CROSSCUT_HOME = crosscut_home;
      if (local_app_data !== null) env.LOCALAPPDATA = local_app_data;
      let resolved: string | null;
      try {
        resolved = stateDir(env);
      } catch {
        resolved = null;
      }
      expect({ env, resolved }).toEqual({ env, resolved: state_dir });
    }
  });

  test("pipe names match the protocol's fixture", async () => {
    const cases = (await Bun.file(join(ROOT, "crates", "protocol", "contract", "pipe_names.json")).json()) as {
      state_dir: string;
      pipe: string;
    }[];
    expect(cases.length).toBeGreaterThan(0);
    for (const { state_dir, pipe } of cases) expect(pipeName(state_dir)).toBe(pipe);
  });

  test("the generated wire types match the protocol's schema", async () => {
    const generated = await generateWire(await Bun.file(SCHEMA_PATH).text());
    expect(generated).toBe(await Bun.file(OUTPUT_PATH).text());
  });

  test("each schema definition is one generated type, and an open set keeps its words", async () => {
    const schema = JSON.parse(await Bun.file(SCHEMA_PATH).text()) as { $defs: object };
    const defs = new Set(Object.keys(schema.$defs));
    const generated = await generateWire(await Bun.file(SCHEMA_PATH).text());
    const exported = [...generated.matchAll(/^export (?:interface|type) (\w+)/gm)].map((m) => m[1]!);
    // A copy of a definition is its name with a number after it, such as `WireRange1`.
    const copies = exported.filter((name) => !defs.has(name) && defs.has(name.replace(/\d+$/, "")));
    expect(copies).toEqual([]);
    // Were `WireSymbolKind` widened to `string`, extracting a word would give `never`, and
    // this would not compile.
    const method: Extract<WireSymbolKind, "method"> = "method";
    const request: SearchSymbolsRequest["kinds"] = [method, "type_parameter"];
    expect(request).toHaveLength(2);
  });
});

describe("the real daemon", () => {
  test(
    "starts the daemon on demand and serves open, status and release",
    async () => {
      const dir = await home("lifecycle");
      const repo = await repository(dir, "repo");
      await using client = await crosscutOf(dir).connect();
      const opened = await client.open(repo);
      expect(isWorkspaceIdStr(opened.workspace_id)).toBe(true);
      expect(isAttachmentIdStr(opened.attachment_id)).toBe(true);
      expect(isRepositoryIdStr(opened.repository_id)).toBe(true);
      expect(samePath(opened.root, repo)).toBe(true);
      expect(opened.checkout_kind).toBe("primary");

      const status = await client.status(opened.workspace_id);
      expect(status.attachments).toBe(1);
      expect(status.repository_id).toBe(opened.repository_id);

      expect(await client.release(opened.workspace_id, opened.attachment_id)).toEqual({ released: true });
      expect(await client.release(opened.workspace_id, opened.attachment_id)).toEqual({ released: false });
      expect((await client.status(opened.workspace_id)).attachments).toBe(0);
    },
    SLOW,
  );

  test(
    "concurrent first clients start one daemon and each is served",
    async () => {
      const dir = await home("race");
      const repo = await repository(dir, "repo");
      const clients = await Promise.all(
        [0, 1, 2, 3].map((n) => crosscutOf(dir, `ts-race-${n}`).connect()),
      );
      const opened = await Promise.all(clients.map((client) => client.open(repo)));
      expect(new Set(opened.map((o) => o.workspace_id)).size).toBe(1);
      expect(new Set(opened.map((o) => o.attachment_id)).size).toBe(4);
      expect((await clients[0]!.status(opened[0]!.workspace_id)).attachments).toBe(4);
      await Promise.all(clients.map((client) => client.close()));
      const log = await Bun.file(join(dir, "daemon.log")).text();
      const listening = log
        .split(/\r?\n/)
        .filter((line) => line.startsWith("crosscutd ") && line.includes(": listening on"));
      expect(listening).toHaveLength(1);
      // Each connection's check of who serves the pipe leaves nothing in the log.
      expect(log).not.toContain("refused a connection");
    },
    SLOW,
  );

  test("a pipe served by another account is refused before anything is sent", () => {
    // `InitShutdown` is served by `wininit`, which runs as SYSTEM on every Windows machine: a
    // pipe another account created, as a squatter's would be.
    const pipe = "\\\\.\\pipe\\InitShutdown";
    // One call, checked twice: a second call can find the system's pipe with no free instance
    // and answer `busy` before it learns the owner.
    let refused: unknown;
    try {
      pipeOwner(pipe);
    } catch (error) {
      refused = error;
    }
    expect(refused).toBeInstanceOf(DaemonUnavailableError);
    expect((refused as Error).message).toMatch(/does not run as you/);
    expect(pipeOwner("\\\\.\\pipe\\crosscut-no-such-daemon")).toBe("missing");
  });

  test(
    "a failure rejects with the typed error the protocol's fixtures define",
    async () => {
      const dir = await home("errors");
      await using client = await crosscutOf(dir).connect();

      const relative = await rejection(client.open("relative\\path"));
      expect(relative).toBeInstanceOf(CrosscutError);
      const error = relative as CrosscutError;
      expect(error.rpcCode).toBe(-32000);
      expect(error.data).toEqual({ code: "invalid_root", reason: "not_absolute" });
      if (!error.is("invalid_root")) throw new Error("not narrowed");
      expect(error.data.reason).toBe("not_absolute");

      // The same serialized error the Rust fixtures pin, from the real daemon.
      const unknown = await fixtureError("error_unknown_workspace");
      const missing = (await rejection(
        client.status((unknown.data as { workspace_id: WorkspaceIdStr }).workspace_id),
      )) as CrosscutError;
      expect(missing).toBeInstanceOf(CrosscutError);
      expect({ code: missing.rpcCode, message: missing.message, data: missing.data }).toEqual(unknown);

      // The connection keeps serving after failures.
      const malformed = (await rejection(
        client.call("workspace.status", { workspace_id: "not-an-id" as WorkspaceIdStr }),
      )) as CrosscutError;
      expect(malformed.rpcCode).toBe(-32602);
      expect(malformed.code).toBe("invalid_argument");
    },
    SLOW,
  );

  test(
    "an aborted call is cancelled by the daemon while the connection's other calls carry on",
    async () => {
      const dir = await home("abort");
      const held = await repository(dir, "held-repo");
      const free = await repository(dir, "free-repo");
      const git = await gatedGit(dir, "held-repo");
      await startWithEnv(dir, { CROSSCUT_GIT: git.script });
      const crosscut = attached(dir);
      await using client = await crosscut.connect();

      const controller = new AbortController();
      const slow = rejection(client.open(held, { signal: controller.signal }));
      await git.waitHeld(1);
      controller.abort();
      const cancelled = await Promise.race([slow, Bun.sleep(5_000).then(() => "still waiting")]);
      expect(cancelled).toBeInstanceOf(CrosscutError);
      expect((cancelled as CrosscutError).data).toEqual({ code: "cancelled" });

      // Git is still held, and the connection serves another repository meanwhile.
      const other = await client.open(free);
      expect(samePath(other.root, free)).toBe(true);

      // Released, the cancelled open's work ends without attaching: once the daemon runs no
      // call at all, the only attachment is the next open's.
      await git.open();
      await callsStopped(crosscut);
      const after = await client.open(held);
      expect((await client.status(after.workspace_id)).attachments).toBe(1);

      // A signal aborted before the call rejects with its reason without a request.
      const early = new AbortController();
      early.abort(new Error("not wanted"));
      expect(await rejection(client.open(free, { signal: early.signal }))).toEqual(new Error("not wanted"));
    },
    SLOW,
  );

  test(
    "closing fails pending calls and the daemon releases the connection's attachments",
    async () => {
      const dir = await home("close");
      const held = await repository(dir, "held-repo");
      const repo = await repository(dir, "repo");
      const git = await gatedGit(dir, "held-repo");
      await startWithEnv(dir, { CROSSCUT_GIT: git.script });
      const leaving = await attached(dir, "ts-leaving").connect();
      await using staying = await attached(dir, "ts-staying").connect();

      const opened = await leaving.open(repo);
      const mine = await staying.open(repo);
      expect((await staying.status(opened.workspace_id)).attachments).toBe(2);

      const pending = rejection(leaving.open(held));
      await git.waitHeld(1);
      await leaving.close();
      expect(await pending).toBeInstanceOf(ConnectionClosedError);
      expect(await rejection(leaving.status(opened.workspace_id))).toBeInstanceOf(ConnectionClosedError);

      // Only the closed connection's attachment is released, and at once.
      const deadline = Date.now() + 2_000;
      while ((await staying.status(opened.workspace_id)).attachments !== 1) {
        if (Date.now() > deadline) throw new Error("the closed connection's attachment was kept");
        await Bun.sleep(20);
      }
      expect(await staying.release(mine.workspace_id, mine.attachment_id)).toEqual({ released: true });
    },
    SLOW,
  );

  test(
    "a client checks, measures, starts and stops the daemon of its state directory",
    async () => {
      const dir = await home("manage");
      const crosscut = crosscutOf(dir, "ts-manager");
      expect(samePath(crosscut.stateDir, dir)).toBe(true);
      expect(crosscut.pipe).toBe(pipeName(dir));
      expect(await crosscut.status()).toBeUndefined();
      expect(await crosscut.usage()).toBeUndefined();
      expect(await crosscut.stop()).toBe(false);

      const started = await crosscut.start();
      expect(started.protocol).toBe(1);
      expect(started.version.length).toBeGreaterThan(0);
      expect(samePath(started.state_dir, dir)).toBe(true);
      expect(started.idle_exit_secs).toBe(30);
      expect(started.connections).toBe(1);
      expect(started.calls_running).toBe(0);
      expect(started.calls_waiting).toBe(0);
      expect(process.kill(started.pid, 0)).toBe(true);

      // Starting again finds the running daemon; a held connection shows in its status, and
      // the client itself holds none between calls.
      expect((await crosscut.start()).pid).toBe(started.pid);
      const held = await attached(dir, "ts-held").connect();
      // Seen from another client: the held connection and that client's own. A connection
      // kept by the managing client would make three.
      const status = await crosscutOf(dir, "ts-observer").status();
      expect(status?.pid).toBe(started.pid);
      expect(status?.connections).toBe(2);

      // The usage names the daemon first, and its totals are the sums.
      const usage = (await crosscut.usage()) as DaemonUsage;
      expect(usage.processes[0]?.pid).toBe(started.pid);
      expect(usage.processes[0]?.parent_pid).toBeNull();
      expect(usage.processes[0]!.resident_bytes).toBeGreaterThan(0);
      expect(usage.cpu_count).toBeGreaterThanOrEqual(1);
      expect(usage.total.processes).toBe(usage.processes.length);
      expect(usage.total.resident_bytes).toBe(usage.processes.reduce((sum, p) => sum + p.resident_bytes, 0));
      expect(usage.uptime_ms).toBeGreaterThan(0);
      expect(usage.lifetime.processes_started).toBeGreaterThanOrEqual(usage.processes.length);

      // Stopping waits for the process to end and closes every connection.
      expect(await crosscut.stop()).toBe(true);
      await held.closed;
      expect(await rejection(held.status("ws_00000000000000000000000000000001" as WorkspaceIdStr))).toBeInstanceOf(
        ConnectionClosedError,
      );
      expect(() => process.kill(started.pid, 0)).toThrow();
      expect(await crosscut.status()).toBeUndefined();
    },
    SLOW,
  );

  test(
    "a helper's usage is counted under the daemon while it runs",
    async () => {
      const dir = await home("usage");
      const held = await repository(dir, "held-repo");
      const git = await gatedGit(dir, "held-repo");
      await startWithEnv(dir, { CROSSCUT_GIT: git.script });
      const crosscut = attached(dir);
      await using client = await crosscut.connect();
      const opening = client.open(held);
      await git.waitHeld(1);
      const usage = (await crosscut.usage()) as DaemonUsage;
      const daemon = usage.processes[0]!;
      const helpers = usage.processes.filter((p) => p.parent_pid === daemon.pid);
      expect(helpers.length).toBeGreaterThanOrEqual(1);
      await git.open();
      await opening;
    },
    SLOW,
  );

  test(
    "a user sees each workspace's attachments by connection and client and releases another session's",
    async () => {
      const dir = await home("list");
      const repo = await repository(dir, "repo");
      const crosscut = attached(dir, "ts-user");
      expect(await crosscut.workspaces()).toBeUndefined();
      await using alpha = await crosscutOf(dir, "ts-alpha").connect();
      await using beta = await attached(dir, "ts-beta").connect();
      const a = await alpha.open(repo);
      const b = await beta.open(repo);
      await alpha.index(a.workspace_id);

      const entry = (await crosscut.workspaces())!.workspaces.find((w) => w.workspace_id === a.workspace_id)!;
      expect(entry.repository_id).toBe(a.repository_id);
      expect(samePath(entry.root, repo)).toBe(true);
      expect(entry.last_opened_at_ms).toBeGreaterThan(0);
      expect(entry.index?.running).toBe(false);
      expect(entry.index?.revision).toBeTruthy();
      expect(entry.attachments.map((x) => [x.client, x.attachment_id])).toEqual([
        ["ts-alpha", a.attachment_id],
        ["ts-beta", b.attachment_id],
      ]);

      // The connections name the same clients; the asking one is marked.
      const connections = (await crosscut.connections())!.connections;
      const beta_ = entry.attachments[1]!;
      expect(connections.find((c) => c.client === "ts-beta")?.connection_id).toBe(beta_.connection_id);
      expect(connections.filter((c) => c.this).map((c) => c.client)).toEqual(["ts-user"]);
      expect(connections.every((c) => c.mode === "direct")).toBe(true);

      // The user releases the other session's attachment; its own stays.
      expect(await crosscut.releaseAttachment(a.workspace_id, b.attachment_id)).toBe(true);
      expect(await crosscut.releaseAttachment(a.workspace_id, b.attachment_id)).toBe(false);
      const after = (await crosscut.workspaces())!.workspaces.find((w) => w.workspace_id === a.workspace_id)!;
      expect(after.attachments.map((x) => x.client)).toEqual(["ts-alpha"]);
      expect((await alpha.status(a.workspace_id)).attachments).toBe(1);
    },
    SLOW,
  );

  test(
    "a subscriber is told of connections, workspaces and index passes once each is visible",
    async () => {
      const dir = await home("subscribe");
      const repo = await repository(dir, "repo");
      const crosscut = crosscutOf(dir, "ts-watcher");
      await using watcher = await crosscut.connect();
      const changes: WireChange[] = [];
      await watcher.subscribe((change) => changes.push(change));

      await using other = await attached(dir, "ts-other").connect();
      await until("the connection change", () => changes.some((c) => c.kind === "connections"));
      expect((await crosscut.connections())!.connections.map((c) => c.client)).toContain("ts-other");

      const opened = await other.open(repo);
      await until("the workspace change", () =>
        changes.some((c) => c.kind === "workspace" && c.workspace_id === opened.workspace_id),
      );
      await until("the end of the open's pass", () =>
        changes.some((c) => c.kind === "index" && c.workspace_id === opened.workspace_id && !c.running),
      );
      const ended = [...changes].reverse().find((c) => c.kind === "index" && !c.running) as Extract<WireChange, { kind: "index" }>;
      // What the notification names is already what the status reads.
      const status = await other.status(opened.workspace_id);
      expect(ended.revision).toBeTruthy();
      expect(status.index?.revision).toBe(ended.revision!);
      expect(
        changes.some((c) => c.kind === "index" && c.workspace_id === opened.workspace_id && c.running),
      ).toBe(true);

      const before = changes.length;
      await other.release(opened.workspace_id, opened.attachment_id);
      await until("the release's change", () =>
        changes
          .slice(before)
          .some((c) => c.kind === "workspace" && c.workspace_id === opened.workspace_id),
      );
      expect(changes.some((c) => c.kind === "lagged")).toBe(false);
    },
    SLOW,
  );

  test(
    "the daemon reports the configuration its environment set, its memory budget and its log's tail",
    async () => {
      const dir = await home("config");
      expect(await attached(dir).config()).toBeUndefined();
      expect(await attached(dir).log()).toBeUndefined();
      await startWithEnv(dir, { CROSSCUT_MEMORY_BUDGET_GIB: "3" });
      const crosscut = attached(dir, "ts-config");

      const config = (await crosscut.config())!;
      expect(samePath(config.state_dir, dir)).toBe(true);
      expect(config.idle_exit_secs).toBe(30);
      expect(config.memory_budget_bytes).toBe(3 * 2 ** 30);
      const setting = (name: string) => config.environment.find((s) => s.name === name);
      expect(setting("CROSSCUT_MEMORY_BUDGET_GIB")?.value).toBe("3");
      expect(setting("CROSSCUT_IDLE_EXIT_SECS")?.value).toBe("30");
      expect(setting("CROSSCUT_HOME")?.meaning.length).toBeGreaterThan(0);

      const usage = (await crosscut.usage())!;
      expect(usage.memory.total_bytes).toBe(3 * 2 ** 30);
      expect(usage.memory.claimed_bytes).toBe(usage.memory.grants.reduce((sum, g) => sum + g.bytes, 0));

      const log = (await crosscut.log(1000))!;
      expect(log.exists).toBe(true);
      expect(samePath(log.path, join(dir, "daemon.log"))).toBe(true);
      expect(log.size_bytes).toBeGreaterThan(0);
      expect(log.lines.some((line) => line.includes(": listening on"))).toBe(true);
      // Only the last line, and the tail says whether more came before it.
      const last = (await crosscut.log(1))!;
      expect(last.lines).toEqual([log.lines.at(-1)!]);
      expect(last.truncated).toBe(log.lines.length > 1);
      expect(log.truncated).toBe(false);
    },
    SLOW,
  );

  test(
    "maintenance runs on demand and reports a retired workspace awaiting draining",
    async () => {
      const dir = await home("maintain");
      let repo = await repository(dir, "repo");
      const crosscut = crosscutOf(dir, "ts-maintainer");
      const first = await crosscut.connect();
      const opened = await first.open(repo);
      await first.close();

      // Another directory at the same root replaces the workspace, which retires it.
      await rm(repo, { recursive: true, force: true, maxRetries: 5 });
      repo = await repository(dir, "repo");
      await using client = await attached(dir).connect();
      const replaced = (await rejection(client.status(opened.workspace_id))) as CrosscutError;
      expect(replaced.code).toBe("workspace_replaced");

      const status = (await crosscut.maintenance())!;
      expect(status.scheduled).toBe(true);
      const retired = status.retired.find((r) => r.workspace_id === opened.workspace_id)!;
      expect(retired.repository_id).toBe(opened.repository_id);
      expect(samePath(retired.root, repo)).toBe(true);
      expect(retired.drain_after_ms - retired.retired_at_ms).toBe(30 * 24 * 60 * 60 * 1000);

      const ran = await crosscut.runMaintenance();
      expect(ran.cycles).toBeGreaterThan(status.cycles);
      expect(ran.last_cycle?.failure ?? null).toBeNull();
      expect(ran.last_ended_at_ms).toBeGreaterThan(0);
      expect((await crosscut.maintenance())!.cycles).toBe(ran.cycles);
    },
    SLOW,
  );

  test(
    "an application anchors a symbol and a range, and resolves them after the code moves",
    async () => {
      const dir = await home("anchors");
      const repo = await repository(dir, "repo");
      const before = "package shapes\n\nfunc Area(s float64) float64 { return s * s }\n\nfunc Side() float64 { return 1 }\n";
      await Bun.write(join(repo, "go.mod"), "module example.com/anchors\n\ngo 1.22\n");
      await Bun.write(join(repo, "shapes.go"), before);
      // Git checks the commit out with CR LF, as on a machine with core.autocrlf; the working
      // file an agent writes has LF.
      await Bun.$`git -C ${repo} config core.autocrlf true`.quiet();
      await Bun.$`git -C ${repo} add -A`.quiet();
      await Bun.$`git -C ${repo} -c user.name=t -c user.email=t@example.com commit -q -m base`.quiet();
      const checkedOut = before.replaceAll("\n", "\r\n");
      await using client = await crosscutOf(dir, "ts-coordinator").connect();
      const { workspace_id } = await client.open(repo);
      await client.index(workspace_id);

      const symbol = await client.createAnchor({
        workspace_id,
        target: { kind: "symbol", qualified_name: "Area", language: "go" },
      });
      expect(symbol.anchor).toMatchObject({ kind: "symbol", path: "shapes.go", name: "Area", ordinal: 0 });
      expect(symbol.shared_by).toBe(1);
      expect(symbol.location.symbol?.name).toBe("Area");
      const side = before.indexOf("func Side");
      const range = await client.createAnchor({
        workspace_id,
        target: { kind: "range", path: "shapes.go", range: { start: side, end: before.length } },
      });
      // Kept in the commit's coordinates, which its CR LF lines shift. Crosscut hashes the text;
      // the client only keeps what it is given.
      expect(range.anchor).toMatchObject({
        kind: "range",
        range: { start: checkedOut.indexOf("func Side"), end: checkedOut.length },
      });
      expect("uncommitted" in range.anchor).toBe(false);
      if (range.anchor.kind !== "range") throw new Error("not a range");
      expect(range.anchor.hash).toMatch(/^blake3:[0-9a-f]{64}$/);
      expect(range.anchor.commit).toMatch(/^[0-9a-f]{40}$/);

      // A line inserted above and Area's body edited, uncommitted.
      const after = before.replace("package shapes\n", "package shapes\n\n// Shapes.\n").replace("s * s", "s * s * 1");
      await Bun.write(join(repo, "shapes.go"), after);
      await client.index(workspace_id);
      const resolved = await client.resolveAnchors({ workspace_id, anchors: [symbol.anchor, range.anchor] });
      expect(resolved.anchors.map((a) => a.status)).toEqual(["changed", "live"]);
      const live = resolved.anchors[1]!;
      if (live.status !== "live") throw new Error("not live");
      expect(live.location.range).toEqual({ start: after.indexOf("func Side"), end: after.length });
      expect(live.location.lines).toEqual({ first: 7, last: 7 });
      expect(resolved.coverage.complete).toBe(true);
    },
    SLOW,
  );

  test(
    "a daemon asked by a client of another version to replace itself refuses with its process and exits",
    async () => {
      const dir = await home("replaced");
      const crosscut = crosscutOf(dir, "ts-current");
      const { pid } = await crosscut.start();
      const replies: string[] = [];
      const socket = await Bun.connect({
        unix: pipeName(dir),
        socket: { data: (_socket, bytes) => void replies.push(new TextDecoder().decode(bytes)) },
      });
      socket.write(`${JSON.stringify({ crosscut: 0, mode: "direct", client: "ts-old", replace: true })}\n`);
      await until("the refusal", () => replies.join("").includes("\n"));
      const reply = JSON.parse(replies.join("").trim());
      expect(reply).toMatchObject({ crosscut: 1, pid, stopping: true });
      expect(reply.refused).toContain("0");
      await until("the replaced daemon's exit", () => {
        try {
          process.kill(pid, 0);
          return false;
        } catch {
          return true;
        }
      });
      // A client of the same version that asks to replace is simply served.
      const again = crosscutOf(dir, "ts-current", { replaceOtherVersion: true });
      const restarted = await again.start();
      expect(restarted.pid).not.toBe(pid);
      await using connection = await again.connect();
      expect((await again.status())?.pid).toBe(restarted.pid);
      await connection.close();
    },
    SLOW,
  );

  test(
    "a client replaces a daemon of another install once its crosscut changes, and leaves its own build's alone",
    async () => {
      const dir = await home("install");
      const older = await install("older");
      const current = await install("current");
      const exited = (pid: number) => () => {
        try {
          process.kill(pid, 0);
          return false;
        } catch {
          return true;
        }
      };
      // A daemon started from an older install, which Lathe's client does not run.
      await Bun.$`${older} daemon start`.env({ ...Bun.env, CROSSCUT_HOME: dir }).quiet();
      const first = (await attached(dir).status())!.pid;

      // The client's first connection replaces it with its own install's.
      const lathe = crosscutOf(dir, "ts-lathe", { crosscut: current });
      // Two first connections at once share the client's one run.
      const [held, twin] = await Promise.all([lathe.connect(), lathe.connect()]);
      const second = (await attached(dir).status())!.pid;
      expect((await attached(dir).status())!.connections).toBe(3);
      await twin.close();
      expect(second).not.toBe(first);
      await until("the replaced daemon's exit", exited(first));
      // Later connections run nothing: the same daemon serves them.
      await (await lathe.connect()).close();
      // Another client of the same install leaves its build's daemon alone.
      await (await crosscutOf(dir, "ts-other", { crosscut: current }).connect()).close();
      expect((await attached(dir).status())!.pid).toBe(second);

      // An install rewrites the files the daemon runs from: the client's next connection
      // replaces the daemon, and its connection to the old one closes.
      await reinstall(current);
      await using next = await lathe.connect();
      const third = (await attached(dir).status())!.pid;
      expect(third).not.toBe(second);
      await held.closed;
      expect(await rejection(held.status("ws_00000000000000000000000000000001" as WorkspaceIdStr))).toBeInstanceOf(
        ConnectionClosedError,
      );
      await until("the rewritten install's old daemon's exit", exited(second));
      expect((await lathe.status())?.connections).toBe(2);
    },
    SLOW,
  );

  test(
    "starting needs the crosscut executable",
    async () => {
      const dir = await home("no-exe");
      const error = await rejection(attached(dir).start());
      expect(error).toBeInstanceOf(DaemonUnavailableError);
      expect(await attached(dir).status()).toBeUndefined();
    },
    SLOW,
  );
});

describe("stand-in daemons", () => {
  test("requests and results are the protocol's serialized fixtures", async () => {
    const dir = await home("fixtures");
    const pairs: [string, string][] = [
      ["workspace.open", "workspace_open.response"],
      ["workspace.status", "workspace_status.response"],
      ["workspace.release", "workspace_release.response"],
      ["workspace.index", "workspace_index.response"],
      ["graph.search_symbols", "graph_search_symbols.response"],
      ["graph.file_outline", "graph_file_outline.response"],
      ["graph.index_coverage", "graph_index_coverage.response"],
      ["graph.neighbors", "graph_neighbors.response"],
      ["graph.trace_paths", "graph_trace_paths.response"],
      ["graph.change_impact", "graph_change_impact.response"],
      ["graph.architecture", "graph_architecture.response"],
      ["graph.fan", "graph_fan.response"],
      ["graph.unreferenced", "graph_unreferenced.response"],
      ["graph.symbol_source", "graph_symbol_source.response"],
      ["graph.search_text", "graph_search_text.response"],
      ["graph.rank_symbols", "graph_rank_symbols.response"],
      ["semantic.definition", "semantic_definition.response"],
      ["semantic.references", "semantic_references.response"],
      ["semantic.diagnostics", "semantic_diagnostics.response"],
      ["semantic.generated_text", "semantic_generated_text.response"],
      ["semantic.hover", "semantic_hover.response"],
      ["semantic.implementations", "semantic_implementations.response"],
      ["semantic.call_hierarchy", "semantic_call_hierarchy.response"],
      ["semantic.prepare_rename", "semantic_prepare_rename.response"],
      ["edit.apply", "edit_apply.response"],
      ["daemon.status", "daemon_status.response"],
      ["daemon.usage", "daemon_usage.response"],
    ];
    const responses = new Map<string, unknown>();
    for (const [method, response] of pairs) responses.set(method, await fixture(response));
    const server = standIn(dir, (request) => ({
      jsonrpc: "2.0",
      id: request.id,
      result: responses.get(request.method as string),
    }));
    try {
      const crosscut = attached(dir, "ts-fixtures");
      await using client = await crosscut.connect();
      const open = (await fixture("workspace_open.request")) as { root: string };
      const status = (await fixture("workspace_status.request")) as { workspace_id: WorkspaceIdStr };
      const release = (await fixture("workspace_release.request")) as {
        workspace_id: WorkspaceIdStr;
        attachment_id: AttachmentIdStr;
      };
      expect(await client.open(open.root)).toEqual(responses.get("workspace.open") as never);
      expect(await client.status(status.workspace_id)).toEqual(responses.get("workspace.status") as never);
      expect(await client.release(release.workspace_id, release.attachment_id)).toEqual(
        responses.get("workspace.release") as never,
      );
      const index = (await fixture("workspace_index.request")) as { workspace_id: WorkspaceIdStr };
      expect(await client.index(index.workspace_id)).toEqual(responses.get("workspace.index") as never);
      const search = (await fixture("graph_search_symbols.request")) as SearchSymbolsRequest;
      expect(await client.searchSymbols(search)).toEqual(responses.get("graph.search_symbols") as never);
      const outline = (await fixture("graph_file_outline.request")) as FileOutlineRequest;
      const outlined = await client.fileOutline(outline);
      expect(outlined).toEqual(responses.get("graph.file_outline") as never);
      expect(outlined.coverage.gaps.map((gap) => gap.reason)).toEqual(["parse_error"]);
      const covering = (await fixture("graph_index_coverage.request")) as IndexCoverageRequest;
      const covered = await client.indexCoverage(covering);
      expect(covered).toEqual(responses.get("graph.index_coverage") as never);
      expect(covered.gaps.map((gap) => gap.path)).toEqual(["src/broken.toy", "src/new.toy"]);
      // A symbol named by its place is answered as one labelled definition. An ambiguous call
      // gives one candidate edge per definition; containment is resolved.
      const neighbors = (await fixture("graph_neighbors.request")) as NeighborsRequest;
      expect(neighbors.symbol).toEqual({ path: "src/widget.toy", line: 17, name: "render" });
      const neighbored = await client.neighbors(neighbors);
      expect(neighbored).toEqual(responses.get("graph.neighbors") as never);
      expect(neighbored.matched).toEqual({ total: 1, answered: 1, total_exact: true });
      expect(neighbored.answers.map((answer) => answer.symbol.qualified_name)).toEqual(["Widget.render"]);
      expect(neighbored.answers[0]!.edges.map((edge) => [edge.confidence, edge.candidates])).toEqual([
        ["resolved", 1],
        ["candidate", 2],
        ["candidate", 2],
        ["candidate", 0],
        ["candidate", 1],
      ]);
      const trace = (await fixture("graph_trace_paths.request")) as TracePathsRequest;
      const traced = await client.tracePaths(trace);
      expect(traced).toEqual(responses.get("graph.trace_paths") as never);
      expect(traced.coverage.gaps.map((gap) => gap.reason)).toEqual(["limit_reached"]);
      // A trace to a name two files define traces each pair, labelled by its ends.
      expect(traced.matched.to).toEqual({ total: 2, answered: 2, total_exact: true });
      expect(traced.answers.map((pair) => [pair.from.qualified_name, pair.to.path, pair.paths.length])).toEqual([
        ["main", "src/canvas.toy", 1],
        ["main", "src/paper.toy", 0],
      ]);
      // A removed symbol's caller has no target; a cycle names packages by index.
      const impact = (await fixture("graph_change_impact.request")) as ChangeImpactRequest;
      const impacted = await client.changeImpact(impact);
      expect(impacted).toEqual(responses.get("graph.change_impact") as never);
      expect(impacted.callers.map((caller) => caller.edge.to === undefined)).toEqual([false, true]);
      const overview = (await fixture("graph_architecture.request")) as ArchitectureRequest;
      const architecture = await client.architecture(overview);
      expect(architecture).toEqual(responses.get("graph.architecture") as never);
      expect(architecture.cycles).toEqual([[0, 1]]);
      const ranking = (await fixture("graph_fan.request")) as FanRequest;
      expect(await client.fan(ranking)).toEqual(responses.get("graph.fan") as never);
      const unused = (await fixture("graph_unreferenced.request")) as UnreferencedRequest;
      expect(await client.unreferenced(unused)).toEqual(responses.get("graph.unreferenced") as never);
      const source = (await fixture("graph_symbol_source.request")) as SymbolSourceRequest;
      const sourced = await client.symbolSource(source);
      expect(sourced).toEqual(responses.get("graph.symbol_source") as never);
      expect(sourced.answers.map((answer) => answer.text)).toEqual(["type Widget {"]);
      expect(sourced.answers[0]?.members?.map((member) => member.signature)).toEqual(["size: u32"]);
      const text = (await fixture("graph_search_text.request")) as SearchTextRequest;
      const found = await client.searchText(text);
      expect(found).toEqual(responses.get("graph.search_text") as never);
      expect(found.matches.map((match) => match.symbol?.name ?? null)).toEqual([null, "Widget"]);
      const rank = (await fixture("graph_rank_symbols.request")) as RankSymbolsRequest;
      const ranked = await client.rankSymbols(rank);
      expect(ranked).toEqual(responses.get("graph.rank_symbols") as never);
      expect(ranked.symbols.map((symbol) => [symbol.basis, symbol.edits ?? null])).toEqual([
        ["prefix", null],
        ["misspelling", 2],
      ]);
      // A generated location and an unsearched project come through the pipe as the fixture holds them.
      const definition = (await fixture("semantic_definition.request")) as DefinitionRequest;
      const defined = await client.definition(definition);
      expect(defined).toEqual(responses.get("semantic.definition") as never);
      expect(defined.coverage.gaps.map((gap) => gap.reason)).toEqual(["not_searched"]);
      expect(defined.definitions.find((location) => location.kind === "generated")).toEqual({
        kind: "generated",
        project: "src/app.toyproj",
        generator: "ToyGen.Widgets",
        hint_name: "Widget.g.toy",
        range: { start: 30, end: 36 },
      });
      const references = (await fixture("semantic_references.request")) as ReferencesRequest;
      const referenced = await client.references(references);
      expect(referenced).toEqual(responses.get("semantic.references") as never);
      expect(referenced.next_cursor).toBeDefined();
      const diagnostics = (await fixture("semantic_diagnostics.request")) as DiagnosticsRequest;
      const diagnosed = await client.diagnostics(diagnostics);
      expect(diagnosed).toEqual(responses.get("semantic.diagnostics") as never);
      expect(diagnosed.diagnostics.map((diagnostic) => diagnostic.severity)).toEqual(["error", "warning"]);
      const generated = (await fixture("semantic_generated_text.request")) as GeneratedTextRequest;
      expect(await client.generatedText(generated)).toEqual(responses.get("semantic.generated_text") as never);
      const hover = (await fixture("semantic_hover.request")) as HoverRequest;
      const hovered = await client.hover(hover);
      expect(hovered).toEqual(responses.get("semantic.hover") as never);
      expect(hovered.hover?.signature).toBe("int Widget.Size");
      const implementations = (await fixture("semantic_implementations.request")) as ImplementationsRequest;
      expect(await client.implementations(implementations)).toEqual(
        responses.get("semantic.implementations") as never,
      );
      const calls = (await fixture("semantic_call_hierarchy.request")) as CallHierarchyRequest;
      const called = await client.callHierarchy(calls);
      expect(called).toEqual(responses.get("semantic.call_hierarchy") as never);
      expect(called.calls.map((call) => [call.item.name, call.sites.length])).toEqual([["Clamp", 2]]);
      const rename = (await fixture("semantic_prepare_rename.request")) as PrepareRenameRequest;
      const prepared = await client.prepareRename(rename);
      expect(prepared).toEqual(responses.get("semantic.prepare_rename") as never);
      expect(prepared.files.map((file) => file.edits.map((edit) => edit.lines.first))).toEqual([[3], [1, 7]]);
      const apply = (await fixture("edit_apply.request")) as { workspace_id: WorkspaceIdStr; plan_id: EditPlanIdStr };
      const applied = await client.applyEdit(apply.workspace_id, prepared.plan_id);
      expect(applied).toEqual(responses.get("edit.apply") as never);
      expect(applied.conflicts).toEqual(["src/widget.toy"]);
      expect(await crosscut.status()).toEqual(responses.get("daemon.status") as never);
      expect(await crosscut.usage()).toEqual(responses.get("daemon.usage") as never);
      const sent = server.requests.map(({ method, params }) => ({ method, params }));
      expect(sent).toEqual([
        { method: "workspace.open", params: open },
        { method: "workspace.status", params: status },
        { method: "workspace.release", params: release },
        { method: "workspace.index", params: index },
        { method: "graph.search_symbols", params: search },
        { method: "graph.file_outline", params: outline },
        { method: "graph.index_coverage", params: covering },
        { method: "graph.neighbors", params: neighbors },
        { method: "graph.trace_paths", params: trace },
        { method: "graph.change_impact", params: impact },
        { method: "graph.architecture", params: overview },
        { method: "graph.fan", params: ranking },
        { method: "graph.unreferenced", params: unused },
        { method: "graph.symbol_source", params: source },
        { method: "graph.search_text", params: text },
        { method: "graph.rank_symbols", params: rank },
        { method: "semantic.definition", params: definition },
        { method: "semantic.references", params: references },
        { method: "semantic.diagnostics", params: diagnostics },
        { method: "semantic.generated_text", params: generated },
        { method: "semantic.hover", params: hover },
        { method: "semantic.implementations", params: implementations },
        { method: "semantic.call_hierarchy", params: calls },
        { method: "semantic.prepare_rename", params: rename },
        { method: "edit.apply", params: apply },
        { method: "daemon.status", params: undefined },
        { method: "daemon.usage", params: undefined },
      ]);
      expect(server.requests.every((request) => request.jsonrpc === "2.0")).toBe(true);
    } finally {
      server.stop();
    }
  });

  test("stop waits for the stopped process and not for a successor on the pipe", async () => {
    const dir = await home("successor");
    // The stand-in reports this process as the daemon, and keeps listening after the stop
    // as a successor would.
    const daemon = Bun.spawn([process.execPath, "-e", "await Bun.sleep(60_000)"]);
    const status = { ...((await fixture("daemon_status.response")) as object), pid: daemon.pid };
    const server = standIn(dir, (request, end) => {
      if (request.method === "daemon.stop") end();
      return { jsonrpc: "2.0", id: request.id, result: request.method === "daemon.status" ? status : {} };
    });
    try {
      let stopped = false;
      const stopping = crosscutOf(dir, "ts-stop", { timeoutMs: 10_000 }).stop().then((result) => {
        stopped = true;
        return result;
      });
      await Bun.sleep(300);
      expect(stopped).toBe(false);
      daemon.kill();
      await daemon.exited;
      expect(await stopping).toBe(true);
      expect(server.requests.map((request) => request.method)).toEqual(["daemon.status", "daemon.stop"]);
    } finally {
      daemon.kill();
      server.stop();
    }
  });

  test("an error with a null id fails every call and closes the connection", async () => {
    const dir = await home("null-id");
    const parseError = await fixtureError("error_parse_error");
    const server = standIn(dir, () => ({ jsonrpc: "2.0", id: null, error: parseError }));
    try {
      const client = await attached(dir, "ts-null-id").connect();
      const id = "ws_00000000000000000000000000000001" as WorkspaceIdStr;
      const failed = (await rejection(client.status(id))) as CrosscutError;
      expect(failed).toBeInstanceOf(CrosscutError);
      expect(failed.data).toEqual(parseError.data);
      await client.closed;
      expect(await rejection(client.status(id))).toBe(failed);
    } finally {
      server.stop();
    }
  });

  test("a preamble answer that is not JSON is a plain unavailable error", async () => {
    const dir = await home("garbled");
    const server = Bun.listen({
      unix: pipeName(dir),
      socket: {
        data(socket) {
          socket.write("HTTP/1.1 400 Bad Request\n");
        },
      },
    });
    try {
      const error = await rejection(attached(dir, "ts-garbled").connect());
      expect(error).toBeInstanceOf(DaemonUnavailableError);
      expect((error as Error).message).toContain("not a Crosscut daemon");
    } finally {
      server.stop(true);
    }
  });

  test("a crosscut executable that cannot run is a plain unavailable error", async () => {
    const dir = await home("missing-exe");
    const missing = join(dir, "no-such-crosscut.exe");
    const error = await rejection(crosscutOf(dir, "ts-test", { crosscut: missing }).connect());
    expect(error).toBeInstanceOf(DaemonUnavailableError);
  });

  test("without a daemon and without crosscut, connecting fails at once", async () => {
    const dir = await home("none");
    const error = await rejection(attached(dir).connect());
    expect(error).toBeInstanceOf(DaemonUnavailableError);
    expect((error as Error).message).toContain("crosscut daemon start");
  });

  test("a refused preamble rejects with the daemon's sentence", async () => {
    const dir = await home("refused");
    const sentence = "This client speaks Crosscut protocol 1 but the running daemon speaks 9.";
    const preambles: unknown[] = [];
    const server = Bun.listen({
      unix: pipeName(dir),
      socket: {
        data(socket, bytes) {
          preambles.push(JSON.parse(new TextDecoder().decode(bytes).trim()));
          socket.write(`${JSON.stringify({ crosscut: 9, refused: sentence })}\n`);
          socket.end();
        },
      },
    });
    try {
      const error = await rejection(attached(dir, "ts-refused").connect());
      expect(error).toBeInstanceOf(CrosscutRefusedError);
      expect((error as CrosscutRefusedError).message).toBe(sentence);
      expect((error as CrosscutRefusedError).daemonVersion).toBe(9);
      expect(preambles).toEqual([{ crosscut: 1, mode: "direct", client: "ts-refused" }]);
    } finally {
      server.stop(true);
    }
  });

  test(
    "a client asked to replace a daemon of another version waits for it to exit and starts its own",
    async () => {
      const dir = await home("replace");
      const old = Bun.spawn(["cmd.exe", "/d", "/c", "ping -n 60 127.0.0.1 >nul"], { stdout: "ignore" });
      const preambles: unknown[] = [];
      const server = Bun.listen({
        unix: pipeName(dir),
        socket: {
          data(socket, bytes) {
            preambles.push(JSON.parse(new TextDecoder().decode(bytes).trim()));
            socket.write(
              `${JSON.stringify({ crosscut: 9, refused: "another version", pid: old.pid, stopping: true })}\n`,
            );
            socket.end();
            // The old daemon lets go of its pipe, then its process ends a moment later.
            server.stop(true);
            setTimeout(() => old.kill(), 300);
          },
        },
      });
      const crosscut = crosscutOf(dir, "ts-replacing", { replaceOtherVersion: true });
      await using connection = await crosscut.connect();
      expect(preambles).toEqual([{ crosscut: 1, mode: "direct", client: "ts-replacing", replace: true }]);
      expect(old.killed || old.exitCode !== null).toBe(true);
      const status = (await crosscut.status())!;
      expect(status.protocol).toBe(1);
      expect(status.pid).not.toBe(old.pid);
      await connection.close();
    },
    SLOW,
  );

  test("a daemon that closes without answering is tried again", async () => {
    const dir = await home("unanswered");
    let connections = 0;
    const server = Bun.listen({
      unix: pipeName(dir),
      socket: {
        open(socket) {
          // The first connection meets a daemon that is exiting.
          if (++connections === 1) socket.end();
        },
        data(socket) {
          socket.write(`${JSON.stringify({ crosscut: 1, refused: "answered on the second attempt" })}\n`);
          socket.end();
        },
      },
    });
    try {
      const error = await rejection(attached(dir, "ts-retry").connect());
      expect((error as Error).message).toBe("answered on the second attempt");
      expect(connections).toBe(2);
    } finally {
      server.stop(true);
    }
  });
});
