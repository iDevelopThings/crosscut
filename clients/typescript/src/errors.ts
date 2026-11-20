import type { ErrorCode, ErrorData, WireError } from "./wire.ts";

/**
 * A call the daemon answered with an error. Branch on `data.code` (or {@link CrosscutError.is}),
 * never on the message or the JSON-RPC code.
 */
export class CrosscutError extends Error {
  override readonly name = "CrosscutError";
  /** The JSON-RPC code, determined by `data.code`. */
  readonly rpcCode: WireError["code"];
  /** The typed failure: its `code` and that failure's fields. */
  readonly data: ErrorData;

  constructor(error: WireError) {
    super(error.message);
    this.rpcCode = error.code;
    this.data = error.data;
  }

  get code(): ErrorCode {
    return this.data.code;
  }

  /** Narrows `data` to the failure named `code`. */
  is<C extends ErrorCode>(code: C): this is CrosscutError & { data: Extract<ErrorData, { code: C }> } {
    return this.data.code === code;
  }
}

/** The daemon refused the connection, typically because it speaks another protocol version. */
export class CrosscutRefusedError extends Error {
  override readonly name = "CrosscutRefusedError";
  constructor(
    /** The daemon's sentence for the user. */
    message: string,
    /** The protocol version the daemon speaks. */
    readonly daemonVersion: number,
  ) {
    super(message);
  }
}

/** The connection closed before the call was answered, or was already closed. */
export class ConnectionClosedError extends Error {
  override readonly name = "ConnectionClosedError";
  constructor(message = "The Crosscut connection is closed.") {
    super(message);
  }
}

/** No daemon could be reached, or started. */
export class DaemonUnavailableError extends Error {
  override readonly name = "DaemonUnavailableError";
  /** No daemon is running at all, as opposed to one that could not be reached or started. */
  readonly notRunning: boolean;

  constructor(message: string, { notRunning = false }: { notRunning?: boolean } = {}) {
    super(message);
    this.notRunning = notRunning;
  }
}
