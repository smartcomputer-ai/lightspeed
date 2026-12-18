// @vitest-environment jsdom
import { act } from "react";
import { createRoot, type Root } from "react-dom/client";
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { afterEach, beforeEach, expect, it, vi } from "vitest";
import { RenameSessionDialog } from "./rename-session-dialog";
import { settleQueries } from "@/test/settle-queries";

const mocks = vi.hoisted(() => ({ api: vi.fn(), openChange: vi.fn() }));
vi.mock("@/api", async (original) => ({ ...await original<typeof import("@/api")>(), api: mocks.api }));
let root: Root;
let container: HTMLDivElement;
let client: QueryClient;
beforeEach(() => {
  vi.useFakeTimers();
  vi.stubGlobal("IS_REACT_ACT_ENVIRONMENT", true);
  vi.stubGlobal("PointerEvent", MouseEvent);
  mocks.api.mockReset().mockImplementation(async (_method: string, _path: string, body: { displayName: string | null }) => ({ id: "s", displayName: body.displayName }));
  mocks.openChange.mockReset();
  client = new QueryClient({ defaultOptions: { queries: { retry: false, gcTime: Infinity } } });
  container = document.createElement("div"); document.body.append(container); root = createRoot(container);
});
afterEach(async () => {
  await act(async () => root.unmount());
  client.clear(); container.remove(); vi.useRealTimers(); vi.unstubAllGlobals();
});
async function show(currentName: string | null, currentNameSource?: "user" | "agent" | "system") {
  await act(async () => root.render(<QueryClientProvider client={client}>
    <RenameSessionDialog universeId="u" sessionId="s" currentName={currentName} currentNameSource={currentNameSource} open onOpenChange={mocks.openChange} />
  </QueryClientProvider>));
  await settleQueries(client, { minSteps: 4 });
}
const input = () => document.body.querySelector<HTMLInputElement>("#rename-session-name")!;
const rename = () => [...document.body.querySelectorAll<HTMLButtonElement>("button")].find((node) => node.textContent === "Rename")!;
async function type(value: string) {
  await act(async () => {
    const setter = Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, "value")!.set!;
    setter.call(input(), value);
    input().dispatchEvent(new Event("input", { bubbles: true }));
  });
}
async function submit() {
  await act(async () => rename().click());
  await settleQueries(client, { minSteps: 4 });
}

it("starts from the current name and renames only once it changes", async () => {
  await show("Scratch chat", "user");
  expect(input().value).toBe("Scratch chat");
  expect(rename().disabled).toBe(true);
  await type("  Release review ");
  await submit();
  expect(mocks.api.mock.calls).toEqual([["PUT", "/api/ui/universes/u/sessions/s/name", { displayName: "Release review" }]]);
  expect(mocks.openChange).toHaveBeenCalledWith(false);
});

it.each(["agent", "system", undefined] as const)("confirms an existing name with source %s as a user choice", async source => {
  const key = ["session", "u", "s"];
  client.setQueryData(key, { id: "s", displayName: "Review", displayNameSource: source });
  mocks.api.mockResolvedValueOnce({ id: "s", displayName: "Review", displayNameSource: "user" });
  await show("Review", source);
  await submit();
  expect(mocks.api.mock.calls).toEqual([["PUT", "/api/ui/universes/u/sessions/s/name", { displayName: "Review" }]]);
  expect(client.getQueryData(key)).toMatchObject({ displayName: "Review", displayNameSource: "user" });
});

it("clears the name when left empty", async () => {
  const key = ["session", "u", "s"];
  client.setQueryData(key, { id: "s", displayName: "Scratch chat", displayNameSource: "agent" });
  await show("Scratch chat", "agent");
  await type("   ");
  await submit();
  expect(mocks.api.mock.calls).toEqual([["PUT", "/api/ui/universes/u/sessions/s/name", { displayName: null }]]);
  expect(client.getQueryData(key)).toEqual({ id: "s", displayName: null });
});

it("shows why a rename failed and stays open", async () => {
  mocks.api.mockRejectedValueOnce(new Error("universe permission required: controlSession"));
  await show(null);
  await type("Mine");
  await submit();
  expect(document.body.textContent).toContain("universe permission required: controlSession");
  expect(mocks.openChange).not.toHaveBeenCalledWith(false);
});
