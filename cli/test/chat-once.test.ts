import { Writable } from "node:stream";
import { LightspeedClient, type SessionEventKindView } from "@lightspeed-ai/sdk";
import { afterEach, beforeEach, expect, it } from "vitest";
import { sendOnce } from "../src/chat/once.js";
import { ChatSession } from "../src/chat/session.js";
import { chatSettings } from "../src/chat/settings.js";
import { ChatRuntime } from "./chat-runtime.js";

let runtime: ChatRuntime, client: LightspeedClient;
beforeEach(async () => { runtime = new ChatRuntime(); client = new LightspeedClient({ endpoint: await runtime.start(), universe: "development" }); });
afterEach(() => runtime.stop());

const capture = () => { let text = ""; return { stream: new Writable({ write(chunk, _, done) { text += chunk; done(); } }), get text() { return text; } }; };
async function send(options: { json?: boolean; stats?: boolean; id?: string } = {}) {
  const stdout = capture(), stderr = capture();
  const session = await ChatSession.open(client, { settings: chatSettings({}, {}), sessionId: options.id ?? "once" });
  const code = await sendOnce(session, "hello", { json: options.json ?? false, stats: options.stats ?? false, stdout: stdout.stream, stderr: stderr.stream });
  return { code, stdout: stdout.text, stderr: stderr.text };
}

it("prints only the final reply to standard output", async () => {
  runtime.onRun = ({ sessionId, runId, text }) => {
    runtime.begin(sessionId, runId, text);
    runtime.say(sessionId, runId, "Let me look.");
    runtime.emit(sessionId, [{ type: "toolBatchStarted", runId, turnId: "t", batchId: "b", calls: [{ callId: "c", toolId: "x", toolName: "read_file", arguments: "{}", display: { group: "explore", verb: "Read", target: "a.txt" } }] } as unknown as SessionEventKindView]);
    runtime.say(sessionId, runId, "The answer is 42.");
    runtime.end(sessionId, runId);
  };
  expect(await send()).toEqual({ code: 0, stdout: "The answer is 42.\n", stderr: "session once\ntool Read a.txt\n" });
});

it("prints the recorded answer, not what the agent says about running commands after it", async () => {
  runtime.onRun = ({ sessionId, runId, text }) => {
    runtime.begin(sessionId, runId, text);
    const answer = runtime.say(sessionId, runId, "The server is running.");
    runtime.note(sessionId, "[You have given your answer. This command is still running: promise_1 `npm run dev`.]");
    runtime.say(sessionId, runId, "Done.");
    runtime.end(sessionId, runId, { type: "runCompleted", output: { blobRef: answer } });
  };
  expect((await send()).stdout).toBe("The server is running.\n");
});

it("prints one JSON document with the run's entries", async () => {
  runtime.onRun = ({ sessionId, runId, text }) => { runtime.begin(sessionId, runId, text); runtime.say(sessionId, runId, "hi"); runtime.end(sessionId, runId); };
  const { code, stdout, stderr } = await send({ json: true });
  expect({ code, stderr }).toEqual({ code: 0, stderr: "" });
  expect(JSON.parse(stdout)).toMatchObject({ sessionId: "once", runId: "run_1", status: "completed", reply: "hi", entries: [{ kind: "message", role: "user" }, { kind: "message", role: "assistant", text: "hi" }, { kind: "run-summary" }] });
});

it("fails with the reason when the run fails", async () => {
  runtime.onRun = ({ sessionId, runId, text }) => { runtime.begin(sessionId, runId, text); runtime.end(sessionId, runId, { type: "runFailed", kind: "requestRejected", message: "quota exceeded" }); };
  expect(await send()).toEqual({ code: 1, stdout: "", stderr: "session once\nThe request was rejected: quota exceeded\n" });
});

it("stops waiting when the run needs a person, and says how to respond", async () => {
  runtime.onRun = ({ sessionId, runId, text }) => {
    runtime.begin(sessionId, runId, text);
    runtime.emit(sessionId, [{ type: "interactionRequested", runId, interaction: { interactionId: "interaction_1", runId, kind: "approval", blocking: true, requestedAtMs: 0, subject: { kind: "mcpToolCall", toolName: "create_issue", serverLabel: "Jira", serverId: "j", argumentsPreview: "", argumentsRef: "" } } } as unknown as SessionEventKindView]);
  };
  const { code, stderr } = await send();
  expect(code).toBe(3);
  expect(stderr).toContain("The run waits for a response: create_issue on Jira");
  expect(stderr).toContain("lightspeed chat --session once");
});

it("ignores earlier runs of an existing session", async () => {
  runtime.create("old");
  runtime.begin("old", "run_0", "before");
  runtime.say("old", "run_0", "earlier reply");
  runtime.end("old", "run_0");
  runtime.onRun = ({ sessionId, runId, text }) => { runtime.begin(sessionId, runId, text); runtime.say(sessionId, runId, "new reply"); runtime.end(sessionId, runId); };
  expect((await send({ id: "old" })).stdout).toBe("new reply\n");
});

it("loads long histories in pages and says when it stops early", async () => {
  runtime.create("long");
  for (let index = 0; index < 900; index++) runtime.say("long", "run_0", `message ${index}`);
  const session = await ChatSession.open(client, { settings: chatSettings({}, {}), sessionId: "long" });
  expect(session.entries).toHaveLength(900);
  expect(session.truncated).toBe(false);
  for (let index = 900; index < 2_300; index++) runtime.say("long", "run_0", `message ${index}`);
  const longer = await ChatSession.open(client, { settings: chatSettings({}, {}), sessionId: "long" });
  expect(longer.entries).toHaveLength(2_000);
  expect(longer.truncated).toBe(true);
});

it.each([
  ["is cancelled before it starts", (id: string, runId: string) => runtime.end(id, runId, { type: "runCancelled" }), 1, "cancelled before it started"],
  ["loses its session", (id: string) => { runtime.override = ({ operation }) => operation === "session/events/follow" ? { status: 404, body: { type: "about:blank", title: "x", status: 404, kind: "notFound", detail: "gone" } } : undefined; for (const stream of runtime.session(id).streams) stream.end(); }, "no longer be followed: gone", ""],
  ["has its session closed", (id: string) => runtime.emit(id, [{ type: "sessionClosed" } as SessionEventKindView]), 1, "closed before the run ended"],
] as const)("ends when the run %s", async (_, act, code, message) => {
  runtime.onRun = ({ sessionId, runId }) => void setTimeout(() => act(sessionId, runId), 30);
  if (typeof code === "string") return expect(send()).rejects.toThrow(code);
  const result = await send();
  expect(result.code).toBe(code);
  expect(result.stderr).toContain(message);
});

it("does not wait behind a run that waits for a person", async () => {
  runtime.create("held");
  runtime.begin("held", "run_0", "earlier");
  runtime.emit("held", [{ type: "interactionRequested", runId: "run_0", interaction: { interactionId: "interaction_1", runId: "run_0", kind: "approval", blocking: true, requestedAtMs: 0, subject: { kind: "mcpToolCall", toolName: "deploy", serverLabel: "Ops", serverId: "o", argumentsPreview: "", argumentsRef: "" } } } as unknown as SessionEventKindView]);
  const { code, stderr } = await send({ id: "held" });
  expect(code).toBe(3);
  expect(stderr).toContain("An earlier run waits for a response: deploy on Ops");
});

it("escapes control characters in JSON", async () => {
  runtime.onRun = ({ sessionId, runId, text }) => { runtime.begin(sessionId, runId, text); runtime.say(sessionId, runId, "a\x9b2Jb"); runtime.end(sessionId, runId); };
  const { stdout } = await send({ json: true });
  expect(stdout).not.toContain("\x9b");
  expect(JSON.parse(stdout).reply).toBe("a\x9b2Jb");
});
