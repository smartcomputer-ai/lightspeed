/// Deployment-scoped provider registration and connector health.
import { Hono } from "hono";
import type { DeploymentEnvironmentProviderView } from "@lightspeed-ai/sdk";
import { demoDeploymentAllows } from "../access";
import { demoModelCatalog } from "../fixtures/model-catalog";
import type { DemoStore } from "../store";
import { badRequest, conflict, notFound, readBody } from "./common";

function optionalString(value: unknown): string | undefined {
  return typeof value === "string" && value.trim() ? value.trim() : undefined;
}

/// The controller URL schemes the engine accepts.
const CONTROLLER_ENDPOINT = /^(wss?:\/\/|unix:\/\/\/)[^\s]+$/;
const DATA_ROUTE_BASE = /^wss?:\/\/[^\s]+$/;

/// The base the core derives from a ws:// or wss:// controller endpoint.
function derivedDataRouteBase(controllerEndpoint: string): string | null {
  const match = /^(wss?:\/\/[^/\s]+)/.exec(controllerEndpoint);
  return match ? `${match[1]}/routes` : null;
}

export function adminRoutes(store: DemoStore): Hono {
  const app = new Hono();

  app.use("/admin/environment-providers/*", async (c, next) => {
    if (!demoDeploymentAllows(store, "configureDeployment")) return c.json({ error: "deployment permission required: configureDeployment" }, 403);
    await next();
  });
  app.get("/admin/environment-providers", (c) => c.json([...store.environmentProviders.values()]));

  app.get("/admin/model-catalog", (c) => {
    if (!demoDeploymentAllows(store, "configureDeployment")) return c.json({ error: "deployment permission required: configureDeployment" }, 403);
    return c.json(demoModelCatalog());
  });

  app.put("/admin/environment-providers/:providerId", async (c) => {
    const providerId = c.req.param("providerId").trim();
    if (!providerId) return badRequest(c, "providerId is required");
    const body = await readBody<{
      displayName?: unknown;
      controllerEndpoint?: unknown;
      dataRouteBase?: unknown;
      credential?: unknown;
      clearCredential?: unknown;
    }>(c);
    const controllerEndpoint = optionalString(body.controllerEndpoint);
    if (!controllerEndpoint || !CONTROLLER_ENDPOINT.test(controllerEndpoint)) {
      return badRequest(c, "controllerEndpoint must be a ws://, wss:// or unix:// URL");
    }
    const dataRouteBase = optionalString(body.dataRouteBase);
    if (dataRouteBase && !DATA_ROUTE_BASE.test(dataRouteBase)) {
      return badRequest(c, "dataRouteBase must be a ws:// or wss:// URL");
    }
    if (!dataRouteBase && controllerEndpoint.startsWith("unix://")) {
      return badRequest(c, "a unix:// controller needs a dataRouteBase");
    }
    const credential = optionalString(body.credential);
    if (credential && body.clearCredential === true) {
      return badRequest(c, "credential and clearCredential are mutually exclusive");
    }
    const existing = store.environmentProviders.get(providerId);
    const now = Date.now();
    const effectiveDataRouteBase = dataRouteBase ?? derivedDataRouteBase(controllerEndpoint);
    const provider: DeploymentEnvironmentProviderView = {
      providerId,
      ...(optionalString(body.displayName) ? { displayName: optionalString(body.displayName) } : {}),
      controllerEndpoint,
      ...(dataRouteBase ? { dataRouteBase } : {}),
      ...(effectiveDataRouteBase ? { effectiveDataRouteBase } : {}),
      hasCredential: credential ? true : body.clearCredential === true ? false : existing?.hasCredential ?? false,
      createdAtMs: existing?.createdAtMs ?? now,
      updatedAtMs: now,
    };
    store.environmentProviders.set(providerId, provider);
    return c.json(provider);
  });

  app.delete("/admin/environment-providers/:providerId", (c) => {
    const providerId = c.req.param("providerId");
    const provider = store.environmentProviders.get(providerId);
    if (!provider) return notFound(c);
    if (store.providerRules.some((rule) => rule.providerId === providerId)) {
      return conflict(c, "remove the provider’s distribution rules before deleting it");
    }
    for (const state of store.universes.values()) {
      if ([...state.environments.values()].some((env) =>
        env.state !== "closed" && env.source.type === "provisioned" && env.source.providerId === providerId)) {
        return conflict(c, "close the provider’s open environments before deleting it");
      }
    }
    store.environmentProviders.delete(providerId);
    return c.json(provider);
  });

  return app;
}
