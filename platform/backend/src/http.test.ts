import { expect, it, vi } from "vitest";
import { Hono } from "hono";
import { LightspeedApiError } from "@lightspeed-ai/sdk";
import { HTTPException } from "hono/http-exception";
import { AuthorizationRefusal } from "./auth-context.js";
import { withApiErrors } from "./http.js";

it("preserves authorization and transaction refusal status for the app error handler", async () => {
  for (const error of [new AuthorizationRefusal(403, "Organization is disabled"), new HTTPException(409, { message: "Installation was superseded" })]) {
    const app = new Hono();
    app.onError((failure, c) => failure instanceof HTTPException ? c.json({ error: failure.message }, failure.status) : c.json({ error: "unexpected" }, 500));
    app.get("/", c => withApiErrors(c, async () => { throw error; }));
    const response = await app.request("/");
    expect(response.status).toBe(error.status);
    expect(await response.json()).toEqual({ error: error.message });
  }
});

it("keeps untyped database diagnostics out of API responses", async () => {
  const log = vi.spyOn(console, "error").mockImplementation(() => {});
  try {
    const app = new Hono();
    app.get("/", c => withApiErrors(c, async () => { throw new Error("sensitive SQL parameters"); }));
    const response = await app.request("/");
    expect(response.status).toBe(502);
    expect(await response.json()).toEqual({ error: "internal error" });
  } finally { log.mockRestore(); }
});

it("passes the runtime's not-found message through so the caller sees what is missing", async () => {
  const app = new Hono();
  app.get("/", c => withApiErrors(c, async () => {
    throw new LightspeedApiError({ status: 404, kind: "notFound", detail: "workspace not found: team-docs", title: "not found", type: "about:blank" } as never);
  }));
  const response = await app.request("/");
  expect(response.status).toBe(404);
  expect(await response.json()).toEqual({ error: "workspace not found: team-docs" });
});
