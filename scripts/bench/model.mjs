// A model that follows a script and speaks the three model APIs of the runtime.
//
// It answers at once with prepared tool calls. The time from the end of an answer to
// the arrival of the next request is therefore the time of the runtime and the command.
import http from "node:http";
import { once } from "node:events";

const PATHS = {
  "/v1/responses": "openai:responses",
  "/v1/chat/completions": "openai:completions",
  "/v1/messages": "anthropic:messages",
};

/** Starts the model on a free port. `play` runs one script at a time. */
export async function startModel() {
  let script;
  let lastId = 0;
  const server = http.createServer(async (request, response) => {
    const chunks = [];
    for await (const chunk of request) chunks.push(chunk);
    const arrivedAt = performance.now();
    const api = request.method === "POST" ? PATHS[new URL(request.url, "http://model").pathname] : undefined;
    if (!api || !script) {
      response.writeHead(404, { "content-type": "application/json" }).end("{}");
      return;
    }
    const { steps, answers, resolve, reject } = script;
    try {
      const body = JSON.parse(Buffer.concat(chunks).toString());
      const last = answers.at(-1);
      if (last) last.time = arrivedAt - last.endedAt;
      const results = last ? toolResults(api, body, last.ids) : [];
      if (last) await steps[answers.length - 1].check(results);
      const calls = await steps[answers.length]?.calls(results) ?? [];
      const ids = calls.map(() => `call_${++lastId}`);
      const events = answerEvents(api, body.model, calls.map(([name, input], index) => ({ id: ids[index], name, input })));
      response.writeHead(200, { "content-type": "text/event-stream" });
      response.end(events.map(serverSentEvent).join(""));
      answers.push({ ids, endedAt: performance.now() });
      if (!calls.length) {
        script = undefined;
        resolve(answers.slice(0, -1).map(({ time }) => time));
      }
    } catch (error) {
      script = undefined;
      response.writeHead(400, { "content-type": "application/json" }).end("{}");
      reject(error);
    }
  });
  server.listen(0, "127.0.0.1");
  await once(server, "listening");
  return {
    url: `http://127.0.0.1:${server.address().port}/v1`,
    /**
     * Answers the next requests with the tool calls of `steps`, and then with a text.
     * In each step, `calls(results)` gets the texts that the step before it returned and
     * gives `[name, input]` pairs. `check(results)` throws if the step's own are wrong.
     * Both may be asynchronous: nobody measures how long they take.
     * Resolves to the milliseconds between each answer and the request after it.
     */
    play: (steps) => new Promise((resolve, reject) => { script = { steps, answers: [], resolve, reject }; }),
    close: () => { server.close(); server.closeAllConnections(); },
  };
}

/** The texts that a request carries as the results of the calls `ids`. */
export function toolResults(api, body, ids) {
  const results = new Map();
  if (api === "openai:responses") {
    for (const item of body.input) {
      if (item.type === "function_call_output") results.set(item.call_id, plainText(item.output));
    }
  } else if (api === "openai:completions") {
    for (const message of body.messages) {
      if (message.role === "tool") results.set(message.tool_call_id, plainText(message.content));
    }
  } else {
    for (const block of body.messages.flatMap(({ content }) => Array.isArray(content) ? content : [])) {
      if (block.type === "tool_result") results.set(block.tool_use_id, plainText(block.content));
    }
  }
  return ids.map((id) => {
    if (!results.has(id)) throw new Error(`The runtime asked the model again without the result of ${id}.`);
    return results.get(id);
  });
}

function plainText(content) {
  return Array.isArray(content) ? content.map(({ text }) => text ?? "").join("") : content ?? "";
}

/** One streamed answer: the tool calls, or a short text if there are none. */
export function answerEvents(api, model, calls) {
  if (api === "openai:responses") {
    const output = calls.length
      ? calls.map(({ id, name, input }) => ({ type: "function_call", id: `fc_${id}`, call_id: id, name, arguments: JSON.stringify(input), status: "completed" }))
      : [{ type: "message", id: "msg_last", role: "assistant", status: "completed", content: [{ type: "output_text", text: "done", annotations: [] }] }];
    const usage = { input_tokens: 1, output_tokens: 1, total_tokens: 2 };
    return [{ type: "response.completed", response: { id: "resp_bench", object: "response", status: "completed", model, output, usage } }];
  }
  if (api === "openai:completions") {
    const chunk = (fields) => ({ id: "chatcmpl_bench", object: "chat.completion.chunk", created: 1, model, choices: [], ...fields });
    const delta = calls.length
      ? { role: "assistant", tool_calls: calls.map(({ id, name, input }, index) => ({ index, id, type: "function", function: { name, arguments: JSON.stringify(input) } })) }
      : { role: "assistant", content: "done" };
    return [
      chunk({ choices: [{ index: 0, delta, finish_reason: null }] }),
      chunk({ choices: [{ index: 0, delta: {}, finish_reason: calls.length ? "tool_calls" : "stop" }] }),
      chunk({ usage: { prompt_tokens: 1, completion_tokens: 1, total_tokens: 2 } }),
      "[DONE]",
    ];
  }
  const blocks = calls.length
    ? calls.map(({ id, name, input }) => [{ type: "tool_use", id, name, input: {} }, { type: "input_json_delta", partial_json: JSON.stringify(input) }])
    : [[{ type: "text", text: "" }, { type: "text_delta", text: "done" }]];
  return [
    { type: "message_start", message: { id: "msg_bench", type: "message", role: "assistant", model, content: [], stop_reason: null, stop_sequence: null, usage: { input_tokens: 1, output_tokens: 1 } } },
    ...blocks.flatMap(([content_block, delta], index) => [
      { type: "content_block_start", index, content_block },
      { type: "content_block_delta", index, delta },
      { type: "content_block_stop", index },
    ]),
    { type: "message_delta", delta: { stop_reason: calls.length ? "tool_use" : "end_turn", stop_sequence: null }, usage: { output_tokens: 1 } },
    { type: "message_stop" },
  ];
}

function serverSentEvent(data) {
  if (typeof data === "string") return `data: ${data}\n\n`;
  return `${data.type ? `event: ${data.type}\n` : ""}data: ${JSON.stringify(data)}\n\n`;
}
