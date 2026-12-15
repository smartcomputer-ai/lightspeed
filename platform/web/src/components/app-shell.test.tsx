// @vitest-environment jsdom
import { act } from "react";
import { createRoot, type Root } from "react-dom/client";
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { MemoryRouter, Route, Routes } from "react-router-dom";
import { afterEach, beforeEach, expect, it, vi } from "vitest";
const { organizationActions, universeActions } = await vi.hoisted(() => import("@lightspeed-ai/platform-shared"));
import type { SessionUser } from "@/auth";
import { PermissionIdentityProvider } from "@/lib/permissions";
import { UserPreferencesProvider } from "@/lib/user-preferences";
import { AppShell, shellTitleTrail } from "./app-shell";
import { documentTitle } from "@/lib/document-title";
import { settleQueries } from "@/test/settle-queries";

const mocks = vi.hoisted(() => ({ api: vi.fn(), role: "viewer" }));
vi.mock("@/api", async (original) => ({ ...await original<typeof import("@/api")>(), api: mocks.api }));
vi.mock("@/lib/universes", async (original) => ({
  ...await original<typeof import("@/lib/universes")>(),
  rememberUniverse: () => {},
}));
vi.mock("@/components/universe-switcher", () => ({ UniverseSwitcher: () => null }));
vi.mock("@/components/user-menu", () => ({ UserMenu: () => null }));

const WORK = ["Bots", "Sessions", "Workspaces"];
const SETUP = ["Profiles", "Environments", "Applications", "MCP servers", "Models"];

let root: Root;
let container: HTMLDivElement;
let client: QueryClient;
let personalOrganization = false;
let secretCredentials: unknown[] = [];
let secretProviders: unknown[] = [];
beforeEach(() => {
  personalOrganization = false;
  secretCredentials = [];
  secretProviders = [];
  vi.useFakeTimers();
  vi.stubGlobal("IS_REACT_ACT_ENVIRONMENT", true);
  vi.stubGlobal("matchMedia", vi.fn(() => ({ matches: false, addEventListener: vi.fn(), removeEventListener: vi.fn() })));
  client = new QueryClient({ defaultOptions: { queries: { retry: false, gcTime: Infinity } } });
  container = document.createElement("div");
  document.body.append(container);
  root = createRoot(container);
});
afterEach(async () => {
  await act(async () => root.unmount());
  client.clear();
  container.remove();
  vi.useRealTimers();
  vi.unstubAllGlobals();
});

/// The sidebar as label → nav items, with the unlabelled first group as "".
async function sidebarFor(role: string, features: Record<string, boolean> = { bots: true, applications: true }, platformAdmin = false, adminPath?: string, organizationRole?: string): Promise<Record<string, string[]>> {
  mocks.role = role;
  mocks.api.mockReset().mockImplementation(async (_method: string, path: string) => {
    if (path === "/api/v1/platform/organizations") {
      // The server's view: the caller's own role, plus Admin's actions for a Platform Admin.
      const roles = [organizationRole ?? "member", ...(platformAdmin ? ["admin"] : [])] as never[];
      return { organizations: [{ id: "team", name: "Team", personal: personalOrganization, role: organizationRole ?? "member", actions: [...organizationActions(roles)] }], canCreate: false };
    }
    if (path === "/api/ui/universes") return [{ id: "universe", organizationId: "team", handle: "test", name: "Test", status: "active", role: mocks.role, actions: [...universeActions([mocks.role as never])], features }];
    if (path === "/api/ui/universes/universe/secrets") return { providers: secretProviders, credentials: secretCredentials };
    throw new Error(`Unexpected request: ${path}`);
  });
  await act(async () => root.render(
    <QueryClientProvider client={client}><PermissionIdentityProvider userId="user" platformAdmin={platformAdmin}>
      <MemoryRouter initialEntries={[adminPath ?? (platformAdmin ? "/admin/platform/audit" : "/u/test/bots")]}>
        <Routes>
          <Route element={<AppShell user={{ id: "user", name: "User", email: "user@example.test" } as SessionUser} />}>
            <Route path="/admin/organizations/:organizationId/*" element={null} /><Route path="*" element={null} />
          </Route>
        </Routes>
      </MemoryRouter>
    </PermissionIdentityProvider></QueryClientProvider>,
  ));
  await settleQueries(client);
  const groups = [...container.querySelectorAll('[data-sidebar="group"]')];
  return Object.fromEntries(groups.map((group) => [
    group.querySelector('[data-sidebar="group-label"]')?.textContent ?? "",
    [...group.querySelectorAll("a")].map((link) => link.textContent ?? ""),
  ]));
}

it.each(["viewer", "contributor"])("shows a %s the work, the setup and readable access pages", async (role) => {
  expect(await sidebarFor(role)).toEqual({
    "": WORK,
    Setup: SETUP,
  });
});

it("adds credentials for an Operator", async () => {
  expect(await sidebarFor("operator")).toEqual({
    "": WORK,
    Setup: [...SETUP, "Credentials"],
  });
});

function tokenCredential(credentialId: string, hasSecret: boolean) {
  return { credentialId, providerId: "static", providerKind: "staticToken", status: "active", exposure: "brokered", hasSecret };
}

it("counts the credentials that need a value beside Credentials for an Operator", async () => {
  secretCredentials = [tokenCredential("tracker", false), tokenCredential("crm", false), tokenCredential("set", true)];
  await sidebarFor("operator");
  const badge = container.querySelector<HTMLElement>("[data-credentials-need-value]")!;
  expect(badge).not.toBeNull();
  expect(badge.closest("li")?.querySelector("a")?.getAttribute("href")).toBe("/u/test/credentials");
  expect(badge.querySelector('[aria-hidden="true"]')?.textContent).toBe("2");
  expect(badge.querySelector(".sr-only")?.textContent).toBe("2 credentials need a value");
});

it("shows no count when every credential has a value", async () => {
  secretCredentials = [tokenCredential("set", true)];
  await sidebarFor("operator");
  expect(container.querySelector("[data-credentials-need-value]")).toBeNull();
});

it("never reads credentials for a caller who cannot set values", async () => {
  secretCredentials = [tokenCredential("tracker", false)];
  await sidebarFor("contributor");
  expect(container.querySelector("[data-credentials-need-value]")).toBeNull();
  expect(mocks.api.mock.calls.some(([, path]) => String(path).endsWith("/secrets"))).toBe(false);
});

function apiKeyProvider(providerId: string, hasSecret: boolean) {
  return { providerId, providerRowId: `model:${providerId}`, usableForModels: true, providerKind: "modelApiKey", config: { type: "modelApiKey" }, hasSecret, status: "active", createdAtMs: 1, updatedAtMs: 1 };
}

it("counts the model providers that need an API key beside Models for an Operator", async () => {
  secretProviders = [apiKeyProvider("openai", false), apiKeyProvider("gateway", false), apiKeyProvider("anthropic", true)];
  await sidebarFor("operator");
  const badge = container.querySelector<HTMLElement>("[data-models-need-key]")!;
  expect(badge).not.toBeNull();
  expect(badge.closest("li")?.querySelector("a")?.getAttribute("href")).toBe("/u/test/models");
  expect(badge.querySelector('[aria-hidden="true"]')?.textContent).toBe("2");
  expect(badge.querySelector(".sr-only")?.textContent).toBe("2 model providers need an API key");
  // One read serves both the Models and the Credentials counts.
  expect(mocks.api.mock.calls.filter(([, path]) => String(path).endsWith("/secrets"))).toHaveLength(1);
});

it("shows no Models count when every provider has its key", async () => {
  secretProviders = [apiKeyProvider("openai", true)];
  await sidebarFor("operator");
  expect(container.querySelector("[data-models-need-key]")).toBeNull();
});

it("shows Models without a count, and reads no providers, for a caller who cannot configure them", async () => {
  secretProviders = [apiKeyProvider("openai", false)];
  expect((await sidebarFor("contributor")).Setup).toContain("Models");
  expect(container.querySelector("[data-models-need-key]")).toBeNull();
  expect(mocks.api.mock.calls.some(([, path]) => String(path).endsWith("/secrets"))).toBe(false);
});

it("gives an Owner the universe's own settings and members in its menu", async () => {
  expect(await sidebarFor("owner")).toEqual({
    "": WORK,
    Setup: [...SETUP, "Credentials"],
    Settings: ["General", "Library", "Members"],
  });
});

it("leaves bots out of the menu", async () => {
  expect(await sidebarFor("owner", { bots: false })).toMatchObject({
    "": ["Sessions", "Workspaces"],
    Settings: ["General", "Library", "Members"],
  });
});

it("leaves the universe's Applications out while the feature is off", async () => {
  expect(await sidebarFor("operator", { bots: true })).toMatchObject({
    Setup: ["Profiles", "Environments", "MCP servers", "Models", "Credentials"],
  });
});

it("titles the tab with the page and its universe, read backwards", async () => {
  await sidebarFor("owner");
  expect(document.title).toBe(documentTitle(["Bots", "Test"]));
});

it.each([
  ["/u/test/settings/library", ["Library", "Settings", "Test"]],
  ["/u/test/sessions", ["Sessions", "Test"]],
  ["/u/test/sessions/s-1", ["Sessions", "Test"]],
  ["/u/test/workspaces/w-1/files/src/main.rs", ["Workspaces", "Test"]],
  ["/u/test/mcp-servers", ["MCP servers", "Test"]],
  ["/u/test/blobs/abc", ["Test"]],
  ["/admin/platform/audit", ["Audit log", "Platform administration"]],
  ["/admin/platform/environment-providers", ["Environment providers", "Platform administration"]],
  ["/admin/platform/model-catalog", ["Model catalog", "Platform administration"]],
  ["/settings", ["Settings"]],
  ["/admin/organizations/team/settings", ["Settings", "Admin"]],
  ["/accounts-elsewhere", []],
  ["/", []],
])("names %s from the menu", (path, trail) => {
  expect(shellTitleTrail(path, "Test")).toEqual(trail);
});

it("leaves the universe out until it has loaded", () => {
  expect(shellTitleTrail("/u/test/sessions", undefined)).toEqual(["Sessions"]);
});

it("links each page at its flat route", async () => {
  await sidebarFor("owner");
  expect([...container.querySelectorAll("a")].map((link) => link.getAttribute("href"))).toEqual([
    "/u/test/bots", "/u/test/sessions", "/u/test/workspaces",
    "/u/test/profiles", "/u/test/environments", "/u/test/applications", "/u/test/mcp-servers", "/u/test/models",
    "/u/test/credentials",
    "/u/test/settings/general", "/u/test/settings/library", "/u/test/settings/members",
  ]);
});

it("keeps the menu folded to icons from the account's preference, and ⌘B unfolds it", async () => {
  const key = "lightspeed:user-preferences:user";
  localStorage.setItem(key, JSON.stringify({ sidebarCollapsed: true }));
  mocks.api.mockReset().mockImplementation(async (_method: string, path: string) => {
    if (path === "/api/ui/universes") return [{ id: "universe", organizationId: "team", handle: "test", name: "Test", status: "active", role: "viewer", actions: [...universeActions(["viewer"])] }];
    throw new Error(`Unexpected request: ${path}`);
  });
  await act(async () => root.render(
    <QueryClientProvider client={client}><UserPreferencesProvider userId="user"><PermissionIdentityProvider userId="user" platformAdmin={false}>
      <MemoryRouter initialEntries={["/u/test/bots"]}>
        <Routes>
          <Route element={<AppShell user={{ id: "user", name: "User", email: "user@example.test" } as SessionUser} />}>
            <Route path="/admin/organizations/:organizationId/*" element={null} /><Route path="*" element={null} />
          </Route>
        </Routes>
      </MemoryRouter>
    </PermissionIdentityProvider></UserPreferencesProvider></QueryClientProvider>,
  ));
  await settleQueries(client);
  const sidebar = () => container.querySelector<HTMLElement>('[data-slot="sidebar"]')!;
  expect(sidebar().dataset.state).toBe("collapsed");
  expect(sidebar().dataset.collapsible).toBe("icon");
  await act(async () => window.dispatchEvent(new KeyboardEvent("keydown", { key: "b", metaKey: true })));
  expect(sidebar().dataset.state).toBe("expanded");
  expect(JSON.parse(localStorage.getItem(key)!).sidebarCollapsed).toBe(false);
  localStorage.removeItem(key);
});

it("offers Audit log in Platform admin navigation", async () => {
  const groups = await sidebarFor("owner", { bots: true }, true);
  expect(groups["Platform"]).toContain("Audit log");
  expect(container.querySelector('[data-sidebar="separator"]')).not.toBeNull();
  expect(container.querySelector('a[href="/admin/platform/audit"]')?.getAttribute("aria-current")).toBe("page");
});

it("puts Back and the Organizations heading above the organization selector", async () => {
  await sidebarFor("owner", undefined, false, "/admin/organizations/team/universes", "admin");
  const header = container.querySelector('[data-sidebar="header"]')!;
  const back = header.querySelector('a[href="/"]')!;
  const heading = header.querySelector("h2")!;
  const selector = header.querySelector('button[aria-haspopup="menu"]')!;
  expect(back.textContent).toBe("Back to universes");
  expect(heading.textContent).toBe("Organizations");
  expect(selector.textContent).toBe("Team");
  expect(back.compareDocumentPosition(heading) & Node.DOCUMENT_POSITION_FOLLOWING).toBeTruthy();
  expect(heading.compareDocumentPosition(selector) & Node.DOCUMENT_POSITION_FOLLOWING).toBeTruthy();
});

it("opens a Settings section deep link and keeps its section links navigable", async () => {
  mocks.api.mockReset().mockImplementation(async (_method, path) => path === "/api/v1/platform/organizations" ? { organizations: [] } : []);
  const scroll = vi.fn();
  const previous = Object.getOwnPropertyDescriptor(HTMLElement.prototype, "scrollIntoView");
  Object.defineProperty(HTMLElement.prototype, "scrollIntoView", { configurable: true, value: scroll });
  try {
    await act(async () => root.render(
      <QueryClientProvider client={client}><PermissionIdentityProvider userId="user" platformAdmin={false}>
        <MemoryRouter initialEntries={["/settings#api-keys"]}><Routes>
          <Route element={<AppShell user={{ id: "user", name: "User", email: "user@example.test" } as SessionUser} />}>
            <Route path="settings" element={<><div id="profile" /><div id="security" /><div id="api-keys" /></>} />
          </Route>
        </Routes></MemoryRouter>
      </PermissionIdentityProvider></QueryClientProvider>,
    ));
    expect(scroll.mock.contexts).toContain(container.querySelector("#api-keys"));
    const signIn = container.querySelector<HTMLAnchorElement>('a[href="/settings#security"]')!;
    expect(signIn.textContent).toBe("Sign-in");
    await act(async () => signIn.click());
    expect(scroll.mock.contexts.at(-1)).toBe(container.querySelector("#security"));
    expect(signIn.hasAttribute("data-active")).toBe(true);
  } finally {
    if (previous) Object.defineProperty(HTMLElement.prototype, "scrollIntoView", previous);
    else delete (HTMLElement.prototype as Partial<HTMLElement>).scrollIntoView;
  }
});


it("shows only universe administration to a universe Owner", async () => {
  expect(await sidebarFor("owner", undefined, false, "/admin/organizations/team/universes")).toEqual({ "": ["Universes"] });
  expect(container.querySelector('[data-sidebar="separator"]')).toBeNull();
});

it("offers a personal organization's owner no administration", async () => {
  personalOrganization = true;
  expect(await sidebarFor("viewer", undefined, false, "/admin/organizations/team/settings", "admin")).toEqual({});
});

it("still shows a Platform Admin a personal organization's administration", async () => {
  personalOrganization = true;
  expect(await sidebarFor("viewer", undefined, true, "/admin/organizations/team/settings", "admin")).toMatchObject({ "": ["Universes", "Members", "API keys", "Applications", "Settings"] });
});

it("shows organization administration without deployment controls to an Organization Admin", async () => {
  expect(await sidebarFor("viewer", undefined, false, "/admin/organizations/team/settings", "admin")).toEqual({ "": ["Universes", "Members", "API keys", "Applications", "Settings"] });
  expect(container.querySelector('[data-sidebar="separator"]')).toBeNull();
});

it("does not offer administrative pages to a Creator with no owned universe", async () => {
  expect(await sidebarFor("viewer", undefined, false, "/admin", "creator")).toEqual({});
});
