import { mkdtemp, rm, writeFile } from "node:fs/promises";
import { createServer, type IncomingMessage } from "node:http";
import type { AddressInfo } from "node:net";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { Readable, Writable } from "node:stream";
import { text } from "node:stream/consumers";
import { HTTP_CONTRACT_REVISION, HTTP_OPERATIONS } from "@lightspeed-ai/sdk/server";
import { Command } from "commander";
import { onTestFinished } from "vitest";
import type { CommandFactory } from "../src/commands/shared.js";
import type { ConnectionOptions } from "../src/connection.js";

export const UNIVERSE = "00000000-0000-0000-0000-000000000001";
export const SHARED = "00000000-0000-0000-0000-0000000000aa";

type Json = Record<string, unknown>;
interface Call { operation: string; universe?: string; params: Json }
/** What the runtime answers to each operation, bytes for a download. It refuses any other. */
type Answers = Record<string, (params: Json) => unknown>;
interface Output { out: string; err: string }
/** `output` and `errors` get what the command wrote, also if it fails. */
interface RunOptions { env?: NodeJS.ProcessEnv; stdin?: string; terminal?: boolean; output?: string[]; errors?: string[] }

/** Throw it in an answer to refuse the request. */
export class Refusal extends Error {
  constructor(readonly status: number, readonly kind: string, detail: string, readonly fields: Json = {}) { super(detail); }
}

const ROUTES = Object.entries(HTTP_OPERATIONS).map(([operation, { method, path, pathFields }]) => ({
  operation, method, pathFields: pathFields as readonly { field: string; parameter: string }[],
  pattern: new RegExp(`^${path.replace(/\{([^}]+)\}/g, (_match, name: string) => `(?<${name}>[^/]+)`)}$`),
}));

/** A runtime on a real local port, and a way to run a command against it. `calls` leaves out connection discovery. */
export async function commandRuntime(build: CommandFactory, answers: Answers = {}) {
  const calls: Call[] = [];
  let requests = 0;
  const respond = async (request: IncomingMessage): Promise<[status: number, body: unknown]> => {
    requests += 1;
    const { pathname, searchParams } = new URL(request.url!, "http://local");
    const { route, groups } = ROUTES.map(route => ({ route, groups: route.method === request.method ? route.pattern.exec(pathname)?.groups ?? (route.pattern.test(pathname) ? {} : undefined) : undefined }))
      .find(({ groups }) => groups)!;
    if (route.operation === "initialize") return [200, { runtime: "runtime", contractRevision: HTTP_CONTRACT_REVISION, defaultUniverse: null, caller: { single: false, tokenName: "fixture" } }];
    const binary = request.headers["content-type"] === "application/octet-stream";
    const body = binary ? (request.resume(), "") : await text(request);
    const params: Json = { ...Object.fromEntries([...searchParams].map(([key, value]) => [key, key === "metadata" ? JSON.parse(value) as unknown : value])), ...body ? JSON.parse(body) as Json : {} };
    for (const { field, parameter } of route.pathFields) {
      const [owner, name] = field.includes(".") ? field.split(".") as [string, string] : [undefined, field];
      (owner ? params[owner] as Json : params)[name] = decodeURIComponent(groups![parameter]!);
    }
    const universe = groups!.universe;
    calls.push({ operation: route.operation, ...universe === undefined ? {} : { universe: decodeURIComponent(universe) }, params });
    try {
      const answer = answers[route.operation];
      if (!answer) throw new Refusal(500, "internal", `unexpected ${route.operation}`);
      return [200, answer(params)];
    } catch (error) {
      if (!(error instanceof Refusal)) throw error;
      const { status, kind, message: detail, fields } = error;
      return [status, { type: "about:blank", title: "Refused", status, kind, detail, ...fields }];
    }
  };
  const server = createServer((request, response) => {
    void respond(request).then(([status, body]) => body instanceof Uint8Array
      ? response.writeHead(status, { "content-type": "application/octet-stream" }).end(body)
      : response.writeHead(status, { "content-type": "application/json" }).end(JSON.stringify(body)));
  });
  await new Promise<void>(resolve => server.listen(0, "127.0.0.1", resolve));
  const directory = await mkdtemp(join(tmpdir(), "lightspeed-secrets-"));
  onTestFinished(async () => {
    server.closeAllConnections();
    await new Promise(resolve => server.close(resolve));
    await rm(directory, { recursive: true, force: true });
  });
  const connection = {
    LIGHTSPEED_API_URL: `http://127.0.0.1:${(server.address() as AddressInfo).port}`, LIGHTSPEED_API_TOKEN: "lsr_fixture",
    LIGHTSPEED_UNIVERSE: UNIVERSE, LIGHTSPEED_CONFIG_DIR: join(directory, "config"),
  };

  const runWith = async ({ env, stdin = "", terminal, output: written, errors }: RunOptions, ...args: string[]): Promise<Output> => {
    const output: Output = { out: "", err: "" };
    const sink = (name: keyof Output) => new Writable({ write(chunk, _encoding, done) { output[name] += chunk; (name === "err" ? errors : written)?.push(String(chunk)); done(); } });
    const program = new Command("lightspeed").option("--universe <universe>");
    program.addCommand(build(() => program.opts<ConnectionOptions>(), {
      env: { ...connection, ...env }, cwd: () => directory, stdin: Object.assign(Readable.from([stdin]), { isTTY: terminal }), stdout: sink("out"), stderr: sink("err"),
    }));
    throwErrors(program);
    await program.parseAsync(args, { from: "user" });
    return output;
  };
  return {
    calls,
    requests: () => requests,
    directory,
    write: (name: string, contents: string | Uint8Array) => writeFile(join(directory, name), contents),
    runWith,
    run: async (...args: string[]) => (await runWith({}, ...args)).out,
    json: async (...args: string[]) => JSON.parse((await runWith({}, ...args, "--json")).out) as unknown,
  };
}

function throwErrors(command: Command): void {
  command.exitOverride().configureOutput({ writeErr: () => {} });
  command.commands.forEach(throwErrors);
}

export function credentialView(fields: Json = {}): Json {
  return {
    credentialId: "tracker-token", vault: UNIVERSE, providerId: "static", providerKind: "staticToken", exposure: "brokered", createdBy: { kind: "local" },
    hasSecret: true, hasRefreshToken: false, status: "active", leaseCount: 0, createdAtMs: 1, updatedAtMs: 1, ...fields,
  };
}

export function providerView(providerId: string, config: Json, fields: Json = {}): Json {
  const providerKind = config.type === "githubApp" ? "gitHubApp" : config.type;
  return { providerId, vault: UNIVERSE, providerKind, config, hasSecret: true, bindable: true, status: "active", createdAtMs: 0, updatedAtMs: 0, ...fields };
}

export const GITHUB_APP = providerView("github", { type: "githubApp", appId: "1", apiBaseUrl: "https://api.github.com" });
export const OPENAI = providerView("model:openai", { type: "modelApiKey" });

/** The universe's own vault and a shared one, with what they hold. */
export function universeVaults(own: Json, shared: Json): Json {
  return { vaults: [{ vaultId: UNIVERSE, position: 0, own: true, ...own }, { vaultId: SHARED, position: 1, own: false, handle: "research-shared", ...shared }] };
}
