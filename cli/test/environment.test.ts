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
      "environments/variables/list": () => ({ variables: [] }), "environments/registration-keys/list": () => ({}),
    });
    for (const [args, text] of [
      [["list"], "No environments found."], [["agents", "env1"], "advertises no agents"], [["provider", "available"], "No environment providers are available to this universe."], [["provider", "list"], "No environment provider controllers configured."],
      [["templates", "list"], "No environment templates available."], [["variable", "list", "env1"], "This environment has no variables."], [["registration-keys", "list"], "No environment registration keys found."],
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

  it("starts with plain variables and a restricted network", async () => {
    const { calls, run } = await commandRuntime(environmentCommand, { "environments/create": () => ({ environment: view("new", { state: "provisioning" }) }) });
    const create = ["environment", "create", "--provider", "kube", "--template", "linux", "--request-id", "r"];
    await run(...create, "--variable", "AWS_REGION=eu-central-1", "--variable", "FLAGS=a=b", "--restrict-network", "--allow", "ledger=10.20.0.5:5432,5433", "--allow", "web=*.example.com", "--allow", "six=[fd00::5]:443", "--allow", "range=fd00::/8", "--allow", "bracketed=[fd00::6]");
    expect(await run(...create, "--allow", "web=example.com")).toContain("Its network is open");
    expect(await run(...create)).not.toContain("network");
    const requested = { providerId: "kube", templateId: "linux", requestId: "r" };
    expect(calls.map(({ params }) => params)).toEqual([
      {
        ...requested, variables: { AWS_REGION: { source: { type: "value", value: "eu-central-1" } }, FLAGS: { source: { type: "value", value: "a=b" } } },
        network: { access: "restricted", destinations: { ledger: { host: "10.20.0.5", ports: [5432, 5433] }, web: { host: "*.example.com" }, six: { host: "fd00::5", ports: [443] }, range: { host: "fd00::/8" }, bracketed: { host: "fd00::6" } } },
      },
      { ...requested, network: { access: "open", destinations: { web: { host: "example.com" } } } }, requested,
    ]);
    for (const wrong of [["db"], ["=host"], ["db="], ["db=host:"], ["db=host:0"], ["db=host:65536"], ["db=host:5432,"], ["db=[fd00::5"], ["db=a", "--allow", "db=b"]])
      await expect(run(...create, "--allow", ...wrong), wrong.join(" ")).rejects.toMatchObject(invalid);
    expect(calls).toHaveLength(3);
  });

  it("gets variables from plain text, a credential or a provider's key", async () => {
    const variable = { environmentId: "env1", name: "TOKEN", source: { type: "credential", credentialId: "tracker" }, createdAtMs: 0, updatedAtMs: 0 };
    const { calls, run, json } = await commandRuntime(environmentCommand, {
      "environments/variables/put": () => ({ variables: [variable] }), "environments/variables/delete": () => ({ variable }),
      "environments/variables/list": () => ({ variables: [
        { ...variable, name: "CA_FILE", as: "file", source: { type: "credential", credentialId: "company-ca" }, problem: "credential company-ca has expired" },
        { ...variable, name: "LONG", source: { type: "value", value: `a\n${"b".repeat(60)}` }, description: "Search path" }, { ...variable, name: "OPENAI_API_KEY", source: { type: "providerKey", providerId: "model:openai" } },
      ] }),
    });
    const set = ["environment", "variable", "set", "env1", "TOKEN"];
    expect(await run(...set, "--credential", "tracker", "--vault", "shared", "--as", "file", "--description", "Tracker login", "--create-only")).toContain("Name: TOKEN\n");
    await run(...set, "--provider-id", "openai");
    await run(...set, "--value", "");
    expect(calls.map(({ params }) => params)).toEqual([
      { environmentId: "env1", variables: { TOKEN: { source: { type: "credential", credentialId: "tracker", vault: "shared" }, as: "file", description: "Tracker login" } }, createOnly: true },
      { environmentId: "env1", variables: { TOKEN: { source: { type: "providerKey", providerId: "openai" } } } }, { environmentId: "env1", variables: { TOKEN: { source: { type: "value", value: "" } } } },
    ]);
    expect(await run("environment", "variables", "list", "env1")).toBe([
      "NAME            FROM                                              DESCRIPTION  PROBLEM",
      "CA_FILE         credential company-ca (as file)                   —            credential company-ca has expired",
      `LONG            value a\\n${"b".repeat(38)}…  Search path  —`, "OPENAI_API_KEY  provider model:openai                             —            —", "",
    ].join("\n"));
    expect(await run("environment", "variable", "delete", "env1", "TOKEN")).toBe("Deleted TOKEN. Running programs keep what they have.\n");
    expect(calls.at(-1)!.params).toEqual({ environmentId: "env1", name: "TOKEN" });
    expect(await json("environment", "variable", "delete", "env1", "TOKEN")).toEqual({ variable });
    await expect(run(...set)).rejects.toThrow(UsageError);
    for (const two of [["--credential", "a", "--provider-id", "b"], ["--value", "a", "--credential", "b"], ["--value", "a", "--provider-id", "b"], ["--value", "a", "--vault", "b"]]) await expect(run(...set, ...two), two.join(" ")).rejects.toMatchObject(conflict);
    await expect(run(...set, "--value", "a", "--as", "hidden")).rejects.toMatchObject(invalid);
  });

  it("starts with workspaces in folders of its own", async () => {
    const { calls, run } = await commandRuntime(environmentCommand, { "environments/create": () => ({ environment: view("new", { state: "provisioning" }) }) });
    const create = ["environment", "create", "--provider", "kube", "--template", "linux", "--request-id", "r"];
    await run(...create, "--workspace", "handbook", "--workspace", "scripts=/srv/a=b", "--edit-workspace", "skills=library");
    expect(calls.map(({ params }) => params)).toEqual([{
      providerId: "kube", templateId: "linux", requestId: "r",
      workspaces: { handbook: { access: "read" }, scripts: { access: "read", path: "/srv/a=b" }, skills: { access: "edit", path: "library" } },
    }]);
    await expect(run(...create, "--workspace", "skills", "--edit-workspace", "skills")).rejects.toThrow(UsageError);
    for (const wrong of [["=folder"], ["docs="], [""], ["docs", "--workspace", "docs=other"]]) await expect(run(...create, "--workspace", ...wrong), wrong.join(" ")).rejects.toMatchObject(invalid);
    expect(calls).toHaveLength(1);
  });

  it("gets workspaces connected, and says what is not the same on both sides", async () => {
    const connection = (workspaceId: string, sync: Json, fields: Json = {}) => ({ environmentId: "env1", workspaceId, access: "read", path: workspaceId, limits: {}, createdAtMs: 0, updatedAtMs: 0, sync: { sinceMs: 0, ...sync }, ...fields });
    const skills = connection("skills", {
      status: "upToDate", revision: 12, leftBehind: [{ path: ".venv", files: 12_431, reason: "generated" }, { path: "data", files: 5_000, filesTruncated: true, reason: "tooManyNew" }, { path: "current", files: 1, reason: "notAFile" }],
      refused: [{ path: "aux.md", message: "Windows does not allow this name" }],
    }, { access: "edit", folderPath: "/home/agent/skills" });
    const { calls, run, json } = await commandRuntime(environmentCommand, {
      "environments/workspaces/put": () => ({ workspaces: [connection("skills", { status: "syncing" }, { access: "edit" })] }), "environments/workspaces/delete": () => ({ workspace: skills }),
      "environments/workspaces/list": ({ environmentId }) => ({ workspaces: environmentId === "empty" ? [] : [connection("handbook", { status: "waiting", message: "the machine is asleep" }), skills] }),
    });
    const connect = ["environment", "workspace", "connect", "env1", "skills"];
    expect(await run(...connect, "--access", "edit", "--path", "/srv/skills", "--description", "Skills of the team", "--exclude", "*.log", "--exclude", "!keep.log", "--max-new-files", "20000", "--create-only"))
      .toBe("WORKSPACE  FOLDER  ACCESS  STATE    SINCE                     REVISION\nskills     skills  edit    syncing  1970-01-01T00:00:00.000Z  —\n");
    await run(...connect);
    expect(calls.map(({ params }) => params)).toEqual([
      { environmentId: "env1", createOnly: true, workspaces: { skills: { access: "edit", path: "/srv/skills", description: "Skills of the team", patterns: ["*.log", "!keep.log"], limits: { maxNewFiles: 20_000 } } } },
      { environmentId: "env1", workspaces: { skills: { access: "read" } } },
    ]);
    expect(await run("environment", "workspaces", "list", "env1")).toBe([
      "WORKSPACE  FOLDER              ACCESS  STATE       SINCE                     REVISION  REASON",
      "handbook   handbook            read    waiting     1970-01-01T00:00:00.000Z  —         the machine is asleep",
      "skills     /home/agent/skills  edit    up to date  1970-01-01T00:00:00.000Z  12        —",
      "", "Only on the machine, not saved in skills:", "  .venv: 12,431 files (generated by a program)",
      "  data: more than 5,000 files (too many new files at once; exclude them, or let them through with --exclude '!pattern' or a higher limit)", "  current: 1 file (a link or a device)",
      "", "Files of skills that the machine could not take:", "  aux.md: Windows does not allow this name", "",
    ].join("\n"));
    expect(await run("environment", "workspace", "list", "empty")).toContain("No workspaces are connected");
    expect(await run("environment", "workspace", "disconnect", "env1", "skills")).toBe("Disconnected skills. /home/agent/skills stays on the machine as an ordinary folder.\n");
    expect(calls.at(-1)!.params).toEqual({ environmentId: "env1", workspaceId: "skills" });
    expect(await json("environment", "workspace", "disconnect", "env1", "skills", "--force")).toEqual({ workspace: skills });
    expect(calls.at(-1)!.params).toEqual({ environmentId: "env1", workspaceId: "skills", force: "true" });
    await expect(run(...connect, "--access", "write")).rejects.toMatchObject(invalid);
  });

  it("explains why a workspace stays editable, and switches it anyway with --force", async () => {
    const connected = (access: string) => ({ environmentId: "env1", workspaceId: "skills", access, path: "skills", limits: {}, createdAtMs: 0, updatedAtMs: 0, sync: { status: "waiting", sinceMs: 0 } });
    const reason = "workspace skills stays editable, because its changes on the machine could not be synced first: data/big.bin is too large. Nothing was changed.";
    let current = connected("edit");
    const { calls, run } = await commandRuntime(environmentCommand, {
      "environments/workspaces/put": ({ force }) => { if (!force) throw new Refusal(422, "rejected", reason); return { workspaces: [connected("read")] }; },
      "environments/workspaces/list": () => ({ workspaces: [current] }),
    });
    const connect = ["environment", "workspace", "connect", "env1", "skills"];
    await expect(run(...connect)).rejects.toThrow(`${reason}\nTo switch to read without this last sync, run the command again with --force.`);
    expect(await run(...connect, "--force")).toContain("skills     skills  read");
    expect(calls.at(-1)!.params).toEqual({ environmentId: "env1", workspaces: { skills: { access: "read" } }, force: true });
    // Refused for another reason: --force would not help.
    await expect(run(...connect, "--access", "edit")).rejects.toThrow(new RegExp(`${reason}$`));
    current = connected("read");
    await expect(run(...connect)).rejects.toThrow(new RegExp(`${reason}$`));
  });

  it("is restricted to its destinations, and says whether that is enforced", async () => {
    let network: Json = { environmentId: "env1", access: "open", destinations: [], revision: 1 };
    const answer = () => ({ network });
    const { calls, run, json } = await commandRuntime(environmentCommand, {
      "environments/network/read": answer, "environments/network/update": answer,
    });
    expect(await run("environment", "network", "open", "env1")).toMatch(/^Open: .*\n\nNo destinations\.\n$/);
    network = { ...network, access: "restricted", enforcement: { status: "notEnforced", message: "someone connected this machine" }, destinations: [{ name: "ledger", host: "10.20.0.5", ports: [5432, 5433] }] };
    expect(await run("environment", "network", "restrict", "env1")).toBe("Restricted, but NOT ENFORCED: the machine can still connect to other addresses. Someone connected this machine.\n\nNAME    HOST       PORTS\nledger  10.20.0.5  5432,5433\n");
    network = { ...network, enforcement: { status: "pending" } };
    expect(await run("environment", "network", "allow", "env1", "ledger", "--host", "10.20.0.5", "--port", "5432", "--port", "5433", "--description", "Ledger", "--create-only")).toContain("the latest change is pending");
    network = {
      ...network, enforcement: { status: "enforced" },
      destinations: [{ name: "ledger", host: "10.20.0.5", ports: [5432], description: "Ledger", state: "active" }, { name: "web", host: "example.com", ports: [443], state: "blocked", message: "Only addresses." }],
    };
    expect(await run("environment", "network", "show", "env1")).toBe([
      "Restricted and enforced: the machine reaches its destinations and nothing else.", "", "NAME    HOST         PORTS  STATE    DESCRIPTION  MESSAGE",
      "ledger  10.20.0.5    5432   active   Ledger       —", "web     example.com  443    blocked  —            Only addresses.", "",
    ].join("\n"));
    expect(await json("environment", "network", "remove", "env1", "web")).toEqual({ network });
    expect(calls.map(({ operation, params }) => [operation, params])).toEqual([
      ["environments/network/update", { environmentId: "env1", access: "open" }], ["environments/network/update", { environmentId: "env1", access: "restricted" }],
      ["environments/network/update", { environmentId: "env1", destinations: { ledger: { host: "10.20.0.5", ports: [5432, 5433], description: "Ledger" } }, createOnly: true }],
      ["environments/network/read", { environmentId: "env1" }], ["environments/network/update", { environmentId: "env1", removeDestinations: ["web"] }],
    ]);
    await expect(run("environment", "network", "allow", "env1", "web")).rejects.toMatchObject(missingOption);
    await expect(run("environment", "network", "allow", "env1", "web", "--host", "h", "--port", "70000")).rejects.toMatchObject(invalid);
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
