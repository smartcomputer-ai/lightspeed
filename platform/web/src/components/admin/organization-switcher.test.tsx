// @vitest-environment jsdom
import { act } from "react";
import { createRoot, type Root } from "react-dom/client";
import { MemoryRouter, useLocation } from "react-router-dom";
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { afterEach, beforeEach, expect, it, vi } from "vitest";
import type { OrganizationAction } from "@lightspeed-ai/platform-shared";
import { SidebarProvider } from "@/components/ui/sidebar";
import { waitForUi } from "@/test/wait-for-ui";
import { switchedOrganizationPath } from "./organization-nav";
import { OrganizationSwitcher } from "./organization-switcher";

const organizations = vi.hoisted(() => [
  { id: "team", name: "Team", actions: ["administerUniverses", "manageMembers", "managePolicy"] },
  { id: "lab", name: "Lab", actions: ["administerUniverses"] },
]);
vi.mock("@/lib/admin-access", async (original) => ({
  ...await original<typeof import("@/lib/admin-access")>(),
  useAdminAccess: () => ({
    selected: organizations[0],
    manageable: organizations,
    canCreate: false,
    deployment: () => false,
  }),
}));

let root: Root, container: HTMLDivElement, client: QueryClient;
beforeEach(() => {
  vi.stubGlobal("IS_REACT_ACT_ENVIRONMENT", true);
  vi.stubGlobal("PointerEvent", MouseEvent);
  vi.stubGlobal("matchMedia", () => ({ matches: false, addEventListener() {}, removeEventListener() {} }));
  client = new QueryClient();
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
function Location() {
  return <output>{useLocation().pathname}</output>;
}
async function renderSwitcher(from: string, open = true) {
  await act(async () => root.render(
    <QueryClientProvider client={client}>
      <MemoryRouter initialEntries={[from]}>
        <SidebarProvider defaultOpen={open}>
          <OrganizationSwitcher />
          <Location />
        </SidebarProvider>
      </MemoryRouter>
    </QueryClientProvider>,
  ));
  return container.querySelector<HTMLButtonElement>('button[aria-haspopup="menu"]')!;
}

it("keeps Back clear of the heading and shows only the organization icon when collapsed", async () => {
  const trigger = await renderSwitcher("/admin/organizations/team/universes", false);
  expect(container.querySelector("h2")).toBeNull();
  expect(trigger.getAttribute("aria-label")).toBe("Switch organization: Team");
  expect(trigger.querySelectorAll("svg")).toHaveLength(1);
  const back = container.querySelector<HTMLAnchorElement>('a[href="/"]')!;
  await act(async () => back.click());
  expect(container.querySelector("output")!.textContent).toBe("/");
});

async function switchTo(from: string, name: string) {
  const trigger = await renderSwitcher(from);
  await act(async () => trigger.click());
  await waitForUi(() => expect(document.querySelector('[role="menu"]')).not.toBeNull());
  const item = [...document.querySelectorAll<HTMLElement>('[role="menuitem"]')].find((candidate) => candidate.textContent === name)!;
  await act(async () => item.click());
  return container.querySelector("output")!.textContent;
}

it("stays on the same page when the other organization offers it", async () => {
  expect(await switchTo("/admin/organizations/lab/settings", "Team")).toBe("/admin/organizations/team/settings");
});

it("falls back to Universes when the other organization does not offer the page", async () => {
  expect(await switchTo("/admin/organizations/team/members", "Lab")).toBe("/admin/organizations/lab/universes");
});

it.each([
  ["/admin/organizations/lab/members", ["manageMembers"], "members"],
  ["/admin/organizations/lab/api-keys", ["manageMembers"], "api-keys"],
  ["/admin/organizations/lab/settings", ["managePolicy"], "settings"],
  ["/admin/organizations/lab/settings", ["manageMembers"], "universes"],
  ["/admin/organizations/lab/universes/handle/members", ["manageMembers"], "universes"],
  ["/admin/platform/users", ["manageMembers", "managePolicy"], "universes"],
])("switching from %s with %j goes to %s", (from, actions, section) => {
  expect(switchedOrganizationPath({ id: "team", actions: actions as OrganizationAction[] }, from))
    .toBe(`/admin/organizations/team/${section}`);
});
