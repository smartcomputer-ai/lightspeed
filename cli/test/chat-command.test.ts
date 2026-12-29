import { execFile } from "node:child_process";
import { fileURLToPath } from "node:url";
import { afterAll, beforeAll, describe, expect, it } from "vitest";
import { ChatRuntime } from "./chat-runtime.js";

// The whole program in its own process, because exit codes and the parser are part of what is checked.
const main = fileURLToPath(new URL("../src/main.ts", import.meta.url));
let runtime: ChatRuntime, url: string;
beforeAll(async () => { runtime = new ChatRuntime(); url = await runtime.start(); });
afterAll(() => runtime.stop());

function run(...args: string[]): Promise<{ code: number; stdout: string; stderr: string }> {
  return new Promise(resolve => {
    execFile(process.execPath, ["--import", "tsx", main, ...args], { env: { PATH: process.env.PATH, LIGHTSPEED_CONFIG_DIR: "/nonexistent", LIGHTSPEED_API_URL: url }, cwd: fileURLToPath(new URL("..", import.meta.url)) }, (error, stdout, stderr) => {
      resolve({ code: error ? Number(error.code) : 0, stdout, stderr });
    });
  });
}

describe("chat from the shell", { timeout: 20_000 }, () => {
  it("ends with 2 when flags are wrong or do not go together", async () => {
    const results = await Promise.all([
      ["--nonsense"], ["--agent", "codex"], ["--agent", "codex", "--directory", "d"], ["--environment", "e", "--agent", "a", "--resume"], ["--environment", "e", "--agent", "a", "--bare"],
      ["--environment", "e", "--agent", "a", "--effort", "high"], ["--environment", "e", "--agent", "a", "--profile", "p"], ["--resume", "--new"], ["--model", "m", "hello"],
      ["--profile", "p", "--bare"], ["--profile", "p", "--no-web-search"], ["--config", "{}", "--no-web-fetch"],
      ["--follow"], ["--profile", "p", "--workspace", "w"], ["--environment", "e", "--workspace", "w"], ["--environment", "e", "--bare"], ["--resume", "--environment", "e"],
      ["--config", '{"model":{"providerId":"a","apiKind":"b","model":"c"}}', "--provider", "a", "--api-kind", "b", "--model", "d"],
    ].map(async args => [args.join(" "), (await run("chat", ...args)).code]));
    expect(results.filter(([, code]) => code !== 2)).toEqual([]);
    expect((await run("chat", "--help")).code).toBe(0);
  });

  it("resumes the latest open session, and never starts another one instead", async () => {
    expect(await run("chat", "--resume", "--json")).toMatchObject({ code: 1, stdout: "", stderr: expect.stringContaining("no open session") });
    runtime.create("s1");
    for (const flag of ["--resume", "--continue"]) expect(JSON.parse((await run("chat", flag, "--json")).stdout)).toEqual({ sessionId: "s1", entries: [] });
    runtime.session("s1").closed = true;
    expect(await run("chat", "--resume", "--json")).toMatchObject({ code: 1, stderr: expect.stringContaining("closed before it could be resumed") });
    expect(runtime.calls.some(({ operation }) => operation === "session/start")).toBe(false);
  });

  it("opens an existing session as it is, and creates one under an unused ID", async () => {
    const starts = () => runtime.calls.filter(({ operation }) => operation === "session/start").length;
    runtime.create("here");
    const before = starts();
    expect((await run("chat", "-s", "here", "--json")).code).toBe(0);
    // What a session starts with cannot be asked for when it is there already.
    for (const flags of [["--profile", "p"], ["--profile", "p", "--follow"], ["--config", "{}"], ["--environment", "e"], ["--directory", "d"]]) {
      expect(await run("chat", "-s", "here", "--json", ...flags), flags.join(" ")).toMatchObject({ code: 2, stderr: expect.stringContaining("Session here exists already") });
    }
    expect(starts()).toBe(before);
    expect((await run("chat", "-s", "unused", "--json")).code).toBe(0);
    expect(starts()).toBe(before + 1);
  });

  it("leaves what an agent may do to its profile", async () => {
    const started = async (id: string, ...args: string[]) => {
      expect((await run("chat", "-s", id, "--json", ...args)).code).toBe(0);
      return runtime.calls.findLast(({ operation }) => operation === "session/start")!.params;
    };
    const profile = { profileId: "editor" };
    const model = { providerId: "openai", apiKind: "openai:responses", model: "gpt-test" };
    const flags = ["--provider", "openai", "--api-kind", "openai:responses", "--model", "gpt-test"];
    const tools = { timers: true, webFetch: true, webSearch: {} };
    const universe = expect.any(String);
    expect(await started("plain")).toEqual({ universe, sessionId: "plain", config: { workspaces: { instructions: true }, tools } });
    expect(await started("chosen", ...flags)).toEqual({ universe, sessionId: "chosen", config: { model, workspaces: { instructions: true }, tools } });
    expect(await started("machine", "--environment", "devbox")).toEqual({ universe, sessionId: "machine", environment: { environmentId: "devbox" }, config: { environmentUse: { access: "exec", instructions: true, skills: true }, tools } });
    expect(await started("own", "--config", '{"instructions":"Help."}')).toEqual({ universe, sessionId: "own", config: { instructions: "Help." } });
    // Effort and model go with each run, so the session keeps its profile.
    expect(await started("saved", "--profile", "editor", "--follow", "--directory", "work", "--effort", "high")).toEqual({ universe, sessionId: "saved", profile: { ...profile, follow: true }, environment: { directory: "work" } });
    runtime.override = ({ operation }) => operation === "profiles/read" ? { status: 200, body: { profile: { ...profile, model } } } : undefined;
    expect(await started("model", "--profile", "editor", ...flags)).toEqual({ universe, sessionId: "model", profile });
    const before = runtime.calls.length;
    expect(await run("chat", "-s", "other", "--json", "--profile", "editor", "--provider", "anthropic", "--api-kind", "anthropic:messages", "--model", "m")).toMatchObject({ code: 1, stderr: expect.stringContaining("The profile editor uses openai (openai:responses)") });
    expect(runtime.calls.slice(before).map(({ operation }) => operation)).not.toContain("session/start");
    // Without a model, the universe's default stands in for it.
    const usesDefault = (agentRun?: object) => ({ operation }: { operation: string }) => operation === "profiles/read" ? { status: 200, body: { profile } }
      : operation === "models/defaults/read" ? { status: 200, body: { defaults: { revision: 1, agentRun } } } : undefined;
    runtime.override = usesDefault({ ...model, providerId: "router" });
    expect(await run("chat", "-s", "other", "--json", "--profile", "editor", ...flags)).toMatchObject({ code: 1, stderr: expect.stringContaining("the universe's default model, from router (openai:responses)") });
    expect(runtime.sessions.has("other")).toBe(false);
    runtime.override = usesDefault();
    expect(await started("nodefault", "--profile", "editor", ...flags)).toMatchObject({ profile });
    runtime.override = () => undefined;
    expect(await started("ownmodel", "--config", '{"instructions":"Help."}', ...flags)).toEqual({ universe, sessionId: "ownmodel", config: { instructions: "Help.", model } });
  });

  it("starts an installed agent and keeps a conflict visible", async () => {
    runtime.create("taken");
    expect(await run("chat", "-s", "taken", "--environment", "devbox", "--agent", "codex", "--json")).toMatchObject({ code: 1, stderr: expect.stringContaining("session exists") });
    const started = await run("chat", "-s", "agent", "--environment", "devbox", "--agent", "codex", "--directory", "work", "--json");
    expect(started.code).toBe(0);
    expect(runtime.calls.findLast(({ operation }) => operation.endsWith("/start"))).toEqual({
      operation: "session/external/start", params: { universe: expect.any(String), sessionId: "agent", environmentId: "devbox", agentId: "codex", directory: "work" },
    });
  });
});
