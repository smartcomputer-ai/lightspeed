// @vitest-environment jsdom
import { act } from "react";
import { effectiveFeatures, universeActions } from "@lightspeed-ai/platform-shared";
import { createRoot, type Root } from "react-dom/client";
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { MemoryRouter, Route, Routes } from "react-router-dom";
import { afterEach, beforeEach, expect, it, vi } from "vitest";
import { ApiError, type Universe } from "@/api";
import { PermissionIdentityProvider } from "@/lib/permissions";
import { UniverseLibraryPage } from "@/pages/UniverseLibraryPage";
import { waitForUi } from "@/test/wait-for-ui";

const mocks = vi.hoisted(() => ({ api: vi.fn() }));
vi.mock("@/api", async (original) => ({ ...await original<typeof import("@/api")>(), api: mocks.api }));
const universe: Universe = {
  id: "platform-id", organizationId: "team", lightspeedUniverseId: "core-id", name: "Factory", handle: "factory",
  status: "active", createdAt: "2026-01-01T00:00:00Z", role: "owner", actions: [...universeActions(["owner"])], features: effectiveFeatures({ bots: true }),
};
const CHOICES = "/api/v1/platform/universes/platform-id/vaults";
/// The vaults that reach the universe, by how; the Platform's view follows from these and the choices.
let reaching: { vaultId: string; handle: string; displayName: string | null; mode: "required" | "offered"; scope: "deployment" | "organization" | "personalOrganizations" }[];
/// The offered vaults the universe chose, by id, in order.
let chosen: string[];
/// The offered vaults installed templates list, by id, with the templates.
let fromTemplates: Record<string, { templateId: string; handle: string; displayName: string | null }[]>;
/// The Platform's refusal of the next change, if any.
let refusal: string | null;
const view = () => {
  const required = reaching.filter((vault) => vault.mode === "required").map((vault) => vault.vaultId);
  const attachedByTemplates = Object.keys(fromTemplates).filter((vaultId) => !chosen.includes(vaultId) && !required.includes(vaultId));
  const list = [...chosen, ...attachedByTemplates, ...required];
  const entries = reaching.map((vault) => ({
    ...vault, chosen: chosen.includes(vault.vaultId), attached: list.includes(vault.vaultId),
    position: list.includes(vault.vaultId) ? list.indexOf(vault.vaultId) + 1 : null,
    templates: fromTemplates[vault.vaultId] ?? [],
  }));
  return [
    ...entries.filter((entry) => entry.attached).sort((left, right) => left.position! - right.position!),
    ...entries.filter((entry) => !entry.attached),
  ];
};
let root: Root;
let container: HTMLDivElement;
let client: QueryClient;
beforeEach(() => {
  vi.stubGlobal("IS_REACT_ACT_ENVIRONMENT", true);
  vi.stubGlobal("PointerEvent", MouseEvent);
  reaching = [
    { vaultId: "v-org", handle: "org-keys", displayName: "Org keys", mode: "required", scope: "organization" },
    { vaultId: "v-team", handle: "team", displayName: "Team keys", mode: "offered", scope: "deployment" },
    { vaultId: "v-research", handle: "research", displayName: null, mode: "offered", scope: "organization" },
    { vaultId: "v-spare", handle: "spare", displayName: "Spare", mode: "offered", scope: "deployment" },
  ];
  chosen = ["v-team", "v-research"];
  fromTemplates = {};
  refusal = null;
  mocks.api.mockReset().mockImplementation(async (method: string, path: string, body?: { vaults: string[] }) => {
    if (method === "GET" && path === "/api/ui/universes") return [universe];
    if (method === "GET" && path === "/api/v1/platform/universes/platform-id/environment-providers") return { providers: [], sync: { status: "synced", error: null } };
    if (method === "GET" && path === CHOICES) return { vaults: view() };
    if (method === "PUT" && path === CHOICES) {
      if (refusal) throw new ApiError(409, { error: refusal });
      chosen = body!.vaults;
      return { vaults: view(), changes: [] };
    }
    if (method === "GET" && !path.includes("vaults")) return {};
    throw new Error(`Unexpected request: ${method} ${path}`);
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

async function show(platformAdmin: boolean) {
  await act(async () => root.render(
    <QueryClientProvider client={client}><PermissionIdentityProvider userId="user" platformAdmin={platformAdmin}>
      <MemoryRouter initialEntries={["/u/factory/settings/library"]}>
        <Routes><Route path="/u/:handle/settings/library" element={<UniverseLibraryPage />} /></Routes>
      </MemoryRouter>
    </PermissionIdentityProvider></QueryClientProvider>,
  ));
  await waitForUi(() => expect(container.textContent).not.toContain("Loading"));
}
const card = () => container.querySelector<HTMLElement>('section[aria-labelledby="shared-vaults-heading"]')!;
const table = () => card().querySelector('[aria-label="Shared vaults in lookup order"]');
const rows = () => [...card().querySelectorAll('[aria-label="Shared vaults in lookup order"] tbody tr')];
const names = () => rows().map((item) => item.querySelector("[data-vault-name]")?.textContent);
const labelled = (label: string) => card().querySelector<HTMLButtonElement>(`[aria-label="${label}"]`);
/// The offered vaults the universe can add, each with its Use button.
const options = () => [...card().querySelectorAll('[aria-label="Offered vaults"] li')].map((item) => item.querySelector("[data-vault-name]")?.textContent);
const locked = (row: Element) => row.querySelector('[data-icon-role="LockedIcon"]');
async function click(target: HTMLElement | null | undefined) {
  expect(target).toBeTruthy();
  await act(async () => target!.click());
  await waitForUi(() => expect(client.isFetching() + client.isMutating()).toBe(0));
}
const puts = () => mocks.api.mock.calls.filter(([method]) => method === "PUT").map(([, path, body]) => [path, body]);

it("shows a universe Owner its shared vaults in order, with required ones locked", async () => {
  await show(false);
  // Chosen vaults come first; a vault without a display name is named by its handle.
  expect(names()).toEqual(["Team keys", "research", "Org keys"]);
  expect(rows().map((item) => item.querySelector("td")?.textContent)).toEqual(["1", "2", "3"]);
  const required = rows()[2]!;
  expect(required.textContent).toContain("Required for this organization");
  expect(locked(required)).not.toBeNull();
  expect(required.querySelector("button")).toBeNull();
  expect(labelled("Move Team keys up")!.disabled).toBe(true);
  expect(labelled("Move research down")!.disabled).toBe(true);
  // Only Platform Admins are sent to Admin → Vaults.
  expect(card().querySelector("a")).toBeNull();
  // Only offered vaults the universe did not choose yet can be added.
  expect(options()).toEqual(["Spare"]);
  expect(mocks.api.mock.calls.some(([, path]) => path === "/api/ui/admin/vaults")).toBe(false);
});

it("links each vault to its page for a Platform Admin", async () => {
  await show(true);
  expect(table()?.querySelector("a")?.getAttribute("href")).toBe("/admin/platform/vaults/team");
  expect(container.querySelector("a[href='/admin/platform/vaults']")?.textContent).toBe("Vaults");
});

it("adds, reorders and removes offered vaults, saving the chosen ones each time", async () => {
  await show(false);
  await click(labelled("Use Spare"));
  expect(names()).toEqual(["Team keys", "research", "Spare", "Org keys"]);
  await click(labelled("Move Spare up"));
  expect(names()).toEqual(["Team keys", "Spare", "research", "Org keys"]);
  // The last chosen vault stays above the required ones.
  expect(labelled("Move research down")!.disabled).toBe(true);
  await click(labelled("Remove Team keys"));
  expect(names()).toEqual(["Spare", "research", "Org keys"]);
  expect(puts()).toEqual([
    [CHOICES, { vaults: ["v-team", "v-research", "v-spare"] }],
    [CHOICES, { vaults: ["v-team", "v-spare", "v-research"] }],
    [CHOICES, { vaults: ["v-spare", "v-research"] }],
  ]);
  expect(options()).toEqual(["Team keys"]);
});

it("shows which records still use a vault when removing it is refused", async () => {
  refusal = "would take away vaults that are still used: team in factory (MCP server tracker); change those first";
  await show(false);
  await click(labelled("Remove Team keys"));
  expect(card().querySelector('[role="alert"]')?.textContent).toBe(refusal);
  expect(names()).toEqual(["Team keys", "research", "Org keys"]);
});

it("says so when no shared vault reaches the universe", async () => {
  reaching = [];
  chosen = [];
  await show(false);
  expect(table()).toBeNull();
  expect(card().textContent).toContain("This universe uses no shared vault.");
  expect(card().textContent).toContain("No other shared vault is offered to this universe.");
});

it("shows a vault an installed template attached locked, between the chosen and the required ones", async () => {
  fromTemplates = { "v-spare": [{ templateId: "t-analyst", handle: "analyst", displayName: "Analyst kit" }] };
  await show(false);
  expect(names()).toEqual(["Team keys", "research", "Spare", "Org keys"]);
  const attached = rows()[2]!;
  expect(attached.textContent).toContain("From template Analyst kit");
  expect(locked(attached)).not.toBeNull();
  expect(attached.querySelector("button")).toBeNull();
  // It is in use already, so it is not offered to add; the chosen ones still move and go.
  expect(card().querySelector('[aria-label="Offered vaults"]')).toBeNull();
  expect(card().textContent).toContain("Every vault offered to this universe is already in use.");
  expect(labelled("Move research down")!.disabled).toBe(true);
  await click(labelled("Remove research"));
  expect(puts()).toEqual([[CHOICES, { vaults: ["v-team"] }]]);
  expect(names()).toEqual(["Team keys", "Spare", "Org keys"]);
});
