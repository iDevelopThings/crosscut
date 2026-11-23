// Graph replay (milestone 3): everyday navigation tasks on a disposable clone of each benchmark
// repository, through the real `crosscut mcp` bridge and the daemon it starts.
//
//   bun scripts/graph-replay/replay.ts <scratch> [--samples 20] [--crosscut target\release\crosscut.exe] [--only name] [--tasks file]
//
// Clones each repository of tasks.json (or of --tasks) with `git clone --no-hardlinks` into <scratch>\<name> at its
// commit (an existing clone is reused), opens it, waits for one index pass and runs every task once
// for its answer and then `--samples` more times, after two warm-ups, for warm latency. The daemon
// state lives in <scratch>\home. Writes <scratch>\replay.json and prints a summary.
import {existsSync} from "node:fs";
import {mkdir, readFile, writeFile} from "node:fs/promises";
import {join, resolve} from "node:path";

const argv = process.argv.slice(2);
const flag = (name: string, fallback: string) => {
    const at = argv.indexOf(name);
    return at >= 0 ? argv[at + 1]! : fallback;
};
const scratch = resolve(argv[0] ?? "");
if (!argv[0]) throw new Error("usage: replay.ts <scratch> [--samples n] [--crosscut exe] [--only name] [--tasks file]");
const samples = Number(flag("--samples", "20"));
const crosscut = resolve(flag("--crosscut", resolve(import.meta.dir, "../../target/release/crosscut.exe")));
const only = flag("--only", "");
const spec = JSON.parse(await readFile(resolve(flag("--tasks", join(import.meta.dir, "tasks.json"))), "utf8"));

function run(cwd: string, ...args: string[]): string {
    const out = Bun.spawnSync(args, {cwd, stderr: "pipe"});
    if (out.exitCode !== 0) throw new Error(`${args.join(" ")}: ${out.stderr.toString()}`);
    return out.stdout.toString();
}

/** A newline-delimited JSON-RPC MCP client over the bridge's stdio. */
class Mcp {
    private proc;
    private next = 1;
    private waiting = new Map<number, (reply: any) => void>();
    private buffer = "";

    constructor(env: Record<string, string>) {
        this.proc = Bun.spawn([crosscut, "mcp"], {stdin: "pipe", stdout: "pipe", stderr: "inherit",
            env: {...process.env, ...env}});
        void this.read();
    }

    private async read() {
        const decoder = new TextDecoder();
        for await (const chunk of this.proc.stdout) {
            this.buffer += decoder.decode(chunk, {stream: true});
            let end;
            while ((end = this.buffer.indexOf("\n")) >= 0) {
                const line = this.buffer.slice(0, end).trim();
                this.buffer = this.buffer.slice(end + 1);
                if (!line) continue;
                const message = JSON.parse(line);
                if (message.id !== undefined && this.waiting.has(message.id)) {
                    this.waiting.get(message.id)!(message);
                    this.waiting.delete(message.id);
                }
            }
        }
    }

    request(method: string, params: unknown): Promise<any> {
        const id = this.next++;
        const reply = new Promise(resolve => this.waiting.set(id, resolve));
        this.proc.stdin.write(JSON.stringify({jsonrpc: "2.0", id, method, params}) + "\n");
        this.proc.stdin.flush();
        return reply;
    }

    notify(method: string) {
        this.proc.stdin.write(JSON.stringify({jsonrpc: "2.0", method}) + "\n");
        this.proc.stdin.flush();
    }

    async initialize() {
        const reply = await this.request("initialize", {protocolVersion: "2025-11-25", capabilities: {},
            clientInfo: {name: "graph-replay", version: "0"}});
        if (reply.error) throw new Error(JSON.stringify(reply.error));
        this.notify("notifications/initialized");
    }

    /** A tool call's structured content and its round-trip milliseconds; a tool error throws. */
    async tool(name: string, args: unknown): Promise<{answer: any; ms: number}> {
        const start = performance.now();
        const reply = await this.request("tools/call", {name, arguments: {...(args as object), format: "json"}});
        const ms = performance.now() - start;
        if (reply.error || reply.result?.isError) {
            throw new Error(`${name} ${JSON.stringify(args)}: ${JSON.stringify(reply.error ?? reply.result)}`);
        }
        const answer = reply.result.structuredContent;
        if (answer?.coverage && name !== "graph_index_coverage") answer.coverage = summary(answer.coverage);
        return {answer, ms};
    }

    async close() {
        this.proc.stdin.end();
        await this.proc.exited;
    }
}

type Symbol = {name: string; qualified_name: string; path: string; line: number; kind: string; handle: string};
type Edge = {kind: string; confidence: string; candidates: number; name: string; from?: Symbol | null;
    to?: Symbol | null; site: {path: string; range: unknown}};
type Ref = {name: string; path: string | null; line?: number; qualified?: string; kind?: string};

const latency: Record<string, Record<string, number[]>> = {};

function percentile(values: number[], p: number): number {
    const sorted = [...values].sort((a, b) => a - b);
    return sorted[Math.min(sorted.length - 1, Math.ceil(p * sorted.length) - 1)]!;
}

/** Repeats a call after two warm-ups and records its round trips under the operation's name. */
async function measure(repo: string, mcp: Mcp, name: string, args: unknown, label = name) {
    for (let n = 0; n < 2; n++) await mcp.tool(name, args);
    const times = (latency[repo] ??= {})[label] ??= [];
    for (let n = 0; n < samples; n++) times.push((await mcp.tool(name, args)).ms);
}

async function find(mcp: Mcp, workspace_id: string, ref: Ref): Promise<Symbol> {
    const {answer} = await mcp.tool("graph_search_symbols", {workspace_id, name: ref.name, limit: 1000});
    const all: Symbol[] = answer.symbols;
    const hits = all.filter(symbol => (ref.path === null || symbol.path === ref.path)
        && (ref.line === undefined || symbol.line === ref.line)
        && (ref.kind === undefined || symbol.kind === ref.kind)
        && (ref.qualified === undefined || symbol.qualified_name.endsWith(ref.qualified)));
    if (hits.length !== 1) {
        throw new Error(`${JSON.stringify(ref)} matched ${hits.length}: ${JSON.stringify(hits.map(s => [s.qualified_name, s.path, s.line, s.kind]))}`);
    }
    return hits[0]!;
}

/** Every edge of one direction, paged to the end, without containment. */
async function edges(mcp: Mcp, workspace_id: string, symbol: string, direction: string) {
    const all: Edge[] = [];
    let cursor: string | undefined;
    let coverage;
    do {
        const {answer} = await mcp.tool("graph_neighbors", {workspace_id, symbol, direction, limit: 1024, ...(cursor ? {cursor} : {})});
        // A handle names one definition, so the answer holds one.
        const [only] = answer.answers as {edges: Edge[]; next_cursor?: string | null}[];
        all.push(...only!.edges);
        coverage = answer.coverage;
        cursor = only!.next_cursor ?? undefined;
    } while (cursor);
    return {edges: all.filter(edge => edge.kind !== "contains"), coverage};
}

/** An answer's coverage as its completeness and how many gaps of each reason it lists. */
function summary(coverage: {complete: boolean; gaps: {reason: string}[]}) {
    const reasons: Record<string, number> = {};
    for (const gap of coverage.gaps) reasons[gap.reason] = (reasons[gap.reason] ?? 0) + 1;
    return {complete: coverage.complete, reasons};
}

const siteKey = (edge: Edge) => `${edge.site.path}:${JSON.stringify(edge.site.range)}`;

async function task(repo: string, root: string, mcp: Mcp, workspace_id: string, t: any, extensions: string[]) {
    const row: Record<string, unknown> = {id: t.id, op: t.op, source: t.source};
    if (t.op === "outline") {
        const type = await find(mcp, workspace_id, {name: t.type, path: t.path});
        const {answer} = await mcp.tool("graph_file_outline", {workspace_id, path: type.path, limit: 1000});
        const names = new Set((answer.symbols as Symbol[]).map(symbol => symbol.name));
        const missed = (t.members as string[]).filter(member => !names.has(member));
        Object.assign(row, {found: type.path === t.path, declarations: answer.symbols.length, missed,
            coverage: answer.coverage, right: type.path === t.path && missed.length === 0});
        await measure(repo, mcp, "graph_search_symbols", {workspace_id, name: t.type});
        await measure(repo, mcp, "graph_file_outline", {workspace_id, path: type.path});
    } else if (t.op === "callers") {
        const symbol = await find(mcp, workspace_id, t.symbol);
        const {edges: found, coverage} = await edges(mcp, workspace_id, symbol.handle, "incoming");
        const sites = new Set(found.map(siteKey));
        const ambiguous = new Set(found.filter(edge => edge.candidates > 1).map(siteKey));
        const callers = new Set(found.map(edge => edge.from?.name).filter(Boolean));
        const missedKnown = (t.known as string[]).filter(name => !callers.has(name));
        // Sites whose qualifier names another type's same-named member: wrong candidates a
        // compiler would not report. Read from the source just before each site.
        const qualified: Record<string, number> = {};
        const texts = new Map<string, Buffer>();
        for (const key of sites) {
            const edge = found.find(candidate => siteKey(candidate) === key)!;
            if (!texts.has(edge.site.path)) texts.set(edge.site.path, await readFile(join(root, edge.site.path)));
            const start = (edge.site.range as {start: number}).start;
            const before = texts.get(edge.site.path)!.subarray(Math.max(0, start - 64), start).toString("utf8");
            for (const qualifier of (t.wrong_qualifiers ?? []) as string[]) {
                if (before.endsWith(qualifier)) qualified[qualifier] = (qualified[qualifier] ?? 0) + 1;
            }
        }
        const wrongSites = Object.values(qualified).reduce((a, b) => a + b, 0);
        Object.assign(row, {expected_sites: t.sites, sites: sites.size, ambiguous_sites: ambiguous.size,
            candidates: Math.max(0, ...found.map(edge => edge.candidates)),
            wrong_sites: qualified, right_sites: sites.size - wrongSites,
            extra_sites: Math.max(0, sites.size - wrongSites - t.sites), missing_sites: Math.max(0, t.sites - (sites.size - wrongSites)),
            missed_known: missedKnown, coverage,
            right: sites.size === t.sites && missedKnown.length === 0});
        await measure(repo, mcp, "graph_neighbors", {workspace_id, symbol: symbol.handle, direction: "incoming"}, "graph_neighbors incoming");
    } else if (t.op === "callees") {
        const symbol = await find(mcp, workspace_id, t.symbol);
        const outgoing = await edges(mcp, workspace_id, symbol.handle, "outgoing");
        const coverage = outgoing.coverage;
        // Callees are call edges; the method's other references (its receiver or parameter
        // types) are reported apart.
        const found = outgoing.edges.filter(edge => edge.kind === "calls");
        const expected = t.callees as {name: string; path: string | null}[];
        const right = (edge: Edge) => expected.some(callee => edge.to?.name === callee.name
            && (callee.path === null || edge.to?.path === callee.path));
        const missed = expected.filter(callee => !found.some(edge => edge.name === callee.name && right(edge)))
            .map(callee => callee.name);
        const wrong = found.filter(edge => edge.to && !right(edge));
        const unresolved = found.filter(edge => !edge.to);
        Object.assign(row, {expected: expected.map(callee => callee.name), sites: new Set(found.map(siteKey)).size,
            edges: found.length, missed, wrong_candidates: wrong.length,
            wrong_examples: wrong.slice(0, 6).map(edge => `${edge.name} → ${edge.to!.path}:${edge.to!.line}`),
            unresolved: unresolved.map(edge => edge.name),
            other_references: outgoing.edges.filter(edge => edge.kind !== "calls").map(edge => `${edge.kind} ${edge.name}`), coverage,
            right: missed.length === 0});
        await measure(repo, mcp, "graph_neighbors", {workspace_id, symbol: symbol.handle, direction: "outgoing"}, "graph_neighbors outgoing");
    } else if (t.op === "trace") {
        const from = await find(mcp, workspace_id, t.from);
        const to = await find(mcp, workspace_id, t.to);
        const args = {workspace_id, from: from.handle, to: to.handle};
        const {answer} = await mcp.tool("graph_trace_paths", args);
        // Two handles make one pair.
        const paths: {edges: Edge[]}[] = answer.answers[0].paths;
        const chains: string[][] = paths.map(path => path.edges.map(edge => edge.to?.name ?? "?"));
        const rank = chains.findIndex(chain => JSON.stringify(chain) === JSON.stringify(t.path));
        Object.assign(row, {expected: t.path, paths: chains.length, rank: rank < 0 ? null : rank + 1,
            shortest: paths[0]?.edges.map(edge => `${edge.to?.name} (${edge.to?.path})`) ?? [],
            coverage: answer.coverage, right: rank >= 0});
        await measure(repo, mcp, "graph_trace_paths", args);
    } else if (t.op === "coverage") {
        const files = run(root, "git", "ls-files").split("\n").filter(Boolean);
        const sources = files.filter(file => extensions.some(extension => file.endsWith(extension))).length;
        const gaps: unknown[] = [];
        let cursor: string | undefined;
        let first: any;
        do {
            const {answer} = await mcp.tool("graph_index_coverage", {workspace_id, ...(cursor ? {cursor} : {})});
            first ??= answer;
            gaps.push(...answer.gaps);
            cursor = answer.next_cursor ?? undefined;
        } while (cursor);
        const reasons: Record<string, number> = {};
        for (const gap of gaps as {reason: string}[]) reasons[gap.reason] = (reasons[gap.reason] ?? 0) + 1;
        Object.assign(row, {tracked_files: files.length, tracked_sources: sources, files: first.files,
            files_indexed: first.files_indexed, files_with_parse_errors: first.files_with_parse_errors,
            gaps: gaps.length, gap_reasons: reasons, gap_examples: gaps.slice(0, 5), coverage: first.coverage,
            right: first.files_indexed >= sources});
        await measure(repo, mcp, "graph_index_coverage", {workspace_id});
    }
    return row;
}

const report: Record<string, unknown> = {crosscut, samples, repositories: {}};
const home = join(scratch, "home");
await mkdir(home, {recursive: true});
const mcp = new Mcp({CROSSCUT_HOME: home, CROSSCUT_IDLE_EXIT_SECS: "60"});
try {
    await mcp.initialize();
    for (const [name, repo] of Object.entries<any>(spec.repositories)) {
        if (only && only !== name) continue;
        const root = join(scratch, name);
        if (!existsSync(root)) {
            run(scratch, "git", "clone", "-q", "--no-hardlinks", repo.source, root);
        }
        run(root, "git", "checkout", "-q", "--detach", repo.commit);
        const head = run(root, "git", "rev-parse", "HEAD").trim();
        const cold = performance.now();
        const opened = await mcp.tool("workspace_open", {root});
        const workspace_id = opened.answer.workspace_id;
        const indexed = await mcp.tool("workspace_index", {workspace_id});
        const ready = performance.now() - cold;
        const rows: Record<string, unknown>[] = [];
        for (const t of repo.tasks) {
            try {
                rows.push(await task(name, root, mcp, workspace_id, t, spec.extensions));
            } catch (error) {
                rows.push({id: t.id, op: t.op, error: String(error), right: false});
            }
            console.log(name, JSON.stringify(rows.at(-1)));
        }
        const p95: Record<string, {p50: number; p95: number; n: number}> = {};
        for (const [operation, times] of Object.entries(latency[name] ?? {})) {
            p95[operation] = {p50: +percentile(times, 0.5).toFixed(1), p95: +percentile(times, 0.95).toFixed(1), n: times.length};
        }
        console.log(name, JSON.stringify(p95));
        (report.repositories as Record<string, unknown>)[name] = {commit: head, open_and_index_ms: +ready.toFixed(0),
            index: indexed.answer, tasks: rows, latency: p95};
    }
} finally {
    await mcp.close();
    Bun.spawnSync([crosscut, "daemon", "stop"], {env: {...process.env, CROSSCUT_HOME: home}});
}
await writeFile(join(scratch, "replay.json"), JSON.stringify(report, null, 2));
