import type { Db } from "@lightspeed-ai/platform-db";

/// A Platform database stand-in for route tests that need no rows: every
/// `select(...).from(...).where(...)` finds nothing, so the template lock
/// sees no managed resource. The lock itself is tested against a real
/// database in `template-lock.integration.test.ts`.
export const unmanagedDb = { select: () => ({ from: () => ({ where: async () => [] }) }) } as unknown as Db;
