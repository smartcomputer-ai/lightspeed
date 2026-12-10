// @vitest-environment jsdom
import { act } from "react";
import { createRoot, type Root } from "react-dom/client";
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { MemoryRouter, Route, Routes, useLocation } from "react-router-dom";
import { afterEach, beforeEach, expect, it, vi } from "vitest";
import { AdminTemplatesPage } from "./AdminTemplatesPage";
import { waitForUi } from "@/test/wait-for-ui";

const mocks = vi.hoisted(() => ({ api: vi.fn() }));
vi.mock("@/api", async (original) => ({ ...await original<typeof import("@/api")>(), api: mocks.api }));

const summary = (handle: string, overrides: Record<string, unknown> = {}) => ({
  id: `id-${handle}`, handle, displayName: null, description: null, tags: [], metadata: {}, contentHash: "a".repeat(64), entryCount: 1,
  rules: [], linkCount: 0, pendingCount: 0, incompleteCount: 0, updatedBy: null, updatedAt: "2026-08-14T10:00:00.000Z", ...overrides,
});
let templates: ReturnType<typeof summary>[];
let root: Root;
let container: HTMLDivElement;
let client: QueryClient;
beforeEach(() => {
  vi.stubGlobal("IS_REACT_ACT_ENVIRONMENT", true);
  templates = [
    summary("starter", {
      displayName: "Starter kit", tags: ["starter", "mcp"], entryCount: 3, linkCount: 5, pendingCount: 1, incompleteCount: 2,
      rules: [
        { scope: "organization", organizationId: "org-data", organizationHandle: "data-team", mode: "required", takeOver: true },
        { scope: "deployment", organizationId: null, organizationHandle: null, mode: "required", takeOver: false },
      ],
    }),
    summary("runbooks", { tags: ["mcp"], rules: [{ scope: "deployment", organizationId: null, organizationHandle: null, mode: "offered", takeOver: false }], linkCount: 1 }),
  ];
  mocks.api.mockReset().mockImplementation(async (method: string, path: string) => {
    if (method === "GET" && path === "/api/v1/platform/templates") return { templates };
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
    <QueryClientProvider client={client}><MemoryRouter initialEntries={["/admin/platform/templates"]}>
      <Routes>
        <Route path="/admin/platform/templates" element={<><AdminTemplatesPage /><Location /></>} />
        <Route path="*" element={<Location />} />
      </Routes>
    </MemoryRouter></QueryClientProvider>,
  ));
  await waitForUi(() => expect(container.textContent).not.toContain("Loading"));
}
const rows = () => [...container.querySelectorAll("tbody tr")].map((row) => [...row.querySelectorAll("td")].slice(0, 4).map((cell) => cell.textContent));
const button = (label: string) => [...container.querySelectorAll<HTMLButtonElement>("button")].find((node) => node.textContent?.trim() === label);

it("lists templates by name with tags, where each applies and how their links stand", async () => {
  await show();
  expect([...container.querySelectorAll("table thead th")].map((cell) => cell.textContent)).toEqual(["Template", "Tags", "Applies to", "Universes", "Details"]);
  // A template without a display name is named by its handle.
  expect(rows()).toEqual([
    ["runbooksrunbooks1 entry", "mcp", "All universes · offered", "1"],
    ["Starter kitstarter3 entries", "startermcp", "All universes · required, data-team · required, takes over", "51 pending2 incomplete"],
  ]);
  expect(container.querySelector('a[aria-label="Open Starter kit"]')?.getAttribute("href")).toBe("/admin/platform/templates/starter");
});

it("filters templates by tag", async () => {
  await show();
  await act(async () => button("starter")!.click());
  expect(rows().map((row) => row[0])).toEqual(["Starter kitstarter3 entries"]);
  expect(button("starter")!.getAttribute("aria-pressed")).toBe("true");
  await act(async () => button("All")!.click());
  expect(rows()).toHaveLength(2);
});

it("opens a template's page from its row", async () => {
  await show();
  await act(async () => container.querySelector<HTMLElement>("tbody tr td")!.click());
  expect(container.querySelector('[data-testid="location"]')?.textContent).toBe("/admin/platform/templates/runbooks");
});

it("says templates are written as documents when there is none", async () => {
  templates = [];
  await show();
  expect(container.textContent).toContain("No templates yet");
  expect(container.textContent).toContain("Write templates as documents and apply them with lightspeed config apply");
  expect(container.querySelector("table")).toBeNull();
});
