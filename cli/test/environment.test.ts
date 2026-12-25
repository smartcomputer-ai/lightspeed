import { chmod, writeFile } from "node:fs/promises";
import { join } from "node:path";
import { describe, expect, it } from "vitest";
import { environmentCommand } from "../src/commands/environment.js";
import { UsageError } from "../src/output.js";
import { run as runOffline, temporaryHome } from "./deployment.js";
import { commandRuntime, Refusal, UNIVERSE } from "./command-runtime.js";

type Json = Record<string, unknown>;
const view = (environmentId: string, fields: Json = {}) => ({ environmentId, displayName: "Build box", source: { type: "external", endpoint: "wss://env.example/ws" }, state: "open", status: "ready", stateChangedAtMs: 0, createdAtMs: 0, updatedAtMs: 0, ...fields });
const missingOption = { code: "commander.missingMandatoryOptionValue" };
const conflict = { code: "commander.conflictingOption" };
const invalid = { code: "commander.invalidArgument" };

describe("lists", () => {
  it("show tables for people and the response as JSON", async () => {
    const { calls, run, json } = await commandRuntime(environmentCommand, {
      "environments/agents/list": () => ({ agents: [{ agentId: "codex", displayName: "Codex CLI", driver: "acp" }] }), "environments/list": () => ({ environments: [view("env1", { state: "closed", status: "closed" })], nextAfter: "env1" }),
    });
    expect(await run("env", "agents", "devbox")).toBe("ID     NAME       DRIVER\ncodex  Codex CLI  acp\n");
    expect(await json("environments", "agents", "devbox")).toEqual({ agents: [{ agentId: "codex", displayName: "Codex CLI", driver: "acp" }] });
    expect(await run("environment", "list", "--provider", "incus", "--registration-key", "runners", "--include-closed", "--limit", "1", "--after", "env0", "--metadata", "team=build"))
      .toBe("ID    NAME       STATUS  STATE\nenv1  Build box  closed  closed\nMore environments: pass --after env1\n");
    expect(calls.at(-1)!.params).toEqual({ providerId: "incus", registrationKeyId: "runners", includeClosed: "true", limit: "1", after: "env0", metadata: { team: "build" } });
  });

  it("say so when they are empty", async () => {
    const { run } = await commandRuntime(environmentCommand, {
      "environments/list": () => ({}), "environments/agents/list": () => ({ agents: [] }), "environments/providers/list": () => ({ providers: [] }), "deployment/environment-providers/list": () => ({ providers: [] }),
      "environments/credentials/list": () => ({}), "environments/registration-keys/list": () => ({}),
    });
    for (const [args, text] of [
      [["list"], "No environments found."], [["agents", "env1"], "advertises no agents"], [["provider", "available"], "No environment providers are available to this universe."], [["provider", "list"], "No environment provider controllers configured."],
      [["templates", "list"], "No environment templates available."], [["credential", "list", "env1"], "No credentials bound"], [["registration-keys", "list"], "No environment registration keys found."],
    ] as const) expect(await run("environment", ...args)).toContain(text);
  });

  it("gather the templates of every provider unless one is named", async () => {
    const { calls, json } = await commandRuntime(environmentCommand, {
      "environments/providers/list": () => ({ providers: [{ providerId: "incus" }, { providerId: "kube" }] }), "environments/templates/list": ({ providerId }) => ({ templates: [{ templateId: "linux", providerId }] }),
    });
    expect(await json("environment", "templates", "list")).toEqual({ templates: [{ templateId: "linux", providerId: "incus" }, { templateId: "linux", providerId: "kube" }] });
    calls.length = 0;
    await json("environment", "template", "list", "--provider", "kube");
    expect(calls.map(({ operation, params }) => [operation, params])).toEqual([["environments/templates/list", { providerId: "kube" }]]);
  });

  it("lists the templates of the other providers when one is down", async () => {
    let up = true;
    const { runWith, json } = await commandRuntime(environmentCommand, {
      "environments/providers/list": () => ({ providers: [{ providerId: "incus" }, { providerId: "kube" }] }),
      "environments/templates/list": ({ providerId }) => { if (providerId === "kube" || !up) throw new Refusal(503, "unavailable", "no answer"); return { templates: [{ templateId: "linux", providerId }] }; },
    });
    const { out, err } = await runWith({}, "environment", "templates", "list");
    expect(out).toContain("linux");
    expect(err).toBe("Cannot list the templates of kube: no answer\n");
    await expect(json("environment", "template", "list", "--provider", "kube")).rejects.toThrow("no answer");
    up = false;
    await expect(json("environment", "template", "list")).rejects.toThrow("No provider answered.");
  });
});

describe("one environment", () => {
  it("is provisioned, registered or declared with the ID that was chosen", async () => {
    const { calls, run, json } = await commandRuntime(environmentCommand, {
      "environments/create": ({ environmentId }) => ({ environment: view(String(environmentId ?? "new"), { state: "provisioning" }) }), "environments/external/create": () => ({ environment: view("ext-box") }),
      "environments/registered/put": () => ({ environment: view("build-box"), created: true }), "environments/registered/release": () => ({ environment: view("build-box"), released: true }),
    });
    const create = ["environment", "create", "--provider", "incus", "--template", "linux-v1", "--request-id", "retry-1"];
    expect(await run(...create)).toMatch(/^Provisioning requested\. .*\nEnvironment id: new\n/);
    expect(await json(...create, "--id", "sandbox-1", "--metadata", "project=audit")).toMatchObject({ environmentId: "sandbox-1" });
    await run("environment", "register", "unix:///run/envd", "--request-id", "retry-1", "--id", "ext-box");
    expect(await run("environment", "declare", "build-box", "--key", "runners", "--registration-name", "runner-0", "--display-name", "Build box", "--metadata", "team=build")).toContain("\n\nDeclared. It is away until its daemon registers.\n");
    expect(await json("environment", "release", "build-box")).toMatchObject({ released: true });
    const requested = { providerId: "incus", templateId: "linux-v1", requestId: "retry-1" };
    expect(calls.map(({ params }) => params)).toEqual([
      requested, { ...requested, environmentId: "sandbox-1", metadata: { project: "audit" } }, { endpoint: "unix:///run/envd", requestId: "retry-1", environmentId: "ext-box" },
      { environmentId: "build-box", registrationKeyId: "runners", name: "runner-0", displayName: "Build box", metadata: { team: "build" } }, { environmentId: "build-box" },
    ]);
  });

  it("is changed, powered, opened to the outside and closed", async () => {
    const { calls, run } = await commandRuntime(environmentCommand, {
      "environments/update": () => ({ environment: view("env1") }), "environments/power/put": () => ({ environment: view("env1", { status: "paused" }) }), "environments/ingress/put": () => ({ environment: view("env1") }),
      "environments/close": ({ environmentId }) => ({ environment: view(String(environmentId), { state: environmentId === "env1" ? "closed" : "closing" }) }),
    });
    await run("environment", "update", "env1", "--display-name", "Build box");
    expect(await run("environment", "power", "env1", "paused")).toBe("Environment id: env1\nStatus: paused\n");
    await run("environment", "ingress", "env1", "--enable", "--access", "public");
    await run("environment", "ingress", "env1", "--disable");
    expect(calls.map(({ params }) => params)).toEqual([
      { environmentId: "env1", displayName: "Build box" }, { environmentId: "env1", power: "paused" }, { environmentId: "env1", enabled: true, access: "public" }, { environmentId: "env1", enabled: false },
    ]);
    expect(await run("environment", "close", "env1")).toBe("Closed env1.\n");
    expect(await run("environment", "close", "env2")).toContain("Closing env2;");
  });

  it("gets variables from a credential or a provider's key", async () => {
    const { calls, run } = await commandRuntime(environmentCommand, { "environments/credentials/bind": () => ({ credential: { envName: "TOKEN" } }), "environments/credentials/unbind": () => ({ credential: { envName: "TOKEN" } }) });
    const bind = ["environment", "credential", "bind", "env1", "--env-name", "TOKEN"];
    expect(await run(...bind, "--credential", "tracker", "--vault", "shared")).toBe("Env name: TOKEN\n");
    await run(...bind, "--provider-id", "openai");
    await run("environment", "credentials", "unbind", "env1", "--env-name", "TOKEN");
    expect(calls.map(({ params }) => params.source)).toEqual([{ type: "credential", credentialId: "tracker", vault: "shared" }, { type: "providerKey", providerId: "openai" }, undefined]);
    await expect(run(...bind)).rejects.toThrow("--credential or --provider-id");
    await expect(run(...bind, "--credential", "a", "--provider-id", "b")).rejects.toMatchObject(conflict);
  });

  it("refuses wrong flags before it sends anything", async () => {
    const { requests, run } = await commandRuntime(environmentCommand);
    for (const [args, error] of [
      [["register", "https://env.example", "--request-id", "r"], { message: "The address of the daemon must start with ws://, wss:// or unix://." }], [["register", "wss://env.example"], missingOption], [["create", "--provider", "incus"], missingOption],
      [["declare", "build-box"], missingOption], [["power", "env1", "off"], invalid], [["list", "--limit", "many"], invalid], [["read", ""], invalid], [["read", ".."], invalid], [["update", "env1", "--metadata", "a="], invalid],
      [["ingress", "env1", "--enable", "--disable"], conflict], [["ingress", "env1", "--enable", "--access", "everyone"], invalid], [["template", "read", "linux"], missingOption],
    ] as const) await expect(run("environment", ...args), args.join(" ")).rejects.toMatchObject(error);
    await expect(run("environment", "ingress", "env1")).rejects.toThrow(UsageError);
    expect(requests()).toBe(0);
  });
});

describe("the deployment's providers", () => {
  const PROVIDER = { providerId: "incus", controllerEndpoint: "wss://provider.example/control", hasCredential: true, createdAtMs: 1, updatedAtMs: 2 };
  const PUT = ["environment", "provider", "put", "incus", "--controller-endpoint", "wss://provider.example/control"];

  it("take their credential from a private file, a variable or standard input", async () => {
    const { calls, runWith } = await commandRuntime(environmentCommand, { "deployment/environment-providers/put": () => ({ provider: PROVIDER }) });
    const { dir } = await temporaryHome();
    const file = join(dir, "credential");
    await writeFile(file, "from-file\n", { mode: 0o600 });
    const outputs = [
      await runWith({}, ...PUT), await runWith({}, ...PUT, "--credential-file", file), await runWith({ env: { SECRET: "from-env" } }, ...PUT, "--credential-env", "SECRET"),
      await runWith({ stdin: "from-stdin\n" }, ...PUT, "--credential-stdin"), await runWith({}, ...PUT, "--clear-credential", "--display-name", "Incus", "--data-route-base", "wss://data"),
    ];
    const sent = { providerId: "incus", controllerEndpoint: "wss://provider.example/control" };
    expect(calls.map(({ params }) => params)).toEqual([
      sent, { ...sent, credential: "from-file" }, { ...sent, credential: "from-env" }, { ...sent, credential: "from-stdin" }, { ...sent, clearCredential: true, displayName: "Incus", dataRouteBase: "wss://data" },
    ]);
    expect(JSON.stringify(outputs)).not.toContain("from-");

    await chmod(file, 0o644);
    await expect(runWith({}, ...PUT, "--credential-file", file)).rejects.toThrow("Only you may read");
    await expect(runWith({}, ...PUT, "--credential-env", "UNSET")).rejects.toThrow("UNSET is not set");
    await expect(runWith({ stdin: " \n" }, ...PUT, "--credential-stdin")).rejects.toThrow("empty");
    await expect(runWith({}, ...PUT, "--credential-stdin", "--clear-credential")).rejects.toMatchObject(conflict);
    await expect(runWith({}, ...PUT, "--all-universes")).rejects.toMatchObject({ code: "commander.unknownOption" });
    expect(calls).toHaveLength(5);
  });

  it("need no universe, except to be bound to one", async () => {
    const { calls, run, runWith } = await commandRuntime(environmentCommand, {
      "deployment/environment-providers/read": () => ({ provider: PROVIDER }), "deployment/environment-providers/delete": () => ({ provider: PROVIDER }),
      "deployment/environment-providers/bindings/put": () => ({ binding: { providerId: "incus" } }), "deployment/environment-providers/bindings/delete": () => ({ binding: { providerId: "incus" } }),
    });
    const env = { LIGHTSPEED_UNIVERSE: "" };
    expect((await runWith({ env }, "environment", "provider", "read", "incus")).out).toContain("Has credential: true");
    expect((await runWith({ env }, "environment", "provider", "delete", "incus")).out).toContain("Deleted environment provider controller.\n");
    await expect(runWith({ env }, "environment", "binding", "put", "incus")).rejects.toThrow("No universe is selected");
    await run("environment", "binding", "put", "incus");
    expect(await run("environment", "bindings", "delete", "incus")).toBe("Deleted environment provider binding.\nProvider id: incus\n");
    expect(calls.slice(-2).map(({ params }) => params)).toEqual([{ universe: UNIVERSE, providerId: "incus" }, { universe: UNIVERSE, providerId: "incus" }]);
  });
});

describe("registration keys", () => {
  const KEY = { registrationKeyId: "runners", displayName: "Runners", identityMode: "persistent", declaredOnly: true };
  const respond = () => ({ registrationKey: KEY });

  it("are created with a policy, and show their secret once", async () => {
    const issue = () => ({ registrationKey: KEY, secret: "lsrk_issued" });
    const { calls, run, json } = await commandRuntime(environmentCommand, { "environments/registration-keys/create": issue, "environments/registration-keys/rotate": issue, "environments/registration-keys/update": respond });
    expect(await json("environment", "registration-key", "create", "--id", "runners", "--display-name", "Runners", "--declared-only")).toMatchObject({ secret: "lsrk_issued" });
    expect(calls[0]!.params).toEqual({ registrationKeyId: "runners", displayName: "Runners", identityMode: "persistent", declaredOnly: true });
    const before = Date.now();
    await run("environment", "registration-key", "create", "--display-name", "CI", "--mode", "ephemeral", "--max-active", "3", "--grace", "90s", "--expires-in", "7d");
    const { expiresAtMs, ...policy } = calls[1]!.params;
    expect(policy).toEqual({ displayName: "CI", identityMode: "ephemeral", maxActiveEnvironments: 3, ephemeralDisconnectGraceMs: 90_000 });
    expect(Number(expiresAtMs) - before - 604_800_000).toBeLessThan(60_000);
    expect(await run("environment", "registration-key", "rotate", "runners")).toContain("shown once, store it now):\n  lsrk_issued\n");
    await run("environment", "registration-key", "update", "runners", "--display-name", "Runners", "--offline-close-after", "12h");
    expect(calls.at(-1)!.params).toEqual({ registrationKeyId: "runners", displayName: "Runners", offlineCloseAfterMs: 43_200_000 });
    await expect(run("environment", "registration-key", "create")).rejects.toMatchObject(missingOption);
    await expect(run("environment", "registration-key", "create", "--display-name", "x", "--mode", "forever")).rejects.toMatchObject(invalid);
  });

  it("are declared with a secret that is never shown", async () => {
    const answers = [{ created: true, secretReplaced: false }, { created: false, secretReplaced: true }, { created: false, secretReplaced: false }];
    const { calls, runWith } = await commandRuntime(environmentCommand, { "environments/registration-keys/put": () => ({ registrationKey: KEY, ...answers.shift() }) });
    const put = ["environment", "registration-key", "put", "runners", "--display-name", "Runners"];
    const outputs = [await runWith({ env: { SECRET: " lsrk_a \n" } }, ...put, "--secret-env", "SECRET"), await runWith({ stdin: "lsrk_a\n" }, ...put, "--secret-stdin"), await runWith({ stdin: "lsrk_a" }, ...put, "--secret-stdin")];
    expect(calls.map(({ params }) => params.secret)).toEqual(["lsrk_a", "lsrk_a", "lsrk_a"]);
    expect(outputs.map(({ out }) => out.trimEnd().split("\n").at(-1))).toEqual(["Created with the supplied secret.", "Now answers to the supplied secret. The previous secret is retired.", "Already as declared."]);
    expect(JSON.stringify(outputs)).not.toContain("lsrk_a");
    await expect(runWith({}, ...put)).rejects.toThrow("Say where the secret comes from");
    await expect(runWith({}, ...put, "--secret-stdin", "--secret-env", "SECRET")).rejects.toMatchObject(conflict);
  });

  it("are revoked, with their environments if asked", async () => {
    const { calls, run } = await commandRuntime(environmentCommand, { "environments/registration-keys/revoke": () => ({ registrationKey: KEY, closedEnvironmentIds: ["env1"] }) });
    expect(await run("environment", "registration-key", "revoke", "runners", "--close-environments")).toMatch(/\nclosing env1\n$/);
    expect(calls[0]!.params).toEqual({ registrationKeyId: "runners", closeEnvironments: true });
  });

  it("get a new secret without a connection", async () => {
    expect(await runOffline(environmentCommand, ["environment", "registration-key", "generate-secret"], { env: {} })).toMatch(/^lsrk_[\w-]{43}\n$/);
  });
});
