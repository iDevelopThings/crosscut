import {expect, test} from "bun:test";
import {existsSync} from "node:fs";
import {cp, mkdtemp, readFile, realpath, rm} from "node:fs/promises";
import {tmpdir} from "node:os";
import {join, resolve} from "node:path";
import {runSession} from "./session";
import {startFakeModel, type ModelCall, type Provider, type Step} from "./server";
import {CrosscutClient} from "../../clients/typescript/src/index.ts";

// The real `crosscut mcp` bridge and the real daemon beside it. `cargo build --workspace`
// (which `scripts/check.ps1` runs before the harness) puts both in target/debug.
const bridge = resolve(import.meta.dir, "../../target/debug/crosscut.exe");
// Sources of two languages, and where their `Widget` definitions are, as data.
const fixtures = resolve(import.meta.dir, "../fixtures/indexing");

function git(cwd: string, ...args: string[]) {
    const run = Bun.spawnSync(["git", "-c", "user.name=Crosscut test", "-c", "user.email=test@localhost",
        "-c", "commit.gpgSign=false", "-c", "init.defaultBranch=main", ...args], {cwd, stderr: "pipe"});
    if (run.exitCode !== 0) throw new Error(`git ${args.join(" ")}: ${run.stderr.toString()}`);
}

/** Each tool call the model made and the result its client returned, in order. */
type Result = {name: string; input: unknown; error: boolean | undefined; text: string; content: unknown};

function results(call: ModelCall): Result[] {
    if (call.provider === "claude") {
        const blocks = call.history.flatMap(message => Array.isArray(message.content) ? message.content : []);
        return blocks.filter(block => block.type === "tool_use").map(tool => {
            const result = blocks.find(block => block.type === "tool_result" && block.tool_use_id === tool.id);
            if (!result) throw new Error(`No result for ${tool.name}`);
            return {name: tool.name, input: tool.input, error: result.is_error === true,
                text: JSON.stringify(result.content), content: result.content};
        });
    }
    return call.history.filter(item => item.type === "function_call").map(tool => {
        const result = call.history.find(item => item.type === "function_call_output" && item.call_id === tool.call_id);
        if (!result) throw new Error(`No result for ${String(tool.name)}`);
        // Codex passes the structured content alone, after a timing line, and flags no error.
        return {name: `${String(tool.namespace)}__${String(tool.name)}`, input: JSON.parse(String(tool.arguments)),
            error: undefined, text: JSON.stringify(result.output), content: result.output};
    });
}

/** Every JSON object in a result, including objects serialized in its text, whole or by line. */
function objects(value: unknown, found: Record<string, unknown>[] = []): Record<string, unknown>[] {
    if (typeof value === "string") {
        for (const text of [value, ...value.split("\n")]) {
            try {
                objects(JSON.parse(text), found);
            } catch {
                // Plain text.
            }
        }
    } else if (Array.isArray(value)) {
        for (const item of value) objects(item, found);
    } else if (value && typeof value === "object") {
        found.push(value as Record<string, unknown>);
        for (const item of Object.values(value)) objects(item, found);
    }
    return found;
}

/**
 * The text a model read for a result: Claude's text blocks, or the blocks Codex passed it. A
 * result without structured content reaches a Codex model as its content blocks in JSON,
 * after a timing line.
 */
function textOf(value: unknown): string {
    if (typeof value === "string") {
        const blocks = value.indexOf("[{");
        if (blocks >= 0) {
            try {
                return textOf(JSON.parse(value.slice(blocks)));
            } catch {
                // Text that holds a bracket.
            }
        }
        return value;
    }
    if (Array.isArray(value)) return value.map(textOf).join("\n");
    if (value && typeof value === "object") {
        const item = value as Record<string, unknown>;
        if (typeof item.text === "string") return item.text;
        if ("content" in item) return textOf(item.content);
        if ("output" in item) return textOf(item.output);
    }
    return "";
}

/** The cells of a compact row: bare words, or JSON strings where a cell holds spaces. */
function cellsOf(line: string): string[] {
    return (line.match(/"(?:[^"\\]|\\.)*"|\S+/g) ?? []).map(cell => cell.startsWith("\"") ? JSON.parse(cell) : cell);
}

/**
 * The rows of the compact table `key` (`key: N  (cols: …)`), each by its columns. In a table
 * `by file` a path line heads its rows, whose places in it are `:place`; with `names nested`
 * an indented row's name continues the name above it after a `.`.
 */
function rowsOf(text: string, key: string): Record<string, string>[] {
    const lines = text.split(/\r?\n/);
    const header = lines.findIndex(line =>
        new RegExp(`^\\s*${key}: \\d+  \\(cols: [^)]*\\)(  by file(, by symbol \\([^)]*\\)|, names nested)?)?(  all: .*)?$`).test(line));
    if (header < 0) throw new Error(`no ${key} table in:\n${text}`);
    const indent = lines[header]!.length - lines[header]!.trimStart().length;
    const count = Number(/: (\d+)  /.exec(lines[header]!)![1]);
    const columns = /\(cols: ([^)]*)\)/.exec(lines[header]!)![1]!.split(" ");
    const byFile = lines[header]!.includes(")  by file");
    const [shape, all = ""] = lines[header]!.split("  all: ");
    const nested = shape!.endsWith("names nested");
    // The cells every row has, said once in the header.
    const shared = Object.fromEntries([...all.matchAll(/(\S+?)=("(?:[^"\\]|\\.)*"|\S+)/g)]
        .map(([, column, value]) => [column, value!.startsWith("\"") ? JSON.parse(value!) : value]));
    // With `by symbol (…)`, a line of those columns heads the rows inside that symbol.
    const own = /, by symbol \(([^)]*)\)/.exec(shape!)?.[1]?.split(" ");
    let symbol: Record<string, string> = {};
    const base = indent + (byFile ? 4 : 2) + (own ? 2 : 0);
    const rows: Record<string, string>[] = [];
    let file: string | undefined;
    const open: string[] = [];
    for (const line of lines.slice(header + 1)) {
        const pad = line.length - line.trimStart().length;
        if (pad <= indent || !line.trim()) break;
        if (byFile && pad === indent + 2) {
            file = cellsOf(line.trim())[0];
            open.length = 0;
            continue;
        }
        const place = (cell: string) => file !== undefined && cell.startsWith(":") ? `${file}${cell}` : cell;
        if (own && pad === indent + 4) {
            const cells = cellsOf(line.trim()).map(place);
            symbol = Object.fromEntries(own.map((column, n) => [column, cells[n]!]).filter(([, cell]) => cell !== "-"));
            continue;
        }
        const depth = (pad - base) / 2;
        // A deeper line that is not a nested row is a table under a row.
        if (pad < base || !Number.isInteger(depth) || (depth > 0 && !nested)) continue;
        const cells = cellsOf(line.trim()).map(place);
        // `×n` after a row's cells is n identical rows.
        const times = cells.length === columns.length + 1 && /^×\d+$/.test(cells.at(-1)!) ? Number(cells.pop()!.slice(1)) : 1;
        const row = {...shared, ...symbol, ...Object.fromEntries(columns.map((column, n) => [column, cells[n]!]))};
        if (nested && row.qualified_name !== undefined) {
            open.length = depth;
            if (depth > 0) row.qualified_name = `${open[depth - 1]}.${row.qualified_name}`;
            open.push(row.qualified_name);
        }
        for (let n = 0; n < times; n++) rows.push({...row});
    }
    if (rows.length !== count) throw new Error(`${key} says ${count} rows but has ${rows.length}:\n${text}`);
    return rows;
}

/** The value of the compact line `key: value` at the top of the text. */
function lineOf(text: string, key: string): string | undefined {
    return new RegExp(`^${key}: (.*?)\\r?$`, "m").exec(text)?.[1];
}

/** A step asking for the full structured answer, for the cases that assert on its fields. */
function json(step: Step): Step {
    const full = (call: Step["call"]) => call && {...call, input: {...call.input, format: "json"}};
    return {...step, call: full(step.call), codex: full(step.codex),
        calls: step.calls?.map(call => full(call)!), codexCalls: step.codexCalls?.map(call => full(call)!)};
}

function open(root: string): Step {
    return {
        call: {name: "mcp__crosscut__workspace_open", input: {root}},
        codex: {namespace: "mcp__crosscut", name: "workspace_open", input: {root}},
    };
}

function search(workspace_id: string, name: string): Step {
    const input = {workspace_id, name};
    return {
        call: {name: "mcp__crosscut__graph_search_symbols", input},
        codex: {namespace: "mcp__crosscut", name: "graph_search_symbols", input},
    };
}

function outline(workspace_id: string, path: string): Step {
    const input = {workspace_id, path};
    return {
        call: {name: "mcp__crosscut__graph_file_outline", input},
        codex: {namespace: "mcp__crosscut", name: "graph_file_outline", input},
    };
}

function indexCoverage(workspace_id: string): Step {
    const input = {workspace_id};
    return {
        call: {name: "mcp__crosscut__graph_index_coverage", input},
        codex: {namespace: "mcp__crosscut", name: "graph_index_coverage", input},
    };
}

function definition(workspace_id: string, path: string, line: number, column?: number): Step {
    const input = column === undefined ? {workspace_id, path, line} : {workspace_id, path, line, column};
    return {
        call: {name: "mcp__crosscut__semantic_definition", input},
        codex: {namespace: "mcp__crosscut", name: "semantic_definition", input},
    };
}

for (const provider of ["claude", "codex"] as const satisfies readonly Provider[]) {
    test(`${provider} CLI receives the workspace, a symbol search, a definition and the typed error from the real Crosscut bridge`, async () => {
        expect(existsSync(bridge)).toBe(true);
        const scratch = await realpath(await mkdtemp(join(tmpdir(), `crosscut-accept-${provider}-`)));
        const repo = join(scratch, "repo");
        const home = join(scratch, "home");
        const env = {CROSSCUT_HOME: home, CROSSCUT_IDLE_EXIT_SECS: "60"};
        await cp(join(fixtures, "repo-a"), repo, {recursive: true});
        git(repo, "init", "-q");
        git(repo, "config", "core.autocrlf", "false");
        git(repo, "add", "-A");
        git(repo, "commit", "-q", "-m", "initial");
        const cases = JSON.parse(await readFile(join(fixtures, "cases.json"), "utf8"));
        // The model is scripted, so it is given the workspace ID the daemon will return: one
        // registered first through the direct client, which `open` returns again.
        const direct = new CrosscutClient({name: "harness", stateDir: home, crosscut: bridge});
        let workspace: string;
        {
            await using connection = await direct.connect();
            workspace = (await connection.open(repo)).workspace_id;
        }
        const model = startFakeModel({accept: [
            open(repo), search(workspace, "Widget"), json(definition(workspace, cases.widgets.a[1], 1)),
            open("relative/path"),
            outline(workspace, cases.widgets.a[0]), indexCoverage(workspace),
            json(search(workspace, "Widget")), json(open("relative/path")),
            {text: "Crosscut acceptance complete."},
        ]});
        try {
            const final = await runSession({
                provider, model, script: "accept", serverName: "crosscut",
                tools: [
                    "workspace_open", "graph_search_symbols", "semantic_definition",
                    "graph_file_outline", "graph_index_coverage",
                ],
                server: {command: bridge, args: ["mcp"], env},
            });
            expect(model.errors).toEqual([]);
            const calls = model.calls.filter(call => call.provider === provider && call.script === "accept");
            expect(calls.map(call => call.turn)).toEqual([0, 1, 2, 3, 4, 5, 6, 7, 8]);
            const [opened, searched, defined, refused, outlined, covered, searchedJson, refusedJson] = results(calls[8]);
            // By default each answer reaches the model as compact text and as nothing else: no
            // JSON object in Claude's text blocks nor in what Codex passes.
            for (const compact of [opened, searched, refused, outlined, covered]) {
                expect(objects(textOf(compact.content))).toEqual([]);
            }

            // The workspace the daemon registered, as the model received it.
            expect(opened.name).toBe("mcp__crosscut__workspace_open");
            expect(opened.input).toEqual({root: repo});
            if (provider === "claude") expect(opened.error).toBe(false);
            const description = textOf(opened.content);
            expect(lineOf(description, "workspace_id")).toBe(workspace);
            expect(lineOf(description, "repository_id")).toMatch(/^repo_[0-9a-f]{32}$/);
            expect(lineOf(description, "attachment_id")).toMatch(/^att_[0-9a-f]{32}$/);
            expect(lineOf(description, "root")?.toLowerCase()).toBe(repo.toLowerCase());
            expect(lineOf(description, "checkout_kind")).toBe("primary");

            // The search the model asked for, answered from the Tree-sitter index of that
            // workspace's latest revision, with every file covered: one row per symbol with its
            // qualified name, kind and place, which name it to a later call, and no handle.
            expect(searched.name).toBe("mcp__crosscut__graph_search_symbols");
            if (provider === "claude") expect(searched.error).toBe(false);
            const answer = textOf(searched.content);
            // The revision of the workspace the call named is its sequence; which provider
            // answered is said once in the server's instructions and in the json form.
            const revision = lineOf(answer, "revision");
            expect(revision).toMatch(/^\d+$/);
            expect(lineOf(answer, "provenance")).toBeUndefined();
            expect(lineOf(answer, "coverage")).toBe("complete");
            const symbols = rowsOf(answer, "symbols");
            expect(symbols.map(symbol => symbol.at!.replace(/:\d+(-\d+)?$/, "")).sort()).toEqual(cases.widgets.a);
            expect(symbols.every(symbol => /^\w+$/.test(symbol.kind!) && symbol.qualified_name!.includes("Widget")
                && !("handle" in symbol))).toBe(true);
            expect(answer).not.toContain(`${workspace}.`);

            // The definition tool is listed and reaches the daemon for the opened workspace (an
            // unknown one would be refused as such), which routes the TypeScript file to
            // typescript-language-server and answers at that workspace's revision. The cursor
            // is on a keyword and the server may still be loading, so only where the answer
            // came from is asserted here; the fixture case below asserts locations.
            expect(defined.name).toBe("mcp__crosscut__semantic_definition");
            expect(defined.input).toEqual({workspace_id: workspace, path: cases.widgets.a[1], line: 1, format: "json"});
            if (provider === "claude") expect(defined.error).toBe(false);
            const located = answerOf<{revision?: {workspace_id: string}; provenance?: {provider: string}}>(defined, "provenance");
            expect(located.revision?.workspace_id).toBe(workspace);
            expect(located.provenance?.provider).toBe("typescript-language-server");

            // The typed error: its code and fields on the first line, where either CLI's model
            // can branch on it, and the sentence after it. With no structured content to show
            // instead, Codex now shows its model the sentence too.
            expect(refused.input).toEqual({root: "relative/path"});
            if (provider === "claude") expect(refused.error).toBe(true);
            expect(textOf(refused.content))
                .toMatch(/(^|\n)error: invalid_root reason=not_absolute\r?\nThe path is not absolute\./);

            // The outline of a file that defines a Widget, and the workspace's coverage, from
            // the same revision's index, each complete.
            expect(outlined.name).toBe("mcp__crosscut__graph_file_outline");
            if (provider === "claude") expect(outlined.error).toBe(false);
            const outline = textOf(outlined.content);
            expect(lineOf(outline, "revision")).toBe(revision);
            expect(lineOf(outline, "coverage")).toBe("complete");
            const declared = rowsOf(outline, "symbols");
            expect(declared.every(symbol => symbol.at!.startsWith(`${cases.widgets.a[0]}:`))).toBe(true);
            expect(declared.map(symbol => symbol.qualified_name!.split(".").at(-1))).toContain("Widget");
            expect(covered.name).toBe("mcp__crosscut__graph_index_coverage");
            if (provider === "claude") expect(covered.error).toBe(false);
            const report = textOf(covered.content);
            expect(lineOf(report, "revision")).toBe(revision);
            expect(lineOf(report, "coverage")).toBe("complete");
            expect(lineOf(report, "gaps")).toBe("[]");
            expect(Number(lineOf(report, "files_indexed"))).toBeGreaterThan(0);
            expect(lineOf(report, "files_with_parse_errors")).toBe("0");

            // Asked for json, the same search is the full structured answer.
            expect(searchedJson.input).toEqual({workspace_id: workspace, name: "Widget", format: "json"});
            const full = answerOf<Record<string, any>>(searchedJson, "symbols");
            expect(full.revision?.sequence).toBe(revision);
            expect(full.revision?.workspace_id).toBe(workspace);
            expect(full.provenance?.provider).toBe("tree-sitter");
            expect(full.coverage).toEqual({complete: true, gaps: []});
            expect((full.symbols as {path: string}[]).map(symbol => symbol.path).sort()).toEqual(cases.widgets.a);
            // The json form keeps each symbol's handle, which compact leaves out.
            expect((full.symbols as {qualified_name: string}[]).map(symbol => symbol.qualified_name).sort())
                .toEqual(symbols.map(symbol => symbol.qualified_name).sort());
            expect((full.symbols as {handle: string}[]).every(symbol => symbol.handle.startsWith(`${workspace}.`)))
                .toBe(true);
            // And its error is exactly the typed data, not wrapped in the JSON-RPC error object.
            if (provider === "claude") expect(refusedJson.error).toBe(true);
            expect(objects(refusedJson.content).find(object => "code" in object))
                .toEqual({code: "invalid_root", reason: "not_absolute"});
            // Compact costs the model a fraction of the json form of the same search.
            const sizes = {compact: textOf(searched.content).length, json: textOf(searchedJson.content).length};
            const raw = (content: unknown) => typeof content === "string" ? content.length : JSON.stringify(content).length;
            console.log(`${provider} graph_search_symbols: compact ${sizes.compact} B (${raw(searched.content)} B as passed), `
                + `json ${sizes.json} B (${raw(searchedJson.content)} B as passed)`);
            expect(sizes.compact).toBeLessThan(sizes.json * 0.6);
            expect(final).toBe("Crosscut acceptance complete.");
        } finally {
            await model.stop();
            Bun.spawnSync([bridge, "daemon", "stop"], {env: {...process.env, ...env}});
            await rm(scratch, {recursive: true, force: true, maxRetries: 6, retryDelay: 150});
        }
    }, 90_000);

    test(`${provider} CLI's session carries on when its daemon is stopped and replaced between calls`, async () => {
        expect(existsSync(bridge)).toBe(true);
        const scratch = await realpath(await mkdtemp(join(tmpdir(), `crosscut-resume-${provider}-`)));
        const repo = join(scratch, "repo");
        const home = join(scratch, "home");
        const log = join(scratch, "mcp.log");
        const env = {CROSSCUT_HOME: home, CROSSCUT_IDLE_EXIT_SECS: "60"};
        await cp(join(fixtures, "repo-a"), repo, {recursive: true});
        git(repo, "init", "-q");
        git(repo, "add", "-A");
        git(repo, "commit", "-q", "-m", "initial");
        const direct = new CrosscutClient({name: "harness", stateDir: home, crosscut: bridge});
        let workspace: string;
        {
            await using connection = await direct.connect();
            workspace = (await connection.open(repo)).workspace_id;
        }
        const pids: number[] = [];
        // While the model decides its second call, the daemon the session reached is stopped,
        // as a newer build's bridge stops it; nothing tells the CLI.
        const stop = async () => {
            pids.push((await direct.start()).pid);
            expect(await direct.stop()).toBe(true);
        };
        const model = startFakeModel({resume: [
            open(repo), {...search(workspace, "Widget"), before: stop},
            {text: "Resumed."},
        ]});
        try {
            const final = await runSession({
                provider, model, script: "resume", serverName: "crosscut",
                tools: ["workspace_open", "graph_search_symbols"],
                // Through the recorder, which sees whether the CLI restarted its server.
                server: {command: process.execPath, args: [recorder, log, bridge, "mcp"], env},
            });
            expect(model.errors).toEqual([]);
            const calls = model.calls.filter(call => call.provider === provider && call.script === "resume");
            const [opened, searched] = results(calls.at(-1)!);
            expect(lineOf(textOf(opened.content), "workspace_id")).toBe(workspace);
            // The same session's next call is answered by the daemon that runs now, for the
            // workspace ID the old one gave: IDs are durable.
            expect(searched.name).toBe("mcp__crosscut__graph_search_symbols");
            if (provider === "claude") expect(searched.error).toBe(false);
            const answer = textOf(searched.content);
            expect(lineOf(answer, "revision")).toMatch(/^\d+$/);
            expect(rowsOf(answer, "symbols").length).toBeGreaterThan(0);
            pids.push((await direct.start()).pid);
            expect(pids[1]).not.toBe(pids[0]);
            expect(final).toBe("Resumed.");
            // One server launch: the bridge carried the session over, not a CLI that noticed
            // its server die and started another.
            const entries = (await readFile(log, "utf8")).split(/\r?\n/).filter(Boolean).map(line => JSON.parse(line));
            expect(entries.filter(entry => entry.direction === "start")).toHaveLength(1);
        } finally {
            await model.stop();
            Bun.spawnSync([bridge, "daemon", "stop"], {env: {...process.env, ...env}});
            await rm(scratch, {recursive: true, force: true, maxRetries: 6, retryDelay: 150});
        }
    }, 90_000);
}

// The overload fixture the C# worker's tests use: `Pick(42)` in `Caller.cs` resolves to the
// `long` overload in the baseline and to the `int` overload a sibling worktree adds untracked.
const overload = resolve(import.meta.dir, "../fixtures/overload");
// `Pick` in `System.Console.WriteLine(Overloads.Pick(42));`, numbered from 1.
const PICK = {path: "Caller.cs", line: 1, column: 38};
// Records each MCP message between a CLI and the real bridge, so a test can see which
// requests were in flight together on that one connection.
const recorder = resolve(import.meta.dir, "record-mcp.ts");
const WORKER = "crosscut-csharp-worker.exe";

/** The definition answer in a tool result, with its revision, coverage and locations. */
type Definition = {revision: {workspace_id: string; sequence: string}; coverage: {complete: boolean; gaps: unknown[]};
    definitions: {kind: string; path?: string}[]};
type Recorded = {at: number; direction: "request" | "response"; id: unknown; tool: string | null;
    arguments: Record<string, unknown> | null};

function status(workspace_id: string): Step {
    return {
        call: {name: "mcp__crosscut__workspace_status", input: {workspace_id}},
        codex: {namespace: "mcp__crosscut", name: "workspace_status", input: {workspace_id}},
    };
}

/** Waits for `workspace`'s first complete definition at `at`, while its backend loads. */
async function settle(connection: Awaited<ReturnType<CrosscutClient["connect"]>>, workspace_id: string,
    at: {path: string; line: number; column: number}, root: string) {
    for (let tries = 0; ; tries++) {
        const answer = await connection.definition({workspace_id, ...at});
        if (answer.coverage.complete) return;
        if (tries > 240) throw new Error(`no complete definition in ${root}: ${JSON.stringify(answer)}`);
        await Bun.sleep(250);
    }
}

/** `needle`'s line and column in `file`, numbered from 1, as the tools take them. */
async function positionOf(file: string, needle: string, offset = 0): Promise<{line: number; column: number}> {
    const lines = (await readFile(file, "utf8")).split("\n");
    const line = lines.findIndex(text => text.includes(needle));
    if (line < 0) throw new Error(`${needle} is not in ${file}`);
    return {line: line + 1, column: lines[line].indexOf(needle) + offset + 1};
}

/** Steps whose tool calls the model makes in one turn, so its client may run them at once. */
function together(...steps: Step[]): Step {
    return {calls: steps.map(step => step.call!), codexCalls: steps.map(step => step.codex!)};
}

/** The answer object of a result, found by a field only that answer has. */
function answerOf<T>(result: Result, field: string): T {
    return (objects(result.content).find(object => field in object) ?? {}) as T;
}

/** The C# worker processes in the daemon's tree, by process ID. */
async function workers(direct: CrosscutClient): Promise<number[]> {
    const usage = await direct.usage();
    return (usage?.processes ?? []).filter(process => process.name === WORKER).map(process => process.pid).sort((x, y) => x - y);
}

/**
 * Whether the two `tool` calls the recorder saw for `workspaces` overlapped on the connection:
 * each request was sent before the other's response came back.
 */
function overlapped(log: Recorded[], tool: string, workspaces: string[]): boolean {
    const requests = workspaces.map(workspace => log.find(entry => entry.direction === "request"
        && entry.tool === tool && entry.arguments?.workspace_id === workspace));
    if (requests.some(request => !request)) throw new Error(`${tool} not recorded for ${workspaces}`);
    const answered = requests.map(request => log.find(entry => entry.direction === "response" && entry.id === request!.id));
    if (answered.some(response => !response)) throw new Error(`${tool} not answered for ${workspaces}`);
    return requests.every((request, n) => request!.at < answered[1 - n]!.at);
}

for (const provider of ["claude", "codex"] as const satisfies readonly Provider[]) {
    test(`${provider} CLI registers, searches and asks a definition in two divergent worktrees at once on one connection, and a reviewer of B shares its worker`, async () => {
        expect(existsSync(bridge)).toBe(true);
        expect(existsSync(resolve(bridge, "../csharp-worker", WORKER))).toBe(true);
        const scratch = await realpath(await mkdtemp(join(tmpdir(), `crosscut-overload-${provider}-`)));
        const a = join(scratch, "a");
        const b = join(scratch, "b");
        const home = join(scratch, "home");
        const env = {CROSSCUT_HOME: home, CROSSCUT_IDLE_EXIT_SECS: "60"};
        // The fixture's files only, not the ignored `bin` and `obj` of a run by hand.
        await cp(join(overload, "baseline"), a, {recursive: true,
            filter: source => !/[\\/](bin|obj)$/.test(source)});
        git(a, "init", "-q");
        git(a, "config", "core.autocrlf", "false");
        git(a, "add", "-A");
        git(a, "commit", "-q", "-m", "baseline");
        git(a, "worktree", "add", "-q", "--detach", b);
        const porcelain = (root: string) => Bun.spawnSync(["git", "status", "--porcelain"], {cwd: root}).stdout.toString().trim();
        // The direct client registers both worktrees, so the scripted model can be given their
        // IDs, and waits for the worker's first complete answer, so the CLI session is not
        // spent preparing the base and loading the solution. Its connection stays open, so the
        // views stay open for the bridge's calls.
        const direct = new CrosscutClient({name: "harness", stateDir: home, crosscut: bridge});
        const connection = await direct.connect();
        const models: ReturnType<typeof startFakeModel>[] = [];
        try {
            const ids: string[] = [];
            // The revision each worktree's complete answer was for, before B diverges.
            const sequences: string[] = [];
            for (const root of [a, b]) {
                const id = (await connection.open(root)).workspace_id;
                ids.push(id);
                for (let tries = 0; ; tries++) {
                    const answer = await connection.definition({workspace_id: id, ...PICK});
                    if (answer.coverage.complete) {
                        // Both worktrees start as the same commit, so both pick the `long` overload.
                        expect(answer.definitions.map(location => [location.kind, location.path]))
                            .toEqual([["workspace", "Overloads.cs"]]);
                        sequences.push(answer.revision.sequence);
                        break;
                    }
                    if (tries > 240) throw new Error(`no complete definition in ${root}: ${JSON.stringify(answer)}`);
                    await Bun.sleep(250);
                }
            }
            expect(ids[0]).not.toBe(ids[1]);
            // One worker answers both worktrees, each from its own fork of the base solution.
            const worker = await workers(direct);
            expect(worker).toHaveLength(1);

            // The lead: one MCP connection, through the recorder, for both worktrees.
            const log = join(scratch, "lead-mcp.jsonl");
            const tools = ["workspace_open", "workspace_status", "graph_search_symbols", "semantic_definition"];
            // While the model decides to search, the user adds the `int` overload to B only,
            // untracked. The caller stays the same bytes in both. B's definition, asked first,
            // then syncs B's view to the new file while A's is asked beside it, so the two are
            // in flight together even for a client that starts its calls a few milliseconds apart.
            const diverge = async () => {
                await cp(join(overload, "change", "IntegerOverload.cs"), join(b, "IntegerOverload.cs"));
            };
            const lead = startFakeModel({divergent: [
                json(open(a)), json(open(b)),
                {...together(json(search(ids[0], "Pick")), json(search(ids[1], "Pick"))), before: diverge},
                together(json(definition(ids[1], PICK.path, PICK.line, PICK.column)),
                    json(definition(ids[0], PICK.path, PICK.line, PICK.column))),
                {text: "Two worktrees answered."},
            ]});
            models.push(lead);
            const final = await runSession({provider, model: lead, script: "divergent", serverName: "crosscut", tools,
                server: {command: process.execPath, args: [recorder, log, bridge, "mcp"], env}});
            expect(lead.errors).toEqual([]);
            const calls = lead.calls.filter(call => call.provider === provider && call.script === "divergent");
            expect(calls.map(call => call.turn)).toEqual([0, 1, 2, 3, 4]);
            const [openedA, openedB, searchedA, searchedB, definedB, definedA] = results(calls[4]);
            expect(await readFile(join(b, "Caller.cs"))).toEqual(await readFile(join(a, "Caller.cs")));
            expect(porcelain(b)).toBe("?? IntegerOverload.cs");
            expect(porcelain(a)).toBe("");
            expect([openedA, openedB, searchedA, searchedB, definedA, definedB].map(result => result.name)).toEqual([
                "mcp__crosscut__workspace_open", "mcp__crosscut__workspace_open",
                "mcp__crosscut__graph_search_symbols", "mcp__crosscut__graph_search_symbols",
                "mcp__crosscut__semantic_definition", "mcp__crosscut__semantic_definition"]);

            // Registration: each root is its own workspace, the one the direct client registered.
            const leadAttachments: unknown[] = [];
            [openedA, openedB].forEach((opened, n) => {
                if (provider === "claude") expect(opened.error).toBe(false);
                const description = objects(opened.content)[0] ?? {};
                expect(description.workspace_id).toBe(ids[n]);
                expect(String(description.root).toLowerCase()).toBe([a, b][n].toLowerCase());
                expect(description.checkout_kind).toBe(n === 0 ? "primary" : "linked_worktree");
                leadAttachments.push(description.attachment_id);
            });

            // The structural query: the Tree-sitter index of each worktree as it stands, so
            // only B's names the untracked overload.
            const pickFiles = [["Overloads.cs"], ["IntegerOverload.cs", "Overloads.cs"]];
            const searchedAt: string[] = [];
            [searchedA, searchedB].forEach((searched, n) => {
                if (provider === "claude") expect(searched.error).toBe(false);
                const answer = answerOf<Record<string, any>>(searched, "symbols");
                expect(answer.revision?.workspace_id).toBe(ids[n]);
                searchedAt.push(answer.revision?.sequence);
                expect(answer.provenance?.provider).toBe("tree-sitter");
                expect(answer.coverage).toEqual({complete: true, gaps: []});
                expect((answer.symbols as {path: string}[]).map(symbol => symbol.path).sort()).toEqual(pickFiles[n]);
            });

            // A is still at the revision it was warmed at; B moved past its warm revision with
            // the new file, and the search already read that revision.
            expect(searchedAt[0]).toBe(sequences[0]);
            expect(BigInt(searchedAt[1])).toBeGreaterThan(BigInt(sequences[1]));

            // The definitions, asked together on one connection, resolve differently: each
            // its own workspace, the revision its search read and its overload.
            const expected = [{id: ids[0], file: "Overloads.cs"}, {id: ids[1], file: "IntegerOverload.cs"}];
            [definedA, definedB].forEach((result, n) => {
                expect(result.input).toEqual({workspace_id: expected[n].id, ...PICK, format: "json"});
                if (provider === "claude") expect(result.error).toBe(false);
                const answer = answerOf<Definition>(result, "definitions");
                expect(answer.revision).toEqual({workspace_id: expected[n].id, sequence: searchedAt[n]});
                expect(answer.coverage).toEqual({complete: true, gaps: []});
                expect(answer.definitions.map(location => [location.kind, location.path]))
                    .toEqual([["workspace", expected[n].file]]);
            });
            // Both definition requests were in flight together on the client's one connection.
            const recorded: Recorded[] = (await readFile(log, "utf8")).trim().split("\n").map(line => JSON.parse(line));
            expect(overlapped(recorded, "semantic_definition", ids)).toBe(true);
            expect(final).toBe("Two worktrees answered.");
            // The lead started no worker.
            expect(await workers(direct)).toEqual(worker);

            // A reviewer: a second session, on its own connection, attaches to B and asks the
            // same definition. It sees B's answer, with its attachment beside the harness's.
            const reviewer = startFakeModel({review: [
                json(open(b)),
                together(json(definition(ids[1], PICK.path, PICK.line, PICK.column)), json(status(ids[1]))),
                {text: "Reviewed B."},
            ]});
            models.push(reviewer);
            const reviewed = await runSession({provider, model: reviewer, script: "review", serverName: "crosscut",
                tools, server: {command: bridge, args: ["mcp"], env}});
            expect(reviewer.errors).toEqual([]);
            const reviewCalls = reviewer.calls.filter(call => call.provider === provider && call.script === "review");
            expect(reviewCalls.map(call => call.turn)).toEqual([0, 1, 2]);
            const [attached, reviewDefined, reviewStatus] = results(reviewCalls[2]);
            const attachment = objects(attached.content)[0] ?? {};
            expect(attachment.workspace_id).toBe(ids[1]);
            expect(attachment.attachment_id).toMatch(/^att_[0-9a-f]{32}$/);
            expect(leadAttachments).not.toContain(attachment.attachment_id);
            if (provider === "claude") expect(reviewDefined.error).toBe(false);
            const seen = answerOf<Definition>(reviewDefined, "definitions");
            expect(seen.revision).toEqual({workspace_id: ids[1], sequence: searchedAt[1]});
            expect(seen.coverage).toEqual({complete: true, gaps: []});
            expect(seen.definitions.map(location => [location.kind, location.path]))
                .toEqual([["workspace", "IntegerOverload.cs"]]);
            // The harness's attachment and the reviewer's; the lead's left with its connection.
            expect(answerOf<Record<string, unknown>>(reviewStatus, "attachments").attachments).toBe(2);
            expect(reviewed).toBe("Reviewed B.");
            // The reviewer's call was served by the same one worker process.
            expect(await workers(direct)).toEqual(worker);
        } finally {
            for (const model of models) await model.stop();
            await connection.close();
            Bun.spawnSync([bridge, "daemon", "stop"], {env: {...process.env, ...env}});
            await rm(scratch, {recursive: true, force: true, maxRetries: 6, retryDelay: 150});
        }
    }, 300_000);
}

/** A committed Go module with the C# fixture's symbol, `Pick`, in files of the same names. */
async function goModule(root: string) {
    await Bun.write(join(root, "go.mod"), "module tracker\n\ngo 1.22\n");
    await Bun.write(join(root, "Overloads.go"), "package main\n\nfunc Pick(value int64) string { return \"long\" }\n");
    await Bun.write(join(root, "Caller.go"), "package main\n\nfunc main() { println(Pick(42)) }\n");
    git(root, "init", "-q");
    git(root, "config", "core.autocrlf", "false");
    git(root, "add", "-A");
    git(root, "commit", "-q", "-m", "go");
}

for (const provider of ["claude", "codex"] as const satisfies readonly Provider[]) {
    test(`${provider} CLI registers, searches and asks a definition in a C# and a Go repository on one connection, each answered from its own workspace`, async () => {
        expect(existsSync(bridge)).toBe(true);
        expect(existsSync(resolve(bridge, "../csharp-worker", WORKER))).toBe(true);
        const scratch = await realpath(await mkdtemp(join(tmpdir(), `crosscut-repos-${provider}-`)));
        const cs = join(scratch, "cs");
        const go = join(scratch, "go");
        const home = join(scratch, "home");
        const env = {CROSSCUT_HOME: home, CROSSCUT_IDLE_EXIT_SECS: "60"};
        await cp(join(overload, "baseline"), cs, {recursive: true,
            filter: source => !/[\\/](bin|obj)$/.test(source)});
        git(cs, "init", "-q");
        git(cs, "config", "core.autocrlf", "false");
        git(cs, "add", "-A");
        git(cs, "commit", "-q", "-m", "baseline");
        await goModule(go);
        // The direct client registers both repositories, so the scripted model can be given
        // their IDs, and waits for the C# worker's first complete answer.
        const direct = new CrosscutClient({name: "harness", stateDir: home, crosscut: bridge});
        const connection = await direct.connect();
        let model: ReturnType<typeof startFakeModel> | undefined;
        try {
            const ids = [(await connection.open(cs)).workspace_id, (await connection.open(go)).workspace_id];
            expect(ids[0]).not.toBe(ids[1]);
            // `Pick` in `func main() { println(Pick(42)) }`, numbered from 1.
            const GO_PICK = {path: "Caller.go", line: 3, column: 24};
            await settle(connection, ids[0], PICK, cs);
            await settle(connection, ids[1], GO_PICK, go);
            const log = join(scratch, "lead-mcp.jsonl");
            model = startFakeModel({repositories: [
                json(open(cs)), json(open(go)),
                together(json(search(ids[0], "Pick")), json(search(ids[1], "Pick"))),
                together(json(definition(ids[0], PICK.path, PICK.line, PICK.column)),
                    json(definition(ids[1], GO_PICK.path, GO_PICK.line, GO_PICK.column))),
                {text: "Two repositories answered."},
            ]});
            const final = await runSession({provider, model, script: "repositories", serverName: "crosscut",
                tools: ["workspace_open", "graph_search_symbols", "semantic_definition"],
                server: {command: process.execPath, args: [recorder, log, bridge, "mcp"], env}});
            expect(model.errors).toEqual([]);
            const calls = model.calls.filter(call => call.provider === provider && call.script === "repositories");
            expect(calls.map(call => call.turn)).toEqual([0, 1, 2, 3, 4]);
            // Both searches were made in one turn, and both definitions in the next.
            expect(results(calls[2]).map(result => result.name)).toEqual([
                "mcp__crosscut__workspace_open", "mcp__crosscut__workspace_open"]);
            expect(results(calls[3])).toHaveLength(4);
            const [openedCs, openedGo, searchedCs, searchedGo, definedCs, definedGo] = results(calls[4]);
            expect([searchedCs, searchedGo, definedCs, definedGo].map(result => result.name)).toEqual([
                "mcp__crosscut__graph_search_symbols", "mcp__crosscut__graph_search_symbols",
                "mcp__crosscut__semantic_definition", "mcp__crosscut__semantic_definition"]);

            // Registration: each root is its own repository and workspace.
            const repositories: unknown[] = [];
            [openedCs, openedGo].forEach((opened, n) => {
                if (provider === "claude") expect(opened.error).toBe(false);
                const description = objects(opened.content)[0] ?? {};
                expect(description.workspace_id).toBe(ids[n]);
                expect(String(description.root).toLowerCase()).toBe([cs, go][n].toLowerCase());
                expect(description.checkout_kind).toBe("primary");
                repositories.push(description.repository_id);
            });
            expect(repositories[0]).toMatch(/^repo_[0-9a-f]{32}$/);
            expect(repositories[0]).not.toBe(repositories[1]);

            // The structural query: each repository's own `Pick`, at its own workspace and revision.
            const searchedAt: string[] = [];
            const pickFiles = [["Overloads.cs"], ["Overloads.go"]];
            [searchedCs, searchedGo].forEach((searched, n) => {
                if (provider === "claude") expect(searched.error).toBe(false);
                const answer = answerOf<Record<string, any>>(searched, "symbols");
                expect(answer.revision?.workspace_id).toBe(ids[n]);
                searchedAt.push(answer.revision?.sequence);
                expect(answer.provenance?.provider).toBe("tree-sitter");
                expect(answer.coverage).toEqual({complete: true, gaps: []});
                expect((answer.symbols as {path: string}[]).map(symbol => symbol.path).sort()).toEqual(pickFiles[n]);
            });

            // The definition: each repository's own `Pick` at the revision its search read,
            // from its own backend, never the other's answer.
            expect(definedCs.input).toEqual({workspace_id: ids[0], ...PICK, format: "json"});
            if (provider === "claude") expect(definedCs.error).toBe(false);
            const answer = answerOf<Definition>(definedCs, "definitions");
            expect(answer.revision).toEqual({workspace_id: ids[0], sequence: searchedAt[0]});
            expect(answer.coverage).toEqual({complete: true, gaps: []});
            expect(answer.definitions.map(location => [location.kind, location.path])).toEqual([["workspace", "Overloads.cs"]]);
            expect(definedGo.input).toEqual({workspace_id: ids[1], ...GO_PICK, format: "json"});
            if (provider === "claude") expect(definedGo.error).toBe(false);
            const answerGo = answerOf<Definition>(definedGo, "definitions");
            expect(answerGo.revision).toEqual({workspace_id: ids[1], sequence: searchedAt[1]});
            expect(answerGo.coverage).toEqual({complete: true, gaps: []});
            expect(answerGo.definitions.map(location => [location.kind, location.path])).toEqual([["workspace", "Overloads.go"]]);

            // Every tool call went over the one connection the recorder sat on.
            const recorded: Recorded[] = (await readFile(log, "utf8")).trim().split("\n").map(line => JSON.parse(line));
            const asked = recorded.filter(entry => entry.direction === "request" && entry.tool)
                .map(entry => `${entry.tool} ${entry.arguments?.workspace_id ?? entry.arguments?.root}`);
            expect(asked.sort()).toEqual([
                `graph_search_symbols ${ids[0]}`, `graph_search_symbols ${ids[1]}`,
                `semantic_definition ${ids[0]}`, `semantic_definition ${ids[1]}`,
                `workspace_open ${cs}`, `workspace_open ${go}`].sort());
            expect(final).toBe("Two repositories answered.");
        } finally {
            await model?.stop();
            await connection.close();
            Bun.spawnSync([bridge, "daemon", "stop"], {env: {...process.env, ...env}});
            await rm(scratch, {recursive: true, force: true, maxRetries: 6, retryDelay: 150});
        }
    }, 300_000);
}

// The Go fixture: a module with two packages.
const goFixture = resolve(import.meta.dir, "../fixtures/go-module");


// The edge fixture: one clean source per shipped language, a second Go `register` so the call
// from `NewCircle` is ambiguous, and a chain `a → b → c → d` with a shortcut `a → c`.
const edgeCases = resolve(import.meta.dir, "../fixtures/edges/cases.json");
const structural = resolve(import.meta.dir, "../fixtures/structural");

function neighbors(workspace_id: string, symbol: string | {name: string}, direction: "incoming" | "outgoing",
    kinds?: string[]): Step {
    const input = {workspace_id, symbol, direction, ...(kinds ? {kinds} : {})};
    return {
        call: {name: "mcp__crosscut__graph_neighbors", input},
        codex: {namespace: "mcp__crosscut", name: "graph_neighbors", input},
    };
}

/**
 * `graph_neighbors`, in json, of the symbol in the compact search the model read last whose
 * row has qualified name `qualified` and a place in `path`: the path and first line of that
 * row's `at`, as a model copies them.
 */
function neighborsAtRow(workspace_id: string, qualified: string, path: string, direction: "incoming" | "outgoing"): Step {
    const step: Step = {
        call: {name: "mcp__crosscut__graph_neighbors", input: {}},
        codex: {namespace: "mcp__crosscut", name: "graph_neighbors", input: {}},
    };
    step.before = call => {
        const searched = results(call).filter(result => result.name === "mcp__crosscut__graph_search_symbols").at(-1);
        if (!searched) throw new Error("no search before the neighbors call");
        const row = rowsOf(textOf(searched.content), "symbols")
            .find(row => row.qualified_name === qualified && row.at?.startsWith(`${path}:`));
        const place = row && /^(.*):(\d+)(?:-\d+)?$/.exec(row.at!);
        if (!place) throw new Error(`no row of ${qualified} in ${path}`);
        const input = {workspace_id, symbol: {path: place[1], line: Number(place[2])}, direction, format: "json"};
        step.call!.input = input;
        step.codex!.input = input;
    };
    return step;
}

function trace(workspace_id: string, from: string, to: string): Step {
    const input = {workspace_id, from, to};
    return {
        call: {name: "mcp__crosscut__graph_trace_paths", input},
        codex: {namespace: "mcp__crosscut", name: "graph_trace_paths", input},
    };
}

type Edge = {kind: string; confidence: string; candidates: number; name: string;
    from?: {qualified_name: string} | null; to?: {qualified_name: string; path: string} | null; site: {path: string}};

for (const provider of ["claude", "codex"] as const satisfies readonly Provider[]) {
    test(`${provider} CLI receives a symbol's candidate and resolved edges and a traced path from the real Crosscut bridge`, async () => {
        expect(existsSync(bridge)).toBe(true);
        const scratch = await realpath(await mkdtemp(join(tmpdir(), `crosscut-edges-${provider}-`)));
        const repo = join(scratch, "repo");
        const home = join(scratch, "home");
        const env = {CROSSCUT_HOME: home, CROSSCUT_IDLE_EXIT_SECS: "60"};
        const cases = JSON.parse(await readFile(edgeCases, "utf8"));
        for (const source of cases.sources as string[]) await cp(join(structural, source), join(repo, source));
        await Bun.write(join(repo, cases.duplicate.path), cases.duplicate.text);
        await Bun.write(join(repo, cases.chain.path), cases.chain.text);
        git(repo, "init", "-q");
        git(repo, "config", "core.autocrlf", "false");
        git(repo, "add", "-A");
        git(repo, "commit", "-q", "-m", "initial");
        // The model is scripted, so it is given the handles the daemon returns for this
        // revision, found first through the direct client, for the calls that take a handle.
        // The first neighbors call takes no handle: the model copies the place of a row of its
        // own compact search.
        const direct = new CrosscutClient({name: "harness", stateDir: home, crosscut: bridge});
        let workspace: string;
        const handles: Record<string, string> = {};
        {
            await using connection = await direct.connect();
            workspace = (await connection.open(repo)).workspace_id;
            const handle = async (name: string, qualified: string, path: string) => {
                const found = (await connection.searchSymbols({workspace_id: workspace, name})).symbols
                    .filter(symbol => symbol.qualified_name === qualified && symbol.path === path);
                expect(found.length).toBe(1);
                return found[0]!.handle;
            };
            handles.caller = await handle(cases.calls[0].caller, cases.calls[0].caller, cases.calls[0].path);
            handles.a = await handle("a", "a", cases.chain.path);
            handles.d = await handle("d", "d", cases.chain.path);
        }
        const model = startFakeModel({edges: [
            json(open(repo)),
            search(workspace, "Circle"),
            neighborsAtRow(workspace, cases.container.outer, cases.container.path, "outgoing"),
            json(neighbors(workspace, handles.caller, "outgoing")),
            json(trace(workspace, handles.a, handles.d)),
            neighbors(workspace, handles.caller, "outgoing"),
            neighbors(workspace, {name: cases.container.outer}, "outgoing", ["contains"]),
            {text: "Edges received."},
        ]});
        try {
            const final = await runSession({
                provider, model, script: "edges", serverName: "crosscut",
                tools: ["workspace_open", "graph_search_symbols", "graph_neighbors", "graph_trace_paths"],
                server: {command: bridge, args: ["mcp"], env},
            });
            expect(model.errors).toEqual([]);
            const calls = model.calls.filter(call => call.provider === provider && call.script === "edges");
            expect(calls.map(call => call.turn)).toEqual([0, 1, 2, 3, 4, 5, 6, 7]);
            // The model opens the workspace first, so the checkout is watched while it asks.
            const [, searched, contained, called, traced, hinted, unhinted] = results(calls[7]);

            // The compact search rows name each symbol by its place and qualified name, with no
            // handle, and the model passed the C# class's place to graph_neighbors.
            expect(searched.name).toBe("mcp__crosscut__graph_search_symbols");
            const listed = textOf(searched.content);
            expect(listed).not.toContain(`${workspace}.`);
            const rows = rowsOf(listed, "symbols");
            expect(rows.every(row => !("handle" in row))).toBe(true);
            const row = rows.find(row => row.qualified_name === cases.container.outer)!;
            expect(row.at).toMatch(new RegExp(`^${cases.container.path}:\\d+(-\\d+)?$`));
            expect(contained.input).toEqual({workspace_id: workspace, direction: "outgoing", format: "json",
                symbol: {path: cases.container.path, line: Number(/:(\d+)/.exec(row.at!)![1])}});

            // The C# class's outgoing edges include its member by containment, resolved: the
            // one definition its place names, answered at the latest revision.
            expect(contained.name).toBe("mcp__crosscut__graph_neighbors");
            if (provider === "claude") expect(contained.error).toBe(false);
            const outer = answerOf<{revision: {workspace_id: string}; coverage: unknown;
                matched: {total: number; answered: number; total_exact: boolean};
                answers: {symbol: {qualified_name: string}; edges: Edge[]}[]}>(contained, "matched");
            expect(outer.revision?.workspace_id).toBe(workspace);
            expect(outer.coverage).toEqual({complete: true, gaps: []});
            expect(outer.matched).toEqual({total: 1, answered: 1, total_exact: true});
            expect(outer.answers.map(answer => answer.symbol.qualified_name)).toEqual([cases.container.outer]);
            const member = outer.answers[0]!.edges.filter(edge => edge.to?.qualified_name === cases.container.inner);
            expect(member.map(edge => [edge.kind, edge.confidence, edge.candidates]))
                .toEqual([["contains", "resolved", 1]]);

            // `register` is defined twice in Go, so the call from `NewCircle` is a candidate
            // edge to each definition, and each says it is one of 2. A handle still names it.
            expect(called.name).toBe("mcp__crosscut__graph_neighbors");
            if (provider === "claude") expect(called.error).toBe(false);
            const caller = answerOf<{coverage: unknown; answers: {edges: Edge[]}[]}>(called, "matched");
            expect(caller.coverage).toEqual({complete: true, gaps: []});
            const register = caller.answers[0]!.edges.filter(edge => edge.name === cases.calls[0].callee);
            expect(register.map(edge => [edge.kind, edge.confidence, edge.candidates, edge.to?.path]).sort())
                .toEqual([["calls", "candidate", 2, cases.duplicate.path], ["calls", "candidate", 2, cases.calls[0].path]]);

            // From `a` to `d`, the shortcut through `c` first, then the path through `b`.
            expect(traced.name).toBe("mcp__crosscut__graph_trace_paths");
            if (provider === "claude") expect(traced.error).toBe(false);
            const paths = answerOf<{coverage: unknown; answers: {paths: {edges: Edge[]}[]}[]}>(traced, "matched");
            expect(paths.coverage).toEqual({complete: true, gaps: []});
            expect(paths.answers.length).toBe(1);
            expect(paths.answers[0]!.paths.map(path => path.edges.map(edge => edge.to?.qualified_name)))
                .toEqual([["c", "d"], ["b", "c", "d"]]);

            // In compact, an answer with candidate edges ends with one line naming the
            // compiler-backed tool that resolves them; one of resolved containment alone has none.
            const hint = "hint: candidates and counts are name matches; for compiler-resolved results call "
                + "semantic_definition at a site (path, line, column)";
            expect(hinted.name).toBe("mcp__crosscut__graph_neighbors");
            const hintedText = textOf(hinted.content);
            expect(rowsOf(hintedText, "edges").some(edge => edge.confidence === "candidate")).toBe(true);
            expect(hintedText.trimEnd().split("\n").at(-1)).toBe(hint);
            expect(unhinted.name).toBe("mcp__crosscut__graph_neighbors");
            const unhintedText = textOf(unhinted.content);
            const unhintedEdges = rowsOf(unhintedText, "edges");
            expect(unhintedEdges.length).toBeGreaterThan(0);
            expect(unhintedEdges.every(edge => edge.confidence === "resolved")).toBe(true);
            expect(unhintedText).not.toContain("hint:");
            expect(final).toBe("Edges received.");
        } finally {
            await model.stop();
            Bun.spawnSync([bridge, "daemon", "stop"], {env: {...process.env, ...env}});
            await rm(scratch, {recursive: true, force: true, maxRetries: 6, retryDelay: 150});
        }
    }, 90_000);
}

function prepareRename(workspace_id: string, path: string, line: number, column: number, new_name: string): Step {
    const input = {workspace_id, path, line, column, new_name};
    return {
        call: {name: "mcp__crosscut__semantic_prepare_rename", input},
        codex: {namespace: "mcp__crosscut", name: "semantic_prepare_rename", input},
    };
}

/**
 * A compact `semantic_prepare_rename` answer read back: the plan, its revision and coverage
 * from the header, and each file's edits from the table under its row. A revision written as
 * its bare sequence is of the workspace the call named.
 */
function previewOf(result: Result): Preview {
    const text = textOf(result.content);
    const sequence = /^(\d+)$/.exec(lineOf(text, "revision") ?? "")?.[1];
    const workspace_id = sequence === undefined ? undefined : (result.input as {workspace_id: string}).workspace_id;
    const complete = lineOf(text, "coverage") === "complete";
    const lines = text.split(/\r?\n/);
    const start = lines.findIndex(line => /^files: \d+  \(cols: at\)$/.test(line));
    if (start < 0) throw new Error(`no files table in:\n${text}`);
    const files: Preview["files"] = [];
    let columns: string[] = [];
    for (const line of lines.slice(start + 1)) {
        if (!line.startsWith("  ")) break;
        const header = /^    edits: \d+  \(cols: ([^)]*)\)$/.exec(line);
        if (header) {
            columns = header[1]!.split(" ");
        } else if (/^  \S/.test(line)) {
            files.push({path: cellsOf(line.trim())[0]!, edits: []});
        } else if (/^      \S/.test(line)) {
            const edit = Object.fromEntries(columns.map((column, n) => [column, cellsOf(line.trim())[n]!]));
            files.at(-1)!.edits.push({lines: {first: Number(edit.at!.split(":")[0])},
                old_text: edit.old_text!, new_text: edit.new_text!});
        } else {
            throw new Error(`unexpected line ${JSON.stringify(line)} in:\n${text}`);
        }
    }
    expect(files.length).toBe(Number(/^files: (\d+)/m.exec(text)![1]));
    return {revision: {workspace_id: workspace_id!, sequence: sequence!},
        coverage: {complete, gaps: complete ? [] : rowsOf(text, "gaps")},
        plan_id: lineOf(text, "plan_id")!,
        files};
}

/**
 * `edit_apply`, in json, of the plan ID the model read in the compact text of its latest
 * `semantic_prepare_rename`, as a model copies it.
 */
function applyPrepared(workspace_id: string): Step {
    const step: Step = {
        call: {name: "mcp__crosscut__edit_apply", input: {workspace_id, format: "json"}},
        codex: {namespace: "mcp__crosscut", name: "edit_apply", input: {workspace_id, format: "json"}},
    };
    step.before = call => {
        const prepared = results(call).filter(result => result.name === "mcp__crosscut__semantic_prepare_rename").at(-1);
        const plan_id = prepared && (lineOf(textOf(prepared.content), "plan_id")
            ?? answerOf<{plan_id?: string}>(prepared, "plan_id").plan_id);
        if (!plan_id) throw new Error("no plan_id in the prepare result");
        step.call!.input = {workspace_id, plan_id, format: "json"};
        step.codex!.input = {workspace_id, plan_id, format: "json"};
    };
    return step;
}

type Preview = {revision: {workspace_id: string; sequence: string}; coverage: {complete: boolean; gaps: unknown[]};
    plan_id: string; files: {path: string; edits: {lines: {first: number}; old_text: string; new_text: string}[]}[]};

for (const provider of ["claude", "codex"] as const satisfies readonly Provider[]) {
    test(`${provider} CLI previews and applies a C# and a Go rename through the real Crosscut bridge, and its next search sees each new name`, async () => {
        expect(existsSync(bridge)).toBe(true);
        expect(existsSync(resolve(bridge, "../csharp-worker", WORKER))).toBe(true);
        const scratch = await realpath(await mkdtemp(join(tmpdir(), `crosscut-rename-${provider}-`)));
        const repo = join(scratch, "repo");
        const go = join(scratch, "go");
        const home = join(scratch, "home");
        const env = {CROSSCUT_HOME: home, CROSSCUT_IDLE_EXIT_SECS: "60"};
        await cp(join(overload, "baseline"), repo, {recursive: true,
            filter: source => !/[\/](bin|obj)$/.test(source)});
        await cp(join(goFixture, "baseline"), go, {recursive: true});
        for (const root of [repo, go]) {
            git(root, "init", "-q");
            git(root, "config", "core.autocrlf", "false");
            git(root, "add", "-A");
            git(root, "commit", "-q", "-m", "baseline");
        }
        const before = {caller: await readFile(join(repo, "Caller.cs"), "utf8"),
            overloads: await readFile(join(repo, "Overloads.cs"), "utf8"),
            main: await readFile(join(go, "app/main.go"), "utf8"),
            shapes: await readFile(join(go, "shapes/shapes.go"), "utf8")};
        // `Scale` where `shapes/shapes.go` declares it: a rename across both packages.
        const scale = {path: "shapes/shapes.go", ...await positionOf(join(go, "shapes/shapes.go"), "func Scale", 5)};
        // The direct client registers the repository and waits for the worker's first complete
        // answer, so the CLI session is not spent loading the solution.
        const direct = new CrosscutClient({name: "harness", stateDir: home, crosscut: bridge});
        const connection = await direct.connect();
        let model: ReturnType<typeof startFakeModel> | undefined;
        try {
            const workspace = (await connection.open(repo)).workspace_id;
            for (let tries = 0; ; tries++) {
                const answer = await connection.definition({workspace_id: workspace, ...PICK});
                if (answer.coverage.complete) break;
                if (tries > 240) throw new Error(`no complete definition in ${repo}: ${JSON.stringify(answer)}`);
                await Bun.sleep(250);
            }
            const goWorkspace = (await connection.open(go)).workspace_id;
            await settle(connection, goWorkspace, scale, go);
            model = startFakeModel({rename: [
                prepareRename(workspace, PICK.path, PICK.line, PICK.column, "Choose"),
                applyPrepared(workspace),
                json(search(workspace, "Choose")),
                json(prepareRename(goWorkspace, scale.path, scale.line, scale.column, "Multiply")),
                applyPrepared(goWorkspace),
                json(search(goWorkspace, "Multiply")),
                {text: "Renamed."},
            ]});
            const final = await runSession({provider, model, script: "rename", serverName: "crosscut",
                tools: ["semantic_prepare_rename", "edit_apply", "graph_search_symbols"],
                server: {command: bridge, args: ["mcp"], env}});
            expect(model.errors).toEqual([]);
            const calls = model.calls.filter(call => call.provider === provider && call.script === "rename");
            expect(calls.map(call => call.turn)).toEqual([0, 1, 2, 3, 4, 5, 6]);
            const [prepared, applied, searched, preparedGo, appliedGo, searchedGo] = results(calls[6]);

            // The preview: both files, `Pick` replaced at the call and the `long` overload, and
            // a plan bound to this workspace. Nothing written yet.
            expect(prepared.name).toBe("mcp__crosscut__semantic_prepare_rename");
            if (provider === "claude") expect(prepared.error).toBe(false);
            // The previews are compact, as a model receives them by default.
            expect(objects(textOf(prepared.content))).toEqual([]);
            const preview = previewOf(prepared);
            expect(preview.plan_id).toMatch(/^plan_[0-9a-f]{32}$/);
            expect(preview.revision.workspace_id).toBe(workspace);
            expect(preview.coverage).toEqual({complete: true, gaps: []});
            expect(preview.files.map(file => [file.path, file.edits.map(edit => [edit.old_text, edit.new_text])]))
                .toEqual([["Caller.cs", [["Pick", "Choose"]]], ["Overloads.cs", [["Pick", "Choose"]]]]);
            expect(preview.files[0]!.edits[0]!.lines.first).toBe(1);

            // The application: the plan the model was given, both files written, and the
            // revision indexed from them.
            expect(applied.name).toBe("mcp__crosscut__edit_apply");
            expect(applied.input).toEqual({workspace_id: workspace, plan_id: preview.plan_id, format: "json"});
            if (provider === "claude") expect(applied.error).toBe(false);
            const outcome = answerOf<{applied: string[]; conflicts: string[]; revision?: {workspace_id: string; sequence: string}}>(
                applied, "applied");
            expect(outcome.applied).toEqual(["Caller.cs", "Overloads.cs"]);
            expect(outcome.conflicts ?? []).toEqual([]);
            expect(outcome.revision?.workspace_id).toBe(workspace);
            expect(BigInt(outcome.revision!.sequence)).toBeGreaterThan(BigInt(preview.revision.sequence));
            expect(await readFile(join(repo, "Caller.cs"), "utf8")).toBe(before.caller.replace("Pick", "Choose"));
            expect(await readFile(join(repo, "Overloads.cs"), "utf8")).toBe(before.overloads.replaceAll("Pick", "Choose"));

            // The search right after answers from the application's revision and finds the
            // renamed overload.
            expect(searched.name).toBe("mcp__crosscut__graph_search_symbols");
            if (provider === "claude") expect(searched.error).toBe(false);
            const found = answerOf<{revision: unknown; coverage: unknown; symbols: {path: string}[]}>(searched, "symbols");
            expect(found.revision).toEqual(outcome.revision);
            expect(found.coverage).toEqual({complete: true, gaps: []});
            expect(found.symbols.map(symbol => symbol.path)).toEqual(["Overloads.cs"]);

            // The Go rename, answered by gopls: `Scale` in both packages and the doc comment,
            // applied from the Go plan, and searched in that workspace's new revision.
            expect(preparedGo.name).toBe("mcp__crosscut__semantic_prepare_rename");
            if (provider === "claude") expect(preparedGo.error).toBe(false);
            // Asked for json, so the answer names gopls as its provider.
            const previewGo = answerOf<Preview & {provenance?: {provider: string}}>(preparedGo, "plan_id");
            expect(previewGo.provenance?.provider).toBe("gopls");
            expect(previewGo.revision.workspace_id).toBe(goWorkspace);
            expect(previewGo.coverage).toEqual({complete: true, gaps: []});
            expect(previewGo.files.map(file => [file.path, file.edits.map(edit => [edit.old_text, edit.new_text])]))
                .toEqual([["app/main.go", [["Scale", "Multiply"]]],
                    ["shapes/shapes.go", [["Scale", "Multiply"], ["Scale", "Multiply"]]]]);
            expect(appliedGo.input).toEqual({workspace_id: goWorkspace, plan_id: previewGo.plan_id, format: "json"});
            if (provider === "claude") expect(appliedGo.error).toBe(false);
            const outcomeGo = answerOf<{applied: string[]; revision?: {workspace_id: string}}>(appliedGo, "applied");
            expect(outcomeGo.applied).toEqual(["app/main.go", "shapes/shapes.go"]);
            expect(outcomeGo.revision?.workspace_id).toBe(goWorkspace);
            expect(await readFile(join(go, "app/main.go"), "utf8")).toBe(before.main.replace("Scale", "Multiply"));
            expect(await readFile(join(go, "shapes/shapes.go"), "utf8")).toBe(before.shapes.replaceAll("Scale", "Multiply"));
            if (provider === "claude") expect(searchedGo.error).toBe(false);
            const foundGo = answerOf<{revision: unknown; symbols: {path: string}[]}>(searchedGo, "symbols");
            expect(foundGo.revision).toEqual(outcomeGo.revision);
            expect(foundGo.symbols.map(symbol => symbol.path)).toEqual(["shapes/shapes.go"]);
            expect(final).toBe("Renamed.");
        } finally {
            await model?.stop();
            await connection.close();
            Bun.spawnSync([bridge, "daemon", "stop"], {env: {...process.env, ...env}});
            await rm(scratch, {recursive: true, force: true, maxRetries: 6, retryDelay: 150});
        }
    }, 300_000);
}
