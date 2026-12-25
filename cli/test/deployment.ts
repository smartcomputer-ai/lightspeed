import { mkdtemp, realpath, rm } from "node:fs/promises";
import { createServer, type IncomingMessage } from "node:http";
import type { AddressInfo } from "node:net";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { Readable, Writable } from "node:stream";
import { json } from "node:stream/consumers";
import { Command } from "commander";
import { onTestFinished } from "vitest";
import type { ConnectionOptions } from "../src/connection.js";
import type { Host } from "../src/output.js";

export const ONE = "00000000-0000-0000-0000-000000000001";
export const TWO = "00000000-0000-0000-0000-000000000002";

export interface DeploymentOptions {
  /** Refuse requests without one of these. Without tokens the deployment runs in single mode. */
  tokens?: string[];
  /** Replaces parts of what connection discovery reports. */
  discovery?: Record<string, unknown>;
  /** Refuse to read or list universes, as for a restricted key. */
  restricted?: string;
}

interface RecordedRequest { method: string; path: string; authorization: string | undefined; body: unknown }

export interface Deployment {
  readonly url: string;
  readonly endpoint: string;
  readonly requests: RecordedRequest[];
}

/** A deployment on a real local port that answers discovery and universe requests. */
export async function startDeployment({ tokens, discovery, restricted }: DeploymentOptions = {}): Promise<Deployment> {
  const requests: RecordedRequest[] = [];
  const universes = [universe(ONE, "one"), universe(TWO, "u-000000000002")];
  const respond = async (request: IncomingMessage): Promise<[status: number, body: unknown]> => {
    const { pathname, searchParams } = new URL(request.url!, "http://local");
    const { authorization } = request.headers;
    const body = ["POST", "PUT"].includes(request.method!) ? await json(request) as Record<string, unknown> : undefined;
    requests.push({ method: request.method!, path: pathname, authorization, body });
    if (tokens && !tokens.some(token => authorization === `Bearer ${token}`)) return problem(401, "unauthenticated", `Unknown credential ${authorization}`);
    const [resource, id, part] = pathname.replace("/api/v1/", "").split("/");
    if (resource === "connection") {
      return [200, { runtime: "runtime", contractRevision: "1", defaultUniverse: tokens ? null : ONE, caller: { single: !tokens, tokenName: tokens ? "fixture" : undefined }, ...discovery }];
    }
    if (restricted) return problem(403, "forbidden", restricted);
    if (request.method === "POST") {
      const { universeId, ...rest } = body as { universeId: string; handle?: string };
      const existing = universes.find(item => item.universeId === universeId);
      const created = existing ?? { ...universe(universeId, `u-${universeId.slice(-12)}`), ...rest };
      if (!existing) universes.push(created);
      return [200, { universe: created, created: !existing }];
    }
    if (!id) {
      const metadata = Object.entries(JSON.parse(searchParams.get("metadata") ?? "{}") as Record<string, string>);
      return [200, { universes: universes.filter(item => metadata.every(([key, value]) => item.metadata[key] === value)) }];
    }
    const found = universes.find(item => item.universeId === id || item.handle === id);
    if (!found) return problem(404, "notFound", "unknown universe");
    if (part === "configuration") Object.assign(found, body);
    return [200, { universe: found }];
  };
  const server = createServer((request, response) => {
    void respond(request).then(([status, body]) => response.writeHead(status, { "content-type": "application/json" }).end(JSON.stringify(body)));
  });
  await new Promise<void>(resolve => server.listen(0, "127.0.0.1", resolve));
  onTestFinished(() => new Promise<void>(resolve => { server.close(() => resolve()); server.closeAllConnections(); }));
  const url = `http://127.0.0.1:${(server.address() as AddressInfo).port}`;
  return { url, endpoint: `${url}/api/v1`, requests };
}

function universe(universeId: string, handle: string) {
  return { universeId, handle, createdAtMs: 0, sessions: 0, profiles: 0, workspaces: 0, blobBytes: 0, metadata: {} as Record<string, string>, protected: false };
}

function problem(status: number, kind: string, detail: string): [number, unknown] {
  return [status, { type: "about:blank", title: "Refused", status, kind, detail }];
}

/** Discovery of a Platform deployment that authenticates this kind of credential. */
export function platformDiscovery(credentialKind: string, extra: Record<string, unknown> = {}): Record<string, unknown> {
  const principal = { kind: "user", id: "ada", name: "Ada", platformAdmin: false, deploymentActions: ["manageVaults"], email: "ada@example.test" };
  return { runtime: "platform", caller: { single: false }, platform: { principal, credential: { kind: credentialKind, id: "key" }, organizations: [] }, ...extra };
}

/** A temporary directory with an environment that keeps saved connections inside it. */
export async function temporaryHome(): Promise<{ dir: string; config: string; env: NodeJS.ProcessEnv }> {
  const dir = await realpath(await mkdtemp(join(tmpdir(), "lightspeed-cli-")));
  onTestFinished(() => rm(dir, { recursive: true, force: true }));
  const config = join(dir, "config");
  return { dir, config, env: { LIGHTSPEED_CONFIG_DIR: config } };
}

export interface RunOptions { env: NodeJS.ProcessEnv; cwd?: string; stdin?: string }

/** Run a command inside a program with the global flags, and return what it printed. */
export async function run(
  build: (globals: () => ConnectionOptions, host: Host) => Command, args: string[], { env, cwd = "/", stdin = "" }: RunOptions,
): Promise<string> {
  let output = "";
  const sink = new Writable({ write(chunk, _encoding, done) { output += chunk; done(); } });
  const program = new Command("lightspeed")
    .option("--connection <name>").option("--api-url <url>").option("--token-file <path>").option("--universe <universe>");
  program.addCommand(build(() => program.opts<ConnectionOptions>(), { env, cwd: () => cwd, stdin: Readable.from([stdin]), stdout: sink, stderr: sink }));
  for (const command of [program, ...program.commands, ...program.commands.flatMap(({ commands }) => commands)]) {
    command.exitOverride().configureOutput({ writeErr: () => {} });
  }
  await program.parseAsync(args, { from: "user" });
  return output;
}
