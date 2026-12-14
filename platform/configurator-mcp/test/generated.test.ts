import { describe, expect, it } from "vitest";
import { OPERATION_INFO } from "@lightspeed-ai/sdk";
import { GENERATED_TOOLS } from "../src/generated/tools.js";

describe("generated universe tools", () => {
  it("contains the configured universe-method surface and no deployment methods", () => {
    const excluded = new Set([
      "initialize",
      "universe/watch",
      "session/events/follow",
      "blobs/upload",
      "environments/ingress/put",
      "environments/jobs/create",
      "environments/jobs/read",
      "environments/jobs/cancel",
      "environments/registration-keys/create",
      "environments/registration-keys/read",
      "environments/registration-keys/list",
      "environments/registration-keys/revoke",
      "environments/registration-keys/update",
      "environments/registration-keys/rotate",
      "environments/registration-keys/put",
      "environments/registered/put",
      "environments/registered/release",
    ]);
    const expectedMethods = Object.entries(OPERATION_INFO)
      .filter(([method, info]) => (info.scope === "universe" || info.scope === "vault") && !excluded.has(method))
      .map(([method]) => method)
      .sort();
    expect(GENERATED_TOOLS.map((tool) => tool.method).sort()).toEqual(expectedMethods);
    expect(new Set(GENERATED_TOOLS.map((tool) => tool.name)).size).toBe(expectedMethods.length);
    expect(GENERATED_TOOLS.find((tool) => tool.method === "providers/installations/connect")?.name).toBe(
      "lightspeed_providers_installations_connect",
    );
    expect(GENERATED_TOOLS.some((tool) => tool.method.startsWith("deployment/"))).toBe(false);
    expect(GENERATED_TOOLS.filter((tool) => tool.ownVault).map((tool) => tool.method).sort()).toEqual(
      Object.entries(OPERATION_INFO).filter(([, info]) => info.scope === "vault").map(([method]) => method).sort(),
    );
    for (const tool of GENERATED_TOOLS.filter((candidate) => candidate.ownVault)) {
      expect(Object.keys(tool.inputSchema.properties as object), tool.method).not.toContain("vault");
      expect((tool.inputSchema.required as string[] | undefined) ?? [], tool.method).not.toContain("vault");
    }
    expect(GENERATED_TOOLS.find((tool) => tool.method === "session/config/put")?.name).toBe(
      "lightspeed_session_config_put",
    );
    expect(GENERATED_TOOLS.map((tool) => tool.method)).not.toEqual(
      expect.arrayContaining([
        "initialize",
        "universe/watch",
        "session/events/follow",
        "environments/ingress/put",
        "environments/jobs/create",
        "environments/jobs/read",
        "environments/jobs/cancel",
        "environments/registration-keys/create",
        "environments/registration-keys/put",
        "environments/registration-keys/revoke",
        "environments/registered/put",
        "environments/registered/release",
      ]),
    );
  });

  it("leaves the integration off the session start tool and refuses it as unknown", () => {
    const schema = GENERATED_TOOLS.find((tool) => tool.method === "session/start")?.inputSchema;
    expect(Object.keys(schema?.properties as object)).not.toContain("integration");
    // The generator writes `false` schemas in this form.
    expect(schema?.additionalProperties).toEqual({ not: {} });
    expect(Object.keys((schema?.definitions ?? {}) as object)).not.toContain("SessionIntegrationInput");
  });

  it("fits every injected tool name under the first-party server label", () => {
    const prefix = "mcp_configurator__";
    for (const tool of GENERATED_TOOLS) {
      const injectedName = `${prefix}${tool.name}`;
      expect(
        new TextEncoder().encode(injectedName).byteLength,
        injectedName,
      ).toBeLessThanOrEqual(64);
    }
  });

  it("emits self-contained object input schemas", () => {
    for (const tool of GENERATED_TOOLS) {
      expect(tool.summary.trim(), `${tool.name} summary`).not.toBe("");
      expect(tool.description.trim(), `${tool.name} description`).not.toBe("");
      expect(tool.inputSchema.type, tool.name).toBe("object");
      const definitions = isRecord(tool.inputSchema.definitions)
        ? tool.inputSchema.definitions
        : {};
      for (const reference of collectReferences(tool.inputSchema)) {
        const prefix = "#/definitions/";
        expect(reference.startsWith(prefix), `${tool.name}: ${reference}`).toBe(true);
        expect(definitions[reference.slice(prefix.length)], `${tool.name}: ${reference}`).toBeDefined();
      }
    }
  });

  it("carries operational method documentation into MCP descriptors", () => {
    expect(GENERATED_TOOLS.find((tool) => tool.method === "credentials/read")).toMatchObject({
      summary: "Read credential metadata",
      description: expect.stringContaining("the secret and any refresh token are never returned"),
    });
  });

  it("preserves literal boolean defaults while normalizing boolean schemas", () => {
    const tool = GENERATED_TOOLS.find((candidate) => candidate.method === "session/config/put");
    const definitions = isRecord(tool?.inputSchema.definitions)
      ? tool.inputSchema.definitions
      : {};
    const environments = definitions.EnvironmentsFeature;
    expect(environments).toMatchObject({
      additionalProperties: { not: {} },
      properties: {
        selection: {
          default: false,
          type: "boolean",
        },
      },
    });
  });
});

function collectReferences(value: unknown): string[] {
  if (Array.isArray(value)) {
    return value.flatMap(collectReferences);
  }
  if (!isRecord(value)) {
    return [];
  }
  return Object.entries(value).flatMap(([key, entry]) =>
    key === "$ref" && typeof entry === "string" ? [entry] : collectReferences(entry),
  );
}

function isRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === "object" && value !== null && !Array.isArray(value);
}
