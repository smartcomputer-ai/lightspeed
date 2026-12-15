import { mkdtempSync, writeFileSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { afterEach, beforeEach, describe, expect, test, vi } from "vitest";
import { loadEnv } from "./env.js";

beforeEach(() => {
  vi.stubEnv("LIGHTSPEED_PLATFORM_API_TOKEN", undefined);
  vi.stubEnv("LIGHTSPEED_PLATFORM_API_TOKEN_FILE", undefined);
  vi.stubEnv("LIGHTSPEED_PLATFORM_APPLICATION_BASE_URL", undefined);
  vi.stubEnv("LIGHTSPEED_PLATFORM_APPLICATION_SERVICES", undefined);
  vi.stubEnv("LIGHTSPEED_PLATFORM_INTERNAL_ORIGIN", undefined);
  vi.stubEnv("LIGHTSPEED_PLATFORM_ALLOW_ANONYMOUS_APPLICATIONS", undefined);
  for (const name of Object.keys(process.env).filter((name) => name.startsWith("LIGHTSPEED_PLATFORM_OIDC_"))) {
    vi.stubEnv(name, "");
  }
  for (const name of [
    "LIGHTSPEED_PLATFORM_DATABASE_URL",
    "LIGHTSPEED_PLATFORM_DATABASE_AUTH_MODE",
    "LIGHTSPEED_PLATFORM_AUTH_SECRET",
    "LIGHTSPEED_PLATFORM_DEV_SEED",
    "LIGHTSPEED_PLATFORM_BASE_URL",
    "LIGHTSPEED_PLATFORM_TRUSTED_ORIGINS",
    "LIGHTSPEED_PLATFORM_GITHUB_CLIENT_ID",
    "LIGHTSPEED_PLATFORM_GITHUB_CLIENT_SECRET",
    "LIGHTSPEED_PLATFORM_PASSWORD_SIGN_IN",
    "LIGHTSPEED_PLATFORM_WORKSPACE_UPLOAD_MAX_BYTES",
    "LIGHTSPEED_PLATFORM_WORKSPACE_UPLOAD_MAX_ENTRIES",
    "LIGHTSPEED_PLATFORM_REGISTRATION_KEYS_ADMIN_ONLY",
    "LIGHTSPEED_PLATFORM_OAUTH_PRIVATE_NETWORKS",
  ]) {
    vi.stubEnv(name, "");
  }
  // Empty means "off" here, so unset is the default.
  vi.stubEnv("LIGHTSPEED_PLATFORM_CONTENT_SECURITY_POLICY", undefined);
});

afterEach(() => {
  vi.unstubAllEnvs();
});

describe("platform environment", () => {
  test("selects database workload identity only when asked", () => {
    vi.stubEnv("LIGHTSPEED_PLATFORM_DATABASE_URL", "postgres://platform");
    vi.stubEnv("LIGHTSPEED_PLATFORM_AUTH_SECRET", "platform-secret");
    vi.stubEnv("AZURE_CLIENT_ID", "client-id");
    vi.stubEnv("AZURE_TENANT_ID", "tenant-id");
    vi.stubEnv("AZURE_FEDERATED_TOKEN_FILE", "/var/run/token");
    expect(loadEnv().databaseWorkloadIdentity).toBeNull();

    vi.stubEnv("LIGHTSPEED_PLATFORM_DATABASE_AUTH_MODE", "workload_identity");
    expect(loadEnv().databaseWorkloadIdentity).toMatchObject({ clientId: "client-id" });
  });

  test("reads workspace upload limits with today's defaults and refuses nonsense", () => {
    vi.stubEnv("LIGHTSPEED_PLATFORM_DATABASE_URL", "postgres://platform");
    vi.stubEnv("LIGHTSPEED_PLATFORM_AUTH_SECRET", "platform-secret");
    expect(loadEnv().workspaceUploadLimits).toEqual({ maxBytes: 1024 ** 4, maxEntries: 10_000 });

    vi.stubEnv("LIGHTSPEED_PLATFORM_WORKSPACE_UPLOAD_MAX_BYTES", String(200 * 1024 * 1024));
    vi.stubEnv("LIGHTSPEED_PLATFORM_WORKSPACE_UPLOAD_MAX_ENTRIES", "50000");
    expect(loadEnv().workspaceUploadLimits).toEqual({ maxBytes: 200 * 1024 * 1024, maxEntries: 50_000 });

    for (const value of ["0", "1.5", "lots", String(1024 ** 4 + 1)]) {
      vi.stubEnv("LIGHTSPEED_PLATFORM_WORKSPACE_UPLOAD_MAX_BYTES", value);
      expect(() => loadEnv(), value).toThrow("LIGHTSPEED_PLATFORM_WORKSPACE_UPLOAD_MAX_BYTES");
    }
  });

  test("reaches no private network for MCP sign-in unless the operator lists it", () => {
    vi.stubEnv("LIGHTSPEED_PLATFORM_DATABASE_URL", "postgres://platform");
    vi.stubEnv("LIGHTSPEED_PLATFORM_AUTH_SECRET", "platform-secret");
    expect(loadEnv().oauthPrivateNetworks?.hosts.size).toBe(0);
    vi.stubEnv("LIGHTSPEED_PLATFORM_OAUTH_PRIVATE_NETWORKS", "localhost,10.0.0.0/8");
    const allowed = loadEnv().oauthPrivateNetworks!;
    expect([...allowed.hosts]).toEqual(["localhost"]);
    expect(allowed.addresses.check("10.2.3.4", "ipv4")).toBe(true);
    vi.stubEnv("LIGHTSPEED_PLATFORM_OAUTH_PRIVATE_NETWORKS", "10.0.0.0/99");
    expect(() => loadEnv()).toThrow(/LIGHTSPEED_PLATFORM_OAUTH_PRIVATE_NETWORKS/);
  });

  test("leaves registration key minting to the stored setting unless the environment decides", () => {
    vi.stubEnv("LIGHTSPEED_PLATFORM_DATABASE_URL", "postgres://platform");
    vi.stubEnv("LIGHTSPEED_PLATFORM_AUTH_SECRET", "platform-secret");
    expect(loadEnv().registrationKeysAdminOnly).toBeUndefined();
    vi.stubEnv("LIGHTSPEED_PLATFORM_REGISTRATION_KEYS_ADMIN_ONLY", "true");
    expect(loadEnv().registrationKeysAdminOnly).toBe(true);
    vi.stubEnv("LIGHTSPEED_PLATFORM_REGISTRATION_KEYS_ADMIN_ONLY", "yes");
    expect(() => loadEnv()).toThrow("LIGHTSPEED_PLATFORM_REGISTRATION_KEYS_ADMIN_ONLY must be true or false");
  });

  test("uses the built-in content security policy unless the environment replaces it or turns it off", () => {
    vi.stubEnv("LIGHTSPEED_PLATFORM_DATABASE_URL", "postgres://platform");
    vi.stubEnv("LIGHTSPEED_PLATFORM_AUTH_SECRET", "platform-secret");
    expect(loadEnv().contentSecurityPolicy).toBeUndefined();
    vi.stubEnv("LIGHTSPEED_PLATFORM_CONTENT_SECURITY_POLICY", " default-src 'self' ");
    expect(loadEnv().contentSecurityPolicy).toBe("default-src 'self'");
    vi.stubEnv("LIGHTSPEED_PLATFORM_CONTENT_SECURITY_POLICY", "");
    expect(loadEnv().contentSecurityPolicy).toBeNull();
  });

  test("loads the Lightspeed platform names", () => {
    vi.stubEnv("LIGHTSPEED_PLATFORM_DATABASE_URL", "postgres://platform");
    vi.stubEnv("LIGHTSPEED_PLATFORM_AUTH_SECRET", "platform-secret");
    vi.stubEnv("LIGHTSPEED_PLATFORM_BASE_URL", "https://platform.example");
    vi.stubEnv(
      "LIGHTSPEED_PLATFORM_TRUSTED_ORIGINS",
      "https://app.example, https://admin.example",
    );

    const env = loadEnv();

    expect(env.databaseUrl).toBe("postgres://platform");
    expect(env.authSecret).toBe("platform-secret");
    expect(env.baseUrl).toBe("https://platform.example");
    expect(env.trustedOrigins).toEqual(["https://app.example", "https://admin.example"]);
    expect(env.devSeed).toBe(false);
  });

  test("requires the Lightspeed platform names", () => {
    expect(() => loadEnv()).toThrowError(
      "Missing required environment variable LIGHTSPEED_PLATFORM_DATABASE_URL",
    );
  });
});

describe("company sign-in configuration", () => {
  const configure = () => {
    vi.stubEnv("LIGHTSPEED_PLATFORM_DATABASE_URL", "postgres://platform");
    vi.stubEnv("LIGHTSPEED_PLATFORM_AUTH_SECRET", "platform-secret");
    vi.stubEnv("LIGHTSPEED_PLATFORM_OIDC_ISSUER", "https://identity.example.test");
    vi.stubEnv("LIGHTSPEED_PLATFORM_OIDC_CLIENT_ID", "lightspeed");
    vi.stubEnv("LIGHTSPEED_PLATFORM_OIDC_CLIENT_SECRET", "synthetic-secret");
    vi.stubEnv("LIGHTSPEED_PLATFORM_OIDC_USER_GROUP", "lightspeed-users");
    vi.stubEnv("LIGHTSPEED_PLATFORM_OIDC_ADMIN_GROUP", "lightspeed-admins");
  };
  test("selects SSO with bounded sessions and emergency-only passwords", () => {
    configure();
    expect(loadEnv()).toMatchObject({ passwordSignIn: "break-glass", oidc: { claimsToken: "id", sessionMaxAgeSeconds: 28800, scopes: ["openid", "profile", "email"], autoSignIn: true, autoCreate: true, bindingMode: "exact" } });
  });
  test.each(["exact", "email", "claim"])("loads %s binding independently of automatic creation", (mode) => {
    configure();
    vi.stubEnv("LIGHTSPEED_PLATFORM_OIDC_AUTO_CREATE", "false");
    vi.stubEnv("LIGHTSPEED_PLATFORM_OIDC_BINDING_MODE", mode);
    if (mode === "claim") {
      vi.stubEnv("LIGHTSPEED_PLATFORM_OIDC_BINDING_CLAIM", "  ");
      expect(() => loadEnv()).toThrow(/OIDC_BINDING_CLAIM/);
      vi.stubEnv("LIGHTSPEED_PLATFORM_OIDC_BINDING_CLAIM", "employee_id");
      expect(loadEnv().oidc?.bindingClaim).toBe("employee_id");
    }
    expect(loadEnv().oidc).toMatchObject({ autoCreate: false, bindingMode: mode });
  });
  test.each([true, false])("loads automatic sign-in as %s", (enabled) => {
    configure();
    vi.stubEnv("LIGHTSPEED_PLATFORM_OIDC_AUTO_SIGN_IN", String(enabled));
    expect(loadEnv().oidc?.autoSignIn).toBe(enabled);
  });
  test("rejects invalid automatic sign-in configuration", () => {
    configure();
    vi.stubEnv("LIGHTSPEED_PLATFORM_OIDC_AUTO_SIGN_IN", "yes");
    expect(() => loadEnv()).toThrow("LIGHTSPEED_PLATFORM_OIDC_AUTO_SIGN_IN must be true or false");
  });
  test("fails on partial configuration instead of restoring password access", () => {
    vi.stubEnv("LIGHTSPEED_PLATFORM_OIDC_CLIENT_ID", "lightspeed");
    expect(() => loadEnv()).toThrow(/OIDC_ISSUER/);
  });
  test.each([
    ["AUTO_CREATE", "yes"], ["BINDING_MODE", "anything"], ["BINDING_MODE", "claim"],
    ["USER_GROUP", "lightspeed-admins"], ["CLAIMS_TOKEN", "anything"], ["SESSION_MAX_AGE_SECONDS", "0"],
    ["SCOPES", "openid offline_access"], ["SCOPES", "email"], ["DISCOVERY_URL", "http://identity.example.test/config"],
  ])("rejects unsafe %s configuration", (name, value) => {
    configure();
    vi.stubEnv(`LIGHTSPEED_PLATFORM_OIDC_${name}`, value);
    expect(() => loadEnv()).toThrow();
  });
  test("requires an access-token audience and permits AD FS's separate discovery URL", () => {
    configure();
    vi.stubEnv("LIGHTSPEED_PLATFORM_OIDC_CLAIMS_TOKEN", "access");
    expect(() => loadEnv()).toThrow(/AUDIENCE/);
    vi.stubEnv("LIGHTSPEED_PLATFORM_OIDC_AUDIENCE", "urn:lightspeed");
    vi.stubEnv("LIGHTSPEED_PLATFORM_OIDC_DISCOVERY_URL", "https://identity.example.test/adfs/.well-known/openid-configuration");
    expect(loadEnv().oidc?.audience).toBe("urn:lightspeed");
  });
  test("refuses ordinary password mode when OIDC is configured", () => {
    configure();
    vi.stubEnv("LIGHTSPEED_PLATFORM_PASSWORD_SIGN_IN", "local");
    expect(() => loadEnv()).toThrow(/PASSWORD_SIGN_IN/);
  });
});


describe("runtime token configuration", () => {
  beforeEach(() => {
    vi.stubEnv("LIGHTSPEED_PLATFORM_DATABASE_URL", "postgres://platform");
    vi.stubEnv("LIGHTSPEED_PLATFORM_AUTH_SECRET", "platform-secret");
  });
  test("accepts an arbitrary runtime token without an API-key prefix", () => {
    const token = "operator-token-with-at-least-32-characters";
    vi.stubEnv("LIGHTSPEED_PLATFORM_API_TOKEN", token);
    expect(loadEnv().lightspeedApiToken).toBe(token);
  });
  test("reads a mounted token and rejects ambiguous sources", () => {
    const directory = mkdtempSync(join(tmpdir(), "platform-token-"));
    try {
      const token = "a".repeat(32);
      const file = join(directory, "token");
      writeFileSync(file, `${token}\r\n`);
      vi.stubEnv("LIGHTSPEED_PLATFORM_API_TOKEN_FILE", file);
      expect(loadEnv().lightspeedApiToken).toBe(token);
      vi.stubEnv("LIGHTSPEED_PLATFORM_API_TOKEN", token);
      expect(() => loadEnv()).toThrow("Set only one");
    } finally { rmSync(directory, { recursive: true }); }
  });
  test.each(["", "short", "x".repeat(32) + "\n", "é".repeat(32), "x".repeat(32) + " "])("refuses an unusable token without printing it", token => {
    vi.stubEnv("LIGHTSPEED_PLATFORM_API_TOKEN", token);
    expect(() => loadEnv()).toThrow("at least 32 printable ASCII");
  });
});

test("application hosts are opt-in, isolated and can be private-only", () => {
  vi.stubEnv("LIGHTSPEED_PLATFORM_DATABASE_URL", "postgres://platform");
  vi.stubEnv("LIGHTSPEED_PLATFORM_AUTH_SECRET", "a".repeat(32));
  vi.stubEnv("LIGHTSPEED_PLATFORM_BASE_URL", "https://platform.example.test");
  expect(loadEnv().applicationBaseUrl).toBeUndefined();
  for (const value of ["https://example.test", "https://platform.example.test", "http://apps.example.test", "https://apps.example.test/path"]) {
    vi.stubEnv("LIGHTSPEED_PLATFORM_APPLICATION_BASE_URL", value);
    expect(() => loadEnv()).toThrow("dedicated HTTPS suffix");
  }
  vi.stubEnv("LIGHTSPEED_PLATFORM_APPLICATION_BASE_URL", "https://apps.example.test");
  expect(() => loadEnv()).toThrow("authenticated runtime");
  vi.stubEnv("LIGHTSPEED_API_URL", "http://runtime/api/v1");
  vi.stubEnv("LIGHTSPEED_PLATFORM_API_TOKEN", "b".repeat(32));
  vi.stubEnv("LIGHTSPEED_PLATFORM_ALLOW_ANONYMOUS_APPLICATIONS", "false");
  for (const bad of ["http://app:3000/path", "http://platform.example.test", "https://dashboard.apps.example.test"]) {
    vi.stubEnv("LIGHTSPEED_PLATFORM_INTERNAL_ORIGIN", bad);
    expect(() => loadEnv()).toThrow("LIGHTSPEED_PLATFORM_INTERNAL_ORIGIN");
  }
  vi.stubEnv("LIGHTSPEED_PLATFORM_INTERNAL_ORIGIN", "http://app:3000");
  expect(loadEnv()).toMatchObject({ internalOrigin: "http://app:3000", applicationBaseUrl: "https://apps.example.test", allowAnonymousApplications: false });
});

test("standalone applications require explicit service scope and dedicated origins", () => {
  vi.stubEnv("LIGHTSPEED_PLATFORM_DATABASE_URL", "postgres://platform");
  vi.stubEnv("LIGHTSPEED_PLATFORM_AUTH_SECRET", "a".repeat(32));
  vi.stubEnv("LIGHTSPEED_PLATFORM_BASE_URL", "https://example.test");
  vi.stubEnv("LIGHTSPEED_PLATFORM_INTERNAL_ORIGIN", "http://app:3000");
  vi.stubEnv("LIGHTSPEED_API_URL", "http://runtime/api/v1");
  vi.stubEnv("LIGHTSPEED_PLATFORM_API_TOKEN", "b".repeat(32));
  const setting = "LIGHTSPEED_PLATFORM_APPLICATION_SERVICES";
  const service = { id: "reporting", name: "Reporting", organizationId: "sales", universeId: null, origin: "http://reports:8080" };
  vi.stubEnv(setting, JSON.stringify([service]));
  expect(() => loadEnv()).toThrow(setting);
  vi.stubEnv("LIGHTSPEED_PLATFORM_APPLICATION_BASE_URL", "https://apps.example.test");
  expect(loadEnv().applicationServices).toEqual([{ ...service, allowPublic: false }]);
  for (const invalid of ["{", JSON.stringify([service, service]), JSON.stringify([{ ...service, universeId: undefined }]),
    ...["file:///tmp", "https://example.test", "http://runtime", "http://app:3000", "https://one.apps.example.test",
      "http://reports:8080/path", "https://secret@reports", "https://reports?query"].map(origin => JSON.stringify([{ ...service, origin }]))]) {
    vi.stubEnv(setting, invalid);
    expect(() => loadEnv()).toThrow(setting);
  }
});
