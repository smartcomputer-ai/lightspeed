import { startProviderSync } from "./environment-provider-attachments.js";
import { startDeclaredUniverseSync } from "./declared-universes.js";
import { platformServer } from "./application-gateway.js";
import { createDb, migrateDb } from "@lightspeed-ai/platform-db";
import { buildApp } from "./api.js";
import { createAuth } from "./auth.js";
import { bootstrapAdmin } from "./bootstrap.js";
import { seedDevelopment } from "./development-seed.js";
import { loadEnv } from "./env.js";
import { reportShadowedBindings } from "./federated-binding.js";
import { reconcileAllUniverseVaults } from "./vault-attachments.js";
import { startTemplateSync } from "./templates.js";

const env = loadEnv();
const { db, pool } = createDb(env.databaseUrl, env.databaseWorkloadIdentity);

console.log("[main] applying migrations…");
await migrateDb({ db, pool });
await bootstrapAdmin(db, env);
await seedDevelopment(db, env);
await reportShadowedBindings(db, env.federation);

const auth = createAuth(db, env);
const context = { db, pool, auth, env };
const app = buildApp(context);
const stopProviderSync = startProviderSync(context);
const stopUniverseSync = startDeclaredUniverseSync(context);
// Applies universe templates to the universes they are linked to: new and
// out-of-date links, and retries after a transient failure.
const stopTemplateSync = startTemplateSync(context);
// Repairs shared vault lists changed behind the Platform's back, and gives
// the development seed's Test universe its vaults.
void reconcileAllUniverseVaults(context).catch(error => {
  console.error("[vaults] Startup repair of universe shared vaults failed", error instanceof Error ? error.message : "unknown error");
});

const server = platformServer(context, app.fetch).listen(env.port, () => {
  console.log(`[main] Lightspeed platform listening on :${env.port}`);
});

for (const signal of ["SIGINT", "SIGTERM"] as const) {
  process.on(signal, () => {
    console.log(`[main] ${signal} — shutting down`);
    stopProviderSync();
    stopUniverseSync();
    stopTemplateSync();
    server.close(() => {
      void pool.end().finally(() => process.exit(0));
    });
  });
}
