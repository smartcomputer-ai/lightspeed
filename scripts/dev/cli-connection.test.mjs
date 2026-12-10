import assert from "node:assert/strict";
import { mkdtempSync, readFileSync, rmSync, statSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import path from "node:path";
import test from "node:test";
import { prepareCliConnection, processEnvironment } from "./cli-connection.mjs";

function fixture(t) {
  const root = mkdtempSync(path.join(tmpdir(), "lightspeed-connection-"));
  t.after(() => rmSync(root, { recursive: true, force: true }));
  const calls = [];
  const run = async (_name, _command, args) => { calls.push(args); return { stdout: "" }; };
  const env = { LIGHTSPEED_AUTH_MODE: "authenticated", LIGHTSPEED_API_URL: "http://127.0.0.1:18080/api/v1", LIGHTSPEED_PG_UNIVERSE_ID: "00000000-0000-0000-0000-000000000001" };
  return { root, env, run, calls };
}
const supplied = "lsr_supplied_012345678901234567890123456789";

test("tokens persist privately without any API-key provisioning", async t => {
  const f = fixture(t);
  const first = await prepareCliConnection({ ...f, full: true });
  const handoff = JSON.parse(readFileSync(first.handoff));
  assert.equal(handoff.credentialKind, "runtimeToken");
  assert.equal(handoff.serverKind, "runtime");
  const secret = readFileSync(handoff.credentialFile, "utf8");
  const platform = readFileSync(first.tokenEnvironment.LIGHTSPEED_PLATFORM_API_TOKEN_FILE, "utf8");
  assert.ok(secret.length >= 32);
  assert.notEqual(secret, platform);
  assert.equal(statSync(handoff.credentialFile).mode & 0o777, 0o600);
  assert.equal(statSync(path.dirname(handoff.credentialFile)).mode & 0o777, 0o700);
  assert.ok(!readFileSync(first.handoff, "utf8").includes(secret));
  const second = await prepareCliConnection({ ...f, full: true });
  assert.equal(readFileSync(handoff.credentialFile, "utf8"), secret);
  assert.equal(readFileSync(second.tokenEnvironment.LIGHTSPEED_PLATFORM_API_TOKEN_FILE, "utf8"), platform);
  assert.ok(f.calls.every(args => args.includes("universe") && !args.includes("api-key")));
});

test("supplied inline and mounted tokens become private files and can be replaced", async t => {
  const f = fixture(t);
  const mounted = path.join(f.root, "mounted");
  writeFileSync(mounted, supplied + "\n");
  const env = { ...f.env, LIGHTSPEED_API_TOKEN_CLI_FILE: mounted, LIGHTSPEED_PLATFORM_API_TOKEN: supplied + "platform" };
  const result = await prepareCliConnection({ ...f, env, full: true });
  assert.equal(readFileSync(result.tokenEnvironment.LIGHTSPEED_API_TOKEN_CLI_FILE, "utf8"), supplied);
  assert.equal(env.LIGHTSPEED_PLATFORM_API_TOKEN, undefined);
  const replacement = supplied + "replacement";
  await prepareCliConnection({ ...f, env: { ...f.env, LIGHTSPEED_API_TOKEN_CLI: replacement }, full: false });
  assert.equal(readFileSync(result.tokenEnvironment.LIGHTSPEED_API_TOKEN_CLI_FILE, "utf8"), replacement);
});

test("default token keeps its default name without a duplicate named token", async t => {
  const f = fixture(t);
  const env = { ...f.env, LIGHTSPEED_API_TOKEN: supplied };
  const result = await prepareCliConnection({ ...f, env, full: false });
  assert.equal(env.LIGHTSPEED_API_TOKEN, undefined);
  assert.equal(env.LIGHTSPEED_API_TOKEN_CLI_FILE, undefined);
  assert.equal(readFileSync(result.tokenEnvironment.LIGHTSPEED_API_TOKEN_FILE, "utf8"), supplied);
});

test("token bootstrap opt-out requires supplied or saved tokens", async t => {
  const f = fixture(t);
  await assert.rejects(prepareCliConnection({ ...f, full: false, noBootstrap: true }), /No cli runtime token/);
  await prepareCliConnection({ ...f, env: { ...f.env, LIGHTSPEED_API_TOKEN_CLI: supplied }, full: false, noBootstrap: true });
  await prepareCliConnection({ ...f, full: false, noBootstrap: true });
  await assert.rejects(prepareCliConnection({ ...f, full: true, noBootstrap: true }), /No platform runtime token/);
});

test("ambiguous and short configured tokens fail without printing secrets", async t => {
  const f = fixture(t);
  await assert.rejects(prepareCliConnection({ ...f, env: { ...f.env, LIGHTSPEED_API_TOKEN_CLI: supplied, LIGHTSPEED_API_TOKEN_CLI_FILE: "ignored" } }), /not both/);
  await assert.rejects(prepareCliConnection({ ...f, env: { ...f.env, LIGHTSPEED_API_TOKEN_CLI: "short" } }), /at least 32/);
});

test("single mode writes a credential-free handoff with its selected universe", async t => {
  const f = fixture(t);
  const result = await prepareCliConnection({ ...f, env: { ...f.env, LIGHTSPEED_AUTH_MODE: "single" }, full: false });
  const handoff = JSON.parse(readFileSync(result.handoff));
  assert.equal(handoff.single, true);
  assert.equal(handoff.credentialFile, undefined);
  assert.equal(handoff.credentialKind, "none");
  assert.equal(handoff.serverKind, "runtime");
  assert.equal(handoff.universe, f.env.LIGHTSPEED_PG_UNIVERSE_ID);
  assert.deepEqual(result.tokenEnvironment, {});
});

const modelEnv = { LIGHTSPEED_AUTH_MODE: "authenticated", LIGHTSPEED_PLATFORM_API_TOKEN: "lsr_fixture_01234567890123456789012", LIGHTSPEED_API_URL: "http://localhost/api/v1", LIGHTSPEED_PG_UNIVERSE_ID: "development" };

// A runtime holding one universe's model defaults, refusing a stale revision.
function modelRuntime({ revision = 0, conflictOn, initial = {} } = {}) {
  const calls = [];
  let defaults = { revision, agentRun: null, speechToText: null, ...initial };
  const fetch = async (url, init) => {
    const pathname = new URL(url).pathname;
    const params = init.body ? JSON.parse(init.body) : undefined;
    calls.push({ method: init.method, path: pathname, params, headers: init.headers, redirect: init.redirect });
    if (init.method === "GET") return Response.json({ defaults });
    const slot = pathname.split("/").at(-1);
    if (slot === conflictOn || params.expectedRevision !== defaults.revision) return Response.json({ kind: "conflict" }, { status: 409 });
    defaults = { ...defaults, [slot]: params.model, revision: defaults.revision + 1 };
    return Response.json({ defaults });
  };
  return { calls, fetch, defaults: () => defaults };
}

test("model seeding follows .env while the defaults are still the launcher's, and leaves a chosen default alone", async () => {
  const { seedDevelopmentModelDefaults, DEVELOPMENT_DEFAULT_MODELS } = await import("./cli-connection.mjs");
  const env = { ...modelEnv, ANTHROPIC_API_KEY: "sk-anthropic" };
  // The OpenAI key was removed from .env: the launcher's OpenAI defaults give way.
  const switched = modelRuntime({ revision: 2, initial: DEVELOPMENT_DEFAULT_MODELS.openai });
  assert.equal(await seedDevelopmentModelDefaults({ env, fetch: switched.fetch }), "anthropic");
  assert.deepEqual(switched.defaults(), { revision: 4, agentRun: DEVELOPMENT_DEFAULT_MODELS.anthropic.agentRun, speechToText: null });
  // Already right: nothing is written.
  const current = modelRuntime({ revision: 4, initial: { agentRun: DEVELOPMENT_DEFAULT_MODELS.anthropic.agentRun } });
  assert.equal(await seedDevelopmentModelDefaults({ env, fetch: current.fetch }), undefined);
  assert.deepEqual(current.calls.map(call => call.method), ["GET"]);
  // Someone chose another model: it stays.
  const chosen = modelRuntime({ revision: 5, initial: { agentRun: { providerId: "openai", apiKind: "openai:responses", model: "gpt-6.2-mini" } } });
  assert.equal(await seedDevelopmentModelDefaults({ env, fetch: chosen.fetch }), undefined);
  assert.deepEqual(chosen.calls.map(call => call.method), ["GET"]);
});

test("model seeding sets an untouched development universe's defaults from the OpenAI key", async () => {
  const { seedDevelopmentModelDefaults } = await import("./cli-connection.mjs");
  const runtime = modelRuntime();
  const provider = await seedDevelopmentModelDefaults({ env: { ...modelEnv, OPENAI_API_KEY: "sk-openai", ANTHROPIC_API_KEY: "sk-anthropic" }, fetch: runtime.fetch });
  assert.equal(provider, "openai");
  assert.deepEqual(runtime.calls.map(call => [call.method, call.path]), [
    ["GET", "/api/v1/universes/development/model-defaults"],
    ["PUT", "/api/v1/universes/development/model-defaults/agentRun"],
    ["PUT", "/api/v1/universes/development/model-defaults/speechToText"],
  ]);
  for (const call of runtime.calls) {
    assert.equal(call.headers.authorization, "Bearer lsr_fixture_01234567890123456789012");
    assert.equal(call.headers["x-lightspeed-universe"], undefined);
    assert.equal(call.redirect, "error");
  }
  assert.deepEqual(runtime.calls.slice(1).map(call => call.params.expectedRevision), [0, 1]);
  assert.equal(runtime.calls[1].params.slot, undefined, "the slot belongs in the resource URL");
  assert.deepEqual(runtime.defaults(), {
    revision: 2,
    agentRun: { providerId: "openai", apiKind: "openai:responses", model: "gpt-6.2-sol" },
    speechToText: { providerId: "openai", apiKind: "openai:audio-transcriptions", model: "gpt-transcribe" },
  });
  assert.doesNotMatch(JSON.stringify(runtime.calls), /sk-openai|sk-anthropic/);
});

test("model seeding falls back to Anthropic without an OpenAI key", async () => {
  const { seedDevelopmentModelDefaults } = await import("./cli-connection.mjs");
  const runtime = modelRuntime();
  const provider = await seedDevelopmentModelDefaults({ env: { ...modelEnv, OPENAI_API_KEY: "set_your_openai_key", ANTHROPIC_API_KEY: "sk-anthropic" }, fetch: runtime.fetch });
  assert.equal(provider, "anthropic");
  assert.deepEqual(runtime.defaults(), { revision: 1, agentRun: { providerId: "anthropic", apiKind: "anthropic:messages", model: "claude-sonnet-5-5" }, speechToText: null });
});

test("model seeding leaves changed or cleared defaults, and a concurrent update, alone", async () => {
  const { seedDevelopmentModelDefaults } = await import("./cli-connection.mjs");
  const env = { ...modelEnv, OPENAI_API_KEY: "sk-openai" };
  const touched = modelRuntime({ revision: 3 });
  assert.equal(await seedDevelopmentModelDefaults({ env, fetch: touched.fetch }), undefined);
  assert.deepEqual(touched.calls.map(call => call.method), ["GET"]);
  const raced = modelRuntime({ conflictOn: "agentRun" });
  assert.equal(await seedDevelopmentModelDefaults({ env, fetch: raced.fetch }), undefined);
  assert.deepEqual(raced.calls.map(call => call.method), ["GET", "PUT"]);
});

test("model seeding sends nothing without a model key, and no authority headers in single mode", async () => {
  const { seedDevelopmentModelDefaults } = await import("./cli-connection.mjs");
  const none = modelRuntime();
  assert.equal(await seedDevelopmentModelDefaults({ env: { ...modelEnv, OPENAI_API_KEY: "", ANTHROPIC_API_KEY: " " }, fetch: none.fetch }), undefined);
  assert.deepEqual(none.calls, []);
  const single = modelRuntime();
  const env = { LIGHTSPEED_AUTH_MODE: "single", LIGHTSPEED_API_URL: "http://localhost/api/v1", LIGHTSPEED_PG_UNIVERSE_ID: "development", ANTHROPIC_API_KEY: "sk-anthropic" };
  assert.equal(await seedDevelopmentModelDefaults({ env, fetch: single.fetch }), "anthropic");
  assert.ok(single.calls.every(call => call.headers.authorization === undefined && call.headers["x-lightspeed-universe"] === undefined));
});

const vaultEnv = { LIGHTSPEED_AUTH_MODE: "authenticated", LIGHTSPEED_PLATFORM_API_TOKEN: "lsr_fixture_01234567890123456789012", LIGHTSPEED_API_URL: "http://localhost/api/v1/", LIGHTSPEED_PG_UNIVERSE_ID: "00000000-0000-0000-0000-000000000001" };
const sharedVault = "6c696768-7473-4065-8064-0000000000a1";

function vaultRuntime({ create = () => Response.json({ created: true, vault: {} }, { status: 201 }), shared = [], stored = [] } = {}) {
  const calls = [];
  const fetch = async (url, init) => {
    const call = { method: init.method, path: new URL(url).pathname, params: init.body ? JSON.parse(init.body) : undefined };
    calls.push(call);
    assert.equal(init.headers.authorization, `Bearer ${vaultEnv.LIGHTSPEED_PLATFORM_API_TOKEN}`);
    assert.equal(init.headers["x-lightspeed-universe"], undefined);
    assert.equal(init.redirect, "error");
    if (call.path === "/api/v1/vaults") return create();
    if (call.method === "DELETE") {
      const providerId = call.path.split("/").at(-1);
      return stored.includes(providerId) ? Response.json({}) : Response.json({ kind: "notFound" }, { status: 404 });
    }
    if (call.path.endsWith("/vaults") && call.method === "GET") {
      return Response.json({ vaults: [{ vaultId: vaultEnv.LIGHTSPEED_PG_UNIVERSE_ID, position: 0, own: true }, ...shared] });
    }
    return Response.json({});
  };
  return { calls, fetch };
}

test("vault seeding stores configured .env keys in the shared development vault and attaches it", async () => {
  const { seedDevelopmentVault } = await import("./cli-connection.mjs");
  const runtime = vaultRuntime({ shared: [{ vaultId: sharedVault, position: 1, own: false, handle: "team-keys" }] });
  const env = { ...vaultEnv, OPENAI_API_KEY: " sk-openai ", ANTHROPIC_API_KEY: "set_your_anthropic_key" };
  assert.deepEqual(await seedDevelopmentVault({ env, fetch: runtime.fetch }), { seeded: true, removed: [] });
  assert.deepEqual(runtime.calls, [
    { method: "DELETE", path: "/api/v1/vaults/development/providers/anthropic", params: undefined },
    { method: "POST", path: "/api/v1/vaults", params: { handle: "development", displayName: "Development" } },
    { method: "PUT", path: "/api/v1/vaults/development/providers/openai", params: { config: { type: "modelApiKey" }, secret: "sk-openai" } },
    { method: "GET", path: "/api/v1/universes/00000000-0000-0000-0000-000000000001/vaults", params: undefined },
    { method: "PUT", path: "/api/v1/universes/00000000-0000-0000-0000-000000000001/vaults", params: { vaults: [sharedVault, "development"] } },
  ]);
});

test("vault seeding reuses an existing vault and leaves an attached universe untouched", async () => {
  const { seedDevelopmentVault } = await import("./cli-connection.mjs");
  const runtime = vaultRuntime({
    create: () => Response.json({ kind: "conflict" }, { status: 409 }),
    shared: [{ vaultId: sharedVault, position: 1, own: false, handle: "development" }],
  });
  const env = { ...vaultEnv, OPENAI_API_KEY: "sk-openai", ANTHROPIC_API_KEY: "sk-anthropic" };
  assert.deepEqual(await seedDevelopmentVault({ env, fetch: runtime.fetch }), { seeded: true, removed: [] });
  assert.deepEqual(runtime.calls.map(call => [call.method, call.path]), [
    ["POST", "/api/v1/vaults"],
    ["PUT", "/api/v1/vaults/development/providers/openai"],
    ["PUT", "/api/v1/vaults/development/providers/anthropic"],
    ["GET", "/api/v1/universes/00000000-0000-0000-0000-000000000001/vaults"],
  ]);
});

test("vault seeding does nothing without a runtime credential", async () => {
  const { seedDevelopmentVault } = await import("./cli-connection.mjs");
  const fetch = async () => assert.fail("no request expected");
  const { LIGHTSPEED_PLATFORM_API_TOKEN: _, ...withoutToken } = vaultEnv;
  assert.deepEqual(await seedDevelopmentVault({ env: { ...withoutToken, OPENAI_API_KEY: "sk-openai" }, fetch }), { seeded: false, removed: [] });
  assert.deepEqual(await seedDevelopmentVault({ env: withoutToken, fetch }), { seeded: false, removed: [] });
});

test("vault seeding deletes the stored keys .env no longer sets, even when none remain", async () => {
  const { seedDevelopmentVault } = await import("./cli-connection.mjs");
  // An earlier run stored both keys; both are now blank or placeholders.
  const runtime = vaultRuntime({ stored: ["openai", "anthropic"] });
  const env = { ...vaultEnv, OPENAI_API_KEY: "", ANTHROPIC_API_KEY: "set_your_key" };
  assert.deepEqual(await seedDevelopmentVault({ env, fetch: runtime.fetch }), { seeded: false, removed: ["openai", "anthropic"] });
  assert.deepEqual(runtime.calls.map(call => [call.method, call.path]), [
    ["DELETE", "/api/v1/vaults/development/providers/openai"],
    ["DELETE", "/api/v1/vaults/development/providers/anthropic"],
  ]);

  // One key removed: it goes, the other is refreshed. A key never stored
  // (404) is not reported as removed.
  const partial = vaultRuntime({ stored: ["anthropic"], shared: [{ vaultId: sharedVault, position: 1, own: false, handle: "development" }] });
  assert.deepEqual(
    await seedDevelopmentVault({ env: { ...vaultEnv, OPENAI_API_KEY: "sk-openai" }, fetch: partial.fetch }),
    { seeded: true, removed: ["anthropic"] },
  );
  assert.deepEqual(partial.calls.map(call => [call.method, call.path]), [
    ["DELETE", "/api/v1/vaults/development/providers/anthropic"],
    ["POST", "/api/v1/vaults"],
    ["PUT", "/api/v1/vaults/development/providers/openai"],
    ["GET", "/api/v1/universes/00000000-0000-0000-0000-000000000001/vaults"],
  ]);
  const missing = vaultRuntime();
  assert.deepEqual(await seedDevelopmentVault({ env, fetch: missing.fetch }), { seeded: false, removed: [] });
});

test("a failed key removal stops startup", async () => {
  const { seedDevelopmentVault } = await import("./cli-connection.mjs");
  await assert.rejects(
    seedDevelopmentVault({ env: vaultEnv, fetch: async () => Response.json({ kind: "internal" }, { status: 500 }) }),
    /removing the openai key \(HTTP 500\)/,
  );
});

test("single-mode vault seeding sends no authority header", async () => {
  const { seedDevelopmentVault } = await import("./cli-connection.mjs");
  const methods = [];
  await seedDevelopmentVault({
    env: { LIGHTSPEED_AUTH_MODE: "single", LIGHTSPEED_API_URL: "http://localhost/api/v1", LIGHTSPEED_PG_UNIVERSE_ID: "development", ANTHROPIC_API_KEY: "sk-anthropic" },
    fetch: async (url, init) => {
      assert.equal(init.headers.authorization, undefined);
      methods.push(`${init.method} ${new URL(url).pathname}`);
      if (init.method === "DELETE") return Response.json({ kind: "notFound" }, { status: 404 });
      return init.method === "GET" ? Response.json({ vaults: [] }) : Response.json({});
    },
  });
  assert.deepEqual(methods, [
    "DELETE /api/v1/vaults/development/providers/openai",
    "POST /api/v1/vaults",
    "PUT /api/v1/vaults/development/providers/anthropic",
    "GET /api/v1/universes/development/vaults",
    "PUT /api/v1/universes/development/vaults",
  ]);
});

test("a failed vault step stops startup without printing the key", async () => {
  const { seedDevelopmentVault } = await import("./cli-connection.mjs");
  const env = { ...vaultEnv, OPENAI_API_KEY: "sk-secret-openai" };
  await assert.rejects(seedDevelopmentVault({ env, fetch: async (url, init) => init.method === "DELETE"
    ? Response.json({ kind: "notFound" }, { status: 404 })
    : new URL(url).pathname === "/api/v1/vaults"
      ? Response.json({ vault: {}, created: false })
      : Response.json({ kind: "internal" }, { status: 500 }) }), error => {
    assert.match(error.message, /storing the openai key \(HTTP 500\)/);
    assert.ok(!error.message.includes("sk-secret-openai"));
    return true;
  });
  await assert.rejects(seedDevelopmentVault({ env, fetch: async (_url, init) => init.method === "DELETE"
    ? Response.json({ kind: "notFound" }, { status: 404 })
    : Response.json({}, { status: 403 }) }), /creating the vault \(HTTP 403\)/);
});

test("no launched process inherits model provider keys", () => {
  const env = { PATH: "/bin", OPENAI_API_KEY: "sk-openai", ANTHROPIC_API_KEY: "sk-anthropic" };
  for (const role of ["runtime", "envd", "platform", "web", "configurator"]) {
    assert.deepEqual(processEnvironment(env, role), { PATH: "/bin" });
  }
  assert.equal(env.OPENAI_API_KEY, "sk-openai", "the supervisor keeps them to seed the development vault");
});


test("only trusted runtime and Platform processes inherit their API token sources", () => {
  const env = { PATH: "/bin", LIGHTSPEED_API_TOKEN: supplied, LIGHTSPEED_API_TOKEN_OPERATOR_FILE: "/operator", LIGHTSPEED_PLATFORM_API_TOKEN_FILE: "/platform" };
  for (const role of ["envd", "web", "demo", "docs", "configurator", "connectors"]) {
    assert.deepEqual(processEnvironment(env, role), { PATH: "/bin" });
  }
  assert.deepEqual(processEnvironment(env, "runtime"), { PATH: "/bin", LIGHTSPEED_API_TOKEN: supplied, LIGHTSPEED_API_TOKEN_OPERATOR_FILE: "/operator" });
  assert.deepEqual(processEnvironment(env, "platform"), { PATH: "/bin", LIGHTSPEED_PLATFORM_API_TOKEN_FILE: "/platform" });
  assert.equal(env.LIGHTSPEED_API_TOKEN, supplied, "the supervisor retains its configuration");
});


for (const source of ["inline", "mounted", "saved"]) {
  test(`${source} token validation never trims invalid whitespace or non-ASCII characters`, async t => {
    const invalid = [" " + supplied, supplied + " ", supplied + "\t", supplied + "\r", supplied + "é", supplied + "\u007f", supplied + "\n\n", supplied + "\r\n\r\n"];
    if (source === "inline") invalid.push(supplied + "\n", supplied + "\r\n");
    for (const secret of invalid) {
      const f = fixture(t);
      const env = { ...f.env };
      if (source === "inline") env.LIGHTSPEED_API_TOKEN_CLI = secret;
      else if (source === "mounted") {
        const file = path.join(f.root, "mounted");
        writeFileSync(file, secret);
        env.LIGHTSPEED_API_TOKEN_CLI_FILE = file;
      } else {
        const first = await prepareCliConnection({ ...f, env: { ...f.env }, full: false });
        writeFileSync(first.tokenEnvironment.LIGHTSPEED_API_TOKEN_CLI_FILE, secret);
      }
      await assert.rejects(prepareCliConnection({ ...f, env, full: false }), error => {
        assert.match(error.message, /printable ASCII characters without whitespace/);
        assert.ok(!error.message.includes(supplied), "secret values never appear in errors");
        return true;
      });
    }
  });
}

for (const ending of ["", "\n", "\r\n"]) {
  test(`mounted and saved tokens accept exactly one optional ${JSON.stringify(ending)} terminator`, async t => {
    const f = fixture(t);
    const file = path.join(f.root, "mounted");
    writeFileSync(file, supplied + ending);
    const first = await prepareCliConnection({ ...f, env: { ...f.env, LIGHTSPEED_API_TOKEN_CLI_FILE: file }, full: false });
    const saved = first.tokenEnvironment.LIGHTSPEED_API_TOKEN_CLI_FILE;
    assert.equal(readFileSync(saved, "utf8"), supplied);
    writeFileSync(saved, supplied + ending);
    await prepareCliConnection({ ...f, env: { ...f.env }, full: false });
    assert.equal(readFileSync(saved, "utf8"), supplied);
  });
}

test("every configured token source rejects simultaneous inline and file settings", async t => {
  for (const name of ["LIGHTSPEED_API_TOKEN", "LIGHTSPEED_API_TOKEN_CLI", "LIGHTSPEED_API_TOKEN_PLATFORM", "LIGHTSPEED_PLATFORM_API_TOKEN"]) {
    const f = fixture(t);
    await assert.rejects(prepareCliConnection({ ...f, env: { ...f.env, [name]: supplied, [`${name}_FILE`]: "unused" }, full: true }), /not both/);
  }
});


for (const runtimeName of ["LIGHTSPEED_API_TOKEN", "LIGHTSPEED_API_TOKEN_CLI"]) {
  test(`Platform reuses the ${runtimeName} identity when both use one secret`, async t => {
    const f = fixture(t);
    const env = { ...f.env, [runtimeName]: supplied, LIGHTSPEED_PLATFORM_API_TOKEN: supplied };
    const first = await prepareCliConnection({ ...f, env, full: true });
    const expectedName = `${runtimeName}_FILE`;
    assert.equal(readFileSync(first.tokenEnvironment[expectedName], "utf8"), supplied);
    assert.equal(readFileSync(first.tokenEnvironment.LIGHTSPEED_PLATFORM_API_TOKEN_FILE, "utf8"), supplied);
    assert.deepEqual(Object.keys(processEnvironment(env, "runtime")).filter(name => /^LIGHTSPEED_API_TOKEN(?:_|$)/.test(name)), [expectedName]);
    assert.equal(first.tokenEnvironment.LIGHTSPEED_API_TOKEN_PLATFORM_FILE, undefined);
    const restarted = await prepareCliConnection({ ...f, env, full: true });
    assert.equal(restarted.tokenEnvironment.LIGHTSPEED_API_TOKEN_PLATFORM_FILE, undefined);
    assert.deepEqual(Object.keys(processEnvironment(env, "runtime")).filter(name => /^LIGHTSPEED_API_TOKEN(?:_|$)/.test(name)), [expectedName]);
  });
}

test("matching explicit named CLI and Platform tokens keep only the CLI runtime identity", async t => {
  const f = fixture(t);
  const env = { ...f.env, LIGHTSPEED_API_TOKEN_CLI: supplied, LIGHTSPEED_API_TOKEN_PLATFORM: supplied };
  await prepareCliConnection({ ...f, env, full: true });
  assert.equal(env.LIGHTSPEED_API_TOKEN_PLATFORM, undefined);
  assert.equal(env.LIGHTSPEED_API_TOKEN_PLATFORM_FILE, undefined);
  assert.equal(readFileSync(env.LIGHTSPEED_API_TOKEN_CLI_FILE, "utf8"), supplied);
  assert.equal(readFileSync(env.LIGHTSPEED_PLATFORM_API_TOKEN_FILE, "utf8"), supplied);
});


test("Platform can reuse the default token while the CLI has a different named token", async t => {
  const f = fixture(t);
  const env = { ...f.env, LIGHTSPEED_API_TOKEN: supplied, LIGHTSPEED_API_TOKEN_CLI: supplied + "cli", LIGHTSPEED_PLATFORM_API_TOKEN: supplied };
  await prepareCliConnection({ ...f, env, full: true });
  assert.equal(env.LIGHTSPEED_API_TOKEN, supplied);
  assert.equal(env.LIGHTSPEED_API_TOKEN_PLATFORM_FILE, undefined);
  assert.equal(readFileSync(env.LIGHTSPEED_PLATFORM_API_TOKEN_FILE, "utf8"), supplied);
  assert.equal(readFileSync(env.LIGHTSPEED_API_TOKEN_CLI_FILE, "utf8"), supplied + "cli");
});
