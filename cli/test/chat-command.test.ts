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
      ["--nonsense"], ["--env", "devbox"], ["--agent", "codex"], ["--env", "e", "--agent", "a", "--resume"], ["--env", "e", "--agent", "a", "--bare"],
      ["--env", "e", "--agent", "a", "--effort", "high"], ["--resume", "--new"], ["--model", "m", "hello"],
      ["--profile", "p", "--bare"], ["--profile", "p", "--no-web-search"], ["--profile-json", "{}", "--no-web-fetch"],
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
    expect(starts()).toBe(before);
    expect((await run("chat", "-s", "unused", "--json")).code).toBe(0);
    expect(starts()).toBe(before + 1);
  });

  it("leaves what an agent may do to its profile", async () => {
    const started = async (id: string, ...args: string[]) => {
      expect((await run("chat", "-s", id, "--json", ...args)).code).toBe(0);
      return runtime.calls.findLast(({ operation }) => operation === "session/start")!.params;
    };
    const profile = { kind: "named", profileId: "editor" };
    const model = { providerId: "openai", apiKind: "openai:responses", model: "gpt-test" };
    expect(await started("plain")).toMatchObject({ config: { features: { vfs: {}, web: {} } } });
    expect(await started("saved", "--profile", "editor", "--effort", "high")).toEqual({ universe: expect.any(String), sessionId: "saved", profile });
    expect(await started("model", "--profile", "editor", "--provider", "openai", "--api-kind", "openai:responses", "--model", "gpt-test")).toMatchObject({ profile, config: { model } });
    expect(runtime.calls.findLast(({ operation }) => operation === "session/start")!.params.config).toEqual({ model });
  });

  it("starts an installed agent and keeps a conflict visible", async () => {
    runtime.create("taken");
    expect(await run("chat", "-s", "taken", "--env", "devbox", "--agent", "codex", "--json")).toMatchObject({ code: 1, stderr: expect.stringContaining("session exists") });
    const started = await run("chat", "-s", "agent", "--env", "devbox", "--agent", "codex", "--cwd", "/work", "--json");
    expect(started.code).toBe(0);
    const params = runtime.calls.findLast(({ operation }) => operation === "session/start")!.params;
    expect(params.engine).toEqual({ type: "external", environmentId: "devbox", agentId: "codex", cwd: "/work" });
    expect(params).not.toHaveProperty("config");
  });
});
