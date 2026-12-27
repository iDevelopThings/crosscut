import {mkdir, mkdtemp, rm, writeFile, readFile} from "node:fs/promises";
import {tmpdir} from "node:os";
import {join} from "node:path";
import type {Provider} from "./server";

/** `env` adds variables to the server process, such as `CROSSCUT_HOME` for a disposable daemon. */
type McpServer = {command: string; args: string[]; env?: Record<string, string>};
type Options = {
    provider: Provider;
    model: {url: string};
    script: string;
    serverName: string;
    /** Absent when a plugin brings the server. */
    server?: McpServer;
    tools: string[];
    /** Existing disposable checkout for a product scenario. Defaults to an empty temporary directory. */
    cwd?: string;
    /** The checkout whose marketplace offers the `crosscut` plugin, for the session to load;
     * the built-in tools Claude may use, variables for the CLI, and its `LOCALAPPDATA`. The
     * caller owns that directory, since a daemon started from beneath it outlives the session. */
    plugin?: {marketplace: string; builtIns: string[]; env: Record<string, string>; localAppData: string};
};

function childEnvironment(home: string, modelUrl: string): Record<string, string> {
    // Inherit Windows launch prerequisites. Give each CLI its own configuration and dummy credentials.
    const env: Record<string, string> = {};
    for (const name of ["PATH", "SystemRoot", "WINDIR", "ComSpec", "PATHEXT", "ProgramFiles", "ProgramFiles(x86)", "ProgramData", "TEMP", "TMP", "CLAUDE_CODE_GIT_BASH_PATH"]) {
        if (process.env[name]) env[name] = process.env[name]!;
    }
    return Object.assign(env, {
        USERPROFILE: home, HOME: home, APPDATA: join(home, "roaming"), LOCALAPPDATA: join(home, "local"),
        CLAUDE_CONFIG_DIR: join(home, "claude"), CODEX_HOME: join(home, "codex"),
        ANTHROPIC_BASE_URL: modelUrl, ANTHROPIC_API_KEY: "crosscut-fixture",
        CROSSCUT_FAKE_KEY: "crosscut-fixture", CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC: "1",
        DISABLE_AUTOUPDATER: "1", DISABLE_TELEMETRY: "1",
        HTTP_PROXY: modelUrl, HTTPS_PROXY: modelUrl, ALL_PROXY: modelUrl, NO_PROXY: "127.0.0.1,localhost,::1",
    });
}

export async function runSession(options: Options): Promise<string> {
    const {provider, model, script, server, serverName} = options;
    if (new URL(model.url).hostname !== "127.0.0.1") throw new Error("The fixture requires a loopback model");
    if (!/^[a-zA-Z0-9_]+$/.test(serverName)) throw new Error("Invalid fixture MCP server name");
    const override = provider === "claude" ? process.env.CROSSCUT_CLAUDE_EXE : process.env.CROSSCUT_CODEX_EXE;
    const executable = Bun.which(override ?? `${provider}.exe`);
    if (!executable) throw new Error(`Cannot find ${provider}.exe for the explicitly requested CLI test`);

    const home = await mkdtemp(join(tmpdir(), `crosscut-${provider}-`));
    try {
        const env = childEnvironment(home, model.url);
        const cwd = options.cwd ?? join(home, "workspace");
        for (const dir of [env.CLAUDE_CONFIG_DIR, env.CODEX_HOME, env.APPDATA, env.LOCALAPPDATA]) {
            await mkdir(dir, {recursive: true});
        }
        if (!options.cwd) await mkdir(cwd);
        const plugin = options.plugin;
        Object.assign(env, plugin?.env);
        if (plugin) env.LOCALAPPDATA = plugin.localAppData;
        const prompt = `Run the local test scenario fake-script:${script}`;
        const finalFile = join(home, "final.txt");
        let args: string[];
        if (provider === "claude") {
            const config = join(home, "mcp.json");
            await writeFile(config, JSON.stringify({mcpServers: server ? {[serverName]: server} : {}}));
            // `--bare` runs no hooks, a plugin's included; the private configuration directory
            // already keeps the user's own out.
            args = ["--print", ...(plugin ? [] : ["--bare"]), "--model", "sonnet", "--no-session-persistence",
                ...(server ? ["--strict-mcp-config", "--mcp-config", config] : []), "--permission-mode", "dontAsk", "--allowedTools", ...options.tools.map(name => `mcp__${serverName}__${name}`),
                ...(plugin?.builtIns ?? []), ...(plugin ? ["--plugin-dir", join(plugin.marketplace, "claude-plugin")] : []),
                "--tools", plugin?.builtIns.join(",") ?? "", "--", prompt];
        } else {
            if (!server && !plugin) throw new Error("The Codex fixture needs a server or a plugin");
            // A plugin's server takes its tools' approval from the plugin's own table.
            const table = plugin ? `plugins."crosscut@crosscut".mcp_servers.${serverName}` : `mcp_servers.${serverName}`;
            const config = [
                'approval_policy = "never"', 'web_search = "disabled"',
                '[analytics]', 'enabled = false', '[features]', `plugins = ${plugin !== undefined}`,
                `[${table}]`,
                ...(server ? [`command = ${JSON.stringify(server.command)}`, `args = ${JSON.stringify(server.args)}`] : []),
                `enabled_tools = ${JSON.stringify(options.tools)}`,
                // Codex runs a turn's calls to this server side by side only when told it may.
                ...(server ? ["supports_parallel_tool_calls = true"] : []),
                ...(server?.env ? [`env = {${Object.entries(server.env).map(([key, value]) => `${key} = ${JSON.stringify(value)}`).join(", ")}}`] : []),
                ...options.tools.flatMap(name => [`[${table}.tools.${JSON.stringify(name)}]`, 'approval_mode = "approve"']), '',
            ];
            await writeFile(join(env.CODEX_HOME, "config.toml"), config.join("\n"));
            if (plugin) {
                // As the README installs it.
                for (const install of [["marketplace", "add", plugin.marketplace], ["add", "crosscut@crosscut"]]) {
                    const done = Bun.spawnSync([executable, "plugin", ...install], {cwd, env, stderr: "pipe"});
                    if (done.exitCode !== 0) throw new Error(`codex plugin ${install.join(" ")}: ${done.stderr.toString()}`);
                }
            }
            const modelProvider = `{name="Crosscut fixture", base_url=${JSON.stringify(model.url + "/v1")}, wire_api="responses", env_key="CROSSCUT_FAKE_KEY", stream_max_retries=0, request_max_retries=0}`;
            args = ["exec", "-c", 'model_provider="crosscut_fixture"', "-c", `model_providers.crosscut_fixture=${modelProvider}`,
                "--model", "crosscut-fixture", "--skip-git-repo-check", "--ephemeral", "--sandbox", "read-only",
                // No one can review the plugin's hook here, and Codex skips one not trusted.
                ...(plugin ? ["--dangerously-bypass-hook-trust"] : []),
                "--color", "never", "--output-last-message", finalFile, prompt];
        }
        const proc = Bun.spawn([executable, ...args], {cwd, env, stdin: "ignore", stdout: "pipe", stderr: "pipe"});
        const timer = setTimeout(() => {
            if (proc.exitCode === null) {
                // On Windows the CLI can also own an MCP subprocess holding the test files open.
                Bun.spawnSync(["taskkill.exe", "/PID", String(proc.pid), "/T", "/F"], {stdout: "ignore", stderr: "ignore"});
                proc.kill();
            }
        }, 45_000);
        try {
            const [code, stdout, stderr] = await Promise.all([
                proc.exited, new Response(proc.stdout).text(), new Response(proc.stderr).text(),
            ]);
            if (code !== 0) throw new Error(`${provider} exited ${code}: ${stderr.slice(-1600)} ${stdout.slice(-400)}`);
            return (provider === "codex" ? await readFile(finalFile, "utf8") : stdout).trim();
        } finally {
            clearTimeout(timer);
        }
    } finally {
        await rm(home, {recursive: true, force: true, maxRetries: 6, retryDelay: 150});
    }
}
