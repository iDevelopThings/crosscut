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
            open(repo), search(workspace, "Widget"), definition(workspace, cases.widgets.a[1], 1),
            open("relative/path"),
            outline(workspace, cases.widgets.a[0]), indexCoverage(workspace),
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
            expect(calls.map(call => call.turn)).toEqual([0, 1, 2, 3, 4, 5, 6]);
            const [opened, searched, defined, refused, outlined, covered] = results(calls[6]);

            // The workspace the daemon registered, as the model received it.
            expect(opened.name).toBe("mcp__crosscut__workspace_open");
            expect(opened.input).toEqual({root: repo});
            if (provider === "claude") expect(opened.error).toBe(false);
            const description = objects(opened.content)[0] ?? {};
            expect(description.workspace_id).toMatch(/^ws_[0-9a-f]{32}$/);
            expect(description.repository_id).toMatch(/^repo_[0-9a-f]{32}$/);
            expect(description.attachment_id).toMatch(/^att_[0-9a-f]{32}$/);
            expect(String(description.root).toLowerCase()).toBe(repo.toLowerCase());
            expect(description.checkout_kind).toBe("primary");
            expect(description.workspace_id).toBe(workspace);

            // The search the model asked for, answered from the Tree-sitter index of that
            // workspace's latest revision, with every file covered.
            expect(searched.name).toBe("mcp__crosscut__graph_search_symbols");
            if (provider === "claude") expect(searched.error).toBe(false);
            const answer = objects(searched.content).find(object => "symbols" in object) ?? {};
            expect((answer.revision as Record<string, unknown>)?.workspace_id).toBe(workspace);
            expect((answer.provenance as Record<string, unknown>)?.provider).toBe("tree-sitter");
            expect(answer.coverage).toEqual({complete: true, gaps: []});
            const found = (answer.symbols as {path: string}[]).map(symbol => symbol.path).sort();
            expect(found).toEqual(cases.widgets.a);

            // The definition tool is listed and reaches the daemon for the opened workspace (an
            // unknown one would be refused as such), which routes the TypeScript file to
            // typescript-language-server and answers at that workspace's revision. The cursor
            // is on a keyword and the server may still be loading, so only where the answer
            // came from is asserted here; the fixture case below asserts locations.
            expect(defined.name).toBe("mcp__crosscut__semantic_definition");
            expect(defined.input).toEqual({workspace_id: workspace, path: cases.widgets.a[1], line: 1});
            if (provider === "claude") expect(defined.error).toBe(false);
            const located = answerOf<Record<string, any>>(defined, "definitions");
            expect(located.revision?.workspace_id).toBe(workspace);
            expect(located.provenance?.provider).toBe("typescript-language-server");

            // The typed error, as structured data the model can branch on.
            expect(refused.input).toEqual({root: "relative/path"});
            if (provider === "claude") expect(refused.error).toBe(true);
            // Exactly the typed data, not wrapped in the JSON-RPC error object.
            expect(objects(refused.content)[0]).toEqual({code: "invalid_root", reason: "not_absolute"});
            // Codex shows its model the structured content alone, so only Claude's sees the sentence.
            if (provider === "claude") expect(refused.text).toContain("The path is not absolute.");

            // The outline of a file that defines a Widget, and the workspace's coverage, from
            // the same revision's index, each complete.
            expect(outlined.name).toBe("mcp__crosscut__graph_file_outline");
            if (provider === "claude") expect(outlined.error).toBe(false);
            const outline = objects(outlined.content).find(object => "symbols" in object) ?? {};
            expect((outline.revision as Record<string, unknown>)?.workspace_id).toBe(workspace);
            expect(outline.coverage).toEqual({complete: true, gaps: []});
            const declared = outline.symbols as {name: string, path: string, kind: string}[];
            expect(declared.every(symbol => symbol.path === cases.widgets.a[0])).toBe(true);
            expect(declared.map(symbol => symbol.name)).toContain("Widget");
            expect(covered.name).toBe("mcp__crosscut__graph_index_coverage");
            if (provider === "claude") expect(covered.error).toBe(false);
            const report = objects(covered.content).find(object => "files_indexed" in object) ?? {};
            expect(report.revision).toEqual(outline.revision);
            expect(report.coverage).toEqual({complete: true, gaps: []});
            expect(report.gaps).toEqual([]);
            expect(report.files_indexed).toBeGreaterThan(0);
            expect(report.files_with_parse_errors).toBe(0);
            expect(final).toBe("Crosscut acceptance complete.");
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
                open(a), open(b),
                {...together(search(ids[0], "Pick"), search(ids[1], "Pick")), before: diverge},
                together(definition(ids[1], PICK.path, PICK.line, PICK.column),
                    definition(ids[0], PICK.path, PICK.line, PICK.column)),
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
                expect(result.input).toEqual({workspace_id: expected[n].id, ...PICK});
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
                open(b),
                together(definition(ids[1], PICK.path, PICK.line, PICK.column), status(ids[1])),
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
                open(cs), open(go),
                together(search(ids[0], "Pick"), search(ids[1], "Pick")),
                together(definition(ids[0], PICK.path, PICK.line, PICK.column),
                    definition(ids[1], GO_PICK.path, GO_PICK.line, GO_PICK.column)),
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
            expect(definedCs.input).toEqual({workspace_id: ids[0], ...PICK});
            if (provider === "claude") expect(definedCs.error).toBe(false);
            const answer = answerOf<Definition>(definedCs, "definitions");
            expect(answer.revision).toEqual({workspace_id: ids[0], sequence: searchedAt[0]});
            expect(answer.coverage).toEqual({complete: true, gaps: []});
            expect(answer.definitions.map(location => [location.kind, location.path])).toEqual([["workspace", "Overloads.cs"]]);
            expect(definedGo.input).toEqual({workspace_id: ids[1], ...GO_PICK});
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

// The Go and TypeScript fixtures: a module with two packages, and a project importing a JSON
// module and a package from its own `node_modules`.
const goFixture = resolve(import.meta.dir, "../fixtures/go-module");
const typescriptProject = resolve(import.meta.dir, "../fixtures/typescript-project");

for (const provider of ["claude", "codex"] as const satisfies readonly Provider[]) {
    test(`${provider} CLI asks a definition in the Go and the TypeScript fixture on one connection, each answered by its own language server`, async () => {
        expect(existsSync(bridge)).toBe(true);
        const scratch = await realpath(await mkdtemp(join(tmpdir(), `crosscut-go-ts-${provider}-`)));
        const go = join(scratch, "go");
        const ts = join(scratch, "ts");
        const home = join(scratch, "home");
        const env = {CROSSCUT_HOME: home, CROSSCUT_IDLE_EXIT_SECS: "60"};
        for (const [fixture, root] of [[goFixture, go], [typescriptProject, ts]]) {
            await cp(join(fixture, "baseline"), root, {recursive: true});
            git(root, "init", "-q");
            git(root, "config", "core.autocrlf", "false");
            git(root, "add", "-A");
            git(root, "commit", "-q", "-m", "baseline");
        }
        // What an install puts in the checkout; its `.gitignore` keeps it out of the tree.
        await cp(join(typescriptProject, "node_modules"), join(ts, "node_modules"), {recursive: true});
        // `shapes.Unit()` in `app/main.go` and `add(data.count, 1)` in `src/main.ts`.
        const unit = {path: "app/main.go", ...await positionOf(join(go, "app/main.go"), "shapes.Unit()", 7)};
        const add = {path: "src/main.ts", ...await positionOf(join(ts, "src/main.ts"), "add(data")};
        const direct = new CrosscutClient({name: "harness", stateDir: home, crosscut: bridge});
        const connection = await direct.connect();
        let model: ReturnType<typeof startFakeModel> | undefined;
        try {
            const ids = [(await connection.open(go)).workspace_id, (await connection.open(ts)).workspace_id];
            await settle(connection, ids[0], unit, go);
            await settle(connection, ids[1], add, ts);
            model = startFakeModel({"go-ts": [
                together(definition(ids[0], unit.path, unit.line, unit.column),
                    definition(ids[1], add.path, add.line, add.column)),
                {text: "Go and TypeScript answered."},
            ]});
            const final = await runSession({provider, model, script: "go-ts", serverName: "crosscut",
                tools: ["semantic_definition"], server: {command: bridge, args: ["mcp"], env}});
            expect(model.errors).toEqual([]);
            const calls = model.calls.filter(call => call.provider === provider && call.script === "go-ts");
            expect(calls.map(call => call.turn)).toEqual([0, 1]);
            const [definedGo, definedTs] = results(calls[1]);
            const expected = [
                {result: definedGo, workspace: ids[0], at: unit, provider: "gopls", file: "shapes/shapes.go", line: 4},
                {result: definedTs, workspace: ids[1], at: add, provider: "typescript-language-server", file: "src/math.ts", line: 1},
            ];
            for (const {result, workspace, at, provider: backend, file, line} of expected) {
                expect(result.name).toBe("mcp__crosscut__semantic_definition");
                expect(result.input).toEqual({workspace_id: workspace, ...at});
                if (provider === "claude") expect(result.error).toBe(false);
                const answer = answerOf<Definition & {provenance: {provider: string};
                    definitions: {lines?: {first: number}}[]}>(result, "definitions");
                expect(answer.revision.workspace_id).toBe(workspace);
                expect(answer.provenance.provider).toBe(backend);
                expect(answer.coverage).toEqual({complete: true, gaps: []});
                expect(answer.definitions.map(location => [location.kind, location.path, location.lines?.first]))
                    .toEqual([["workspace", file, line]]);
            }
            expect(final).toBe("Go and TypeScript answered.");
        } finally {
            await model?.stop();
            await connection.close();
            Bun.spawnSync([bridge, "daemon", "stop"], {env: {...process.env, ...env}});
            await rm(scratch, {recursive: true, force: true, maxRetries: 6, retryDelay: 150});
        }
    }, 300_000);
}

/** The gopls daemons in the daemon's tree, by process ID: each `gopls.exe` not started by another. */
async function goplsProcesses(direct: CrosscutClient): Promise<number[]> {
    const processes = (await direct.usage())?.processes ?? [];
    const gopls = processes.filter(process => process.name === "gopls.exe");
    return gopls.filter(process => !gopls.some(other => other.pid === process.parent_pid)).map(process => process.pid);
}

for (const provider of ["claude", "codex"] as const satisfies readonly Provider[]) {
    test(`${provider} CLI asks a Go definition, the language server is killed and an edit made, and the next call is answered by a restarted server`, async () => {
        expect(existsSync(bridge)).toBe(true);
        const scratch = await realpath(await mkdtemp(join(tmpdir(), `crosscut-restart-${provider}-`)));
        const go = join(scratch, "go");
        const home = join(scratch, "home");
        const env = {CROSSCUT_HOME: home, CROSSCUT_IDLE_EXIT_SECS: "60"};
        await cp(join(goFixture, "baseline"), go, {recursive: true});
        git(go, "init", "-q");
        git(go, "config", "core.autocrlf", "false");
        git(go, "add", "-A");
        git(go, "commit", "-q", "-m", "baseline");
        const unit = {path: "app/main.go", ...await positionOf(join(go, "app/main.go"), "shapes.Unit()", 7)};
        const direct = new CrosscutClient({name: "harness", stateDir: home, crosscut: bridge});
        const connection = await direct.connect();
        let model: ReturnType<typeof startFakeModel> | undefined;
        let killed: number[] = [];
        try {
            const workspace = (await connection.open(go)).workspace_id;
            await settle(connection, workspace, unit, go);
            // Between the two calls: the daemon's gopls dies, and `Unit` moves down a line in a
            // change nobody staged.
            const kill = async () => {
                killed = await goplsProcesses(direct);
                expect(killed.length).toBe(1);
                for (const pid of killed) Bun.spawnSync(["taskkill", "/F", "/T", "/PID", String(pid)]);
                const shapes = join(go, "shapes/shapes.go");
                await Bun.write(shapes, (await readFile(shapes, "utf8")).replace("// Unit", "\n// Unit"));
            };
            model = startFakeModel({"restart": [
                definition(workspace, unit.path, unit.line, unit.column),
                {...definition(workspace, unit.path, unit.line, unit.column), before: kill},
                {text: "Answered before and after the restart."},
            ]});
            const final = await runSession({provider, model, script: "restart", serverName: "crosscut",
                tools: ["semantic_definition"], server: {command: bridge, args: ["mcp"], env}});
            expect(model.errors).toEqual([]);
            const calls = model.calls.filter(call => call.provider === provider && call.script === "restart");
            expect(calls.map(call => call.turn)).toEqual([0, 1, 2]);
            const [first, second] = results(calls[2]);
            const answers = [first, second].map(result => {
                expect(result.name).toBe("mcp__crosscut__semantic_definition");
                expect(result.input).toEqual({workspace_id: workspace, ...unit});
                if (provider === "claude") expect(result.error).toBe(false);
                return answerOf<Definition & {provenance: {provider: string};
                    definitions: {lines?: {first: number}}[]}>(result, "definitions");
            });
            expect(answers[0].coverage).toEqual({complete: true, gaps: []});
            // The restarted server may still be loading as it answers, which the answer says.
            const reasons = (answers[1].coverage.gaps as {reason: string}[]).map(gap => gap.reason);
            expect(reasons.filter(reason => reason !== "backend_loading")).toEqual([]);
            expect(answers[1].coverage.complete).toBe(reasons.length === 0);
            for (const [answer, line] of [[answers[0], 4], [answers[1], 5]] as const) {
                expect(answer.revision.workspace_id).toBe(workspace);
                expect(answer.provenance.provider).toBe("gopls");
                expect(answer.definitions.map(location => [location.kind, location.path, location.lines?.first]))
                    .toEqual([["workspace", "shapes/shapes.go", line]]);
            }
            expect(BigInt(answers[1].revision.sequence)).toBeGreaterThan(BigInt(answers[0].revision.sequence));
            const restarted = await goplsProcesses(direct);
            expect(restarted.length).toBe(1);
            expect(killed).not.toContain(restarted[0]);
            expect(final).toBe("Answered before and after the restart.");
        } finally {
            await model?.stop();
            await connection.close();
            Bun.spawnSync([bridge, "daemon", "stop"], {env: {...process.env, ...env}});
            await rm(scratch, {recursive: true, force: true, maxRetries: 6, retryDelay: 150});
        }
    }, 300_000);
}

// The edge fixture: one clean source per shipped language, a second Go `register` so the call
// from `NewCircle` is ambiguous, and a chain `a → b → c → d` with a shortcut `a → c`.
const edgeCases = resolve(import.meta.dir, "../fixtures/edges/cases.json");
const structural = resolve(import.meta.dir, "../fixtures/structural");

function neighbors(workspace_id: string, symbol: string, direction: "incoming" | "outgoing"): Step {
    const input = {workspace_id, symbol, direction};
    return {
        call: {name: "mcp__crosscut__graph_neighbors", input},
        codex: {namespace: "mcp__crosscut", name: "graph_neighbors", input},
    };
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
        // revision, found first through the direct client.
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
            handles.outer = await handle("Circle", cases.container.outer, cases.container.path);
            handles.caller = await handle(cases.calls[0].caller, cases.calls[0].caller, cases.calls[0].path);
            handles.a = await handle("a", "a", cases.chain.path);
            handles.d = await handle("d", "d", cases.chain.path);
        }
        const model = startFakeModel({edges: [
            open(repo),
            neighbors(workspace, handles.outer, "outgoing"),
            neighbors(workspace, handles.caller, "outgoing"),
            trace(workspace, handles.a, handles.d),
            {text: "Edges received."},
        ]});
        try {
            const final = await runSession({
                provider, model, script: "edges", serverName: "crosscut",
                tools: ["workspace_open", "graph_neighbors", "graph_trace_paths"],
                server: {command: bridge, args: ["mcp"], env},
            });
            expect(model.errors).toEqual([]);
            const calls = model.calls.filter(call => call.provider === provider && call.script === "edges");
            expect(calls.map(call => call.turn)).toEqual([0, 1, 2, 3, 4]);
            // The model opens the workspace first, so the checkout is watched while it asks.
            const [, contained, called, traced] = results(calls[4]);

            // The C# class's outgoing edges include its member by containment, resolved.
            expect(contained.name).toBe("mcp__crosscut__graph_neighbors");
            if (provider === "claude") expect(contained.error).toBe(false);
            const outer = answerOf<{revision: {workspace_id: string}; coverage: unknown; edges: Edge[]}>(contained, "edges");
            expect(outer.revision?.workspace_id).toBe(workspace);
            expect(outer.coverage).toEqual({complete: true, gaps: []});
            const member = outer.edges.filter(edge => edge.to?.qualified_name === cases.container.inner);
            expect(member.map(edge => [edge.kind, edge.confidence, edge.candidates]))
                .toEqual([["contains", "resolved", 1]]);

            // `register` is defined twice in Go, so the call from `NewCircle` is a candidate
            // edge to each definition, and each says it is one of 2.
            expect(called.name).toBe("mcp__crosscut__graph_neighbors");
            if (provider === "claude") expect(called.error).toBe(false);
            const caller = answerOf<{coverage: unknown; edges: Edge[]}>(called, "edges");
            expect(caller.coverage).toEqual({complete: true, gaps: []});
            const register = caller.edges.filter(edge => edge.name === cases.calls[0].callee);
            expect(register.map(edge => [edge.kind, edge.confidence, edge.candidates, edge.to?.path]).sort())
                .toEqual([["calls", "candidate", 2, cases.duplicate.path], ["calls", "candidate", 2, cases.calls[0].path]]);

            // From `a` to `d`, the shortcut through `c` first, then the path through `b`.
            expect(traced.name).toBe("mcp__crosscut__graph_trace_paths");
            if (provider === "claude") expect(traced.error).toBe(false);
            const paths = answerOf<{coverage: unknown; paths: {edges: Edge[]}[]}>(traced, "paths");
            expect(paths.coverage).toEqual({complete: true, gaps: []});
            expect(paths.paths.map(path => path.edges.map(edge => edge.to?.qualified_name)))
                .toEqual([["c", "d"], ["b", "c", "d"]]);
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

/** `edit_apply` of the plan the model's latest `semantic_prepare_rename` returned. */
function applyPrepared(workspace_id: string): Step {
    const step: Step = {
        call: {name: "mcp__crosscut__edit_apply", input: {workspace_id}},
        codex: {namespace: "mcp__crosscut", name: "edit_apply", input: {workspace_id}},
    };
    step.before = call => {
        const prepared = results(call).filter(result => result.name === "mcp__crosscut__semantic_prepare_rename").at(-1);
        const plan_id = prepared && answerOf<{plan_id?: string}>(prepared, "plan_id").plan_id;
        if (!plan_id) throw new Error("no plan_id in the prepare result");
        step.call!.input = {workspace_id, plan_id};
        step.codex!.input = {workspace_id, plan_id};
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
                search(workspace, "Choose"),
                prepareRename(goWorkspace, scale.path, scale.line, scale.column, "Multiply"),
                applyPrepared(goWorkspace),
                search(goWorkspace, "Multiply"),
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
            const preview = answerOf<Preview>(prepared, "plan_id");
            expect(preview.plan_id).toMatch(/^plan_[0-9a-f]{32}$/);
            expect(preview.revision.workspace_id).toBe(workspace);
            expect(preview.coverage).toEqual({complete: true, gaps: []});
            expect(preview.files.map(file => [file.path, file.edits.map(edit => [edit.old_text, edit.new_text])]))
                .toEqual([["Caller.cs", [["Pick", "Choose"]]], ["Overloads.cs", [["Pick", "Choose"]]]]);
            expect(preview.files[0]!.edits[0]!.lines.first).toBe(1);

            // The application: the plan the model was given, both files written, and the
            // revision indexed from them.
            expect(applied.name).toBe("mcp__crosscut__edit_apply");
            expect(applied.input).toEqual({workspace_id: workspace, plan_id: preview.plan_id});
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
            const previewGo = answerOf<Preview & {provenance: {provider: string}}>(preparedGo, "plan_id");
            expect(previewGo.revision.workspace_id).toBe(goWorkspace);
            expect(previewGo.provenance.provider).toBe("gopls");
            expect(previewGo.coverage).toEqual({complete: true, gaps: []});
            expect(previewGo.files.map(file => [file.path, file.edits.map(edit => [edit.old_text, edit.new_text])]))
                .toEqual([["app/main.go", [["Scale", "Multiply"]]],
                    ["shapes/shapes.go", [["Scale", "Multiply"], ["Scale", "Multiply"]]]]);
            expect(appliedGo.input).toEqual({workspace_id: goWorkspace, plan_id: previewGo.plan_id});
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

// Milestone 4's Unicode positions through the real bridge: a Go declaration on the first line
// of a file with a byte-order mark, after a combining mark and a surrogate pair, in CRLF, and
// a use of it after the same text in another file. gopls counts the mark of a file it reads;
// the answer must not.
const NON_ASCII = "/* é\u{1F600} */";
const UNICODE_DECL = `﻿package uni; ${NON_ASCII} func Target() int { return 1 }\r\n`;
const UNICODE_USE = `package uni\r\n\r\nvar _ = ${NON_ASCII} Target() + ${NON_ASCII} Target()\r\n`;

/** Where the `nth` `needle` of `text` is: its byte offset, and its 1-based line and character
 * column (code points, the byte-order mark not counted), worked out apart from Crosscut. */
function located(text: string, needle: string, nth = 0): {byte: number; line: number; column: number} {
    let at = -1;
    for (let n = 0; n <= nth; n++) at = text.indexOf(needle, at + 1);
    if (at < 0) throw new Error(`no ${needle}`);
    const before = text.slice(0, at);
    const lineStart = before.lastIndexOf("\n") + 1;
    const marked = lineStart === 0 && text.startsWith("﻿") ? 1 : 0;
    return {
        byte: Buffer.byteLength(before, "utf8"),
        line: before.split("\n").length,
        column: Array.from(before.slice(lineStart)).length - marked + 1,
    };
}

for (const provider of ["claude", "codex"] as const satisfies readonly Provider[]) {
    test(`${provider} CLI asks a Go definition and rename after non-ASCII text and a byte-order mark, answered in characters`, async () => {
        expect(existsSync(bridge)).toBe(true);
        const scratch = await realpath(await mkdtemp(join(tmpdir(), `crosscut-unicode-${provider}-`)));
        const go = join(scratch, "go");
        const home = join(scratch, "home");
        const env = {CROSSCUT_HOME: home, CROSSCUT_IDLE_EXIT_SECS: "60"};
        await cp(join(goFixture, "baseline"), go, {recursive: true});
        await Bun.write(join(go, "uni/decl.go"), UNICODE_DECL);
        await Bun.write(join(go, "uni/use.go"), UNICODE_USE);
        git(go, "init", "-q");
        git(go, "config", "core.autocrlf", "false");
        git(go, "add", "-A");
        git(go, "commit", "-q", "-m", "baseline");
        const declared = located(UNICODE_DECL, "Target");
        const second = located(UNICODE_USE, "Target", 1);
        const direct = new CrosscutClient({name: "harness", stateDir: home, crosscut: bridge});
        const connection = await direct.connect();
        let model: ReturnType<typeof startFakeModel> | undefined;
        try {
            const id = (await connection.open(go)).workspace_id;
            const use = {path: "uni/use.go", line: second.line, column: second.column + 1};
            await settle(connection, id, use, go);
            model = startFakeModel({unicode: [
                together(definition(id, use.path, use.line, use.column),
                    prepareRename(id, "uni/decl.go", declared.line, declared.column, "Größe")),
                {text: "Unicode answered."},
            ]});
            const final = await runSession({provider, model, script: "unicode", serverName: "crosscut",
                tools: ["semantic_definition", "semantic_prepare_rename"], server: {command: bridge, args: ["mcp"], env}});
            expect(model.errors).toEqual([]);
            const calls = model.calls.filter(call => call.provider === provider && call.script === "unicode");
            expect(calls.map(call => call.turn)).toEqual([0, 1]);
            const [defined, prepared] = results(calls[1]);
            const at = (file: string, where: {byte: number; line: number; column: number}) => ({
                kind: "workspace", path: file,
                range: {start: where.byte, end: where.byte + "Target".length},
                lines: {first: where.line, last: where.line},
                span: {start: {line: where.line, column: where.column},
                    end: {line: where.line, column: where.column + "Target".length}},
            });

            expect(defined.name).toBe("mcp__crosscut__semantic_definition");
            if (provider === "claude") expect(defined.error).toBe(false);
            const answer = answerOf<Definition>(defined, "definitions");
            expect(answer.coverage).toEqual({complete: true, gaps: []});
            expect(answer.definitions).toEqual([at("uni/decl.go", declared)]);

            expect(prepared.name).toBe("mcp__crosscut__semantic_prepare_rename");
            if (provider === "claude") expect(prepared.error).toBe(false);
            const preview = answerOf<Preview & {files: {path: string; edits: Record<string, unknown>[]}[]}>(prepared, "plan_id");
            expect(preview.coverage).toEqual({complete: true, gaps: []});
            const edits = preview.files.flatMap(file => file.edits.map(edit =>
                ({kind: "workspace", path: file.path, range: edit.range, lines: edit.lines, span: edit.span})))
                .sort((a, b) => a.path.localeCompare(b.path) || (a.range as {start: number}).start - (b.range as {start: number}).start);
            expect(edits).toEqual([
                at("uni/decl.go", declared),
                at("uni/use.go", located(UNICODE_USE, "Target", 0)),
                at("uni/use.go", second),
            ]);
            expect(final).toBe("Unicode answered.");
        } finally {
            await model?.stop();
            await connection.close();
            Bun.spawnSync([bridge, "daemon", "stop"], {env: {...process.env, ...env}});
            await rm(scratch, {recursive: true, force: true, maxRetries: 6, retryDelay: 150});
        }
    }, 300_000);
}
