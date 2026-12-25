import assert from "node:assert/strict";
import { execFileSync } from "node:child_process";
import { once } from "node:events";
import { createServer } from "node:http";
import { fileURLToPath } from "node:url";
import { test } from "node:test";
import { startProcesses, waitForService } from "./startup.mjs";

const repoRoot = fileURLToPath(new URL("../../", import.meta.url));

async function runtimeFixture(t) {
  const probed = Promise.withResolvers();
  const state = { ready: false, probes: 0 };
  const server = createServer((request, response) => {
    assert.equal(request.url, "/health");
    state.probes++;
    response.writeHead(state.ready ? 200 : 503).end();
    probed.resolve();
  });
  server.listen(0, "127.0.0.1");
  await once(server, "listening");
  t.after(async () => {
    const closed = once(server, "close");
    server.close();
    server.closeAllConnections();
    await closed;
  });
  const service = { name: "runtime gateway", url: `http://127.0.0.1:${server.address().port}/health` };
  return { state, service, probed: probed.promise };
}

test("a listening but unready runtime cannot start Platform; readiness releases startup", { timeout: 5_000 }, async (t) => {
  const runtime = await runtimeFixture(t);
  const started = [];
  const startup = startProcesses([
    { name: "runtime" },
    { name: "platform", startAfter: runtime.service },
  ], {
    start: (process) => started.push(process.name),
    wait: (service) => waitForService(service, { timeoutMs: 2_000, pollMs: 10 }),
  });
  await runtime.probed;
  assert.deepEqual(started, ["runtime"], "bootstrap must not run during runtime startup");
  runtime.state.ready = true;
  await startup;
  assert.deepEqual(started, ["runtime", "platform"]);
  assert.ok(runtime.state.probes >= 2, "HTTP readiness, not an open socket, admits the dependency");
});

test("failed runtime readiness never spawns Platform", { timeout: 5_000 }, async (t) => {
  const runtime = await runtimeFixture(t);
  const started = [];
  await assert.rejects(startProcesses([
    { name: "runtime" },
    { name: "platform", startAfter: runtime.service },
  ], {
    start: (process) => started.push(process.name),
    wait: (service) => waitForService(service, { timeoutMs: 50, pollMs: 10 }),
  }), (error) => {
    assert.match(error.message, /runtime gateway did not become ready/);
    assert.ok(error.details.includes(`Endpoint: ${runtime.service.url}`));
    assert.match(error.details.join("\n"), /HTTP 503/);
    return true;
  });
  assert.deepEqual(started, ["runtime"]);
});

test("setup before a process runs after its dependency is ready and can change its environment", async () => {
  const events = [];
  await startProcesses([
    { name: "runtime" },
    {
      name: "platform", env: { PATH: "/bin" }, startAfter: { name: "runtime gateway" },
      beforeStart: async (process) => { events.push("setup"); process.env.SEEDED = "true"; },
    },
  ], {
    start: (process) => events.push(`start ${process.name} ${process.env?.SEEDED ?? ""}`.trim()),
    wait: async (service) => { events.push(`ready ${service.name}`); },
  });
  assert.deepEqual(events, ["start runtime", "ready runtime gateway", "setup", "start platform true"]);
});

test("failed setup never starts its process", async () => {
  const started = [];
  await assert.rejects(startProcesses([
    { name: "runtime" },
    { name: "platform", beforeStart: async () => { throw new Error("vault setup failed"); } },
  ], { start: (process) => started.push(process.name), wait: async () => {} }), /vault setup failed/);
  assert.deepEqual(started, ["runtime"]);
});

test("stopping a dependency wait does not start the waiting process or report a timeout", async () => {
  let stopping = false;
  const started = [];
  await startProcesses([{ name: "platform", startAfter: { name: "runtime" } }], {
    start: (process) => started.push(process.name),
    wait: async (service) => {
      stopping = true;
      await waitForService(service, { isStopping: () => stopping });
    },
    isStopping: () => stopping,
  });
  assert.deepEqual(started, []);
});

test("readiness distinguishes a refused connection from an HTTP failure", { timeout: 5_000 }, async () => {
  const server = createServer();
  server.listen(0, "127.0.0.1");
  await once(server, "listening");
  const port = server.address().port;
  await new Promise((resolve) => server.close(resolve));
  await assert.rejects(waitForService({ name: "fixture", url: `http://127.0.0.1:${port}/health` }, {
    timeoutMs: 50, pollMs: 5,
  }), (error) => {
    assert.match(error.details.join("\n"), /Connection refused/);
    return true;
  });
});


for (const profile of ["runtime"]) {
  test(`${profile} preflights and waits for private HTTP API, public webhooks, and environment routes separately`, () => {
    const output = execFileSync(process.execPath, ["scripts/dev/stack.mjs", "--plan", "--no-envd", profile], {
      cwd: repoRoot, encoding: "utf8", env: { ...process.env, LIGHTSPEED_GATEWAY_BIND: "127.0.0.1:28080", LIGHTSPEED_PUBLIC_BIND: "127.0.0.1:28082", LIGHTSPEED_ENVIRONMENT_GATEWAY_BIND: "127.0.0.1:28083" },
    });
    assert.match(output, /^ready: runtime gateway -> http:\/\/127\.0\.0\.1:28080\/health$/m);
    assert.match(output, /^ready: runtime public -> http:\/\/127\.0\.0\.1:28082\/health$/m);
    assert.match(output, /^ready: environment gateway -> http:\/\/127\.0\.0\.1:28083\/health$/m);
  });
}

for (const profile of ["runtime"]) {
  test(`${profile} plans the shared development vault from .env keys without printing them`, () => {
    const plan = (env) => execFileSync(process.execPath, ["scripts/dev/stack.mjs", "--plan", "--no-envd", profile], {
      cwd: repoRoot, encoding: "utf8", env: { ...process.env, ...env },
    });
    const configured = plan({ OPENAI_API_KEY: "sk-plan-secret", ANTHROPIC_API_KEY: "set_your_anthropic_key" });
    assert.match(configured, /^development vault: development \(openai from \.env; startup removes any stored anthropic key\)$/m);
    assert.doesNotMatch(configured, /sk-plan-secret/);
    assert.match(plan({ OPENAI_API_KEY: "sk-a", ANTHROPIC_API_KEY: "sk-b" }), /^development vault: development \(openai, anthropic from \.env\)$/m);
    // Keys an earlier run stored are deleted, not left in use.
    assert.match(plan({ OPENAI_API_KEY: "", ANTHROPIC_API_KEY: "" }), /^development vault: development \(no keys from \.env; startup removes any stored openai or anthropic key\)$/m);
  });
}
