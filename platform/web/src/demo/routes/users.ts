import { Hono } from "hono";
import { USER_OPERATIONS, type PlatformUserView } from "@lightspeed-ai/platform-shared";
import { demoDeploymentAllows } from "../access";
import type { DemoStore, DemoUser } from "../store";

// Demo accounts are local and share state with the password and access controls.
function view(user: DemoUser): PlatformUserView {
  const { id, name, email, emailVerified, role, createdAt, banned } = user;
  return {
    id, name, email, emailVerified, role, createdAt, suspended: banned, emergencyAdmin: false,
    bindingState: "local", identitySource: "local", identity: null, externalId: null,
    expectedIssuer: null, provisionedAt: null, providerCheckedAt: null, revision: 0,
  };
}

export function userRoutes(store: DemoStore): Hono {
  const app = new Hono();
  app.use("*", async (c, next) => {
    if (!demoDeploymentAllows(store, "provisionCompanyUsers")) return c.json({ error: "User management required" }, 403);
    await next();
  });
  app.get("/", (c) => {
    const query = USER_OPERATIONS["platform/users/list"].params.safeParse(c.req.query());
    if (!query.success) return c.json({ error: "Invalid user filters" }, 400);
    const { cursor, limit = 50, identitySource, bindingState, status, email, externalId, search } = query.data;
    const term = search?.toLowerCase();
    const matches = [...store.users.values()].filter((user) =>
      (!identitySource || identitySource === "local") && (!bindingState || bindingState === "local")
      && (!status || user.banned === (status === "suspended"))
      && !externalId && (!email || user.email.toLowerCase() === email.toLowerCase())
      && (!term || user.name.toLowerCase().includes(term) || user.email.toLowerCase().includes(term)));
    const start = cursor ? matches.findIndex((user) => user.id === cursor) + 1 : 0;
    if (cursor && !start) return c.json({ error: "Unknown user cursor" }, 400);
    const users = matches.slice(start, start + limit).map(view);
    return c.json({ users, nextCursor: start + limit < matches.length ? users.at(-1)!.id : null });
  });
  app.get("/lookup", (c) => {
    const query = USER_OPERATIONS["platform/users/get"].params.safeParse(c.req.query());
    if (!query.success) return c.json({ error: "Invalid user lookup" }, 400);
    const user = query.data.userId && store.users.get(query.data.userId);
    return user ? c.json({ user: view(user) }) : c.json({ error: "User not found" }, 404);
  });
  return app;
}
