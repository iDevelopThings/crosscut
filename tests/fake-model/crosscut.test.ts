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

function definition(workspace_id: string, path: string, line: number): Step {
    const input = {workspace_id, path, line};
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
            open(repo), search(workspace, "Widget"), definition(workspace, cases.widgets.a[0], 1),
            open("relative/path"),
            {text: "Crosscut acceptance complete."},
        ]});
        try {
            const final = await runSession({
                provider, model, script: "accept", serverName: "crosscut",
                tools: ["workspace_open", "graph_search_symbols", "semantic_definition"],
                server: {command: bridge, args: ["mcp"], env},
            });
            expect(model.errors).toEqual([]);
            const calls = model.calls.filter(call => call.provider === provider && call.script === "accept");
            expect(calls.map(call => call.turn)).toEqual([0, 1, 2, 3, 4]);
            const [opened, searched, defined, refused] = results(calls[4]);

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
            // unknown one would be refused as such), which answers unavailable as typed data,
            // since no shipped plugin has a compiler-backed provider yet.
            expect(defined.name).toBe("mcp__crosscut__semantic_definition");
            expect(defined.input).toEqual({workspace_id: workspace, path: cases.widgets.a[0], line: 1});
            if (provider === "claude") expect(defined.error).toBe(true);
            const unavailable = objects(defined.content)[0] ?? {};
            expect(unavailable.code).toBe("unavailable");
            expect(unavailable.operation).toBe("definition");
            expect(String(unavailable.reason)).toContain("has no compiler-backed provider in this daemon");

            // The typed error, as structured data the model can branch on.
            expect(refused.input).toEqual({root: "relative/path"});
            if (provider === "claude") expect(refused.error).toBe(true);
            // Exactly the typed data, not wrapped in the JSON-RPC error object.
            expect(objects(refused.content)[0]).toEqual({code: "invalid_root", reason: "not_absolute"});
            // Codex shows its model the structured content alone, so only Claude's sees the sentence.
            if (provider === "claude") expect(refused.text).toContain("The path is not absolute.");
            expect(final).toBe("Crosscut acceptance complete.");
        } finally {
            await model.stop();
            Bun.spawnSync([bridge, "daemon", "stop"], {env: {...process.env, ...env}});
            await rm(scratch, {recursive: true, force: true, maxRetries: 6, retryDelay: 150});
        }
    }, 90_000);
}
