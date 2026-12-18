// @vitest-environment jsdom
import { act, useState } from "react";
import { createRoot, type Root } from "react-dom/client";
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { afterEach, beforeEach, expect, it, vi } from "vitest";
import type { InlineProfile } from "@/api";
import { settleQueries } from "@/test/settle-queries";
import type { EnvironmentAgentSelection } from "./environment-agent-form";
import { NewSessionSettingsDialog, profileForCreate } from "./new-session-settings";

const mocks = vi.hoisted(() => ({ api: vi.fn(), configure: true, retention: true }));
vi.mock("@/api", async (original) => ({ ...await original<typeof import("@/api")>(), api: mocks.api }));
vi.mock("@/lib/permissions", () => ({
  useActionPermissions: () => ({ can: (action: string) => action === "setSessionRetention" ? mocks.retention : mocks.configure }),
}));
vi.mock("@/lib/sessions/editor-options", () => ({ useSessionConfigEditorOptions: () => ({}) }));

const profile = {
  profileId: "dev",
  metadata: { team: "infra" },
  instructions: { type: "text", text: "Start by reading the code." },
  config: { model: { providerId: "openai", apiKind: "openai:responses", model: "test" } },
};
const onApply = vi.fn();
const onApplyAgent = vi.fn();
let root: Root;
let container: HTMLDivElement;
let client: QueryClient;

beforeEach(() => {
  vi.useFakeTimers();
  vi.stubGlobal("IS_REACT_ACT_ENVIRONMENT", true);
  vi.stubGlobal("PointerEvent", MouseEvent);
  mocks.configure = true;
  mocks.retention = true;
  mocks.api.mockReset();
  onApply.mockReset();
  onApplyAgent.mockReset();
  container = document.createElement("div");
  document.body.append(container);
  root = createRoot(container);
  client = new QueryClient({ defaultOptions: { queries: { retry: false } } });
});

afterEach(async () => {
  await act(async () => root.unmount());
  client.clear();
  container.remove();
  vi.useRealTimers();
  vi.unstubAllGlobals();
});

function Fixture({ inlineProfile = null, agent }: { inlineProfile?: InlineProfile | null; agent?: EnvironmentAgentSelection }) {
  const [open, setOpen] = useState(true);
  return <QueryClientProvider client={client}>
    <button onClick={() => setOpen(true)}>Open settings</button>
    <NewSessionSettingsDialog universeId="u" open={open} onOpenChange={setOpen}
      profile={profile} inlineProfile={inlineProfile} onApply={onApply}
      external={Boolean(agent)} agent={agent ?? null} onApplyAgent={onApplyAgent} />
  </QueryClientProvider>;
}

function button(label: string) {
  return [...document.querySelectorAll("button")].find((b) => b.textContent?.startsWith(label))!;
}

async function click(label: string) {
  await act(async () => button(label).click());
  await settleQueries(client);
}

async function edit(selector: string, text: string) {
  const field = document.querySelector<HTMLInputElement | HTMLTextAreaElement>(selector)!;
  await act(async () => {
    Object.getOwnPropertyDescriptor(Object.getPrototypeOf(field), "value")!.set!.call(field, text);
    field.dispatchEvent(new Event("input", { bubbles: true }));
  });
}

const instructions = 'textarea[aria-label="Custom instructions"]';

it("keeps the live settings modal, discards cancelled edits and resets to the named profile", async () => {
  await act(async () => root.render(<Fixture inlineProfile={{ instructions: { type: "text", text: "Draft" } }} />));
  const text = () => document.querySelector<HTMLTextAreaElement>(instructions)?.value;
  expect(document.querySelector('[role="dialog"]')?.textContent).toContain("Session settings");
  expect(text()).toBe("Draft");
  await edit(instructions, "Unsaved");
  await click("Cancel");
  expect(onApply).not.toHaveBeenCalled();
  await click("Open settings");
  expect(text()).toBe("Draft");
  await click("Reset to profile");
  expect(text()).toBe(profile.instructions.text);
  await click("Apply setup");
  expect(onApply).toHaveBeenCalledWith(null);
  expect(mocks.api).not.toHaveBeenCalled();
});

it("validates retention and applies a complete inline draft without changing the underlying profile", async () => {
  await act(async () => root.render(<Fixture />));
  await edit(instructions, "Review the open pull request.");
  await click("Session metadata");
  await edit('[aria-label="Metadata value 1"]', "release");
  await click("Automatic deletion");
  const retention = 'input[placeholder="Keep until manually deleted"]';
  await edit(retention, "-1");
  expect(button("Apply setup").disabled).toBe(true);
  await edit(retention, "2");
  await click("Apply setup");
  const value = onApply.mock.calls[0]![0];
  expect(profileForCreate("dev", value, profile)).toEqual({
    kind: "inline",
    profile: {
      instructions: { type: "text", text: "Review the open pull request." },
      metadata: { team: "release" },
      retention: { deleteAfterCloseMs: 172_800_000 },
      config: profile.config,
    },
  });
  expect(profile.metadata.team).toBe("infra");
  expect(mocks.api).not.toHaveBeenCalled();
});

it("blocks invalid resource attachments and recovers on reset", async () => {
  const config = { features: { environments: { environments: [{ environmentId: "env" }, { environmentId: "env" }] } } };
  await act(async () => root.render(<Fixture inlineProfile={{ config }} />));
  expect(button("Apply setup").disabled).toBe(true);
  await click("Reset to profile");
  expect(button("Apply setup").disabled).toBe(false);
});

it("keeps setup read-only and hides retention without permission", async () => {
  mocks.configure = false;
  mocks.retention = false;
  await act(async () => root.render(<Fixture />));
  expect(document.querySelector<HTMLTextAreaElement>(instructions)?.readOnly).toBe(true);
  expect(button("Automatic deletion")).toBeUndefined();
  expect(button("Apply setup")).toBeUndefined();
});

const agent = { type: "external", environmentId: "lab", agentId: "dev", cwd: "/work" } as const;
async function openAgent(status: string) {
  mocks.api.mockImplementation(async (_method: string, path: string) => {
    if (path.endsWith("/agents")) return { agents: [{ agentId: "dev", displayName: "Dev", driver: "acp" }] };
    return { environments: [{ environmentId: "lab", source: { type: "provisioned" }, status }], nextAfter: null };
  });
  await act(async () => root.render(<Fixture agent={agent} />));
  await settleQueries(client);
}

it("does not wake a sleeping environment restored from a draft", async () => {
  await openAgent("suspended");
  expect(mocks.api.mock.calls.some(([, path]) => path.endsWith("/agents"))).toBe(false);
  expect(button("Apply setup").disabled).toBe(true);
});

it("edits the working directory without launching the agent", async () => {
  await openAgent("ready");
  expect(document.querySelector<HTMLInputElement>("#agent-cwd")?.value).toBe("/work");
  await edit("#agent-cwd", "/workspace");
  await click("Apply setup");
  expect(onApplyAgent).toHaveBeenCalledWith({ ...agent, cwd: "/workspace" });
  expect(mocks.api.mock.calls.every(([method]) => method === "GET")).toBe(true);
});
