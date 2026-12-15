import { auditQuerySchema, type AuditPage } from "@lightspeed-ai/platform-shared";
import { demoDeploymentAllows } from "./access";
import { organizationRoutes } from "./routes/organizations";
import { watchRoutes } from "./routes/watch";
/// The in-browser stand-in for the platform backend: one Hono app the fetch
/// shim hands every same-origin `/api/*` request to.
import { Hono } from "hono";
import type { DemoStore } from "./store";
import { providerRoutes } from "./routes/provider-distribution";
import { adminRoutes } from "./routes/admin";
import { universeVaultRoutes, vaultAdminRoutes, vaultRuleRoutes } from "./routes/vaults";
import { templateRoutes } from "./routes/templates";
import { authRoutes } from "./routes/auth";
import { userRoutes } from "./routes/users";
import { botRoutes, hookRoutes } from "./routes/bots";
import { environmentRoutes } from "./routes/environments";
import { applicationRoutes } from "./routes/applications";
import { mcpRoutes } from "./routes/mcp";
import { platformRoutes } from "./routes/platform";
import { profileRoutes } from "./routes/profiles";
import { secretRoutes } from "./routes/secrets";
import { transcriptionRoutes } from "./routes/transcriptions";
import { sessionRoutes } from "./routes/sessions";
import { workspaceRoutes, demoBlobContent } from "./routes/workspaces";

export function createDemoRouter(store: DemoStore): Hono {
  const app = new Hono();
  app.get("/health", (c) => c.json({ ok: true, demo: true }));
  app.get("/api/login-config", (c) => c.json({ sso: false, providerId: null, password: "local", autoSignIn: false }));
  app.get("/api/ui/admin/audit", (c) => {
    if (!demoDeploymentAllows(store, "readAudit")) return c.json({ error: "deployment permission required: readAudit" }, 403);
    const query = auditQuerySchema.safeParse(c.req.query());
    if (!query.success) return c.json({ error: "invalid audit pagination" }, 400);
    const { limit, cursor } = query.data;
    const ordered = [...store.auditEvents].sort((a, b) => b.createdAt.localeCompare(a.createdAt) || b.id.localeCompare(a.id));
    const anchor = cursor ? ordered.findIndex((event) => event.id === cursor) : -1;
    if (cursor && anchor === -1) return c.json({ error: "audit cursor not found" }, 400);
    const rows = ordered.slice(anchor + 1, anchor + limit + 2);
    const events = rows.slice(0, limit);
    const page: AuditPage = { events, nextCursor: rows.length > limit ? events.at(-1)!.id : null };
    return c.json(page);
  });
  // People an organization admin can add: everyone not yet a member, by name.
  app.get("/api/ui/organizations/:organizationId/member-candidates", (c) => {
    const members = store.organizationMemberships.get(c.req.param("organizationId"));
    if (!members) return c.json({ error: "Organization not found" }, 404);
    const users = [...store.users.values()]
      .filter((user) => !user.banned && !members.has(user.id))
      .map((user) => ({ id: user.id, name: user.name, email: user.email }))
      .sort((a, b) => a.name.localeCompare(b.name));
    return c.json({ users });
  });
  app.get("/api/ui/admin/universes/:id/deleted-sessions", (c) => {
    if (!demoDeploymentAllows(store, "purgeSessions")) return c.json({ error: "deployment permission required: purgeSessions" }, 403);
    const prefix = `${c.req.param("id")}:`;
    const sessions = [...store.deletedSessions.entries()].filter(([key]) => key.startsWith(prefix))
      .map(([, { record, deletedAtMs }]) => ({ sessionId: record.view.id, displayName: record.view.displayName ?? null, deletedAtMs }))
      .sort((a, b) => a.sessionId.localeCompare(b.sessionId)).filter((session) => !c.req.query("after") || session.sessionId > c.req.query("after")!);
    return c.json({ sessions: sessions.slice(0, 100), nextAfter: sessions.length > 100 ? sessions[99]!.sessionId : null });
  });
  app.post("/api/ui/admin/universes/:id/sessions/:sessionId/purge", (c) => {
    if (!demoDeploymentAllows(store, "purgeSessions")) return c.json({ error: "deployment permission required: purgeSessions" }, 403);
    const universeId = c.req.param("id");
    const sessionId = c.req.param("sessionId");
    if (store.universes.get(universeId)?.sessions.has(sessionId)) return c.json({ error: "session must be soft-deleted first" }, 409);
    const all = [...store.deletedSessions.entries()].filter(([key]) => key.startsWith(`${universeId}:`));
    const ids = new Set<string>();
    if (store.deletedSessions.has(`${universeId}:${sessionId}`)) ids.add(sessionId);
    let previous = -1;
    while (previous !== ids.size) {
      previous = ids.size;
      for (const [, { record }] of all) {
        const view = record.view;
        if ((view.origin?.parentSessionId && ids.has(view.origin.parentSessionId))) ids.add(view.id);
      }
    }
    for (const id of ids) store.deletedSessions.delete(`${universeId}:${id}`);
    if (ids.size) store.auditEvents.push({ id: crypto.randomUUID(), universeId, targetId: sessionId,
      actorId: store.currentUser.id, action: "session.purge", outcome: "success", createdAt: new Date().toISOString(), details: { deletedSessionIds: [...ids] } });
    return c.json({ deletedSessionIds: [...ids] });
  });
  app.route("/api/auth", authRoutes(store));
  // The public webhook ingress lives outside /api, exactly like the core's
  // POST /ingress/webhooks/bots/{universe}/{bot}/{trigger}/{token} route.
  app.route("/ingress/webhooks", hookRoutes(store));

  const api = new Hono();
  api.route("/", platformRoutes(store));
  api.route("/", adminRoutes(store));
  api.route("/", vaultAdminRoutes(store));
  api.route("/", applicationRoutes(store));
  for (const routes of [
    sessionRoutes,
    transcriptionRoutes,
    profileRoutes,
    workspaceRoutes,
    environmentRoutes,
    mcpRoutes,
    secretRoutes,
    botRoutes,
    universeVaultRoutes,
  ]) {
    api.route("/universes", routes(store));
  }
  app.route("/api/ui", api);
  app.route("/api/v1/platform/users", userRoutes(store));
  app.route("/api/v1/platform", organizationRoutes(store));
  app.route("/api/v1/platform", providerRoutes(store));
  app.route("/api/v1/platform", vaultRuleRoutes(store));
  app.route("/api/v1/platform", templateRoutes(store));
  app.route("/api/v1/universes", watchRoutes(store));
  app.route("/api/v1/universes", demoBlobContent(store));

  // A missing stub surfaces as an ordinary API error in the UI instead of a
  // silent hang, which is how gaps get found.
  app.notFound((c) => {
    const what = `${c.req.method} ${new URL(c.req.url).pathname}`;
    console.warn(`[demo] no stub for ${what}`);
    return c.json({ error: `demo: no stub for ${what}` }, 404);
  });
  app.onError((error, c) => {
    console.error("[demo]", error);
    return c.json({ error: `demo stub failed: ${error.message}` }, 500);
  });
  return app;
}
