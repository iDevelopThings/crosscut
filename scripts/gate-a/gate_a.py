"""Gate A (ADR 0003 §5): a Roslyn Workspaces worker serving forks of one base solution, against a
dedicated roslyn-language-server on the same checkout.

    python scripts/gate-a/gate_a.py worker  <out>   the worker: load, warm, eight forks
    python scripts/gate-a/gate_a.py server  <out>   the dedicated server, given each fork's edits
                                                    as open documents; compares with worker.json
    python scripts/gate-a/gate_a.py shared  <out>   two workers loading the same base at once
    python scripts/gate-a/gate_a.py daemon  <out>   --daemon-mode sessions, one per fork, kept open
    python scripts/gate-a/gate_a.py cpu     <out>   CPU seconds loading, then over 60 s idle

The base checkout and the forks are described by plan.json. Process trees run in a Windows job
(scripts/baseline/winproc.py), so a worker's BuildHost processes count toward its memory.
"""

import hashlib
import json
import os
import subprocess
import sys
import threading
import time
from pathlib import Path

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE.parent / "baseline"))
import winproc  # noqa: E402
from baseline import lsp_spec, uri, from_uri, mib  # noqa: E402
from jsonrpc import Rpc  # noqa: E402

PLAN = json.loads((HERE / "plan.json").read_text(encoding="utf-8"))
ROOT = Path(PLAN["root"])
WORKER = HERE / "worker" / "bin" / "Release" / "net10.0" / "GateA.exe"
# The environment GameEngine's cclsp.json gives Roslyn, for the worker too, so both use the same
# runtime settings. `Platform` is left out: it is a solution build property, not a runtime one,
# and an MSBuild environment variable of that name changes how projects evaluate.
ENV = {"MSBUILDDISABLENODEREUSE": "1", "DOTNET_gcServer": "0", "DOTNET_GCConserveMemory": "7",
       "UseSharedCompilation": "false", "DOTNET_PROCESSOR_COUNT": "4"}


def log(message):
    print(f"[{time.strftime('%H:%M:%S')}] {message}", flush=True)


def run_worker(out, *extra):
    """Runs the worker in a job and returns its result with the job's peak commit."""
    out.mkdir(parents=True, exist_ok=True)
    job = winproc.Job()
    started = time.perf_counter()
    with open(out / "worker-stderr.log", "wb") as stderr:
        proc = job.spawn([str(WORKER), str(HERE / "plan.json"), str(out), *extra], cwd=ROOT,
                         env=dict(os.environ, **ENV), stdout=subprocess.DEVNULL, stderr=stderr)
        sampler = winproc.Sampler([proc.pid]).start()
        code = proc.wait()
        sampler.stop()
    result = json.loads((out / "worker.json").read_text(encoding="utf-8")) if code == 0 else {}
    result["exit"] = code
    result["wall_s"] = round(time.perf_counter() - started, 1)
    result["job_peak_mib"] = mib(job.peak())
    result["sampled_tree_peak_mib"] = mib(sampler.peak)
    result.update(job.accounting())
    job.close()
    (out / "worker.json").write_text(json.dumps(result, indent=2), encoding="utf-8")
    return result


def worker(out):
    result = run_worker(out)
    if result["exit"] != 0:
        raise SystemExit(f"worker failed with {result['exit']}; see {out / 'worker-stderr.log'}")
    load = result["after_warm"]["private_mib"]
    log(f"loaded {result['projects']} projects in {result['load_s']} s, warmed in {result['warm_s']} s; "
        f"{load} MiB private after warming; problems: {len(result['load_problems'])} load, "
        f"{len(result['warm_problems'])} warm")
    previous = result["after_base_queries"]["private_mib"]
    for fork in result["forks"]:
        now = fork["after"]["private_mib"]
        log(f"fork {fork['fork']} {fork['tier']:10} +{now - previous:7.1f} MiB  "
            f"(fork {fork['fork_s']} s, answers {fork['answer_s']} s)")
        previous = now


class Dedicated:
    """A dedicated roslyn-language-server on the base checkout, as GameEngine's cclsp.json runs it,
    pulling diagnostics with every identifier it registers."""

    def __init__(self, out, tag="gate-a", extra=(), watchers=True, analysis=None):
        self.spec = lsp_spec("csharp", ROOT, out, tag)
        self.spec["args"] = self.spec["args"] + list(extra)
        self.watchers = watchers
        if analysis is not None:
            self.spec["settings"] = {key: analysis for key in self.spec["settings"]}
        self.ready = threading.Event()
        self.identifiers = []
        self.job = winproc.Job()
        self.stderr = open(out / f"{tag}-stderr.log", "wb")
        self.proc = self.job.spawn(self.spec["args"], cwd=self.spec["root"],
                                   env=dict(os.environ, **self.spec["env"]),
                                   stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=self.stderr)
        self.sampler = winproc.Sampler([self.proc.pid]).start()
        self.rpc = Rpc(self.proc, "lsp", on_request=self._request, on_notification=self._notification,
                       name="roslyn")

    def _request(self, method, params):
        if method == "workspace/configuration":
            return [self.spec["settings"].get(item.get("section")) for item in params.get("items", [])]
        if method == "client/registerCapability":
            for registration in params.get("registrations", []):
                if registration.get("method") == "textDocument/diagnostic":
                    identifier = (registration.get("registerOptions") or {}).get("identifier")
                    self.identifiers.append(identifier)
            return None
        if method == "workspace/applyEdit":
            return {"applied": False}
        return None

    def _notification(self, method, params):
        if method == self.spec["ready"]:
            self.ready.set()

    def start(self):
        root = self.spec["root"]
        self.rpc.request("initialize", {
            "processId": os.getpid(),
            "rootUri": uri(root),
            "workspaceFolders": [{"uri": uri(root), "name": root.name}],
            "capabilities": {
                "general": {"positionEncodings": ["utf-16"]},
                "window": {"workDoneProgress": True},
                "workspace": {"configuration": True, "workspaceFolders": True,
                              "didChangeWatchedFiles": {"dynamicRegistration": self.watchers}},
                "textDocument": {
                    "synchronization": {"didSave": False},
                    "references": {},
                    "diagnostic": {"dynamicRegistration": True},
                },
            },
        }, timeout=600)
        self.rpc.notify("initialized", {})
        if not self.ready.wait(900):
            raise TimeoutError("the server never finished loading")

    def open(self, path, text):
        self.rpc.notify("textDocument/didOpen", {"textDocument": {
            "uri": uri(path), "languageId": "csharp", "version": 1, "text": text}})

    def close(self, path):
        self.rpc.notify("textDocument/didClose", {"textDocument": {"uri": uri(path)}})

    def references(self, probe, text):
        find = text.index(probe["find"]) + probe["find"].index(probe["at"])
        line = text.count("\n", 0, find)
        character = len(text[text.rfind("\n", 0, find) + 1:find].encode("utf-16-le")) // 2
        started = time.perf_counter()
        result, _ = self.rpc.request("textDocument/references", {
            "textDocument": {"uri": uri(ROOT / probe["file"])},
            "position": {"line": line, "character": character},
            "context": {"includeDeclaration": True}}, timeout=600)
        seconds = round(time.perf_counter() - started, 3)
        locations = sorted({place(item["uri"], item["range"]) for item in result or []})
        return {"seconds": seconds, "count": len(locations), "locations": locations}

    def diagnostics(self, path):
        found = set()
        for identifier in self.identifiers:
            params = {"textDocument": {"uri": uri(path)}}
            if identifier is not None:
                params["identifier"] = identifier
            result, _ = self.rpc.request("textDocument/diagnostic", params, timeout=600)
            for item in (result or {}).get("items", []):
                # Severity 4 is Roslyn's hidden: a code-fix hint, not a diagnostic.
                if item.get("severity") == 4:
                    continue
                start = item["range"]["start"]
                found.add(f"{item.get('code')} {start['line']}:{start['character']}")
        return sorted(found)

    def memory(self):
        return {"job_peak_mib": mib(self.job.peak()), "now_mib": mib(self.sampler.sample())}

    def stop(self):
        try:
            self.rpc.request("shutdown", None, timeout=20)
            self.rpc.notify("exit")
            self.proc.wait(timeout=20)
        except Exception:  # noqa: BLE001
            pass
        self.sampler.stop()
        self.job.close()
        self.stderr.close()


def place(u, rng):
    try:
        path = os.path.relpath(from_uri(u), ROOT).replace("\\", "/")
    except ValueError:
        path = u
    return f"{path}:{rng['start']['line']}:{rng['start']['character']}"


def answers(server, files):
    """References for each probe, and diagnostics for each of `files` (workspace paths)."""
    references = {}
    for probe in PLAN["probes"]:
        text = (ROOT / probe["file"]).read_text(encoding="utf-8")
        opened = server.texts.get(probe["file"])
        references[probe["name"]] = server.references(probe, opened if opened is not None else text)
    return {"references": references,
            "diagnostics": {f: server.diagnostics(ROOT / f) for f in files}}


def generated(location):
    """A location in a source-generated document, by the document's name alone: the worker names
    the document by the generator's output path under obj, the server by a generated-document URI.
    The name is the generator's hint name, which both keep."""
    path, line, column = location.rsplit(":", 2)
    if "/obj/" in path or path.startswith("../"):
        return f"generated/{path.rsplit('/', 1)[-1]}:{line}:{column}"
    return location


def compare(name, worker_side, server_side):
    """The differences between two answers, listed; empty when they are equal."""
    out = []
    for probe, w in worker_side["references"].items():
        s = server_side["references"][probe]
        w_set = {generated(item) for item in w["locations"]}
        s_set = {generated(item) for item in s["locations"]}
        only_w = sorted(w_set - s_set)
        only_s = sorted(s_set - w_set)
        if only_w or only_s:
            out.append({"where": f"{name} references {probe}", "worker_only": only_w[:20],
                        "server_only": only_s[:20], "counts": [w["count"], s["count"]]})
    for path, w in worker_side["diagnostics"].items():
        s = server_side["diagnostics"].get(path, [])
        if sorted(w) != sorted(s):
            out.append({"where": f"{name} diagnostics {path}",
                        "worker_only": sorted(set(w) - set(s)), "server_only": sorted(set(s) - set(w))})
    return out


def documents(out, fork):
    """The documents a server is given for the base (`fork` None) or a fork: the fork's edited
    files with its text, and the diagnosed files with the base's text where the fork leaves them."""
    texts = {}
    for edit in [] if fork is None else fork["edits"]:
        texts[edit["file"]] = (out / "forks" / str(fork["fork"]) / edit["file"]).read_text(encoding="utf-8-sig")
    for f in PLAN["diagnose"]:
        texts.setdefault(f, (ROOT / f).read_text(encoding="utf-8-sig"))
    return texts


def answer_with(server, texts):
    """Opens `texts`, answers, and closes them again."""
    server.texts = dict(texts)
    for f, text in texts.items():
        server.open(ROOT / f, text)
    answered = answers(server, list(texts))
    for f in texts:
        server.close(ROOT / f)
    server.texts = {}
    return answered


def server(out):
    result = json.loads((out / "worker.json").read_text(encoding="utf-8"))
    dedicated = Dedicated(out)
    dedicated.texts = {}
    started = time.perf_counter()
    report = {"forks": []}
    try:
        dedicated.start()
        report["ready_s"] = round(time.perf_counter() - started, 1)
        report["identifiers"] = dedicated.identifiers
        log(f"server ready in {report['ready_s']} s; diagnostic identifiers {dedicated.identifiers}")
        report["after_load"] = dedicated.memory()
        report["base"] = answer_with(dedicated, documents(out, None))
        differences = compare("base", result["base"], report["base"])
        for fork in result["forks"]:
            answered = answer_with(dedicated, documents(out, fork))
            found = compare(f"fork {fork['fork']}", fork["answers"], answered)
            differences += found
            report["forks"].append({"fork": fork["fork"], "answers": answered})
            log(f"fork {fork['fork']}: {len(found)} differences")
        report["base_again"] = answer_with(dedicated, documents(out, None))
        differences += compare("base again", result["base_again"], report["base_again"])
        report["differences"] = differences
        report["after_forks"] = dedicated.memory()
    finally:
        dedicated.stop()
    (out / "server.json").write_text(json.dumps(report, indent=2), encoding="utf-8")
    log(f"{len(report['differences'])} differences in all; server.json written")


def private_of(pids):
    """Summed private commit of the trees under `pids`, in MiB."""
    return mib(sum((winproc.memory(pid) or (0,))[0] for pid in winproc.tree(pids)))


def language_servers():
    """Running Roslyn language-server processes: a `--daemon-mode` client is the thin
    roslyn-language-server, the daemon it connects to is Microsoft.CodeAnalysis.LanguageServer."""
    names = ("roslyn-language-server", "microsoft.codeanalysis.languageserver")
    return {pid for pid, _, exe in winproc.processes() if exe.lower().startswith(names)}


def daemon(out):
    """The fallback's cost: one `--daemon-mode` session per fork, kept open together, each given its
    fork's edits as open documents. The daemon is the language-server process that no session
    started as its client; it detaches from them, so it is found by name and measured on its own."""
    result = json.loads((out / "worker.json").read_text(encoding="utf-8"))
    before = language_servers()
    if before:
        raise SystemExit(f"language servers already running: {sorted(before)}; stop them first")
    sessions, report = [], {"sessions": []}
    differences = []
    try:
        for fork in [None] + result["forks"]:
            n = 0 if fork is None else fork["fork"]
            session = Dedicated(out, f"daemon-{n}", ["--daemon-mode"])
            session.texts = {}
            sessions.append(session)
            started = time.perf_counter()
            session.start()
            ready = round(time.perf_counter() - started, 1)
            clients = {s.proc.pid for s in sessions}
            daemons = sorted(language_servers() - clients - before)
            # The session's documents stay open: each session is one worktree with its edits.
            texts = documents(out, fork)
            session.texts = texts
            for f, text in texts.items():
                session.open(ROOT / f, text)
            answered = answers(session, list(texts))
            found = compare(f"daemon session {n}", result["base"] if fork is None else fork["answers"], answered)
            differences += found
            entry = {"session": n, "ready_s": ready, "daemons": daemons,
                     "daemon_tree_mib": private_of(daemons),
                     "clients_mib": private_of(clients), "differences": len(found)}
            report["sessions"].append(entry)
            log(f"session {n}: ready {ready} s, daemon tree {entry['daemon_tree_mib']} MiB "
                f"(pids {daemons}), clients {entry['clients_mib']} MiB, {len(found)} differences")
        report["differences"] = differences
    finally:
        daemons = language_servers() - before
        for session in sessions:
            session.stop()
        for pid in daemons:
            subprocess.run(["taskkill", "/F", "/T", "/PID", str(pid)], capture_output=True)
    (out / "daemon.json").write_text(json.dumps(report, indent=2), encoding="utf-8")


def cpu(out):
    """CPU seconds, every process of each job (BuildHost included): the worker loading and warming,
    then over 60 s idle; the dedicated server until ready, over 60 s idle, then answering the base
    (where it compiles what it needs), with and without watchers and background analysis."""
    def seconds(job):
        a = job.accounting()
        return round(a["cpu_user_s"] + a["cpu_kernel_s"], 1)

    report = {}
    (out / "cpu-worker").mkdir(parents=True, exist_ok=True)
    marker = out / "cpu-worker" / "worker.json"
    marker.unlink(missing_ok=True)
    job = winproc.Job()
    with open(out / "cpu-worker" / "worker-stderr.log", "wb") as stderr:
        proc = job.spawn([str(WORKER), str(HERE / "plan.json"), str(out / "cpu-worker"), "--idle"], cwd=ROOT,
                         env=dict(os.environ, **ENV), stdout=subprocess.DEVNULL, stderr=stderr)
        while not marker.exists() and proc.poll() is None:
            time.sleep(0.05)
        loaded = seconds(job)
        proc.wait()
    report["worker"] = {"load_and_warm_cpu_s": loaded, "idle_60s_cpu_s": round(seconds(job) - loaded, 1)}
    job.close()
    log(f"worker: {report['worker']}")

    # GameEngine's settings (watchers, open-file analysis), then neither: no watcher registration and
    # analysis scoped to nothing. "fullSolution" is the other scope; it analyses the whole solution.
    for name, watchers, analysis in (("server", True, None), ("server_no_watchers_no_analysis", False, "none"),
                                     ("server_full_solution_analysis", True, "fullSolution")):
        dedicated = Dedicated(out, f"cpu-{name}", watchers=watchers, analysis=analysis)
        try:
            dedicated.start()
            ready = seconds(dedicated.job)
            time.sleep(60)
            idle = seconds(dedicated.job)
            answer_with(dedicated, documents(out, None))
            report[name] = {"ready_cpu_s": ready, "idle_60s_cpu_s": round(idle - ready, 1),
                            "base_answers_cpu_s": round(seconds(dedicated.job) - idle, 1)}
        finally:
            dedicated.stop()
        log(f"{name}: {report[name]}")
    (out / "cpu.json").write_text(json.dumps(report, indent=2), encoding="utf-8")


def obj_state():
    """A hash of every file beneath an obj directory of the base, by path."""
    state = {}
    for directory, names, files in os.walk(ROOT):
        names[:] = [n for n in names if n not in (".git", "bin")]
        if Path(directory).name.lower() != "obj" and "\\obj\\" not in directory.lower() + "\\":
            continue
        for name in files:
            path = Path(directory) / name
            try:
                state[str(path.relative_to(ROOT))] = hashlib.blake2b(path.read_bytes(), digest_size=16).hexdigest()
            except OSError:
                state[str(path.relative_to(ROOT))] = "unreadable"
    return state


def shared(out):
    """Two workers loading the base at once: both must load as one alone does, and neither may
    leave the other's build state changed."""
    before = obj_state()
    alone = run_worker(out / "alone", "--load-only")
    after_alone = obj_state()
    results = {}

    def one(tag):
        results[tag] = run_worker(out / tag, "--load-only")

    threads = [threading.Thread(target=one, args=(tag,)) for tag in ("first", "second")]
    for t in threads:
        t.start()
    for t in threads:
        t.join()
    after = obj_state()

    def summary(r):
        return {k: r.get(k) for k in ("exit", "projects", "documents", "load_problems", "warm_problems", "load_s", "warm_s")}

    report = {
        "alone": summary(alone),
        "first": summary(results["first"]),
        "second": summary(results["second"]),
        "obj_changed_by_one_load": sorted(k for k in set(before) | set(after_alone) if before.get(k) != after_alone.get(k)),
        "obj_changed_by_two_loads": sorted(k for k in set(after_alone) | set(after) if after_alone.get(k) != after.get(k)),
    }
    (out / "shared.json").write_text(json.dumps(report, indent=2), encoding="utf-8")
    for tag in ("alone", "first", "second"):
        log(f"{tag}: {report[tag]}")
    log(f"obj files changed by one load: {len(report['obj_changed_by_one_load'])}, "
        f"by two at once: {len(report['obj_changed_by_two_loads'])}")


if __name__ == "__main__":
    command, out = sys.argv[1], Path(sys.argv[2]).resolve()
    out.mkdir(parents=True, exist_ok=True)
    {"worker": worker, "server": server, "shared": shared, "daemon": daemon, "cpu": cpu}[command](out)
