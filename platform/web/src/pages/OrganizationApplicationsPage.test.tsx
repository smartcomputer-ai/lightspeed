// @vitest-environment jsdom
import { act } from "react";
import { MemoryRouter, Routes, Route } from "react-router-dom";
import { createRoot, type Root } from "react-dom/client";
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { afterEach, beforeEach, expect, it, vi } from "vitest";
import type { ApplicationList, ApplicationView } from "@lightspeed-ai/platform-shared";
const { organizationActions } = await vi.hoisted(() => import("@lightspeed-ai/platform-shared"));
import { OrganizationApplicationsPage } from "./OrganizationApplicationsPage";
import { waitForUi } from "@/test/wait-for-ui";

const mocks = vi.hoisted(() => ({ platformApi: vi.fn(), api: vi.fn(), role: "admin" }));
vi.mock("@/lib/platform-api", () => ({
  platformApi: mocks.platformApi,
  useOrganizations: () => ({
    isLoading: false,
    data: { canCreate: false, organizations: [{ id: "team", name: "Team", personal: false, role: mocks.role, actions: [...organizationActions([mocks.role as never])] }] },
  }),
}));
vi.mock("@/api", async (original) => ({ ...await original<typeof import("@/api")>(), api: mocks.api }));
vi.mock("@/lib/universes", () => ({
  useUniverses: () => ({ isPending: false, error: null, data: [
    { id: "p1", lightspeedUniverseId: "11111111-1111-4111-8111-111111111111", organizationId: "team", name: "Research", handle: "research", status: "active" },
    { id: "p2", lightspeedUniverseId: "22222222-2222-4222-8222-222222222222", organizationId: "team", name: "Sales", handle: "sales", status: "active" },
    { id: "p3", lightspeedUniverseId: "33333333-3333-4333-8333-333333333333", organizationId: "other", name: "Elsewhere", handle: "elsewhere", status: "active" },
  ] }),
}));

const RESEARCH = "11111111-1111-4111-8111-111111111111";
const dashboard = {
  clientId: "lsa_dashboard", name: "Dashboard", organizationId: "team", redirectUris: ["https://dash.example.test/callback"], enabled: true,
  universes: { kind: "selected", universeIds: [RESEARCH] }, tokenEndpointAuthMethod: "client_secret_basic",
  createdBy: "ada", createdAt: "2026-11-01T00:00:00.000Z", updatedAt: "2026-11-01T00:00:00.000Z",
};
const signInOnly: ApplicationView = {
  id: "app-dashboard", organizationId: "team", universeId: null, name: "Dashboard", enabled: true, clientId: "lsa_dashboard", endpoint: null, canManage: true,
};
const ciDashboard: ApplicationView = {
  id: "app-ci", organizationId: "team", universeId: RESEARCH, name: "CI dashboard", enabled: true, clientId: null, canManage: true,
  endpoint: { origin: "https://0b6e.apps.example.test", access: "private", target: { kind: "environment", environmentId: "env-ci" } },
};
let list: ApplicationList;
let root: Root;
let container: HTMLDivElement;
let client: QueryClient;
beforeEach(() => {
  vi.stubGlobal("IS_REACT_ACT_ENVIRONMENT", true);
  vi.stubGlobal("PointerEvent", MouseEvent);
  vi.stubGlobal("matchMedia", vi.fn(() => ({ matches: false, addEventListener: vi.fn(), removeEventListener: vi.fn() })));
  mocks.role = "admin";
  list = { applications: [ciDashboard, signInOnly], services: [], canPublish: true, allowPublic: true };
  mocks.api.mockReset().mockImplementation(async (method: string, path: string) => {
    if (method === "GET") return list;
    if (path.endsWith("/oauth")) return { app: { ...dashboard, clientId: "lsa_ci", name: "CI dashboard" }, clientSecret: "lss_ci_secret" };
    if (method === "DELETE") return { unpublished: true };
    return { application: { ...ciDashboard, id: "app-new" } };
  });
  mocks.platformApi.mockReset().mockImplementation(async (operation: string, params: Record<string, unknown>) => {
    if (operation.endsWith("apps/read")) return { app: dashboard };
    if (operation.endsWith("apps/create")) return { app: { ...dashboard, clientId: "lsa_new", name: params.name, redirectUris: params.redirectUris, universes: params.universes }, clientSecret: "lss_secret" };
    if (operation.endsWith("apps/update")) return { app: { ...dashboard, ...params } };
    return {};
  });
  client = new QueryClient({ defaultOptions: { queries: { retry: false, gcTime: Infinity } } });
  container = document.createElement("div");
  document.body.append(container);
  root = createRoot(container);
});
afterEach(async () => {
  await act(async () => root.unmount());
  client.clear();
  container.remove();
  vi.unstubAllGlobals();
});
async function show() {
  await act(async () => root.render(
    <MemoryRouter initialEntries={["/admin/organizations/team/applications"]}>
      <QueryClientProvider client={client}>
        <Routes><Route path="/admin/organizations/:organizationId/applications" element={<OrganizationApplicationsPage />} /></Routes>
      </QueryClientProvider>
    </MemoryRouter>,
  ));
  await waitForUi(() => expect(rows().length).toBeGreaterThan(0));
}
const dialog = () => document.querySelector<HTMLElement>('[role="dialog"]')!;
const alertDialog = () => document.querySelector<HTMLElement>('[role="alertdialog"]');
const button = (name: string, scope: ParentNode = document) =>
  [...scope.querySelectorAll<HTMLButtonElement>("button")].find((node) => (node.getAttribute("aria-label") ?? node.textContent?.trim()) === name)!;
const click = (name: string, scope?: ParentNode) => act(async () => button(name, scope).click());
async function type(node: HTMLInputElement | HTMLTextAreaElement, value: string) {
  await act(async () => {
    Object.getOwnPropertyDescriptor(Object.getPrototypeOf(node), "value")!.set!.call(node, value);
    node.dispatchEvent(new Event("input", { bubbles: true }));
  });
}
const rows = () => [...container.querySelectorAll('table[aria-label="Applications"] tbody tr')];
const open = (name: string) => act(async () =>
  (rows().find((row) => row.textContent?.includes(name))!.querySelector("td") as HTMLElement).click());
const platformCalls = (operation: string) => mocks.platformApi.mock.calls.filter(([candidate]) => candidate === operation);
const writes = () => mocks.api.mock.calls.filter(([method]) => method !== "GET").map(([method, path, body]) => ({ method, path, body }));

it("lists published and OAuth-only applications with their address, universe and status", async () => {
  await show();
  expect(mocks.api).toHaveBeenCalledWith("GET", "/api/ui/organizations/team/applications", undefined, expect.anything());
  const [ci, sign] = rows().map((row) => row.textContent);
  for (const part of ["CI dashboard", "Research", "https://0b6e.apps.example.test", "Private", "Environment env-ci", "Published"]) expect(ci).toContain(part);
  for (const part of ["Dashboard", "Organization-wide", "Not published", "OAuth only"]) expect(sign).toContain(part);
  expect(button("Publish service")).toBeUndefined();
});

it("shows members the list without OAuth controls", async () => {
  mocks.role = "member";
  list = { ...list, applications: [{ ...ciDashboard, canManage: false }], canPublish: false };
  await show();
  expect(button("New OAuth integration")).toBeUndefined();
  await open("CI dashboard");
  expect(dialog().querySelector('section[aria-label="OAuth integration"]')).toBeNull();
  expect(button("Add OAuth integration…", dialog())).toBeUndefined();
  expect(button("Unpublish", dialog())).toBeUndefined();
});

it("unpublishes a universe's application in that universe after confirming", async () => {
  await show();
  await open("CI dashboard");
  expect(dialog().textContent).not.toContain("/.lightspeed/me");
  await click("Unpublish", dialog());
  expect(alertDialog()!.textContent).toContain("the application is removed");
  expect(writes()).toEqual([]);
  await click("Unpublish", alertDialog()!);
  await waitForUi(() => expect(writes()).toEqual([
    { method: "DELETE", path: "/api/ui/universes/p1/applications/app-ci/publication", body: undefined },
  ]));
});

it("adds an OAuth integration to a universe's application in that universe only and shows the secret once", async () => {
  await show();
  await open("CI dashboard");
  const section = dialog().querySelector<HTMLElement>('section[aria-label="OAuth integration"]')!;
  expect(section.textContent).toContain("Private access does not need it");
  expect(section.textContent).not.toMatch(/agree|consent/i);
  expect(dialog().textContent).not.toContain("Sign in with Lightspeed");
  await click("Add OAuth integration…", dialog());
  const form = document.querySelector<HTMLFormElement>('form[aria-label="OAuth integration"]')!;
  expect(form.querySelector<HTMLInputElement>("input")!.value).toBe("CI dashboard");
  expect(form.textContent).not.toContain("Selected universes");
  expect(form.textContent).toContain("only in this application's universe");
  await type(form.querySelector("textarea")!, "https://ci.example.test/callback");
  await act(async () => form.requestSubmit());
  await waitForUi(() => expect(document.body.textContent).toContain("lss_ci_secret"));
  expect(writes()).toEqual([{ method: "POST", path: "/api/ui/organizations/team/applications/app-ci/oauth", body: {
    name: "CI dashboard", redirectUris: ["https://ci.example.test/callback"],
    universes: { kind: "selected", universeIds: [RESEARCH] }, tokenEndpointAuthMethod: "client_secret_basic",
  } }]);
  await click("Done");
  await waitForUi(() => expect(document.body.textContent).not.toContain("lss_ci_secret"));
});

it("publishes an approved service privately unless the service allows public access", async () => {
  list = { ...list, services: [{ id: "grafana", name: "Grafana", allowPublic: false }] };
  await show();
  await click("Publish service");
  const form = document.querySelector<HTMLFormElement>('form[aria-label="Publish application"]')!;
  expect(button("Public", form).disabled).toBe(true);
  expect(button("Private", form).getAttribute("aria-pressed")).toBe("true");
  expect(form.textContent).toContain("Public access is not allowed here.");
  expect(button("Publish", form).disabled).toBe(true);
  await type(form.querySelector<HTMLInputElement>("input[required]")!, "Metrics");
  await act(async () => form.requestSubmit());
  await waitForUi(() => expect(writes()).toEqual([{ method: "POST", path: "/api/ui/organizations/team/applications", body: {
    name: "Metrics", access: "private", target: { kind: "service", serviceId: "grafana" },
  } }]));
  await waitForUi(() => expect(document.querySelector('form[aria-label="Publish application"]')).toBeNull());
});

it("creates an OAuth integration in selected universes and shows its secret once with the connection details", async () => {
  await show();
  await click("New OAuth integration");
  expect(dialog().querySelector('form[aria-label="New OAuth integration"]')).not.toBeNull();
  await type(dialog().querySelector("input")!, "Reports");
  await type(dialog().querySelector("textarea")!, "https://reports.example.test/callback\n\nhttp://localhost:8501/callback\n");
  expect(dialog().textContent).not.toContain("Elsewhere");
  await act(async () => dialog().querySelector<HTMLFormElement>("form")!.requestSubmit());
  expect(dialog().textContent).toContain("Select at least one universe.");
  expect(platformCalls("platform/organizations/apps/create")).toHaveLength(0);
  const sales = [...dialog().querySelectorAll("label")].find((label) => label.textContent?.includes("Sales"))!.querySelector("input")!;
  await act(async () => sales.click());
  await act(async () => dialog().querySelector<HTMLFormElement>("form")!.requestSubmit());
  await waitForUi(() => expect(dialog().textContent).toContain("Save the client secret"));
  expect(platformCalls("platform/organizations/apps/create")[0]![1]).toEqual({
    organizationId: "team", name: "Reports", redirectUris: ["https://reports.example.test/callback", "http://localhost:8501/callback"],
    universes: { kind: "selected", universeIds: ["22222222-2222-4222-8222-222222222222"] }, tokenEndpointAuthMethod: "client_secret_basic",
  });
  const details = dialog().textContent!;
  for (const part of ["lsa_new", "lss_secret", `${window.location.origin}/api/auth`, "/api/auth/.well-known/openid-configuration", "openid profile email offline_access", "S256"]) {
    expect(details).toContain(part);
  }
  await click("Done");
  await waitForUi(() => expect(document.body.textContent).not.toContain("lss_secret"));
});

it("rejects a redirect URI the Platform would refuse", async () => {
  await show();
  await click("New OAuth integration");
  await type(dialog().querySelector("input")!, "Reports");
  await type(dialog().querySelector("textarea")!, "http://reports.example.test/callback");
  await act(async () => dialog().querySelector<HTMLFormElement>("form")!.requestSubmit());
  expect(dialog().textContent).toContain("must use https, or http on localhost");
  expect(platformCalls("platform/organizations/apps/create")).toHaveLength(0);
});

it("edits an application's OAuth integration, confirming a new redirect URI, which signs everyone out", async () => {
  await show();
  await open("Dashboard");
  const name = await waitForUi(() => {
    const node = dialog().querySelector<HTMLInputElement>('form[aria-label="App settings"] input');
    expect(node).not.toBeNull();
    return node!;
  });
  expect(platformCalls("platform/organizations/apps/read")[0]![1]).toEqual({ organizationId: "team", clientId: "lsa_dashboard" });
  const save = dialog().querySelector<HTMLButtonElement>('[data-slot="resource-details-footer"] [data-save-state]')!;
  await type(name, "Dashboard 2");
  expect(dialog().textContent).not.toContain("will be signed out");
  await act(async () => save.click());
  await waitForUi(() => expect(platformCalls("platform/organizations/apps/update")).toHaveLength(1));
  expect(platformCalls("platform/organizations/apps/update")[0]![1]).toMatchObject({ clientId: "lsa_dashboard", name: "Dashboard 2" });

  await type(dialog().querySelector("textarea")!, "https://dash.example.test/callback\nhttps://dash.example.test/other");
  expect(dialog().textContent).toContain("Everyone signed in to this app will be signed out of it and must sign in again.");
  await act(async () => save.click());
  const confirm = await waitForUi(() => { const node = alertDialog(); expect(node).not.toBeNull(); return node!; });
  expect(confirm.textContent).toContain("will be signed out");
  expect(platformCalls("platform/organizations/apps/update")).toHaveLength(1);
  await click("Save", confirm);
  await waitForUi(() => expect(platformCalls("platform/organizations/apps/update")).toHaveLength(2));
  expect(platformCalls("platform/organizations/apps/update")[1]![1]).toMatchObject({ redirectUris: ["https://dash.example.test/callback", "https://dash.example.test/other"] });
});

it("publishes an existing OAuth-only application without creating a second identity", async () => {
  list = { ...list, services: [{ id: "grafana", name: "Grafana", allowPublic: false }] };
  await show();
  await click("Publish service");
  const form = document.querySelector<HTMLFormElement>('form[aria-label="Publish application"]')!;
  const chooser = form.querySelector<HTMLElement>('[aria-label="Application"]')!;
  await act(async () => { chooser.dispatchEvent(new KeyboardEvent("keydown", { key: "ArrowDown", bubbles: true })); });
  const option = () => [...document.querySelectorAll<HTMLElement>('[role="option"]')].find(node => node.textContent?.includes("lsa_dashboard"));
  await waitForUi(() => expect(option()).toBeDefined());
  await act(async () => option()!.click());
  expect(form.textContent).toContain("keeps its OAuth integration");
  await act(async () => form.requestSubmit());
  await waitForUi(() => expect(writes()).toEqual([{ method: "POST", path: "/api/ui/organizations/team/applications", body: {
    applicationId: "app-dashboard", name: "Dashboard", access: "private", target: { kind: "service", serviceId: "grafana" },
  } }]));
});
