// @vitest-environment jsdom
import { act } from "react";
import { createRoot, type Root } from "react-dom/client";
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { MemoryRouter, Route, Routes } from "react-router-dom";
import { afterEach, beforeEach, expect, it, vi } from "vitest";
const { organizationActions, universeActions } = await vi.hoisted(() => import("@lightspeed-ai/platform-shared"));
import { PermissionIdentityProvider } from "@/lib/permissions";
import { ProfilesPage } from "./ProfilesPage";

const mocks = vi.hoisted(() => ({ api: vi.fn(), role: "operator" }));
vi.mock("@/api", async (original) => ({ ...await original<typeof import("@/api")>(), api: mocks.api }));
vi.mock("@/lib/universes", () => ({ useActiveUniverse: () => ({ universe: { id: "universe", role: mocks.role, actions: [...universeActions([mocks.role as never])] }, handle: "universe", isLoading: false }) }));
vi.mock("@/lib/sessions/editor-options", () => ({ useSessionConfigEditorOptions: () => ({}) }));
let root: Root;
let container: HTMLDivElement;
let client: QueryClient;
const profiles = ["own", "other"].map((profileId) => ({ profileId, displayName: profileId, revision: 1, config: { model: { model: "internal-model" } }, instructions: { type: "text", text: "Profile instructions" } }));
beforeEach(() => {
  vi.useFakeTimers();
  vi.stubGlobal("IS_REACT_ACT_ENVIRONMENT", true);
  vi.stubGlobal("PointerEvent", MouseEvent);
  mocks.role = "operator";
  mocks.api.mockReset().mockImplementation(async (method: string, path: string) => {
    if (method === "GET" && path.endsWith("/profiles")) return profiles;
    if (method === "GET" && path.includes("/profiles/")) return profiles.find((profile) => path.endsWith(`/${profile.profileId}`));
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
  vi.useRealTimers();
  vi.unstubAllGlobals();
});
async function settle() {
  await act(async () => { await vi.advanceTimersByTimeAsync(10); });
  await act(async () => { await vi.advanceTimersByTimeAsync(10); });
}
async function show(id = "other") {
  await act(async () => root.render(
    <QueryClientProvider client={client}><PermissionIdentityProvider userId="user" platformAdmin={false}><MemoryRouter initialEntries={[`/u/universe/profiles/${id}`]}><Routes><Route path="/u/:handle/profiles/:profileId" element={<ProfilesPage />} /></Routes></MemoryRouter></PermissionIdentityProvider></QueryClientProvider>,
  ));
  await settle();
}
const toolbar = () => [...container.querySelectorAll<HTMLButtonElement>("[data-header-tools] button")]
  .map((button) => button.ariaLabel ?? button.dataset.saveState);
async function openProfileActions() {
  const trigger = container.querySelector<HTMLButtonElement>('[aria-label="Profile actions"]')!;
  await act(async () => trigger.click());
  await settle();
  return [...document.querySelectorAll<HTMLElement>('[role="menuitem"]')];
}
it("lets an operator create, edit and delete profiles", async () => {
  await show();
  expect(container.querySelector('[aria-label="New profile"]')).not.toBeNull();
  expect(container.querySelector<HTMLInputElement>("#profile-display-name")?.readOnly).toBe(false);
  expect([...container.querySelectorAll<HTMLInputElement>("input")].find((input) => input.value === "internal-model")?.readOnly).toBe(false);
  const actions = await openProfileActions();
  const remove = actions.find((item) => item.textContent === "Delete profile")!;
  expect(remove.dataset.variant).toBe("destructive");
  await act(async () => remove.click());
  await settle();
  expect(document.querySelector('[role="alertdialog"]')?.textContent).toContain("Delete profile other?");
  expect(mocks.api.mock.calls.some(([method]) => method === "DELETE")).toBe(false);
});
it("keeps Save and Default on the toolbar and groups Copy, Help and Delete under Profile actions", async () => {
  await show();
  expect(toolbar()).toEqual(["saved", "Default for new sessions", "Profile actions"]);
  const actions = await openProfileActions();
  expect(actions.map((item) => item.textContent)).toEqual(["Copy as new profile", "Help", "Delete profile"]);
  expect(actions[1]?.getAttribute("aria-haspopup")).toBe("menu");
});
it.each(["contributor", "viewer"])("offers only Help in Profile actions for a %s", async (role) => {
  mocks.role = role;
  await show();
  expect(container.querySelector('[aria-label="New profile"]')).toBeNull();
  expect(container.querySelector<HTMLInputElement>("#profile-display-name")?.readOnly).toBe(true);
  expect(container.textContent).toContain("Profile instructions");
  expect([...container.querySelectorAll<HTMLInputElement>("input")].find((input) => input.value === "internal-model")?.readOnly).toBe(true);
  expect(container.querySelector("pre")).toBeNull();
  expect(toolbar()).toEqual(["Default for new sessions", "Profile actions"]);
  const actions = await openProfileActions();
  expect(actions.map((item) => item.textContent)).toEqual(["Help"]);
});
it("keeps JSON available but read-only for a viewer", async () => {
  mocks.role = "viewer";
  await show();
  expect(container.querySelector('[aria-label="New profile"]')).toBeNull();
  const json = [...container.querySelectorAll<HTMLButtonElement>('button')].find((button) => button.textContent === "JSON")!;
  await act(async () => json.click());
  const text = container.querySelector<HTMLTextAreaElement>('[aria-label="Profile JSON"]');
  expect(text?.readOnly).toBe(true);
  expect(text?.value).toContain("internal-model");
});
