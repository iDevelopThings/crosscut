// Streaming encoders adapted from agent-coordinator-electrobun/scripts/fake-model/server.ts.
type ToolCall = {name: string; namespace?: string; input: Record<string, unknown>};
/**
 * `calls` is a Claude batch and `codexCalls` its Codex counterpart: tool calls of one turn.
 * `before` runs when the model is asked for the step, before it answers, as a change the
 * user makes while the model thinks; a retried request runs it again. It receives the request,
 * so a step can fill its call's arguments from an earlier result, as a model would.
 */
export type Step = {text?: string; call?: ToolCall; codex?: ToolCall; calls?: ToolCall[]; codexCalls?: ToolCall[];
    before?: (call: ModelCall) => void | Promise<void>};
export type Provider = "claude" | "codex";
type Item = {role?: string; type?: string; content?: unknown; [key: string]: unknown};
export type ModelCall = {provider: Provider; script?: string; turn: number; history: Item[]};

function conversation(provider: Provider, history: Item[]) {
    let script: string | undefined;
    for (const item of history) {
        if (item.role === "user") {
            // Claude also sends tool results in user messages. Their contents are fixture data.
            const text = Array.isArray(item.content)
                ? item.content.filter(block => block?.type === "text" || block?.type === "input_text").map(block => block.text).join("\n")
                : item.content;
            const marker = typeof text === "string" && /fake-script:([\w-]+)/.exec(text);
            if (marker) script = marker[1];
        }
    }

    let turn = 0;
    let previousWasModel = false;
    for (const item of history) {
        const fromModel = item.role === "assistant" || item.type === "function_call" || item.type === "reasoning";
        // Responses can encode text and calls from the same turn as adjacent items.
        if (fromModel && (provider === "claude" || !previousWasModel)) turn++;
        previousWasModel = fromModel;
    }
    return {provider, script, turn, history};
}

export function startFakeModel(scripts: Readonly<Record<string, readonly Step[]>>) {
    const calls: ModelCall[] = [];
    const errors: string[] = [];
    const server = Bun.serve({
        hostname: "127.0.0.1",
        port: 0,
        async fetch(request) {
            const path = new URL(request.url).pathname;
            if (request.method !== "POST" || !["/v1/messages", "/v1/responses"].includes(path)) {
                return new Response("Unknown fixture route", {status: 404});
            }
            try {
                const provider = path === "/v1/messages" ? "claude" : "codex";
                const body = await request.json();
                const history = provider === "claude" ? body.messages : body.input;
                const call = conversation(provider, history);
                calls.push(call);
                // Unmarked side requests (for example, titles) never advance a scenario.
                let step: Step = {text: "ok"};
                if (call.script) {
                    const steps = Object.hasOwn(scripts, call.script) ? scripts[call.script] : undefined;
                    const selected = steps?.[call.turn];
                    if (!selected) throw new Error(`No scripted turn ${call.turn} for ${call.script}`);
                    step = selected;
                    await step.before?.(call);
                }
                return provider === "claude" ? claudeReply(step, body.model) : codexReply(step, body.model);
            } catch (error) {
                errors.push(String(error));
                return Response.json({error: {message: String(error)}}, {status: 400});
            }
        },
    });
    return {url: server.url.origin, calls, errors, stop: () => server.stop(true)};
}

type StreamEvent = {type: string; [key: string]: unknown};

/** Anthropic Messages streams each content block before the final stop reason. */
function claudeReply(step: Step, model: string): Response {
    const calls = step.calls ?? (step.call ? [step.call] : []);
    const usage = {input_tokens: 10, output_tokens: 5, cache_read_input_tokens: 0, cache_creation_input_tokens: 0};
    const message = {
        id: `msg_${crypto.randomUUID()}`, type: "message", role: "assistant", model,
        content: [], stop_reason: null, stop_sequence: null, usage,
    };
    const events: StreamEvent[] = [{type: "message_start", message}];
    const blocks = [];
    if (step.text) {
        blocks.push({start: {type: "text", text: ""}, delta: {type: "text_delta", text: step.text}});
    }
    for (const tool of calls) {
        blocks.push({
            start: {type: "tool_use", id: `toolu_${crypto.randomUUID()}`, name: tool.name, input: {}},
            delta: {type: "input_json_delta", partial_json: JSON.stringify(tool.input)},
        });
    }
    for (const [index, block] of blocks.entries()) {
        events.push(
            {type: "content_block_start", index, content_block: block.start},
            {type: "content_block_delta", index, delta: block.delta},
            {type: "content_block_stop", index},
        );
    }
    events.push(
        {type: "message_delta", delta: {stop_reason: calls.length ? "tool_use" : "end_turn", stop_sequence: null}, usage: {output_tokens: 5}},
        {type: "message_stop"},
    );
    return sse(events);
}

/** Responses represents assistant text and namespaced tool calls as distinct output items. */
function codexReply(step: Step, model: string): Response {
    const single = step.codex ?? step.call;
    const calls = step.codexCalls ?? (single ? [single] : []);
    if (step.calls && !step.codexCalls) throw new Error("A Claude tool batch requires an explicit Codex batch");
    const items = [];
    if (step.text) {
        items.push({
            type: "message", id: `msg_${crypto.randomUUID()}`, role: "assistant", status: "completed",
            content: [{type: "output_text", text: step.text, annotations: []}],
        });
    }
    for (const call of calls) {
        items.push({
            type: "function_call", id: `fc_${crypto.randomUUID()}`, call_id: `call_${crypto.randomUUID()}`,
            namespace: call.namespace, name: call.name, arguments: JSON.stringify(call.input), status: "completed",
        });
    }
    const response = {id: `resp_${crypto.randomUUID()}`, object: "response", model};
    const events: StreamEvent[] = [
        {type: "response.created", response: {...response, status: "in_progress", output: []}},
    ];
    for (const [index, item] of items.entries()) {
        events.push(
            {type: "response.output_item.added", output_index: index, item: {...item, status: "in_progress"}},
            {type: "response.output_item.done", output_index: index, item},
        );
    }
    const usage = {
        input_tokens: 10, input_tokens_details: {cached_tokens: 0},
        output_tokens: 5, output_tokens_details: {reasoning_tokens: 0}, total_tokens: 15,
    };
    events.push({type: "response.completed", response: {...response, status: "completed", output: items, usage}});
    return sse(events);
}

function sse(events: StreamEvent[]): Response {
    const body = events.map(event => `event: ${event.type}\ndata: ${JSON.stringify(event)}\n\n`).join("");
    return new Response(body, {headers: {"content-type": "text/event-stream"}});
}
