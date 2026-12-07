import { and, eq, ne } from "drizzle-orm";
import { schema } from "@lightspeed-ai/platform-db";
import type { AppContext } from "./context.js";
import { GateRefusal } from "./runtime-client.js";

/** Why a universe cannot take a handle: another universe in the deployment
 * holds it. Handles are unique across organizations, so the caller may not
 * see the universe that holds it. */
export function universeHandleTakenMessage(handle?: string): string {
  return `${handle ? `The handle "${handle}"` : "This handle"} is already used by another universe in this deployment. Choose another handle.`;
}

export class UniverseHandleCacheConflict extends GateRefusal {
  constructor(handle?: string) { super(409, universeHandleTakenMessage(handle)); }
}

/** Whether a database error is the Platform's unique handle constraint, which
 * a concurrent creation or rename can reach after the check above passed. */
export function isUniverseHandleViolation(error: unknown): boolean {
  const cause = (error as { cause?: { code?: string; constraint?: string } } | null)?.cause;
  return cause?.code === "23505" && cause.constraint === "universes_handle_unique";
}

/** Prevent a known cache collision before mutating runtime. External renames
 * can free a runtime handle while its old Platform cache entry still exists. */
export async function requireAvailableCachedHandle(ctx: AppContext, handle: string, ownUniverseId?: string): Promise<void> {
  const [existing] = await ctx.db.select({ id: schema.universes.id }).from(schema.universes)
    .where(ownUniverseId ? and(eq(schema.universes.handle, handle), ne(schema.universes.id, ownUniverseId)) : eq(schema.universes.handle, handle)).limit(1);
  if (existing) throw new UniverseHandleCacheConflict(handle);
}
