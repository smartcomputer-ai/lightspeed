import { createHash } from "node:crypto";
import { readFile } from "node:fs/promises";
import { join } from "node:path";
import { expect, it } from "vitest";
import { requestHeaders } from "../src/commands/flags.js";
import { modelCommand } from "../src/commands/model.js";
import { UsageError } from "../src/output.js";
import { GITHUB_APP, OPENAI, providerView, Refusal, SHARED, commandRuntime, UNIVERSE, universeVaults } from "./command-runtime.js";

const PNG = Buffer.from("png");
const PNG_REF = `sha256:${createHash("sha256").update(PNG).digest("hex")}`;
const ENDPOINT = ["--base-url", "https://router.example/v1", "--api-kind", "openai:completions"];

it("lists models, and says which providers could not be asked", async () => {
  const response = { models: [{ providerId: "openai", apiKind: "openai:responses", model: "gpt" }], providers: [{ providerId: "openai" }, { providerId: "router", error: "unreachable\x1b[2J" }] };
  const { calls, json, runWith } = await commandRuntime(modelCommand, { "models/list": () => response });
  expect(await runWith({}, "models", "list")).toEqual({ out: "PROVIDER  API               MODEL\nopenai    openai:responses  gpt\n", err: "router: unreachable\\u{1b}[2J\n" });
  expect(await json("model", "list", "--all")).toEqual(response);
  expect(await json("model", "list", "--operation", "image")).toEqual(response);
  expect(await json("model", "list", "--operation", "image", "--all")).toEqual(response);
  expect(calls.map(({ operation, params }) => [operation, params])).toEqual([["models/list", { selectableOnly: "true" }], ["models/list", {}], ["models/list", { operation: "image", selectableOnly: "true" }], ["models/list", { operation: "image" }]]);
});

it("declares each kind of provider", async () => {
  const { calls, runWith } = await commandRuntime(modelCommand, { "providers/put": () => ({ provider: OPENAI, created: true, secretReplaced: false }) });
  const sent = async (...args: string[]) => {
    await runWith({ env: { KEY: "sk-key" } }, "model", "provider", "put", ...args);
    return calls.at(-1)!.params;
  };
  const endpoint = { baseUrl: "https://router.example/v1", apiKinds: ["openai:completions"], headers: {} };
  // Without a key source no secret is sent, so the stored key is kept.
  expect(await sent("openai")).toEqual({ vault: UNIVERSE, providerId: "model:openai", config: { type: "modelApiKey" } });
  expect(await sent("model:openai", "--api-key-env", "KEY", "--no-bindable", "--display-name", "OpenAI", "--dry-run"))
    .toEqual({ vault: UNIVERSE, providerId: "model:openai", config: { type: "modelApiKey" }, secret: "sk-key", bindable: false, displayName: "OpenAI", dryRun: true });
  expect(await sent("router", ...ENDPOINT, "--bindable")).toEqual({ vault: UNIVERSE, providerId: "model:router", config: { type: "modelApiKey", endpoint }, bindable: true });
  expect(await sent("router", "--credential", "login", "--audience", "https://router.example")).toMatchObject({ config: { type: "modelOAuth", credentialId: "login", audience: "https://router.example" } });
  expect(await sent("router", "--no-auth", ...ENDPOINT, "--api-kind", "openai:responses", "--header", "X-Title=Lightspeed", "--header-credential", "X-Api-Key=gateway-key")).toMatchObject({ config: {
    type: "modelEndpoint", endpoint: {
      baseUrl: "https://router.example/v1", apiKinds: ["openai:completions", "openai:responses"],
      headers: { "X-Title": { type: "literal", value: "Lightspeed" }, "X-Api-Key": { type: "credential", credentialId: "gateway-key" } },
    },
  } });
});

it("refuses a declaration that contradicts itself before it sends anything", async () => {
  const { requests, run } = await commandRuntime(modelCommand);
  const put = (...args: string[]) => run("model", "provider", "put", "router", ...args);
  for (const args of [["--clear-secret", "--api-key-env", "KEY"], ["--no-auth", "--api-key-stdin", ...ENDPOINT], ["--credential", "login", "--no-auth", ...ENDPOINT]]) {
    await expect(put(...args)).rejects.toMatchObject({ code: "commander.conflictingOption" });
  }
  for (const args of [["--no-auth"], ["--api-kind", "openai:responses"], ["--api-key-stdin", "--header-credential", "X-Api-Key=key"], ["--audience", "https://router.example"], ["--bindable", "--no-bindable"]]) {
    await expect(put(...args)).rejects.toThrow(UsageError);
  }
  await expect(put("--base-url", "https://router.example")).rejects.toThrow("--base-url needs at least one --api-kind.");
  await expect(put("--credential", "login", "--vault", "research-shared")).rejects.toThrow("a model provider in a shared vault takes an API key or no authentication");
  expect(requests()).toBe(0);
});

it("says what happened to the key, and when there is none", async () => {
  let provider = OPENAI;
  let result = { created: false, secretReplaced: false };
  const { run, runWith } = await commandRuntime(modelCommand, { "providers/put": () => ({ provider, ...result }), "providers/read": () => ({ provider }) });
  const put = async (...args: string[]) => (await runWith({ stdin: "sk-key" }, "model", "provider", "put", "openai", ...args)).out.split("\n\n")[1];
  expect(await put()).toBe("Declared; the API key is unchanged.\n");
  expect(await put("--dry-run")).toBe("Settings would be applied; the API key is unchanged.\n");
  result = { created: false, secretReplaced: true };
  expect(await put("--api-key-stdin")).toBe("Updated; the stored API key was replaced.\n");
  expect(await put("--clear-secret", "--dry-run")).toBe("Would be updated; the stored API key would be removed.\n");
  provider = { ...OPENAI, hasSecret: false };
  expect(await put("--clear-secret")).toMatch(/^Updated; the stored API key was removed\.\nNo API key yet: .* under Models, or with `lightspeed models provider put openai` and/);
  result = { created: true, secretReplaced: false };
  expect(await put("--vault", "research-shared")).toMatch(/^Created\.\nNo API key yet: .* with `lightspeed models provider put openai --vault research-shared` and/);
  expect(await run("model", "provider", "read", "openai")).toContain("\nNo API key yet:");
  provider = providerView("model:router", { type: "modelEndpoint", endpoint: { baseUrl: "http://127.0.0.1:1/v1", apiKinds: ["openai:completions"] } }, { hasSecret: false });
  expect(await run("model", "provider", "read", "router")).not.toContain("No API key yet");
});

it("lists model providers only, also those of attached vaults", async () => {
  const unset = { ...OPENAI, vault: SHARED, hasSecret: false };
  const { calls, json, run } = await commandRuntime(modelCommand, {
    "providers/list": () => ({ providers: [GITHUB_APP, OPENAI] }), "vaults/list": () => universeVaults({ providers: [GITHUB_APP, OPENAI] }, { providers: [unset] }),
  });
  expect(await json("models", "providers", "list")).toEqual([OPENAI]);
  expect(await run("model", "provider", "--vault", "research-shared", "list")).toBe("ID            NAME  KIND         STATUS\nmodel:openai  —     modelApiKey  active\n");
  expect(calls.at(-1)).toEqual({ operation: "providers/list", params: { vault: "research-shared" } });
  expect(await run("model", "provider", "list", "--include-attached")).toBe([
    "ID            NAME  KIND         STATUS               VAULT", "model:openai  —     modelApiKey  active               (own)", "model:openai  —     modelApiKey  active (no API key)  research-shared", "",
  ].join("\n"));
  await expect(run("model", "provider", "list", "--include-attached", "--vault", "research-shared")).rejects.toThrow("Leave out --vault");
});

it("deletes model providers only", async () => {
  const { calls, run } = await commandRuntime(modelCommand, {
    "providers/read": ({ providerId }) => ({ provider: providerId === "model:openai" ? OPENAI : GITHUB_APP }), "providers/delete": () => ({ provider: OPENAI }),
  });
  expect(await run("model", "provider", "delete", "openai")).toBe("Deleted model provider model:openai.\n");
  expect(calls.map(({ operation, params }) => [operation, params.providerId])).toEqual([["providers/read", "model:openai"], ["providers/delete", "model:openai"]]);
  await expect(run("model", "provider", "delete", "github")).rejects.toThrow("github is not a model provider.");
  expect(calls.at(-1)!.operation).toBe("providers/read");
});

it("sets, clears and reads the default models", async () => {
  const defaults: Record<string, unknown> = { revision: 0, agentRun: null, speechToText: null };
  const { calls, json, run } = await commandRuntime(modelCommand, {
    "models/defaults/read": () => ({ defaults }),
    "models/defaults/put": ({ slot, model }) => ({ defaults: Object.assign(defaults, { [slot as string]: model, revision: Number(defaults.revision) + 1 }) }),
  });
  expect(await run("model", "defaults", "read")).toBe("Model defaults (revision 0)\nagentRun: unset\nspeechToText: unset\n");
  const agentRun = { providerId: "anthropic", apiKind: "anthropic:messages", model: "chosen" };
  expect(await json("models", "defaults", "set", "agent-run", "--provider", "anthropic", "--api-kind", "anthropic:messages", "--model", "chosen")).toEqual({ revision: 1, agentRun, speechToText: null });
  expect(calls.at(-1)).toEqual({ operation: "models/defaults/put", universe: UNIVERSE, params: { slot: "agentRun", model: agentRun } });
  expect(await run("model", "defaults", "set", "speechToText", "--provider", "openai", "--api-kind", "openai:audio-transcriptions", "--model", "transcribe", "--expected-revision", "1"))
    .toBe("Model defaults (revision 2)\nagentRun: anthropic / anthropic:messages / chosen\nspeechToText: openai / openai:audio-transcriptions / transcribe\n");
  expect(calls.at(-1)!.params.expectedRevision).toBe(1);
  // Clearing sends an explicit null.
  await run("model", "defaults", "clear", "agent-run");
  expect(calls.at(-1)!.params).toEqual({ slot: "agentRun", model: null });
  // Writing never reads first.
  expect(calls.filter(({ operation }) => operation === "models/defaults/read")).toHaveLength(1);
});

it("refuses a default that cannot work, and does not retry a conflict", async () => {
  const { calls, requests, run } = await commandRuntime(modelCommand, { "models/defaults/put": () => { throw new Refusal(409, "conflict", "defaults changed"); } });
  const set = (slot: string, provider: string, apiKind: string) => run("model", "defaults", "set", slot, "--provider", provider, "--api-kind", apiKind, "--model", "m");
  await expect(set("agent-run", "openai", "openai:audio-transcriptions")).rejects.toThrow("cannot be used for agentRun");
  await expect(set("agent-run", " openai", "openai:responses")).rejects.toThrow("--provider must have 1 to 512 bytes");
  await expect(set("unknown", "openai", "openai:responses")).rejects.toMatchObject({ code: "commander.invalidArgument" });
  await expect(run("model", "defaults", "set", "agent-run", "--model", "m")).rejects.toMatchObject({ code: "commander.missingMandatoryOptionValue" });
  expect(requests()).toBe(0);
  await expect(run("model", "defaults", "clear", "agent-run", "--expected-revision", "4")).rejects.toThrow("defaults changed");
  expect(calls).toHaveLength(1);
});

it("builds request headers, and never repeats a value in an error", () => {
  // A plain value keeps everything after the first `=`.
  expect(requestHeaders(["X-Upstream-Url=https://tracker.example.com/?a=b"], ["X-Upstream-Token= cred_upstream "])).toEqual({
    "X-Upstream-Url": { type: "literal", value: "https://tracker.example.com/?a=b" }, "X-Upstream-Token": { type: "credential", credentialId: "cred_upstream" },
  });
  const refusal = (literals: string[], credentials?: string[]) => {
    try { requestHeaders(literals, credentials); }
    catch (error) { return (error as Error).message; }
    throw new Error("accepted");
  };
  for (const malformed of ["sk-plain", "=sk-plain", " =sk-plain"]) expect(refusal([malformed])).toBe("--header needs a header name and a value, as in NAME=VALUE.");
  expect(refusal(["X-Tenant=a"], ["x-tenant=cred_1"])).toBe("The header x-tenant is given more than once.");
  for (const name of ["api-key", "X-Api-Key", "Proxy-Authorization"]) {
    expect(refusal([`${name}=sk-plain`])).toContain(`--header-credential ${name}=CREDENTIAL_ID`);
    expect(refusal([`${name}=sk-plain`])).not.toContain("sk-plain");
    expect(requestHeaders([], [`${name}=cred_1`])).toEqual({ [name]: { type: "credential", credentialId: "cred_1" } });
  }
});

it("asks a model with a prompt and files, and prints its answer", async () => {
  let response: Record<string, unknown> = { text: "A red\u001b[2J square\nand more" };
  const { calls, json, runWith } = await commandRuntime(modelCommand, { "models/call": () => response });
  const sent = async (...args: string[]) => { const { out } = await runWith({}, "model", "call", ...args); return { out, params: calls.at(-1)!.params }; };
  expect(await sent("openai/openai:responses/gpt", "Hello", "there")).toEqual({
    out: "A red\\u{1b}[2J square\nand more\n",
    params: { model: { providerId: "openai", apiKind: "openai:responses", model: "gpt" }, operation: "generate", input: { content: [{ text: "Hello there" }] } },
  });
  response = { answers: { down: { probability: 0.9 } } };
  const questions = { down: { type: "yesNo", question: "Is it down?" } };
  const decided = await sent("openrouter/openrouter:decisions/typesafe/jev", "--input", JSON.stringify({ content: "Look", questions }), "It is slow", "--options", '{"seed":1}');
  expect(JSON.parse(decided.out)).toEqual(response.answers);
  expect(decided.params).toEqual({
    model: { providerId: "openrouter", apiKind: "openrouter:decisions", model: "typesafe/jev" }, operation: "decide",
    input: { content: [{ text: "Look" }, { text: "It is slow" }], questions }, options: { seed: 1 },
  });
  response = { json: { total: 3 } };
  expect(await json("model", "call", "a/openai:responses/m", "--input", '{"content":"3","schema":{"type":"object"}}')).toEqual(response);
});

it("uploads files, and saves images without replacing earlier ones", async () => {
  const image = { blobRef: PNG_REF, mediaType: "image/png", name: "image-1.png", bytes: 3, width: 8, height: 9 };
  let images = [image];
  const { calls, directory, runWith, write } = await commandRuntime(modelCommand, {
    "models/call": () => ({ images }), "blobs/has": () => ({ results: [] }), "blobs/upload": () => ({ blobRef: PNG_REF, bytes: 3 }), "blobs/read": () => PNG,
  });
  await write("photo.png", PNG);
  const run = (...args: string[]) => runWith({}, "model", "call", "openai/openai:images/gpt-image", "A fox", ...args);
  expect((await run("--file", "photo.png")).out).toBe("image-1.png  8x9\n");
  expect(calls.find(call => call.operation === "models/call")!.params).toMatchObject({ operation: "image", input: { prompt: "A fox", images: [{ blobRef: PNG_REF, name: "photo.png" }] } });
  expect(await readFile(join(directory, "image-1.png"))).toEqual(PNG);
  expect((await run()).out).toBe("image-1-2.png  8x9\n");
  images = [image, image];
  expect((await run("--output", "fox.png")).out).toBe("fox-1.png  8x9\nfox-2.png  8x9\n");
  images = [{ ...image, name: "../../escape.png" }];
  expect((await run()).out).toBe("escape.png  8x9\n");
});

it("names every image that it could not save, and saves the others", async () => {
  const lost = `sha256:${"0".repeat(64)}`;
  const image = { mediaType: "image/png", name: "image-1.png", bytes: 3, width: 8, height: 9 };
  const response = { images: [{ ...image, blobRef: lost }, { ...image, blobRef: PNG_REF }] };
  const { directory, runWith } = await commandRuntime(modelCommand, {
    "models/call": () => response, "blobs/read": ({ blobRef }) => { if (blobRef === lost) throw new Refusal(404, "notFound", "gone"); return PNG; },
  });
  const output: string[] = [];
  await expect(runWith({ output }, "model", "call", "openai/openai:images/gpt-image", "A fox", "--json")).rejects.toThrow(lost);
  expect(JSON.parse(output.join(""))).toEqual(response);
  expect(await readFile(join(directory, "image-1.png"))).toEqual(PNG);
});

it("shows what arrived of an incomplete answer, and refuses a call that names no model", async () => {
  const { runWith, requests } = await commandRuntime(modelCommand, { "models/call": () => { throw new Refusal(422, "modelAnswerTruncated", "cut off", { partialText: "The first" }); } });
  for (const id of ["gpt", "openai/gpt", "openai//gpt"]) await expect(runWith({}, "model", "call", id, "Hi")).rejects.toThrow(UsageError);
  await expect(runWith({}, "model", "call", "a/b/c", "--input", "[1]")).rejects.toThrow("--input needs a JSON object");
  expect(requests()).toBe(0);
  const errors: string[] = [];
  await expect(runWith({ errors }, "model", "call", "a/openai:responses/m", "Hi")).rejects.toThrow("cut off");
  expect(errors.join("")).toContain("The first");
});
