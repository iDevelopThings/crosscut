import {expect, test} from "bun:test";
import {startFakeModel} from "./server";

test("concurrent providers and retries select their own scripted turns from history", async () => {
    const model = startFakeModel({alpha: [{text: "alpha one"}, {text: "alpha two"}], beta: [{text: "beta one"}]});
    const post = (route: string, body: object) => fetch(model.url + route, {method: "POST", body: JSON.stringify(body)});
    const alpha = {role: "user", content: "fake-script:alpha"};
    try {
        const [first, other, retry] = await Promise.all([
            post("/v1/messages", {messages: [alpha]}),
            post("/v1/responses", {input: [{type: "message", role: "user", content: [{type: "input_text", text: "fake-script:beta"}]}]}),
            post("/v1/messages", {messages: [alpha]}),
        ]);
        expect(await first.text()).toContain("alpha one");
        expect(await other.text()).toContain("beta one");
        expect(await retry.text()).toContain("alpha one");
        const history = [
            alpha, {role: "assistant", content: [{type: "tool_use", id: "a", name: "read"}]},
            {role: "user", content: [{type: "tool_result", tool_use_id: "a", content: "file contains fake-script:beta"}]},
        ];
        const next = await post("/v1/messages", {messages: history});
        expect(await next.text()).toContain("alpha two");
        expect(model.errors).toEqual([]);
        const exhausted = await post("/v1/messages", {messages: [...history, {role: "assistant", content: "done"}]});
        expect(exhausted.status).toBe(400);
        expect(model.errors[0]).toContain("No scripted turn 2 for alpha");
    } finally {
        await model.stop();
    }
});
