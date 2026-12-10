import { describe, expect, it } from "vitest";
import {
  credentialOptionValue,
  credentialReferenceInput,
  credentialSelectValue,
  matchingCredentialOption,
  pickCredentialReference,
  unlistedCredentialLabel,
} from "./credential-reference";

const own = { credentialId: "tracker", vault: "own" };
const shared = { credentialId: "tracker", vault: "team" };
const other = { credentialId: "crm", vault: "own" };

describe("credential references", () => {
  it("tells credentials with one id in different vaults apart", () => {
    expect(credentialOptionValue(own)).not.toBe(credentialOptionValue(shared));
    expect(matchingCredentialOption([own, shared], { credentialId: "tracker", vault: "team" })).toBe(shared);
    expect(matchingCredentialOption([own], { credentialId: "tracker", vault: "team" })).toBeUndefined();
    // A vault missing on either side matches any vault.
    expect(matchingCredentialOption([{ credentialId: "tracker" }], shared)).toEqual({ credentialId: "tracker" });
    expect(matchingCredentialOption([own], { credentialId: "tracker" })).toBe(own);
  });

  it("shows an unlisted reference as itself and labels where it lives", () => {
    expect(credentialSelectValue([own], shared)).toBe(credentialOptionValue(shared));
    expect(credentialSelectValue([own], { credentialId: "tracker" })).toBe(credentialOptionValue(own));
    expect(unlistedCredentialLabel([own], shared)).toBe("tracker (in another vault)");
    expect(unlistedCredentialLabel([{ credentialId: "crm" }], shared)).toBe("tracker (unavailable)");
    expect(unlistedCredentialLabel([], shared)).toBe("tracker (unavailable)");
  });

  it("keeps the stored vault until a different credential is picked", () => {
    // Re-picking the unlisted stored reference keeps it whole.
    expect(pickCredentialReference([own], shared, credentialOptionValue(shared))).toEqual(shared);
    // A picked option brings its own vault, even for the same credential id.
    expect(pickCredentialReference([own, other], shared, credentialOptionValue(own))).toEqual(own);
    expect(pickCredentialReference([own, other], shared, credentialOptionValue(other))).toEqual(other);
    // An option that names no vault keeps the stored one for the same credential
    // and drops it for another.
    expect(pickCredentialReference([{ credentialId: "tracker" }], shared, "tracker")).toEqual(shared);
    expect(pickCredentialReference([{ credentialId: "crm" }], shared, "crm")).toEqual({ credentialId: "crm", vault: null });
    expect(pickCredentialReference([own], null, "nothing")).toBeNull();
  });

  it("sends a vault only when one is known", () => {
    expect(credentialReferenceInput(shared)).toEqual(shared);
    expect(credentialReferenceInput({ credentialId: "tracker", vault: null })).toEqual({ credentialId: "tracker" });
  });
});
