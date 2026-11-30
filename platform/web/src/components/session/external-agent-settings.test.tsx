// @vitest-environment jsdom
import { act, type ReactNode } from "react";
import { createRoot, type Root } from "react-dom/client";
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { afterEach, beforeEach, expect, it, vi } from "vitest";
import type { SessionConfigOptionsResponse } from "@lightspeed-ai/sdk";
import { ApiError, type SessionView } from "@/api";
import { waitForUi } from "@/test/wait-for-ui";
import { ExternalAgentSettings } from "./external-agent-settings";

const mocks = vi.hoisted(() => ({ api: vi.fn(), retention: true, environments: [] as unknown[] }));
vi.mock("@/api", async (original) => ({ ...await original<typeof import("@/api")>(), api: mocks.api }));
vi.mock("@/lib/permissions", () => ({ useActionPermissions: () => ({ can: (action: string) => action !== "setSessionRetention" || mocks.retention }) }));
vi.mock("@/lib/environments", async (original) => ({
  ...await original<typeof import("@/lib/environments")>(),
  openEnvironmentsQuery: () => ({ queryKey: ["environments", "u"], queryFn: async () => mocks.environments }),
}));
// Expose the choices and group labels as native controls in jsdom.
vi.mock("@/components/ui/select", async () => {
  const { Children, isValidElement } = await import("react");
  return {
    Select: ({ value, children, disabled, onValueChange }: { value: string; children: ReactNode; disabled: boolean; onValueChange: (value: string) => void }) =>
      <select value={value} disabled={disabled} onChange={(e) => onValueChange(e.target.value)}>{children}</select>,
    SelectContent: ({ children }: { children: ReactNode }) => children,
    SelectTrigger: () => null, SelectValue: () => null, SelectLabel: () => null,
    SelectGroup: ({ children }: { children: ReactNode }) => {
      const heading = Children.toArray(children)[0];
      return <optgroup label={isValidElement<{ children: string }>(heading) ? heading.props.children : ""}>{children}</optgroup>;
    },
    SelectItem: ({ value, children }: { value: string; children: ReactNode }) => <option value={value}>{children}</option>,
  };
});

const path = "/api/ui/universes/u/sessions/s/config";
function options(revision: number, model: string): SessionConfigOptionsResponse {
  return {
    configRevision: revision,
    config: { type: "external", options: { ...(model === "b" ? { "vendor/model": "b" } : {}), trace: false } },
    options: [
      { id: "trace", type: "boolean", name: "Trace", category: "vendor/logging", currentValue: false },
      { id: "vendor/model", type: "select", category: "model", name: "Model", currentValue: model,
        options: [{ group: "local", name: "Installed", options: [{ value: "a", name: "Alpha" }, { value: "b", name: "Beta" }] }] },
      ...(model === "b" ? [{ id: "effort", type: "select" as const, category: "thought_level", name: "Reasoning",
        currentValue: "deep", options: [{ value: "deep", name: "Deep" }] }] : []),
    ],
  };
}

let root: Root;
let mount: HTMLDivElement;
let client: QueryClient;
beforeEach(() => {
  vi.stubGlobal("IS_REACT_ACT_ENVIRONMENT", true);
  mocks.api.mockReset();
  mocks.retention = true;
  mocks.environments = [];
  mount = document.createElement("div");
  document.body.appendChild(mount);
  root = createRoot(mount);
  client = new QueryClient();
});
afterEach(async () => {
  await act(async () => root.unmount());
  client.clear();
  mount.remove();
  vi.unstubAllGlobals();
});
async function render(idle = true, canConfigure = true, overrides: Record<string, string | boolean> = {}, fields: Partial<SessionView> = {}) {
  const session: SessionView = {
    createdAtMs: 0, updatedAtMs: 0, configRevision: 0, lifecycleControlled: false,
    access: { visibility: "restricted" }, retention: { rootSessionId: "s" },
    id: "s", engine: "external", lifecycleStatus: "open", activity: idle ? "idle" : "working",
    config: { type: "external", options: overrides },
    ...fields,
  };
  await act(async () => root.render(<QueryClientProvider client={client}>
    <ExternalAgentSettings universeId="u" session={session} runActive={!idle} canConfigure={canConfigure} />
  </QueryClientProvider>));
}
async function click(selector: string) {
  const button = mount.querySelector<HTMLButtonElement>(selector);
  expect(button, selector).toBeTruthy();
  await act(async () => button!.click());
}
async function pick(value: string) {
  const select = mount.querySelector("select")!;
  expect(select.disabled).toBe(false);
  await act(async () => { select.value = value; select.dispatchEvent(new Event("change", { bubbles: true })); });
}
const trigger = 'button[aria-label="Agent settings"]';
const savedList = 'dl[aria-label="Saved overrides"]';
function facts() {
  return Object.fromEntries([...mount.querySelectorAll('dl[aria-label="Launch"] > div')]
    .map((row) => [row.querySelector("dt")!.textContent, row.querySelector("dd")!.textContent]));
}
async function openPanel(title: string) {
  const panel = [...mount.querySelectorAll<HTMLButtonElement>("button[aria-expanded]")].find((button) => button.textContent?.includes(title));
  expect(panel, title).toBeTruthy();
  await act(async () => panel!.click());
}
async function type(selector: string, value: string) {
  const input = mount.querySelector<HTMLInputElement>(selector);
  expect(input, selector).toBeTruthy();
  await act(async () => {
    Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, "value")!.set!.call(input, value);
    input!.dispatchEvent(new Event("input", { bubbles: true }));
  });
}
function button(text: string) {
  return [...mount.querySelectorAll<HTMLButtonElement>("button")].find((candidate) => candidate.textContent?.trim() === text);
}

it("discovers on open, preserves sparse overrides, and rereads dependent controls after each edit", async () => {
  let current = options(7, "a");
  mocks.api.mockImplementation(async (method, _path, body) => {
    if (method === "POST") return current;
    current = { ...options(current.configRevision + 1, body.config.options["vendor/model"]), config: body.config };
    return { id: "s", config: current.config, configRevision: current.configRevision };
  });
  client.setQueryData(["session", "u", "s"], { id: "s", configRevision: 6, config: { type: "external", options: {} } });
  await render();
  expect(mocks.api).not.toHaveBeenCalled();
  await click(trigger);
  await waitForUi(() => expect(mount.querySelector("optgroup")?.label).toBe("Installed"));
  expect(mount.querySelector("select")?.value).toBe("a");
  expect(client.getQueryData(["session", "u", "s"])).toMatchObject({ configRevision: 7, config: current.config });
  expect(mount.querySelector('[role="switch"]')).toBeTruthy();

  await pick("b");
  expect(mocks.api).toHaveBeenCalledWith("PUT", path, {
    config: { type: "external", options: { "vendor/model": "b", trace: false } }, expectedConfigRevision: 7,
  });
  await waitForUi(() => expect(mount.textContent).toContain("Reasoning"));
  await click('[role="switch"]');
  expect(mocks.api).toHaveBeenCalledWith("PUT", path, {
    config: { type: "external", options: { "vendor/model": "b", trace: true } }, expectedConfigRevision: 8,
  });
  await waitForUi(() => expect(client.isFetching()).toBe(0));
  await waitForUi(() => expect(mount.textContent).toContain("Saved override is On."));
  await click('button[aria-label="Remove override for Trace"]');
  expect(mocks.api).toHaveBeenCalledWith("PUT", path, {
    config: { type: "external", options: { "vendor/model": "b" } }, expectedConfigRevision: 9,
  });
});

it("reloads after a revision conflict and waits for an explicit second edit", async () => {
  mocks.api.mockResolvedValueOnce(options(1, "a"))
    .mockRejectedValueOnce(new ApiError(409, { error: "Config revision changed." }))
    .mockResolvedValueOnce(options(4, "b"));
  await render();
  await click(trigger);
  await waitForUi(() => expect(mount.querySelector("select")?.value).toBe("a"));
  await pick("b");
  await waitForUi(() => expect(mount.querySelector("select")?.value).toBe("b"));
  expect(mount.querySelector('[role="alert"]')?.textContent).toContain("Config revision changed");
  expect(mocks.api.mock.calls.map(([method]) => method)).toEqual(["POST", "PUT", "POST"]);
});

it("can release multiple unavailable settings in one revision-checked write", async () => {
  const empty = { type: "external", options: {} };
  mocks.api.mockResolvedValueOnce({ configRevision: 5, options: [], config: { type: "external", options: { retired: true, oldModel: "a" } } })
    .mockResolvedValueOnce({ id: "s", configRevision: 6, config: empty })
    .mockResolvedValueOnce({ configRevision: 6, options: [], config: empty });
  await render();
  await click(trigger);
  const clear = await waitForUi(() => {
    const button = [...mount.querySelectorAll("button")].find((candidate) => candidate.textContent === "Remove all overrides");
    expect(button).toBeTruthy();
    return button!;
  });
  await act(async () => clear.click());
  await waitForUi(() => expect(mount.textContent).toContain("This agent has no configurable settings."));
  expect(mocks.api).toHaveBeenCalledWith("PUT", path, { config: empty, expectedConfigRevision: 5 });
  expect(mocks.api.mock.calls.map(([method]) => method)).toEqual(["POST", "PUT", "POST"]);
});

it("can pin a single offered value already in effect and cannot pin an unavailable current value", async () => {
  const config = { type: "external", options: {} };
  const snapshot = {
    configRevision: 8, config,
    options: [
      { id: "model", type: "select", category: "model", name: "Model", currentValue: "only",
        options: [{ group: "local", name: "Installed", options: [{ value: "only", name: "Only model" }] }] },
      { id: "speed", type: "select", category: "speed", name: "Speed", currentValue: "legacy", options: [{ value: "fast", name: "Fast" }] },
    ],
  };
  const pinned = { type: "external", options: { model: "only" } };
  mocks.api.mockResolvedValueOnce(snapshot)
    .mockResolvedValueOnce({ id: "s", configRevision: 9, config: pinned })
    .mockResolvedValueOnce({ ...snapshot, configRevision: 9, config: pinned });
  await render();
  await click(trigger);
  await waitForUi(() => expect(mount.querySelector("select")?.value).toBe("only"));
  expect(mount.querySelector('[aria-label="Keep this value for Speed"]')).toBeNull();
  await click('button[aria-label="Keep this value for Model"]');
  await waitForUi(() => expect(mount.querySelector('[aria-label="Remove override for Model"]')).toBeTruthy());
  expect(mocks.api).toHaveBeenCalledWith("PUT", path, { config: pinned, expectedConfigRevision: 8 });
});

it("can confirm an uncertain write when the agent offers no controls and the saved map is empty", async () => {
  const config = { type: "external", options: {} };
  const snapshot = { configRevision: 3, options: [], config };
  mocks.api.mockResolvedValueOnce({ ...snapshot, requiresConfirmation: true })
    .mockResolvedValueOnce({ id: "s", configRevision: 3, config })
    .mockResolvedValueOnce(snapshot);
  await render();
  await click(trigger);
  await waitForUi(() => expect(mount.textContent).toContain("Confirm its settings"));
  const confirm = [...mount.querySelectorAll("button")].find((button) => button.textContent === "Use current agent settings")!;
  await act(async () => confirm.click());
  await waitForUi(() => expect(mount.textContent).toContain("This agent has no configurable settings."));
  expect(mocks.api).toHaveBeenCalledWith("PUT", path, { config, expectedConfigRevision: 3 });
});

it("disables discovery during runs and retries an unavailable agent only on request", async () => {
  mocks.api.mockRejectedValueOnce(new Error("Environment offline")).mockResolvedValueOnce({
    configRevision: 0, config: { type: "external", options: {} }, options: [],
  });
  await render(false);
  expect(mount.querySelector(trigger)).toBeNull();
  expect(mount.textContent).toContain("while the session is idle");
  expect(mocks.api).not.toHaveBeenCalled();
  await render();
  await click(trigger);
  await waitForUi(() => expect(mount.querySelector('[role="alert"]')?.textContent).toBe("Environment offline"));
  const retry = [...mount.querySelectorAll("button")].find((button) => button.textContent === "Retry")!;
  await act(async () => retry.click());
  await waitForUi(() => expect(mount.textContent).toContain("This agent has no configurable settings."));
  expect(mocks.api).toHaveBeenCalledTimes(2);
});

it("shows saved overrides to readers without contacting the agent", async () => {
  await render(true, false, { "vendor/model": "a", trace: false }, { metadata: { team: "infra" } });
  expect([...mount.querySelectorAll(`${savedList} dt`)].map((entry) => entry.textContent)).toEqual(["vendor/model", "trace"]);
  expect([...mount.querySelectorAll(`${savedList} dd`)].map((entry) => entry.textContent)).toEqual(["a", "false"]);
  expect(mount.querySelector(trigger)).toBeNull();
  await openPanel("Session metadata");
  expect(mount.querySelector<HTMLInputElement>('[aria-label="Metadata value 1"]')).toMatchObject({ value: "infra", disabled: true });
  expect(button("Save session data")).toBeUndefined();
  expect(mocks.api).not.toHaveBeenCalled();
});

it("names the agent, environment, and working directory the session was launched with", async () => {
  mocks.environments = [{ environmentId: "build", displayName: "Build machine", status: "ready" }];
  await render(true, true, {}, { externalAgentId: "codex", activeEnvironmentId: "build", externalCwd: "/work/repo" });
  await waitForUi(() => expect(facts()).toEqual({
    Agent: "Codexcodex", Environment: "Build machinebuild", "Working directory": "/work/repo",
  }));

  mocks.environments = [];
  client.clear();
  await render(true, true, {}, { externalAgentId: "vendor-agent", activeEnvironmentId: "gone" });
  await waitForUi(() => expect(facts()).toEqual({
    Agent: "vendor-agent", Environment: "gone", "Working directory": "Environment default",
  }));
  expect(mocks.api).not.toHaveBeenCalled();
});

it("replaces the stored override list with the live controls and restores it when they close", async () => {
  mocks.api.mockResolvedValue(options(3, "b"));
  await render(true, true, { "vendor/model": "b", trace: false });
  expect(mount.querySelector(savedList)).toBeTruthy();
  await click(trigger);
  expect(mount.querySelector(savedList)).toBeTruthy();
  await waitForUi(() => expect(mount.querySelector("select")?.value).toBe("b"));
  expect(mount.querySelector(savedList)).toBeNull();
  expect(mount.textContent).not.toContain("Saved overrides");
  expect(mount.querySelector('[aria-label="Remove override for Model"]')).toBeTruthy();
  await click(trigger);
  expect(mount.querySelector("select")).toBeNull();
  expect(mount.querySelector(savedList)).toBeTruthy();
});

it("keeps the stored override list in view when the agent cannot be reached", async () => {
  mocks.api.mockRejectedValue(new Error("Environment offline"));
  await render(true, true, { trace: true });
  await click(trigger);
  await waitForUi(() => expect(mount.querySelector('[role="alert"]')?.textContent).toBe("Environment offline"));
  expect([...mount.querySelectorAll(`${savedList} dt`)].map((entry) => entry.textContent)).toEqual(["trace"]);
});

it("saves metadata and automatic deletion together without contacting the agent", async () => {
  const stored = { metadata: { team: "infra" }, retention: { rootSessionId: "s", deleteAfterCloseMs: 86_400_000 } };
  mocks.api.mockResolvedValue({ id: "s" });
  await render(true, true, {}, stored);
  const save = () => button("Save session data")!;
  expect(save().disabled).toBe(true);

  await openPanel("Session metadata");
  await type('[aria-label="Metadata value 1"]', "platform");
  await openPanel("Automatic deletion");
  expect(mount.querySelector<HTMLInputElement>("#session-retention-days")?.value).toBe("1");
  await type("#session-retention-days", "-1");
  expect(mount.textContent).toContain("must be a positive number of days");
  expect(save().disabled).toBe(true);
  await type("#session-retention-days", "2");
  await act(async () => save().click());

  await waitForUi(() => expect(mount.querySelector('[role="status"]')?.textContent).toBe("Saved."));
  const base = "/api/ui/universes/u/sessions/s";
  expect(mocks.api.mock.calls).toEqual([
    ["PUT", `${base}/metadata`, { metadata: { team: "platform" } }],
    ["PUT", `${base}/retention`, { deleteAfterCloseMs: 172_800_000 }],
  ]);
  expect(save().disabled).toBe(true);
});

it("offers metadata alone without retention permission and points a delegated child at its root", async () => {
  mocks.retention = false;
  await render();
  expect(mount.textContent).toContain("Session metadata");
  expect(mount.textContent).not.toContain("Automatic deletion");

  mocks.retention = true;
  await render(true, true, {}, { retention: { rootSessionId: "bot:v1:root" } });
  await openPanel("Automatic deletion");
  expect(mount.querySelector("#session-retention-days")).toBeNull();
  expect(mount.querySelector("a")?.getAttribute("href")).toBe("./bot%3Av1%3Aroot");
});

it("requires a new user action to discover again after the session becomes idle", async () => {
  mocks.api.mockResolvedValue(options(2, "a"));
  await render();
  await click(trigger);
  await waitForUi(() => expect(mount.querySelector("select")?.value).toBe("a"));

  await render(false);
  expect(mount.querySelector("select")).toBeNull();
  await render();
  expect(mount.querySelector(trigger)?.getAttribute("aria-expanded")).toBe("false");
  expect(mocks.api).toHaveBeenCalledTimes(1);
  await click(trigger);
  await waitForUi(() => expect(mocks.api).toHaveBeenCalledTimes(2));
});
