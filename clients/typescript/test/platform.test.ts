import { describe, expect, it, vi } from "vitest";
import { LightspeedClient } from "../src/index.js";

describe("native Platform transport", () => {
  it("keeps deployment prefixes, removes path fields from JSON, and uses the same credential", async () => {
    const fetch = vi.fn<typeof globalThis.fetch>(async (url, init) => {
      expect(String(url)).toBe("https://host/lightspeed/api/v1/platform/organizations/organization%2Fone/universes");
      expect(init?.method).toBe("POST");
      expect(new Headers(init?.headers).get("authorization")).toBe("Bearer personal-key");
      expect(JSON.parse(String(init?.body))).toEqual({ name: "Sandbox", protected: false });
      return Response.json({ universe: { id: "u" } });
    });
    const client = new LightspeedClient({ endpoint: "https://host/lightspeed/api/v1", token: "personal-key", fetch });
    expect(await client.call("platform/universes/create", { organizationId: "organization/one", name: "Sandbox", protected: false })).toEqual({ universe: { id: "u" } });
    expect(fetch).toHaveBeenCalledTimes(1);
  });
  it("rejects path traversal before sending and preserves structured denials", async () => {
    const fetch = vi.fn<typeof globalThis.fetch>(async () => Response.json({ type: "about:blank", title: "Forbidden", status: 403, kind: "forbidden", detail: "Outside key scope" }, { status: 403 }));
    const client = new LightspeedClient({ endpoint: "https://host/api/v1", fetch });
    await expect(client.call("platform/organizations/read", { organizationId: ".." })).rejects.toThrow("Invalid path");
    expect(fetch).not.toHaveBeenCalled();
    await expect(client.call("platform/organizations/read", { organizationId: "organization" })).rejects.toMatchObject({ status: 403, kind: "forbidden", message: "Outside key scope" });
  });
});

it("generated native helpers use the same dynamic call path and object parameters", async () => {
  const fetch = vi.fn<typeof globalThis.fetch>(async () => Response.json({ organizations: [] }));
  const client = new LightspeedClient({ endpoint: "https://host", fetch });
  const call = vi.spyOn(client, "call");
  await client.platform.listOrganizations();
  expect(call).toHaveBeenCalledWith("platform/organizations/list", {}, {});
  await client.platform.readOrganization({ organizationId: "a/b" });
  expect(String(fetch.mock.calls[1]![0])).toBe("https://host/api/v1/platform/organizations/a%2Fb");
});
it("addresses service users and their credentials within an explicit organization", async () => {
  const fetch = vi.fn<typeof globalThis.fetch>(async () => Response.json({ serviceUsers: [] }));
  const client = new LightspeedClient({ endpoint: "https://host", fetch });
  await client.platform.listServiceUsers({ organizationId: "team/a" });
  await client.platform.createServiceUserApiKey({ organizationId: "team/a", serviceUserId: "worker/b", name: "Automation" });
  expect(String(fetch.mock.calls[0]![0])).toBe("https://host/api/v1/platform/organizations/team%2Fa/service-users");
  expect(String(fetch.mock.calls[1]![0])).toBe("https://host/api/v1/platform/organizations/team%2Fa/service-users/worker%2Fb/credentials");
  expect(JSON.parse(String(fetch.mock.calls[1]![1]?.body))).toEqual({ name: "Automation" });
});
it("sends a read's other parameters in the query string, without a body", async () => {
  const fetch = vi.fn<typeof globalThis.fetch>(async () => Response.json({ templates: [] }));
  const client = new LightspeedClient({ endpoint: "https://host/base", fetch });
  await client.platform.listTemplates({ tag: "team a&b" });
  await client.platform.listTemplates();
  expect(String(fetch.mock.calls[0]![0])).toBe("https://host/base/api/v1/platform/templates?tag=team+a%26b");
  expect(fetch.mock.calls[0]![1]?.method).toBe("GET");
  expect(fetch.mock.calls[0]![1]?.body).toBeUndefined();
  expect(String(fetch.mock.calls[1]![0])).toBe("https://host/base/api/v1/platform/templates");
});
it("sends a delete's options in a JSON body and a plain delete without one", async () => {
  const fetch = vi.fn<typeof globalThis.fetch>(async () => Response.json({}));
  const client = new LightspeedClient({ endpoint: "https://host", fetch });
  await client.platform.deleteTemplate({ template: "a/b", dryRun: true });
  await client.platform.deleteTemplate({ template: "a" });
  expect(String(fetch.mock.calls[0]![0])).toBe("https://host/api/v1/platform/templates/a%2Fb");
  expect(fetch.mock.calls[0]![1]?.method).toBe("DELETE");
  expect(JSON.parse(String(fetch.mock.calls[0]![1]?.body))).toEqual({ dryRun: true });
  expect(String(fetch.mock.calls[1]![0])).toBe("https://host/api/v1/platform/templates/a");
  expect(fetch.mock.calls[1]![1]?.body).toBeUndefined();
});
it("refuses redirects before rotating credentials", async () => {
  const onSessionToken = vi.fn();
  const client = new LightspeedClient({ endpoint: "https://host", token: "secret", onSessionToken, fetch: async (_url, init) => {
    expect(init?.redirect).toBe("manual"); return new Response(null, { status: 302, headers: { location: "https://other.test", "set-auth-token": "other-secret" } });
  } });
  await expect(client.platform.listOrganizations()).rejects.toThrow("redirects");
  expect(onSessionToken).not.toHaveBeenCalled();
});
it("types Platform discovery without adding identity fields to runtime metadata", async () => {
  const client = new LightspeedClient({ endpoint: "https://host", fetch: async () => Response.json({ runtime: "platform", platform: { principal: { kind: "user", id: "person", name: "Ada", platformAdmin: false }, organizations: [], restrictions: {}, credential: { kind: "personalKey", id: "key" } } }) });
  const connection = await client.initialize();
  if (connection.runtime !== "platform") throw new Error("Expected Platform discovery");
  expect(connection.platform.principal.name).toBe("Ada");
  expect(connection.platform.principal.platformAdmin).toBe(false);
  expect(connection.platform.credential.kind).toBe("personalKey");
});
describe("deployment user provisioning", () => {
  const user = (id: string) => ({ id, name: id, email: `${id}@example.com`, emailVerified: true, role: "user", emergencyAdmin: false, identitySource: "company", externalId: id, bindingState: "unbound", suspended: false, identity: null, expectedIssuer: null, revision: 0, createdAt: "2026-12-14T00:00:00.000Z", provisionedAt: null });
  it("puts by external ID, looks users up in the query string, and keeps the user ID in the path of changes", async () => {
    const fetch = vi.fn<typeof globalThis.fetch>(async () => Response.json({ user: user("a"), created: true }));
    const client = new LightspeedClient({ endpoint: "https://host/base", token: "workload", fetch });
    await client.platform.putPlatformUser({ externalId: "dir/42", name: "Ada", email: "ada@example.com", identity: { issuer: "https://id.example.com", subject: "s" } });
    await client.platform.getPlatformUser({ externalId: "dir/42" });
    await client.platform.resetPlatformUserIdentity({ userId: "user/a", expectedRevision: 2, reason: "Lost device" });
    await client.platform.suspendPlatformUser({ userId: "user/a", reason: "Left" });
    await client.platform.restorePlatformUser({ userId: "user/a", reason: "Back", expectedRevision: 3 });
    const sent = fetch.mock.calls.map(([url, init]) => [init?.method, String(url), init?.body === undefined ? undefined : JSON.parse(String(init.body))]);
    expect(sent).toEqual([
      ["PUT", "https://host/base/api/v1/platform/users", { externalId: "dir/42", name: "Ada", email: "ada@example.com", identity: { issuer: "https://id.example.com", subject: "s" } }],
      ["GET", "https://host/base/api/v1/platform/users/lookup?externalId=dir%2F42", undefined],
      ["POST", "https://host/base/api/v1/platform/users/user%2Fa/reset-identity", { expectedRevision: 2, reason: "Lost device" }],
      ["POST", "https://host/base/api/v1/platform/users/user%2Fa/suspend", { reason: "Left" }],
      ["POST", "https://host/base/api/v1/platform/users/user%2Fa/restore", { reason: "Back", expectedRevision: 3 }],
    ]);
  });
  it("iterates every page with the same filter and limit", async () => {
    const fetch = vi.fn<typeof globalThis.fetch>(async (url) => new URL(String(url)).searchParams.get("cursor") === "c1"
      ? Response.json({ users: [user("b")], nextCursor: null })
      : Response.json({ users: [user("a")], nextCursor: "c1" }));
    const client = new LightspeedClient({ endpoint: "https://host", fetch });
    const ids: string[] = [];
    for await (const listed of client.iteratePlatformUsers({ status: "active", limit: 1 })) ids.push(listed.id);
    expect(ids).toEqual(["a", "b"]);
    expect(fetch.mock.calls.map(([url]) => String(url))).toEqual([
      "https://host/api/v1/platform/users?status=active&limit=1",
      "https://host/api/v1/platform/users?status=active&limit=1&cursor=c1",
    ]);
  });
  it("stops pulling pages when the caller stops and refuses a repeated cursor", async () => {
    const fetch = vi.fn<typeof globalThis.fetch>(async () => Response.json({ users: [user("a"), user("b")], nextCursor: "same" }));
    const client = new LightspeedClient({ endpoint: "https://host", fetch });
    for await (const _ of client.iteratePlatformUsers()) break;
    expect(fetch).toHaveBeenCalledTimes(1);
    const consume = async () => { for await (const _ of client.iteratePlatformUsers()) { /* drain */ } };
    await expect(consume()).rejects.toThrow("same user list cursor");
    expect(fetch).toHaveBeenCalledTimes(3);
  });
});
