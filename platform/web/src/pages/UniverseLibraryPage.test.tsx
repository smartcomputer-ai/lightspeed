// @vitest-environment jsdom
import { act } from "react";
import { createRoot, type Root } from "react-dom/client";
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { MemoryRouter, Route, Routes } from "react-router-dom";
import { afterEach, beforeEach, expect, it, vi } from "vitest";
import { effectiveFeatures, universeActions, type ProviderSyncStatus } from "@lightspeed-ai/platform-shared";
import { PermissionIdentityProvider } from "@/lib/permissions";
import { waitForUi } from "@/test/wait-for-ui";
import { UniverseLibraryPage } from "./UniverseLibraryPage";

const mocks = vi.hoisted(() => ({ api: vi.fn() }));
vi.mock("@/api", async (original) => ({ ...await original<typeof import("@/api")>(), api: mocks.api }));

const path = "/api/v1/platform/universes/u/environment-providers";
let client: QueryClient;
let root: Root;
let container: HTMLDivElement;
let chosen: string[];

beforeEach(() => {
  vi.stubGlobal("IS_REACT_ACT_ENVIRONMENT", true);
  vi.stubGlobal("PointerEvent", MouseEvent);
  container = document.createElement("div");
  document.body.append(container);
  root = createRoot(container);
  client = new QueryClient({ defaultOptions: { queries: { retry: false, gcTime: Infinity } } });
  mocks.api.mockReset();
  chosen = ["east"];
});
afterEach(async () => {
  await act(async () => root.unmount());
  client.clear();
  container.remove();
  vi.unstubAllGlobals();
});

async function show(sync: ProviderSyncStatus, owner = true) {
  mocks.api.mockImplementation(async (method, url, body) => {
    if (url === "/api/ui/universes") return [{
      id: "u", handle: "team", name: "Team", status: "active", features: effectiveFeatures({}),
      actions: [...universeActions(owner ? ["owner"] : [])],
    }];
    if (url === "/api/v1/platform/universes/u/templates") return { templates: [], resources: [] };
    if (url === "/api/v1/platform/universes/u/document") return { document: null, link: null };
    if (url === "/api/v1/platform/universes/u/vaults") return { vaults: [] };
    if (url !== path) throw new Error(`Unexpected request ${url}`);
    if (method === "PUT") {
      const after = body.providerIds as string[];
      const changes = [{ universeId: "u", handle: "team", before: chosen, after, affectedEnvironments: 2 }];
      if (!body.dryRun) chosen = after;
      return { changes };
    }
    return { sync, providers: [
      { providerId: "core", scope: "organization", mode: "required", attached: true, chosen: false },
      ...["east", "west"].map((id) => ({
        providerId: id, scope: "personalOrganizations", mode: "offered", chosen: chosen.includes(id), attached: chosen.includes(id),
      })),
    ] };
  });
  await act(async () => root.render(
    <QueryClientProvider client={client}><PermissionIdentityProvider userId="user" platformAdmin={false}>
      <MemoryRouter initialEntries={["/u/team/settings/library"]}>
        <Routes><Route path="/u/:handle/settings/library" element={<UniverseLibraryPage />} /></Routes>
      </MemoryRouter>
    </PermissionIdentityProvider></QueryClientProvider>,
  ));
  await waitForUi(() => expect(container.textContent).toContain(owner ? "Required · This organization" : "was not found"));
}

const button = (label: string) => container.querySelector<HTMLButtonElement>(`[aria-label="${label}"]`);
const confirm = (label: string) => [...document.querySelectorAll<HTMLButtonElement>('[role="alertdialog"] button')]
  .find((item) => item.textContent === label)!;
const writes = () => mocks.api.mock.calls.filter(([method]) => method === "PUT");

it("places provider choices below templates and shared vaults for an owner", async () => {
  await show({ status: "synced", error: null });
  expect(container.querySelector("h1")?.textContent).toBe("Library");
  expect([...container.querySelectorAll("h2")].map((heading) => heading.textContent))
    .toEqual(["Templates", "Shared vaults", "Environment providers"]);
  const links = [...container.querySelectorAll<HTMLAnchorElement>('a[href^="#"]')];
  expect(links.map((link) => container.querySelector(link.hash)?.querySelector("h2")?.textContent))
    .toEqual(["Templates", "Shared vaults", "Environment providers"]);
  expect(container.querySelector('a[href^="/admin/"]')).toBeNull();
});

it("shows provenance, locks required providers and preserves other choices when attaching", async () => {
  await show({ status: "pending", error: null });
  await waitForUi(() => expect(button("Attach west")).toBeTruthy());
  expect(container.textContent).toContain("Sync pending");
  expect(container.textContent).toContain("Required · This organization");
  expect(container.textContent).toContain("Offered · Personal organizations");
  expect(button("Detach core")).toBeNull();
  await act(async () => button("Attach west")!.click());
  await waitForUi(() => expect(button("Detach west")).toBeTruthy());
  expect(writes()).toEqual([true, false].map((dryRun) => ["PUT", path, { providerIds: ["east", "west"], dryRun }]));
});

it("shows failed sync and previews affected environments before detaching", async () => {
  await show({ status: "failed", error: "Runtime unavailable" });
  await waitForUi(() => expect(container.textContent).toContain("Runtime unavailable"));
  await act(async () => button("Detach east")!.click());
  await waitForUi(() => expect(document.querySelector('[role="alertdialog"]')?.textContent).toContain("2 open environments"));
  await act(async () => confirm("Cancel").click());
  expect(writes()).toEqual([["PUT", path, { providerIds: [], dryRun: true }]]);
  expect(chosen).toEqual(["east"]);
  await act(async () => button("Detach east")!.click());
  await waitForUi(() => expect(confirm("Remove access")).toBeTruthy());
  await act(async () => confirm("Remove access").click());
  await waitForUi(() => expect(button("Attach east")).toBeTruthy());
  expect(chosen).toEqual([]);
});

it("does not fetch choices for a user without administer", async () => {
  await show({ status: "synced", error: null }, false);
  expect(mocks.api.mock.calls.map(([, url]) => url)).toEqual(["/api/ui/universes"]);
  expect(button("Attach west")).toBeNull();
});
