import { LightspeedClient, type SessionEventKindView } from "@lightspeed-ai/sdk";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { ChatSession } from "../src/chat/session.js";
import { chatSettings, type ChatSettings } from "../src/chat/settings.js";
import { runChatApp, type ChatAppResult } from "../src/chat/ui/app.js";
import { ChatRuntime } from "./chat-runtime.js";
import { TestTerminal } from "./chat-terminal.js";

// On a computer that runs other checks at the same time, an answer can take seconds.
vi.setConfig({ testTimeout: 60_000 });
const eventually = <T>(assertion: () => T | Promise<T>) => vi.waitFor(assertion, { timeout: 10_000 });

let runtime: ChatRuntime, client: LightspeedClient, terminal: TestTerminal, left: Promise<ChatAppResult> | undefined;

beforeEach(async () => {
  runtime = new ChatRuntime();
  client = new LightspeedClient({ endpoint: await runtime.start(), universe: "development" });
});
afterEach(async () => {
  if (left) { terminal.press("escape"); for (let i = 0; i < 3; i++) terminal.press("ctrl+c"); }
  left = undefined;
  await runtime.stop();
});

async function chat(options: { id?: string; columns?: number; rows?: number; details?: boolean; stats?: boolean; before?: string[] } = {}): Promise<string> {
  terminal = new TestTerminal(options.columns ?? 80, options.rows ?? 24);
  for (const line of options.before ?? []) terminal.write(`${line}\r\n`);
  const open = (id?: string, keep?: ChatSettings) => ChatSession.open(client, { settings: keep ?? chatSettings({}, {}), ...(id ? { sessionId: id } : {}) });
  const session = await open(options.id ?? "chat");
  left = runChatApp({ session, openSession: open, place: [["Universe", "development"], ["Server", "http://test"]], footer: "test / development", details: options.details ?? false, stats: options.stats ?? false, terminal });
  await shows("/help for commands");
  await eventually(() => expect(runtime.session(session.id).streams.size).toBe(1));
  return session.id;
}
const shows = (text: string | RegExp) => eventually(async () => { const seen = await terminal.text(); if (typeof text === "string") expect(seen).toContain(text); else expect(seen).toMatch(text); });
const gone = (text: string) => eventually(async () => expect(await terminal.screen()).not.toContain(text));
const say = (text: string) => { terminal.type(text); terminal.press("enter"); };
const called = (operation: string) => runtime.calls.filter(call => call.operation === operation).map(call => call.params);
const times = (text: string, part: string) => text.split(part).length - 1;

describe("a conversation", () => {
  it("shows the message at once, the answer as it is written, and each of them once", async () => {
    const id = await chat();
    runtime.onRun = ({ runId, text }) => {
      runtime.begin(id, runId, text);
      runtime.draft(id, runId, "Paris is");
    };
    say("What is the capital of France?");
    await shows("› What is the capital of France?");
    await shows("• Paris is");
    await shows("Ctrl+C to stop");
    runtime.say(id, "run_1", "Paris is the **capital**.", "draft_1");
    runtime.end(id, "run_1");
    await shows("• Paris is the capital.");
    await gone("Ctrl+C to stop");
    const text = await terminal.text();
    expect(times(text, "What is the capital of France?")).toBe(1);
    expect(times(text, "Paris is")).toBe(1);
    expect(called("session/runs/start")[0]).toMatchObject({ source: { items: [{ type: "text", text: "What is the capital of France?" }] } });
    expect(called("session/runs/start")[0]).not.toHaveProperty("config");
  });

  it("keeps a message that waits for the active run below the transcript until its turn", async () => {
    const id = await chat();
    runtime.onRun = ({ runId, text }) => { if (runId === "run_1") runtime.begin(id, runId, text); };
    say("first");
    await shows("Ctrl+C to stop");
    say("second");
    await shows("waits for the active run");
    await shows("1 waiting");
    runtime.say(id, "run_1", "done with the first");
    runtime.end(id, "run_1");
    runtime.begin(id, "run_2", "second");
    await gone("waits for the active run");
    expect(await terminal.screen()).toMatch(/done with the first[\s\S]*› second/);
    expect(times(await terminal.text(), "› second")).toBe(1);
  });

  it("prints a long answer exactly once and keeps what the terminal showed before", async () => {
    const id = await chat({ rows: 16, before: Array.from({ length: 30 }, (_, index) => `shell ${index};`) });
    runtime.onRun = ({ runId, text }) => runtime.begin(id, runId, text);
    say("write a lot");
    await shows("Ctrl+C to stop");
    const lines = Array.from({ length: 60 }, (_, index) => `line ${index} of the answer.`);
    for (let count = 3; count <= lines.length; count += 3) {
      runtime.draft(id, "run_1", lines.slice(0, count).join("\n\n"));
      await new Promise(resolve => setTimeout(resolve, 8));
    }
    await shows("line 59 of the answer.");
    runtime.say(id, "run_1", lines.join("\n\n"), "draft_1");
    runtime.end(id, "run_1");
    await gone("Ctrl+C to stop");
    const text = await terminal.text();
    for (const line of lines) expect(times(text, line), line).toBe(1);
    for (let index = 0; index < 30; index++) expect(times(text, `shell ${index};`)).toBe(1);
    expect(terminal.wipes).toBe(0);
  });

  it("does not disturb the scrollback when something far above changes, and catches up on the next redraw", async () => {
    const id = await chat({ rows: 14 });
    runtime.onRun = ({ runId, text }) => {
      runtime.begin(id, runId, text);
      runtime.emit(id, [{ type: "toolBatchStarted", runId, turnId: "turn_1", batchId: "batch_1", calls: [{ callId: "call_1", toolId: "t", toolName: "slow_tool", arguments: "{}" }] } as unknown as SessionEventKindView]);
      runtime.say(id, runId, Array.from({ length: 30 }, (_, index) => `later ${index}`).join("\n\n"));
    };
    say("go");
    await shows("later 29");
    runtime.emit(id, [{ type: "toolCallCompleted", runId: "run_1", batchId: "batch_1", callId: "call_1", status: "succeeded" } as unknown as SessionEventKindView]);
    runtime.say(id, "run_1", "after the tool");
    await shows("after the tool");
    expect(terminal.wipes).toBe(0);
    expect(await terminal.text()).toContain("• slow_tool");
    terminal.resize(70, 14);
    await shows("✓ slow_tool");
    expect((await terminal.text()).match(/later 7$/gm)).toHaveLength(1);
  });

  it("shows how a run failed and what tools did", async () => {
    const id = await chat({ stats: true });
    runtime.onRun = ({ runId, text }) => {
      runtime.begin(id, runId, text);
      runtime.emit(id, [
        { type: "toolBatchStarted", runId, turnId: "turn_1", batchId: "batch_1", calls: [{ callId: "call_1", toolId: "x", toolName: "read_file", arguments: "{}", display: { group: "explore", verb: "Read", target: "src/main.rs" } }] },
        { type: "toolCallStarted", runId, batchId: "batch_1", callId: "call_1" },
      ] as unknown as SessionEventKindView[]);
    };
    say("look");
    await shows("• Read src/main.rs");
    runtime.emit(id, [{ type: "toolCallCompleted", runId: "run_1", batchId: "batch_1", callId: "call_1", status: "succeeded" } as unknown as SessionEventKindView]);
    await shows("✓ Read src/main.rs");
    runtime.end(id, "run_1", { type: "runFailed", kind: "requestRejected", message: "context too long" });
    await shows("✗ The request was rejected: context too long");
  });

  it("shows what the runtime told the agent about its commands, but not as a message of the person", async () => {
    const id = await chat();
    runtime.onRun = ({ runId, text }) => {
      runtime.begin(id, runId, text);
      runtime.say(id, runId, "The server is running.");
      runtime.end(id, runId);
      runtime.note(id, "[Stopped because the run that started it ended: promise_1 `npm run dev`]");
    };
    say("start the server");
    await shows("∙ Note to the agent: Stopped because the run that started it ended:");
    expect(times(await terminal.text(), "› ")).toBe(1);
  });

  it("strips terminal control sequences from what the agent writes", async () => {
    const id = await chat();
    runtime.onRun = ({ runId, text }) => { runtime.begin(id, runId, text); runtime.say(id, runId, "safe\x1b[2J\x1b]0;owned\x07 text\x9b3J"); runtime.end(id, runId); };
    terminal.written = "";
    say("hi");
    await shows("safe text");
    expect(terminal.written).not.toContain("owned");
    expect(terminal.written).not.toContain("\x1b[2J");
    expect(terminal.written).not.toContain("\x9b");
  });
});

describe("control", () => {
  it("stops the active run with Ctrl+C, then clears the text, then leaves", async () => {
    const id = await chat();
    runtime.onRun = ({ runId, text }) => runtime.begin(id, runId, text);
    say("long work");
    await shows("Ctrl+C to stop");
    terminal.press("ctrl+c");
    await shows("stopping");
    expect(called("session/runs/cancel")).toEqual([expect.objectContaining({ runId: "run_1" })]);
    runtime.end(id, "run_1", { type: "runCancelled" });
    await shows("Interrupted");
    terminal.type("draft text");
    await shows("draft text");
    terminal.press("ctrl+c");
    await gone("draft text");
    terminal.press("ctrl+c");
    expect(await left!).toMatchObject({ session: { id }, exitCode: 0 });
    left = undefined;
  });

  it("steers the active run and refuses to without one", async () => {
    const id = await chat();
    say("/steer faster");
    await shows("No run is active");
    runtime.onRun = ({ runId, text }) => runtime.begin(id, runId, text);
    say("work");
    await shows("Ctrl+C to stop");
    say("/steer faster please");
    await shows("sent while the run was active");
    await eventually(() => expect(called("session/runs/steer")).toEqual([expect.objectContaining({ runId: "run_1", items: [{ type: "text", text: "faster please" }] })]));
  });

  it("keeps an unfinished answer after an interruption, and says that a steering message came too late", async () => {
    const id = await chat({ rows: 16, before: ["shell line"] });
    runtime.onRun = ({ runId, text }) => runtime.begin(id, runId, text);
    say("write a lot");
    await shows("Ctrl+C to stop");
    const lines = Array.from({ length: 40 }, (_, index) => `fact ${index}.`);
    runtime.emit(id, [], [{ type: "put", item: { kind: "reasoning", generation: "g", itemId: "draft_0", runId: "run_1", turnId: "turn_1", text: "weighing the facts" } }]);
    await shows("weighing the facts");
    runtime.draft(id, "run_1", lines.slice(0, 20).join("\n\n"));
    await shows("fact 19.");
    runtime.draft(id, "run_1", lines.join("\n\n"));
    await shows("fact 39.");
    await shows("writing");
    say("/steer stop at ten");
    await shows("sent while the run was active");
    // The draft ends a moment before the run does.
    runtime.emit(id, [], ["draft_0", "draft_1"].map(itemId => ({ type: "remove", generation: "g", itemId, runId: "run_1", turnId: "turn_1" })));
    runtime.end(id, "run_1", { type: "runCancelled" });
    await shows("Interrupted");
    await shows("not delivered: the run ended first");
    const text = await terminal.text();
    for (const line of [...lines, "shell line", "weighing the facts", "The answer above is unfinished"]) expect(times(text, line), line).toBe(1);
    expect(terminal.wipes).toBe(0);
    await gone("sending");
    say("next");
    await gone("not delivered");
  });

  it("drops an attempt that the model started over", async () => {
    const id = await chat();
    runtime.onRun = ({ runId, text }) => runtime.begin(id, runId, text);
    say("go");
    await shows("Ctrl+C to stop");
    runtime.draft(id, "run_1", "first attempt");
    await shows("first attempt");
    runtime.emit(id, [], [{ type: "remove", generation: "g", itemId: "draft_1", runId: "run_1", turnId: "turn_1" }, { type: "put", item: { kind: "assistant", generation: "h", itemId: "draft_2", runId: "run_1", turnId: "turn_1", text: "second attempt" } }]);
    await shows("second attempt");
    runtime.say(id, "run_1", "second attempt, complete");
    runtime.end(id, "run_1");
    await shows("second attempt, complete");
    await gone("first attempt");
  });

  it("completes and explains commands, and treats a path as a message", async () => {
    const id = await chat();
    terminal.type("/mo");
    await shows("Choose the model for the next runs");
    terminal.press("escape");
    terminal.press("ctrl+c");
    say("/nonsense");
    await shows("Unknown command /nonsense");
    say("/tmp/log is full");
    await eventually(() => expect(called("session/runs/start")).toHaveLength(1));
    say("/help");
    await shows("Commands and keys");
    terminal.type("new line");
    await shows("Shift+Enter, Alt+Enter");
    expect(id).toBe("chat");
  });

  it("chooses a model for the next run from those that fit the session", async () => {
    const model = (name: string, apiKind = "openai:responses") => ({ apiKind, providerId: "openai", model: name, displayName: name, capabilities: { reasoningEfforts: ["low", "high"] }, defaults: { reasoningEffort: "low" }, fetchedAtMs: 0, source: "provider" }) as never;
    runtime.models = { models: [model("gpt-test"), model("gpt-other"), model("gpt-chat", "openai:completions")], providers: [], apiKinds: [] };
    await chat();
    say("/model");
    await shows("Model · openai");
    const screen = await terminal.screen();
    expect(screen).toContain("gpt-test ✓");
    expect(screen).not.toContain("gpt-chat");
    terminal.type("other");
    await gone("gpt-test ✓");
    terminal.press("enter");
    await shows("The next run uses gpt-other.");
    say("/effort high");
    await shows("The next run uses effort high.");
    say("hello");
    await eventually(() => expect(called("session/runs/start")).toHaveLength(1));
    expect(called("session/runs/start")[0]).toMatchObject({ config: { model: { providerId: "openai", apiKind: "openai:responses", model: "gpt-other" }, options: { reasoningEffort: "high" } } });
  });

  it("switches sessions and shows only the opened one", async () => {
    runtime.create("other").displayName = "Release notes";
    runtime.emit("other", [{ type: "runStarted", runId: "run_9" } as SessionEventKindView]);
    runtime.say("other", "run_9", "from the other session");
    runtime.end("other", "run_9");
    const id = await chat();
    runtime.onRun = ({ runId, text }) => { runtime.begin(id, runId, text); runtime.end(id, runId); };
    say("only in the first");
    await shows("› only in the first");
    say("/sessions");
    await shows("Release notes");
    terminal.type("release");
    terminal.press("enter");
    await shows("from the other session");
    expect(await terminal.text()).not.toContain("only in the first");
    await eventually(() => { expect(runtime.session("chat").streams.size).toBe(0); expect(runtime.session("other").streams.size).toBe(1); });
  });

  it("reports a refused message and goes on", async () => {
    await chat();
    runtime.override = ({ operation }) => operation === "session/runs/start" ? { status: 400, body: { type: "about:blank", title: "x", status: 400, kind: "invalidRequest", detail: "no model configured" } } : undefined;
    say("hello");
    await shows("no model configured");
    runtime.override = () => undefined;
    say("again");
    await eventually(() => expect(called("session/runs/start")).toHaveLength(2));
  });
});

describe("requests from the agent", () => {
  const ask = (id: string, interaction: Record<string, unknown>) => runtime.emit(id, [{ type: "interactionRequested", runId: "run_1", interaction: { runId: "run_1", requestedAtMs: 0, blocking: true, ...interaction } } as unknown as SessionEventKindView]);
  const approval = { interactionId: "interaction_1", kind: "approval", subject: { kind: "mcpToolCall", toolName: "create_issue", serverLabel: "Jira", serverId: "jira", argumentsPreview: "{\"title\":\"Bug\"}", argumentsRef: "sha256:a" } };

  async function running(): Promise<string> {
    const id = await chat();
    runtime.onRun = ({ runId, text }) => runtime.begin(id, runId, text);
    say("go");
    await shows("Ctrl+C to stop");
    return id;
  }

  it("asks for approval and sends the choice", async () => {
    const id = await running();
    ask(id, approval);
    await shows("Approve create_issue on Jira?");
    await shows("waiting for you");
    terminal.press("enter");
    await shows("Approve this?");
    terminal.press("enter");
    await eventually(() => expect(called("session/interactions/respond")).toEqual([expect.objectContaining({ responses: [{ interactionId: "interaction_1", action: "accept" }] })]));
    await gone("Approve create_issue on Jira?");
  });

  it("rejects with a note, without naming the only open request", async () => {
    const id = await running();
    ask(id, approval);
    await shows("Approve create_issue on Jira?");
    say("/reject wrong project");
    await eventually(() => expect(called("session/interactions/respond")[0]).toMatchObject({ responses: [{ interactionId: "interaction_1", action: "decline", note: "wrong project" }] }));
  });

  it("answers a question from its options or in one's own words", async () => {
    const id = await running();
    const question = { interactionId: "interaction_2", kind: "input", blocking: false, subject: { kind: "question", message: "Which region?" }, fields: [{ id: "region", input: { type: "choice", allowOther: true, options: [{ value: "eu", label: "Europe" }, { value: "us", label: "America" }] } }] };
    ask(id, question);
    await shows("? Which region?");
    terminal.press("enter");
    await shows("Something else");
    terminal.press("down");
    terminal.press("enter");
    await eventually(() => expect(called("session/interactions/respond")[0]).toMatchObject({ responses: [{ action: "accept", values: { region: "us" } }] }));
    await shows("America");
    ask(id, { ...question, interactionId: "interaction_3" });
    await shows("Press Enter to respond");
    terminal.press("enter");
    await shows("Something else");
    terminal.type("something");
    terminal.press("enter");
    await shows("Type the answer and press Enter");
    say("Antarctica");
    await eventually(() => expect(called("session/interactions/respond")[1]).toMatchObject({ responses: [{ values: { region: "Antarctica" } }] }));
    expect(called("session/runs/start")).toHaveLength(1);
  });
});

it("shows the name that the agent gives the session", async () => {
  const id = await chat();
  runtime.onRun = ({ runId, text }) => { runtime.begin(id, runId, text); runtime.session(id).displayName = "River facts"; runtime.end(id, runId); };
  say("rivers");
  await shows("test / development · River facts · gpt-test");
});

it("shows earlier messages when it opens an existing session", async () => {
  runtime.create("old");
  runtime.begin("old", "run_1", "an old question");
  runtime.say("old", "run_1", "an old answer");
  runtime.end("old", "run_1");
  await chat({ id: "old" });
  const text = await terminal.text();
  expect(text).toMatch(/› an old question[\s\S]*• an old answer/);
  expect(called("session/start")).toHaveLength(0);
});

it("keeps the interface usable in a small window", async () => {
  const id = await chat({ columns: 24, rows: 10 });
  runtime.onRun = ({ runId, text }) => { runtime.begin(id, runId, text); runtime.say(id, runId, "| a | b |\n|---|---|\n| a long cell value | another |\n\n```\nsome code that is much wider than the window\n```"); runtime.end(id, runId); };
  say("wide things");
  await shows("some code");
  terminal.resize(12, 6);
  await new Promise(resolve => setTimeout(resolve, 60));
  terminal.type("ok");
  await shows("ok");
});

describe("what the review found", () => {
  const numbered = (count: number, name: string) => Array.from({ length: count }, (_, index) => `${name} ${index}.`);

  it("loses nothing while a long message waits below a streaming answer", async () => {
    const id = await chat({ rows: 24, before: numbered(30, "shell") });
    runtime.onRun = ({ runId, text }) => { if (runId === "run_1") runtime.begin(id, runId, text); };
    say("go");
    await shows("Ctrl+C to stop");
    const lines = numbered(60, "answer");
    runtime.draft(id, "run_1", lines.slice(0, 10).join("\n\n"));
    terminal.send(`\x1b[200~${numbered(45, "pasted").join("\n")}\x1b[201~`);
    terminal.press("enter");
    await shows("waits for the active run");
    for (let count = 12; count <= lines.length; count += 2) {
      runtime.draft(id, "run_1", lines.slice(0, count).join("\n\n"));
      await new Promise(resolve => setTimeout(resolve, 18));
    }
    runtime.say(id, "run_1", lines.join("\n\n"), "draft_1");
    runtime.end(id, "run_1");
    await gone("Ctrl+C to stop");
    const text = await terminal.text();
    for (const line of [...lines, ...numbered(30, "shell")]) expect(times(text, line), line).toBe(1);
    expect(terminal.wipes).toBe(0);
  });

  it("continues a list correctly when a later line changes its layout", async () => {
    const id = await chat({ rows: 14 });
    runtime.onRun = ({ runId, text }) => runtime.begin(id, runId, text);
    say("go");
    await shows("Ctrl+C to stop");
    const items = numbered(40, "- item");
    for (const text of [items.slice(0, 20).join("\n"), items.slice(0, 30).join("\n"), `${items.slice(0, 30).join("\n")}\n\n${items.slice(30).join("\n")}`]) {
      runtime.draft(id, "run_1", text);
      await new Promise(resolve => setTimeout(resolve, 40));
    }
    await shows("item 39.");
    const text = await terminal.text();
    for (const item of items) expect(times(text, item), item).toBe(1);
  });

  it("opens a long session without wiping what the terminal showed, whenever the terminal reports its colors", async () => {
    for (const delay of [0, 30, 260]) {
      const id = `long_${delay}`;
      runtime.create(id);
      for (let run = 0; run < 12; run++) { runtime.begin(id, `run_${run}`, `question ${run};`); runtime.say(id, `run_${run}`, `reply ${run}`); runtime.end(id, `run_${run}`); }
      terminal = new TestTerminal(80, 20);
      for (const line of numbered(30, "shell")) terminal.write(`${line}\r\n`);
      const write = terminal.write.bind(terminal);
      terminal.write = data => { write(data); if (data.includes("\x1b]11;?")) setTimeout(() => terminal.send("\x1b]11;rgb:1e1e/1e1e/2e2e\x07"), delay); };
      const open = () => ChatSession.open(client, { settings: chatSettings({}, {}), sessionId: id, existing: true });
      const done = runChatApp({ session: await open(), openSession: open, place: [], details: false, stats: false, terminal });
      await shows("reply 11");
      await new Promise(resolve => setTimeout(resolve, 100));
      const text = await terminal.text();
      expect(times(text, "shell "), String(delay)).toBe(30);
      expect(times(text, "question 3;")).toBe(1);
      expect(terminal.wipes).toBe(0);
      terminal.press("ctrl+c");
      await done;
    }
  });

  it("keeps a message in the editor while another session opens", async () => {
    await chat();
    let release = () => {};
    const wait = new Promise<void>(resolve => { release = resolve; });
    const start = client.startSession.bind(client);
    client.startSession = async options => { await wait; return start(options); };
    say("/new");
    await shows("starting session");
    say("for the new one");
    await shows("for the new one");
    expect(called("session/runs/start")).toHaveLength(0);
    release();
    await gone("starting session");
    terminal.press("enter");
    await eventually(() => expect(called("session/runs/start")).toHaveLength(1));
    expect(called("session/runs/start")[0]!.sessionId).not.toBe("chat");
  });

  it("stops a session that finishes opening after the person left", async () => {
    await chat();
    let release = () => {};
    const wait = new Promise<void>(resolve => { release = resolve; });
    const start = client.startSession.bind(client);
    client.startSession = async options => { await wait; return start(options); };
    say("/new");
    await shows("starting session");
    terminal.press("ctrl+d");
    expect((await left!).session.id).toBe("chat");
    left = undefined;
    release();
    await eventually(() => expect(runtime.sessions.size).toBe(2));
    await new Promise(resolve => setTimeout(resolve, 80));
    for (const { streams } of runtime.sessions.values()) expect(streams.size).toBe(0);
  });

  it("wraps a long note and survives a very narrow window", async () => {
    const id = await chat({ columns: 30 });
    runtime.onRun = ({ runId, text }) => {
      runtime.begin(id, runId, text);
      runtime.emit(id, [{ type: "interactionRequested", runId, interaction: { interactionId: "interaction_1", runId, kind: "input", blocking: false, requestedAtMs: 0, subject: { kind: "question", message: "Which?" }, fields: [{ id: "f", input: { type: "text" } }] } } as unknown as SessionEventKindView]);
    };
    say("go");
    await shows("? Which?");
    say(`/reject ${"a long reason ".repeat(12)}`);
    await shows("dismissed: a long reason");
    say("/steer something");
    await shows("something");
    terminal.resize(9, 8);
    await new Promise(resolve => setTimeout(resolve, 60));
    terminal.type("ok");
    await shows("ok");
  });

  it("says when the connection is lost and when it is back, and when trying again is useless", async () => {
    const id = await chat();
    let answer: { status: number; body: unknown } | undefined = { status: 503, body: "down" };
    runtime.override = ({ operation }) => operation === "session/events/follow" ? answer : undefined;
    for (const stream of runtime.session(id).streams) stream.end();
    await shows("Connection lost, trying again");
    answer = undefined;
    await gone("Connection lost");
    answer = { status: 404, body: { type: "about:blank", title: "x", status: 404, kind: "notFound", detail: "session is gone" } };
    for (const stream of runtime.session(id).streams) stream.end();
    await shows("can no longer be followed: session is gone");
  });

  it("does not repeat an external agent's thought once it is committed", async () => {
    runtime.create("ext", { external: { agentId: "codex", environmentId: "devbox", options: {} } });
    const id = await chat({ id: "ext" });
    runtime.onRun = ({ runId, text }) => runtime.begin(id, runId, text);
    say("go");
    await shows("Ctrl+C to stop");
    const thought = runtime.item({ kind: { type: "reasoningState" }, text: "**Inspecting**\n\n", source: { type: "externalAgent", runId: "run_1" } } as never);
    const identity = { generation: "g", itemId: thought.id, runId: "run_1" };
    runtime.emit(id, [], [{ type: "put", item: { kind: "reasoning", text: "**Inspecting**\n\n", ...identity } }]);
    await shows("Inspecting");
    runtime.emit(id, [{ type: "externalEntriesCommitted", entries: [thought] } as unknown as SessionEventKindView], [{ type: "remove", ...identity }]);
    runtime.say(id, "run_1", "found it");
    await shows("found it");
    expect(times(await terminal.text(), "Inspecting")).toBe(1);
    expect(called("session/runs/start")[0]).not.toHaveProperty("config");
  });

  it("sees a request that comes up while the session opens", async () => {
    runtime.create("busy");
    runtime.begin("busy", "run_1", "work");
    let asked = false;
    runtime.override = ({ operation }) => {
      // After the history was read, when only the stream can still bring it.
      if (operation === "session/read" && called("session/events/read").length && !asked) {
        asked = true;
        runtime.emit("busy", [{ type: "interactionRequested", runId: "run_1", interaction: { interactionId: "interaction_1", runId: "run_1", kind: "approval", blocking: true, requestedAtMs: 0, subject: { kind: "mcpToolCall", toolName: "deploy", serverLabel: "Ops", serverId: "o", argumentsPreview: "", argumentsRef: "" } } } as unknown as SessionEventKindView]);
      }
      return undefined;
    };
    await chat({ id: "busy" });
    await shows("Approve deploy on Ops?");
  });

  it("keeps the chosen model over a refresh", async () => {
    await chat();
    say("/model gpt-other");
    await shows("The next run uses gpt-other.");
    const pages = called("session/events/read").length;
    say("/refresh");
    await eventually(() => expect(called("session/events/read").length).toBeGreaterThan(pages));
    await gone("reloading session");
    say("hello");
    await eventually(() => expect(called("session/runs/start")[0]).toMatchObject({ config: { model: { model: "gpt-other" } } }));
  });

  it("leaves in order when the process is asked to stop", async () => {
    await chat();
    process.emit("SIGTERM", "SIGTERM");
    expect((await left!).exitCode).toBe(143);
    left = undefined;
    expect(terminal.written.trimEnd().endsWith("\x1b[?25h")).toBe(true);
  });
});
