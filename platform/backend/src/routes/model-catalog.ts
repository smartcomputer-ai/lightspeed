import { Hono } from "hono";
import type { AppContext, ApiVariables } from "../context.js";
import { sessionAllows } from "../context.js";
import { withApiErrors } from "../http.js";
import { deploymentClient } from "../runtime-client.js";

/// The deployment's model catalog: the built-in data merged with the
/// catalog files the runtime was started with, read-only. Only Platform
/// Admins see it, as they see the other deployment configuration.
export function modelCatalogAdminRoutes(ctx: AppContext) {
  const app = new Hono<{ Variables: ApiVariables }>();

  // Scoped to the catalog path: other routers share the admin prefix.
  app.use("/model-catalog", async (c, next) => {
    if (!sessionAllows(c.get("session"), "configureDeployment")) {
      return c.json({ error: "deployment permission required: configureDeployment" }, 403);
    }
    await next();
  });

  app.get("/model-catalog", (c) => withApiErrors(c, async () =>
    c.json(await deploymentClient(ctx.env).call("deployment/model-catalog/read", {}))));

  return app;
}
