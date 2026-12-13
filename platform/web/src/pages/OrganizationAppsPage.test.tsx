// @vitest-environment jsdom
import { act } from "react";
import { MemoryRouter, Routes, Route } from "react-router-dom";
import { createRoot, type Root } from "react-dom/client";
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { afterEach, beforeEach, expect, it, vi } from "vitest";
const { organizationActions } = await vi.hoisted(() => import("@lightspeed-ai/platform-shared"));
import { OrganizationApiKeysPage } from "./OrganizationApiKeysPage";
import { waitForUi } from "@/test/wait-for-ui";

const mocks = vi.hoisted(() => ({ api: vi.fn(), role: "admin" }));
vi.mock("@/lib/platform-api", () => ({
  platformApi: mocks.api,
  useOrganizations: () => ({
    isLoading: false,
    data: { canCreate: false, organizations: [{ id: "team", name: "Team", personal: false, role: mocks.role, actions: [...organizationActions([mocks.role as never])] }] },
  }),
}));
vi.mock("@/lib/universes", () => ({
  useUniverses: () => ({ isPending: false, error: null, data: [
    { id: "p1", lightspeedUniverseId: "u-1", organizationId: "team", name: "Research", handle: "research", status: "active" },
    { id: "p2", lightspeedUniverseId: "u-2", organizationId: "team", name: "Sales", handle: "sales", status: "active" },
    { id: "p3", lightspeedUniverseId: "u-3", organizationId: "other", name: "Elsewhere", handle: "elsewhere", status: "active" },
  ] }),
}));

const dashboard = {
  clientId: "lsa_dashboard", name: "Dashboard", organizationId: "team", redirectUris: ["https://dash.example.test/callback"], enabled: true,
  universes: { kind: "selected", universeIds: ["u-1"] }, tokenEndpointAuthMethod: "client_secret_basic",
  createdBy: "ada", createdAt: "2026-11-01T00:00:00.000Z", updatedAt: "2026-11-01T00:00:00.000Z",
};
let root: Root;
let container: HTMLDivElement;
let client: QueryClient;
beforeEach(() => {
  vi.stubGlobal("IS_REACT_ACT_ENVIRONMENT", true);
  vi.stubGlobal("PointerEvent", MouseEvent);
  vi.stubGlobal("matchMedia", vi.fn(() => ({ matches: false, addEventListener: vi.fn(), removeEventListener: vi.fn() })));
  mocks.role = "admin";
  mocks.api.mockReset().mockImplementation(async (operation: string, params: Record<string, unknown>) => {
    if (operation.endsWith("apps/list")) return { apps: [dashboard] };
    if (operation.endsWith("apps/create")) return { app: { ...dashboard, clientId: "lsa_new", name: params.name, redirectUris: params.redirectUris, universes: params.universes }, clientSecret: "lss_secret" };
    if (operation.endsWith("apps/update")) return { app: { ...dashboard, ...params } };
    return { credentials: [] };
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
    <MemoryRouter initialEntries={["/admin/organizations/team/api-keys"]}>
      <QueryClientProvider client={client}>
        <Routes><Route path="/admin/organizations/:organizationId/api-keys" element={<OrganizationApiKeysPage />} /></Routes>
      </QueryClientProvider>
    </MemoryRouter>,
  ));
}
const dialog = () => document.querySelector<HTMLElement>('[role="dialog"]')!;
const button = (name: string, scope: ParentNode = document) =>
  [...scope.querySelectorAll<HTMLButtonElement>("button")].find((node) => (node.getAttribute("aria-label") ?? node.textContent?.trim()) === name)!;
const click = (name: string, scope?: ParentNode) => act(async () => button(name, scope).click());
async function type(node: HTMLInputElement | HTMLTextAreaElement, value: string) {
  await act(async () => {
    Object.getOwnPropertyDescriptor(Object.getPrototypeOf(node), "value")!.set!.call(node, value);
    node.dispatchEvent(new Event("input", { bubbles: true }));
  });
}
const rows = () => [...container.querySelectorAll('table[aria-label="Apps"] tbody tr')];
const calls = (operation: string) => mocks.api.mock.calls.filter(([candidate]) => candidate === operation);

it("lists apps with their client, redirect URI, universes and status", async () => {
  await show();
  await waitForUi(() => expect(rows()).toHaveLength(1));
  const text = rows()[0]!.textContent;
  for (const part of ["Dashboard", "lsa_dashboard", "https://dash.example.test/callback", "1 universe", "Enabled"]) expect(text).toContain(part);
});

it("refuses people who cannot manage service users", async () => {
  mocks.role = "member";
  await show();
  expect(container.textContent).toContain("do not have permission to administer it");
  expect(mocks.api).not.toHaveBeenCalled();
});

it("creates an app in selected universes and shows its secret once with the connection details", async () => {
  await show();
  await click("New app");
  await type(dialog().querySelector("input")!, "Reports");
  await type(dialog().querySelector("textarea")!, "https://reports.example.test/callback\n\nhttp://localhost:8501/callback\n");
  expect(dialog().textContent).not.toContain("Elsewhere");
  await act(async () => dialog().querySelector<HTMLFormElement>("form")!.requestSubmit());
  expect(dialog().textContent).toContain("Select at least one universe.");
  expect(calls("platform/organizations/apps/create")).toHaveLength(0);
  const sales = [...dialog().querySelectorAll("label")].find((label) => label.textContent?.includes("Sales"))!.querySelector("input")!;
  await act(async () => sales.click());
  await act(async () => dialog().querySelector<HTMLFormElement>("form")!.requestSubmit());
  await waitForUi(() => expect(dialog().textContent).toContain("Save the client secret"));
  expect(calls("platform/organizations/apps/create")[0]![1]).toEqual({
    organizationId: "team", name: "Reports", redirectUris: ["https://reports.example.test/callback", "http://localhost:8501/callback"],
    universes: { kind: "selected", universeIds: ["u-2"] }, tokenEndpointAuthMethod: "client_secret_basic",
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
  await click("New app");
  await type(dialog().querySelector("input")!, "Reports");
  await type(dialog().querySelector("textarea")!, "http://reports.example.test/callback");
  await act(async () => dialog().querySelector<HTMLFormElement>("form")!.requestSubmit());
  expect(dialog().textContent).toContain("must use https, or http on localhost");
  expect(calls("platform/organizations/apps/create")).toHaveLength(0);
});

it("saves a rename directly but confirms a new redirect URI, which signs everyone out", async () => {
  await show();
  await waitForUi(() => expect(rows()).toHaveLength(1));
  await act(async () => (rows()[0]!.querySelector("td") as HTMLElement).click());
  const name = dialog().querySelector<HTMLInputElement>('form[aria-label="App settings"] input')!;
  const save = dialog().querySelector<HTMLButtonElement>('[data-slot="resource-details-footer"] [data-save-state]')!;
  await type(name, "Dashboard 2");
  expect(dialog().textContent).not.toContain("will be signed out");
  await act(async () => save.click());
  await waitForUi(() => expect(calls("platform/organizations/apps/update")).toHaveLength(1));
  expect(calls("platform/organizations/apps/update")[0]![1]).toMatchObject({ clientId: "lsa_dashboard", name: "Dashboard 2" });

  await type(dialog().querySelector("textarea")!, "https://dash.example.test/callback\nhttps://dash.example.test/other");
  expect(dialog().textContent).toContain("Everyone signed in to this app will be signed out of it and must sign in again.");
  await act(async () => save.click());
  const confirm = await waitForUi(() => { const node = document.querySelector<HTMLElement>('[role="alertdialog"]'); expect(node).not.toBeNull(); return node!; });
  expect(confirm.textContent).toContain("will be signed out");
  expect(calls("platform/organizations/apps/update")).toHaveLength(1);
  await click("Save", confirm);
  await waitForUi(() => expect(calls("platform/organizations/apps/update")).toHaveLength(2));
  expect(calls("platform/organizations/apps/update")[1]![1]).toMatchObject({ redirectUris: ["https://dash.example.test/callback", "https://dash.example.test/other"] });
});
