import { expect, it, vi } from "vitest";
import { schema } from "@lightspeed-ai/platform-db";
import { listUniverseAccesses } from "./routes/universes.js";
import type { AppContext } from "./context.js";
import { userSubject } from "../test/subject-fixture.js";

it("resolves a large deployment inventory in four batched queries without revealing ungranted universes", async () => {
  const organizations = Array.from({ length: 2000 }, (_, index) => ({ id: `organization-${index}`, enabled: true, membershipPolicy: {} }));
  const universes = Array.from({ length: 2000 }, (_, index) => ({ id: crypto.randomUUID(), organizationId: "organization-1", lightspeedUniverseId: crypto.randomUUID(), handle: `work-${index}`, status: "active", accessPolicy: {}, runtimeConfiguration: {} }));
  const tables = new Map<unknown, unknown[]>([
    [schema.organization, organizations],
    [schema.member, [{ organizationId: "organization-1", userId: "caller", role: "creator" }]],
    [schema.universes, universes],
    [schema.universeGrants, [{ universeId: universes[0]!.id, role: "owner" }, { universeId: universes[1]!.id, role: "viewer" }]],
  ]);
  const select = vi.fn(() => ({ from(table: unknown) {
    const rows = tables.get(table); if (!rows) throw new Error("unexpected table");
    const query = { where: () => query, then: (resolve: (value: unknown[]) => unknown) => Promise.resolve(rows).then(resolve) };
    return query;
  } }));
  const result = await listUniverseAccesses({ db: { select }, env: { registrationKeysAdminOnly: false } } as unknown as AppContext, userSubject());
  expect(select).toHaveBeenCalledTimes(4);
  expect(result.map(access => access.role)).toEqual(["owner", "viewer"]);
  expect(result.map(access => access.universe.id)).toEqual([universes[0]!.id, universes[1]!.id]);
});

it("marks universes reached only through platform administration as not direct", async () => {
  const universe = (organizationId: string, handle: string, accessPolicy = {}) => ({ id: crypto.randomUUID(), organizationId, lightspeedUniverseId: crypto.randomUUID(), handle, status: "active", accessPolicy, runtimeConfiguration: {} });
  const member = universe("member-org", "member-work");
  const managed = universe("managed-org", "managed-work");
  const foreign = universe("foreign-org", "foreign-work");
  const granted = universe("foreign-org", "granted-work");
  const declared = universe("foreign-org", "declared-work", { members: [{ email: "caller@example.test", role: "viewer" }] });
  const creatorOnly = universe("creator-org", "creator-work");
  const tables = new Map<unknown, unknown[]>([
    [schema.organization, [
      { id: "member-org", membershipPolicy: {}, baseUniverseRole: "contributor" },
      { id: "managed-org", membershipPolicy: {}, baseUniverseRole: null },
      { id: "foreign-org", membershipPolicy: {}, baseUniverseRole: "owner" },
      { id: "creator-org", membershipPolicy: {}, baseUniverseRole: null },
    ]],
    [schema.member, [
      { organizationId: "member-org", userId: "caller", role: "member" },
      { organizationId: "managed-org", userId: "caller", role: "admin" },
      { organizationId: "creator-org", userId: "caller", role: "creator" },
    ]],
    [schema.universes, [member, managed, foreign, granted, declared, creatorOnly]],
    [schema.universeGrants, [{ universeId: granted.id, role: "viewer" }]],
  ]);
  const select = vi.fn(() => ({ from(table: unknown) {
    const rows = tables.get(table); if (!rows) throw new Error("unexpected table");
    const query = { where: () => query, then: (resolve: (value: unknown[]) => unknown) => Promise.resolve(rows).then(resolve) };
    return query;
  } }));
  const result = await listUniverseAccesses({ db: { select }, env: { registrationKeysAdminOnly: false } } as unknown as AppContext, userSubject("caller", true));
  const direct = Object.fromEntries(result.map(access => [access.universe.handle, access.direct]));
  expect(direct).toEqual({ "member-work": true, "managed-work": true, "foreign-work": false, "granted-work": true, "declared-work": true, "creator-work": false });
  // Platform administration still holds every universe as Owner.
  expect(result.every(access => access.role === "owner")).toBe(true);
});
