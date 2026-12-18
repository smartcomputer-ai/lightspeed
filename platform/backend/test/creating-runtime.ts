import { HTTP_CONTRACT_REVISION } from "@lightspeed-ai/sdk/server";
import { decodeHttpRequest, problemResponse } from "../../test/http-fixture.js";

/** Minimal runtime for Platform tests that create universes before configuring them. */
export function creatingRuntime(created: Map<string, string>, observe: (request: ReturnType<typeof decodeHttpRequest>) => void) {
  return async (url: string | Request | URL, init?: RequestInit) => {
    const body = init?.body ? await new Response(init.body).text() : null;
    const request = decodeHttpRequest(url, { ...init, body });
    if (request.operation === "initialize") return Response.json({ runtime: "runtime", contractRevision: HTTP_CONTRACT_REVISION, caller: { single: false }, serverInfo: { name: "Runtime", version: "1" } });
    observe(request);
    const params = request.params as Record<string, string>;
    const id = params.universeId ?? params.universe ?? request.universe ?? "";
    const view = () => ({ universeId: id, handle: created.get(id), metadata: {}, protected: false, expiresAtMs: null, createdAtMs: 1, sessions: 0, profiles: 0, workspaces: 0, blobBytes: 0 });
    switch (request.operation) {
      case "deployment/vaults/list": return Response.json({ vaults: [] });
      case "deployment/universes/list": return Response.json({ universes: [...created.keys()].map(universeId => ({ universeId })) });
      case "deployment/universes/create": created.set(id, params.handle!); return Response.json({ created: true, universe: view() });
      case "deployment/universes/read": case "deployment/universes/configuration/put":
        return created.has(id) ? Response.json({ universe: view() }) : problemResponse({ status: 404, kind: "notFound", detail: "universe not found" });
      default: return Response.json({});
    }
  };
}
