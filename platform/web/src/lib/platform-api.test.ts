import { afterEach, describe, expect, it, vi } from "vitest";

import { platformApi } from "./platform-api";

afterEach(() => vi.unstubAllGlobals());

function recordFetch() {
  const fetch = vi.fn(async (_input: string, _init?: RequestInit) => Response.json({ templates: [] }));
  vi.stubGlobal("fetch", fetch);
  return fetch;
}

describe("platformApi", () => {
  it("sends a read's other parameters in the query string, without a body", async () => {
    const fetch = recordFetch();
    await platformApi("platform/templates/list", { tag: "team a&b" });
    await platformApi("platform/templates/list", {});
    expect(fetch.mock.calls[0]![0]).toBe("/api/v1/platform/templates?tag=team+a%26b");
    expect(fetch.mock.calls[0]![1]?.method).toBe("GET");
    expect(fetch.mock.calls[0]![1]?.body).toBeUndefined();
    expect(fetch.mock.calls[1]![0]).toBe("/api/v1/platform/templates");
  });

  it("puts path fields in the path and the rest of a write in its body", async () => {
    const fetch = recordFetch();
    await platformApi("platform/templates/put", { template: "a/b", dryRun: true });
    expect(fetch.mock.calls[0]![0]).toBe("/api/v1/platform/templates/a%2Fb");
    expect(fetch.mock.calls[0]![1]?.method).toBe("PUT");
    expect(JSON.parse(String(fetch.mock.calls[0]![1]?.body))).toEqual({ dryRun: true });
  });
});
