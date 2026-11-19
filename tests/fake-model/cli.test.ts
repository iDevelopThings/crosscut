import {expect, test} from "bun:test";
import {join} from "node:path";
import {runSession} from "./session";
import {startFakeModel, type ModelCall, type Provider} from "./server";
import probe from "./scenarios/probe.json";

function toolResult(call: ModelCall): string {
    if (call.provider === "claude") {
        const blocks = call.history.flatMap(message => Array.isArray(message.content) ? message.content : []);
        const tool = blocks.find(block => block.type === "tool_use" && block.name === "mcp__crosscut_probe__identify");
        const result = blocks.find(block => block.type === "tool_result" && block.tool_use_id === tool?.id);
        if (!tool || !result || result.is_error) throw new Error("Claude did not return a successful fixture tool result");
        expect(tool.input).toEqual({workspace_id: "fixture-workspace"});
        return JSON.stringify(result.content);
    }
    const tool = call.history.find(item => item.type === "function_call" && item.namespace === "mcp__crosscut_probe" && item.name === "identify");
    const result = call.history.find(item => item.type === "function_call_output" && item.call_id === tool?.call_id);
    if (!tool || !result) throw new Error("Codex did not return the fixture tool result");
    expect(JSON.parse(String(tool.arguments))).toEqual({workspace_id: "fixture-workspace"});
    return JSON.stringify(result.output);
}

for (const provider of ["claude", "codex"] as const satisfies readonly Provider[]) {
    test(`${provider} CLI returns the stdio MCP receipt to the scripted model`, async () => {
        const model = startFakeModel({probe});
        const receipt = `fixture-receipt-${crypto.randomUUID()}`;
        try {
            const final = await runSession({
                provider, model, script: "probe", serverName: "crosscut_probe", tools: ["identify"],
                server: {command: process.execPath, args: [join(import.meta.dir, "probe-mcp.ts"), receipt]},
            });
            expect(model.errors).toEqual([]);
            const calls = model.calls.filter(call => call.provider === provider && call.script === "probe");
            expect(calls.map(call => call.turn)).toEqual([0, 1]);
            expect(toolResult(calls[1])).toContain(receipt);
            expect(final).toBe("Crosscut fixture complete.");
        } finally {
            await model.stop();
        }
    }, 60_000);
}
