import { describe, expect, it } from "vitest";
import { z } from "zod";

import { PLATFORM_OPERATIONS, environmentProviderRuleInputSchema, personReferenceSchema, templateContentSchema, templateRuleInputSchema, templateSummarySchema, vaultRuleInputSchema } from "./platform-api.js";

const parse = (content: unknown) => templateContentSchema.safeParse(content);
const file = (entry: Record<string, unknown>) => ({ workspaces: [{ workspaceId: "w", files: [{ path: "f", ...entry }] }] });
const messages = (content: unknown) => parse(content).error?.issues.map(issue => issue.message) ?? [];

it("requires an unambiguous owner for a personal organization and excludes shared settings", () => {
  const params = PLATFORM_OPERATIONS["platform/organizations/ensure-personal"].params;
  const profile = { email: "ada@example.test", name: "Ada" };
  const user = { userId: "uid" };
  const directory = { externalId: "employee-1" };
  const identity = { issuer: "https://company.example", subject: "ada" };
  const checkMember = (reference: Record<string, unknown>, valid: boolean) => {
    expect(personReferenceSchema.safeParse(reference).success).toBe(valid);
    expect(PLATFORM_OPERATIONS["platform/organizations/update"].params.safeParse({
      organizationId: "org", membershipPolicy: { members: [{ ...reference, role: "admin" }] },
    }).success).toBe(valid);
    expect(PLATFORM_OPERATIONS["platform/universes/access-policy/put"].params.safeParse({
      universe: "office", policy: { members: [{ ...reference, role: "owner" }] },
    }).success).toBe(valid);
  };
  for (const personal of [{ email: profile.email }, identity, user, directory]) {
    checkMember(personal, true);
    expect(params.safeParse({ handle: "ada", personal }).success).toBe(true);
  }
  for (const personal of [profile, { ...profile, identity }, { ...profile, ...directory }]) {
    checkMember(personal, false);
    expect(params.safeParse({ handle: "ada", personal }).success).toBe(true);
  }
  for (const mixed of [{ ...user, ...directory }, { ...user, ...identity }, { ...identity, email: profile.email },
    { email: profile.email, ...directory }, { subject: "ada" }, { userId: "" }, { externalId: "a\0b" }]) {
    checkMember(mixed, false);
  }
  for (const personal of [null, {}, { ...user, ...directory }, { ...user, ...profile }, { name: "Ada" },
    { subject: "ada" }, { ...identity, email: profile.email }, { ...identity, group: "staff" },
    { ...profile, email: "invalid" }, { ...profile, identity: { subject: "ada" } }, { ...profile, role: "admin" }]) {
    expect(params.safeParse({ handle: "ada", personal }).success).toBe(false);
  }
  expect(params.safeParse({ handle: "ada", personal: user, membershipPolicy: {} }).success).toBe(false);
});

describe("the template contract's file content", () => {
  it("refuses text content with a NUL character, which jsonb cannot store, and accepts it as base64", () => {
    expect(messages(file({ content: "a\u0000b\u0000" }))).toContain("Text content holds no NUL character; give such a file as `contentBase64`.");
    expect(parse({ workspaces: [{ workspaceId: "w", files: [{ path: "d", directory: [{ path: "x", content: "pad\u0000" }] }] }] }).success).toBe(false);
    expect(parse(file({ contentBase64: Buffer.from("a\u0000b\u0000").toString("base64") })).success).toBe(true);
    expect(parse(file({ content: "plain text\n" })).success).toBe(true);
  });

  it("accepts only canonical base64, whose final symbol carries no bits past the last byte", () => {
    for (const value of ["", "AA==", "AQ==", "Ag==", "/w==", "AAA=", "AAE=", "//8=", "AAEC", Buffer.from([0, 1, 2, 3, 255]).toString("base64")]) {
      expect(parse(file({ contentBase64: value })).success, value).toBe(true);
    }
    for (const value of ["AB==", "QR==", "AAB=", "//9=", "AAECAB==", "AAEC=", "A===", "AA"]) {
      expect(parse(file({ contentBase64: value })).success, value).toBe(false);
    }
  });

  it("accepts the encoding of every byte value at both padding lengths", () => {
    for (let byte = 0; byte < 256; byte += 1) {
      expect(parse(file({ contentBase64: Buffer.from([byte]).toString("base64") })).success).toBe(true);
      expect(parse(file({ contentBase64: Buffer.from([0, byte]).toString("base64") })).success).toBe(true);
    }
  });
});

describe("the template contract's length limits", () => {
  const emoji = (count: number) => "\u{1F600}".repeat(count);

  it("counts characters, not UTF-16 units, as the CLI and the configuration schema do", () => {
    expect(parse({ workspaces: [{ workspaceId: "w", displayName: emoji(100) }] }).success).toBe(true);
    expect(parse({ workspaces: [{ workspaceId: "w", displayName: emoji(101) }] }).success).toBe(false);
    expect(parse({ description: emoji(2000) }).success).toBe(true);
    expect(parse({ description: emoji(2001) }).success).toBe(false);
    expect(parse({ tags: [emoji(32)] }).success).toBe(true);
    expect(parse({ tags: [emoji(33)] }).success).toBe(false);
    expect(parse(file({ path: "x".repeat(4097), content: "" })).success).toBe(false);
    expect(parse(file({ path: emoji(4096), content: "" })).success).toBe(true);
    expect(parse(file({ path: emoji(4097), content: "" })).success).toBe(false);
  });

  it("keeps each limit in the exported schema as maxLength", () => {
    const json = JSON.stringify(z.toJSONSchema(templateContentSchema, { io: "input", target: "draft-7" }));
    for (const limit of [100, 2000, 32, 4096]) expect(json).toContain(`"maxLength":${limit}`);
  });
});

describe("the template summary", () => {
  it("describes entryCount by the rule the Platform counts with", () => {
    expect(templateSummarySchema.shape.entryCount.description).toBe("Entries across all sections: each model default slot and each workspace counts as one; vaults do not.");
  });
});

describe("shared distribution contract", () => {
  it("requires an organization exactly for organization-specific grants", () => {
    for (const schema of [environmentProviderRuleInputSchema, templateRuleInputSchema, vaultRuleInputSchema]) {
      for (const scope of ["deployment", "personalOrganizations", "organization"]) {
        const rule = { scope, mode: "required" };
        expect(schema.safeParse(rule).success).toBe(scope !== "organization");
        expect(schema.safeParse({ ...rule, organization: "engineering" }).success).toBe(scope === "organization");
      }
    }
  });
  it("accepts clearing provider choices, but refuses duplicates and extra binding options", () => {
    const { params } = PLATFORM_OPERATIONS["platform/universes/environment-providers/put"];
    const change = { universe: "work", providerIds: [] };
    expect(params.safeParse(change).success).toBe(true);
    expect(params.safeParse({ ...change, providerIds: ["cluster", "cluster"] }).success).toBe(false);
    expect(params.safeParse({ ...change, mode: "required" }).success).toBe(false);
  });
});
