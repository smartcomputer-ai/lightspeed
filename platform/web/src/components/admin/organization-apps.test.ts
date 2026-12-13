import { expect, it } from "vitest";
import { parseRedirectUris, redirectUriProblem, signsEveryoneOut, type OrganizationApp } from "./organization-apps";

const app: OrganizationApp = {
  clientId: "lsa_app", name: "App", organizationId: "team", redirectUris: ["https://app.example.test/callback"], enabled: true,
  universes: { kind: "selected", universeIds: ["u-1", "u-2"] }, tokenEndpointAuthMethod: "client_secret_basic",
  createdBy: "ada", createdAt: "2026-11-01T00:00:00.000Z", updatedAt: "2026-11-01T00:00:00.000Z",
};

it("signs everyone out when an app reaches more, can redirect somewhere new, or is disabled", () => {
  expect(signsEveryoneOut(app, { enabled: false })).toBe(true);
  expect(signsEveryoneOut(app, { redirectUris: ["https://app.example.test/callback", "https://app.example.test/new"] })).toBe(true);
  expect(signsEveryoneOut(app, { universes: { kind: "organization" } })).toBe(true);
  expect(signsEveryoneOut(app, { universes: { kind: "selected", universeIds: ["u-1", "u-3"] } })).toBe(true);
});

it("keeps sign-ins when an app is narrowed or only renamed", () => {
  expect(signsEveryoneOut(app, { redirectUris: [] })).toBe(false);
  expect(signsEveryoneOut(app, { universes: { kind: "selected", universeIds: ["u-2"] } })).toBe(false);
  expect(signsEveryoneOut({ ...app, universes: { kind: "organization" } }, { universes: { kind: "selected", universeIds: ["u-1"] } })).toBe(false);
  expect(signsEveryoneOut({ ...app, enabled: false }, { redirectUris: ["https://app.example.test/new"] })).toBe(false);
  expect(signsEveryoneOut(app, {})).toBe(false);
});

it("reads redirect URIs one per line and accepts only https or http on localhost", () => {
  expect(parseRedirectUris(" https://a.test/cb \n\nhttps://a.test/cb\nhttp://localhost:8501/\n")).toEqual(["https://a.test/cb", "http://localhost:8501/"]);
  for (const uri of ["https://a.test/cb", "http://localhost:8501/cb", "http://127.0.0.1/cb", "http://[::1]:3000/cb"]) expect(redirectUriProblem(uri)).toBeNull();
  expect(redirectUriProblem("http://a.test/cb")).toMatch(/https/);
  expect(redirectUriProblem("https://a.test/cb#x")).toMatch(/fragment/);
  expect(redirectUriProblem("https://user:pw@a.test/cb")).toMatch(/credentials/);
  expect(redirectUriProblem("not a url")).toMatch(/not a URL/);
});
