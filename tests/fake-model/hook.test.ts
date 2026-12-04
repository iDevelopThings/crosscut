import {afterAll, beforeAll, expect, test} from "bun:test";
import {appendFile, copyFile, mkdir, mkdtemp, rm, writeFile} from "node:fs/promises";
import {tmpdir} from "node:os";
import {join, resolve} from "node:path";
import {runSession} from "./session";
import {startFakeModel, type ModelCall} from "./server";

// `crosscut hook` as Claude Code runs it: one call on stdin, a denial or nothing on stdout,
// against the real daemon (ADR 0008).
const crosscut = resolve(import.meta.dir, "../../target/debug/crosscut.exe");
const FUNCTIONS = 40;
let scratch: string, repo: string, worktree: string, plain: string, env: Record<string, string>;

function run(command: string[], cwd: string) {
    const done = Bun.spawnSync(command, {cwd, env, stderr: "pipe"});
    if (done.exitCode !== 0) throw new Error(`${command.join(" ")}: ${done.stderr.toString()}`);
}

const git = (cwd: string, ...args: string[]) => run(["git", "-c", "user.name=Crosscut test",
    "-c", "user.email=test@localhost", "-c", "commit.gpgSign=false", ...args], cwd);

/** The reason the call is denied, or `undefined` when it goes through. */
function hook(tool_name: string, tool_input: object, cwd = repo, environment = env): string | undefined {
    const done = Bun.spawnSync([crosscut, "hook"], {env: environment, stderr: "pipe",
        stdin: Buffer.from(JSON.stringify({hook_event_name: "PreToolUse", cwd, tool_name, tool_input}))});
    expect(done.exitCode).toBe(0);
    const text = done.stdout.toString().trim();
    if (!text) return undefined;
    const output = JSON.parse(text).hookSpecificOutput;
    expect(output.permissionDecision).toBe("deny");
    return output.permissionDecisionReason;
}

beforeAll(async () => {
    scratch = await mkdtemp(join(tmpdir(), "crosscut-hook-"));
    repo = join(scratch, "repo");
    worktree = join(scratch, "worktree");
    plain = join(scratch, "plain");
    env = {...process.env as Record<string, string>, CROSSCUT_HOME: join(scratch, "home"), CROSSCUT_IDLE_EXIT_SECS: "60"};
    const source = Array.from({length: FUNCTIONS}, (_, n) =>
        `export function renderFrame${n}(): number {\n    // the frame\n    const value = ${n};\n    return value;\n}\n`).join("");
    await mkdir(join(repo, "src"), {recursive: true});
    await mkdir(join(repo, "notes"));
    await mkdir(plain);
    await writeFile(join(repo, "src", "frames.ts"), source);
    await writeFile(join(repo, "src", "short.ts"), source.slice(0, source.indexOf("renderFrame20") - 16));
    await writeFile(join(repo, "src", "broken.ts"), source + "export function (((\n");
    await writeFile(join(repo, "src", "many.ts"),
        Array.from({length: 100}, (_, n) => `export function paintTile${n}() {\n    return ${n};\n}\n`).join(""));
    await writeFile(join(repo, "notes", "long.md"), "## RenderNotes\n\ntext\n".repeat(100));
    await writeFile(join(plain, "frames.ts"), source);
    git(repo, "init", "-q");
    git(repo, "add", ".");
    git(repo, "commit", "-qm", "frames");
    git(repo, "worktree", "add", "-q", worktree);
    await appendFile(join(worktree, "src", "frames.ts"), "export function onlyInWorktree() {\n    return 1;\n}\n");
    git(worktree, "commit", "-qam", "worktree only");
    await writeFile(join(repo, "src", "untracked.ts"), source.replaceAll("renderFrame", "drawFrame"));
    run([crosscut, "daemon", "start"], scratch);
});

afterAll(async () => {
    run([crosscut, "daemon", "stop"], scratch);
    await rm(scratch, {recursive: true, force: true, maxRetries: 6, retryDelay: 150});
});

test("hook denies a whole read of a long code file with its outline, in its own worktree", () => {
    for (const [root, lines] of [[repo, 200], [worktree, 203]] as const) {
        const file_path = join(root, "src", "frames.ts");
        const denial = hook("Read", {file_path}, repo);
        expect(denial).toContain(`[read gate] src/frames.ts has ${lines} lines.`);
        expect(denial).toContain("function renderFrame39");
        expect(denial!.includes("onlyInWorktree")).toBe(root === worktree);
        expect(hook("Read", {file_path, offset: 1, limit: 190}, root)).toContain("this range reads 190 of them");
        expect(hook("Read", {file_path, offset: 1, limit: lines}, root)).toBeUndefined();
        expect(hook("Read", {file_path, offset: 20, limit: 40}, root)).toBeUndefined();
    }
    expect(hook("Bash", {command: "cd ../worktree && cat src/frames.ts 2>&1"})).toContain("onlyInWorktree");
    expect(hook("Bash", {command: "cd ../worktree && rg onlyInWorktree"})).toContain("function onlyInWorktree");
    expect(hook("Bash", {command: "rg onlyInWorktree"})).toBeUndefined();
}, 60_000);

test("hook says how many definitions a cut outline leaves out", () => {
    expect(hook("Read", {file_path: join(repo, "src", "many.ts")})).toContain("(20 further definitions not listed");
});

test("hook lets through what is not an unchanged code file of a checkout", async () => {
    for (const file of ["notes/long.md", "src/short.ts", "src/broken.ts", "src/untracked.ts"]) {
        expect(hook("Read", {file_path: join(repo, file)})).toBeUndefined();
    }
    expect(hook("Read", {file_path: join(plain, "frames.ts")}, plain)).toBeUndefined();
    expect(hook("Grep", {pattern: "RenderNotes", path: "notes"})).toBeUndefined();
    await appendFile(join(worktree, "src", "frames.ts"), "// changed\n");
    expect(hook("Read", {file_path: join(worktree, "src", "frames.ts")}, worktree)).toBeUndefined();
    const garbled = Bun.spawnSync([crosscut, "hook"], {env, stdin: Buffer.from("not json")});
    expect([garbled.exitCode, garbled.stdout.toString()]).toEqual([0, ""]);
});

test("hook denies a search for a known symbol with its definitions", () => {
    for (const [tool, input] of [
        ["Grep", {pattern: "renderFrame7\\("}],
        ["Grep", {pattern: "renderFrame7", path: "src", glob: "*.{ts,tsx}"}],
        ["Bash", {command: "rg -n renderFrame7 src"}],
        ["PowerShell", {command: "Get-ChildItem -Recurse | Select-String renderFrame7"}],
    ] as const) {
        const denial = hook(tool, input);
        expect(denial).toContain("[symbol gate] A text search for renderFrame7");
        expect(denial).toContain("src/frames.ts:36-40 function renderFrame7");
    }
});

test("hook lets other searches through", () => {
    for (const [tool, input] of [
        ["Grep", {pattern: "the frame"}],
        ["Grep", {pattern: "missingSymbolName"}],
        ["Grep", {pattern: "renderFrame7", glob: "*.json"}],
        ["Grep", {pattern: "renderFrame7", path: "src/frames.ts"}],
        ["Grep", {pattern: "renderFrame7", path: "notes"}],
        ["Bash", {command: "cargo test | grep renderFrame7"}],
        ["Bash", {command: "ls src | grep renderFrame7"}],
        ["Bash", {command: "rg renderFrame7 # not-symbol"}],
    ] as const) {
        expect(hook(tool, input)).toBeUndefined();
    }
});

test("hook denies a command printing a whole code file, not a part of it", () => {
    expect(hook("Bash", {command: "cat src/frames.ts"})).toContain("function renderFrame0");
    expect(hook("PowerShell", {command: "Get-Content src\\frames.ts"})).toContain("[read gate]");
    expect(hook("Bash", {command: "cat src/frames.ts | head -20"})).toBeUndefined();
});

test("hook lets every call through when no daemon runs, and starts none", () => {
    const elsewhere = {...env, CROSSCUT_HOME: join(scratch, "no-daemon")};
    const read = () => hook("Read", {file_path: join(repo, "src", "frames.ts")}, repo, elsewhere);
    expect(read()).toBeUndefined();
    const stop = Bun.spawnSync([crosscut, "daemon", "stop"], {env: elsewhere});
    expect(stop.stdout.toString()).toContain("No Crosscut daemon is running");
});

// The shipped plugin in a real Claude Code session: its hooks.json runs the installed
// binary on a Read, and the denial is what the model gets back.
test("claude CLI's Read is denied with the outline by the plugin's hook", async () => {
    const file_path = join(repo, "src", "frames.ts");
    let received = "";
    const model = startFakeModel({gate: [
        {call: {name: "mcp__plugin_crosscut_crosscut__workspace_open", input: {root: repo}}},
        {call: {name: "Read", input: {file_path}}},
        {text: "done", before: (call: ModelCall) => { received = JSON.stringify(call.history); }},
    ]});
    try {
        const localAppData = join(scratch, "local");
        await mkdir(join(localAppData, "Crosscut", "bin"), {recursive: true});
        for (const exe of ["crosscut.exe", "crosscutd.exe"]) {
            await copyFile(crosscut.replace("crosscut.exe", exe), join(localAppData, "Crosscut", "bin", exe));
        }
        // The MCP server is the plugin's own `.mcp.json`: the test registers none.
        await runSession({
            provider: "claude", model, script: "gate", serverName: "plugin_crosscut_crosscut", tools: ["workspace_open"], cwd: repo,
            plugin: {
                dir: resolve(import.meta.dir, "../../claude-plugin"), builtIns: ["Read"], env: {CROSSCUT_HOME: env.CROSSCUT_HOME},
                localAppData,
            },
        });
        expect(model.errors).toEqual([]);
        expect(received).toContain("workspace_id: ws_");
        expect(received).toContain("[read gate] src/frames.ts has 200 lines.");
    } finally {
        model.stop();
    }
}, 60_000);
