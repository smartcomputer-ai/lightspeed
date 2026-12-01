// @vitest-environment jsdom
import { act, type ReactElement, type ReactNode } from "react";
import { createRoot, type Root } from "react-dom/client";
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import type { SessionConfigOptionsResponse } from "@lightspeed-ai/sdk";
import { afterEach, beforeEach, expect, it, vi } from "vitest";
import { waitForUi } from "@/test/wait-for-ui";
import { ExternalComposerModelPicker } from "./external-composer-model-picker";

const mocks = vi.hoisted(() => ({ api: vi.fn() }));
vi.mock("@/api", async (original) => ({ ...await original<typeof import("@/api")>(), api: mocks.api }));
// Retain the public open/close behavior without the floating positioner in jsdom.
vi.mock("@/components/ui/popover", async () => {
  const { createContext, useContext, cloneElement } = await import("react");
  const State = createContext({ open: false, onOpenChange: (_: boolean) => {} });
  return {
    Popover: (props: { open: boolean; onOpenChange: (open: boolean) => void; children: ReactNode }) => <State.Provider value={props}>{props.children}</State.Provider>,
    PopoverTrigger: ({ render, children }: { render: ReactElement<{ onClick: () => void }>; children: ReactNode }) => {
      const state = useContext(State);
      return cloneElement(render, { onClick: () => state.onOpenChange(!state.open) }, children);
    },
    PopoverContent: ({ children }: { children: ReactNode }) => useContext(State).open ? children : null,
  };
});

const path = "/api/ui/universes/u/sessions/s/config";
const onOpenSettings = vi.fn();
const initial: SessionConfigOptionsResponse = {
  configRevision: 7, config: { type: "external", options: { "vendor.trace": true } },
  options: [
    { id: "vendor.model", category: "model", type: "select", name: "Model", currentValue: "local.a",
      options: [{ group: "local", name: "Installed", options: [{ value: "local.a", name: "Alpha" }, { value: "local.b", name: "Beta" }] }] },
    { id: "vendor.depth", category: "thought_level", type: "select", name: "Depth", currentValue: "strong",
      options: [{ value: "strong", name: "Deep" }, { value: "weak", name: "Shallow" }] },
    { id: "vendor.trace", category: "custom", type: "boolean", name: "Trace", currentValue: true },
  ],
};

let root: Root;
let mount: HTMLDivElement;
let client: QueryClient;
beforeEach(() => {
  vi.stubGlobal("IS_REACT_ACT_ENVIRONMENT", true);
  onOpenSettings.mockClear();
  mocks.api.mockReset();
  mount = document.createElement("div");
  document.body.append(mount);
  root = createRoot(mount);
  client = new QueryClient();
});
afterEach(async () => {
  await act(async () => root.unmount());
  client.clear();
  mount.remove();
  vi.unstubAllGlobals();
});
async function render(idle = true) {
  await act(async () => root.render(<QueryClientProvider client={client}>
    <ExternalComposerModelPicker universeId="u" sessionId="s" idle={idle} onOpenSettings={onOpenSettings} />
  </QueryClientProvider>));
}
function trigger() { return mount.querySelector<HTMLButtonElement>('button[aria-label^="Model"]')!; }
async function click(button: HTMLButtonElement) { await act(async () => button.click()); }
async function search(query: string) {
  const input = mount.querySelector<HTMLInputElement>('input[aria-label="Search models"]')!;
  await act(async () => {
    Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, "value")!.set!.call(input, query);
    input.dispatchEvent(new Event("input", { bubbles: true }));
  });
  await act(async () => input.dispatchEvent(new KeyboardEvent("keydown", { key: "Enter", bubbles: true })));
}

it("discovers on open, filters the agent's model choices, and saves the selected advertised ID and revision", async () => {
  let snapshot = initial;
  mocks.api.mockImplementation(async (method, _path, body) => {
    if (method === "POST") return snapshot;
    snapshot = { configRevision: 8, config: body.config, options: [
      { type: "select", id: "vendor.model", name: "Model", category: "model", currentValue: "local.b", options: [{ value: "local.b", name: "Beta" }] },
    ] };
    return { id: "s", configRevision: 8, config: body.config };
  });
  await render();
  expect(mocks.api).not.toHaveBeenCalled();
  await click(trigger());
  await waitForUi(() => expect(mount.querySelector('[role="radio"][aria-checked="true"]')?.textContent).toContain("Alpha"));
  expect(trigger().textContent).toContain("Deep");
  expect(mount.textContent).toContain("Installed");
  expect(mount.textContent).toContain("Applies to this session.");
  expect(mount.textContent).not.toContain("Trace");
  expect(mount.textContent).not.toContain("Save as session default");

  await search("unavailable");
  expect(mount.textContent).toContain("No matching models.");
  expect(mocks.api).toHaveBeenCalledTimes(1);
  await search("bet");
  await waitForUi(() => expect(trigger().textContent).toContain("Beta"));
  expect(mocks.api).toHaveBeenCalledWith("PUT", path, {
    config: { type: "external", options: { "vendor.model": "local.b", "vendor.trace": true } }, expectedConfigRevision: 7,
  });
  expect(mocks.api.mock.calls.map(([method]) => method)).toEqual(["POST", "PUT", "POST"]);
  expect(mount.querySelector('section[aria-label="Reasoning effort"]')).toBeNull();
  expect(trigger().textContent).not.toContain("·");
});

it("writes boolean reasoning choices as advertised and closes discovery when a run begins", async () => {
  const effort = { id: "vendor.think", type: "boolean" as const, category: "thought_level", name: "Think", currentValue: false };
  mocks.api.mockResolvedValueOnce({ ...initial, options: [effort] })
    .mockResolvedValueOnce({ id: "s" }).mockResolvedValueOnce({ ...initial, options: [{ ...effort, currentValue: true }] });
  await render();
  await click(trigger());
  const on = await waitForUi(() => {
    const button = [...mount.querySelectorAll<HTMLButtonElement>('[role="radio"]')].find((node) => node.textContent === "On");
    expect(button).toBeTruthy();
    return button!;
  });
  await click(on);
  await waitForUi(() => expect(trigger().textContent).toBe("On"));
  expect(mocks.api).toHaveBeenCalledWith("PUT", path, {
    config: { type: "external", options: { "vendor.think": true, "vendor.trace": true } }, expectedConfigRevision: 7,
  });
  await render(false);
  expect(trigger().disabled).toBe(true);
  expect(mount.querySelector('[role="radio"]')).toBeNull();
  await render();
  expect(mocks.api).toHaveBeenCalledTimes(3);
});

it("links to full session settings for recovery and keeps the remaining controls out of the composer", async () => {
  mocks.api.mockResolvedValue({ ...initial, requiresConfirmation: true });
  await render();
  await click(trigger());
  await waitForUi(() => expect(mount.textContent).toContain("Confirm the agent’s current configuration"));
  expect(mount.querySelector<HTMLButtonElement>('[role="radio"]')?.disabled).toBe(true);
  const settings = [...mount.querySelectorAll("button")].find((button) => button.textContent === "Session settings…")!;
  await click(settings);
  expect(onOpenSettings).toHaveBeenCalledOnce();
  expect(mount.querySelector('[role="radiogroup"]')).toBeNull();
  await client.invalidateQueries({ queryKey: ["session-config-options", "u", "s"] });
  expect(mocks.api).toHaveBeenCalledTimes(1);
});

it("clears a previous save error when reopening after another settings edit", async () => {
  mocks.api.mockImplementation(async (method) => {
    if (method === "PUT") throw new Error("The configuration revision changed.");
    return initial;
  });
  await render();
  await click(trigger());
  await waitForUi(() => expect(trigger().textContent).toContain("Alpha"));
  await search("bet");
  await waitForUi(() => expect(mount.querySelector('[role="alert"]')?.textContent).toContain("revision changed"));
  await click(trigger());
  await click(trigger());
  await waitForUi(() => expect(client.isFetching()).toBe(0));
  expect(mount.querySelector('[role="alert"]')).toBeNull();
});
