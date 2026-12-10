import { decodeHttpRequest } from "../../test/http-fixture.js";
import { request as httpRequest } from "node:http";
import { Client, StreamableHTTPClientTransport } from "@modelcontextprotocol/client";
import { afterEach, describe, expect, it } from "vitest";
import type { ConfiguratorConfig } from "../src/config.js";
import { GENERATED_TOOLS } from "../src/generated/tools.js";
import { startConfigurator, type RunningConfigurator } from "../src/transport.js";

interface UpstreamRequest {
  method: string;
  headers: Headers;
  params: unknown;
  universe?: string;
}

const running: RunningConfigurator[] = [];

afterEach(async () => {
  await Promise.all(running.splice(0).map((server) => server.close()));
});

describe("Streamable HTTP configurator", () => {
  it.each([
    ["lightspeed_blobs_read", "blobs/read", { blobRef: "blob-fixture" }],
    ["lightspeed_vfs_workspaces_files_read", "vfs/workspaces/files/read", { workspaceId: "workspace-fixture", path: "nested/file.bin" }],
  ])("encodes binary download tool %s without losing bytes", async (name, operation, args) => {
    const upstream: UpstreamRequest[] = [];
    const bytes = new Uint8Array([0, 255, 128, 10, 13, 65]);
    const fallback = fakeUpstream(upstream);
    const server = await start("authenticated", async (input, init) => {
      const decoded = decodeHttpRequest(input, init);
      if (decoded.method !== operation) return fallback(input, init);
      expect(decoded.params).toEqual(args);
      expect(decoded.universe).toBe(universeA);
      expect(new Headers(init?.headers).get("authorization")).toBe("Bearer binary-reader");
      return new Response(bytes, { headers: { "content-type": "application/octet-stream" } });
    });
    const { client, transport } = mcpClient(server, { authorization: "Bearer binary-reader" });
    try {
      await client.connect(transport as Parameters<typeof client.connect>[0]);
      const result = await client.callTool({ name, arguments: args });
      expect(result.isError).toBeUndefined();
      expect(result.structuredContent).toBeUndefined();
      expect(result.content).toEqual([{ type: "text", text: JSON.stringify({ encoding: "base64", data: Buffer.from(bytes).toString("base64"), bytes: bytes.byteLength }) }]);
    } finally { await client.close(); }
  });

  it("initializes, lists all tools, and forwards a universe call in authenticated mode", async () => {
    const upstream: UpstreamRequest[] = [];
    const server = await start("authenticated", fakeUpstream(upstream));
    const { client, transport } = mcpClient(server, { authorization: "Bearer lsr_alpha" });

    await client.connect(transport as Parameters<typeof client.connect>[0]);
    expect(client.getProtocolEra()).toBe("modern");
    const listed = await client.listTools();
    expect(listed.tools).toHaveLength(GENERATED_TOOLS.length);
    expect(listed.tools.some((tool) => tool.name.startsWith("lightspeed_deployment_"))).toBe(false);
    expect(listed.tools.find((tool) => tool.name === "lightspeed_session_config_put")?.description)
      .toContain("omitted features are revoked");
    await expect(
      client.callTool({ name: "lightspeed_deployment_universes_list", arguments: {} }),
    ).rejects.toThrow(/unknown tool/);

    const result = await client.callTool({
      name: "lightspeed_models_list",
      arguments: { selectableOnly: true },
    });
    // One representation only: the JSON text block, no structuredContent.
    expect(result.structuredContent).toBeUndefined();
    const content = result.content as Array<{ type: string; text: string }>;
    expect(content).toHaveLength(1);
    expect(JSON.parse(content[0]?.text ?? "")).toEqual({
      models: [], providers: [],
    });
    expect(upstream.filter((request) => request.method === "models/list")).toHaveLength(1);
    expect(upstream.every((request) => request.headers.get("authorization") === "Bearer lsr_alpha"))
      .toBe(true);
    expect(upstream.find((request) => request.method === "models/list")?.params).toEqual({
      selectableOnly: true,
    });
    await client.close();
  });

  it("uses a single scoped Platform universe discovered by a bearer without a universe header", async () => {
    const upstream: UpstreamRequest[] = [];
    const server = await start("authenticated", fakeUpstream(upstream));
    const client = new Client({ name: "scoped-configurator", version: "1" }, { versionNegotiation: { mode: "auto" } });
    const transport = new StreamableHTTPClientTransport(new URL(`${server.url}/mcp`), {
      requestInit: { headers: { authorization: "Bearer lsa_scoped" } },
    });
    await client.connect(transport as Parameters<typeof client.connect>[0]);
    await client.callTool({ name: "lightspeed_models_list", arguments: {} });
    expect(upstream.find(request => request.method === "models/list")?.universe).toBe(universeA);
    await client.close();
  });

  it("binds vault tools to the request universe's own vault", async () => {
    const upstream: UpstreamRequest[] = [];
    const server = await start("authenticated", fakeUpstream(upstream));
    const { client, transport } = mcpClient(server, { authorization: "Bearer lsr_alpha" });
    try {
      await client.connect(transport as Parameters<typeof client.connect>[0]);
      const listed = await client.listTools();
      const tool = listed.tools.find((candidate) => candidate.name === "lightspeed_credentials_read");
      expect(Object.keys(tool?.inputSchema.properties ?? {})).toEqual(["credentialId"]);
      expect(tool?.inputSchema.required).toEqual(["credentialId"]);
      const result = await client.callTool({ name: "lightspeed_credentials_read", arguments: { credentialId: "tracker" } });
      expect(result.isError).toBeUndefined();
      expect(upstream.find((request) => request.method === "credentials/read")?.params).toEqual({ vault: universeA, credentialId: "tracker" });
      // A vault the caller names anyway is replaced, never forwarded.
      await client.callTool({ name: "lightspeed_credentials_read", arguments: { vault: "team", credentialId: "tracker" } });
      expect(upstream.filter((request) => request.method === "credentials/read").map((request) => request.params))
        .toEqual([{ vault: universeA, credentialId: "tracker" }, { vault: universeA, credentialId: "tracker" }]);
    } finally { await client.close(); }
  });

  it("looks up the own vault of a universe named by handle", async () => {
    const upstream: UpstreamRequest[] = [];
    const fallback = fakeUpstream(upstream);
    const server = await start("single", async (input, init) => {
      const decoded = decodeHttpRequest(input, init);
      if (decoded.method === "initialize") {
        return jsonResponse({ contractRevision: "1", runtime: "runtime", defaultUniverse: "development", serverInfo: { name: "lightspeed-test", version: "1" }, caller: { single: true } });
      }
      if (decoded.method === "vaults/list") {
        upstream.push({ method: decoded.method, params: decoded.params, headers: new Headers(init?.headers), ...(decoded.universe ? { universe: decoded.universe } : {}) });
        return jsonResponse({ vaults: [{ vaultId: universeB, position: 0, own: true }, { vaultId: universeA, position: 1, own: false, handle: "team" }] });
      }
      return fallback(input, init);
    });
    const client = new Client({ name: "single-configurator", version: "1" }, { versionNegotiation: { mode: "auto" } });
    const transport = new StreamableHTTPClientTransport(new URL(`${server.url}/mcp`));
    try {
      await client.connect(transport as Parameters<typeof client.connect>[0]);
      await client.callTool({ name: "lightspeed_providers_list", arguments: {} });
      expect(upstream.map((request) => request.method)).toEqual(["vaults/list", "providers/list"]);
      expect(upstream[0]?.universe).toBe("development");
      expect(upstream[1]?.params).toEqual({ vault: universeB });
    } finally { await client.close(); }
  });

  it("offers generated tools after authenticating the runtime token", async () => {
    const upstream: UpstreamRequest[] = [];
    const server = await start("authenticated", fakeUpstream(upstream));
    const { client, transport } = mcpClient(server, { authorization: "Bearer operator-token" });
    await client.connect(transport as Parameters<typeof client.connect>[0]);
    expect((await client.listTools()).tools.map(tool => tool.name)).toEqual(GENERATED_TOOLS.map(tool => tool.name));
    await client.close();
  });

  it("keeps concurrent authenticated universes isolated", async () => {
    const upstream: UpstreamRequest[] = [];
    const server = await start("authenticated", fakeUpstream(upstream, 5));
    const a = mcpClient(server, {
      "x-lightspeed-universe": universeA,
      authorization: "Bearer lsr_service",
      "x-lightspeed-actor": "platform:user:00000000-0000-4000-8000-000000000003",
    });
    const b = mcpClient(server, {
      "x-lightspeed-universe": universeB,
      authorization: "Bearer lsr_service",
      "x-lightspeed-actor": "platform:user:00000000-0000-4000-8000-000000000004",
    });

    await Promise.all([
      a.client.connect(a.transport as Parameters<typeof a.client.connect>[0]),
      b.client.connect(b.transport as Parameters<typeof b.client.connect>[0]),
    ]);
    await Promise.all([
      a.client.callTool({ name: "lightspeed_session_list", arguments: {} }),
      b.client.callTool({ name: "lightspeed_session_list", arguments: {} }),
    ]);

    expect(upstream.filter(request => request.method === "initialize").every(request =>
      !request.headers.has("x-lightspeed-universe") && !request.headers.has("x-lightspeed-actor"))).toBe(true);
    const calls = upstream.filter((request) => request.method === "session/list");
    expect(calls).toHaveLength(2);
    expect(calls.map((call) => call.universe).sort()).toEqual(
      [universeA, universeB].sort(),
    );
    const callA = calls.find(
      (call) => call.universe === universeA,
    );
    const callB = calls.find(
      (call) => call.universe === universeB,
    );
    expect(callA?.headers.get("x-lightspeed-actor")).toBe("platform:user:00000000-0000-4000-8000-000000000003");
    expect(callB?.headers.get("x-lightspeed-actor")).toBe("platform:user:00000000-0000-4000-8000-000000000004");
    await Promise.all([a.client.close(), b.client.close()]);
  });

  it("authenticates protocol-only requests upstream and rejects invalid credentials", async () => {
    const server = await start("authenticated", async () => Response.json({
      type: "about:blank", title: "Unauthenticated", detail: "request is not authenticated", status: 401, kind: "unauthenticated",
    }, { status: 401, headers: { "content-type": "application/problem+json" } }));
    const response = await fetch(`${server.url}/mcp`, {
      method: "POST",
      headers: mcpHeaders({ authorization: "Bearer lsr_revoked" }),
      body: JSON.stringify({
        jsonrpc: "2.0",
        id: 1,
        method: "initialize",
        params: {
          protocolVersion: "2025-06-18",
          capabilities: {},
          clientInfo: { name: "test", version: "1" },
        },
      }),
    });
    expect(response.status).toBe(401);
    expect(await response.text()).not.toContain("lsr_revoked");
  });

  it("rejects disallowed origins before contacting Lightspeed", async () => {
    const upstream: UpstreamRequest[] = [];
    const server = await start("single", fakeUpstream(upstream), ["https://allowed.example"]);
    const response = await fetch(`${server.url}/mcp`, {
      method: "POST",
      headers: mcpHeaders({ origin: "https://evil.example" }),
      body: JSON.stringify({ jsonrpc: "2.0", id: 1, method: "ping" }),
    });
    expect(response.status).toBe(403);
    expect(upstream).toHaveLength(0);
  });

  it("rejects disallowed hosts and oversized request bodies before upstream dispatch", async () => {
    const upstream: UpstreamRequest[] = [];
    const server = await start("single", fakeUpstream(upstream), [], 256);
    const badHost = await rawPost(
      `${server.url}/mcp`,
      { ...mcpHeaders({}), host: "evil.example" },
      JSON.stringify({ jsonrpc: "2.0", id: 1, method: "ping" }),
    );
    expect(badHost.status).toBe(403);

    const oversized = await fetch(`${server.url}/mcp`, {
      method: "POST",
      headers: mcpHeaders({}),
      body: JSON.stringify({ jsonrpc: "2.0", id: 2, method: "ping", padding: "x".repeat(512) }),
    });
    expect(oversized.status).toBe(413);
    expect(upstream).toHaveLength(0);
  });

  it("aborts an in-flight upstream request when the MCP client disconnects", async () => {
    let upstreamStarted!: () => void;
    const started = new Promise<void>((resolve) => {
      upstreamStarted = resolve;
    });
    let observedAbort!: () => void;
    const aborted = new Promise<void>((resolve) => {
      observedAbort = resolve;
    });
    const server = await start("single", async (_input, init) => {
      return await new Promise<Response>((_resolve, reject) => {
        init?.signal?.addEventListener(
          "abort",
          () => {
            observedAbort();
            reject(init.signal?.reason ?? new Error("aborted"));
          },
          { once: true },
        );
        upstreamStarted();
      });
    });
    const controller = new AbortController();
    const request = fetch(`${server.url}/mcp`, {
      method: "POST",
      headers: mcpHeaders({}),
      body: JSON.stringify({ jsonrpc: "2.0", id: 1, method: "ping" }),
      signal: controller.signal,
    });
    const rejected = expect(request).rejects.toThrow();
    await started;
    controller.abort();
    await rejected;
    await expect(aborted).resolves.toBeUndefined();
  });

  it("rejects oversized upstream responses without returning their body", async () => {
    const server = await start(
      "single",
      async () => jsonResponse({ padding: "sensitive-response".repeat(200) }),
      [],
      1024,
    );
    const response = await fetch(`${server.url}/mcp`, {
      method: "POST",
      headers: mcpHeaders({}),
      body: JSON.stringify({ jsonrpc: "2.0", id: 1, method: "ping" }),
    });
    expect(response.status).toBe(502);
    expect(await response.text()).not.toContain("sensitive-response");
  });
});

async function start(
  authMode: ConfiguratorConfig["authMode"],
  fetchImpl: typeof fetch,
  allowedOrigins: string[] = [],
  maxBodyBytes = 1024 * 1024,
): Promise<RunningConfigurator> {
  const config: ConfiguratorConfig = {
    bindHost: "127.0.0.1",
    bindPort: 0,
    allowedHosts: ["127.0.0.1", "localhost"],
    allowedOrigins,
    apiEndpoint: "http://lightspeed.test/api/v1",
    authMode,
    maxBodyBytes,
    upstreamTimeoutMs: 5_000,
    shutdownTimeoutMs: 1_000,
  };
  const server = await startConfigurator({ config, fetch: fetchImpl });
  running.push(server);
  return server;
}

function mcpClient(server: RunningConfigurator, headers: Record<string, string>) {
  const client = new Client(
    { name: "configurator-test", version: "1" },
    { versionNegotiation: { mode: "auto" } },
  );
  const transport = new StreamableHTTPClientTransport(new URL(`${server.url}/mcp`), {
    requestInit: { headers: { "x-lightspeed-universe": universeA, ...headers } },
  });
  return { client, transport };
}

/// A runtime that identifies the configured token.
function fakeUpstream(requests: UpstreamRequest[], delayMs = 0): typeof fetch {
  return async (_input, init) => {
    const body = decodeHttpRequest(_input, init);
    if (delayMs > 0) {
      await new Promise((resolve) => setTimeout(resolve, delayMs));
    }
    requests.push({ method: body.method, params: body.params, headers: new Headers(init?.headers), ...(body.universe ? { universe: body.universe } : {}) });
    const result =
      body.method === "initialize"
        ? {
            contractRevision: "1", runtime: "runtime", defaultUniverse: universeA,
            serverInfo: { name: "lightspeed-test", version: "1" },
            caller: { single: false, tokenName: "test" },
          }
        : body.method === "models/list"
          ? { models: [], providers: [] }
          : body.method === "session/list"
            ? { sessions: [] }
            : {};
    return jsonResponse(result);
  };
}

function jsonResponse(body: unknown): Response {
  return new Response(JSON.stringify(body), {
    status: 200,
    headers: { "content-type": "application/json" },
  });
}

function mcpHeaders(extra: Record<string, string>): Record<string, string> {
  return {
    "content-type": "application/json",
    accept: "application/json, text/event-stream",
    ...extra,
  };
}

function rawPost(
  url: string,
  headers: Record<string, string>,
  body: string,
): Promise<{ status: number; body: string }> {
  return new Promise((resolve, reject) => {
    const request = httpRequest(url, { method: "POST", headers }, (response) => {
      const chunks: Buffer[] = [];
      response.on("data", (chunk: Buffer) => chunks.push(chunk));
      response.on("end", () => {
        resolve({
          status: response.statusCode ?? 0,
          body: Buffer.concat(chunks).toString("utf8"),
        });
      });
    });
    request.once("error", reject);
    request.end(body);
  });
}

const universeA = "6f3a1a52-58c1-4f0e-9c2d-1a2b3c4d5e6f";
const universeB = "b87266e0-e98f-45c8-b8b6-bc8bfdd80132";
