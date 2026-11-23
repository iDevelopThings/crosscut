// A transparent recorder in front of an MCP stdio server: `bun record-mcp.ts <log> <command>
// [args...]`. It forwards every byte unchanged both ways and appends one JSON line per message
// to the log, with when it passed, its direction, its JSON-RPC ID and, for a tool call, the
// tool's name and arguments, after a `start` line for the launch. Not a double: the server it starts answers every request. It
// lets a test see whether a client had two requests in flight on one connection.
import {appendFileSync} from "node:fs";

const [log, command, ...args] = process.argv.slice(2);
if (!log || !command) throw new Error("usage: record-mcp.ts <log> <command> [args...]");

const server = Bun.spawn([command, ...args], {stdin: "pipe", stdout: "pipe", stderr: "inherit", env: process.env});
// One line per launch, so a test can tell a client that restarted its server.
appendFileSync(log, JSON.stringify({at: performance.now(), direction: "start", pid: server.pid}) + "\n");

function record(direction: "request" | "response", line: string) {
    let message: Record<string, any>;
    try {
        message = JSON.parse(line);
    } catch {
        return;
    }
    const entry = {
        at: performance.now(), direction, id: message.id ?? null, method: message.method ?? null,
        tool: message.method === "tools/call" ? message.params?.name ?? null : null,
        arguments: message.method === "tools/call" ? message.params?.arguments ?? null : null,
    };
    appendFileSync(log, JSON.stringify(entry) + "\n");
}

/** Copies `from` to `write`, recording each complete line, until `from` ends. */
async function pump(from: ReadableStream<Uint8Array>, direction: "request" | "response",
                    write: (chunk: Uint8Array) => void | Promise<void>) {
    const decoder = new TextDecoder();
    let pending = "";
    for await (const chunk of from) {
        // Record before forwarding, so a request is logged before its response can exist.
        pending += decoder.decode(chunk, {stream: true});
        const lines = pending.split("\n");
        pending = lines.pop()!;
        for (const line of lines) record(direction, line);
        await write(chunk);
    }
}

const requests = pump(Bun.stdin.stream(), "request", chunk => {
    server.stdin.write(chunk);
    server.stdin.flush();
}).then(() => server.stdin.end());
const responses = pump(server.stdout, "response", chunk => {
    process.stdout.write(chunk);
});
await Promise.all([requests, responses]);
process.exit(await server.exited);
