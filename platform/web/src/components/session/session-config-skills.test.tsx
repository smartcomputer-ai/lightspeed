// @vitest-environment jsdom
import { act, useState } from "react";
import { createRoot } from "react-dom/client";
import { afterEach, expect, it } from "vitest";
import { SessionConfigEditor, type EnvironmentOption, type McpServerOption, type ModelOption, type SessionConfig, type WorkspaceOption } from "./session-config-editor";

Object.assign(globalThis, { IS_REACT_ACT_ENVIRONMENT: true });
Object.assign(window, { PointerEvent: MouseEvent });
let root: ReturnType<typeof createRoot>;
let container: HTMLDivElement;
let current: SessionConfig | undefined;
let error: string | null;
afterEach(async () => {
  await act(async () => root?.unmount());
  container?.remove();
});
async function setup(value: SessionConfig, options: { environments?: EnvironmentOption[]; workspaces?: WorkspaceOption[]; mcpServers?: McpServerOption[]; models?: ModelOption[]; allowInherit?: boolean } = {}) {
  container = document.createElement("div");
  document.body.append(container);
  root = createRoot(container);
  function Harness() {
    const [config, setConfig] = useState<SessionConfig | undefined>(value);
    current = config;
    return <SessionConfigEditor {...options} value={config} onChange={setConfig} onValidityChange={(value) => { error = value; }} />;
  }
  await act(async () => root.render(<Harness />));
  for (const button of container.querySelectorAll<HTMLButtonElement>("button[aria-expanded]")) {
    if (["Environments", "Virtual File System", "Sub-agents", "Web", "MCP Servers"].some((title) => button.textContent?.includes(title))) {
      await act(async () => button.click());
    }
  }
}
async function toggle(name: string) {
  const button = container.querySelector<HTMLButtonElement>(`[role="switch"][aria-label="${name}"]`);
  expect(button).not.toBeNull();
  await act(async () => button!.click());
}
async function openOptions(selectedLabel: string) {
  const trigger = Array.from(container.querySelectorAll<HTMLElement>('[data-slot="select-trigger"]'))
    .find((button) => button.querySelector('[data-slot="select-value"]')?.textContent === selectedLabel);
  expect(trigger).toBeDefined();
  await act(async () => trigger!.click());
  return Array.from(document.querySelectorAll<HTMLElement>('[data-slot="select-content"]:not([data-closed]) [role="option"]'));
}
async function expand(name: string) {
  const button = container.querySelector<HTMLButtonElement>(`button[aria-label="Configure ${name}"]`);
  expect(button).not.toBeNull();
  expect(button!.getAttribute("aria-expanded")).toBe("false");
  await act(async () => button!.click());
  expect(button!.getAttribute("aria-expanded")).toBe("true");
}
async function input(label: string, value: string) {
  const fieldLabel = Array.from(container.querySelectorAll("label")).find((item) => item.textContent === label);
  const field = (container.querySelector(`[aria-label="${label}"]`) ?? (fieldLabel && document.getElementById(fieldLabel.htmlFor))) as HTMLInputElement;
  expect(field).not.toBeNull();
  await act(async () => {
    Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, "value")!.set!.call(field, value);
    field.dispatchEvent(new Event("input", { bubbles: true }));
  });
}
it("requires explicit MCP attachments and removal before disabling the feature", async () => {
  await setup({}, { mcpServers: [{ serverId: "catalog", status: "active" }] });
  await toggle("Enable MCP Servers");
  expect(current).toHaveProperty("features.mcp.servers", []);
  expect(container.textContent).toContain("No server attachments.");
  expect(error).toBeNull();
  const featureSwitch = container.querySelector<HTMLButtonElement>('[role="switch"][aria-label="Enable MCP Servers"]')!;
  expect(featureSwitch.getAttribute("aria-disabled")).not.toBe("true");
  const add = Array.from(container.querySelectorAll<HTMLButtonElement>("button"))
    .find((button) => button.textContent?.trim() === "Add server")!;
  await act(async () => add.click());
  expect(current).toHaveProperty("features.mcp.servers", [{ serverId: "catalog" }]);
  expect(featureSwitch.getAttribute("aria-disabled")).toBe("true");
  expect(container.textContent).toContain("Remove the server attachments before disabling this feature.");
  await toggle("Enable MCP Servers");
  expect(current).toHaveProperty("features.mcp.servers", [{ serverId: "catalog" }]);
  const remove = container.querySelector<HTMLButtonElement>('[aria-label="Remove MCP server"]')!;
  await act(async () => remove.click());
  expect(current).toHaveProperty("features.mcp.servers", []);
  expect(error).toBeNull();
  expect(featureSwitch.getAttribute("aria-disabled")).not.toBe("true");
  await toggle("Enable MCP Servers");
  expect(current ?? {}).not.toHaveProperty("features.mcp");
  expect(error).toBeNull();
});

it("offers unused MCP servers and releases a replaced selection", async () => {
  await setup({}, { mcpServers: [
    { serverId: "offline", status: "disabled" },
    { serverId: "first", status: "active" },
    { serverId: "second", status: "active" },
  ] });
  await toggle("Enable MCP Servers");
  const add = Array.from(container.querySelectorAll<HTMLButtonElement>("button"))
    .find((button) => button.textContent === "Add server")!;
  await act(async () => add.click());
  await act(async () => add.click());
  expect(current).toHaveProperty("features.mcp.servers", [{ serverId: "first" }, { serverId: "second" }]);
  expect(add.disabled).toBe(true);
  const remove = container.querySelectorAll<HTMLButtonElement>('[aria-label="Remove MCP server"]');
  await act(async () => remove[1]!.click());
  const firstOptions = await openOptions("first");
  expect(firstOptions.map((option) => option.textContent)).toEqual(["offline — disabled", "first", "second"]);
  await act(async () => firstOptions[2]!.click());
  await act(async () => add.click());
  expect(current).toHaveProperty("features.mcp.servers", [{ serverId: "second" }, { serverId: "first" }]);
  expect(add.disabled).toBe(true);
  const options = await openOptions("second");
  expect(options.map((option) => option.textContent)).toEqual(["offline — disabled", "second"]);
  expect(error).toBeNull();
});

it("keeps a missing MCP server visible only in its saved row", async () => {
  await setup({ features: { mcp: { servers: [{ serverId: "missing" }, { serverId: "known" }] } } }, {
    mcpServers: [{ serverId: "known", status: "active" }],
  });
  expect(container.textContent).toContain("missing");
  expect((await openOptions("known")).map((option) => option.textContent)).toEqual(["known"]);
});

it("shares the environment working directory while source overrides remain independent", async () => {
  await setup({ features: { environments: { environments: [{ environmentId: "runner", access: "jobs" }] }, vfs: { workspaces: [] } } });
  await expand("Environment working directory");
  await input("Environment working directory", "relative");
  expect(error).toContain("absolute");
  await input("Environment working directory", "/project");
  await toggle("Environment skill discovery");
  await toggle("Environment prompt loading");
  expect(error).toBeNull();
  await expand("Environment skill discovery");
  await expand("Environment prompt loading");
  await input("Environment skill roots", "./skills, /team/skills");
  await input("Environment prompt roots", "./prompts");
  expect(current).toMatchObject({ features: { environments: { environments: [{ environmentId: "runner", access: "jobs", workingDirectory: "/project" }], skills: { roots: ["./skills", "/team/skills"] }, prompts: { roots: ["./prompts"] } } } });
  await input("Environment skill roots", "");
  expect(current).toHaveProperty("features.environments.skills", {});
  await toggle("Environment skill discovery");
  expect(current).not.toHaveProperty("features.environments.skills");
  expect(current).toHaveProperty("features.environments.prompts.roots", ["./prompts"]);
  expect(current).toHaveProperty("features.environments.environments.0.workingDirectory", "/project");
});
it("keeps a saved environment working directory collapsed and preserves it when toggled", async () => {
  await setup({ features: { environments: { environments: [
    { environmentId: "runner", access: "exec", workingDirectory: "/project" },
  ] } } });
  expect(container.querySelector('[aria-label="Environment working directory"]')).toBeNull();
  expect(container.textContent).toContain("/project");
  const before = structuredClone(current);
  await expand("Environment working directory");
  expect(current).toEqual(before);
  await input("Environment working directory", "/work");
  const collapse = container.querySelector<HTMLButtonElement>('[aria-label="Configure Environment working directory"]')!;
  await act(async () => collapse.click());
  expect(container.querySelector('[aria-label="Environment working directory"]')).toBeNull();
  expect(current).toHaveProperty("features.environments.environments.0.workingDirectory", "/work");
  await expand("Environment working directory");
  await input("Environment working directory", "");
  expect(current).not.toHaveProperty("features.environments.environments.0.workingDirectory");
  expect(error).toBeNull();
});

it("adds environments with jobs access, defaults the first, and enables selection on the second", async () => {
  await setup({ features: { environments: {} } }, {
    environments: ["first", "second", "third"].map((environmentId) => ({ environmentId, status: "ready" })),
  });
  const add = Array.from(container.querySelectorAll<HTMLButtonElement>("button"))
    .find((button) => button.textContent === "Add environment")!;
  await act(async () => add.click());
  expect(current).toHaveProperty("features.environments.environments", [
    { environmentId: "first", access: "jobs", default: true },
  ]);
  expect(current).not.toHaveProperty("features.environments.selection");
  await act(async () => add.click());
  expect(current).toHaveProperty("features.environments.selection", true);
  await act(async () => add.click());
  expect(current).toHaveProperty("features.environments", {
    environments: [
      { environmentId: "first", access: "jobs", default: true },
      { environmentId: "second", access: "jobs" },
      { environmentId: "third", access: "jobs" },
    ],
    selection: true,
  });
  expect(add.disabled).toBe(true);
  const label = Array.from(container.querySelectorAll("label"))
    .find((label) => label.textContent === "Environment selection tools")!;
  await act(async () => document.getElementById(label.htmlFor)!.click());
  const nextDefault = container.querySelector<HTMLButtonElement>('[aria-label="Default environment 2"]')!;
  await act(async () => nextDefault.click());
  expect(current).not.toHaveProperty("features.environments.selection");
  expect(current).toHaveProperty("features.environments.environments.1.default", true);
  expect(error).toBeNull();
});

it("offers parent environment inheritance once after the named environments are exhausted", async () => {
  await setup({ features: { environments: {} } }, {
    allowInherit: true,
    environments: [{ environmentId: "gone", status: "closed" }, { environmentId: "runner", status: "ready" }],
  });
  const add = Array.from(container.querySelectorAll<HTMLButtonElement>("button"))
    .find((button) => button.textContent === "Add environment")!;
  await act(async () => add.click());
  await act(async () => add.click());
  expect(current).toHaveProperty("features.environments.environments", [
    { environmentId: "runner", access: "jobs", default: true }, { inherit: true, access: "jobs" },
  ]);
  expect(add.disabled).toBe(true);
  expect((await openOptions("runner")).map((option) => option.textContent)).toEqual(["runner"]);
  expect(error).toBeNull();
});

it("adds distinct workspaces without changing an existing snapshot attachment", async () => {
  const snapshot = { path: "/archive", access: "read", snapshotRef: `sha256:${"a".repeat(64)}` };
  await setup({ features: { vfs: { workspaces: [snapshot] } } }, {
    workspaces: [{ workspaceId: "files" }, { workspaceId: "notes" }],
  });
  const add = Array.from(container.querySelectorAll<HTMLButtonElement>("button"))
    .find((button) => button.textContent === "Add workspace")!;
  await act(async () => add.click());
  await act(async () => add.click());
  expect(current).toHaveProperty("features.vfs.workspaces", [
    snapshot,
    { workspaceId: "files", path: "/workspace", access: "edit" },
    { workspaceId: "notes", path: "/workspace-2", access: "edit" },
  ]);
  expect(container.textContent).not.toContain("Target type");
  expect(add.disabled).toBe(true);
  const options = await openOptions("notes");
  expect(options.map((option) => option.textContent)).toEqual(["notes"]);
  await act(async () => options[0]!.click());
  const remove = container.querySelectorAll<HTMLButtonElement>('[aria-label="Remove workspace attachment"]');
  await act(async () => remove[1]!.click());
  expect(add.disabled).toBe(false);
  expect((await openOptions("notes")).map((option) => option.textContent)).toEqual(["files", "notes"]);
  expect(error).toBeNull();
});
it.each([
  ["skills", "VFS skill discovery", "VFS skill roots"],
  ["prompts", "VFS prompt loading", "VFS prompt roots"],
])("enables %s defaults, validates overrides, and restores defaults when cleared", async (key, switchName, label) => {
  await setup({ features: { environments: { skills: {} }, vfs: {
    workspaces: [{ path: "/workspace", access: "read", workspaceId: "workspace_1"  }],
  } } });
  await toggle(switchName);
  expect(error).toBeNull();
  expect(current).toHaveProperty(`features.vfs.${key}`, {});
  await expand(switchName);
  await input(label, "/outside/custom");
  expect(error).toContain("inside workspace attachments");
  await input(label, "/workspace/custom");
  expect(error).toBeNull();
  expect(current).toHaveProperty(`features.vfs.${key}.roots`, ["/workspace/custom"]);
  await input(label, "");
  expect(error).toBeNull();
  expect(current).toHaveProperty(`features.vfs.${key}`, {});
  expect(container.querySelector(`[aria-label="${switchName}"]`)?.getAttribute("aria-checked")).toBe("true");
  await toggle(switchName);
  expect(error).toBeNull();
  expect(current).not.toHaveProperty(`features.vfs.${key}`);
  expect(current).toHaveProperty("features.environments.skills", {});
});

it("uses explicit VFS directory settings without inferring /workspace", async () => {
  await setup({features:{vfs:{workspaces:[{path:"/workspace",access:"read",workspaceId:"workspace_1"}]}}});
  expect(current).not.toHaveProperty("features.vfs.workingDirectory");
  await input("VFS working directory", "/outside");
  expect(error).toContain("workspace attachment");
  await input("VFS working directory", "/workspace");
  expect(error).toBeNull();
  await input("VFS working directory", "");
  expect(current).not.toHaveProperty("features.vfs.workingDirectory");
});

it.each([
  ["vfs", "skills", "VFS skill discovery"],
  ["vfs", "prompts", "VFS prompt loading"],
  ["environments", "skills", "Environment skill discovery"],
  ["environments", "prompts", "Environment prompt loading"],
])("keeps %s %s defaults compact and exposes root overrides on demand", async (domain, key, name) => {
  await setup({ features: { [domain]: { [key]: {} } } });
  expect(container.querySelector('input[placeholder="Default directories"]')).toBeNull();
  const before = JSON.stringify(current);
  await expand(name);
  expect(container.querySelector('input[placeholder="Default directories"]')).not.toBeNull();
  expect(JSON.stringify(current)).toBe(before);
  await toggle(name);
  expect(container.querySelector('input[placeholder="Default directories"]')).toBeNull();
  await toggle(name);
  expect(container.querySelector('input[placeholder="Default directories"]')).toBeNull();
  expect(current).toHaveProperty(`features.${domain}.${key}`, {});
});
it("summarizes existing overrides while collapsed and preserves them on expansion", async () => {
  await setup({ features: { environments: { skills: { roots: ["./skills", "/team"] } } } });
  expect(container.textContent).toContain("2 custom roots");
  expect(container.querySelector('input[placeholder="Default directories"]')).toBeNull();
  await expand("Environment skill discovery");
  expect((container.querySelector('input[placeholder="Default directories"]') as HTMLInputElement).value).toBe("./skills, /team");
  await input("Environment skill roots", "");
  expect(container.textContent).not.toContain("custom roots");
  expect(current).toHaveProperty("features.environments.skills", {});
});

it("allows delegation to environment agents without selecting a Lightspeed profile", async () => {
  await setup({ features: { environments: { environments: [{ environmentId: "dev", access: "exec" }] } } });
  await toggle("Enable Sub-agents");
  const label = [...container.querySelectorAll("label")].find((item) => item.textContent === "Allow agents from attached environments")!;
  expect(label.control).toHaveProperty("checked", false);
  expect(error).toBeNull();
  await act(async () => label.click());
  expect(current).toHaveProperty("features.subagents", { agents: [], allowEnvironmentAgents: true });
  expect(error).toBeNull();
  await act(async () => label.click());
  expect(current).toHaveProperty("features.subagents", { agents: [] });
  expect(error).toBeNull();
});

it("bounds the output budget to the selected model's capacity", async () => {
  const model = { providerId: "openai", apiKind: "openai:responses", model: "gpt-6-sol" };
  await setup({ model }, { models: [{ ...model, displayName: "Test model", capabilities: { maxOutputTokens: 128_000 } }] });
  await act(async () => container.querySelector<HTMLButtonElement>('[aria-label="Customize model run controls"]')!.click());
  await input("Max output tokens", "200000");
  expect(current).toHaveProperty("generation.maxOutputTokens", 128_000);
  await input("Max output tokens", "");
  expect(current).toEqual({ model });
});

it("keeps explicit zero, omitted run controls and invalid input capacity distinct", async () => {
  await setup({});
  await act(async () => container.querySelector<HTMLButtonElement>('[aria-label="Customize model run controls"]')!.click());
  await input("Max turns", "50");
  await input("Max output tokens", "0");
  expect(current).toEqual({ limits: { maxTurns: 50 }, generation: { maxOutputTokens: 0 } });
  await input("Input limit tokens", "0");
  expect(error).toContain("positive integer");
  await input("Input limit tokens", "");
  expect(error).toBeNull();
  await input("Max turns", "");
  await input("Max output tokens", "");
  expect(current).toBeUndefined();
});

it("hides sub-agent limits by default and preserves overrides while collapsed", async () => {
  await setup({ features: { subagents: { agents: ["reviewer"], maxDepth: 3, maxConcurrent: 24 } } });
  expect(container.textContent).toContain("Lightspeed profiles");
  expect(container.textContent).toContain("2 custom limits");
  const limits = () => [...container.querySelectorAll("label")].filter((label) =>
    ["Max depth", "Max concurrent", "Run timeout (ms)"].includes(label.textContent ?? "") && label.control);
  expect(limits()).toHaveLength(0);
  const button = container.querySelector<HTMLButtonElement>('[aria-label="Customize sub-agent limits"]')!;
  const before = JSON.stringify(current);
  await act(async () => button.click());
  expect(button.getAttribute("aria-expanded")).toBe("true");
  expect(limits()).toHaveLength(3);
  expect(JSON.stringify(current)).toBe(before);
  await input("Max depth", "4");
  expect(current).toHaveProperty("features.subagents.maxDepth", 4);
  await input("Max concurrent", "");
  expect(current).not.toHaveProperty("features.subagents.maxConcurrent");
  await act(async () => button.click());
  expect(limits()).toHaveLength(0);
  expect(current).toHaveProperty("features.subagents.maxDepth", 4);
  expect(container.textContent).toContain("1 custom limit");
});

it("hides search domain filters by default and preserves them while collapsed", async () => {
  await setup({ features: { web: { fetch: {}, search: { allowedDomains: ["example.com"] } } } });
  expect(container.textContent).toContain("Search the web");
  expect(container.textContent).toContain("1 allowed");
  expect(container.querySelector('input[placeholder="All domains"]')).toBeNull();
  const button = container.querySelector<HTMLButtonElement>('[aria-label="Customize search domains"]')!;
  const before = JSON.stringify(current);
  await act(async () => button.click());
  expect(button.getAttribute("aria-expanded")).toBe("true");
  expect(JSON.stringify(current)).toBe(before);
  await input("Allowed domains", "example.com, docs.example.com");
  expect(current).toHaveProperty("features.web.search.allowedDomains", ["example.com", "docs.example.com"]);
  await act(async () => button.click());
  expect(container.querySelector('input[placeholder="All domains"]')).toBeNull();
  expect(container.textContent).toContain("2 allowed");
});
it("preserves exclusive domain filter behavior when customized", async () => {
  await setup({ model: { apiKind: "anthropic:messages", providerId: "anthropic", model: "test" }, features: { web: { search: { allowedDomains: ["example.com"] } } } });
  const button = container.querySelector<HTMLButtonElement>('[aria-label="Customize search domains"]')!;
  await act(async () => button.click());
  await input("Blocked domains", "blocked.example.com");
  expect(current).toHaveProperty("features.web.search.blockedDomains", ["blocked.example.com"]);
  expect(current).not.toHaveProperty("features.web.search.allowedDomains");
  await input("Blocked domains", "");
  expect(current).toHaveProperty("features.web.search", {});
});

it("selects a single default without changing access or source grants", async () => {
  await setup({ features: { environments: { environments: [
    { environmentId: "logs", access: "read", default: true },
    { environmentId: "runner", access: "jobs" },
  ], skills: {}, prompts: {} } } });
  const checkbox = container.querySelector<HTMLButtonElement>('[role="checkbox"][aria-label="Default environment 2"]');
  expect(checkbox).not.toBeNull();
  await act(async () => checkbox!.click());
  expect(current).toHaveProperty("features.environments.environments", [
    { environmentId: "logs", access: "read" },
    { environmentId: "runner", access: "jobs", default: true },
  ]);
  expect(current).toHaveProperty("features.environments.skills", {});
  expect(current).toHaveProperty("features.environments.prompts", {});
  expect(error).toBeNull();
});

it("moves a deleted default to the next environment, falling back to the previous row", async () => {
  await setup({ features: { environments: { environments: [
    { environmentId: "logs", access: "read" },
    { environmentId: "runner", access: "jobs", default: true },
    { environmentId: "build", access: "exec", workingDirectory: "/project" },
  ], selection: true, skills: {}, prompts: {} } } });
  const remove = async (index: number) => {
    const buttons = container.querySelectorAll<HTMLButtonElement>('[aria-label="Remove environment attachment"]');
    await act(async () => buttons[index]!.click());
  };
  await remove(1);
  expect(current).toHaveProperty("features.environments.environments", [
    { environmentId: "logs", access: "read" },
    { environmentId: "build", access: "exec", workingDirectory: "/project", default: true },
  ]);
  await remove(1);
  expect(current).toHaveProperty("features.environments.environments", [
    { environmentId: "logs", access: "read", default: true },
  ]);
  await remove(0);
  expect(current).toHaveProperty("features.environments", {
    environments: [], selection: true, skills: {}, prompts: {},
  });
  expect(error).toBeNull();
});

it.each([false, true])("preserves the default choice when removing another environment (default=%s)", async (hasDefault) => {
  const remaining = { environmentId: "runner", access: "jobs", ...(hasDefault ? { default: true } : {}) };
  await setup({ features: { environments: { environments: [
    { environmentId: "logs", access: "read" }, remaining,
  ] } } });
  const remove = container.querySelector<HTMLButtonElement>('[aria-label="Remove environment attachment"]')!;
  await act(async () => remove.click());
  expect(current).toHaveProperty("features.environments.environments", [remaining]);
  expect(error).toBeNull();
});

const switchState = (name: string) =>
  container.querySelector(`[role="switch"][aria-label="${name}"]`)?.getAttribute("aria-checked");

it("enables environments with an empty attachment list, sourcing nothing, and places selection after discovery", async () => {
  await setup({});
  await toggle("Enable Environments");
  expect(current).toEqual({ features: { environments: { environments: [] } } });
  expect(switchState("Environment prompt loading")).toBe("false");
  expect(switchState("Environment skill discovery")).toBe("false");
  const text = container.textContent!;
  expect(text.indexOf("Environment selection tools")).toBeGreaterThan(text.indexOf("Skill discovery"));
  expect(container.textContent).toContain("No environments attached.");
  await toggle("Enable Environments");
  expect(current ?? {}).not.toHaveProperty("features.environments");
});

it("enables VFS with an empty attachment list, sourcing nothing", async () => {
  await setup({});
  await toggle("Enable Virtual File System: Files, Instructions, Skills");
  expect(current).toEqual({ features: { vfs: { workspaces: [] } } });
  expect(switchState("VFS prompt loading")).toBe("false");
  expect(switchState("VFS skill discovery")).toBe("false");
  await toggle("Enable Virtual File System: Files, Instructions, Skills");
  expect(current ?? {}).not.toHaveProperty("features.vfs");
});

it.each([
  ["Enable Virtual File System: Files, Instructions, Skills", "vfs", "VFS"],
  ["Enable Environments", "environments", "Environment"],
])("sources prompts and skills only once each is switched on (%s)", async (featureSwitch, feature, domain) => {
  await setup({});
  await toggle(featureSwitch);
  await toggle(`${domain} prompt loading`);
  expect(current).toHaveProperty(`features.${feature}.prompts`, {});
  expect(current).not.toHaveProperty(`features.${feature}.skills`);
  await toggle(`${domain} skill discovery`);
  expect(current).toHaveProperty(`features.${feature}.skills`, {});
  expect(switchState(`${domain} prompt loading`)).toBe("true");
  expect(switchState(`${domain} skill discovery`)).toBe("true");
  expect(error).toBeNull();
});

it("enables Web with search and page fetching", async () => {
  await setup({});
  await toggle("Enable Web");
  expect(current).toEqual({ features: { web: { search: {}, fetch: {} } } });
  await toggle("Enable Web");
  expect(current ?? {}).not.toHaveProperty("features.web");
});
