import { expect, it } from "vitest";
import type { AuthContext } from "./auth-context.js";
import { deploymentAllows, enforceRestrictions, principalDeploymentActions, principalIdentity, requireCredentialManagement } from "./auth-context.js";
import { principalAllowed } from "./auth-access.js";
import { identityEnv } from "../test/identity-fixture.js";
import { serviceUserSubject, userSubject } from "../test/subject-fixture.js";
import { DEPLOYMENT_ACTIONS } from "@lightspeed-ai/platform-shared";

const administrator = (restrictions: AuthContext["credential"]["restrictions"]): AuthContext => ({
  principal: { kind: "user", id: "u", user: {} as never, platformAdmin: true },
  actorId: "u", credential: { kind: "personalKey", id: "key", restrictions },
});
it("keeps credential ceilings in force for deployment administrators", () => {
  const auth = administrator({ organizationIds: ["a"], universeIds: ["v"], operations: ["profiles/read"], readOnly: true });
  expect(() => enforceRestrictions(auth, { operation: "profiles/read", organizationId: "a", universeId: "v" })).not.toThrow();
  for (const target of [
    { operation: "profiles/put", organizationId: "a", universeId: "v", write: true },
    { operation: "profiles/read", organizationId: "other", universeId: "v" },
    { operation: "profiles/read", organizationId: "a", universeId: "other" },
    { operation: "profiles/read", organizationId: "a", createUniverse: true },
  ]) expect(() => enforceRestrictions(auth, target)).toThrow();
});
it("universe-scoped credentials cannot mutate their containing organization or create universes", () => {
  const auth = administrator({ universeIds: ["v"], allowUniverseCreation: true });
  expect(() => enforceRestrictions(auth, { operation: "platform/organizations/update", organizationId: "a", write: true })).toThrow();
  expect(() => enforceRestrictions(auth, { operation: "platform/universes/create", organizationId: "a", createUniverse: true })).toThrow();
});
it("API keys cannot mint broader credentials even when unrestricted", () => {
  expect(() => requireCredentialManagement(administrator({}))).toThrow();
  const auth = administrator({}); auth.credential.kind = "serviceUserKey";
  expect(() => requireCredentialManagement(auth)).toThrow();
});
it("company keys depend on current admission freshness, independently of a browser expiry", () => {
  const now = Date.now();
  const company = { identitySource: "company", oidcIssuer: identityEnv.oidc!.issuer, companyAdmitted: true, providerCheckedAt: new Date(now - 1000) };
  expect(principalAllowed(company, identityEnv, now)).toBe(true);
  expect(principalAllowed({ ...company, providerCheckedAt: new Date(now - identityEnv.oidc!.sessionMaxAgeSeconds * 1000) }, identityEnv, now)).toBe(false);
  expect(principalAllowed({ ...company, companyAdmitted: false }, identityEnv, now)).toBe(false);
  expect(principalAllowed({ ...company, banned: true }, identityEnv, now)).toBe(false);
  expect(principalAllowed({ ...company, providerCheckedAt: new Date(now + 1) }, identityEnv, now)).toBe(false);
});
it("gives people and service users the deployment actions they had, and a deployment workload exactly its own", () => {
  const serviceUser = serviceUserSubject({ id: "s", organizationId: "o", name: "CI", enabled: true, role: "admin", createdAt: new Date(), updatedAt: new Date() });
  const workload: AuthContext = {
    principal: { kind: "deploymentWorkload", name: "config", actions: new Set(["manageTemplates"]), workload: { issuer: "https://issuer", subject: "s" }, platformAdmin: false },
    actorId: "deploymentWorkload:config", credential: { kind: "federated", id: "config", restrictions: {} },
  };
  expect(principalDeploymentActions(userSubject("admin", true).principal)).toEqual([...DEPLOYMENT_ACTIONS]);
  for (const action of DEPLOYMENT_ACTIONS) {
    expect(deploymentAllows(userSubject("admin", true), action)).toBe(true);
    expect(deploymentAllows(userSubject("person"), action)).toBe(false);
    expect(deploymentAllows(serviceUser, action)).toBe(false);
    expect(deploymentAllows(workload, action), action).toBe(action === "manageTemplates");
  }
  expect(principalDeploymentActions(userSubject("person").principal)).toEqual([]);
  expect(principalDeploymentActions(serviceUser.principal)).toEqual([]);
  expect(principalDeploymentActions(workload.principal)).toEqual(["manageTemplates"]);
  expect(principalIdentity(workload.principal)).toEqual({ kind: "deploymentWorkload", id: "config", name: "config", email: null });
  // Nothing inside an organization or universe, and never credential management.
  expect(() => enforceRestrictions(workload, { operation: "platform/templates/put", write: true })).not.toThrow();
  for (const target of [{ organizationId: "o" }, { universeId: "u" }, { createUniverse: true }]) {
    expect(() => enforceRestrictions(workload, { operation: "x", ...target })).toThrow("no organization or universe access");
  }
  expect(() => requireCredentialManagement(workload)).toThrow();
});
