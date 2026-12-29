import assert from "node:assert/strict";
import test from "node:test";
import { answerEvents, startModel, toolResults } from "./model.mjs";

const APIS = {
  "openai:responses": {
    path: "/responses",
    request: (id, output) => ({ input: [{ role: "user", content: "Go." }, { type: "function_call_output", call_id: id, output }] }),
  },
  "openai:completions": {
    path: "/chat/completions",
    request: (id, content) => ({ messages: [{ role: "user", content: "Go." }, { role: "tool", tool_call_id: id, content }] }),
  },
  "anthropic:messages": {
    path: "/messages",
    request: (tool_use_id, content) => ({ messages: [{ role: "user", content: "Go." }, { role: "user", content: [{ type: "tool_result", tool_use_id, content }] }] }),
  },
};

for (const [api, { path, request }] of Object.entries(APIS)) {
  test(`${api}: the script gets the results of its calls, and the times between them`, async (t) => {
    const model = await startModel();
    t.after(model.close);
    const seen = [];
    const step = (text) => ({ calls: () => [["tool", { text }]], check: ([result]) => seen.push(result) });
    const times = model.play([step("one"), { ...step("two"), calls: ([result]) => [["tool", { text: `after ${result}` }]] }]);

    const ask = async (body) => {
      const response = await fetch(`${model.url}${path}`, { method: "POST", body: JSON.stringify({ model: "m", ...body }) });
      return await response.text();
    };
    const id = (answer) => /call_\d+/.exec(answer)[0];
    const first = await ask({ ...request("none", ""), input: [], messages: [] });
    assert.match(first, /one/);
    const second = await ask(request(id(first), "result 1"));
    assert.match(second, /after result 1/);
    await new Promise((resolve) => setTimeout(resolve, 30));
    assert.match(await ask(request(id(second), [{ type: "text", text: "result 2" }])), /done/);

    assert.deepEqual(seen, ["result 1", "result 2"]);
    const [short, long] = await times;
    assert.ok(short > 0 && long >= 25, `${short} and ${long} ms`);
  });
}

test("a wrong result ends the script with the reason", async (t) => {
  const model = await startModel();
  t.after(model.close);
  const times = model.play([{ calls: () => [["tool", {}]], check: () => { throw new Error("wrong result"); } }]);
  const failure = assert.rejects(times, /wrong result/);
  const ask = (body) => fetch(`${model.url}/responses`, { method: "POST", body: JSON.stringify(body) });
  const id = /call_\d+/.exec(await (await ask({ input: [] })).text())[0];
  assert.equal((await ask({ input: [{ type: "function_call_output", call_id: id, output: "" }] })).status, 400);
  await failure;
});

test("a request without the result of a call is an error", () => {
  assert.throws(() => toolResults("openai:responses", { input: [] }, ["call_1"]), /without the result of call_1/);
});

test("several calls are part of one answer", () => {
  const calls = [{ id: "a", name: "tool", input: { n: 1 } }, { id: "b", name: "tool", input: { n: 2 } }];
  assert.equal(answerEvents("openai:responses", "m", calls)[0].response.output.length, 2);
  assert.equal(answerEvents("openai:completions", "m", calls)[0].choices[0].delta.tool_calls.length, 2);
  assert.equal(answerEvents("anthropic:messages", "m", calls).filter(({ type }) => type === "content_block_start").length, 2);
});
