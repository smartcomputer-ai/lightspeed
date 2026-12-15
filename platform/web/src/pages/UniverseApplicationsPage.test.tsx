// @vitest-environment jsdom
import { act } from "react";
import { createRoot, type Root } from "react-dom/client";
import { MemoryRouter } from "react-router-dom";
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { afterEach, beforeEach, expect, it, vi } from "vitest";
import type { ApplicationList, ApplicationView } from "@lightspeed-ai/platform-shared";
const { organizationActions, universeActions } = await vi.hoisted(() => import("@lightspeed-ai/platform-shared"));
import { PermissionIdentityProvider } from "@/lib/permissions";
import { waitForUi } from "@/test/wait-for-ui";
import { UniverseApplicationsPage } from "./UniverseApplicationsPage";

const UNIVERSE = "11111111-1111-4111-8111-111111111111";
const mocks = vi.hoisted(() => ({ api: vi.fn(), role: "viewer", organizationRole: "member" }));
vi.mock("@/api", async (original) => ({ ...await original<typeof import("@/api")>(), api: mocks.api }));
vi.mock("@/lib/platform-api", () => ({ platformApi: vi.fn() }));
vi.mock("@/lib/universes", () => {
  const universe = () => ({
    id: "p1", lightspeedUniverseId: UNIVERSE, organizationId: "team", name: "Research", handle: "research", status: "active",
    role: mocks.role, actions: mocks.role === "none" ? [] : [...universeActions([mocks.role as never])],
    organizationActions: [...organizationActions([mocks.organizationRole as never])],
  });
  return {
    useActiveUniverse: () => ({ universe: universe(), handle: "research", isLoading: false }),
    useUniverses: () => ({ isPending: false, error: null, data: [universe()] }),
  };
});

const preview: ApplicationView = {
  id: "app-preview", organizationId: "team", universeId: UNIVERSE, name: "Preview", enabled: true, clientId: null, canManage: false,
  endpoint: { origin: "https://9a2f.apps.example.test", access: "public", target: { kind: "environment", environmentId: "env-preview" } },
};
const wiki: ApplicationView = {
  id: "app-wiki", organizationId: "team", universeId: null, name: "Team wiki", enabled: true, clientId: null, canManage: false,
  endpoint: { origin: "https://wiki.apps.example.test", access: "private", target: { kind: "service", serviceId: "wiki" } },
};
let universeList: ApplicationList;
let organizationList: ApplicationList;
let root: Root;
let container: HTMLDivElement;
let client: QueryClient;
beforeEach(() => {
  vi.stubGlobal("IS_REACT_ACT_ENVIRONMENT", true);
  vi.stubGlobal("PointerEvent", MouseEvent);
  mocks.role = "viewer";
  mocks.organizationRole = "member";
  universeList = { applications: [preview], services: [], canPublish: false, allowPublic: true };
  organizationList = { applications: [wiki], services: [], canPublish: false, allowPublic: true };
  mocks.api.mockReset().mockImplementation(async (_method: string, path: string) =>
    path.startsWith("/api/ui/universes/") ? universeList : organizationList);
  client = new QueryClient({ defaultOptions: { queries: { retry: false } } });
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
    <MemoryRouter>
      <QueryClientProvider client={client}><PermissionIdentityProvider userId="user" platformAdmin={false}>
        <UniverseApplicationsPage />
      </PermissionIdentityProvider></QueryClientProvider>
    </MemoryRouter>,
  ));
  await waitForUi(() => expect(client.isFetching()).toBe(0));
}
const rows = () => [...container.querySelectorAll('table[aria-label="Applications"] tbody tr')];
const button = (label: string) => [...document.body.querySelectorAll("button")].find((node) => node.textContent?.trim() === label);

it("lists the universe's applications and the organization's that members may open", async () => {
  await show();
  expect(mocks.api).toHaveBeenCalledWith("GET", "/api/ui/universes/p1/applications", undefined, expect.anything());
  expect(mocks.api).toHaveBeenCalledWith("GET", "/api/ui/organizations/team/applications", undefined, expect.anything());
  expect(rows()).toHaveLength(1);
  for (const part of ["Preview", "https://9a2f.apps.example.test", "Public", "Environment env-preview"]) expect(rows()[0]!.textContent).toContain(part);
  const shared = container.querySelector('section[aria-label="Organization applications"]')!;
  expect(shared.textContent).toContain("Team wiki");
  expect(shared.textContent).toContain("Lightspeed authenticates visitors: only members of this organization can open it.");
  expect(button("Publish service")).toBeUndefined();
});

it("points to Environments when nothing is published, and leaves universe apps out of the organization's", async () => {
  universeList = { ...universeList, applications: [] };
  organizationList = { ...organizationList, applications: [preview] };
  await show();
  expect(container.textContent).toContain("No applications yet");
  expect(container.querySelector("a[href='/u/research/environments']")).not.toBeNull();
  expect(container.querySelector('section[aria-label="Organization applications"]')).toBeNull();
});

it("lets Operators publish an approved service of the universe", async () => {
  mocks.role = "operator";
  universeList = { ...universeList, canPublish: true, services: [{ id: "notebook", name: "Notebook", allowPublic: true }] };
  await show();
  await act(async () => button("Publish service")!.click());
  const form = document.querySelector<HTMLFormElement>('form[aria-label="Publish application"]')!;
  expect(form.textContent).toContain("Notebook");
  expect([...form.querySelectorAll("button")].find((node) => node.textContent === "Public")!.disabled).toBe(false);
});

it("keeps OAuth out of the universe, even for organization administrators", async () => {
  mocks.organizationRole = "admin";
  const oauthOnly: ApplicationView = { ...preview, id: "app-oauth", name: "Reports", clientId: "lsa_reports", endpoint: null };
  universeList = { ...universeList, applications: [{ ...preview, clientId: "lsa_preview" }, oauthOnly] };
  await show();
  expect(rows()).toHaveLength(1);
  expect(container.textContent).not.toContain("Reports");
  await act(async () => (rows()[0]!.querySelector("td") as HTMLElement).click());
  const details = document.querySelector<HTMLElement>('[role="dialog"]')!.textContent!;
  expect(details).toContain("Lightspeed does not authenticate visitors.");
  for (const hidden of ["lsa_preview", "OAuth", "Sign in with Lightspeed", "/.lightspeed/me"]) expect(details).not.toContain(hidden);
  expect(document.querySelector('section[aria-label="OAuth integration"]')).toBeNull();
});

it("offers an existing application for republishing without its client ID", async () => {
  mocks.role = "operator";
  const existing: ApplicationView = { ...preview, id: "app-reports", name: "Reports", clientId: "lsa_reports", endpoint: null, canManage: true };
  universeList = { ...universeList, applications: [existing], canPublish: true, services: [{ id: "notebook", name: "Notebook", allowPublic: true }] };
  await show();
  expect(rows()).toHaveLength(0);
  await act(async () => button("Publish service")!.click());
  const form = document.querySelector<HTMLFormElement>('form[aria-label="Publish application"]')!;
  const chooser = form.querySelector<HTMLElement>('[aria-label="Application"]')!;
  await act(async () => { chooser.dispatchEvent(new KeyboardEvent("keydown", { key: "ArrowDown", bubbles: true })); });
  const option = () => [...document.querySelectorAll<HTMLElement>('[role="option"]')].find((node) => node.textContent?.includes("Reports"));
  await waitForUi(() => expect(option()).toBeDefined());
  expect(option()!.textContent).toBe("Reports · existing application");
  await act(async () => option()!.click());
  expect(form.textContent).not.toMatch(/lsa_reports|OAuth|client ID/);
  await act(async () => form.requestSubmit());
  await waitForUi(() => expect(mocks.api).toHaveBeenCalledWith("POST", "/api/ui/universes/p1/applications", {
    applicationId: "app-reports", name: "Reports", access: "private", target: { kind: "service", serviceId: "notebook" },
  }));
});

it("refuses callers who cannot read the universe", async () => {
  mocks.role = "none";
  await show();
  expect(mocks.api).not.toHaveBeenCalled();
});
