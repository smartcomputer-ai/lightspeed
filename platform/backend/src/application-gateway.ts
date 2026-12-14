// Route at the HTTP listener, before Hono: an application host must never
// reach the Platform API or SPA, even on /api/*, /health or a failed lookup.
import * as http from "node:http";
import * as https from "node:https";
import { pipeline, type Duplex } from "node:stream";
import { getRequestListener } from "@hono/node-server";
import type { AppContext } from "./context.js";
import { ingressGateway, resolveRoute, type ApplicationRoute } from "./ingress.js";
import { CredentialRateLimit } from "./authentication.js";

const hop = new Set(["connection", "upgrade", "transfer-encoding", "te", "trailer", "keep-alive", "proxy-connection", "proxy-authorization", "proxy-authenticate"]);
const reserved = /^(?:__secure-|__host-)?(?:lightspeed|better[-_]auth)/i;
const privateHeaders = {
  "cache-control": "private, no-store", "referrer-policy": "no-referrer",
};

function requestHeaders(req: http.IncomingMessage, route: ApplicationRoute, assertion: string | null, upgrade: boolean) {
  const headers: http.OutgoingHttpHeaders = Object.create(null);
  const named = new Set(req.headers.connection?.toLowerCase().split(/\s*,\s*/));
  for (const [key, values] of Object.entries(req.headersDistinct)) {
    if (!values || hop.has(key) || named.has(key) || key.includes("_") ||
        /^(host|cookie|expect|forwarded|remote-user|x-real-ip)$|^(x-lightspeed-|x-forwarded-|x-auth-|x-authenticated-|x-remote-|x-user|x-identity|sec-websocket-)/.test(key)) continue;
    if (["authorization", "x-api-key", "api-key"].includes(key) &&
        (route.access === "private" || values.some(v => /(?:^|[,\s])(?:lsp_|lsa_)/.test(v)))) continue;
    headers[key] = values.length === 1 ? values[0] : values;
  }
  const cookies = req.headers.cookie?.split(";").map(c => c.trim()).filter(c => c.includes("=") && !reserved.test(c));
  if (cookies?.length) headers.cookie = cookies.join("; ");
  if (upgrade) {
    headers.connection = "Upgrade";
    headers.upgrade = "websocket";
    headers["sec-websocket-key"] = req.headers["sec-websocket-key"];
    headers["sec-websocket-version"] = "13";
    if (req.headers["sec-websocket-protocol"]) headers["sec-websocket-protocol"] = req.headers["sec-websocket-protocol"];
  }
  headers["x-forwarded-host"] = new URL(route.origin).host;
  headers["x-forwarded-proto"] = "https";
  if (route.ticket !== null) {
    headers["x-lightspeed-route"] = route.ticket;
    headers["x-lightspeed-path"] = req.url;
  }
  if (assertion) headers["x-lightspeed-identity"] = assertion;
  return headers;
}

function responseHeaders(upstream: http.IncomingMessage, protect: boolean) {
  const headers: http.OutgoingHttpHeaders = Object.create(null);
  const named = new Set(upstream.headers.connection?.toLowerCase().split(/\s*,\s*/));
  for (const [key, value] of Object.entries(upstream.headers)) {
    if (hop.has(key) || named.has(key) || key.includes("_") || /^(x-lightspeed-|x-accel-|sec-websocket-)/.test(key) ||
        ["set-cookie", "clear-site-data", "alt-svc"].includes(key) ||
        (protect && (key.startsWith("access-control-") || key === "service-worker-allowed"))) continue;
    headers[key] = value;
  }
  const cookies = upstream.headers["set-cookie"]?.filter(value => !reserved.test(value.trim()) &&
    !/;\s*domain\s*(?:=|;|$)/i.test(value) && /^[^\s;,=]+=/.test(value));
  if (cookies?.length) headers["set-cookie"] = cookies;
  if (protect) {
    Object.assign(headers, privateHeaders);
    headers["content-security-policy"] = [...upstream.headersDistinct["content-security-policy"] ?? [], "frame-ancestors 'none'"].join(", ");
  }
  return headers;
}

type Destination = { response: http.ServerResponse } | { socket: Duplex; head: Buffer };
function finish(dest: Destination, status: number, headers: http.OutgoingHttpHeaders = {}, body?: Buffer) {
  if ("socket" in dest) {
    if (dest.socket.destroyed || dest.socket.writableEnded) return;
    dest.socket.end(`HTTP/1.1 ${status} ${http.STATUS_CODES[status]}\r\nConnection: close\r\nContent-Length: 0\r\n\r\n`);
  } else if (dest.response.headersSent) dest.response.destroy();
  else dest.response.writeHead(status, { ...headers, ...privateHeaders, "content-security-policy": "frame-ancestors 'none'" }).end(body);
}

// Use Node streams, not fetch: preserve encoding and backpressure in both
// directions, never follow a guest redirect, and tunnel upgraded connections.
function relay(req: http.IncomingMessage, dest: Destination, route: ApplicationRoute, assertion: string | null) {
  const request = route.endpoint.startsWith("https:") ? https.request : http.request;
  // Keep the configured service authority fixed, including for encoded paths.
  const upstream = request(route.endpoint, {
    method: req.method, headers: requestHeaders(req, route, assertion, "socket" in dest),
    ...(route.ticket === null ? { path: req.url } : {}),
  });
  const downstream = "response" in dest ? dest.response : dest.socket;
  const cancel = () => upstream.destroy();
  downstream.once("close", cancel);
  upstream.once("error", () => finish(dest, 502));
  upstream.setTimeout(60_000, cancel);
  upstream.once("response", response => {
    upstream.setTimeout(0);
    if ("socket" in dest) {
      response.destroy();
      return finish(dest, 502);
    }
    dest.response.writeHead(response.statusCode ?? 502, responseHeaders(response, route.access === "private"));
    pipeline(response, dest.response, () => {});
  });
  if ("socket" in dest) {
    upstream.once("upgrade", (response, peer, head) => {
      downstream.off("close", cancel);
      const accept = response.headers["sec-websocket-accept"];
      const protocol = response.headers["sec-websocket-protocol"];
      if (protocol && !req.headers["sec-websocket-protocol"]?.split(",").some(p => p.trim() === protocol)) {
        peer.destroy();
        return finish(dest, 502);
      }
      if (downstream.destroyed || response.statusCode !== 101 || !accept || response.headers.upgrade?.toLowerCase() !== "websocket") {
        peer.destroy();
        return finish(dest, 502);
      }
      peer.setTimeout(0);
      // Never relay arbitrary response headers from an upgrade.
      dest.socket.write(`HTTP/1.1 101 Switching Protocols\r\nConnection: Upgrade\r\nUpgrade: websocket\r\nSec-WebSocket-Accept: ${accept}\r\n${protocol ? `Sec-WebSocket-Protocol: ${protocol}\r\n` : ""}\r\n`);
      if (head.length) dest.socket.write(head);
      if (dest.head.length) peer.write(dest.head);
      peer.on("error", () => dest.socket.destroy()).once("close", () => dest.socket.destroy());
      dest.socket.once("close", () => peer.destroy());
      peer.pipe(dest.socket).pipe(peer);
    });
    upstream.end();
  } else {
    req.once("error", cancel);
    req.pipe(upstream);
  }
}

const certificatePath = "/.well-known/lightspeed-ingress-authorization";

function applicationHost(host: string, base: URL) {
  return host.endsWith(`.${base.host}`) && /^[a-z0-9-]{1,63}$/.test(host.slice(0, -base.host.length - 1));
}

export function platformServer(ctx: AppContext, fetch: Parameters<typeof getRequestListener>[0]) {
  const management = getRequestListener(fetch, { overrideGlobalObjects: false });
  const base = ctx.env.applicationBaseUrl && new URL(ctx.env.applicationBaseUrl);
  const platform = base && new URL(ctx.env.baseUrl).host;
  const admit = base && ingressGateway(ctx);
  const internal = ctx.env.internalOrigin && new URL(ctx.env.internalOrigin).host;
  async function dispatch(req: http.IncomingMessage, dest: Destination) {
    const host = req.headers.host?.toLowerCase();
    if (req.headersDistinct.host && req.headersDistinct.host.length !== 1) return finish(dest, 400);
    // Caddy's on-demand TLS check uses only the private service authority.
    // The public proxy must preserve Host and never publish this path.
    if (req.url?.split("?", 1)[0] === certificatePath) {
      if (!base || !internal || host !== internal || req.method !== "GET" || !("response" in dest)) return finish(dest, 404);
      const domains = new URL(req.url, ctx.env.baseUrl).searchParams.getAll("domain");
      const domain = domains[0]?.toLowerCase();
      if (domains.length !== 1 || !domain || !applicationHost(domain, base)) return finish(dest, 404);
      const route = await resolveRoute(ctx, `https://${domain}`);
      return finish(dest, route instanceof Response ? route.status : 204);
    }
    if (!base || !admit || host === platform || (internal && host === internal)) {
      if ("response" in dest) return management(req, dest.response);
      return finish(dest, 404);
    }
    if (!host || !applicationHost(host, base)) {
      // Kubernetes probes can use the pod IP instead of the external host.
      if (req.url === "/health" && req.method === "GET" && "response" in dest) return management(req, dest.response);
      return finish(dest, 421);
    }
    const upgrade = "socket" in dest;
    if (!req.url || !/^\/(?!\/)[^\\#\s]*$/.test(req.url) || (req.headersDistinct.authorization?.length ?? 0) > 1 ||
        (req.headersDistinct.origin?.length ?? 0) > 1 || (upgrade && (req.method !== "GET" ||
          req.headers.upgrade?.toLowerCase() !== "websocket" || req.headers["sec-websocket-version"] !== "13" ||
          !/^[a-zA-Z0-9+/]{22}==$/.test(req.headers["sec-websocket-key"] ?? "") || req.headers["transfer-encoding"] || req.headers["content-length"]))) {
      return finish(dest, 400);
    }
    const origin = `https://${host}`;
    const route = await resolveRoute(ctx, origin);
    if (route instanceof Response) return finish(dest, route.status);
    const headers = new Headers();
    for (const [key, value] of Object.entries(req.headers)) {
      if (typeof value === "string") headers.set(key, value);
    }
    const result = await admit(new Request(origin + req.url, { method: req.method, headers }), route, upgrade);
    if (result instanceof Response) {
      const outgoing: http.OutgoingHttpHeaders = Object.fromEntries(result.headers);
      if (result.headers.has("set-cookie")) outgoing["set-cookie"] = result.headers.getSetCookie();
      return finish(dest, result.status, outgoing, Buffer.from(await result.arrayBuffer()));
    }
    if ((route.access === "private") !== Boolean(result.assertion)) return finish(dest, 502);
    if (!("response" in dest ? dest.response : dest.socket).destroyed) relay(req, dest, route, result.assertion);
  }
  function handle(req: http.IncomingMessage, dest: Destination) {
    void dispatch(req, dest).catch(error => finish(dest, error instanceof CredentialRateLimit ? 429 : 502));
  }
  const server = http.createServer({ requestTimeout: ctx.env.requestTimeoutMs }, (req, response) => handle(req, { response }));
  server.on("upgrade", (req, socket, head) => {
    socket.on("error", () => socket.destroy());
    handle(req, { socket, head });
  });
  return server;
}
