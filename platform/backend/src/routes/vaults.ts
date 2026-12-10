import { Hono, type Context } from "hono";
import { z } from "zod";
import { LightspeedApiError, type CredentialProviderPutParams, type CredentialView, type UniverseVaultView } from "@lightspeed-ai/sdk";
import { universeHandleSchema } from "@lightspeed-ai/platform-shared";
import type { AppContext, ApiVariables } from "../context.js";
import { sessionAllows } from "../context.js";
import { getAuth } from "../auth-context.js";
import { auditAsSubject } from "../identity-audit.js";
import { parseBody, withApiErrors } from "../http.js";
import { deploymentClient, universeClient } from "../runtime-client.js";
import { deleteSharedVault, resolveSharedVault } from "../vault-attachments.js";
import {
  credentialIdConflictMessage,
  credentialReplaceParams,
  credentialReplaceSchema,
  isModelProvider,
  modelKeyProviderParams,
  modelProviderRowId,
  modelProviderView,
  tokenCredentialCreateSchema,
  vaultModelKeyPutSchema,
} from "./gateway.js";
import { universeForRequest } from "./universes.js";

type ApiContext = Context<{ Variables: ApiVariables }>;

const vaultCreateSchema = z.object({
  handle: universeHandleSchema,
  displayName: z.string().trim().min(1).max(200).optional(),
}).strict();

/// Absent fields keep their values. The runtime keeps a display name once
/// set, so it can be changed but not cleared.
const vaultUpdateSchema = z.object({
  handle: universeHandleSchema.optional(),
  displayName: z.string().trim().min(1).max(200).optional(),
}).strict();

/// A token credential in a shared vault. One that stays inside Lightspeed
/// (brokered) names the URL it may be sent to: any universe using the vault
/// could otherwise point an MCP server of its own at another address and
/// receive the secret there.
const vaultCredentialCreateSchema = tokenCredentialCreateSchema
  .extend({ audience: z.string().trim().url().max(2048).optional() })
  .refine(
    ({ exposure, audience }) => exposure === "retrievable" || Boolean(audience),
    "a credential kept inside Lightspeed needs the URL it may be sent to",
  );

/// The runtime's refusals here are the answer the admin needs (a vault that
/// universes still use, a handle that is taken, a record that still refers
/// to a vault), so their message is passed on as written.
function withVaultErrors(c: ApiContext, fn: () => Promise<Response>): Promise<Response> {
  return withApiErrors(c, async () => {
    try {
      return await fn();
    } catch (error) {
      if (error instanceof LightspeedApiError && error.kind === "conflict") {
        return c.json({ error: error.message }, 409);
      }
      throw error;
    }
  });
}

/// Shared credential vaults: deployment state managed with manageVaults,
/// which among people only Platform Admins hold.
/// Secret values are accepted on the write routes and never returned. A
/// vault's contents go through the vault methods, which address the shared
/// vault (by id or handle) with the deployment's authority.
export function vaultAdminRoutes(ctx: AppContext) {
  const app = new Hono<{ Variables: ApiVariables }>();

  // Scoped to the vault paths: other routers share the admin prefix.
  for (const path of ["/vaults", "/vaults/*"]) {
    app.use(path, async (c, next) => {
      if (!sessionAllows(c.get("session"), "manageVaults")) {
        return c.json({ error: "deployment permission required: manageVaults" }, 403);
      }
      await next();
    });
  }

  app.get("/vaults", (c) => withVaultErrors(c, async () => {
    const response = await deploymentClient(ctx.env).call("deployment/vaults/list", {});
    return c.json(response.vaults ?? []);
  }));

  app.post("/vaults", async (c) => {
    const body = await parseBody(c, vaultCreateSchema);
    if (!body.ok) return body.response;
    return withVaultErrors(c, async () => {
      const response = await deploymentClient(ctx.env).call("deployment/vaults/create", body.data);
      // Creation is idempotent by handle; here an existing handle is a mistake.
      if (!response.created) return c.json({ error: `a vault with the handle ${body.data.handle} already exists` }, 409);
      await auditAsSubject(ctx.db, getAuth(c), { action: "vault.create", targetId: response.vault.vaultId, details: { handle: response.vault.handle } });
      return c.json(response.vault, 201);
    });
  });

  app.get("/vaults/:vault", (c) => withVaultErrors(c, async () => {
    const response = await deploymentClient(ctx.env).call("deployment/vaults/read", { vault: c.req.param("vault") });
    return c.json(response.vault);
  }));

  app.put("/vaults/:vault", async (c) => {
    const body = await parseBody(c, vaultUpdateSchema);
    if (!body.ok) return body.response;
    return withVaultErrors(c, async () => {
      const response = await deploymentClient(ctx.env).call("deployment/vaults/put", { vault: c.req.param("vault"), ...body.data });
      await auditAsSubject(ctx.db, getAuth(c), { action: "vault.update", targetId: response.vault.vaultId, details: { handle: response.vault.handle } });
      return c.json(response.vault);
    });
  });

  /// Removes the vault's rules and detaches it from every universe first;
  /// refused, naming the universes, while one of them still uses it.
  app.delete("/vaults/:vault", (c) => withVaultErrors(c, async () =>
    c.json(await deleteSharedVault(ctx, getAuth(c), c.req.param("vault")))));

  /// The vault's model providers, as the Models pages show a universe's.
  app.get("/vaults/:vault/providers", (c) => withVaultErrors(c, async () => {
    const response = await deploymentClient(ctx.env).call("providers/list", { vault: c.req.param("vault") });
    return c.json((response.providers ?? []).filter(isModelProvider).map(modelProviderView));
  }));

  /// Add a model provider or save one again. Without `replace`, an id the
  /// vault already holds is refused rather than overwritten.
  app.put("/vaults/:vault/providers/:providerId", async (c) => {
    const vault = c.req.param("vault");
    const raw = await c.req.json().catch(() => null) as Record<string, unknown> | null;
    const parsed = vaultModelKeyPutSchema.safeParse({ ...raw, provider: c.req.param("providerId") });
    if (!parsed.success) return c.json({ error: "validation failed", issues: parsed.error.issues }, 400);
    const input = parsed.data;
    return withVaultErrors(c, async () => {
      const client = deploymentClient(ctx.env);
      const providerId = modelProviderRowId(input.provider);
      let existing: string | undefined;
      // Read only when the answer matters: to refuse a second add, or to keep
      // the key of a provider saved without one.
      if (!input.replace || (!input.secret && input.endpoint)) {
        try {
          existing = (await client.call("providers/read", { vault, providerId })).provider.config.type;
        } catch (error) {
          if (!(error instanceof LightspeedApiError && error.kind === "notFound")) throw error;
        }
      }
      if (existing && !input.replace) {
        return c.json({ error: `this vault already has a model provider ${input.provider}` }, 409);
      }
      const params: CredentialProviderPutParams = {
        ...modelKeyProviderParams(input, existing === "modelApiKey"),
        vault,
        ...(input.bindable === undefined ? {} : { bindable: input.bindable }),
      };
      const response = await client.call("providers/put", params);
      await auditAsSubject(ctx.db, getAuth(c), {
        action: "vault.provider.put",
        targetId: response.provider.providerId,
        details: { vault: response.provider.vault, bindable: String(response.provider.bindable) },
      });
      return c.json(modelProviderView(response.provider), response.created ? 201 : 200);
    });
  });

  app.delete("/vaults/:vault/providers/:providerId", (c) => withVaultErrors(c, async () => {
    const response = await deploymentClient(ctx.env).call("providers/delete", {
      vault: c.req.param("vault"),
      providerId: c.req.param("providerId"),
    });
    await auditAsSubject(ctx.db, getAuth(c), { action: "vault.provider.delete", targetId: response.provider.providerId, details: { vault: response.provider.vault } });
    return c.json(modelProviderView(response.provider));
  }));

  /// The vault's GitHub Apps and their installation credentials, read-only:
  /// both are registered and connected with the CLI.
  app.get("/vaults/:vault/github", (c) => withVaultErrors(c, async () => {
    const client = deploymentClient(ctx.env);
    const vault = c.req.param("vault");
    const [providers, credentials] = await Promise.all([
      client.call("providers/list", { vault }),
      client.call("credentials/list", { vault }),
    ]);
    return c.json({
      apps: (providers.providers ?? []).filter((provider) => provider.config.type === "githubApp"),
      credentials: (credentials.credentials ?? []).filter((credential) => credential.providerKind === "gitHubApp"),
    });
  }));

  app.get("/vaults/:vault/credentials", (c) => withVaultErrors(c, async () => {
    const response = await deploymentClient(ctx.env).call("credentials/list", { vault: c.req.param("vault") });
    return c.json(response.credentials ?? []);
  }));

  /// The shared vault a credential write names, by id. The runtime would
  /// take a universe's id as that universe's own vault, whose credentials
  /// belong to the universe (and may be managed by a template); those change
  /// through the universe, never here. Anything else is a 404.
  async function sharedVaultId(reference: string): Promise<string> {
    return (await resolveSharedVault(ctx, reference)).vaultId;
  }

  /// Add a token credential. The runtime allocates an id when none is
  /// chosen; a chosen id already in use is refused, naming whether it is
  /// active or revoked.
  app.post("/vaults/:vault/credentials", async (c) => {
    const body = await parseBody(c, vaultCredentialCreateSchema);
    if (!body.ok) return body.response;
    return withVaultErrors(c, async () => {
      const vault = await sharedVaultId(c.req.param("vault"));
      const client = deploymentClient(ctx.env);
      const credentialId = body.data.credentialId;
      if (credentialId) {
        try {
          const current = await client.call("credentials/read", { vault, credentialId });
          return c.json({ error: credentialIdConflictMessage(credentialId, current.credential.status) }, 409);
        } catch (error) {
          if (!(error instanceof LightspeedApiError && error.kind === "notFound")) throw error;
        }
      }
      let response;
      try {
        response = await client.call("credentials/create", { ...body.data, vault });
      } catch (error) {
        if (credentialId && error instanceof LightspeedApiError && error.kind === "conflict") {
          return c.json({ error: credentialIdConflictMessage(credentialId) }, 409);
        }
        throw error;
      }
      await auditCredential(c, "vault.credential.create", response.credential);
      return c.json(response.credential, 201);
    });
  });

  /// Set or replace a token credential's secret; its settings stay as they are.
  app.post("/vaults/:vault/credentials/:credentialId/replace", async (c) => {
    const body = await parseBody(c, credentialReplaceSchema);
    if (!body.ok) return body.response;
    return withVaultErrors(c, async () => {
      const vault = await sharedVaultId(c.req.param("vault"));
      const client = deploymentClient(ctx.env);
      const current = await client.call("credentials/read", { vault, credentialId: c.req.param("credentialId") });
      const response = await client.call("credentials/put", { ...credentialReplaceParams(current.credential, body.data), vault });
      await auditCredential(c, "vault.credential.replace", response.credential);
      return c.json(response.credential);
    });
  });

  app.delete("/vaults/:vault/credentials/:credentialId", (c) => withVaultErrors(c, async () => {
    const response = await deploymentClient(ctx.env).call("credentials/revoke", {
      vault: await sharedVaultId(c.req.param("vault")),
      credentialId: c.req.param("credentialId"),
    });
    await auditCredential(c, "vault.credential.revoke", response.credential);
    return c.json(response.credential);
  }));

  function auditCredential(c: ApiContext, action: string, credential: CredentialView) {
    return auditAsSubject(ctx.db, getAuth(c), { action, targetId: credential.credentialId, details: { vault: credential.vault, exposure: credential.exposure } });
  }

  return app;
}

/// A universe's vault list: its own vault first, then the shared vaults it
/// uses, in lookup order. Which shared vaults those are is decided by vault
/// rules and the universe's choices (vault-attachments.ts).
export function universeVaultRoutes(ctx: AppContext) {
  const app = new Hono<{ Variables: ApiVariables }>();

  /// Names the vaults for whoever can read the universe, so its pages can
  /// say where a shared credential or provider comes from. Ids, handles and
  /// display names only.
  app.get("/:id/vaults", async (c) => {
    const access = await universeForRequest(ctx, c, c.req.param("id"));
    if (!access) return c.json({ error: "not found" }, 404);
    return withVaultErrors(c, async () => {
      const response = await universeClient(ctx, access.universe, access.caller).call("vaults/list", {});
      return c.json({ vaults: (response.vaults ?? []).map(vaultSummary) });
    });
  });

  return app;
}

/// A vault list entry without what the vault holds.
function vaultSummary({ vaultId, own, position, handle, displayName }: UniverseVaultView) {
  return { vaultId, own, position, handle: handle ?? null, displayName: displayName ?? null };
}
