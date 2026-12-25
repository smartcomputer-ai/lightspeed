import { describe, expect, it, vi } from "vitest";
import { LightspeedClient, type ApiRequest } from "../src/index.js";

function client(respond: () => Response = () => Response.json({ ok: true }), options: { token?: string; onSessionToken?: () => void } = {}) {
  const fetch = vi.fn<typeof globalThis.fetch>(async () => respond());
  return { fetch, client: new LightspeedClient({ endpoint: "https://host/lightspeed/api/v1", fetch, ...options }) };
}

describe("a request outside the operation catalog", () => {
  it("keeps the deployment prefix and encoded identifiers, and uses the client's credential", async () => {
    const { client: api, fetch } = client(undefined, { token: "personal-key" });
    expect(await api.request({ method: "POST", path: "/things/one%2Ftwo/parts", body: { name: "Sandbox", protected: false } })).toEqual({ ok: true });
    const [url, init] = fetch.mock.calls[0]!;
    expect(String(url)).toBe("https://host/lightspeed/api/v1/things/one%2Ftwo/parts");
    expect(init?.method).toBe("POST");
    expect(new Headers(init?.headers).get("authorization")).toBe("Bearer personal-key");
    expect(new Headers(init?.headers).get("content-type")).toBe("application/json");
    expect(JSON.parse(String(init?.body))).toEqual({ name: "Sandbox", protected: false });
  });

  it("encodes the query, leaves out absent values, and sends no body unless given one", async () => {
    const { client: api, fetch } = client();
    await api.request({ method: "GET", path: "/things", query: { tag: "team a&b", limit: 5, all: false, cursor: undefined, owner: null } });
    await api.request({ method: "DELETE", path: "/things/a" });
    await api.request({ method: "DELETE", path: "/things/a", body: { dryRun: true } });
    expect(fetch.mock.calls.map(([url, init]) => [String(url), init?.body])).toEqual([
      ["https://host/lightspeed/api/v1/things?tag=team+a%26b&limit=5&all=false", undefined],
      ["https://host/lightspeed/api/v1/things/a", undefined],
      ["https://host/lightspeed/api/v1/things/a", JSON.stringify({ dryRun: true })],
    ]);
  });

  it.each([
    "things", "", "/", "//other.test/things", "/things/", "/things//a", "/..", "/things/../universes", "/things/%2e%2E/universes", "/things/.%2e", "/./things",
    "/things?all=true", "/things#a", "/a\\b", "/a b", "/a\nb", "https://other.test/things",
  ])("refuses the path %j before sending", async path => {
    const { client: api, fetch } = client();
    await expect(api.request({ method: "GET", path })).rejects.toThrow(TypeError);
    expect(fetch).not.toHaveBeenCalled();
  });

  it("refuses a body on a GET", async () => {
    const { client: api, fetch } = client();
    await expect(api.request({ method: "GET", path: "/things", body: {} } satisfies ApiRequest)).rejects.toThrow("no body");
    expect(fetch).not.toHaveBeenCalled();
  });

  it("preserves structured denials", async () => {
    const { client: api } = client(() => Response.json({ type: "about:blank", title: "Forbidden", status: 403, kind: "forbidden", detail: "Outside key scope" }, { status: 403 }));
    await expect(api.request({ method: "GET", path: "/things" })).rejects.toMatchObject({ status: 403, kind: "forbidden", message: "Outside key scope" });
  });

  it("refuses redirects before accepting a renewed credential", async () => {
    const onSessionToken = vi.fn();
    const { client: api } = client(() => new Response(null, { status: 302, headers: { location: "https://other.test", "set-auth-token": "other-secret" } }), { token: "secret", onSessionToken });
    await expect(api.request({ method: "GET", path: "/things" })).rejects.toThrow("redirects");
    expect(onSessionToken).not.toHaveBeenCalled();
  });
});

it("returns connection details a deployment adds without interpreting them", async () => {
  const { client: api } = client(() => Response.json({ runtime: "platform", platform: { principal: { id: "person" } } }));
  expect(await api.initialize()).toMatchObject({ runtime: "platform", platform: { principal: { id: "person" } } });
});
