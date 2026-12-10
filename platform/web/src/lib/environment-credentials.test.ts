import { describe, expect, it } from "vitest";
import type { SecretCredential, SecretProvider, SecretsInventory } from "@/api";
import {
  brokeredCredentialNote,
  environmentCredentialAvailable,
  environmentCredentialNeedingValue,
  environmentCredentialOptions,
  environmentCredentialSourceFromValue,
  environmentCredentialSourceLabel,
  environmentCredentialSourceValue,
  environmentCredentialSourceVault,
} from "./environment-credentials";

function credential(
  credentialId: string,
  overrides: Partial<Pick<SecretCredential, "exposure" | "status" | "providerId" | "hasSecret">> = {},
): SecretCredential {
  return {
    credentialId,
    providerId: "environment-secret",
    providerKind: "staticToken",
    status: "active",
    exposure: "retrievable",
    hasSecret: true,
    hasRefreshToken: false,
    leaseCount: 0,
    createdAtMs: 1,
    updatedAtMs: 1,
    ...overrides,
  } as SecretCredential;
}

function provider(providerRowId: string, config: SecretProvider["config"]): SecretProvider {
  return {
    providerId: providerRowId.replace(/^model:/, ""),
    providerRowId,
    usableForModels: true,
    providerKind: config.type === "githubApp" ? "gitHubApp" : config.type,
    config,
    hasSecret: true,
    status: "active",
    createdAtMs: 1,
    updatedAtMs: 1,
  };
}

const inventory = (
  credentials: SecretCredential[],
  providers: SecretProvider[] = [],
): SecretsInventory => ({ credentials, providers });

describe("environment credential sources", () => {
  it("marks a credential without a value in the picker and on an assignment", () => {
    const secrets = inventory([
      credential("deploy-key", { providerId: "static", hasSecret: false }),
      credential("release-token"),
    ]);
    expect(environmentCredentialOptions(secrets).map((option) => option.label)).toEqual([
      "deploy-key · Access credential (no value yet)",
      "release-token · Environment secret",
    ]);
    expect(environmentCredentialNeedingValue({ type: "credential", credentialId: "deploy-key" }, secrets)?.credentialId).toBe("deploy-key");
    expect(environmentCredentialNeedingValue({ type: "credential", credentialId: "release-token" }, secrets)).toBeUndefined();
    expect(environmentCredentialNeedingValue({ type: "providerKey", providerId: "model:openai" }, secrets)).toBeUndefined();
  });

  it("offers only active retrievable credentials", () => {
    const options = environmentCredentialOptions(
      inventory([
        credential("release-token"),
        credential("tracker-token", { exposure: "brokered", providerId: "static" }),
        credential("old-token", { status: "revoked" }),
      ]),
    );
    expect(options.map((option) => option.value)).toEqual(["credential:release-token"]);
  });

  it("offers a provider credential only for a model API key", () => {
    const options = environmentCredentialOptions(
      inventory(
        [],
        [
          provider("model:openai", { type: "modelApiKey" }),
          provider("github", { type: "githubApp", appId: "1", apiBaseUrl: "https://api.github.com" }),
          provider("model:chatgpt", { type: "modelOAuth", credentialId: "g" }),
        ],
      ),
    );
    expect(options.map((option) => option.value)).toEqual(["provider:model:openai"]);
  });

  it("says why brokered credentials are missing from the picker", () => {
    expect(brokeredCredentialNote(inventory([credential("release-token")]))).toBeNull();
    expect(brokeredCredentialNote(undefined)).toBeNull();

    const one = brokeredCredentialNote(
      inventory([credential("release-token"), credential("tracker-token", { exposure: "brokered" })]),
    );
    expect(one).toContain("1 credential is not listed");
    expect(one).toContain("retrievable");

    const two = brokeredCredentialNote(
      inventory([
        credential("a", { exposure: "brokered" }),
        credential("b", { exposure: "brokered" }),
        credential("revoked", { exposure: "brokered", status: "revoked" }),
      ]),
    );
    expect(two).toContain("2 credentials are not listed");
  });

  it("marks a binding to a brokered credential as unavailable", () => {
    const secrets = inventory([
      credential("release-token"),
      credential("tracker-token", { exposure: "brokered" }),
    ]);
    expect(
      environmentCredentialAvailable({ type: "credential", credentialId: "release-token" }, secrets),
    ).toBe(true);
    expect(
      environmentCredentialAvailable({ type: "credential", credentialId: "tracker-token" }, secrets),
    ).toBe(false);
  });

  it("round-trips the two sources and has no other", () => {
    for (const value of ["credential:release-token", "provider:model:openai"]) {
      expect(environmentCredentialSourceValue(environmentCredentialSourceFromValue(value))).toBe(
        value,
      );
    }
    expect(() => environmentCredentialSourceFromValue("secret:authsec_1")).toThrow();
  });
});

describe("environment credential sources from a shared vault", () => {
  const VAULT = "6c696768-7473-4065-8064-0000000000a1";
  const vaults = [
    { vaultId: "universe", own: true, position: 0, handle: null, displayName: null },
    { vaultId: VAULT, own: false, position: 1, handle: "team", displayName: "Team" },
  ];
  const shared = (overrides: Partial<SecretProvider> = {}): SecretProvider => ({ ...provider("model:openai", { type: "modelApiKey" }), vault: VAULT, bindable: true, ...overrides });
  const secrets: SecretsInventory = {
    credentials: [credential("deploy-key")],
    providers: [],
    shared: {
      credentials: [
        { ...credential("tracker", { providerId: "static" }), displayName: "Tracker token", vault: VAULT },
        { ...credential("brokered", { providerId: "static", exposure: "brokered" }), vault: VAULT },
      ],
      providers: [shared(), shared({ providerId: "anthropic", providerRowId: "model:anthropic", bindable: false })],
    },
  };

  it("offers a shared vault's retrievable credentials and the provider keys it lets environments have", () => {
    expect(environmentCredentialOptions(secrets, vaults)).toEqual([
      { value: "credential:deploy-key", label: "deploy-key · Environment secret" },
      { value: `shared-credential:${VAULT}:tracker`, label: "Tracker token · Access credential · shared from Team" },
      { value: `shared-provider:${VAULT}:model:openai`, label: "openai · Model provider API key · shared from Team" },
    ]);
  });

  it("sends the vault of a shared source and none for the universe's own", () => {
    expect(environmentCredentialSourceFromValue(`shared-credential:${VAULT}:tracker`)).toEqual({ type: "credential", credentialId: "tracker", vault: VAULT });
    expect(environmentCredentialSourceFromValue(`shared-provider:${VAULT}:model:openai`)).toEqual({ type: "providerKey", providerId: "model:openai", vault: VAULT });
    expect(environmentCredentialSourceFromValue("credential:deploy-key")).toEqual({ type: "credential", credentialId: "deploy-key" });
    expect(environmentCredentialSourceValue({ type: "credential", credentialId: "tracker", vault: VAULT }, secrets)).toBe(`shared-credential:${VAULT}:tracker`);
    expect(environmentCredentialSourceValue({ type: "credential", credentialId: "deploy-key", vault: "universe" }, secrets)).toBe("credential:deploy-key");
  });

  it("names a stored binding into a shared vault by its vault instead of calling it unavailable", () => {
    const source = { type: "credential", credentialId: "tracker", vault: VAULT } as const;
    expect(environmentCredentialSourceLabel(source, secrets)).toBe("Tracker token");
    expect(environmentCredentialSourceVault(source, secrets, vaults)).toBe("Team");
    expect(environmentCredentialAvailable(source, secrets)).toBe(true);
    expect(environmentCredentialAvailable({ type: "providerKey", providerId: "model:openai", vault: VAULT }, secrets)).toBe(true);
    // What the vault does not let environments have stays unavailable.
    expect(environmentCredentialAvailable({ type: "credential", credentialId: "brokered", vault: VAULT }, secrets)).toBe(false);
    expect(environmentCredentialAvailable({ type: "providerKey", providerId: "model:anthropic", vault: VAULT }, secrets)).toBe(false);
    // The universe's own vault is not a shared one.
    expect(environmentCredentialSourceVault({ type: "credential", credentialId: "deploy-key", vault: "universe" }, secrets, vaults)).toBeNull();
  });
});
