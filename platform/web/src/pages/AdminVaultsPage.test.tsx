// @vitest-environment jsdom
import { act } from "react";
import { createRoot, type Root } from "react-dom/client";
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { MemoryRouter, Route, Routes, useLocation } from "react-router-dom";
import { afterEach, beforeEach, expect, it, vi } from "vitest";
import { ApiError } from "@/api";
import { AdminVaultsPage } from "./AdminVaultsPage";
import { waitForUi } from "@/test/wait-for-ui";

const mocks = vi.hoisted(() => ({ api: vi.fn() }));
vi.mock("@/api", async (original) => ({ ...await original<typeof import("@/api")>(), api: mocks.api }));

const vault = (handle: string, overrides: Record<string, unknown> = {}) => ({
  vaultId: `id-${handle}`, handle, displayName: null, universes: 0, createdAtMs: 1, updatedAtMs: 1, ...overrides,
});
let vaults: ReturnType<typeof vault>[];
let rules: Record<string, unknown>[];
let root: Root;
let container: HTMLDivElement;
let client: QueryClient;
beforeEach(() => {
  vi.stubGlobal("IS_REACT_ACT_ENVIRONMENT", true);
  vi.stubGlobal("PointerEvent", MouseEvent);
  vaults = [vault("team-keys", { displayName: "Team keys", universes: 3 }), vault("research")];
  rules = [
    { vaultId: "id-team-keys", scope: "personalOrganizations", organizationId: null, organizationHandle: null, mode: "required", position: 0 },
    { vaultId: "id-team-keys", scope: "organization", organizationId: "org-research", organizationHandle: "research", mode: "offered", position: 0 },
    { vaultId: "id-team-keys", scope: "deployment", organizationId: null, organizationHandle: null, mode: "required", position: 0 },
  ];
  mocks.api.mockReset().mockImplementation(async (method: string, path: string, body?: { handle: string; displayName?: string }) => {
    if (method === "GET" && path === "/api/ui/admin/vaults") return vaults;
    if (method === "GET" && path === "/api/v1/platform/vault-rules") return { rules };
    if (method === "POST" && path === "/api/ui/admin/vaults") {
      if (vaults.some((entry) => entry.handle === body!.handle)) throw new ApiError(409, { error: `a vault with the handle ${body!.handle} already exists` });
      const created = vault(body!.handle, { displayName: body!.displayName ?? null });
      vaults = [...vaults, created];
      return created;
    }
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

function Location() {
  return <p data-testid="location">{useLocation().pathname}</p>;
}
async function show() {
  await act(async () => root.render(
    <QueryClientProvider client={client}><MemoryRouter initialEntries={["/admin/platform/vaults"]}>
      <Routes>
        <Route path="/admin/platform/vaults" element={<><AdminVaultsPage /><Location /></>} />
        <Route path="*" element={<Location />} />
      </Routes>
    </MemoryRouter></QueryClientProvider>,
  ));
  await waitForUi(() => expect(container.textContent).not.toContain("Loading"));
}
const location = () => container.querySelector('[data-testid="location"]')?.textContent;
const button = (label: string) => [...document.body.querySelectorAll<HTMLButtonElement>("button")].find((node) => node.textContent?.trim() === label);
const dialog = () => document.querySelector<HTMLElement>('[role="dialog"]');
async function type(selector: string, value: string) {
  const node = document.querySelector<HTMLInputElement>(selector)!;
  await act(async () => {
    Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, "value")!.set!.call(node, value);
    node.dispatchEvent(new Event("input", { bubbles: true }));
  });
}
const submit = () => act(async () => dialog()!.querySelector("form")!.requestSubmit());
const writes = () => mocks.api.mock.calls.filter(([method]) => method !== "GET");

it("lists shared vaults by name with their handle, where each applies and how many universes use each", async () => {
  await show();
  expect([...container.querySelectorAll("table thead th")].map((cell) => cell.textContent)).toEqual(["Vault", "Applies to", "Universes", "Details"]);
  const rows = () => [...container.querySelectorAll("tbody tr")].map((row) => [...row.querySelectorAll("td")].slice(0, 3).map((cell) => cell.textContent));
  // A vault without a display name is named by its handle; one without rules is used nowhere.
  await waitForUi(() => expect(rows()).toEqual([
    ["researchresearch", "Not attached", "0"],
    ["Team keysteam-keys", "All universes · required, research · offered, Personal · required", "3"],
  ]));
  expect(container.querySelector('a[aria-label="Open Team keys"]')?.getAttribute("href")).toBe("/admin/platform/vaults/team-keys");
});

it("opens a vault's page from anywhere on its row", async () => {
  await show();
  await act(async () => container.querySelector<HTMLElement>("tbody tr td")!.click());
  expect(location()).toBe("/admin/platform/vaults/research");
});

it("says what a vault is for when there is none", async () => {
  vaults = [];
  await show();
  expect(container.textContent).toContain("No shared vaults yet");
  expect(container.querySelector("table")).toBeNull();
});

it("creates a vault from a handle and an optional name, then opens it", async () => {
  await show();
  await act(async () => button("New vault")!.click());
  await waitForUi(() => expect(dialog()?.textContent).toContain("New vault"));
  // A handle is required and must be well formed.
  expect(button("Create vault")!.disabled).toBe(true);
  await type("#vault-handle", "Not A Handle");
  expect(button("Create vault")!.disabled).toBe(true);
  await type("#vault-handle", "platform");
  await type("#vault-display-name", " Platform keys ");
  await submit();
  await waitForUi(() => expect(location()).toBe("/admin/platform/vaults/platform"));
  expect(writes()).toEqual([["POST", "/api/ui/admin/vaults", { handle: "platform", displayName: "Platform keys" }]]);
});

it("leaves the name out when none is given and shows why a handle is refused", async () => {
  await show();
  await act(async () => button("New vault")!.click());
  await waitForUi(() => expect(dialog()).not.toBeNull());
  await type("#vault-handle", "research");
  await submit();
  await waitForUi(() => expect(dialog()!.querySelector('[role="alert"]')?.textContent).toBe("a vault with the handle research already exists"));
  expect(writes()).toEqual([["POST", "/api/ui/admin/vaults", { handle: "research" }]]);
  expect(location()).toBe("/admin/platform/vaults");
});
