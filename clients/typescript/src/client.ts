// The direct client of the Crosscut daemon (ADR 0002, section 2). A `CrosscutClient` names one
// daemon by its state directory and manages it: status, usage, start and stop. It holds no
// connection itself, so the daemon still exits when idle. `connect()` opens a
// `CrosscutConnection`: newline-delimited JSON-RPC 2.0 after a one-line preamble, whose calls
// run concurrently and are answered in any order, and whose attachments are released when it
// closes.

import { statSync } from "node:fs";

import type { Socket } from "bun";

import { HOME_ENV, pipeName, stateDir as defaultStateDir } from "./endpoint.ts";
import { pipeOwner } from "./owner.ts";
import {
  ConnectionClosedError,
  CrosscutError,
  CrosscutRefusedError,
  DaemonUnavailableError,
} from "./errors.ts";
import {
  PROTOCOL_VERSION,
  TRANSPORT_METHODS,
  type ApplyEditResponse,
  type ArchitectureRequest,
  type ArchitectureResponse,
  type ChangeImpactRequest,
  type ChangeImpactResponse,
  type FanRequest,
  type FanResponse,
  type UnreferencedRequest,
  type UnreferencedResponse,
  type AttachmentIdStr,
  type DaemonConfig,
  type DaemonConnections,
  type DaemonLog,
  type DaemonStatus,
  type DaemonUsage,
  type MaintenanceResponse,
  type RestartWorkerResponse,
  type WarmResponse,
  type WireChange,
  type WorkersResponse,
  type WorkspaceListRequest,
  type WorkspaceListResponse,
  type DefinitionRequest,
  type FileOutlineRequest,
  type FileOutlineResponse,
  type IndexCoverageRequest,
  type IndexCoverageResponse,
  type DefinitionResponse,
  type CallHierarchyRequest,
  type CallHierarchyResponse,
  type DiagnosticsRequest,
  type DiagnosticsResponse,
  type GeneratedTextRequest,
  type GeneratedTextResponse,
  type HoverRequest,
  type HoverResponse,
  type ImplementationsRequest,
  type ImplementationsResponse,
  type IndexResponse,
  type Method,
  type NeighborsRequest,
  type NeighborsResponse,
  type OpenResponse,
  type Operations,
  type Preamble,
  type EditPlanIdStr,
  type PrepareRenameRequest,
  type PrepareRenameResponse,
  type PreambleReply,
  type ReferencesRequest,
  type ReferencesResponse,
  type ReleaseResponse,
  type RankSymbolsRequest,
  type RankSymbolsResponse,
  type SearchSymbolsRequest,
  type SearchSymbolsResponse,
  type SearchTextRequest,
  type SearchTextResponse,
  type SymbolSourceRequest,
  type SymbolSourceResponse,
  type CreateAnchorRequest,
  type CreateAnchorResponse,
  type ResolveAnchorsRequest,
  type ResolveAnchorsResponse,
  type StatusResponse,
  type TracePathsRequest,
  type TracePathsResponse,
  type WireError,
  type WorkspaceIdStr,
} from "./wire.ts";

export interface ClientOptions {
  /** Names this application in the daemon's diagnostics. */
  name: string;
  /** The daemon's state directory. Default: `CROSSCUT_HOME`, else `%LOCALAPPDATA%\crosscut`. */
  stateDir?: string;
  /**
   * The `crosscut` executable, run as `crosscut daemon start` by {@link CrosscutClient.start}
   * and by {@link CrosscutClient.connect} when no daemon is listening. Without it the client
   * never starts a daemon. With it, the first connection, and the first after the file
   * changes (an install), also runs it while a daemon answers, which replaces a daemon of
   * another build with this one's. It must be a path to the file (absolute, or relative to
   * the working directory), since the client reads the file's times to notice an install: a
   * bare command name found on `PATH` still starts a missing daemon, but never replaces one.
   */
  crosscut?: string;
  /**
   * How long to keep trying to reach the pipe, and to wait for a stopped daemon to exit, in
   * milliseconds. Default 20 000. Starting the daemon and waiting for its answer to the
   * preamble (10 s) are bounded separately.
   */
  timeoutMs?: number;
  /**
   * When the daemon listening speaks another protocol version, ask it to stop and connect to
   * a daemon of this client's version instead: started with `crosscut` when set, else
   * whichever starts next. Without it such a daemon refuses with {@link CrosscutRefusedError}.
   * The other daemon's connections close; its state directory is this client's too.
   */
  replaceOtherVersion?: boolean;
}

export interface CallOptions {
  /**
   * Cancels the call. The daemon stops it and answers with its `cancelled` error, which is what
   * the call then rejects with. A call the daemon had already finished resolves with its result.
   * An already aborted signal rejects with its reason at once, without a request.
   */
  signal?: AbortSignal;
}

/** How long the daemon may take to answer the preamble. */
const REPLY_WAIT_MS = 10_000;
/** Connections closed unanswered (a daemon that is exiting) before giving up, and the pause. */
const UNANSWERED_ATTEMPTS = 5;
const UNANSWERED_PAUSE_MS = 200;

interface Pending {
  resolve(value: unknown): void;
  reject(error: Error): void;
}

/**
 * One pipe connection as lines. Bun buffers what the pipe does not take at once, so `write`
 * always takes the whole line (a paused reader was observed accepting 32 MiB this way); the
 * daemon stops reading a client that never reads, so the buffer cannot grow past what the
 * daemon itself has queued.
 */
class Line {
  #socket: Socket<undefined> | undefined;
  #decoder = new TextDecoder();
  #partial = "";
  #closed = false;
  #onLine: (line: string) => void = () => {};
  #onClose: () => void = () => {};
  readonly closed: Promise<void>;
  #resolveClosed!: () => void;

  private constructor() {
    this.closed = new Promise((resolve) => (this.#resolveClosed = resolve));
  }

  static async open(pipe: string): Promise<Line> {
    const line = new Line();
    line.#socket = await Bun.connect({
      unix: pipe,
      socket: {
        data: (_socket, bytes) => line.#received(bytes),
        close: () => line.#ended(),
        error: () => line.#ended(),
        end: () => line.#ended(),
      },
    });
    return line;
  }

  set onLine(handler: (line: string) => void) {
    this.#onLine = handler;
  }

  set onClose(handler: () => void) {
    this.#onClose = handler;
    if (this.#closed) handler();
  }

  get isClosed(): boolean {
    return this.#closed;
  }

  send(message: unknown): void {
    if (this.#closed || !this.#socket) throw new ConnectionClosedError();
    this.#socket.write(`${JSON.stringify(message)}\n`);
  }

  end(): void {
    this.#socket?.end();
  }

  #received(bytes: Uint8Array): void {
    this.#partial += this.#decoder.decode(bytes, { stream: true });
    let newline: number;
    while ((newline = this.#partial.indexOf("\n")) >= 0) {
      const line = this.#partial.slice(0, newline).replace(/\r$/, "");
      this.#partial = this.#partial.slice(newline + 1);
      if (line) this.#onLine(line);
    }
  }

  #ended(): void {
    if (this.#closed) return;
    this.#closed = true;
    this.#resolveClosed();
    this.#onClose();
  }
}

/** The first line of a connection, or `undefined` when it closes or the wait passes first. */
function firstLine(line: Line, waitMs: number): Promise<string | undefined> {
  return new Promise((resolve) => {
    const timer = setTimeout(() => resolve(undefined), waitMs);
    line.onLine = (text) => {
      clearTimeout(timer);
      resolve(text);
    };
    line.onClose = () => {
      clearTimeout(timer);
      resolve(undefined);
    };
  });
}

function errorCode(error: unknown): string | undefined {
  return (error as { code?: string } | null)?.code;
}

/**
 * Opens the pipe, or `undefined` when no daemon is listening. Retries a busy pipe. Refuses a
 * pipe served by another user's process before sending it anything.
 */
async function openPipe(pipe: string, deadline: number): Promise<Line | undefined> {
  for (;;) {
    const owner = pipeOwner(pipe);
    if (owner === "missing") return undefined;
    if (owner === "busy") {
      if (Date.now() >= deadline) {
        throw new DaemonUnavailableError(`Every instance of ${pipe} stayed busy.`);
      }
      await Bun.sleep(10);
      continue;
    }
    try {
      return await Line.open(pipe);
    } catch (error) {
      const code = errorCode(error);
      if (code === "ENOENT") return undefined;
      if ((code === "EBUSY" || code === "EAGAIN") && Date.now() < deadline) {
        await Bun.sleep(10);
        continue;
      }
      throw new DaemonUnavailableError(`Cannot reach the Crosscut daemon at ${pipe}: ${error}`);
    }
  }
}

/** Runs `crosscut daemon start`, which returns once the daemon answers on its pipe. */
async function runStart(crosscut: string, dir: string): Promise<void> {
  let child;
  try {
    child = Bun.spawn([crosscut, "daemon", "start"], {
      env: { ...Bun.env, [HOME_ENV]: dir },
      stdin: "ignore",
      stdout: "ignore",
      stderr: "pipe",
      // crosscut.exe is a console program: started from a process with no console (a GUI app's background
      // service), Windows would open a terminal window for it.
      windowsHide: true,
    });
  } catch (error) {
    throw new DaemonUnavailableError(`Cannot run ${crosscut} to start the daemon: ${error}`);
  }
  const [code, stderr] = await Promise.all([child.exited, new Response(child.stderr).text()]);
  if (code !== 0) {
    throw new DaemonUnavailableError(`\`crosscut daemon start\` failed (exit ${code}): ${stderr.trim()}`);
  }
}

/**
 * What identifies the build of the executable at `path`: an install renames or rewrites the
 * file, which changes its write or creation time. `undefined` when it cannot be read.
 */
function buildOf(path: string): string | undefined {
  try {
    const { mtimeMs, birthtimeMs, size } = statSync(path);
    return `${mtimeMs}/${birthtimeMs}/${size}`;
  } catch {
    return undefined;
  }
}

/** Whether process `pid` still exists. */
function isAlive(pid: number): boolean {
  try {
    process.kill(pid, 0);
    return true;
  } catch {
    return false;
  }
}

/** How a connection reaches its daemon. */
interface Target {
  name: string;
  dir: string;
  pipe: string;
  timeoutMs: number;
  /** Set when a missing daemon may be started. */
  crosscut: string | undefined;
  /** Ask a daemon of another protocol version to stop. */
  replace: boolean;
  /**
   * Set when `crosscut` had not run as `crosscut daemon start` since its file last changed
   * when this connection began: a daemon that answers may be another build's, which that run
   * replaces. The client's one run for that build, shared by its concurrent connections.
   */
  startBuild?: (() => Promise<void>) | undefined;
}

/** What {@link CrosscutClient} reaches a connection through; not part of either's API. */
const manage = Symbol("crosscut.manage");

/**
 * One Crosscut daemon, named by its state directory, and how an application manages it. An
 * application creates one and keeps it for its lifetime. It holds no connection between
 * calls: each management call opens a short one, so the daemon still exits when idle.
 */
export class CrosscutClient {
  readonly name: string;
  readonly stateDir: string;
  /** The daemon's pipe, which the state directory names. */
  readonly pipe: string;
  readonly crosscut: string | undefined;
  readonly timeoutMs: number;
  readonly replaceOtherVersion: boolean;
  /** The build of `crosscut` this client last ran `crosscut daemon start` from, and that run. */
  #buildRun: { build: string; run: Promise<void> } | undefined;

  constructor(options: ClientOptions) {
    this.name = options.name;
    this.stateDir = options.stateDir ?? defaultStateDir();
    this.pipe = pipeName(this.stateDir);
    this.crosscut = options.crosscut;
    this.timeoutMs = options.timeoutMs ?? 20_000;
    this.replaceOtherVersion = options.replaceOtherVersion ?? false;
  }

  /**
   * Opens a connection, starting the daemon first when none is listening and `crosscut` is
   * set. Resolves once the daemon has accepted it. The first connection, and the first after
   * `crosscut`'s file changed, runs `crosscut daemon start` even when a daemon answers, which
   * replaces a daemon of another build; connections to the replaced daemon then close with
   * {@link ConnectionClosedError}, and the next `connect()` reaches the successor.
   */
  connect(): Promise<CrosscutConnection> {
    return CrosscutConnection[manage](this.#target(true));
  }

  /**
   * The daemon's version, process, state directory, uptime, idle setting, connections and
   * calls running and waiting, or `undefined` when none is running. Never starts one. The
   * daemon answers it at once, however busy it is.
   */
  status(): Promise<DaemonStatus | undefined> {
    return this.#ask(TRANSPORT_METHODS.daemonStatus) as Promise<DaemonStatus | undefined>;
  }

  /**
   * What the daemon and every live helper process it started use of the machine (CPU time,
   * memory, I/O), per process and in total, or `undefined` when none is running. Counters are
   * cumulative; derive rates from two samples by `uptime_ms`, per process ID. Never starts a
   * daemon.
   */
  usage(): Promise<DaemonUsage | undefined> {
    return this.#ask(TRANSPORT_METHODS.daemonUsage) as Promise<DaemonUsage | undefined>;
  }

  /**
   * The daemon's open connections, each with its client's name, mode, age and calls running;
   * the one asking is marked `this`. `undefined` when no daemon runs.
   */
  connections(): Promise<DaemonConnections | undefined> {
    return this.#ask(TRANSPORT_METHODS.daemonConnections) as Promise<DaemonConnections | undefined>;
  }

  /**
   * Where the daemon's log is and its last `lines` lines (default 100, at most 1000), oldest
   * first; `truncated` when more came before. `undefined` when no daemon runs.
   */
  log(lines?: number): Promise<DaemonLog | undefined> {
    return this.#ask(TRANSPORT_METHODS.daemonLog, lines === undefined ? {} : { lines }) as Promise<
      DaemonLog | undefined
    >;
  }

  /**
   * The settings the daemon runs with, and what its environment held for each one it reads.
   * `undefined` when no daemon runs.
   */
  config(): Promise<DaemonConfig | undefined> {
    return this.#ask(TRANSPORT_METHODS.daemonConfig) as Promise<DaemonConfig | undefined>;
  }

  /**
   * A page of the live workspaces (`workspace.list`), by repository then workspace ID: each
   * one's identity, its index's revision and pass progress, when it was last opened, and its
   * attachments by connection and client name. At most `limit` (default 50, at most 256);
   * pass `next_cursor` back as `cursor` for the next page. Release an attachment for the user
   * with {@link releaseAttachment}. `undefined` when no daemon runs.
   */
  workspaces(page: WorkspaceListRequest = {}): Promise<WorkspaceListResponse | undefined> {
    return this.#ask("workspace.list", page) as Promise<WorkspaceListResponse | undefined>;
  }

  /**
   * Releases an attachment, of any connection (`workspace.release`): what a user does for a
   * session that left one behind. `false` when it was already gone.
   */
  async releaseAttachment(workspaceId: WorkspaceIdStr, attachmentId: AttachmentIdStr): Promise<boolean> {
    const answer = (await this.#act("workspace.release", {
      workspace_id: workspaceId,
      attachment_id: attachmentId,
    })) as ReleaseResponse;
    return answer.released;
  }

  /**
   * The maintenance scheduler (`maintenance.status`): whether it runs, its last cycle's
   * report, and the retired workspaces awaiting draining with when each drains. `undefined`
   * when no daemon runs.
   */
  maintenance(): Promise<MaintenanceResponse | undefined> {
    return this.#ask("maintenance.status", {}) as Promise<MaintenanceResponse | undefined>;
  }

  /** Runs a maintenance cycle now and resolves with the status after it (`maintenance.run`). */
  runMaintenance(): Promise<MaintenanceResponse> {
    return this.#act("maintenance.run", {}) as Promise<MaintenanceResponse>;
  }

  /**
   * The language-server workers (`semantic.workers`), of one workspace's views or all: each
   * worker's state, failures, load and limits, and each view's project, revision, readiness
   * and checkout. `undefined` when no daemon runs.
   */
  workers(workspaceId?: WorkspaceIdStr): Promise<WorkersResponse | undefined> {
    return this.#ask(
      "semantic.workers",
      workspaceId === undefined ? {} : { workspace_id: workspaceId },
    ) as Promise<WorkersResponse | undefined>;
  }

  /**
   * Restarts worker `worker` (`semantic.restart_worker`), clearing its failures and reopening
   * its views; a worker that gave up starts again. Resolves with its state once it runs; it
   * keeps its number.
   */
  restartWorker(worker: number): Promise<RestartWorkerResponse> {
    return this.#act("semantic.restart_worker", { worker }) as Promise<RestartWorkerResponse>;
  }

  /**
   * Opens the workspace's semantic views before its first query (`semantic.warm`), and
   * resolves once each is open or has failed, at the revision named.
   */
  warm(workspaceId: WorkspaceIdStr): Promise<WarmResponse> {
    return this.#act("semantic.warm", { workspace_id: workspaceId }) as Promise<WarmResponse>;
  }

  /** Starts the daemon unless one runs, and resolves with its status. Needs `crosscut`. */
  async start(): Promise<DaemonStatus> {
    if (!this.crosscut) {
      throw new DaemonUnavailableError("Starting the daemon needs the client's `crosscut` executable.");
    }
    await using connection = await this.connect();
    // Awaited here, before disposal closes the connection.
    return (await connection[manage](TRANSPORT_METHODS.daemonStatus)) as DaemonStatus;
  }

  /**
   * Stops the daemon. Resolves `true` once that daemon's process has exited, so its binaries
   * can be replaced, `false` when none was running. Every connection to it closes. A successor
   * started meanwhile, by a bridge or another client, is not waited for.
   */
  async stop(): Promise<boolean> {
    const connection = await this.#open();
    if (!connection) return false;
    let pid: number;
    try {
      ({ pid } = (await connection[manage](TRANSPORT_METHODS.daemonStatus)) as DaemonStatus);
      await connection[manage](TRANSPORT_METHODS.daemonStop);
      await connection.closed;
    } finally {
      await connection.close();
    }
    // Its pipe goes a moment before its process ends, and only the ended process has let go of
    // its binaries, so wait for the process. A process ID reused within the wait would only
    // make this wait to its deadline.
    const deadline = Date.now() + this.timeoutMs;
    while (isAlive(pid)) {
      if (Date.now() > deadline) {
        throw new DaemonUnavailableError(`The Crosscut daemon (process ${pid}) did not exit after stopping.`);
      }
      await Bun.sleep(20);
    }
    return true;
  }

  #target(start: boolean): Target {
    const target: Target = {
      name: this.name,
      dir: this.stateDir,
      pipe: this.pipe,
      timeoutMs: this.timeoutMs,
      crosscut: start ? this.crosscut : undefined,
      replace: this.replaceOtherVersion,
    };
    const crosscut = target.crosscut;
    const build = crosscut === undefined ? undefined : buildOf(crosscut);
    if (crosscut !== undefined && build !== undefined && build !== this.#buildRun?.build) {
      // The first connection to need it starts the run; the others await the same one.
      target.startBuild = () => {
        if (this.#buildRun?.build !== build) {
          this.#buildRun = { build, run: runStart(crosscut, this.stateDir) };
        }
        return this.#buildRun.run;
      };
    }
    return target;
  }

  /** A connection, never starting a daemon, or `undefined` when none is running. */
  async #open(): Promise<CrosscutConnection | undefined> {
    try {
      return await CrosscutConnection[manage](this.#target(false));
    } catch (error) {
      if (error instanceof DaemonUnavailableError && error.notRunning) return undefined;
      throw error;
    }
  }

  /** A method on a short connection, or `undefined` when no daemon runs. */
  async #ask(method: string, params?: unknown): Promise<unknown> {
    const connection = await this.#open();
    if (!connection) return undefined;
    try {
      return await connection[manage](method, params);
    } finally {
      await connection.close();
    }
  }

  /** A method that acts on a running daemon, on a short connection; never starts one. */
  async #act(method: string, params: unknown): Promise<unknown> {
    await using connection = await CrosscutConnection[manage](this.#target(false));
    return await connection[manage](method, params);
  }
}

/**
 * One direct-mode connection, from {@link CrosscutClient.connect}. Close it, or dispose of it,
 * to release its attachments.
 */
export class CrosscutConnection implements AsyncDisposable {
  #line: Line;
  #pending = new Map<number, Pending>();
  #nextId = 1;
  #closeError: Error | undefined;
  #listeners = new Set<(change: WireChange) => void>();

  private constructor(line: Line) {
    this.#line = line;
    line.onLine = (text) => this.#answer(text);
    line.onClose = () => this.#fail(new ConnectionClosedError());
  }

  /** Connects to `target`'s daemon, for {@link CrosscutClient}. */
  static async [manage](target: Target): Promise<CrosscutConnection> {
    const { dir, pipe } = target;
    const deadline = Date.now() + target.timeoutMs;
    let started = false;
    let unanswered = 0;
    for (;;) {
      const line = await openPipe(pipe, deadline);
      if (!line) {
        if (!target.crosscut) {
          throw new DaemonUnavailableError(
            `No Crosscut daemon is running for ${dir}; start one with \`crosscut daemon start\`.`,
            { notRunning: true },
          );
        }
        if (!started) {
          const startBuild = target.startBuild;
          target.startBuild = undefined;
          await (startBuild ? startBuild() : runStart(target.crosscut, dir));
          started = true;
          continue;
        }
        if (Date.now() < deadline) {
          await Bun.sleep(50);
          continue;
        }
        throw new DaemonUnavailableError(`The Crosscut daemon for ${dir} started but is not listening.`);
      }
      const preamble: Preamble = { crosscut: PROTOCOL_VERSION, mode: "direct", client: target.name };
      if (target.replace) preamble.replace = true;
      const replied = firstLine(line, REPLY_WAIT_MS);
      line.send(preamble);
      const text = await replied;
      if (text === undefined) {
        line.end();
        if (line.isClosed && ++unanswered < UNANSWERED_ATTEMPTS && Date.now() < deadline) {
          // A daemon that is exiting closes without answering; the next one will.
          await Bun.sleep(UNANSWERED_PAUSE_MS);
          continue;
        }
        throw new DaemonUnavailableError(
          line.isClosed
            ? `The Crosscut daemon at ${pipe} closed the connection without answering.`
            : `The Crosscut daemon at ${pipe} did not answer within ${REPLY_WAIT_MS} ms; stop it with \`crosscut daemon stop\`.`,
        );
      }
      let reply: PreambleReply;
      try {
        reply = JSON.parse(text) as PreambleReply;
      } catch {
        line.end();
        throw new DaemonUnavailableError(
          `Whatever answers at ${pipe} is not a Crosscut daemon (it answered ${JSON.stringify(text.slice(0, 200))}); stop it with \`crosscut daemon stop\`.`,
        );
      }
      if (reply.refused && reply.stopping && reply.pid != null) {
        // A daemon of another version is stopping for this client: wait for its process to
        // end, so its pipe and binaries are free, then reach or start one of this version.
        line.end();
        while (isAlive(reply.pid)) {
          if (Date.now() > deadline) {
            throw new DaemonUnavailableError(
              `The Crosscut daemon of protocol ${reply.crosscut} (process ${reply.pid}) did not exit when asked to.`,
            );
          }
          await Bun.sleep(20);
        }
        started = false;
        continue;
      }
      if (reply.refused) {
        line.end();
        throw new CrosscutRefusedError(reply.refused, reply.crosscut);
      }
      if (reply.crosscut !== PROTOCOL_VERSION) {
        line.end();
        throw new CrosscutRefusedError(
          `This client speaks Crosscut protocol ${PROTOCOL_VERSION} but the daemon speaks ${reply.crosscut}.`,
          reply.crosscut,
        );
      }
      if (target.startBuild) {
        // A daemon of this protocol answers, perhaps of an older install. `crosscut daemon
        // start` replaces one of another build and leaves this build's alone; either way this
        // connection is given up and the next reaches the daemon that runs after it. Once per
        // build: a failed run is not repeated, and a missing daemon is started as usual.
        line.end();
        const startBuild = target.startBuild;
        target.startBuild = undefined;
        await startBuild().catch(() => {});
        continue;
      }
      return new CrosscutConnection(line);
    }
  }

  /** Resolves when the connection has closed, from either side. */
  get closed(): Promise<void> {
    return this.#line.closed;
  }

  /** Calls `method` with `params`; resolves with its result or rejects with a {@link CrosscutError}. */
  call<M extends Method>(
    method: M,
    params: Operations[M]["request"],
    options: CallOptions = {},
  ): Promise<Operations[M]["response"]> {
    return this.#call(method, params, options) as Promise<Operations[M]["response"]>;
  }

  /** Registers the checkout containing the absolute path `root` and attaches to it. */
  open(root: string, options?: CallOptions): Promise<OpenResponse> {
    return this.call("workspace.open", { root }, options);
  }

  /**
   * The state of one registered workspace (`workspace.status`), not of the daemon: for that,
   * see {@link CrosscutClient.status}.
   */
  status(workspaceId: WorkspaceIdStr, options?: CallOptions): Promise<StatusResponse> {
    return this.call("workspace.status", { workspace_id: workspaceId }, options);
  }

  release(
    workspaceId: WorkspaceIdStr,
    attachmentId: AttachmentIdStr,
    options?: CallOptions,
  ): Promise<ReleaseResponse> {
    return this.call(
      "workspace.release",
      { workspace_id: workspaceId, attachment_id: attachmentId },
      options,
    );
  }

  /**
   * Indexes the workspace now and resolves when that pass ends. `workspace.open` already
   * starts a pass without waiting; this one starts after the call, so it sees every edit
   * made before it.
   */
  index(workspaceId: WorkspaceIdStr, options?: CallOptions): Promise<IndexResponse> {
    return this.call("workspace.index", { workspace_id: workspaceId }, options);
  }

  /**
   * Finds definitions by name in the workspace's latest indexed revision
   * (`graph.search_symbols`). The answer names its revision and says whether it is complete;
   * pass `next_cursor` back as `cursor` for the next page.
   */
  searchSymbols(request: SearchSymbolsRequest, options?: CallOptions): Promise<SearchSymbolsResponse> {
    return this.call("graph.search_symbols", request, options);
  }

  /**
   * The declarations of one file in the workspace's latest indexed revision
   * (`graph.file_outline`), with their kinds and ranges. A file that did not parse throughout,
   * or has no facts, answers incomplete with the reason; pass `next_cursor` back as `cursor`
   * for the next page.
   */
  fileOutline(request: FileOutlineRequest, options?: CallOptions): Promise<FileOutlineResponse> {
    return this.call("graph.file_outline", request, options);
  }

  /**
   * What the workspace's latest indexed revision covers (`graph.index_coverage`): its totals,
   * a page of the files a structural answer may miss beneath `under`, and workspace-wide gaps.
   */
  indexCoverage(request: IndexCoverageRequest, options?: CallOptions): Promise<IndexCoverageResponse> {
    return this.call("graph.index_coverage", request, options);
  }

  /**
   * The edges into or out of a symbol (`graph.neighbors`), a page at a time. `symbol` is a
   * symbol's `handle`, `{path, line}` or `{name}`; a location or a name matching several
   * definitions answers for each (up to 8), one `answers` item per definition with its own
   * `next_cursor`, and `matched` says how many matched. A `candidate` edge was matched by name
   * and is one of `candidates` same-named definitions; containment is `resolved`.
   */
  neighbors(request: NeighborsRequest, options?: CallOptions): Promise<NeighborsResponse> {
    return this.call("graph.neighbors", request, options);
  }

  /**
   * Paths of outgoing edges from one symbol to another (`graph.trace_paths`), shortest first,
   * each end named as `neighbors` takes a symbol; one `answers` item per pair of matched ends
   * (up to 8). A trace a bound cut short is incomplete with a `limit_reached` gap.
   */
  tracePaths(request: TracePathsRequest, options?: CallOptions): Promise<TracePathsResponse> {
    return this.call("graph.trace_paths", request, options);
  }

  /**
   * What the workspace's changes touch (`graph.change_impact`): against the index (`unstaged`,
   * the default), `HEAD` against the index (`staged`), or a `commit`. Lists the changed files,
   * the symbols added, removed or modified, and their callers to `depth` edges, each edge a
   * name-matched `candidate` unless `resolved`.
   */
  changeImpact(request: ChangeImpactRequest, options?: CallOptions): Promise<ChangeImpactResponse> {
    return this.call("graph.change_impact", request, options);
  }

  /**
   * The workspace's packages, the name-matched dependencies and cycles between them, its entry
   * points and its most connected symbols (`graph.architecture`), each list bounded.
   */
  architecture(request: ArchitectureRequest, options?: CallOptions): Promise<ArchitectureResponse> {
    return this.call("graph.architecture", request, options);
  }

  /** Symbols ranked by fan-in, fan-out or both (`graph.fan`), counted by name. */
  fan(request: FanRequest, options?: CallOptions): Promise<FanResponse> {
    return this.call("graph.fan", request, options);
  }

  /**
   * Symbols nothing in the workspace names (`graph.unreferenced`), a page at a time. Never
   * complete: the coverage says what name matching cannot see.
   */
  unreferenced(request: UnreferencedRequest, options?: CallOptions): Promise<UnreferencedResponse> {
    return this.call("graph.unreferenced", request, options);
  }

  /**
   * A symbol's declaration text (`graph.symbol_source`), named as `neighbors` takes a symbol,
   * at the workspace's latest revision: one `answers` item per definition matched (up to 8),
   * with its byte range and lines. An item's `text` is absent only when the file changed on
   * disk since that revision, which `coverage` then says.
   */
  symbolSource(request: SymbolSourceRequest, options?: CallOptions): Promise<SymbolSourceResponse> {
    return this.call("graph.symbol_source", request, options);
  }

  /**
   * Anchors an item to a file, a byte range of one, or a symbol by qualified name and language
   * (`anchor.create`), at the workspace's latest revision, uncommitted edits included. Keep the
   * returned `anchor` as it is: it holds its repository, the commit `HEAD` named, the hash Crosscut computed
   * of its text (never compute one yourself), and for a symbol which definition of its name it
   * is. A name several definitions share is refused, naming each, unless `path` and `ordinal`
   * pick one. An agent calls the same operation as the MCP tool `anchor_create`.
   */
  createAnchor(request: CreateAnchorRequest, options?: CallOptions): Promise<CreateAnchorResponse> {
    return this.call("anchor.create", request, options);
  }

  /**
   * Where each of up to 256 anchors is now in this workspace (`anchor.resolve`), its
   * uncommitted edits included, in the order given: `live`, `moved` (its text elsewhere),
   * `changed` (its text differs from its hash), `gone`, `ambiguous` with its `places`, or
   * `unlocated` (another repository's, an unknown commit, a bound), with a coverage gap naming it.
   * Each worktree answers for its own files. An agent calls the same operation as the MCP tool
   * `anchor_resolve`.
   */
  resolveAnchors(request: ResolveAnchorsRequest, options?: CallOptions): Promise<ResolveAnchorsResponse> {
    return this.call("anchor.resolve", request, options);
  }

  /**
   * Text or regular-expression matches in the workspace's own files (`graph.search_text`), each
   * with its span, a preview of its line and the symbol it falls in. A page reads a bounded
   * share of the files, so it can be short, even empty, and still have `next_cursor`.
   */
  searchText(request: SearchTextRequest, options?: CallOptions): Promise<SearchTextResponse> {
    return this.call("graph.search_text", request, options);
  }

  /**
   * Definitions whose names are closest to a name that need not be exact (`graph.rank_symbols`):
   * exact, prefix, substring, subsequence, then misspelling, each symbol naming its `basis`.
   */
  rankSymbols(request: RankSymbolsRequest, options?: CallOptions): Promise<RankSymbolsResponse> {
    return this.call("graph.rank_symbols", request, options);
  }

  /**
   * The definition of the symbol at a position, from the language's compiler-backed provider
   * (`semantic.definition`): name `line` (and `column`), or `offset`. The answer reflects every
   * edit made before the call and says whether it is complete; a location is a workspace file,
   * an external file or a generated document.
   */
  definition(request: DefinitionRequest, options?: CallOptions): Promise<DefinitionResponse> {
    return this.call("semantic.definition", request, options);
  }

  /**
   * The references to the symbol at a position (`semantic.references`), its declarations
   * included unless `include_declaration` is false, a page at a time. A project the search did
   * not reach by the build's own structure is a `not_searched` gap.
   */
  references(request: ReferencesRequest, options?: CallOptions): Promise<ReferencesResponse> {
    return this.call("semantic.references", request, options);
  }

  /**
   * The diagnostics of a file, or of its project with `scope: "project"`
   * (`semantic.diagnostics`), a page at a time, naming what was analyzed.
   */
  diagnostics(request: DiagnosticsRequest, options?: CallOptions): Promise<DiagnosticsResponse> {
    return this.call("semantic.diagnostics", request, options);
  }

  /**
   * The text of a generated location's document at the locating answer's revision
   * (`semantic.generated_text`); `revision_expired` once the workspace has moved past it.
   */
  generatedText(request: GeneratedTextRequest, options?: CallOptions): Promise<GeneratedTextResponse> {
    return this.call("semantic.generated_text", request, options);
  }

  /**
   * What the provider says about the symbol at a position (`semantic.hover`): its
   * `signature` and its `documentation` as markdown. No `hover`, complete, means nothing there.
   */
  hover(request: HoverRequest, options?: CallOptions): Promise<HoverResponse> {
    return this.call("semantic.hover", request, options);
  }

  /**
   * The implementations of the interface, abstract or virtual member or type at a position
   * (`semantic.implementations`), a page at a time.
   */
  implementations(request: ImplementationsRequest, options?: CallOptions): Promise<ImplementationsResponse> {
    return this.call("semantic.implementations", request, options);
  }

  /**
   * The function at a position and its exact calls in `direction`, one level deep
   * (`semantic.call_hierarchy`), a page at a time. Ask again at a call's `item.location` to go
   * a level on.
   */
  callHierarchy(request: CallHierarchyRequest, options?: CallOptions): Promise<CallHierarchyResponse> {
    return this.call("semantic.call_hierarchy", request, options);
  }

  /**
   * Previews renaming the symbol at a position (`semantic.prepare_rename`): every edit per
   * file, and a `plan_id` bound to this workspace, its revision and each file's bytes. Writes
   * nothing.
   */
  prepareRename(request: PrepareRenameRequest, options?: CallOptions): Promise<PrepareRenameResponse> {
    return this.call("semantic.prepare_rename", request, options);
  }

  /**
   * Applies a prepared plan in the workspace it was prepared for (`edit.apply`). A plan whose
   * files or revision moved on is `plan_stale` and nothing is written; the answer's revision
   * already holds the written files.
   */
  applyEdit(workspaceId: WorkspaceIdStr, planId: EditPlanIdStr, options?: CallOptions): Promise<ApplyEditResponse> {
    return this.call("edit.apply", { workspace_id: workspaceId, plan_id: planId }, options);
  }

  /**
   * Asks the daemon to tell this connection what changes (`daemon.subscribe`): connections,
   * workspaces, index passes, workers and maintenance cycles. `onChange` is called with each
   * `crosscut/changed` notification until the connection closes or the returned function is
   * called; a `lagged` change means some were missed, so ask again for everything. A change
   * is sent after it is visible to the method that reads it.
   */
  async subscribe(onChange: (change: WireChange) => void, options: CallOptions = {}): Promise<() => void> {
    this.#listeners.add(onChange);
    try {
      await this.#call(TRANSPORT_METHODS.daemonSubscribe, undefined, options);
    } catch (error) {
      this.#listeners.delete(onChange);
      throw error;
    }
    return () => this.#listeners.delete(onChange);
  }

  /** Calls a method by name, for {@link CrosscutClient}. */
  [manage](method: string, params?: unknown): Promise<unknown> {
    return this.#call(method, params, {});
  }

  /** Closes the connection; the daemon releases its attachments and cancels its calls. */
  async close(): Promise<void> {
    this.#line.end();
    await this.#line.closed;
  }

  [Symbol.asyncDispose](): Promise<void> {
    return this.close();
  }

  #call(method: string, params: unknown, { signal }: CallOptions): Promise<unknown> {
    if (this.#closeError) return Promise.reject(this.#closeError);
    if (signal?.aborted) return Promise.reject(signal.reason);
    const id = this.#nextId++;
    const { promise, resolve, reject } = Promise.withResolvers<unknown>();
    const cancel = () => {
      if (this.#pending.has(id) && !this.#line.isClosed) {
        this.#line.send({ jsonrpc: "2.0", method: TRANSPORT_METHODS.cancel, params: { id } });
      }
    };
    signal?.addEventListener("abort", cancel, { once: true });
    const settle = () => signal?.removeEventListener("abort", cancel);
    this.#pending.set(id, {
      resolve: (value) => {
        settle();
        resolve(value);
      },
      reject: (error) => {
        settle();
        reject(error);
      },
    });
    const request: Record<string, unknown> = { jsonrpc: "2.0", id, method };
    if (params !== undefined) request.params = params;
    this.#line.send(request);
    return promise;
  }

  #answer(text: string): void {
    let message: { id?: unknown; method?: unknown; params?: unknown; result?: unknown; error?: WireError };
    try {
      message = JSON.parse(text);
    } catch {
      this.#fail(new DaemonUnavailableError(`The daemon sent a line that is not JSON: ${text}`));
      return;
    }
    if (message.id === undefined && typeof message.method === "string") {
      // A notification. Only `crosscut/changed` is sent, and only after a subscription.
      if (message.method === TRANSPORT_METHODS.changed) {
        for (const listener of this.#listeners) listener(message.params as WireChange);
      }
      return;
    }
    if (typeof message.id !== "number") {
      // An error with a null id answers a line the daemon could not read. This client never
      // sends one, so the connection's state is unknown: fail every call and close, which
      // releases the connection's attachments.
      this.#fail(message.error ? new CrosscutError(message.error) : new DaemonUnavailableError(text));
      return;
    }
    const pending = this.#pending.get(message.id);
    if (!pending) return;
    this.#pending.delete(message.id);
    if (message.error) pending.reject(new CrosscutError(message.error));
    else pending.resolve(message.result);
  }

  /** Fails every pending call and every later one with `error`, and closes. */
  #fail(error: Error): void {
    this.#closeError ??= error;
    const pending = [...this.#pending.values()];
    this.#pending.clear();
    for (const call of pending) call.reject(this.#closeError);
    this.#line.end();
  }
}
