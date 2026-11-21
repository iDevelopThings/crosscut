"""Gate C (ADR 0003 §5): typescript-language-server rooted at one base checkout of the coordinator,
each worktree's differing files sent as open documents, against a process rooted at the worktree.

    python scripts/gate-c/gate_c.py prepare   <out>   base and worktrees, edits on disk, tsc on the base
    python scripts/gate-c/gate_c.py compare   <out>   base, then per worktree an overlay process and a
                                                      worktree process; answers compared
    python scripts/gate-c/gate_c.py revisions <out>   the tsserver passthrough's diagnostics per revision
    python scripts/gate-c/gate_c.py load      <out>   four overlay processes at once, then four worktree ones
    python scripts/gate-c/gate_c.py cpu       <out>   CPU seconds loading and over 60 s idle, per setting
    python scripts/gate-c/gate_c.py negative  <out>   an overlay missing one file, against compare.json
    python scripts/gate-c/gate_c.py cleanup   <out>   removes the junctions and the worktrees

plan.json names the coordinator, its commit, the edits and the probes; the coordinator's semantic
probes in scripts/baseline/queries.json are asked too. Each process tree runs in a Windows job
(scripts/baseline/winproc.py), so tsserver counts toward its language server.
"""

import json
import os
import re
import subprocess
import sys
import threading
import time
from pathlib import Path

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE.parent / "baseline"))
import winproc  # noqa: E402
from baseline import TSLS, uri, from_uri, mib  # noqa: E402
from jsonrpc import Rpc, RpcError  # noqa: E402

PLAN = json.loads((HERE / "plan.json").read_text(encoding="utf-8"))
QUERIES = json.loads((HERE.parent / "baseline" / "queries.json").read_text(encoding="utf-8"))
REPO = Path(PLAN["repository"])
ROOT = Path(PLAN["root"])
BASE = ROOT / "base"
PROBES = QUERIES["repositories"]["coordinator"]["semantic"] + PLAN["probes"]
FIRST = QUERIES["repositories"]["coordinator"]["semantic"][0]
# The initialization options of plugins/typescript/src/server.rs.
PLUGIN_OPTIONS = {"disableAutomaticTypingAcquisition": True, "tsserver": {"useSyntaxServer": "never"}}
# The readiness progress title of plugins/typescript/src/server.rs.
READY_TITLE = "Initializing JS/TS language features"
# The settling time of the plugin's PushUnversioned diagnostics.
SETTLE_S = 2.0
# Watch options that exclude every file and directory, sent with tsserver's `configure` through the
# server's passthrough command before any document opens. Patterns without a root are relative to
# the server's current directory, so both drives are named as well.
NO_WATCHERS = {"watchOptions": {"excludeDirectories": ["**/*", "C:/**/*", "F:/**/*"],
                                "excludeFiles": ["**/*", "C:/**/*", "F:/**/*"]}}


def log(message):
    print(f"[{time.strftime('%H:%M:%S')}] {message}", flush=True)


def git(cwd, *args, check=True):
    p = subprocess.run(["git", "-C", str(cwd), *args], capture_output=True, text=True, encoding="utf-8")
    if check and p.returncode != 0:
        raise RuntimeError(f"git {' '.join(args)}: {p.stderr.strip()}")
    return p.stdout


def read(path):
    """A file's text exactly as on disk, line endings kept; None when it does not exist."""
    try:
        with open(path, encoding="utf-8", newline="") as f:
            return f.read()
    except FileNotFoundError:
        return None


def write(path, text):
    path.parent.mkdir(parents=True, exist_ok=True)
    with open(path, "w", encoding="utf-8", newline="") as f:
        f.write(text)


def worktree_path(name):
    return ROOT / f"wt-{name}"


def seconds(job):
    a = job.accounting()
    return round(a["cpu_user_s"] + a["cpu_kernel_s"], 2)


# ---------------------------------------------------------------------------
# Views: what a checkout looks like to a server


class View:
    """One worktree as seen by a server: the root it is pointed at, the overlay it is sent (path
    order, a deleted file as an empty document) and the text of every file the probes read."""

    def __init__(self, name, root, overlay):
        self.name = name
        self.root = Path(root)
        self.overlay = overlay  # [(rel, text)], path order

    def text(self, rel):
        for path, text in self.overlay:
            if path == rel:
                return text
        return read(self.root / rel)

    def wanted(self):
        """Probe and diagnosed files present in the view, in path order."""
        files = {p["file"] for p in PROBES} | set(PLAN["diagnose"])
        return sorted((f for f in files if self.text(f)), key=lambda f: f.encode("utf-8"))


def differences(worktree):
    """A worktree's files that differ from the base, from Git, as [(rel, text)] in the byte order
    of their paths, as LspWorker sorts them; a deleted file has empty text."""
    out = []
    for entry in git(worktree, "status", "--porcelain=v1", "-z", "--untracked-files=all").split("\0"):
        if not entry:
            continue
        code, rel = entry[:2], entry[3:]
        out.append((rel, "" if "D" in code else read(worktree / rel)))
    return sorted(out, key=lambda item: item[0].encode("utf-8"))


def base_view():
    return View("base", BASE, [])


def overlay_view(name, leave_out=()):
    return View(name, BASE, [d for d in differences(worktree_path(name)) if d[0] not in leave_out])


def worktree_view(name):
    return View(name, worktree_path(name), [])


# ---------------------------------------------------------------------------
# The server


class TsServer:
    """typescript-language-server in a job, rooted at `root`, as the plugin launches it unless
    `options` says otherwise."""

    def __init__(self, root, tag, out, options=None):
        self.root = Path(root)
        self.tag = tag
        self.options = PLUGIN_OPTIONS if options is None else options
        self.events = []
        self.titles = {}
        self.ready = threading.Event()
        self.ready_at = None
        self.push = {}
        self.last_publish = time.perf_counter()
        self.versions = {}
        self.job = winproc.Job()
        self.stderr = open(Path(out) / f"{tag}-stderr.log", "wb")
        self.t0 = time.perf_counter()
        self.proc = self.job.spawn([TSLS, "--stdio"], cwd=self.root, env=dict(os.environ),
                                   stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=self.stderr)
        self.sampler = winproc.Sampler([self.proc.pid]).start()
        self.rpc = Rpc(self.proc, "lsp", on_request=self._request, on_notification=self._notification, name=tag)

    def _request(self, method, params):
        if method == "workspace/configuration":
            return [None for _ in params.get("items", [])]
        if method == "workspace/applyEdit":
            return {"applied": False}
        return None

    def _notification(self, method, params):
        at = round(time.perf_counter() - self.t0, 3)
        if method == "$/progress":
            token, value = params.get("token"), params.get("value", {})
            if value.get("kind") == "begin":
                self.titles[token] = value.get("title", "")
                self.events.append((at, f"progress begin {self.titles[token]}"))
            elif value.get("kind") == "end":
                title = self.titles.get(token, "")
                self.events.append((at, f"progress end {title}"))
                if title.startswith(READY_TITLE) and not self.ready.is_set():
                    self.ready_at = at
                    self.ready.set()
        elif method == "textDocument/publishDiagnostics":
            self.push[os.path.normcase(str(from_uri(params["uri"])))] = params.get("diagnostics", [])
            self.last_publish = time.perf_counter()
        elif method == "window/logMessage":
            pass
        else:
            self.events.append((at, f"{method} {json.dumps(params)[:300]}"))

    def start(self):
        result, init_s = self.rpc.request("initialize", {
            "processId": os.getpid(),
            "rootUri": uri(self.root),
            "workspaceFolders": [{"uri": uri(self.root), "name": self.root.name}],
            "initializationOptions": self.options,
            "capabilities": {
                "general": {"positionEncodings": ["utf-16"]},
                "window": {"workDoneProgress": True},
                "workspace": {"configuration": True, "workspaceFolders": True,
                              "didChangeWatchedFiles": {"dynamicRegistration": True}},
                "textDocument": {
                    "synchronization": {"didSave": False},
                    "definition": {"linkSupport": True},
                    "references": {},
                    "publishDiagnostics": {},
                },
            },
        }, timeout=120)
        self.rpc.notify("initialized", {})
        self.init_s = round(time.perf_counter() - self.t0, 3)
        return result

    def tsserver(self, command, args):
        """tsserver's own command, through the server's `typescript.tsserverRequest` passthrough."""
        result, _ = self.rpc.request("workspace/executeCommand", {
            "command": "typescript.tsserverRequest", "arguments": [command, args]}, timeout=300)
        return result

    def path(self, rel):
        return str(self.root / rel).replace("\\", "/")

    def open(self, rel, text):
        self.versions[rel] = 1
        self.rpc.notify("textDocument/didOpen", {"textDocument": {
            "uri": uri(self.root / rel), "languageId": "typescript", "version": 1, "text": text}})

    def change(self, rel, text):
        self.versions[rel] += 1
        self.rpc.notify("textDocument/didChange", {
            "textDocument": {"uri": uri(self.root / rel), "version": self.versions[rel]},
            "contentChanges": [{"text": text}]})

    def close(self, rel):
        self.versions.pop(rel, None)
        self.rpc.notify("textDocument/didClose", {"textDocument": {"uri": uri(self.root / rel)}})

    def place(self, u, rng):
        p = os.path.normcase(str(from_uri(u)))
        root = os.path.normcase(str(self.root))
        where = os.path.relpath(p, root).replace("\\", "/") if p.startswith(root + os.sep) else f"external:{p}"
        return f"{where}:{rng['start']['line']}:{rng['start']['character']}"

    def ask(self, probe, text, timeout=300):
        find = text.index(probe["find"]) + probe["find"].index(probe["at"])
        line = text.count("\n", 0, find)
        character = len(text[text.rfind("\n", 0, find) + 1:find].encode("utf-16-le")) // 2
        params = {"textDocument": {"uri": uri(self.root / probe["file"])},
                  "position": {"line": line, "character": character}}
        method = "textDocument/definition"
        if probe["op"] == "references":
            params["context"] = {"includeDeclaration": True}
            method = "textDocument/references"
        result, elapsed = self.rpc.request(method, params, timeout=timeout)
        items = result if isinstance(result, list) else [result] if result else []
        found = sorted({self.place(i.get("targetUri") or i["uri"], i.get("targetSelectionRange") or i["range"])
                        for i in items})
        return found, round(elapsed, 3)

    def sync_diagnostics(self, rel):
        """Syntactic and semantic diagnostics of one file from tsserver's synchronous commands,
        as `TS<code> line:column`, 0-based."""
        found = []
        for command in ("syntacticDiagnosticsSync", "semanticDiagnosticsSync"):
            body = self.tsserver(command, {"file": self.path(rel)})
            if isinstance(body, dict):
                body = body.get("body", body)
            for d in body or []:
                found.append(f"TS{d['code']} {d['start']['line'] - 1}:{d['start']['offset'] - 1}")
        return sorted(found)

    def settle(self, quiet=SETTLE_S, limit=60.0):
        """Waits until no diagnostics have been published for `quiet` seconds."""
        deadline = time.perf_counter() + limit
        while time.perf_counter() < deadline and time.perf_counter() - self.last_publish < quiet:
            time.sleep(0.1)

    def pushed(self, rel):
        diagnostics = self.push.get(os.path.normcase(str(self.root / rel)))
        if diagnostics is None:
            return None
        return sorted(f"TS{d.get('code')} {d['range']['start']['line']}:{d['range']['start']['character']} "
                      f"s{d.get('severity')}" for d in diagnostics)

    def project(self, rel):
        """The project tsserver answers the file from: its tsconfig, relative to the root, or
        `inferred`."""
        try:
            body = self.tsserver("projectInfo", {"file": self.path(rel), "needFileNameList": False})
        except RpcError as e:
            return f"error: {e}"
        if isinstance(body, dict):
            body = body.get("body", body)
        name = (body or {}).get("configFileName", "")
        if name.lower().endswith(".json"):
            p = os.path.normcase(os.path.normpath(name))
            root = os.path.normcase(str(self.root))
            return os.path.relpath(p, root).replace("\\", "/") if p.startswith(root + os.sep) else name
        return "inferred"

    def memory(self):
        return {"job_peak_mib": mib(self.job.peak()), "now_mib": mib(self.sampler.sample()),
                "cpu_s": seconds(self.job), "processes": sorted(set(self.sampler.exes.values()))}

    def stop(self):
        try:
            self.rpc.request("shutdown", None, timeout=20)
            self.rpc.notify("exit")
            self.proc.wait(timeout=20)
        except Exception:  # noqa: BLE001
            pass
        self.sampler.stop()
        pids = list(winproc.tree([self.proc.pid]).keys()) if self.proc.poll() is None else []
        self.job.close()
        self.stderr.close()
        return sorted(winproc.wait_gone(pids, timeout=20))


def probe_id(probe):
    return f"{probe['op']} {probe['file']} {probe['at']}"


def load(server, view, before_open=None):
    """Starts `server` on `view`: initialize, the overlay in path order, then the probe and
    diagnosed files the overlay did not open, from the root's disk. Times the load until the
    coordinator's first definition probe resolves to its expected file."""
    server.start()
    if before_open:
        before_open(server)
    opened = set()
    for rel, text in view.overlay:
        server.open(rel, text)
        opened.add(rel)
    for rel in view.wanted():
        if rel not in opened:
            server.open(rel, view.text(rel))
            opened.add(rel)
    server.opened = opened
    text = view.text(FIRST["file"])
    attempts, last = 0, None
    while True:
        attempts += 1
        last, _ = server.ask(FIRST, text, timeout=600)
        if any(item.startswith(FIRST["expect"] + ":") for item in last):
            break
        if time.perf_counter() - server.t0 > 600:
            raise TimeoutError(f"{server.tag}: {FIRST['file']} never resolved; last {last}")
        time.sleep(0.25)
    server.ready.wait(60)
    return {"initialize_s": server.init_s, "ready_s": server.ready_at,
            "first_definition_s": round(time.perf_counter() - server.t0, 3), "first_attempts": attempts,
            "cpu_s_at_first_definition": seconds(server.job), "memory_at_first_definition": server.memory()}


def answers(server, view):
    """Every probe, the diagnostics of every diagnosed file the view has, and the project each
    of those files is answered from."""
    started = time.perf_counter()
    out = {"probes": {}, "diagnostics": {}, "projects": {}}
    for probe in PROBES:
        text = view.text(probe["file"])
        if not text or probe["find"] not in text:
            out["probes"][probe_id(probe)] = {"status": "absent"}
            continue
        found, elapsed = server.ask(probe, text)
        entry = {"status": "answered", "count": len(found), "locations": found, "seconds": elapsed}
        if probe["op"] == "definition":
            entry["expected_found"] = any(item.startswith(probe["expect"] + ":") for item in found)
        out["probes"][probe_id(probe)] = entry
    for rel in PLAN["diagnose"]:
        if view.text(rel):
            out["diagnostics"][rel] = {"sync": server.sync_diagnostics(rel)}
            out["projects"][rel] = server.project(rel)
    server.settle()
    for rel in out["diagnostics"]:
        out["diagnostics"][rel]["push"] = server.pushed(rel)
    out["seconds"] = round(time.perf_counter() - started, 2)
    return out


def retries(server, view):
    """Whether a failed import of an added file is retried: the overlay's diagnostics and projects
    after a change to every edited file (a newline appended, so no probe position moves), then
    after tsserver's `reloadProjects`."""
    def state():
        return {rel: {"sync": server.sync_diagnostics(rel), "project": server.project(rel)}
                for rel, text in view.overlay if text}

    out = {"before": state()}
    for rel, text in view.overlay:
        if text and read(BASE / rel) is not None:
            server.change(rel, text + "\n")
    out["after_change"] = state()
    server.tsserver("reloadProjects", {})
    out["after_reload"] = state()
    for rel, text in view.overlay:
        if text and read(BASE / rel) is not None:
            server.change(rel, text)
    return out


def compare(name, left, right, push=False):
    """Differences between two answers; empty when equal. Push diagnostics compare only when asked:
    they are last-published lists, not answers for a revision."""
    out = []
    for pid in sorted(set(left["probes"]) | set(right["probes"])):
        a, b = left["probes"].get(pid, {}), right["probes"].get(pid, {})
        if a.get("status") != b.get("status") or a.get("locations") != b.get("locations"):
            out.append({"where": f"{name}: {pid}", "left_only": sorted(set(a.get("locations", [])) - set(b.get("locations", []))),
                        "right_only": sorted(set(b.get("locations", [])) - set(a.get("locations", []))),
                        "status": [a.get("status"), b.get("status")]})
    for rel in sorted(set(left["diagnostics"]) | set(right["diagnostics"])):
        a, b = left["diagnostics"].get(rel), right["diagnostics"].get(rel)
        kinds = ("sync", "push") if push else ("sync",)
        for kind in kinds:
            av, bv = (a or {}).get(kind), (b or {}).get(kind)
            if av != bv:
                out.append({"where": f"{name}: {kind} diagnostics {rel}", "left": av, "right": bv})
    for rel in sorted(set(left["projects"]) | set(right["projects"])):
        if left["projects"].get(rel) != right["projects"].get(rel):
            out.append({"where": f"{name}: project of {rel}", "left": left["projects"].get(rel),
                        "right": right["projects"].get(rel)})
    return out


# ---------------------------------------------------------------------------
# Commands


def junctions(checkout):
    for name in PLAN["prepared"]["junctions"]:
        link = checkout / name
        if not os.path.lexists(link):
            subprocess.run(["cmd", "/c", "mklink", "/J", str(link), str(REPO / name)], check=True, capture_output=True)


def unjunction(checkout, name):
    link = checkout / name
    if os.path.lexists(link):
        subprocess.run(["cmd", "/c", "rmdir", str(link)], check=True, capture_output=True)


def checkout(path):
    if path.exists():
        head = git(path, "rev-parse", "HEAD").strip()
        if not head.startswith(PLAN["commit"]):
            raise SystemExit(f"{path} is at {head}, not {PLAN['commit']}; run cleanup first")
        return
    git(REPO, "worktree", "add", "--detach", str(path), PLAN["commit"])


def apply(worktree, edit):
    path = worktree / edit["file"]
    old = read(path)
    if edit["op"] == "delete":
        path.unlink()
        return
    if edit["op"] == "add":
        if old is not None:
            raise SystemExit(f"{edit['file']} already exists")
        write(path, edit["text"])
        return
    newline = "\r\n" if "\r\n" in old else "\n"
    text = edit.get("text", "").replace("\n", newline)
    if edit["op"] == "append":
        write(path, old + text)
    elif edit["op"] == "prepend":
        write(path, text + old)
    elif edit["op"] == "replace":
        if old.count(edit["find"]) != 1:
            raise SystemExit(f"{edit['file']}: {edit['find']!r} is not unique")
        write(path, old.replace(edit["find"], edit["with"]))


def tsc(checkout_root):
    p = subprocess.run(["node", "node_modules/typescript/bin/tsc", "--noEmit", "-p", "."], cwd=checkout_root,
                       capture_output=True, text=True, encoding="utf-8")
    return sorted(line for line in p.stdout.splitlines() if ": error TS" in line)


def prepare(out):
    ROOT.mkdir(parents=True, exist_ok=True)
    checkout(BASE)
    junctions(BASE)
    report = {"commit": git(BASE, "rev-parse", "HEAD").strip(), "worktrees": {}}
    for wt in PLAN["worktrees"]:
        path = worktree_path(wt["name"])
        fresh = not path.exists()
        checkout(path)
        junctions(path)
        if fresh:
            for edit in wt["edits"]:
                apply(path, edit)
        report["worktrees"][wt["name"]] = [rel for rel, _ in differences(path)]
        log(f"{wt['name']}: differs in {report['worktrees'][wt['name']]}")
    # What the base needs to load as the user's checkout does: tsc on the main checkout, on the
    # base with both prepared inputs, and on the base with node_modules alone.
    report["tsc_main_checkout"] = [line.split(": error ", 1)[0].replace(str(REPO), "") + " " + line.split(": error ", 1)[1].split(":", 1)[0]
                                   for line in tsc(REPO)]
    report["tsc_base"] = [line.split(": error ", 1)[0] + " " + line.split(": error ", 1)[1].split(":", 1)[0] for line in tsc(BASE)]
    unjunction(BASE, ".hutch")
    try:
        without = tsc(BASE)
    finally:
        junctions(BASE)
    report["tsc_base_without_hutch"] = [line.split(": error ", 1)[0] + " " + line.split(": error ", 1)[1].split(":", 1)[0] for line in without]
    report["tsc_errors"] = {"main_checkout": len(report["tsc_main_checkout"]), "base": len(report["tsc_base"]),
                            "base_without_hutch": len(report["tsc_base_without_hutch"])}
    report["tsc_base_equals_main_checkout"] = report["tsc_base"] == report["tsc_main_checkout"]
    report["tsc_only_without_hutch"] = sorted(set(report["tsc_base_without_hutch"]) - set(report["tsc_base"]))
    report["tsc_only_with_hutch"] = sorted(set(report["tsc_base"]) - set(report["tsc_base_without_hutch"]))
    report["tools"] = {
        "typescript-language-server": subprocess.run([TSLS, "--version"], capture_output=True, text=True).stdout.strip(),
        "typescript (workspace)": json.loads((BASE / "node_modules/typescript/package.json").read_text())["version"],
        "node": subprocess.run(["node", "--version"], capture_output=True, text=True).stdout.strip(),
    }
    (out / "prepare.json").write_text(json.dumps(report, indent=2), encoding="utf-8")
    log(f"tsc errors: {report['tsc_errors']}; base equals main checkout: {report['tsc_base_equals_main_checkout']}")


def run_compare(out):
    report = {"base": {}, "worktrees": [], "differences": []}
    base = TsServer(BASE, "base", out)
    try:
        report["base"]["load"] = load(base, base_view())
        report["base"]["answers"] = answers(base, base_view())
        report["base"]["events"] = base.events[:40]
        log(f"base: first definition {report['base']['load']['first_definition_s']} s")
        for wt in PLAN["worktrees"]:
            name = wt["name"]
            entry = {"name": name}
            report["worktrees"].append(entry)
            overlay, own = overlay_view(name), worktree_view(name)
            entry["overlay_files"] = [rel for rel, _ in overlay.overlay]
            # Each process is spawned just before it loads, so its load times start at its spawn.
            o, t = TsServer(BASE, f"overlay-{name}", out), None
            try:
                entry["overlay_load"] = load(o, overlay)
                entry["overlay"] = answers(o, overlay)
                t = TsServer(own.root, f"worktree-{name}", out)
                entry["worktree_load"] = load(t, own)
                entry["worktree"] = answers(t, own)
                entry["differences"] = compare(f"{name} overlay vs worktree", entry["overlay"], entry["worktree"])
                entry["push_differences"] = compare(f"{name} overlay vs worktree", entry["overlay"], entry["worktree"], push=True)
                entry["changed_from_base"] = compare(f"{name} vs base", report["base"]["answers"], entry["worktree"])
                # Memory after the same answers on both sides, before any further experiment.
                entry["overlay_memory"], entry["worktree_memory"] = o.memory(), t.memory()
                if any(read(BASE / rel) is None for rel, _ in overlay.overlay):
                    entry["retries"] = retries(o, overlay)
                # The overlay closed again, files the base has reopened from its disk: the process
                # must answer as the base does.
                for rel in list(o.opened):
                    if rel in dict(overlay.overlay):
                        o.close(rel)
                        o.opened.discard(rel)
                for rel in base_view().wanted():
                    if rel not in o.opened:
                        o.open(rel, read(BASE / rel))
                        o.opened.add(rel)
                entry["overlay_closed"] = answers(o, base_view())
                entry["overlay_closed_differences"] = compare(f"{name} overlay closed vs base",
                                                              entry["overlay_closed"], report["base"]["answers"])
                entry["overlay_events"], entry["worktree_events"] = o.events[:40], t.events[:40]
            finally:
                entry["left_running"] = o.stop() + (t.stop() if t else [])
            added = [d for d in overlay.overlay if read(BASE / d[0]) is None]
            if added:
                # The same overlay with the files the base lacks opened before the rest, so each
                # exists as an open document before its importer resolves it.
                first = View(name, BASE, added + [d for d in overlay.overlay if d not in added])
                entry["added_first_files"] = [rel for rel, _ in first.overlay]
                a = TsServer(BASE, f"overlay-added-first-{name}", out)
                try:
                    load(a, first)
                    entry["added_first"] = answers(a, first)
                finally:
                    entry["left_running"] += a.stop()
                entry["added_first_differences"] = compare(f"{name} overlay, added files first, vs worktree",
                                                           entry["added_first"], entry["worktree"])
                log(f"{name}: added files first: {len(entry['added_first_differences'])} differences")
            report["differences"] += entry["differences"] + entry["overlay_closed_differences"]
            log(f"{name}: overlay first definition {entry['overlay_load']['first_definition_s']} s, worktree "
                f"{entry['worktree_load']['first_definition_s']} s; {len(entry['differences'])} differences, "
                f"{len(entry['overlay_closed_differences'])} after closing the overlay, "
                f"{len(entry['changed_from_base'])} changes from the base")
        report["base"]["again"] = answers(base, base_view())
        report["base"]["again_differences"] = compare("base again", report["base"]["again"], report["base"]["answers"])
        report["differences"] += report["base"]["again_differences"]
        report["base"]["memory"] = base.memory()
    finally:
        report["base"]["left_running"] = base.stop()
    (out / "compare.json").write_text(json.dumps(report, indent=2), encoding="utf-8")
    log(f"{len(report['differences'])} differences in all; compare.json written")


def revisions(out, rounds=5):
    """Whether the passthrough's synchronous diagnostics answer for the revision just sent: an
    error added by a change must be in the answer to the next request, and gone from the answer
    after the change that removes it. Push diagnostics are timed against the same changes."""
    server = TsServer(BASE, "revisions", out)
    rel = "src/bun/host.ts"
    clean = read(BASE / rel)
    newline = "\r\n" if "\r\n" in clean else "\n"
    broken = clean + f"const gateCRevision: number = \"text\";{newline}"
    line = broken.count("\n") - 1
    expected = f"TS2322 {line}:6"
    report = {"file": rel, "expected": expected, "rounds": []}
    try:
        report["load"] = load(server, base_view())
        server.settle()
        report["clean_before"] = server.sync_diagnostics(rel)
        for _ in range(rounds):
            entry = {}
            for state, text, want in (("broken", broken, True), ("clean", clean, False)):
                before = server.last_publish
                server.change(rel, text)
                sent = time.perf_counter()
                found = server.sync_diagnostics(rel)
                entry[f"{state}_sync_s"] = round(time.perf_counter() - sent, 3)
                entry[f"{state}_sync_correct"] = (expected in found) == want
                while server.last_publish == before and time.perf_counter() - sent < 10:
                    time.sleep(0.01)
                pushed = server.pushed(rel) or []
                entry[f"{state}_push_s"] = round(server.last_publish - sent, 3) if server.last_publish != before else None
                entry[f"{state}_push_first_correct"] = any(p.startswith(expected) for p in pushed) == want
                server.settle()
            report["rounds"].append(entry)
            log(f"revision round: {entry}")
        # A file no request opened, with errors tsc reports: does the passthrough answer for it
        # from the project, as tsc does?
        closed = "src/bun/index.ts"
        assert closed not in server.opened
        tsc_lines = json.loads((out / "prepare.json").read_text(encoding="utf-8"))["tsc_base"]
        expected_tsc = sorted(f"{m.group(3)} {int(m.group(1)) - 1}:{int(m.group(2)) - 1}"
                              for m in (re.match(re.escape(closed) + r"\((\d+),(\d+)\) (TS\d+)$", line) for line in tsc_lines) if m)
        try:
            found = server.sync_diagnostics(closed)
            report["unopened_file"] = {"file": closed, "sync": found, "tsc": expected_tsc, "equal": found == expected_tsc}
        except RpcError as e:
            report["unopened_file"] = {"file": closed, "error": str(e), "tsc": expected_tsc, "equal": False}
        report["all_sync_correct"] = all(r["broken_sync_correct"] and r["clean_sync_correct"] for r in report["rounds"])
    finally:
        server.stop()
    (out / "revisions.json").write_text(json.dumps(report, indent=2), encoding="utf-8")
    unopened = report["unopened_file"]
    log(f"sync diagnostics correct in every round: {report['all_sync_correct']}; unopened {unopened['file']}: "
        f"{len(unopened.get('sync', []))} diagnostics, tsc {len(unopened['tsc'])}, equal {unopened['equal']}")


def concurrent(out):
    """Four overlay processes started at once, then four worktree processes at once."""
    report = {}
    for kind in ("overlay", "worktree"):
        servers, loads, threads = [], {}, []
        started = time.perf_counter()
        try:
            for wt in PLAN["worktrees"]:
                view = overlay_view(wt["name"]) if kind == "overlay" else worktree_view(wt["name"])
                server = TsServer(view.root, f"load-{kind}-{wt['name']}", out)
                servers.append(server)

                def go(s=server, v=view, n=wt["name"]):
                    loads[n] = load(s, v)

                threads.append(threading.Thread(target=go))
            for t in threads:
                t.start()
            for t in threads:
                t.join()
            wall = round(time.perf_counter() - started, 2)
            time.sleep(3)
            memories = [s.memory() for s in servers]
            report[kind] = {"wall_s": wall, "loads": loads,
                            "now_mib": round(sum(m["now_mib"] for m in memories), 1),
                            "job_peaks_mib": [m["job_peak_mib"] for m in memories],
                            "cpu_s": round(sum(m["cpu_s"] for m in memories), 1)}
        finally:
            for s in servers:
                s.stop()
        log(f"{kind}: four loaded in {report[kind]['wall_s']} s, {report[kind]['now_mib']} MiB, "
            f"{report[kind]['cpu_s']} CPU s")
    (out / "load.json").write_text(json.dumps(report, indent=2), encoding="utf-8")


def watcher_counts(log_file):
    text = read(log_file) or ""
    return {"file_watchers_added": len(re.findall(r"FileWatcher:: Added", text)),
            "directory_watchers_added": len(re.findall(r"DirectoryWatcher:: Added", text)),
            "watcher_events": len(re.findall(r"(?:FileWatcher|DirectoryWatcher):: Triggered", text))}


SETTINGS = (
    # (name, initialization options, send NO_WATCHERS)
    ("server_defaults", {}, False),
    ("plugin", PLUGIN_OPTIONS, False),
    ("plugin_no_watchers", PLUGIN_OPTIONS, True),
)


def cpu(out):
    """CPU seconds of the base process (every process of its job), until the first definition
    answers, over the next 60 s idle, and answering every probe; per setting. A second run per
    setting with tsserver's verbose log counts the watchers it adds; logging costs CPU, so the
    timed run does not log."""
    report = {}
    for name, options, no_watchers in SETTINGS:
        def before(s, nw=no_watchers):
            if nw:
                s.no_watchers_reply = s.tsserver("configure", NO_WATCHERS)

        server = TsServer(BASE, f"cpu-{name}", out, options=options)
        try:
            loaded = load(server, base_view(), before_open=before)
            at_load = seconds(server.job)
            time.sleep(60)
            idle = seconds(server.job)
            answers(server, base_view())
            report[name] = {"options": options, "no_watchers": no_watchers,
                            "first_definition_s": loaded["first_definition_s"], "load_cpu_s": at_load,
                            "idle_60s_cpu_s": round(idle - at_load, 2),
                            "answers_cpu_s": round(seconds(server.job) - idle, 2),
                            "processes": server.memory()["processes"],
                            "memory_now_mib": server.memory()["now_mib"]}
        finally:
            server.stop()
        logs = out / f"tsserver-log-{name}"
        logs.mkdir(exist_ok=True)
        logged = dict(options, tsserver=dict(options.get("tsserver", {}), logDirectory=str(logs), logVerbosity="verbose"))
        server = TsServer(BASE, f"cpu-log-{name}", out, options=logged)
        try:
            load(server, base_view(), before_open=before)
            time.sleep(20)
        finally:
            server.stop()
        files = sorted(logs.rglob("tsserver*.log"))
        counts = [watcher_counts(f) for f in files]
        report[name]["watchers"] = {k: sum(c[k] for c in counts) for k in ("file_watchers_added", "directory_watchers_added", "watcher_events")}
        report[name]["tsserver_logs"] = len(files)
        log(f"{name}: {report[name]}")
    (out / "cpu.json").write_text(json.dumps(report, indent=2), encoding="utf-8")


NEGATIVE = (("modify", ("src/views/inbox-view.ts",)), ("break", ("src/runtime/project-runtime.ts",)))


def negative(out):
    """The comparison must be able to fail: overlays of worktrees whose comparison found no
    difference, each missing one differing file, against the worktree answers compare.json holds."""
    saved = json.loads((out / "compare.json").read_text(encoding="utf-8"))
    report = []
    for name, leave_out in NEGATIVE:
        entry = next(w for w in saved["worktrees"] if w["name"] == name)
        view = overlay_view(name, leave_out)
        server = TsServer(BASE, f"negative-{name}", out)
        try:
            load(server, view)
            answered = answers(server, view)
        finally:
            server.stop()
        found = compare(f"{name} overlay without {', '.join(leave_out)} vs worktree", answered, entry["worktree"])
        report.append({"worktree": name, "left_out": leave_out, "differences_in_compare": len(entry["differences"]),
                       "differences": found})
        log(f"negative control {name}: {len(entry['differences'])} differences in compare, {len(found)} without {leave_out}")
        for d in found:
            log(f"  {d['where']}")
    (out / "negative.json").write_text(json.dumps(report, indent=2), encoding="utf-8")


def cleanup(out):
    for path in [worktree_path(w["name"]) for w in PLAN["worktrees"]] + [BASE]:
        if not path.exists():
            continue
        for name in PLAN["prepared"]["junctions"]:
            unjunction(path, name)
        git(REPO, "worktree", "remove", "--force", str(path))
        log(f"removed {path}")
    git(REPO, "worktree", "prune")
    if ROOT.exists() and not any(ROOT.iterdir()):
        ROOT.rmdir()


if __name__ == "__main__":
    command, out = sys.argv[1], Path(sys.argv[2]).resolve()
    out.mkdir(parents=True, exist_ok=True)
    {"prepare": prepare, "compare": run_compare, "revisions": revisions, "load": concurrent, "cpu": cpu,
     "negative": negative, "cleanup": cleanup}[command](out)
