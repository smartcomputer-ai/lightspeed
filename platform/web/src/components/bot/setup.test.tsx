// @vitest-environment jsdom
import { act } from "react";
import { createRoot, type Root } from "react-dom/client";
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { MemoryRouter } from "react-router-dom";
import { afterEach, beforeEach, expect, it, vi } from "vitest";
const { universeActions } = await vi.hoisted(() => import("@lightspeed-ai/platform-shared"));
import type { BotView } from "@/api";
import { PermissionIdentityProvider } from "@/lib/permissions";
import { waitForUi } from "@/test/wait-for-ui";
import { BotSetup } from "./setup";

const mocks = vi.hoisted(() => ({ api: vi.fn() }));
vi.mock("@/api", async (original) => ({ ...await original<typeof import("@/api")>(), api: mocks.api }));
vi.mock("@/lib/universes", () => ({ useActiveUniverse: () => ({ universe: { id: "universe", lightspeedUniverseId: "universe", role: "operator", actions: [...universeActions(["operator"])], handle: "test", name: "Test" }, handle: "test", isLoading: false }) }));

const owned = { kind: "profile", resourceId: "starter", path: "", templateId: "t-starter", templateHandle: "starter", templateDisplayName: "Starter kit" };
const bot = (profileId: string) => ({ botId: "triage", displayName: "Triage", profileId, revision: 1, createdAtMs: 1, updatedAtMs: 1 }) as unknown as BotView;

let root: Root;
let container: HTMLDivElement;
let client: QueryClient;
beforeEach(() => {
  vi.stubGlobal("IS_REACT_ACT_ENVIRONMENT", true);
  // The hash opens the section, which then scrolls into view; jsdom has no scrolling.
  window.location.hash = "#session-profile";
  Element.prototype.scrollIntoView = vi.fn();
  mocks.api.mockReset().mockImplementation(async (method: string, path: string) => {
    if (method !== "GET") throw new Error(`Unexpected request: ${method} ${path}`);
    if (path === "/api/v1/platform/universes/universe/templates") return { templates: [], resources: [owned] };
    if (path.endsWith("/profiles/starter")) return { profileId: "starter", displayName: "Starter", revision: 1, config: {}, instructions: { type: "text", text: "Be brief." } };
    if (path.endsWith("/profiles/mine")) return { profileId: "mine", displayName: "Mine", revision: 1, config: {}, instructions: { type: "text", text: "Be brief." } };
    if (path.endsWith("/workspaces")) return [];
    if (path.endsWith("/profiles")) return [{ profileId: "starter", displayName: "Starter", revision: 1 }, { profileId: "mine", displayName: "Mine", revision: 1 }];
    if (path.endsWith("/bots")) return { bots: [] };
    if (path.endsWith("/triggers")) return { triggers: [] };
    return {};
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
  window.location.hash = "";
  delete (Element.prototype as Partial<Element>).scrollIntoView;
  vi.unstubAllGlobals();
});

async function show(profileId: string) {
  await act(async () => root.render(
    <QueryClientProvider client={client}><PermissionIdentityProvider userId="user" platformAdmin={false}>
      <MemoryRouter><BotSetup universeId="universe" handle="test" bot={bot(profileId)} manage /></MemoryRouter>
    </PermissionIdentityProvider></QueryClientProvider>,
  ));
  await waitForUi(() => expect(client.isFetching()).toBe(0));
  await waitForUi(() => expect(container.querySelector("#bot-base-instructions")).toBeTruthy());
  return container.querySelector<HTMLElement>("#session-profile")!;
}
const buttons = (scope: ParentNode) => [...scope.querySelectorAll<HTMLButtonElement>("button")].map((node) => node.textContent?.trim());

it("shows a profile a template manages read-only, with no save, and offers to copy it", async () => {
  const section = await show("starter");
  await waitForUi(() => expect(section.textContent).toContain("Managed by template Starter kitChange it in the template."));
  expect(section.querySelector<HTMLTextAreaElement>("#bot-base-instructions")?.disabled).toBe(true);
  expect(section.querySelector('[aria-label="Profile configuration"]')).not.toBeNull();
  expect(buttons(section)).not.toContain("Save");
  const copy = [...section.querySelectorAll("a")].find((link) => link.textContent === "Copy as new profile");
  expect(copy?.getAttribute("href")).toBe("/u/test/profiles/starter?new=profile&from=starter");
});

it("keeps a profile no template manages editable from the bot's setup", async () => {
  const section = await show("mine");
  expect(section.textContent).not.toContain("Managed by template");
  expect(section.querySelector<HTMLTextAreaElement>("#bot-base-instructions")?.disabled).toBe(false);
  expect(section.querySelector('[aria-label="Profile configuration"]')).toBeNull();
  expect([...section.querySelectorAll("a")].some((link) => link.textContent === "Copy as new profile")).toBe(false);
});
