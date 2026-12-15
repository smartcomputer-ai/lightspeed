import { describe, expect, it } from "vitest";
import { resolveDistribution } from "./distribution.js";

const universe = { organizationId: "personal", personal: true };
const global = { id: "compute", scope: "deployment", mode: "required", organizationId: null } as const;
const personal = { ...global, scope: "personalOrganizations", mode: "offered" } as const;
const organization = { ...personal, scope: "organization", organizationId: "personal" } as const;

describe("distribution policy", () => {
  it("prioritizes requirements over specific offers regardless of rule order", () => {
    for (const rules of [[global, organization], [organization, global]]) {
      const result = resolveDistribution(rules, universe, rule => rule.id, new Set(["compute"]));
      expect(result.get("compute")).toEqual({ rule: global, attached: true, chosen: false });
    }
  });
  it("shows the most specific offer and ignores choices outside the universe's scope", () => {
    const rules = [personal, organization, { ...organization, id: "other", organizationId: "elsewhere" }];
    const result = resolveDistribution(rules, universe, rule => rule.id, new Set(["other"]));
    expect([...result.values()]).toEqual([{ rule: organization, chosen: false, attached: false }]);
    expect(resolveDistribution(rules, universe, rule => rule.id, new Set(["compute"])).get("compute"))
      .toEqual({ rule: organization, chosen: true, attached: true });
    expect(resolveDistribution([personal], { ...universe, personal: false }, rule => rule.id, new Set(["compute"])).size).toBe(0);
  });
});
