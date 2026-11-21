"""Gate B (ADR 0003 §5): one gopls daemon serving eight worktrees of Tracker as sessions rooted at
one base checkout with overlays, against sessions rooted at the worktrees themselves.

    python scripts/gate-b/gate_b.py prepare    <out>   base and eight worktrees with the edits on disk;
                                                       records the Go build cache and tool state
    python scripts/gate-b/gate_b.py standalone <out>   one stdio gopls on the base: the reference size
    python scripts/gate-b/gate_b.py shared     <out>   one daemon, sessions 1..8 rooted at the base,
                                                       each with its overlay as open documents
    python scripts/gate-b/gate_b.py own        <out>   one daemon, sessions 1..8 rooted at worktrees
    python scripts/gate-b/gate_b.py control    <out>   as shared, but saving the opened documents as the
                                                       worker does today: the negative control
    python scripts/gate-b/gate_b.py memlimit   <out>   as shared, with GOMEMLIMIT=1GiB on the daemon
    python scripts/gate-b/gate_b.py order      <out>   as shared, with session 2's overlay opened fifth
    python scripts/gate-b/gate_b.py plain      <out>   five sessions on the base with no overlay
    python scripts/gate-b/gate_b.py compare    <out>   compares shared, control and memlimit with own
    python scripts/gate-b/gate_b.py cpu        <out>   CPU seconds loading and over 60 s idle, per setting
    python scripts/gate-b/gate_b.py cleanup    <out>   removes the worktrees prepare created

The base, the worktrees and the overlays are described by plan.json. Each gopls process tree runs in
a Windows job (scripts/baseline/winproc.py), so the go commands gopls starts count toward it.
"""

import json
import os
import re
import shutil
import socket
import subprocess
import sys
import threading
import time
from pathlib import Path

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE.parent / "baseline"))
import winproc  # noqa: E402
from baseline import GOPLS, from_uri, git, mib, run, uri  # noqa: E402
from jsonrpc import Rpc, RpcError  # noqa: E402

PLAN = json.loads((HERE / "plan.json").read_text(encoding="utf-8"))
REPO = Path(PLAN["repository"])
PARENT = Path(PLAN["worktrees"])
BASE = PARENT / "base"
PROBES = json.loads((HERE.parent / "baseline" / "queries.json").read_text(encoding="utf-8"))["repositories"]["tracker"]["semantic"]
SESSIONS = PLAN["sessions"]
# The Go plugin's description (plugins/go/src/server.rs): four threads, diagnostics after a save.
THREADS = "4"
PRODUCT = {"diagnosticsTrigger": "Save"}
SETTLE_QUIET_S = 3.0
SETTLE_MIN_S = 5.0
# The soft memory limit the memlimit step gives the daemon's Go runtime.
MEMLIMIT = "1GiB"
# gopls keeps working after its diagnostics settle (analysis of the workspace's packages, writes to
# its file cache). A process counts as quiet once it uses under QUIET_CPU_S in each of QUIET_WINDOWS
# consecutive one-second windows.
QUIET_CPU_S = 0.05
QUIET_WINDOWS = 3


def log(message):
    print(f"[{time.strftime('%H:%M:%S')}] {message}", flush=True)


def worktree(n):
    return PARENT / f"wt{n}"


def probe_name(probe):
    return f"{probe['op']} {probe['at']} ({probe['file'].rsplit('/', 1)[-1]})"


# ---------------------------------------------------------------------------
# Overlays


def read(path):
    return path.read_bytes().decode("utf-8")


def package_line(text):
    return next(line for line in text.splitlines(keepends=True) if re.match(r"^\s*package\s", line))


def package_of(directory):
    """The package clause of a directory's first non-test Go file in the base."""
    for path in sorted((BASE / directory).glob("*.go")):
        if not path.name.endswith("_test.go"):
            return package_line(read(path)).split()[1]
    raise RuntimeError(f"no Go file in {directory}")


def added_path(session):
    """The workspace path of the file the session adds, absent from the base."""
    return f"{session['added']}/gate_b_added_{session['session']}.go"


def overlay(session):
    """The session's changes against the base, as {workspace path: text, or None if deleted}."""
    n = session["session"]
    changes = {}
    package = package_of(session["added"])
    newline = "\r\n" if "\r\n" in read(BASE / "internal/domain/error_report.go") else "\n"
    changes[added_path(session)] = newline.join([
        f"package {package}",
        "",
        'import "tracker/internal/domain"',
        "",
        f"// gateBAdded{n} exists only in gate B session {n}.",
        f"func gateBAdded{n}() error {{",
        "\tvar report domain.ErrorReport",
        f'\treport.AddValidation("gate_b", "session {n}")',
        "\treturn report.Err()",
        "}",
        ""])
    if "shift" in session:
        path = session["shift"]["file"]
        text = read(BASE / path)
        clause = package_line(text)
        inserted = "".join(f"// gate B session {n}, inserted line {k + 1}{newline}" for k in range(session["shift"]["lines"]))
        changes[path] = text.replace(clause, clause + inserted, 1)
    if "break" in session:
        edit = session["break"]
        text = changes.get(edit["file"]) or read(BASE / edit["file"])
        if text.count(edit["find"]) != 1:
            raise RuntimeError(f"{edit['file']}: {edit['find']!r} is not unique")
        changes[edit["file"]] = text.replace(edit["find"], edit["replace"])
    if "delete" in session:
        changes[session["delete"]] = None
    return changes


def documents(session, mode):
    """The documents a session opens, {workspace path: text}: its overlay and every probe file.

    Rooted at the base (shared, control), a deleted file is opened as its package clause alone, as
    the Go plugin's `deleted_file` makes it. Rooted at the worktree (own), the edits are on disk and
    a deleted file is not opened.
    """
    changes = {} if session is None else overlay(session)
    root = BASE if mode != "own" or session is None else worktree(session["session"])
    texts = {}
    for path, text in changes.items():
        if mode == "own":
            if text is not None:
                texts[path] = read(root / path)
        else:
            texts[path] = text if text is not None else package_line(read(BASE / path))
    for probe in PROBES:
        texts.setdefault(probe["file"], read(root / probe["file"]))
    return texts


def diagnosed(texts):
    """The files a session asks diagnostics for: its documents and the break's callers."""
    return sorted(set(texts) | set(PLAN["break"]["callers"]))


# ---------------------------------------------------------------------------
# Preparation


def cache_state():
    gocache = Path(run(["go", "env", "GOCACHE"]).stdout.strip())
    files = size = 0
    newest = 0.0
    for directory, _, names in os.walk(gocache):
        for name in names:
            try:
                st = os.stat(os.path.join(directory, name))
            except OSError:
                continue
            files += 1
            size += st.st_size
            newest = max(newest, st.st_mtime)
    return {"gocache": str(gocache), "gocache_files": files, "gocache_mib": mib(size),
            "gocache_newest": time.strftime("%Y-%m-%d %H:%M", time.localtime(newest)) if newest else None,
            "gomodcache": run(["go", "env", "GOMODCACHE"]).stdout.strip()}


def go_list_seconds(root):
    started = time.perf_counter()
    run(["go", "list", "-e", "-deps", "-test", "-json=ImportPath", "./..."], cwd=root)
    return round(time.perf_counter() - started, 2)


def prepare(out):
    if PARENT.exists() and any(PARENT.iterdir()):
        raise SystemExit(f"{PARENT} is not empty; run cleanup first")
    head = git(REPO, "rev-parse", "HEAD").strip()
    if head != PLAN["commit"]:
        raise SystemExit(f"Tracker HEAD is {head}, plan.json names {PLAN['commit']}")
    report = {"worktrees_before": git(REPO, "worktree", "list", "--porcelain"),
              "cache_before": cache_state(),
              "go": run(["go", "version"]).stdout.strip(), "gopls": run([GOPLS, "version"]).stdout.strip()}
    PARENT.mkdir(parents=True, exist_ok=True)
    for path in [BASE] + [worktree(s["session"]) for s in SESSIONS]:
        git(REPO, "worktree", "add", "--detach", str(path), PLAN["commit"])
    for session in SESSIONS:
        root = worktree(session["session"])
        for path, text in overlay(session).items():
            if text is None:
                (root / path).unlink()
            else:
                (root / path).write_bytes(text.encode("utf-8"))
        report.setdefault("overlays", {})[session["session"]] = {
            p: ("deleted" if t is None else f"{t.count(chr(10))} lines") for p, t in overlay(session).items()}
    # gopls runs `go list` on the workspace; the first one in a fresh checkout may fill the build
    # cache. Run it twice so the measured loads find the cache as the second run left it.
    report["go_list_base_s"] = [go_list_seconds(BASE), go_list_seconds(BASE)]
    report["cache_after"] = cache_state()
    (out / "prepare.json").write_text(json.dumps(report, indent=2), encoding="utf-8")
    log(f"prepared {len(SESSIONS) + 1} worktrees under {PARENT}; go list {report['go_list_base_s']} s; "
        f"build cache {report['cache_after']['gocache_mib']} MiB")


def cleanup(out):
    for path in [BASE] + [worktree(s["session"]) for s in SESSIONS]:
        if path.exists():
            p = run(["git", "-C", str(REPO), "worktree", "remove", "--force", str(path)], check=False)
            if p.returncode != 0:
                log(f"worktree remove {path}: {p.stderr.strip()}")
    git(REPO, "worktree", "prune")
    if PARENT.exists() and not any(PARENT.iterdir()):
        PARENT.rmdir()
    log("worktrees now: " + " ".join(line for line in git(REPO, "worktree", "list").splitlines()))


# ---------------------------------------------------------------------------
# gopls


class Tcp:
    """A loopback connection to `gopls serve`, shaped as the Rpc client expects a process."""

    def __init__(self, port):
        self.sock = socket.create_connection(("127.0.0.1", port), timeout=10)
        self.sock.settimeout(None)
        self.stdin = self.sock.makefile("wb")
        self.stdout = self.sock.makefile("rb")

    def close(self):
        for f in (self.stdin, self.stdout):
            try:
                f.close()
            except OSError:
                pass
        self.sock.close()


def free_port():
    with socket.socket() as s:
        s.bind(("127.0.0.1", 0))
        return s.getsockname()[1]


class Process:
    """A gopls process tree in its own job, with an empty GOPLSCACHE of its own."""

    def __init__(self, out, tag, args, extra_env=None):
        self.cache = out / f"{tag}-gopls-cache"
        shutil.rmtree(self.cache, ignore_errors=True)
        self.cache.mkdir(parents=True)
        self.job = winproc.Job()
        self.stderr = open(out / f"{tag}-stderr.log", "wb")
        env = dict(os.environ, GOPLSCACHE=str(self.cache), GOMAXPROCS=THREADS, **(extra_env or {}))
        self.started = time.perf_counter()
        self.proc = self.job.spawn([GOPLS, *args], cwd=BASE, env=env, stdin=subprocess.PIPE,
                                   stdout=subprocess.PIPE, stderr=self.stderr)
        self.sampler = winproc.Sampler([self.proc.pid])

    def cpu(self):
        a = self.job.accounting()
        return round(a["cpu_user_s"] + a["cpu_kernel_s"], 2)

    def private_mib(self):
        return mib(self.sampler.sample())

    def peak_mib(self):
        return mib(self.job.peak())

    def quiet(self, cap=300):
        """Waits until the process tree is quiet; returns the seconds and CPU seconds that took."""
        started, cpu_from = time.monotonic(), self.cpu()
        windows, last = 0, cpu_from
        while windows < QUIET_WINDOWS:
            if time.monotonic() - started > cap:
                raise TimeoutError("gopls never went quiet")
            time.sleep(1.0)
            now = self.cpu()
            windows = windows + 1 if now - last < QUIET_CPU_S else 0
            last = now
        return {"seconds": round(time.monotonic() - started, 1), "cpu_s": round(self.cpu() - cpu_from, 2)}

    def close(self):
        for stream in (self.proc.stdin, self.proc.stdout):
            try:
                stream.close()
            except OSError:
                pass
        self.job.close()  # kills what is left
        try:
            self.proc.wait(timeout=20)
        except subprocess.TimeoutExpired:
            pass
        self.stderr.close()


class Daemon(Process):
    """`gopls serve` on a loopback port, as the Go plugin launches it."""

    def __init__(self, out, tag, extra_env=None):
        self.port = free_port()
        super().__init__(out, tag, ["serve", f"-listen=127.0.0.1:{self.port}", "-listen.timeout=0"], extra_env)
        deadline = time.monotonic() + 30
        while True:
            try:
                socket.create_connection(("127.0.0.1", self.port), timeout=1).close()
                break
            except OSError:
                if time.monotonic() > deadline or self.proc.poll() is not None:
                    raise RuntimeError("gopls serve never listened")
                time.sleep(0.1)

    def connect(self):
        return Tcp(self.port)


class Session:
    """One LSP client session: a connection to the daemon, or the stdio of a standalone gopls."""

    def __init__(self, transport, root, tag, settings=PRODUCT, watchers=True):
        self.transport = transport
        self.root = Path(root)
        self.tag = tag
        self.settings = settings
        self.watchers = watchers
        self.ready = threading.Event()
        self.loading = set()
        self.registrations = []
        self.published = {}
        self.publications = 0
        self.last_publish = time.monotonic()
        self.lock = threading.Lock()
        self.rpc = Rpc(transport, "lsp", on_request=self._request, on_notification=self._notification, name=tag)

    def _request(self, method, params):
        if method == "workspace/configuration":
            return [self.settings if item.get("section") == "gopls" else None for item in params.get("items", [])]
        if method == "client/registerCapability":
            self.registrations += [r.get("method") for r in params.get("registrations", [])]
            return None
        if method == "workspace/workspaceFolders":
            return [{"uri": uri(self.root), "name": self.root.name}]
        if method == "workspace/applyEdit":
            return {"applied": False}
        return None

    def _notification(self, method, params):
        if method == "$/progress":
            value = params.get("value", {})
            if value.get("kind") == "begin" and value.get("title") == "Setting up workspace":
                self.loading.add(params.get("token"))
            elif value.get("kind") == "end" and params.get("token") in self.loading:
                self.ready.set()
        elif method == "textDocument/publishDiagnostics":
            with self.lock:
                self.published[params["uri"]] = params.get("diagnostics", [])
                self.last_publish = time.monotonic()
                self.publications += 1

    def start(self):
        root = self.root
        self.rpc.request("initialize", {
            "processId": os.getpid(),
            "rootUri": uri(root),
            "workspaceFolders": [{"uri": uri(root), "name": root.name}],
            "initializationOptions": self.settings,
            "capabilities": {
                "general": {"positionEncodings": ["utf-16"]},
                "window": {"workDoneProgress": True},
                "workspace": {"configuration": True, "workspaceFolders": True,
                              "didChangeWatchedFiles": {"dynamicRegistration": self.watchers}},
                "textDocument": {
                    "synchronization": {"didSave": True},
                    "definition": {},
                    "references": {},
                    "publishDiagnostics": {},
                },
            },
        }, timeout=600)
        self.rpc.notify("initialized", {})
        if not self.ready.wait(600):
            raise TimeoutError(f"{self.tag}: the workspace never finished loading")

    def open(self, texts, save=False):
        """Opens `texts`, then asks for diagnostics: by `didSave`, as the worker's
        Diagnostics::PushAfterSave does today (`save`), or by the gopls.diagnose_files command.

        A save tells gopls the document's text is on disk, so gopls stops giving it to `go list` as an
        overlay. Rooted at the base, an added file saved this way is in no package ("No packages found
        for open file") until its text changes, and an edited file's imports are read from the base."""
        for path, text in texts.items():
            self.rpc.notify("textDocument/didOpen", {"textDocument": {
                "uri": uri(self.root / path), "languageId": "go", "version": 1, "text": text}})
        if save:
            for path in texts:
                self.rpc.notify("textDocument/didSave", {"textDocument": {"uri": uri(self.root / path)}})
        else:
            self.rpc.request("workspace/executeCommand", {"command": "gopls.diagnose_files", "arguments": [
                {"Files": [uri(self.root / path) for path in diagnosed(texts)]}]}, timeout=600)
        with self.lock:
            self.last_publish = time.monotonic()

    def settle(self, cap=300):
        """Waits until no diagnostics have been published for SETTLE_QUIET_S, and at least SETTLE_MIN_S."""
        started = time.monotonic()
        while True:
            now = time.monotonic()
            with self.lock:
                quiet = now - self.last_publish
            if now - started >= SETTLE_MIN_S and quiet >= SETTLE_QUIET_S:
                return round(now - started, 1)
            if now - started > cap:
                raise TimeoutError(f"{self.tag}: diagnostics never settled")
            time.sleep(0.2)

    def place(self, u, rng):
        path = os.path.normcase(str(from_uri(u)))
        root = os.path.normcase(str(self.root)) + os.sep
        name = path[len(root):].replace("\\", "/") if path.startswith(root) else path
        return f"{name}:{rng['start']['line'] + 1}:{rng['start']['character'] + 1}"

    def ask(self, probe, text):
        find = text.index(probe["find"]) + probe["find"].index(probe["at"])
        line = text.count("\n", 0, find)
        character = len(text[text.rfind("\n", 0, find) + 1:find].encode("utf-16-le")) // 2
        params = {"textDocument": {"uri": uri(self.root / probe["file"])},
                  "position": {"line": line, "character": character}}
        method = "textDocument/definition"
        if probe["op"] == "references":
            method = "textDocument/references"
            params["context"] = {"includeDeclaration": True}
        result, seconds = self.rpc.request(method, params, timeout=600)
        items = result if isinstance(result, list) else [] if result is None else [result]
        locations = sorted({self.place(i.get("targetUri") or i["uri"], i.get("targetSelectionRange") or i["range"])
                            for i in items})
        return {"seconds": round(seconds, 3), "count": len(locations), "locations": locations}

    def answers(self, texts):
        return {probe_name(p): self.ask(p, texts[p["file"]]) for p in PROBES}

    def diagnostics(self):
        """Every file's last published diagnostics, by workspace path; files with none left out.
        The root is replaced in messages so the two sides compare."""
        roots = {str(self.root), str(self.root).replace("\\", "/")}
        out = {}
        with self.lock:
            published = dict(self.published)
        for u, items in published.items():
            if not items:
                continue
            name = self.place(u, {"start": {"line": 0, "character": 0}}).rsplit(":", 2)[0]
            found = set()
            for d in items:
                message = d.get("message", "")
                for r in roots:
                    message = message.replace(r, "<root>")
                start = d["range"]["start"]
                found.add(f"{start['line'] + 1}:{start['character'] + 1} {d.get('severity')} "
                          f"{d.get('source', '')}/{d.get('code', '')}: {message}")
            out[name] = sorted(found)
        return dict(sorted(out.items()))

    def mem_stats(self):
        """gopls's own heap statistics after it collects garbage (the gopls.mem_stats command)."""
        try:
            result, _ = self.rpc.request("workspace/executeCommand", {"command": "gopls.mem_stats", "arguments": []}, timeout=120)
        except RpcError as e:
            return {"error": str(e)}
        return {k: mib(v) for k, v in (result or {}).items() if isinstance(v, int)}

    def close(self):
        try:
            self.rpc.request("shutdown", None, timeout=20)
            self.rpc.notify("exit")
        except Exception:  # noqa: BLE001
            pass


# ---------------------------------------------------------------------------
# Steps


def checkpoint(process, session):
    """CPU before the forced collection, then gopls's heap and the tree's private commit after it."""
    cpu = process.cpu()
    heap = session.mem_stats()
    time.sleep(0.5)
    return {"cpu_s": cpu, "private_mib": process.private_mib(), "job_peak_mib": process.peak_mib(), "heap": heap}


def sessions(out, mode):
    """Sessions 1..8 opened in turn on one daemon, then a session on the base with no overlay, then
    every session asked again, then 60 s idle."""
    daemon = Daemon(out, mode, {"GOMEMLIMIT": MEMLIMIT} if mode == "memlimit" else None)
    report = {"mode": mode, "sessions": [], "started": checkpoint_empty(daemon)}
    clients = []
    try:
        for spec in SESSIONS + [None]:
            n = 0 if spec is None else spec["session"]
            root = BASE if mode != "own" or spec is None else worktree(n)
            texts = documents(spec, mode)
            before = daemon.cpu()
            started = time.perf_counter()
            client = Session(daemon.connect(), root, f"{mode}-{n}")
            client.start()
            ready_s = round(time.perf_counter() - started, 2)
            ready_cpu = daemon.cpu()
            client.open(texts, save=(mode == "control"))
            settle_s = client.settle()
            answered = client.answers(texts)
            background = daemon.quiet()
            entry = {"session": n, "background_after_settle": background, "root": str(root), "documents": sorted(texts),
                     "diagnostics_by": "didSave" if mode == "control" else "gopls.diagnose_files", "ready_s": ready_s,
                     "settle_s": settle_s, "load_cpu_s": round(ready_cpu - before, 2),
                     "answers": answered, "diagnostics": client.diagnostics(),
                     "watch_registrations": client.registrations.count("workspace/didChangeWatchedFiles")}
            entry["after"] = checkpoint(daemon, client)
            entry["session_cpu_s"] = round(entry["after"]["cpu_s"] - before, 2)
            clients.append((n, client, texts))
            report["sessions"].append(entry)
            log(f"{mode} session {n}: ready {ready_s} s, settled {settle_s} s, quiet after {background['seconds']} s more, "
                f"{entry['session_cpu_s']} CPU s, "
                f"private {entry['after']['private_mib']} MiB, heap {entry['after']['heap'].get('HeapAlloc')} MiB, "
                f"refs {[a['count'] for a in answered.values()]}, {len(entry['diagnostics'])} files with diagnostics")
        for n, client, texts in clients:
            again = client.answers(texts)
            entry = next(e for e in report["sessions"] if e["session"] == n)
            entry["answers_again"] = again
            entry["diagnostics_again"] = client.diagnostics()
        idle_from = daemon.cpu()
        time.sleep(60)
        report["idle_60s_cpu_s"] = round(daemon.cpu() - idle_from, 2)
        report["after_idle"] = checkpoint(daemon, clients[0][1])
        log(f"{mode}: 60 s idle with {len(clients)} sessions: {report['idle_60s_cpu_s']} CPU s; "
            f"private {report['after_idle']['private_mib']} MiB, job peak {report['after_idle']['job_peak_mib']} MiB")
    finally:
        for _, client, _ in clients:
            client.close()
        daemon.close()
    (out / f"{mode}.json").write_text(json.dumps(report, indent=2), encoding="utf-8")


def order(out):
    """The shared run with session 2's overlay opened fifth: whether its large step follows its
    overlay or its position."""
    by = {s["session"]: s for s in SESSIONS}
    SESSIONS[:] = [by[n] for n in (1, 5, 3, 4, 2, 6, 7, 8)]
    sessions(out, "order")


def plain(out):
    """Five sessions on the base with no overlay, each with the probe files open: what a session
    costs when its documents equal the base's."""
    daemon = Daemon(out, "plain")
    report, clients = {"sessions": []}, []
    try:
        for n in range(1, 6):
            client = Session(daemon.connect(), BASE, f"plain-{n}")
            clients.append(client)
            client.start()
            texts = documents(None, "shared")
            client.open(texts)
            client.settle()
            client.answers(texts)
            daemon.quiet()
            report["sessions"].append({"session": n, "after": checkpoint(daemon, client)})
            log(f"plain session {n}: heap {report['sessions'][-1]['after']['heap'].get('HeapAlloc')} MiB, "
                f"private {report['sessions'][-1]['after']['private_mib']} MiB")
    finally:
        for client in clients:
            client.close()
        daemon.close()
    (out / "plain.json").write_text(json.dumps(report, indent=2), encoding="utf-8")


def checkpoint_empty(process):
    return {"cpu_s": process.cpu(), "private_mib": process.private_mib()}


def standalone(out):
    """One gopls on its stdio rooted at the base, with the product settings: the standalone server
    whose quarter is the gate's limit."""
    process = Process(out, "standalone", [])
    client = Session(process.proc, BASE, "standalone")
    try:
        client.start()
        ready = {"ready_s": round(time.perf_counter() - process.started, 2), "cpu_s": process.cpu()}
        texts = documents(None, "shared")
        client.open(texts)
        client.settle()
        background = process.quiet()
        loaded = checkpoint(process, client)
        answered = client.answers(texts)
        process.quiet()
        report = {"ready": ready, "background_after_settle": background, "after_load": loaded, "answers": answered,
                  "after_answers": checkpoint(process, client), "diagnostics": client.diagnostics()}
    finally:
        client.close()
        process.close()
    (out / "standalone.json").write_text(json.dumps(report, indent=2), encoding="utf-8")
    log(f"standalone: ready {ready['ready_s']} s; private {loaded['private_mib']} MiB loaded, "
        f"{report['after_answers']['private_mib']} MiB after answers")


def cpu(out):
    """CPU seconds of the daemon's job (go commands included), one session on the base per setting,
    each on its own daemon with an empty GOPLSCACHE: from start until the session has loaded, opened
    session 4's overlay and its diagnostics settle; over the next 60 s; then until it is quiet and
    over a further 60 s; then over the 30 s after one more edit (a line inserted in the break's
    file), which only background analysis acts on."""
    settings = [
        ("product: watch registration, diagnostics on save", True, PRODUCT),
        ("gopls defaults: watch registration, diagnostics on edit", True, {}),
        ("no watch registration, diagnostics on save", False, PRODUCT),
        ("no watch registration, diagnostics on edit", False, {}),
    ]
    session = next(s for s in SESSIONS if s["session"] == PLAN["break"]["session"])
    report = []
    for name, watchers, values in settings:
        daemon = Daemon(out, "cpu")
        client = Session(daemon.connect(), BASE, "cpu", settings=values, watchers=watchers)
        try:
            client.start()
            texts = documents(session, "shared")
            client.open(texts)
            client.settle()
            settled = daemon.cpu()
            time.sleep(60)
            idle = daemon.cpu()
            background = daemon.quiet()
            quiet_from = daemon.cpu()
            time.sleep(60)
            quiet_idle = round(daemon.cpu() - quiet_from, 2)
            idle_end = daemon.cpu()
            path = session["break"]["file"]
            published = client.publications
            client.rpc.notify("textDocument/didChange", {
                "textDocument": {"uri": uri(BASE / path), "version": 2},
                "contentChanges": [{"text": texts[path].replace("\n", "\n// one more line\n", 1)}]})
            time.sleep(30)
            entry = {"setting": name, "watchers": watchers, "settings": values,
                     "watch_registrations": client.registrations.count("workspace/didChangeWatchedFiles"),
                     "load_cpu_s": settled, "first_60s_after_settle_cpu_s": round(idle - settled, 2),
                     "then_until_quiet": background, "quiet_60s_cpu_s": quiet_idle,
                     "after_edit_30s_cpu_s": round(daemon.cpu() - idle_end, 2),
                     "publications_after_edit": client.publications - published,
                     "private_mib": daemon.private_mib()}
        finally:
            client.close()
            daemon.close()
        report.append(entry)
        log(f"{name}: {entry}")
    (out / "cpu.json").write_text(json.dumps(report, indent=2), encoding="utf-8")


def differ(where, a, b):
    if a == b:
        return []
    if isinstance(a, list) and isinstance(b, list):
        return [{"where": where, "shared_only": sorted(set(a) - set(b))[:20], "own_only": sorted(set(b) - set(a))[:20]}]
    keys = sorted(set(a) | set(b))
    return [d for k in keys for d in differ(f"{where} {k}", a.get(k, []), b.get(k, []))]


def compare_runs(base_side, own, label):
    """Differences between a base-rooted run and the worktree-rooted run, session by session."""
    by = {e["session"]: e for e in own["sessions"]}
    if sorted(by) != sorted(e["session"] for e in base_side["sessions"]):
        return [{"where": f"{label} sessions", "shared_only": sorted(e["session"] for e in base_side["sessions"]),
                 "own_only": sorted(by)}]
    out = []
    for e in base_side["sessions"]:
        o = by[e["session"]]
        name = f"{label} session {e['session']}"
        out += differ(f"{name} answers", {k: v["locations"] for k, v in e["answers"].items()},
                      {k: v["locations"] for k, v in o["answers"].items()})
        out += differ(f"{name} diagnostics", e["diagnostics"], o["diagnostics"])
    return out


def stability(run_report):
    """Each session's answers asked again after every later session opened, and its diagnostics as
    last published by then (diagnostics are not asked again)."""
    out = []
    for e in run_report["sessions"]:
        name = f"{run_report['mode']} session {e['session']} again"
        out += differ(f"{name} answers", {k: v["locations"] for k, v in e["answers"].items()},
                      {k: v["locations"] for k, v in e["answers_again"].items()})
        out += differ(f"{name} diagnostics", e["diagnostics"], e["diagnostics_again"])
    return out


def break_check(run_report):
    """The break must give errors naming its symbol in its callers in its own session alone."""
    rule = PLAN["break"]
    found = {}
    for e in run_report["sessions"]:
        hits = {f: [d for d in e["diagnostics"].get(f, []) if re.match(r"\d+:\d+ 1 ", d) and rule["symbol"] in d] for f in rule["callers"]}
        found[e["session"]] = {f: len(h) for f, h in hits.items()}
    ok = all(found[rule["session"]][f] > 0 for f in rule["callers"]) and all(
        n == 0 for s, files in found.items() if s != rule["session"] for n in files.values())
    return {"errors_by_session": found, "only_in_break_session": ok}


def overlay_seen(run_report):
    """Whether each session's own added file is among its AddValidation references, and no other
    session's is: the overlays reached the answers."""
    out = {}
    key = next(k for k in run_report["sessions"][0]["answers"] if k.startswith("references AddValidation"))
    for e in run_report["sessions"]:
        added = sorted({loc.rsplit(":", 2)[0] for loc in e["answers"][key]["locations"] if "gate_b_added" in loc})
        out[e["session"]] = added
    return out


def compare(out):
    shared = json.loads((out / "shared.json").read_text(encoding="utf-8"))
    own = json.loads((out / "own.json").read_text(encoding="utf-8"))
    report = {"shared_vs_own": compare_runs(shared, own, "shared"),
              "stability": stability(shared) + stability(own),
              "break_shared": break_check(shared), "break_own": break_check(own),
              "added_in_references_shared": overlay_seen(shared), "added_in_references_own": overlay_seen(own)}
    runs = {"shared": shared, "own": own}
    if (out / "memlimit.json").exists():
        runs["memlimit"] = json.loads((out / "memlimit.json").read_text(encoding="utf-8"))
        report["memlimit_vs_own"] = compare_runs(runs["memlimit"], own, "memlimit")
    if (out / "control.json").exists():
        control = json.loads((out / "control.json").read_text(encoding="utf-8"))
        found = compare_runs(control, own, "control")
        report["control_vs_own"] = {"differences": len(found),
                                    "sessions_differing": sorted({int(d["where"].split()[2]) for d in found}),
                                    "first": found[:6]}
    memory = {}
    for name, r in runs.items():
        rows, previous, heap_prev, peak_prev = [], r["started"]["private_mib"], 0.0, 0.0
        for e in r["sessions"]:
            after = e["after"]
            heap = after["heap"]["HeapAlloc"]
            rows.append({"session": e["session"], "private_mib": after["private_mib"],
                         "added_private_mib": round(after["private_mib"] - previous, 1),
                         "heap_mib": heap, "added_heap_mib": round(heap - heap_prev, 1),
                         "job_peak_mib": after["job_peak_mib"], "added_job_peak_mib": round(after["job_peak_mib"] - peak_prev, 1),
                         "session_cpu_s": e["session_cpu_s"], "ready_s": e["ready_s"]})
            previous, heap_prev, peak_prev = after["private_mib"], heap, after["job_peak_mib"]
        # The mean each session after the first adds, with 2, 4 and 8 overlay sessions open (the
        # base session opened last is not counted), by live heap, private commit and job peak.
        means = {}
        for n in (2, 4, 8):
            means[n] = {k: round((rows[n - 1][k] - rows[0][k]) / (n - 1), 1)
                        for k in ("heap_mib", "private_mib", "job_peak_mib")}
        memory[name] = {"rows": rows, "mean_added_per_later_session": means,
                        "max_step": {k: max(row[f"added_{k}"] for row in rows[1:])
                                     for k in ("heap_mib", "private_mib", "job_peak_mib")}}
    report["memory"] = memory
    # ADR 0003 §5: each session after the first adds under a quarter of a standalone server, about
    # 125 MiB. gopls is a Go program: after a forced collection its private commit still holds freed
    # heap the runtime has not returned, so one step's commit can fall or jump by more than a session
    # costs; the means over 2, 4 and 8 sessions are the comparable figures.
    standalone_report = json.loads((out / "standalone.json").read_text(encoding="utf-8"))
    limit = round(min(125.0, standalone_report["after_answers"]["private_mib"] / 4), 1)
    shared_memory = memory["shared"]
    report["limit_mib"] = limit
    report["within_limit"] = {n: {k: v < limit for k, v in m.items()}
                              for n, m in shared_memory["mean_added_per_later_session"].items()}
    # Equal answers prove nothing if the overlays never reached them, or if a probe found nothing on
    # both sides: each overlay session must find its own added file and no other, the base none, and
    # every probe at least one location.
    def reached(run_report, seen):
        return all(seen[e["session"]] == ([] if e["session"] == 0 else [added_path(next(
            x for x in SESSIONS if x["session"] == e["session"]))])
            for e in run_report["sessions"]) and all(
            v["locations"] for e in run_report["sessions"] for v in e["answers"].values())
    report["overlays_reached_answers"] = {"shared": reached(shared, report["added_in_references_shared"]),
                                          "own": reached(own, report["added_in_references_own"])}
    report["pass_answers"] = not report["shared_vs_own"] and not report["stability"] and \
        report["break_shared"]["only_in_break_session"] and report["break_own"]["only_in_break_session"] and \
        all(report["overlays_reached_answers"].values())
    (out / "compare.json").write_text(json.dumps(report, indent=2), encoding="utf-8")
    log(f"answers pass {report['pass_answers']}; shared vs own: {len(report['shared_vs_own'])} differences; "
        f"stability: {len(report['stability'])}; overlays reached answers {report['overlays_reached_answers']}; "
        f"break only in its session: shared {report['break_shared']['only_in_break_session']}, "
        f"own {report['break_own']['only_in_break_session']}; control: {report.get('control_vs_own', {}).get('differences')} differences; "
        f"limit {report['limit_mib']} MiB; shared mean added per later session "
        f"{json.dumps(shared_memory['mean_added_per_later_session'])}, largest step {json.dumps(shared_memory['max_step'])}")


def quiet_closed_connections(args):
    """A reader thread whose session the harness closed ends with a reset connection; nothing else."""
    if not issubclass(args.exc_type, (ConnectionError, OSError, ValueError)):
        threading.__excepthook__(args)


if __name__ == "__main__":
    threading.excepthook = quiet_closed_connections
    command, out = sys.argv[1], Path(sys.argv[2]).resolve()
    out.mkdir(parents=True, exist_ok=True)
    steps = {"prepare": prepare, "cleanup": cleanup, "standalone": standalone, "cpu": cpu, "compare": compare,
             "shared": lambda o: sessions(o, "shared"), "own": lambda o: sessions(o, "own"),
             "control": lambda o: sessions(o, "control"), "memlimit": lambda o: sessions(o, "memlimit"),
             "order": order, "plain": plain}
    steps[command](out)
