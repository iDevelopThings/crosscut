"""Milestone 1 part B: what Codebase Memory MCP and one language server per worktree cost.

Run from anywhere, with the repositories given as label=path:

    python scripts/baseline/baseline.py ^
        --repo gameengine=F:\\GameDev\\GameEngine ^
        --repo tracker=F:\\Go\\tracker ^
        --repo coordinator=F:\\Node\\agent-coordinator-electrobun ^
        --worktrees F:\\global-agents\\crosscut-baseline --out <directory>

Labels select the workload in queries.json. Each repository gets two disposable
detached worktrees at its HEAD (A and a byte-identical sibling B) under --worktrees.
CBM runs against its own cache and runtime directory, so the user's indexes and
daemon are never touched. Every worktree, junction and CBM directory the run creates
is removed in a `finally`, and each repository's worktree list is compared with the
list taken before the run. Results go to <out>/results.json and <out>/summary.md.
Standard library only.
"""

import argparse
import ctypes
import datetime
import json
import os
import platform
import shutil
import statistics
import subprocess
import sys
import threading
import time
import traceback
import urllib.parse
import urllib.request
from pathlib import Path

sys.dont_write_bytecode = True  # keep the checkout free of __pycache__
sys.path.insert(0, str(Path(__file__).resolve().parent))
import winproc  # noqa: E402
from jsonrpc import Rpc, RpcError  # noqa: E402

HERE = Path(__file__).resolve().parent
LOCALAPPDATA = Path(os.environ["LOCALAPPDATA"])
HOME = Path.home()

CBM = shutil.which("codebase-memory-mcp") or str(LOCALAPPDATA / "Programs/codebase-memory-mcp/codebase-memory-mcp.exe")
GOPLS = shutil.which("gopls") or str(HOME / "go/bin/gopls.exe")
ROSLYN_TOOL = HOME / ".dotnet/tools/.store/roslyn-language-server"
TSLS = shutil.which("typescript-language-server") or str(HOME / ".bun/bin/typescript-language-server.exe")

# CBM refuses a cache or runtime directory that other users can write, and keeps a
# Unix-domain socket under the runtime directory, so the path must be private and short.
CBM_HOME = LOCALAPPDATA / "cbmb"
CBM_CONFIG = {"auto_index": "false", "auto_watch": "false", "watcher_enabled": "false", "ui_enabled": "false"}


def now():
    return datetime.datetime.now(datetime.timezone.utc).isoformat(timespec="seconds")


def run(args, cwd=None, env=None, check=True, timeout=None):
    p = subprocess.run(args, cwd=cwd, env=env, capture_output=True, text=True, encoding="utf-8", errors="replace", timeout=timeout)
    if check and p.returncode != 0:
        raise RuntimeError(f"{args} exited {p.returncode}: {p.stderr.strip()[:2000]}")
    return p


def git(repo, *args, check=True):
    return run(["git", "-C", str(repo), *args], check=check).stdout


def percentile(values, q):
    s = sorted(values)
    if not s:
        return None
    k = (len(s) - 1) * q
    lo, hi = int(k), min(int(k) + 1, len(s) - 1)
    return s[lo] + (s[hi] - s[lo]) * (k - lo)


def stats_ms(seconds):
    ms = [s * 1000 for s in seconds]
    return {
        "n": len(ms),
        "p50_ms": round(percentile(ms, 0.5), 2),
        "p95_ms": round(percentile(ms, 0.95), 2),
        "max_ms": round(max(ms), 2),
        "mean_ms": round(statistics.fmean(ms), 2),
    }


def mib(n):
    return round(n / (1024 * 1024), 1) if n is not None else None


def dir_size(path):
    total = 0
    for root, _, files in os.walk(path):
        for f in files:
            try:
                total += os.lstat(os.path.join(root, f)).st_size
            except OSError:
                pass
    return total


def files_with_sizes(path):
    out = {}
    for root, _, files in os.walk(path):
        for f in files:
            p = os.path.join(root, f)
            try:
                out[os.path.relpath(p, path)] = os.lstat(p).st_size
            except OSError:
                pass
    return out


def uri(path):
    return Path(path).resolve().as_uri()


def from_uri(u):
    parsed = urllib.parse.urlparse(u)
    return Path(urllib.request.url2pathname(urllib.parse.unquote(parsed.path)))


# ---------------------------------------------------------------------------
# Machine and repository state


def machine():
    class MEMORYSTATUSEX(ctypes.Structure):
        _fields_ = [("dwLength", ctypes.c_ulong), ("dwMemoryLoad", ctypes.c_ulong)] + [
            (n, ctypes.c_ulonglong) for n in ("ullTotalPhys", "ullAvailPhys", "ullTotalPageFile", "ullAvailPageFile",
                                              "ullTotalVirtual", "ullAvailVirtual", "ullAvailExtendedVirtual")]
    m = MEMORYSTATUSEX()
    m.dwLength = ctypes.sizeof(m)
    ctypes.windll.kernel32.GlobalMemoryStatusEx(ctypes.byref(m))
    return {
        "os": platform.platform(),
        "logical_cpus": os.cpu_count(),
        "ram_gib": round(m.ullTotalPhys / 2**30, 1),
        "ram_available_gib_at_start": round(m.ullAvailPhys / 2**30, 1),
        "python": sys.version.split()[0],
    }


def volume_fs(path):
    root = os.path.splitdrive(os.path.abspath(path))[0] + "\\"
    name = ctypes.create_unicode_buffer(64)
    ok = ctypes.windll.kernel32.GetVolumeInformationW(root, None, 0, None, None, None, name, 64)
    return name.value if ok else None


def roslyn_exe():
    versions = sorted(p.name for p in ROSLYN_TOOL.iterdir() if p.is_dir() and not p.name.startswith("."))
    v = versions[-1]
    return v, ROSLYN_TOOL / v / "roslyn-language-server.win-x64" / v / "tools/net10.0/win-x64/roslyn-language-server.exe"


def tool_versions(coordinator_root):
    def first_line(args):
        try:
            return run(args, check=False, timeout=60).stdout.strip().splitlines()[0]
        except Exception as e:  # noqa: BLE001
            return f"unavailable: {e}"
    ts_pkg = Path(coordinator_root) / "node_modules/typescript/package.json" if coordinator_root else None
    return {
        "codebase-memory-mcp": first_line([CBM, "--version"]),
        "gopls": first_line([GOPLS, "version"]),
        "go": first_line(["go", "version"]),
        "roslyn-language-server": roslyn_exe()[0],
        "dotnet-sdk": first_line(["dotnet", "--version"]),
        "typescript-language-server": first_line([TSLS, "--version"]),
        "typescript (workspace)": json.loads(ts_pkg.read_text())["version"] if ts_pkg and ts_pkg.exists() else None,
        "node": first_line(["node", "--version"]),
        "git": first_line(["git", "--version"]),
    }


def repo_state(path):
    status = git(path, "status", "--porcelain").splitlines()
    return {
        "path": str(path),
        "head": git(path, "rev-parse", "HEAD").strip(),
        "branch": git(path, "rev-parse", "--abbrev-ref", "HEAD").strip(),
        "dirty_entries": len(status),
        "dirty_sample": status[:10],
        "tracked_files": len(git(path, "ls-files").splitlines()),
        "worktrees": worktree_list(path),
    }


def worktree_list(path):
    return sorted(line[len("worktree "):] for line in git(path, "worktree", "list", "--porcelain").splitlines()
                  if line.startswith("worktree "))


def cache_state():
    def size_or_none(p):
        return mib(dir_size(p)) if p.exists() else None
    gocache = run(["go", "env", "GOCACHE"], check=False).stdout.strip()
    gomodcache = run(["go", "env", "GOMODCACHE"], check=False).stdout.strip()
    return {
        "cbm": "cold: a fresh cache and runtime directory per run, configured " + json.dumps(CBM_CONFIG),
        "gopls_file_cache": "empty per run (GOPLSCACHE under --out), shared by A and B",
        "go_build_cache": "warm from earlier use, not cleared: " + gocache,
        "go_module_cache": "warm from earlier use, not cleared: " + gomodcache,
        "nuget_packages": "warm from earlier use, not cleared: " + str(HOME / ".nuget/packages"),
        "typescript": "node_modules of the main checkout, joined into each worktree",
        "file_system_cache": "not flushed; worktrees are freshly written, so their files are likely in memory",
    }


# ---------------------------------------------------------------------------
# Worktrees


class Worktrees:
    def __init__(self, parent):
        self.parent = Path(parent)
        self.created = []   # (repo, path)
        self.junctions = []  # paths
        self.parent_created = False

    def add(self, repo, name):
        if not self.parent.exists():
            self.parent.mkdir(parents=True)
            self.parent_created = True
        path = self.parent / name
        if path.exists():
            raise RuntimeError(f"{path} already exists; remove it or choose another --worktrees")
        t = time.perf_counter()
        git(repo, "worktree", "add", "--detach", str(path), "HEAD")
        self.created.append((repo, path))
        return path, time.perf_counter() - t

    def junction(self, link, target):
        run(["cmd", "/c", "mklink", "/J", str(link), str(target)])
        self.junctions.append(Path(link))

    def cleanup(self, log):
        ok = True
        for link in self.junctions:
            # rmdir removes a junction itself and never what it points to.
            if os.path.lexists(link):
                run(["cmd", "/c", "rmdir", str(link)], check=False)
            if os.path.lexists(link):
                log(f"junction {link} could not be removed; leaving its worktree in place")
                ok = False
        for repo, path in reversed(self.created):
            if any(str(j).startswith(str(path)) and os.path.lexists(j) for j in self.junctions):
                continue
            p = run(["git", "-C", str(repo), "worktree", "remove", "--force", str(path)], check=False)
            if p.returncode != 0:
                log(f"git worktree remove {path}: {p.stderr.strip()}")
                ok = False
            git(repo, "worktree", "prune")
        if self.parent_created and self.parent.exists() and not any(self.parent.iterdir()):
            self.parent.rmdir()
        return ok


# ---------------------------------------------------------------------------
# Graph provider: Codebase Memory MCP


class Cbm:
    """One CBM MCP session against a private cache and runtime directory."""

    def __init__(self, home, log_dir):
        self.home = Path(home)
        self.cache = self.home / "cache"
        self.runtime = self.home / "run"
        self.cache.mkdir(parents=True)
        self.runtime.mkdir(parents=True)
        self.env = dict(os.environ, CBM_CACHE_DIR=str(self.cache), CBM_RUNTIME_DIR=str(self.runtime))
        self.log_dir = log_dir
        for key, value in CBM_CONFIG.items():
            run([CBM, "config", "set", key, value], cwd=self.home, env=self.env)
        self.config = run([CBM, "config", "list"], cwd=self.home, env=self.env).stdout
        self.before = {pid for pid, _, exe in winproc.processes() if exe.lower().startswith("codebase-memory")}
        self.stderr = open(Path(log_dir) / "cbm-stderr.log", "wb")
        self.proc = subprocess.Popen([CBM], cwd=self.home, env=self.env, stdin=subprocess.PIPE,
                                     stdout=subprocess.PIPE, stderr=self.stderr)
        self.sampler = winproc.Sampler([self.proc.pid]).start()
        self.rpc = Rpc(self.proc, "line", name="cbm")
        self.rpc.request("initialize", {
            "protocolVersion": "2025-06-18",
            "capabilities": {},
            "clientInfo": {"name": "crosscut-baseline", "version": "1"},
        }, timeout=120)
        self.rpc.notify("notifications/initialized")
        # The frontend starts or joins a daemon; with a private runtime directory it is a new one.
        self.daemons = []
        deadline = time.monotonic() + 30
        while time.monotonic() < deadline and not self.daemons:
            self.call("list_projects", {})
            self.daemons = [pid for pid, _, exe in winproc.processes()
                            if exe.lower().startswith("codebase-memory") and pid not in self.before and pid != self.proc.pid]
            if not self.daemons:
                time.sleep(0.5)
        for pid in self.daemons:
            self.sampler.add_root(pid)

    def call(self, tool, arguments, timeout=3600):
        result, elapsed = self.rpc.request("tools/call", {"name": tool, "arguments": arguments}, timeout=timeout)
        text = "".join(c.get("text", "") for c in (result or {}).get("content", []) if c.get("type") == "text")
        return {"error": bool((result or {}).get("isError")), "text": text}, elapsed

    def project_name(self, path):
        text, _ = self.call("list_projects", {"limit": 500})
        guess = str(Path(path)).replace(":", "").replace("\\", "-").replace("/", "-")
        if guess not in text["text"]:
            raise RuntimeError(f"no CBM project for {path}; list_projects said:\n{text['text'][:3000]}")
        return guess

    def index_files(self):
        return {k: v for k, v in files_with_sizes(self.cache).items() if not k.startswith("logs")}

    def graph_call(self, project, q):
        if q["op"] == "definition":
            return self.call("search_graph", {"project": project, "name_pattern": f"^{q['name']}$", "limit": 50})
        if q["op"] == "callers":
            return self.call("trace_path", {"project": project, "function_name": q["name"], "direction": "inbound", "depth": 1})
        if q["op"] == "text":
            return self.call("search_code", {"project": project, "pattern": q["pattern"], "limit": 50})
        if q["op"] == "outline":
            return self.call("get_file_outline", {"project": project, "file_path": q["file"]})
        raise ValueError(q["op"])

    def close(self):
        try:
            self.proc.stdin.close()
        except OSError:
            pass
        try:
            self.proc.wait(timeout=15)
        except subprocess.TimeoutExpired:
            self.proc.kill()
        alive = winproc.wait_gone(self.daemons, timeout=30)
        for pid in alive:
            run(["taskkill", "/F", "/T", "/PID", str(pid)], check=False)
        self.sampler.stop()
        self.stderr.close()
        return sorted(alive)


def measure_graph(trees, workload, out_dir, samples, log):
    home = CBM_HOME / datetime.datetime.now().strftime("%H%M%S")
    result = {"steps": [], "queries": {}}
    cbm = None
    try:
        cbm = Cbm(home, out_dir)
        result["config"] = cbm.config
        result["daemon_pids"] = cbm.daemons

        def step(name, path, label):
            before = cbm.index_files()
            cbm.sampler.sample()
            cbm.sampler.reset_peak()
            r, elapsed = cbm.call("index_repository", {"repo_path": str(path)})
            if r["error"]:
                raise RuntimeError(f"index_repository {path}: {r['text'][:2000]}")
            peak = cbm.sampler.peak
            time.sleep(2)
            steady = cbm.sampler.sample()
            after = cbm.index_files()
            changed = {k: after[k] - before.get(k, 0) for k in after if after[k] != before.get(k)}
            entry = {
                "step": name, "repository": label, "path": str(path),
                "seconds": round(elapsed, 2),
                "peak_private_mib": mib(peak), "steady_private_mib": mib(steady),
                "cache_total_mib": mib(sum(after.values())),
                "cache_delta_mib": mib(sum(after.values()) - sum(before.values())),
                "files_changed": {k: mib(v) for k, v in sorted(changed.items())},
                "response": r["text"][:1500],
            }
            result["steps"].append(entry)
            log(f"  {name}: {entry['seconds']} s, peak {entry['peak_private_mib']} MiB, steady {entry['steady_private_mib']} MiB, cache +{entry['cache_delta_mib']} MiB")
            return entry

        ge = trees.get("gameengine")
        first = "gameengine" if ge else next(iter(trees))
        a, b = trees[first]["a"], trees[first]["b"]
        step("index first checkout", a, first)
        step("index identical sibling", b, first)
        probe = workload[first]["semantic"][0]["file"]
        target = a / probe
        original = target.read_bytes()
        target.write_bytes(original + b"\n// crosscut baseline: one-file change\n")
        try:
            step("reindex after one-file change", a, first)
        finally:
            target.write_bytes(original)
        for label in trees:
            if label != first:
                step(f"index second repository ({label})", trees[label]["a"], label)

        for label in trees:
            project = cbm.project_name(trees[label]["a"])
            per_query = []
            all_latencies = []
            for q in workload[label]["graph"]:
                for _ in range(2):
                    cbm.graph_call(project, q)
                lat = []
                first_result = None
                for _ in range(samples):
                    r, elapsed = cbm.graph_call(project, q)
                    lat.append(elapsed)
                    first_result = first_result or r
                all_latencies += lat
                per_query.append({"query": q, **stats_ms(lat), "error": first_result["error"],
                                  "result_bytes": len(first_result["text"]), "result": first_result["text"][:1200]})
            result["queries"][label] = {"project": project, "all": stats_ms(all_latencies), "per_query": per_query}
            log(f"  queries {label}: p50 {result['queries'][label]['all']['p50_ms']} ms, p95 {result['queries'][label]['all']['p95_ms']} ms")
        cbm.sampler.sample()
        result["final_private_mib"] = mib(cbm.sampler.last)
        result["peak_private_by_process_mib"] = {f"{pid} {cbm.sampler.exes.get(pid)}": mib(v) for pid, v in cbm.sampler.peak_by_pid.items()}
        result["samples"] = cbm.sampler.samples
    finally:
        if cbm is not None:
            result["daemons_left_running"] = cbm.close()
        if home.exists():
            shutil.rmtree(home)
        result["cbm_directory_removed"] = not home.exists()
    return result


# ---------------------------------------------------------------------------
# Semantic: one language server per worktree


def lsp_spec(language, worktree, out_dir, tag):
    if language == "csharp":
        version, exe = roslyn_exe()
        logs = Path(out_dir) / f"roslyn-logs-{tag}"
        logs.mkdir(exist_ok=True)
        # The command line, environment and settings of GameEngine's cclsp.json.
        return {
            "args": [str(exe), "--stdio", "--autoLoadProjects", "100", "--logLevel", "Information",
                     "--telemetryLevel", "off", "--extensionLogDirectory", str(logs)],
            "root": worktree / ".lsp",
            "env": {"MSBUILDDISABLENODEREUSE": "1", "Platform": "AnyCPU", "DOTNET_gcServer": "0",
                    "DOTNET_GCConserveMemory": "7", "UseSharedCompilation": "false", "DOTNET_PROCESSOR_COUNT": "4"},
            "settings": {"csharp|background_analysis.dotnet_analyzer_diagnostics_scope": "openFiles",
                         "csharp|background_analysis.dotnet_compiler_diagnostics_scope": "openFiles"},
            "language_id": "csharp",
            "ready": "workspace/projectInitializationComplete",
        }
    if language == "go":
        # An empty gopls file cache per run, shared by A and B as the user's one cache would be,
        # so A's start is cold and B shows what the shared on-disk cache saves.
        cache = Path(out_dir) / "gopls-cache"
        cache.mkdir(exist_ok=True)
        return {"args": [GOPLS], "root": worktree, "env": {"GOPLSCACHE": str(cache)}, "settings": {},
                "language_id": "go", "ready": None}
    if language == "typescript":
        return {"args": [TSLS, "--stdio"], "root": worktree, "env": {}, "settings": {}, "language_id": "typescript", "ready": None}
    raise ValueError(language)


def position(worktree, probe):
    text = (worktree / probe["file"]).read_text(encoding="utf-8")
    count = text.count(probe["find"])
    if count == 0:
        raise RuntimeError(f"{probe['file']}: {probe['find']!r} not found")
    idx = text.index(probe["find"]) + probe["find"].index(probe["at"])
    line = text.count("\n", 0, idx)
    line_start = text.rfind("\n", 0, idx) + 1
    character = len(text[line_start:idx].encode("utf-16-le")) // 2
    return {"line": line, "character": character, "occurrences": count}


def locations(result, worktree):
    if result is None:
        return []
    items = result if isinstance(result, list) else [result]
    out = []
    for item in items:
        u = item.get("targetUri") or item.get("uri")
        rng = item.get("targetSelectionRange") or item.get("range")
        try:
            rel = os.path.relpath(from_uri(u), worktree).replace("\\", "/")
        except ValueError:
            rel = u
        out.append((rel, rng["start"]["line"] if rng else None))
    return out


class Server:
    def __init__(self, language, worktree, out_dir, tag, log):
        self.spec = lsp_spec(language, worktree, out_dir, tag)
        self.worktree = worktree
        self.tag = tag
        self.log = log
        self.events = []
        self.ready_at = None
        self.ready = threading.Event()
        self.job = winproc.Job()
        self.stderr = open(Path(out_dir) / f"lsp-stderr-{tag}.log", "wb")
        env = dict(os.environ, **self.spec["env"])
        self.t0 = time.perf_counter()
        self.proc = self.job.spawn(self.spec["args"], cwd=self.spec["root"], env=env, stdin=subprocess.PIPE,
                                   stdout=subprocess.PIPE, stderr=self.stderr)
        self.sampler = winproc.Sampler([self.proc.pid]).start()
        self.rpc = Rpc(self.proc, "lsp", on_request=self._request, on_notification=self._notification, name=tag)

    def _request(self, method, params):
        if method == "workspace/configuration":
            return [self.spec["settings"].get(item.get("section")) for item in params.get("items", [])]
        if method == "workspace/workspaceFolders":
            return [{"uri": uri(self.spec["root"]), "name": self.spec["root"].name}]
        if method == "workspace/applyEdit":
            return {"applied": False}
        return None

    def _notification(self, method, params):
        at = round(time.perf_counter() - self.t0, 3)
        if method == "$/progress":
            value = (params or {}).get("value", {})
            if value.get("kind") in ("begin", "end"):
                self.events.append((at, f"progress {value.get('kind')} {value.get('title', '')}".strip()))
        elif method in ("window/showMessage", "window/_roslyn_showToast"):
            self.events.append((at, f"{method}: {json.dumps(params)[:400]}"))
        elif method in ("window/logMessage", "textDocument/publishDiagnostics"):
            pass
        else:
            self.events.append((at, method))
        if self.spec["ready"] and method == self.spec["ready"]:
            self.ready_at = at
            self.ready.set()

    def start(self, probes):
        root = self.spec["root"]
        _, init_s = self.rpc.request("initialize", {
            "processId": os.getpid(),
            "rootUri": uri(root),
            "workspaceFolders": [{"uri": uri(root), "name": root.name}],
            "capabilities": {
                "general": {"positionEncodings": ["utf-16"]},
                "window": {"workDoneProgress": True},
                "workspace": {"configuration": True, "workspaceFolders": True},
                "textDocument": {
                    "synchronization": {"didSave": False},
                    "definition": {"linkSupport": True},
                    "references": {},
                    "publishDiagnostics": {},
                },
            },
        }, timeout=600)
        self.rpc.notify("initialized", {})
        opened = set()
        for probe in probes:
            if probe["file"] in opened:
                continue
            opened.add(probe["file"])
            self.rpc.notify("textDocument/didOpen", {"textDocument": {
                "uri": uri(self.worktree / probe["file"]), "languageId": self.spec["language_id"], "version": 1,
                "text": (self.worktree / probe["file"]).read_text(encoding="utf-8")}})
        return init_s

    def query(self, probe, pos, timeout=600):
        params = {"textDocument": {"uri": uri(self.worktree / probe["file"])},
                  "position": {"line": pos["line"], "character": pos["character"]}}
        if probe["op"] == "references":
            params["context"] = {"includeDeclaration": True}
            return self.rpc.request("textDocument/references", params, timeout=timeout)
        return self.rpc.request("textDocument/definition", params, timeout=timeout)

    def wait_first_answer(self, probe, pos, deadline_s=900):
        """Time from spawn until the first definition probe resolves to its expected file."""
        attempts = 0
        deadline = time.monotonic() + deadline_s
        last = None
        while time.monotonic() < deadline:
            attempts += 1
            try:
                result, _ = self.query(probe, pos, timeout=deadline_s)
                last = locations(result, self.worktree)
                if any(path == probe["expect"] for path, _ in last):
                    return time.perf_counter() - self.t0, attempts, last
            except RpcError as e:
                last = str(e)
            time.sleep(0.25)
        raise TimeoutError(f"{self.tag}: definition never resolved to {probe['expect']}; last answer {last}")

    def memory(self):
        return {"job_peak_mib": mib(self.job.peak()), "sampled_peak_mib": mib(self.sampler.peak),
                "now_mib": mib(self.sampler.sample()), **self.job.accounting()}

    def stop(self):
        try:
            self.rpc.request("shutdown", None, timeout=20)
            self.rpc.notify("exit")
            self.proc.wait(timeout=20)
        except Exception:  # noqa: BLE001
            pass
        self.sampler.stop()
        pids = list(winproc.tree([self.proc.pid]).keys()) if self.proc.poll() is None else []
        self.job.close()  # kills whatever is left in the job
        self.stderr.close()
        return winproc.wait_gone(pids, timeout=20)


def measure_semantic(trees, workload, out_dir, samples, log):
    out = {}
    for label, wts in trees.items():
        language = workload[label]["language"]
        probes = workload[label]["semantic"]
        entry = {"language": language, "servers": []}
        out[label] = entry
        servers = []
        try:
            for tag in ("a", "b"):
                wt = wts[tag]
                positions = [position(wt, p) for p in probes]
                server = Server(language, wt, out_dir, f"{label}-{tag}", log)
                servers.append(server)
                init_s = server.start(probes)
                first = probes[0]
                cold_s, attempts, answer = server.wait_first_answer(first, positions[0])
                if server.spec["ready"]:
                    server.ready.wait(900)
                memory_cold = server.memory()
                record = {
                    "worktree": tag, "args": server.spec["args"], "root": str(server.spec["root"]),
                    "initialize_ms": round(init_s * 1000, 1),
                    "cold_first_definition_s": round(cold_s, 2), "cold_attempts": attempts, "cold_answer": answer,
                    "ready_notification_s": server.ready_at, "memory_at_first_answer": memory_cold,
                }
                if tag == "a":
                    probe_results = []
                    for probe, pos in zip(probes, positions):
                        for _ in range(2):
                            server.query(probe, pos)
                        lat = []
                        result = None
                        for _ in range(samples):
                            result, elapsed = server.query(probe, pos)
                            lat.append(elapsed)
                        locs = locations(result, wt)
                        item = {"probe": probe, "position": pos, **stats_ms(lat), "locations": len(locs)}
                        if probe["op"] == "definition":
                            item["answer"] = locs
                            item["expected_found"] = any(p == probe["expect"] for p, _ in locs)
                        probe_results.append(item)
                    record["warm"] = probe_results
                    time.sleep(3)
                    record["memory_after_warm"] = server.memory()
                record["events"] = server.events[:60]
                entry["servers"].append(record)
                log(f"  {label}-{tag}: cold {record['cold_first_definition_s']} s, job peak {memory_cold['job_peak_mib']} MiB")
            time.sleep(3)
            together = [s.memory() for s in servers]
            entry["both_running"] = {
                "now_mib": round(sum(m["now_mib"] for m in together), 1),
                "job_peaks_mib": [m["job_peak_mib"] for m in together],
                "processes": [m["processes_active"] for m in together],
            }
            log(f"  {label}: both servers now {entry['both_running']['now_mib']} MiB")
        except Exception as e:  # noqa: BLE001
            entry["error"] = f"{type(e).__name__}: {e}"
            entry["traceback"] = traceback.format_exc()
            log(f"  {label}: FAILED {entry['error']}")
        finally:
            entry["left_running"] = []
            for s in servers:
                entry["left_running"] += sorted(s.stop())
    return out


def prepare_semantics(trees, roots, workload, log):
    prep = {}
    for label, wts in trees.items():
        language = workload[label]["language"]
        for tag, wt in wts.items():
            if language == "csharp":
                t = time.perf_counter()
                run(["dotnet", "restore", str(wt / ".lsp" / "Kiln.All.slnx"), "--verbosity", "quiet"], cwd=wt, timeout=1800)
                prep[f"{label}-{tag}"] = f"dotnet restore .lsp/Kiln.All.slnx: {time.perf_counter() - t:.1f} s (not built)"
            elif language == "typescript":
                roots_nm = Path(roots[label]) / "node_modules"
                trees_nm = wt / "node_modules"
                trees_nm_parent = trees_nm.parent
                assert trees_nm_parent == wt
                WT.junction(trees_nm, roots_nm)
                prep[f"{label}-{tag}"] = f"node_modules junction to {roots_nm}"
            else:
                prep[f"{label}-{tag}"] = "none"
            log(f"  prepared {label}-{tag}: {prep[f'{label}-{tag}']}")
    return prep


# ---------------------------------------------------------------------------


WT = None


def summary(results):
    lines = [f"# Baseline {results['started']}", ""]
    g = results.get("graph")
    if g and g.get("steps"):
        lines += ["## Codebase Memory MCP", "", "| Step | Seconds | Peak private MiB | Steady private MiB | Cache +MiB |", "|---|---|---|---|---|"]
        for s in g["steps"]:
            lines.append(f"| {s['step']} ({s['repository']}) | {s['seconds']} | {s['peak_private_mib']} | {s['steady_private_mib']} | {s['cache_delta_mib']} |")
        lines += ["", "| Repository | Queries × samples | p50 ms | p95 ms | max ms |", "|---|---|---|---|---|"]
        for label, q in g.get("queries", {}).items():
            a = q["all"]
            lines.append(f"| {label} | {len(q['per_query'])} × {a['n'] // max(1, len(q['per_query']))} | {a['p50_ms']} | {a['p95_ms']} | {a['max_ms']} |")
        lines.append("")
    s = results.get("semantic")
    if s:
        lines += ["## One language server per worktree", "",
                  "| Repository | Worktree | Cold first definition s | Job peak MiB | Private at end MiB (A after warm queries, B after first answer) | Processes |", "|---|---|---|---|---|---|"]
        for label, e in s.items():
            for r in e.get("servers", []):
                m = r.get("memory_after_warm") or r["memory_at_first_answer"]
                lines.append(f"| {label} | {r['worktree']} | {r['cold_first_definition_s']} | {m['job_peak_mib']} | {m['now_mib']} | {m['processes_active']} |")
            if "both_running" in e:
                lines.append(f"| {label} | a+b now | | | {e['both_running']['now_mib']} | |")
            if "error" in e:
                lines.append(f"| {label} | error | {e['error']} | | | |")
        lines += ["", "| Repository | Probe | p50 ms | p95 ms | Locations |", "|---|---|---|---|---|"]
        for label, e in s.items():
            for r in e.get("servers", []):
                for w in r.get("warm", []):
                    p = w["probe"]
                    lines.append(f"| {label} | {p['op']} {p['at']} ({p['file']}) | {w['p50_ms']} | {w['p95_ms']} | {w['locations']}{'' if w.get('expected_found', True) else ' (expected file missing)'} |")
    return "\n".join(lines) + "\n"


def main():
    global WT
    ap = argparse.ArgumentParser()
    ap.add_argument("--repo", action="append", required=True, help="label=path; label selects the workload in queries.json")
    ap.add_argument("--worktrees", required=True, help="parent directory for the disposable worktrees")
    ap.add_argument("--out", required=True)
    ap.add_argument("--samples", type=int, default=20)
    ap.add_argument("--phase", choices=["all", "graph", "semantic"], default="all")
    args = ap.parse_args()

    workload = json.loads((HERE / "queries.json").read_text(encoding="utf-8"))["repositories"]
    roots = {}
    for item in args.repo:
        label, _, path = item.partition("=")
        if label not in workload:
            sys.exit(f"no workload named {label} in queries.json")
        roots[label] = Path(path).resolve()
    out_dir = Path(args.out)
    out_dir.mkdir(parents=True, exist_ok=True)
    log_file = open(out_dir / "run.log", "a", encoding="utf-8")

    def log(msg):
        line = f"{datetime.datetime.now().strftime('%H:%M:%S')} {msg}"
        print(line, flush=True)
        log_file.write(line + "\n")
        log_file.flush()

    results = {
        "started": now(), "command": sys.argv, "machine": machine(), "samples": args.samples,
        "tools": tool_versions(roots.get("coordinator")), "caches": cache_state(),
        "worktree_volume": volume_fs(args.worktrees),
        "repositories": {label: repo_state(path) for label, path in roots.items()},
    }
    WT = Worktrees(args.worktrees)
    trees = {}
    try:
        log("creating worktrees")
        for label, path in roots.items():
            trees[label] = {}
            for tag in ("a", "b"):
                wt, secs = WT.add(path, f"{label}-{tag}")
                trees[label][tag] = wt
                log(f"  {wt} in {secs:.1f} s")
            same = git(trees[label]["a"], "rev-parse", "HEAD") == git(trees[label]["b"], "rev-parse", "HEAD")
            results["repositories"][label]["siblings_identical"] = same and not git(trees[label]["a"], "status", "--porcelain") and not git(trees[label]["b"], "status", "--porcelain")
        if args.phase in ("all", "graph"):
            log("graph: Codebase Memory MCP")
            results["graph"] = measure_graph(trees, workload, out_dir, args.samples, log)
        if args.phase in ("all", "semantic"):
            log("semantic: preparing worktrees")
            results["semantic_preparation"] = prepare_semantics(trees, roots, workload, log)
            log("semantic: one server per worktree")
            results["semantic"] = measure_semantic(trees, workload, out_dir, args.samples, log)
    except Exception as e:  # noqa: BLE001
        results["error"] = f"{type(e).__name__}: {e}"
        results["traceback"] = traceback.format_exc()
        log(f"FAILED: {results['error']}")
    finally:
        log("cleaning up")
        results["cleanup_ok"] = WT.cleanup(log)
        results["worktrees_restored"] = {label: worktree_list(path) == results["repositories"][label]["worktrees"]
                                         for label, path in roots.items()}
        results["finished"] = now()
        (out_dir / "results.json").write_text(json.dumps(results, indent=2, default=str), encoding="utf-8")
        (out_dir / "summary.md").write_text(summary(results), encoding="utf-8")
        log(f"worktree lists restored: {results['worktrees_restored']}; results in {out_dir}")


if __name__ == "__main__":
    main()
