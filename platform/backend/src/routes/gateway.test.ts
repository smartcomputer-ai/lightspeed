import { describe, expect, it } from "vitest";
import {
  credentialIdConflictMessage,
  credentialReplaceParams,
  environmentSecretCredentialParams,
  modelEndpointSchema,
  modelProviderRowId,
  modelProviderView,
  sessionCreateSchema,
} from "./gateway.js";

describe("model provider row ids", () => {
  it("namespaces friendly model provider ids exactly once", () => {
    expect(modelProviderRowId("openai")).toBe("model:openai");
    expect(modelProviderRowId("model:anthropic")).toBe("model:anthropic");
  });

  it("presents namespaced rows as friendly provider ids", () => {
    expect(
      modelProviderView({
        providerId: "model:openai",
        config: { type: "modelApiKey" },
      }),
    ).toMatchObject({
      providerId: "openai",
      providerRowId: "model:openai",
      usableForModels: true,
    });
  });

  it("marks legacy unnamespaced rows as unusable", () => {
    expect(
      modelProviderView({
        providerId: "openai",
        config: { type: "modelApiKey" },
      }),
    ).toMatchObject({
      providerId: "openai",
      providerRowId: "openai",
      usableForModels: false,
    });
  });
});

describe("model endpoint headers", () => {
  const endpoint = (headers: unknown) => ({
    baseUrl: "https://router.example/v1",
    apiKinds: ["openai:completions"],
    headers,
  });

  it("accepts a plain value or a credential reference per header", () => {
    const headers = {
      "x-title": { type: "literal", value: "Lightspeed" },
      "x-api-key": { type: "credential", credentialId: "cred_router" },
    };
    expect(modelEndpointSchema.parse(endpoint(headers)).headers).toEqual(headers);
    expect(modelEndpointSchema.parse(endpoint(undefined)).headers).toBeUndefined();
  });

  it("refuses a header that does not say where its value comes from", () => {
    for (const header of [
      "Lightspeed",
      { value: "Lightspeed" },
      { type: "credential" },
      { type: "credential", credentialId: " " },
      { type: "secret", value: "sk-plain" },
    ]) {
      expect(modelEndpointSchema.safeParse(endpoint({ "x-title": header })).success).toBe(false);
    }
    expect(modelEndpointSchema.safeParse(endpoint({ "": { type: "literal", value: "v" } })).success).toBe(false);
  });
});

describe("custom access credential ids", () => {
  it("explains that revoked ids are terminal", () => {
    expect(credentialIdConflictMessage("deploy-token", "revoked")).toContain(
      "revoked access credential and cannot be reused",
    );
  });

  it("distinguishes an active duplicate", () => {
    expect(credentialIdConflictMessage("deploy-token", "active")).toContain(
      'already belongs to an access credential with status "active"',
    );
  });
});

describe("environment secrets", () => {
  it("preserves multiline values exactly and marks their purpose", () => {
    const privateKey = "-----BEGIN OPENSSH PRIVATE KEY-----\nline-1\nline-2\n-----END OPENSSH PRIVATE KEY-----\n";

    expect(
      environmentSecretCredentialParams({
        credentialId: "px-dev-ssh-key",
        displayName: "px-dev SSH key",
        secret: privateKey,
      }),
    ).toEqual({
      credentialId: "px-dev-ssh-key",
      providerId: "environment-secret",
      exposure: "retrievable",
      displayName: "px-dev SSH key",
      secret: privateKey,
    });
  });

});

describe("credential replacement", () => {
  const credential = (overrides: Record<string, unknown>) => ({
    credentialId: "px-dev-ssh-key", providerId: "static", providerKind: "staticToken", exposure: "brokered",
    createdBy: { kind: "local" }, hasSecret: true, hasRefreshToken: false, status: "active",
    leaseCount: 0, createdAtMs: 1, updatedAtMs: 1, ...overrides,
  }) as Parameters<typeof credentialReplaceParams>[0];

  it("forwards the new secret exactly and only a given expiry", () => {
    expect(credentialReplaceParams(credential({}), {
      secret: "-----BEGIN KEY-----\nline\n-----END KEY-----\n",
    })).toEqual({
      credentialId: "px-dev-ssh-key",
      providerId: "static",
      exposure: "brokered",
      secret: "-----BEGIN KEY-----\nline\n-----END KEY-----\n",
    });
    expect(credentialReplaceParams(credential({ credentialId: "cred_1", expiresAtMs: 1 }), { secret: "t", expiresAtMs: 5 }))
      .toMatchObject({ credentialId: "cred_1", secret: "t", expiresAtMs: 5 });
  });

  it("declares the credential again with the settings it has, dropping the old expiry", () => {
    const current = credential({
      exposure: "retrievable", displayName: "Deploy key", subjectHint: "ci", scopes: ["repo"],
      audience: "https://git.example.com", metadata: { product: "ssh" }, expiresAtMs: 99,
    });
    expect(credentialReplaceParams(current, { secret: "new" })).toEqual({
      credentialId: "px-dev-ssh-key",
      providerId: "static",
      exposure: "retrievable",
      secret: "new",
      displayName: "Deploy key",
      subjectHint: "ci",
      scopes: ["repo"],
      audience: "https://git.example.com",
      metadata: { product: "ssh" },
    });
  });
});

describe("external environment request ids", () => {
  it("derives a stable id-safe request id from the endpoint", async () => {
    const { externalEnvironmentRequestId } = await import("./gateway.js");
    expect(externalEnvironmentRequestId("ws://127.0.0.1:19091/")).toBe("external-127-0-0-1-19091");
    expect(externalEnvironmentRequestId("wss://envd.example.com/ws")).toBe(
      "external-envd-example-com-ws",
    );
    expect(externalEnvironmentRequestId("ws://127.0.0.1:19091")).toBe(
      externalEnvironmentRequestId("ws://127.0.0.1:19091/"),
    );
  });
});

describe("session creation setup", () => {
  it("accepts only an advertised agent selector for external launches", () => {
    const engine = { type: "external", environmentId: "devbox", agentId: "codex" };
    expect(sessionCreateSchema.parse({ engine })).toEqual({ engine });
    expect(sessionCreateSchema.safeParse({ engine, profile: { kind: "inline", profile: {} } }).success).toBe(false);
    expect(sessionCreateSchema.safeParse({ engine: { ...engine, argv: ["/bin/echo"] } }).success).toBe(false);
  });
  it("accepts profile-based creation without an environment override", () => {
    const request = { profile: { kind: "named", profileId: "developer" } };
    expect(sessionCreateSchema.parse(request)).toEqual(request);
  });

  it.each([{ type: "none" }, { type: "existing", environmentId: "runner" }, null])(
    "rejects the removed environment override: %j", (environment) => {
      expect(sessionCreateSchema.safeParse({
        profile: { kind: "named", profileId: "developer" }, environment,
      }).success).toBe(false);
    },
  );
});
