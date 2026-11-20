import {expect, test} from "bun:test";
import {existsSync} from "node:fs";
import {mkdtemp, realpath, rm} from "node:fs/promises";
import {tmpdir} from "node:os";
import {join, resolve} from "node:path";
import {runSession} from "./session";
import {startFakeModel, type ModelCall, type Provider, type Step} from "./server";

// The real `crosscut mcp` bridge and the real daemon beside it. `cargo build --workspace`
// (which `scripts/check.ps1` runs before the harness) puts both in target/debug.
const bridge = resolve(import.meta.dir, "../../target/debug/crosscut.exe");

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

for (const provider of ["claude", "codex"] as const satisfies readonly Provider[]) {
    test(`${provider} CLI receives the workspace and the typed error from the real Crosscut bridge`, async () => {
        expect(existsSync(bridge)).toBe(true);
        const scratch = await realpath(await mkdtemp(join(tmpdir(), `crosscut-accept-${provider}-`)));
        const repo = join(scratch, "repo");
        const home = join(scratch, "home");
        const env = {CROSSCUT_HOME: home, CROSSCUT_IDLE_EXIT_SECS: "60"};
        await Bun.write(join(repo, "README.txt"), "fixture\n");
        git(repo, "init", "-q");
        git(repo, "add", "README.txt");
        git(repo, "commit", "-q", "-m", "initial");
        const model = startFakeModel({accept: [open(repo), open("relative/path"), {text: "Crosscut acceptance complete."}]});
        try {
            const final = await runSession({
                provider, model, script: "accept", serverName: "crosscut", tools: ["workspace_open"],
                server: {command: bridge, args: ["mcp"], env},
            });
            expect(model.errors).toEqual([]);
            const calls = model.calls.filter(call => call.provider === provider && call.script === "accept");
            expect(calls.map(call => call.turn)).toEqual([0, 1, 2]);
            const [opened, refused] = results(calls[2]);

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
