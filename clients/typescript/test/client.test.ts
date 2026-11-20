// The client against the real daemon (`target\debug\crosscutd.exe`, started through the real
// `crosscut daemon start`), plus stand-in daemons for the wire fixtures, refusal and retry. Build the
// workspace first; `scripts/check.ps1` does.

import { afterEach, describe, expect, test } from "bun:test";
import { mkdtemp, readdir, rm, mkdir } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";

import {
  ConnectionClosedError,
  CrosscutError,
  CrosscutRefusedError,
  DaemonUnavailableError,
  connect,
  daemonStatus,
  startDaemon,
  stateDir,
  stopDaemon,
  type CrosscutClient,
  isAttachmentIdStr,
  isRepositoryIdStr,
  isWorkspaceIdStr,
  pipeName,
  type AttachmentIdStr,
  type WireError,
  type WorkspaceIdStr,
} from "../src/index.ts";
import { generateWire, OUTPUT_PATH, SCHEMA_PATH } from "../scripts/generate.ts";

const ROOT = Bun.fileURLToPath(new URL("../../../", import.meta.url));
const CROSSCUT = join(ROOT, "target", "debug", "crosscut.exe");
const FIXTURES = join(ROOT, "crates", "protocol", "fixtures");
const SLOW = 60_000;

/** Disposable state directories, each with its daemon stopped after the test. */
const homes: string[] = [];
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
});

/** A daemon a failed test leaves behind ends by itself. */
Bun.env.CROSSCUT_IDLE_EXIT_SECS = "30";

async function repository(parent: string, name: string): Promise<string> {
  const dir = join(parent, name);
  await mkdir(dir, { recursive: true });
  await Bun.$`git init -q ${dir}`.quiet();
  return dir;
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
    const status = await client.daemonStatus();
    if (status.calls_running === 0 && status.calls_waiting === 0) return;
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
  let partial = "";
  let accepted = false;
  const server = Bun.listen({
    unix: pipeName(dir),
    socket: {
      data(socket, bytes) {
        partial += new TextDecoder().decode(bytes);
        let newline: number;
        while ((newline = partial.indexOf("\n")) >= 0) {
          const line = partial.slice(0, newline);
          partial = partial.slice(newline + 1);
          if (!accepted) {
            accepted = true;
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
});

describe("the real daemon", () => {
  test(
    "starts the daemon on demand and serves open, status and release",
    async () => {
      const dir = await home("lifecycle");
      const repo = await repository(dir, "repo");
      await using client = await connect({ client: "ts-test", stateDir: dir, crosscut: CROSSCUT });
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
        [0, 1, 2, 3].map((n) => connect({ client: `ts-race-${n}`, stateDir: dir, crosscut: CROSSCUT })),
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
    },
    SLOW,
  );

  test(
    "a failure rejects with the typed error the protocol's fixtures define",
    async () => {
      const dir = await home("errors");
      await using client = await connect({ client: "ts-test", stateDir: dir, crosscut: CROSSCUT });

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
      await using client = await connect({ client: "ts-test", stateDir: dir });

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
      await callsStopped(client);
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
      const leaving = await connect({ client: "ts-leaving", stateDir: dir });
      await using staying = await connect({ client: "ts-staying", stateDir: dir });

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
    "daemonStatus, startDaemon and stopDaemon manage the daemon of a state directory",
    async () => {
      const dir = await home("manage");
      expect(await daemonStatus({ stateDir: dir })).toBeUndefined();
      expect(await stopDaemon({ stateDir: dir })).toBe(false);

      const started = await startDaemon({ stateDir: dir, crosscut: CROSSCUT });
      expect(started.protocol).toBe(1);
      expect(started.version.length).toBeGreaterThan(0);
      expect(samePath(started.state_dir, dir)).toBe(true);
      expect(started.idle_exit_secs).toBe(30);
      expect(started.connections).toBe(1);
      expect(started.calls_running).toBe(0);
      expect(started.calls_waiting).toBe(0);
      expect(process.kill(started.pid, 0)).toBe(true);

      // Starting again finds the running daemon; a held connection shows in its status.
      expect((await startDaemon({ stateDir: dir, crosscut: CROSSCUT })).pid).toBe(started.pid);
      const held = await connect({ client: "ts-held", stateDir: dir });
      const status = await daemonStatus({ stateDir: dir });
      expect(status?.pid).toBe(started.pid);
      expect(status?.connections).toBe(2);

      // Stopping waits for the process to end and closes every connection.
      expect(await stopDaemon({ stateDir: dir })).toBe(true);
      await held.closed;
      expect(() => process.kill(started.pid, 0)).toThrow();
      expect(await daemonStatus({ stateDir: dir })).toBeUndefined();
    },
    SLOW,
  );

  test(
    "stopDaemon ends the daemon and the connection",
    async () => {
      const dir = await home("stop");
      const client = await connect({ client: "ts-test", stateDir: dir, crosscut: CROSSCUT });
      await client.stopDaemon();
      await client.closed;
      expect(await rejection(client.status("ws_00000000000000000000000000000001" as WorkspaceIdStr))).toBeInstanceOf(
        ConnectionClosedError,
      );
      // No daemon now, and this client does not start one.
      const deadline = Date.now() + 5_000;
      for (;;) {
        const error = await rejection(connect({ client: "ts-test", stateDir: dir }));
        if (error instanceof DaemonUnavailableError) break;
        if (Date.now() > deadline) throw error;
        await Bun.sleep(50);
      }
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
      ["daemon.status", "daemon_status.response"],
    ];
    const responses = new Map<string, unknown>();
    for (const [method, response] of pairs) responses.set(method, await fixture(response));
    const server = standIn(dir, (request) => ({
      jsonrpc: "2.0",
      id: request.id,
      result: responses.get(request.method as string),
    }));
    try {
      await using client = await connect({ client: "ts-fixtures", stateDir: dir });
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
      expect(await client.daemonStatus()).toEqual(responses.get("daemon.status") as never);
      const sent = server.requests.map(({ method, params }) => ({ method, params }));
      expect(sent).toEqual([
        { method: "workspace.open", params: open },
        { method: "workspace.status", params: status },
        { method: "workspace.release", params: release },
        { method: "daemon.status", params: undefined },
      ]);
      expect(server.requests.every((request) => request.jsonrpc === "2.0")).toBe(true);
    } finally {
      server.stop();
    }
  });

  test("stopDaemon waits for the stopped process and not for a successor on the pipe", async () => {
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
      const stopping = stopDaemon({ stateDir: dir, timeoutMs: 10_000 }).then((result) => {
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
      const client = await connect({ client: "ts-null-id", stateDir: dir });
      const id = "ws_00000000000000000000000000000001" as WorkspaceIdStr;
      const failed = (await rejection(client.status(id))) as CrosscutError;
      expect(failed).toBeInstanceOf(CrosscutError);
      expect(failed.data).toEqual(parseError.data);
      await client.closed;
      expect(await rejection(client.daemonStatus())).toBe(failed);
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
      const error = await rejection(connect({ client: "ts-garbled", stateDir: dir }));
      expect(error).toBeInstanceOf(DaemonUnavailableError);
      expect((error as Error).message).toContain("not a Crosscut daemon");
    } finally {
      server.stop(true);
    }
  });

  test("a crosscut executable that cannot run is a plain unavailable error", async () => {
    const dir = await home("missing-exe");
    const missing = join(dir, "no-such-crosscut.exe");
    const error = await rejection(connect({ client: "ts-test", stateDir: dir, crosscut: missing }));
    expect(error).toBeInstanceOf(DaemonUnavailableError);
  });

  test("without a daemon and without crosscut, connecting fails at once", async () => {
    const dir = await home("none");
    const error = await rejection(connect({ client: "ts-test", stateDir: dir }));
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
      const error = await rejection(connect({ client: "ts-refused", stateDir: dir }));
      expect(error).toBeInstanceOf(CrosscutRefusedError);
      expect((error as CrosscutRefusedError).message).toBe(sentence);
      expect((error as CrosscutRefusedError).daemonVersion).toBe(9);
      expect(preambles).toEqual([{ crosscut: 1, mode: "direct", client: "ts-refused" }]);
    } finally {
      server.stop(true);
    }
  });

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
      const error = await rejection(connect({ client: "ts-retry", stateDir: dir }));
      expect((error as Error).message).toBe("answered on the second attempt");
      expect(connections).toBe(2);
    } finally {
      server.stop(true);
    }
  });
});
