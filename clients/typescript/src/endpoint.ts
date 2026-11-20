// Where a daemon keeps its state and which pipe it listens on: the same rules as the protocol
// crate's `endpoint` module. `crates/protocol/contract/state_dirs.json` and `pipe_names.json`
// hold both sides to them, since a different answer here would be a second daemon on the same
// database.

/** Selects a state directory other than the default, and with it a different daemon. */
export const HOME_ENV = "CROSSCUT_HOME";

/** Whether Windows (and Rust's `Path::is_absolute`) takes `path` as absolute. */
function isAbsolute(path: string): boolean {
  // A drive with a root (`C:\`, `C:/`), or a UNC, verbatim or device path (`\\server\share`).
  return /^[A-Za-z]:[\\/]/.test(path) || /^[\\/]{2}/.test(path);
}

/** `PathBuf::join` of a relative name: a separator only where the base lacks one. */
function join(base: string, name: string): string {
  if (/[\\/]$/.test(base) || /^[A-Za-z]:$/.test(base)) return base + name;
  return `${base}\\${name}`;
}

/** The state directory for `env`: `CROSSCUT_HOME`, or `%LOCALAPPDATA%\crosscut`. */
export function stateDir(env: Record<string, string | undefined> = Bun.env): string {
  const home = env[HOME_ENV];
  if (home) {
    if (!isAbsolute(home)) throw new Error(`${HOME_ENV} must be an absolute path, not ${home}`);
    return home;
  }
  const local = env.LOCALAPPDATA;
  if (!local) throw new Error(`LOCALAPPDATA is not set; set ${HOME_ENV} instead`);
  return join(local, "crosscut");
}

const FNV_OFFSET = 0xcbf29ce484222325n;
const FNV_PRIME = 0x100000001b3n;
const U64 = 0xffffffffffffffffn;

/** 64-bit FNV-1a of `text`'s UTF-8 bytes, as 16 hex digits. */
export function fnv1a64(text: string): string {
  let hash = FNV_OFFSET;
  for (const byte of new TextEncoder().encode(text)) {
    hash = ((hash ^ BigInt(byte)) * FNV_PRIME) & U64;
  }
  return hash.toString(16).padStart(16, "0");
}

/**
 * The pipe of the daemon whose state lives in `dir`. Windows compares paths without regard to
 * case or separator style, so neither changes the name: FNV-1a over the UTF-8 bytes of the
 * lowercased path with backslashes and no trailing separator.
 */
export function pipeName(dir: string): string {
  const text = dir.replaceAll("/", "\\").replace(/\\+$/, "").toLowerCase();
  return `\\\\.\\pipe\\crosscut-${fnv1a64(text)}`;
}
