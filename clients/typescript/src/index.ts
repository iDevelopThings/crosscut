export {
  connect,
  CrosscutClient,
  daemonStatus,
  startDaemon,
  stopDaemon,
  type CallOptions,
  type ConnectOptions,
  type DaemonOptions,
} from "./client.ts";
export { HOME_ENV, pipeName, stateDir } from "./endpoint.ts";
export {
  ConnectionClosedError,
  CrosscutError,
  CrosscutRefusedError,
  DaemonUnavailableError,
} from "./errors.ts";
export * from "./wire.ts";
