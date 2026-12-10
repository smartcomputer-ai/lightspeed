import { describe, expect, it } from "vitest";
import { personalDefaultFor, resolveDefaultProfile } from "./default-profile";

describe("resolveDefaultProfile", () => {
  const known = ["support", "research"];

  it("starts without a profile when nobody chose one", () => {
    expect(resolveDefaultProfile(null, null, known)).toEqual({ profileId: null, source: "none" });
  });

  it("uses the universe's default when the member has none", () => {
    expect(resolveDefaultProfile("support", null, known)).toEqual({ profileId: "support", source: "universe" });
  });

  it("prefers the member's own choice, including no profile", () => {
    expect(resolveDefaultProfile("support", { profileId: "research" }, known)).toEqual({ profileId: "research", source: "personal" });
    expect(resolveDefaultProfile("support", { profileId: null }, known)).toEqual({ profileId: null, source: "personal" });
  });

  it("skips profiles deleted since they were chosen", () => {
    expect(resolveDefaultProfile("support", { profileId: "gone" }, known)).toEqual({ profileId: "support", source: "universe" });
    expect(resolveDefaultProfile("gone", null, known)).toEqual({ profileId: null, source: "none" });
  });

  it("trusts the choices while the profiles load", () => {
    expect(resolveDefaultProfile("gone", null, undefined)).toEqual({ profileId: "gone", source: "universe" });
  });
});

describe("personalDefaultFor", () => {
  it("keeps a choice that differs from the universe's", () => {
    expect(personalDefaultFor("research", "support")).toEqual({ profileId: "research" });
    expect(personalDefaultFor(null, "support")).toEqual({ profileId: null });
    expect(personalDefaultFor("research", null)).toEqual({ profileId: "research" });
  });

  it("follows the universe when the choice matches it", () => {
    expect(personalDefaultFor("support", "support")).toBeNull();
    expect(personalDefaultFor(null, null)).toBeNull();
    expect(personalDefaultFor(null, undefined)).toBeNull();
  });
});
