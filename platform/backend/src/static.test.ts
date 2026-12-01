import { Hono } from "hono";
import { beforeEach, expect, it, vi } from "vitest";
import { DEFAULT_CONTENT_SECURITY_POLICY, registerWebApp } from "./static.js";

/// A built web app holding index.html and one script, unless `built` is off.
const files = vi.hoisted(() => ({ built: true }));
vi.mock("node:fs/promises", () => {
  const present = (file: string) => files.built && (file.endsWith("/index.html") || file.endsWith("/assets/app.js"));
  return {
    stat: async (file: string) => { if (!present(String(file))) throw new Error("ENOENT"); return { isFile: () => true }; },
    readFile: async (file: string) => { if (!present(String(file))) throw new Error("ENOENT"); return Buffer.from(String(file).endsWith(".html") ? "<!doctype html>" : "export {}"); },
  };
});

beforeEach(() => { files.built = true; });

function app(...policy: [] | [string | null | undefined]) {
  const app = new Hono();
  registerWebApp(app, ...policy);
  return app;
}
const csp = async (served: Hono, path: string) => (await served.request(path)).headers.get("content-security-policy");

it("sends the built-in policy with every page of the web UI", async () => {
  expect(DEFAULT_CONTENT_SECURITY_POLICY).toBe("img-src 'self' data: blob:; connect-src 'self'; frame-ancestors 'none'");
  for (const served of [app(), app(undefined)]) {
    for (const path of ["/app", "/app/u/work/sessions", "/app/index.html"]) {
      expect(await csp(served, path), path).toBe(DEFAULT_CONTENT_SECURITY_POLICY);
    }
  }
});

it("leaves scripts and other assets without a policy", async () => {
  const response = await app().request("/app/assets/app.js");
  expect(response.headers.get("content-type")).toContain("text/javascript");
  expect(response.headers.get("content-security-policy")).toBeNull();
});

it("sends the policy with the page shown before the web UI is built", async () => {
  files.built = false;
  const response = await app().request("/app/sessions");
  expect(await response.text()).toContain("Frontend not built");
  expect(response.headers.get("content-security-policy")).toBe(DEFAULT_CONTENT_SECURITY_POLICY);
});

it("sends a configured policy instead, or none when it is turned off", async () => {
  expect(await csp(app("default-src 'self'"), "/app/sessions")).toBe("default-src 'self'");
  expect(await csp(app(null), "/app/sessions")).toBeNull();
});
