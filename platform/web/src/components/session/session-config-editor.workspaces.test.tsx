// @vitest-environment jsdom
import { act } from "react";
import { createRoot, type Root } from "react-dom/client";
import { afterEach, beforeEach, expect, it, vi } from "vitest";
import type { TemplateOwnedResource } from "@lightspeed-ai/platform-shared";
import { managedWorkspaceAttachmentError, SessionConfigEditor, type WorkspaceOption } from "./session-config-editor";

const owner: TemplateOwnedResource = {
  kind: "workspace", resourceId: "team-docs", contents: "managed", owner: "template",
  templateId: "t-docs", templateHandle: "docs", templateDisplayName: "Team docs",
};
const workspaces: WorkspaceOption[] = [
  { workspaceId: "team-docs", displayName: "Team docs", managedBy: owner },
  { workspaceId: "notes", displayName: "Notes" },
];
const attach = (workspaceId: string, access: string) => ({ path: `/${workspaceId}`, workspaceId, access });
const config = (...attachments: ReturnType<typeof attach>[]) => ({ features: { vfs: { workspaces: attachments } } });

let root: Root;
let container: HTMLDivElement;
beforeEach(() => {
  vi.stubGlobal("IS_REACT_ACT_ENVIRONMENT", true);
  container = document.createElement("div");
  document.body.append(container);
  root = createRoot(container);
});
afterEach(() => {
  act(() => root.unmount());
  container.remove();
  vi.unstubAllGlobals();
});

async function render(value: unknown, onValidityChange = vi.fn()) {
  await act(async () => root.render(
    <SessionConfigEditor value={value} workspaces={workspaces} onChange={() => {}} onValidityChange={onValidityChange} />,
  ));
  const panel = [...container.querySelectorAll<HTMLButtonElement>("button[aria-expanded]")]
    .find((button) => button.textContent?.includes("Virtual File System"));
  await act(async () => panel!.click());
  return onValidityChange;
}
const accessSelects = () => [...container.querySelectorAll<HTMLButtonElement>('button[aria-label="Access"]')];

it("offers only read access for a managed workspace, and read and write for any other", async () => {
  const validity = await render(config(attach("team-docs", "read"), attach("notes", "edit")));
  const [managed, open] = accessSelects();
  expect(managed?.textContent).toContain("Read only");
  expect(managed?.hasAttribute("disabled")).toBe(true);
  expect(open?.textContent).toContain("Read and write");
  expect(open?.hasAttribute("disabled")).toBe(false);
  expect(container.textContent).toContain("Managed by template Team docs: read only.");
  expect(validity).toHaveBeenLastCalledWith(null);
});

it("refuses an edit attachment of a managed workspace", async () => {
  const validity = await render(config(attach("team-docs", "edit")));
  const message = "Workspace team-docs is managed by template Team docs and attaches read only.";
  expect(container.textContent).toContain(message);
  expect(validity).toHaveBeenLastCalledWith(message);
  expect(managedWorkspaceAttachmentError(config(attach("team-docs", "read"), attach("notes", "edit")), workspaces)).toBeNull();
  expect(managedWorkspaceAttachmentError(config(attach("team-docs", "edit")), workspaces)).toBe(message);
});
