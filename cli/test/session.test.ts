import type { ContextEntryView } from "@lightspeed-ai/sdk";
import { describe, expect, it } from "vitest";
import { contextLine, redaction, sessionCommand } from "../src/commands/session.js";
import { UsageError } from "../src/output.js";
import { Refusal, commandRuntime } from "./command-runtime.js";

const summary = (id: string, fields: object = {}) => ({ id, lifecycleStatus: "open", activity: "idle", lifecycleControlled: false, access: { visibility: "restricted" }, retention: { rootSessionId: id }, createdAtMs: 1, updatedAtMs: 1, ...fields });
const view = (fields: object = {}) => ({ ...summary("s1"), configRevision: 7, contextRevision: 0, activeContext: { revision: 3 }, ...fields });
const entry = (id: string, kind: ContextEntryView["kind"], fields: Partial<ContextEntryView> = {}, content = {}) => ({ id, kind, content: { blobRef: "sha256:00", mime: "text/plain", ...content }, ...fields }) as ContextEntryView;
const usage = { code: "commander.conflictingOption" };

describe("starting a session", () => {
  const start = async () => commandRuntime(sessionCommand, { "session/start": ({ sessionId }) => ({ session: { id: sessionId ?? "minted" } }), "session/external/start": () => ({ session: { id: "ext" } }) });

  it("starts from a profile, with everything that can be set", async () => {
    const { calls, run, json } = await start();
    expect(await run("session", "start")).toBe("Started session minted.\nContinue with: lightspeed chat --session minted\n");
    expect(await json("sessions", "start", "--id", "s1", "--display-name", "Review", "--profile", "support", "--follow", "--directory", "worktrees/a", "--metadata", "url=https://x/?a=b", "--metadata", "job=1", "--delete-after", "24h")).toEqual({ session: { id: "s1" } });
    expect(calls.map(({ params }) => params)).toEqual([{}, {
      sessionId: "s1", displayName: "Review", profile: { profileId: "support", follow: true }, environment: { directory: "worktrees/a" }, metadata: { url: "https://x/?a=b", job: "1" }, deleteAfterCloseMs: 86_400_000,
    }]);
  });

  it("starts from one revision, or with a configuration of its own, on the environment it names", async () => {
    const { calls, run, runWith, write } = await start();
    const config = { instructions: "Help.", environmentUse: { access: "read" } };
    await write("config.json", JSON.stringify(config));
    await run("session", "start", "--profile", "support", "--revision", "3", "--environment", "devbox");
    await run("session", "start", "--config", "config.json", "--environment", "devbox", "--directory", ".");
    await run("session", "start", "--config", "{}");
    await runWith({ stdin: JSON.stringify(config) }, "session", "start", "--config", "-");
    expect(calls.map(({ params }) => params)).toEqual([
      { profile: { profileId: "support", revision: 3 }, environment: { environmentId: "devbox" } },
      { config, environment: { environmentId: "devbox", directory: "." } }, { config: {} }, { config },
    ]);
    for (const flags of [["--revision", "3"], ["--follow"]]) await expect(run("session", "start", ...flags)).rejects.toThrow("need --profile");
    for (const flags of [["--profile", "a", "--follow", "--revision", "3"], ["--profile", "a", "--config", "{}"]]) {
      await expect(run("session", "start", ...flags)).rejects.toMatchObject(usage);
    }
    await expect(run("session", "start", "--config", '{"features":{}}')).rejects.toThrow("The configuration is not valid: features is not a known field.");
    await expect(run("session", "start", "--config", '{"tools":{"webFetch":1}}')).rejects.toThrow("tools.webFetch must be true or false");
    expect(calls).toHaveLength(4);
  });

  it("starts an installed agent, and refuses half of one before it sends anything", async () => {
    const { calls, run } = await start();
    expect(await run("session", "external", "start", "--environment", "devbox", "--agent", "codex", "--directory", "shop", "--options", '{"model":"fast"}', "--metadata", "job=1")).toContain("Started session ext.");
    expect(calls).toMatchObject([{ operation: "session/external/start", params: { environmentId: "devbox", agentId: "codex", directory: "shop", options: { model: "fast" }, metadata: { job: "1" } } }]);
    for (const flags of [["--agent", "codex"], ["--environment", "devbox"]]) await expect(run("session", "external", "start", ...flags)).rejects.toMatchObject({ code: "commander.missingMandatoryOptionValue" });
    await expect(run("session", "external", "start", "--environment", "devbox", "--agent", "codex", "--options", '{"model":1}')).rejects.toThrow("The document with the options is not valid");
    for (const flags of [["--metadata", "novalue"], ["--metadata", "=v"], ["--metadata", "k="], ["--delete-after", "0"], ["--delete-after", "1month"]]) {
      await expect(run("session", "start", ...flags)).rejects.toMatchObject({ code: "commander.invalidArgument" });
    }
    await expect(run("session", "start", "--id", "../other")).rejects.toThrow("Invalid session ID");
    await expect(run("session", "start", "--profile", "a/b")).rejects.toThrow("Invalid profile ID");
    expect(calls).toHaveLength(1);
  });
});

describe("many sessions", () => {
  const PAGES = [
    { sessions: [summary("s1", { displayName: "Task\x1b[2J", metadata: { job: "nightly", area: "docs" }, profile: { profileId: "coder", revision: 3, follow: true } }), summary("s2", { lifecycleStatus: "closed", profile: { profileId: "coder", revision: 2, follow: false } })], nextCursor: "next" },
    { sessions: [summary("s3"), summary("s4", { lifecycleStatus: "closed" })] },
  ];
  const many = async () => commandRuntime(sessionCommand, {
    "session/list": ({ cursor }) => PAGES[cursor === "next" ? 1 : 0],
    "session/close": ({ sessionId }) => { if (sessionId === "s3") throw new Refusal(409, "conflict", "it is busy"); return { session: { id: sessionId } }; },
    "session/delete": ({ sessionId }) => ({ session: summary(String(sessionId)), deletedSessionCount: 1 }),
  });

  it("lists every page", async () => {
    const { calls, run, json } = await many();
    expect(await run("session", "list", "--metadata", "job=nightly", "--parent", "root", "--profile", "coder", "--limit", "2")).toBe([
      "ID  STATUS  NAME           PROFILE            METADATA", "s1  open    Task\\u{1b}[2J  coder@3 (follows)  area=docs,job=nightly", "s2  closed  -              coder@2            -",
      "s3  open    -              -                  -", "s4  closed  -              -                  -", "",
    ].join("\n"));
    const filter = { metadata: { job: "nightly" }, parent: "root", profileId: "coder", limit: "2" };
    expect(calls.map(({ params }) => params)).toEqual([filter, { ...filter, cursor: "next" }]);
    expect(await json("session", "list")).toHaveLength(4);
  });

  it("closes the open ones that match, and goes on after a failure", async () => {
    const { calls, run } = await many();
    await expect(run("session", "close", "--metadata", "job=nightly")).rejects.toThrow("1 session(s) could not be closed");
    expect(calls.slice(2).map(({ operation, params }) => [operation, params])).toEqual([["session/close", { sessionId: "s1" }], ["session/close", { sessionId: "s3" }]]);
  });

  it("deletes the closed ones that match", async () => {
    const { calls, run, json } = await many();
    expect(await json("session", "delete", "--metadata", "job=nightly")).toEqual({ deleted: ["s2", "s4"], skipped: 2, failed: 0 });
    expect(await run("session", "delete", "--metadata", "job=nightly")).toBe("deleted s2\ndeleted s4\nskipped 2, which must be closed to be deleted\n");
    expect(calls.filter(({ operation }) => operation === "session/delete")).toHaveLength(4);
  });

  it("deletes for good unless asked for a soft deletion", async () => {
    const { calls, run } = await many();
    await run("session", "delete", "s1", "--cascade");
    await run("session", "delete", "s1", "--cascade", "--soft-delete");
    await run("session", "close", "s1", "--force");
    expect(calls.map(({ params }) => params)).toEqual([{ sessionId: "s1", cascade: "true" }, { sessionId: "s1", cascade: "true", softDelete: "true" }, { sessionId: "s1", force: true }]);
  });

  it("never takes every session by accident", async () => {
    const { calls, run } = await many();
    for (const verb of ["close", "delete"]) {
      await expect(run("session", verb)).rejects.toThrow(`this would ${verb} every session`);
      await expect(run("session", verb, "s1", "--metadata", "a=b")).rejects.toThrow("not both");
      await expect(run("session", verb, "")).rejects.toMatchObject({ code: "commander.invalidArgument" });
    }
    expect(calls).toEqual([]);
  });
});

describe("one session", () => {
  it("is shown as a record or as JSON", async () => {
    const { calls, run, json } = await commandRuntime(sessionCommand, { "session/read": () => ({ session: view({ profile: { profileId: "coder" }, activeConfig: { subagents: { maxDepth: 11 } } }), hasOlderRuns: false }) });
    const record = await run("session", "read", "review");
    expect(record).toContain("Session id: s1\nDisplay name: —\nLifecycle status: open\nActivity: idle\n");
    expect(record).toContain("Active config:\n  Subagents:\n    Max depth: 11\n");
    expect(await json("session", "read", "review")).toMatchObject({ id: "s1", activeContext: { revision: 3 } });
    expect(await json("session", "config", "read", "review")).toEqual({ configRevision: 7, profile: { profileId: "coder" } });
    expect(calls.every(({ params }) => params.sessionId === "review" && params.runLimit === "1")).toBe(true);
  });

  it("shows its profile, and a change that waits or did not fit", async () => {
    const chosen = { configRevision: 4, profile: { profileId: "coder", follow: true }, configStatus: { applied: { configRevision: 4, profileId: "coder", profileRevision: 6 }, pending: true, refused: { origin: { configRevision: 4 }, message: "other provider" } } };
    const external = { agentId: "codex", environmentId: "devbox", options: {} };
    const { run, json } = await commandRuntime(sessionCommand, { "session/read": ({ sessionId }) => ({ session: view(sessionId === "agent" ? { external } : chosen) }) });
    expect(await run("session", "read", "s1")).toContain("Profile: coder, revision 6, follows\nChange waits: for the next run\nChange refused: other provider\n");
    expect(await json("session", "config", "read", "s1")).toEqual(chosen);
    expect(await run("session", "config", "read", "agent")).toContain("has its own options");
    expect(await run("session", "read", "agent")).toContain("External:\n  Agent id: codex");
  });

  it("gets new options for its agent only for the revision they were meant for", async () => {
    const { calls, run, json, write } = await commandRuntime(sessionCommand, {
      "session/read": () => ({ session: view(), hasOlderRuns: false }), "session/external/put": () => ({ session: { id: "s1", configRevision: 43 } }),
      "session/external/read": () => ({ revision: 7, options: {}, available: [{ type: "boolean", id: "preview", name: "Preview", currentValue: true }] }),
    });
    expect(await run("session", "external", "read", "s1")).toContain("Id: preview");
    const put = async (options: unknown, ...flags: string[]) => { await write("options.json", JSON.stringify(options)); return json("session", "external", "put", "s1", "--file", "options.json", ...flags); };
    const options = { "custom.model": "local", preview: false };
    expect(await put(options, "--expected-revision", "42")).toEqual({ session: { id: "s1", configRevision: 43 } });
    expect(calls.at(-1)!.params).toEqual({ sessionId: "s1", options, expectedRevision: 42 });
    await put(options);
    expect(calls.at(-1)!.params.expectedRevision).toBe(7);
    const sent = calls.length;
    await expect(put({ ...options, limits: {} })).rejects.toThrow("The document with the options is not valid: limits must be");
    await expect(run("session", "external", "put", "s1", "--file", "missing.json")).rejects.toThrow("names no file");
    expect(calls).toHaveLength(sent);
  });

  it("gets metadata, retention and a restart", async () => {
    const { calls, run } = await commandRuntime(sessionCommand, {
      "session/metadata/put": ({ metadata }) => ({ session: summary("s1", { metadata }) }), "session/retention/put": () => ({ session: summary("s1") }), "session/restart": () => ({ restarted: false, session: {} }),
    });
    expect(await run("session", "metadata", "put", "s1", "--metadata", "b=2", "--metadata", "a=1")).toBe("s1 open - a=1,b=2\n");
    expect(await run("session", "metadata", "put", "s1")).toBe("s1 open - -\n");
    await run("session", "retention", "s1", "--delete-after", "30m");
    await run("session", "retention", "s1", "--off");
    expect(await run("session", "restart", "s1")).toBe("s1: already running\n");
    expect(calls.slice(2, 4).map(({ params }) => params.deleteAfterCloseMs)).toEqual([1_800_000, null]);
    await expect(run("session", "retention", "s1")).rejects.toThrow(UsageError);
    await expect(run("session", "retention", "s1", "--off", "--delete-after", "1h")).rejects.toMatchObject(usage);
  });

  it("gets a profile, or a configuration from a file, standard input or the command line", async () => {
    const { calls, run, runWith, json, write } = await commandRuntime(sessionCommand, { "session/config/put": () => ({ session: { id: "s1", configRevision: 8 } }) });
    const config = { tools: { timers: true }, mcpServers: ["github"] };
    await write("config.json", JSON.stringify(config));
    expect(await run("session", "config", "put", "s1", "--profile", "support", "--expected-revision", "7")).toBe("s1: saved as revision 8. The next run that starts uses it.\n");
    await run("session", "config", "put", "s1", "--profile", "support", "--revision", "2");
    expect(await json("session", "config", "put", "s1", "--profile", "support", "--follow")).toMatchObject({ session: { configRevision: 8 } });
    await run("session", "config", "put", "s1", "--profile", "support", "--environment", "devbox", "--directory", "shop");
    await run("session", "config", "put", "s1", "--file", "config.json");
    await run("session", "config", "put", "s1", "--file", JSON.stringify(config));
    await runWith({ stdin: JSON.stringify(config) }, "session", "config", "put", "s1", "--file", "-");
    expect(calls.map(({ params }) => params)).toEqual([
      { sessionId: "s1", profile: { profileId: "support" }, expectedConfigRevision: 7 }, { sessionId: "s1", profile: { profileId: "support", revision: 2 } }, { sessionId: "s1", profile: { profileId: "support", follow: true } },
      { sessionId: "s1", profile: { profileId: "support" }, environment: { environmentId: "devbox", directory: "shop" } },
      ...Array.from({ length: 3 }, () => ({ sessionId: "s1", config })),
    ]);
    await expect(run("session", "config", "put", "s1")).rejects.toThrow(UsageError);
    await expect(run("session", "config", "put", "s1", "--file", "{}", "--follow")).rejects.toThrow("need --profile");
    await expect(run("session", "config", "put", "s1", "--profile", "a", "--file", "{}")).rejects.toMatchObject(usage);
    await expect(run("session", "config", "put", "s1", "--file", "missing.json")).rejects.toThrow("names no file and is not valid JSON");
    // A profile holds more than a configuration does.
    await expect(run("session", "config", "put", "s1", "--file", '{"profileId":"a"}')).rejects.toThrow("The configuration is not valid: profileId is not a known field.");
    expect(calls).toHaveLength(7);
  });

  it("works where it is told to, and where its profile says again", async () => {
    const { calls, run } = await commandRuntime(sessionCommand, { "session/environment/put": () => ({ session: { id: "s1", configRevision: 3 } }) });
    expect(await run("session", "environment", "set", "s1", "devbox", "--directory", "shop")).toContain("The next run that starts uses it.");
    await run("session", "environment", "set", "s1", "devbox");
    await run("session", "environment", "set", "s1", "--directory", "worktrees/a", "--expected-revision", "2");
    await run("session", "environment", "clear", "s1");
    expect(calls.map(({ params }) => params)).toEqual([
      { sessionId: "s1", environment: { environmentId: "devbox", directory: "shop" } }, { sessionId: "s1", environment: { environmentId: "devbox" } },
      { sessionId: "s1", environment: { directory: "worktrees/a" }, expectedConfigRevision: 2 }, { sessionId: "s1", environment: null },
    ]);
    await expect(run("session", "environment", "set", "s1")).rejects.toThrow(UsageError);
    await expect(run("session", "environment", "set", "s1", "")).rejects.toMatchObject({ code: "commander.invalidArgument" });
    expect(calls).toHaveLength(4);
  });
});

describe("the context", () => {
  const image = entry("item_1", { type: "message", role: "user" }, { preview: "[image: chart.png]" }, { mediaHandle: "media:3f" });
  const question = entry("item_2", { type: "message", role: "user" }, { preview: "hello" });
  const answer = entry("item_3", { type: "message", role: "assistant" }, { text: "x".repeat(100) });
  const result = entry("item_12", { type: "toolResult", callId: "call_1", isError: false }, { preview: "[tool result removed by\noperator]" });

  it("says what was removed, and keeps what may not be", () => {
    expect([image, question, answer, result].map(redaction)).toEqual([
      "[image: chart.png · media:3f · removed by operator]", "[message removed by operator]", undefined, "[tool result removed by operator]",
    ]);
  });

  it("has a line for each entry", () => {
    expect([image, answer, result, entry("item_13", { type: "toolCall", callId: "call_2", name: "shell" }), entry("item_14", { type: "reasoningState" })].map(contextLine)).toEqual([
      "item_1  user media:3f  [image: chart.png]", `item_3  assistant  ${"x".repeat(80)}`, "item_12  tool_result call_1  [tool result removed by operator]", "item_13  tool_call shell call_2  ", "item_14  reasoningState  ",
    ]);
  });

  it("is listed, and has entries replaced or removed", async () => {
    const { calls, run } = await commandRuntime(sessionCommand, {
      "session/read": () => ({ session: view({ activeContext: { revision: 3, entries: [question, answer] } }) }),
      "session/context/replace": ({ entries }) => ({ contextRevision: 4, results: (entries as { entryId: string }[]).map(({ entryId }) => entryId === "gone" ? { entryId, status: "absent" } : { entryId, status: "failed", failure: { message: "too late" } }) }),
    });
    expect(await run("session", "context", "list", "s1")).toBe(`revision 3\nID  KIND  PREVIEW\nitem_2  user  hello\nitem_3  assistant  ${"x".repeat(80)}\n`);
    expect(await run("session", "context", "redact", "s1", "gone")).toBe("gone  absent\ncontext revision 4\n");
    await expect(run("session", "context", "redact", "s1", "item_2", "gone")).rejects.toThrow("1 of 2 entries could not be replaced.");
    const removed = (entryId: string) => ({ entryId, item: { type: "text", text: "[message removed by operator]" } });
    expect(calls.at(-1)!.params).toEqual({ sessionId: "s1", entries: [removed("item_2"), removed("gone")] });
    await expect(run("session", "context", "replace", "s1", "item_2", "bye")).rejects.toThrow("could not be replaced");
    expect(calls.at(-1)!.params).toEqual({ sessionId: "s1", entries: [{ entryId: "item_2", item: { type: "text", text: "bye" } }] });
    const sent = calls.length;
    await expect(run("session", "context", "redact", "s1", "item_2", "item_3")).rejects.toThrow("item_3 cannot be redacted");
    expect(calls.slice(sent).map(({ operation }) => operation)).toEqual(["session/read"]);
  });
});
