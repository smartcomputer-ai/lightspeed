import { userSubject } from "../../test/subject-fixture.js";
import { readFile } from "node:fs/promises";
import { PGlite } from "@electric-sql/pglite";
import { drizzle } from "drizzle-orm/pglite";
import { Hono } from "hono";
import { afterAll, beforeAll, expect, it } from "vitest";
import type { ApiVariables, AppContext } from "../context.js";
import { universeRoutes } from "./universes.js";

const database = new PGlite();
const id = "55555555-5555-4555-8555-555555555555";
const migrations = new URL("../../../db/migrations/", import.meta.url);

beforeAll(async () => {
  const journal = JSON.parse(await readFile(new URL("meta/_journal.json", migrations), "utf8")) as { entries: { tag: string }[] };
  for (const entry of journal.entries) {
    await database.exec(await readFile(new URL(`${entry.tag}.sql`, migrations), "utf8"));
  }
  await database.exec(`
    INSERT INTO "user" (id, name, email) VALUES
      ('admin', 'Admin', 'admin@example.test'), ('viewer', 'Viewer', 'viewer@example.test'),
      ('contributor', 'Contributor', 'contributor@example.test'), ('operator', 'Operator', 'operator@example.test');
    INSERT INTO organization (id, name, slug, created_at) VALUES ('org', 'Test', 'test', now());
    INSERT INTO member (id, organization_id, user_id, role, created_at)
      SELECT id, 'org', id, 'member', now() FROM "user";
    INSERT INTO universes (id, organization_id, lightspeed_universe_id, name, handle)
      VALUES ('${id}', 'org', '${id}', 'Test', 'test');
    INSERT INTO universe_grants (universe_id,user_id,role) SELECT '${id}',id,CASE WHEN id='admin' THEN 'owner' ELSE id END FROM "user";
  `);
});
afterAll(async () => database.close());

function request(userId: string, method = "GET", body?: unknown, platformAdmin = false, path = `/${id}`) {
  const app = new Hono<{ Variables: ApiVariables }>();
  app.use("*", async (c, next) => {
    c.set("session", { user: { id: userId, role: platformAdmin ? "admin" : "user" } } as ApiVariables["session"]);
    c.set("auth", userSubject(c.get("session").user.id, c.get("session").user.role === "admin"));
    await next();
  });
  app.route("/", universeRoutes({ db: drizzle(database), env: {} } as unknown as AppContext));
  return app.request(path, { method, headers: { "content-type": "application/json" },
    ...(body !== undefined ? { body: JSON.stringify(body) } : {}),
  });
}

it("starts universes without a default profile", async () => {
  expect(await (await request("viewer")).json()).toMatchObject({ defaultProfileId: null });
});

it.each(["viewer", "contributor", "operator"])("refuses default profile changes by a %s", async role => {
  expect((await request(role, "PATCH", { defaultProfileId: "support" })).status).toBe(403);
});

it("keeps an admin's default profile for every member until cleared", async () => {
  const response = await request("admin", "PATCH", { defaultProfileId: "support" });
  expect(response.status).toBe(200);
  expect(await response.json()).toMatchObject({ defaultProfileId: "support" });
  for (const role of ["viewer", "contributor", "operator"]) {
    expect(await (await request(role)).json()).toMatchObject({ defaultProfileId: "support" });
  }
  // Other changes leave it alone.
  expect((await request("admin", "PATCH", { iconColor: "blue" })).status).toBe(200);
  expect(await (await request("viewer")).json()).toMatchObject({ defaultProfileId: "support" });
  expect((await request("admin", "PATCH", { defaultProfileId: null })).status).toBe(200);
  expect(await (await request("viewer")).json()).toMatchObject({ defaultProfileId: null });
});

it.each(["", "-leading", "has space", "a".repeat(129), 42])("rejects a default profile id the runtime would refuse (%j)", async defaultProfileId => {
  expect((await request("admin", "PATCH", { defaultProfileId })).status).toBe(400);
});
