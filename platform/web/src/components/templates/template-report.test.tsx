// @vitest-environment jsdom
import { act } from "react";
import { createRoot, type Root } from "react-dom/client";
import { afterEach, beforeEach, expect, it, vi } from "vitest";
import type { TemplateApplyReport, TemplatePlan } from "@lightspeed-ai/platform-shared";
import { TemplateApplyReportView, TemplatePlanView } from "./template-report";

let root: Root;
let container: HTMLDivElement;
beforeEach(() => {
  vi.stubGlobal("IS_REACT_ACT_ENVIRONMENT", true);
  container = document.createElement("div");
  document.body.append(container);
  root = createRoot(container);
});
afterEach(async () => {
  await act(async () => root.unmount());
  container.remove();
  vi.unstubAllGlobals();
});

const report = (fields: Partial<TemplateApplyReport>): TemplateApplyReport => ({
  hash: "h", startedAt: "2026-12-09T22:00:00.000Z", finishedAt: "2026-12-09T22:00:01.000Z", entries: [], ...fields,
});
async function show(value: TemplateApplyReport) {
  await act(async () => root.render(<TemplateApplyReportView report={value} />));
  return container.textContent ?? "";
}

it("says a finished apply applied the template", async () => {
  const text = await show(report({ entries: [{ kind: "mcpServer", resourceId: "docs", outcome: "created" }] }));
  expect(text).toMatch(/^Applied /);
  expect(text).toContain("MCP server docs");
});

it("calls an apply the runtime stopped a last attempt, not an apply", async () => {
  const text = await show(report({ error: "The runtime could not be reached: fetch failed" }));
  expect(text).not.toMatch(/Applied/);
  expect(text).toMatch(/^Last attempt /);
  expect(text).toContain("The runtime could not be reached");
  expect(text).toContain("No entries were written.");
});

it("lists what a stopped apply wrote before it stopped", async () => {
  const text = await show(report({ error: "Stopped at the time limit; the rest is applied in the background.", entries: [{ kind: "profile", resourceId: "analyst", outcome: "updated" }] }));
  expect(text).toMatch(/^Last attempt /);
  expect(text).toContain("Profile analyst");
  expect(text).not.toContain("No entries");
});

it("names workspaces, removals, releases and copies left alone", async () => {
  const text = await show(report({ entries: [
    { kind: "workspace", resourceId: "team-docs", outcome: "created" },
    { kind: "workspace", resourceId: "skills", outcome: "removed" },
    { kind: "workspace", resourceId: "notes", outcome: "released" },
    { kind: "profile", resourceId: "analyst", outcome: "present" },
    { kind: "vault", resourceId: "analyst-keys", outcome: "skipped", message: "not offered to this universe by the vault's rules" },
  ] }));
  expect([...container.querySelectorAll('[aria-label="Entries"] > li')].map((item) => item.textContent)).toEqual([
    "Workspace team-docsCreated",
    "Workspace skillsRemoved",
    "Workspace notesReleased",
    "Profile analystAlready present",
    "Shared vault analyst-keysSkippednot offered to this universe by the vault's rules",
  ]);
  expect(text).not.toContain("Held by");
});

const plan = (fields: Partial<TemplatePlan>): TemplatePlan => ({
  universeId: "u-lab", handle: "lab", organizationId: "org", templateId: "t-tools", templateHandle: "tools", link: "removed",
  entries: [], dependents: [], missingVaults: [], ...fields,
});
async function showPlan(changes: TemplatePlan[]) {
  await act(async () => root.render(<TemplatePlanView changes={changes} />));
  return container.textContent ?? "";
}

it("lists what an uninstall removes and what stops working with it", async () => {
  const text = await showPlan([plan({
    entries: [
      { kind: "profile", resourceId: "analyst", action: "remove" },
      { kind: "mcpServer", resourceId: "warehouse", action: "remove" },
      { kind: "workspace", resourceId: "team-docs", action: "remove" },
      { kind: "workspace", resourceId: "notes", action: "release" },
    ],
    dependents: [
      { kind: "profile", resourceId: "mine", dependsOn: { kind: "mcpServer", resourceId: "warehouse" } },
      { kind: "profile", resourceId: "reader", dependsOn: { kind: "workspace", resourceId: "team-docs" } },
    ],
  })]);
  expect(text).toContain("Uninstall tools in lab · 3 to remove, 1 to release");
  expect(text).toContain("Will remove: Profile analyst");
  expect(text).toContain("Will remove: Workspace team-docs");
  expect(text).toContain("Will release: Workspace notes (kept, with its files, as the universe's own)");
  expect(container.querySelector('[aria-label="Dependents"]')?.textContent).toBe("Profile mine, which uses MCP server warehouseProfile reader, which uses Workspace team-docs");
  expect(text).not.toContain("resources stay");
});

it("shows copies, attached vaults and unlinks", async () => {
  const text = await showPlan([
    plan({ link: "copied", entries: [
      { kind: "profile", resourceId: "analyst", action: "create" },
      { kind: "profile", resourceId: "mine", action: "present" },
      { kind: "vault", resourceId: "analyst-keys", action: "attach" },
      { kind: "vault", resourceId: "other-keys", action: "skip" },
    ] }),
    plan({ universeId: "u-notes", handle: "notes", link: "unlinked" }),
  ]);
  expect(text).toContain("Copy tools in lab · 1 to create, 1 to attach, 1 already present, 1 to skip");
  expect(text).toContain("Already present: Profile mine (left as it is)");
  expect(text).toContain("Will attach: Shared vault analyst-keys");
  // A plan's skip has several causes; without a reason none is guessed.
  expect(text).toContain("Will skip: Shared vault other-keys (not available to this universe)");
  expect(text).not.toContain("vault's rules");
  expect(text).toContain("Unlink tools in notes · resources stay as editable copies");
});

it("gives the plan's reason for a skipped vault when it has one", async () => {
  const entry: TemplatePlan["entries"][number] = { kind: "vault", resourceId: "typo-keys", action: "skip", message: "No shared vault has this handle or id." };
  const text = await showPlan([plan({ link: "added", entries: [entry] })]);
  expect(text).toContain("Will skip: Shared vault typo-keys (No shared vault has this handle or id.)");
});
