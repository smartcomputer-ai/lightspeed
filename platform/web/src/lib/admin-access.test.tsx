// @vitest-environment jsdom
import { act } from "react";
import { organizationActions, universeActions } from "@lightspeed-ai/platform-shared";
import { createRoot, type Root } from "react-dom/client";
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { MemoryRouter, Route, Routes } from "react-router-dom";
import { afterEach, beforeEach, expect, it, vi } from "vitest";
import type { Universe } from "@/api";
import { PermissionIdentityProvider } from "@/lib/permissions";
import { memberships } from "@/lib/universes";
import { useAdminAccess } from "./admin-access";
import { waitForUi } from "@/test/wait-for-ui";

const mocks = vi.hoisted(() => ({ api: vi.fn() }));
vi.mock("@/api", async original => ({ ...await original<typeof import("@/api")>(), api: mocks.api }));
let root: Root;
let container: HTMLDivElement;
let client: QueryClient;
const admin = [...organizationActions(["admin"])];
beforeEach(() => {
  vi.stubGlobal("IS_REACT_ACT_ENVIRONMENT", true);
  mocks.api.mockImplementation(async (_method, path) => {
    if (path === "/api/v1/platform/organizations") return { canCreate: true, organizations: [
      { id: "team", name: "Team", personal: false, role: "admin", direct: true, actions: admin },
      { id: "elsewhere", name: "Elsewhere", personal: false, role: "admin", direct: false, actions: admin },
      { id: "mine", name: "Admin", personal: true, role: "admin", direct: true, actions: admin },
      { id: "someone", name: "Someone", personal: true, role: "admin", direct: false, actions: admin },
      { id: "unconfirmed", name: "Unconfirmed", personal: true, role: "admin", actions: admin },
    ] };
    if (path === "/api/ui/universes") return [];
    throw new Error(`Unexpected request: ${path}`);
  });
  client = new QueryClient({ defaultOptions: { queries: { retry: false, gcTime: Infinity } } });
  container = document.createElement("div"); document.body.append(container); root = createRoot(container);
});
afterEach(async () => {
  await act(async () => root.unmount()); client.clear(); container.remove(); vi.unstubAllGlobals();
});

function Listed() {
  const access = useAdminAccess();
  if (access.isLoading) return null;
  return <p>{access.selected?.id ?? "none"}: {access.manageable.map(organization => organization.id).join(",")}</p>;
}
async function show(path: string, platformAdmin = true) {
  await act(async () => root.render(<QueryClientProvider client={client}><PermissionIdentityProvider userId="admin" platformAdmin={platformAdmin}>
    <MemoryRouter initialEntries={[path]}><Routes>
      <Route path="/admin/organizations/:organizationId/*" element={<Listed />} />
      <Route path="*" element={<Listed />} />
    </Routes></MemoryRouter>
  </PermissionIdentityProvider></QueryClientProvider>));
}

it("lists every team organization and only their own personal one in a Platform Admin's switcher", async () => {
  await show("/admin");
  await waitForUi(() => expect(container.textContent).toBe("none: team,elsewhere,mine"));
});

it("lists only the team organizations a non-admin belongs to", async () => {
  await show("/admin", false);
  await waitForUi(() => expect(container.textContent).toBe("none: team"));
});

it("keeps an inherited team organization selected and listed while it is on screen", async () => {
  await show("/admin/organizations/elsewhere/universes", false);
  await waitForUi(() => expect(container.textContent).toBe("elsewhere: team,elsewhere"));
});

it("opens another user's personal organization without adding it to the switcher", async () => {
  await show("/admin/organizations/someone/universes");
  await waitForUi(() => expect(container.textContent).toBe("someone: team,elsewhere,mine"));
});

it("leaves universes reached only through platform administration out of navigation", () => {
  const universe = (id: string, fields: Partial<Universe>): Universe => ({ id, lightspeedUniverseId: id, name: id, handle: id, status: "active", createdAt: "", features: {} as Universe["features"], role: "owner", actions: [...universeActions(["owner"])], ...fields });
  const listed = memberships([
    universe("granted", { direct: true }),
    universe("inherited", { direct: false }),
    universe("unstated", {}),
    universe("archived", { direct: true, status: "archived" }),
  ]);
  expect(listed.map(u => u.id)).toEqual(["granted", "unstated"]);
});
