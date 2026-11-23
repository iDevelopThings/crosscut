// Who serves a pipe. A pipe name is machine-wide, so whoever creates it first serves it; the
// client asks Windows which process serves an instance of the name
// (`GetNamedPipeServerProcessId`) and refuses one that runs as another user, before it sends
// anything (ADR 0002, section 2). Bun's socket does not expose its handle, so the check opens
// an instance of its own and closes it unused; the daemon ignores a connection that sends
// nothing.

import { dlopen, FFIType, type Pointer, ptr, read } from "bun:ffi";
import { DaemonUnavailableError } from "./errors.ts";

const GENERIC_READ = 0x80000000;
const GENERIC_WRITE = 0x40000000;
const OPEN_EXISTING = 3;
const INVALID_HANDLE = 0xffffffffffffffffn;
const ERROR_FILE_NOT_FOUND = 2;
const ERROR_PIPE_BUSY = 231;
const PROCESS_QUERY_LIMITED_INFORMATION = 0x1000;
const TOKEN_QUERY = 0x0008;
const TOKEN_USER = 1;

let native: ReturnType<typeof load> | undefined;

function load() {
  const kernel = dlopen("kernel32.dll", {
    CreateFileW: {
      args: [FFIType.ptr, FFIType.u32, FFIType.u32, FFIType.ptr, FFIType.u32, FFIType.u32, FFIType.u64],
      returns: FFIType.u64,
    },
    GetLastError: { args: [], returns: FFIType.u32 },
    GetNamedPipeServerProcessId: { args: [FFIType.u64, FFIType.ptr], returns: FFIType.i32 },
    OpenProcess: { args: [FFIType.u32, FFIType.i32, FFIType.u32], returns: FFIType.u64 },
    GetCurrentProcess: { args: [], returns: FFIType.u64 },
    CloseHandle: { args: [FFIType.u64], returns: FFIType.i32 },
  });
  const advapi = dlopen("advapi32.dll", {
    OpenProcessToken: { args: [FFIType.u64, FFIType.u32, FFIType.ptr], returns: FFIType.i32 },
    GetTokenInformation: {
      args: [FFIType.u64, FFIType.u32, FFIType.ptr, FFIType.u32, FFIType.ptr],
      returns: FFIType.i32,
    },
    EqualSid: { args: [FFIType.ptr, FFIType.ptr], returns: FFIType.i32 },
  });
  return { kernel: kernel.symbols, advapi: advapi.symbols };
}

function wide(text: string): Uint16Array {
  const units = new Uint16Array(text.length + 1);
  for (let i = 0; i < text.length; i++) units[i] = text.charCodeAt(i);
  return units;
}

/** The `TOKEN_USER` of `process`, whose first field points at the user's SID, or `undefined`. */
function tokenUser(process: bigint): BigUint64Array | undefined {
  const { kernel, advapi } = (native ??= load());
  const token = new BigUint64Array(1);
  if (!advapi.OpenProcessToken(process, TOKEN_QUERY, token)) return undefined;
  try {
    // u64 elements keep the buffer aligned for TOKEN_USER; 256 bytes hold any SID.
    const buffer = new BigUint64Array(32);
    const length = new Uint32Array(1);
    if (!advapi.GetTokenInformation(token[0]!, TOKEN_USER, buffer, buffer.byteLength, length)) return undefined;
    return buffer;
  } finally {
    kernel.CloseHandle(token[0]!);
  }
}

/** Whether `process` runs as the user this process runs as. */
export function runsAsThisUser(process: bigint): boolean {
  const { kernel, advapi } = (native ??= load());
  const mine = tokenUser(kernel.GetCurrentProcess());
  const theirs = tokenUser(process);
  if (!mine || !theirs) return false;
  // TOKEN_USER starts with the SID's address, which points into the same buffer.
  return advapi.EqualSid(read.ptr(ptr(mine), 0) as Pointer, read.ptr(ptr(theirs), 0) as Pointer) !== 0;
}

/**
 * Checks who serves `pipe`: `"missing"` when no instance exists, `"busy"` when every instance
 * is in use, `"ours"` when its server runs as this user. Throws when another user's process
 * serves it, or its owner cannot be read.
 */
export function pipeOwner(pipe: string): "missing" | "busy" | "ours" {
  const { kernel } = (native ??= load());
  const handle = kernel.CreateFileW(wide(pipe), GENERIC_READ | GENERIC_WRITE, 0, null, OPEN_EXISTING, 0, 0n);
  if (handle === INVALID_HANDLE) {
    const error = kernel.GetLastError();
    if (error === ERROR_FILE_NOT_FOUND) return "missing";
    if (error === ERROR_PIPE_BUSY) return "busy";
    throw new DaemonUnavailableError(`Cannot open ${pipe} to check who serves it (error ${error}).`);
  }
  let pid: number;
  try {
    const out = new Uint32Array(1);
    if (!kernel.GetNamedPipeServerProcessId(handle, out)) {
      throw new DaemonUnavailableError(`Cannot tell which process serves ${pipe} (error ${kernel.GetLastError()}).`);
    }
    pid = out[0]!;
  } finally {
    kernel.CloseHandle(handle);
  }
  if (!processRunsAsThisUser(pid)) {
    throw new DaemonUnavailableError(
      `${pipe} is served by process ${pid}, which does not run as you (or whose owner cannot be read); Crosscut sends it nothing. End that process, or set CROSSCUT_HOME to use another pipe.`,
    );
  }
  return "ours";
}

/** Whether process `pid` runs as this user; `false` when it cannot be opened or read. */
export function processRunsAsThisUser(pid: number): boolean {
  const { kernel } = (native ??= load());
  const process = kernel.OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
  if (process === 0n) return false;
  try {
    return runsAsThisUser(process);
  } finally {
    kernel.CloseHandle(process);
  }
}
