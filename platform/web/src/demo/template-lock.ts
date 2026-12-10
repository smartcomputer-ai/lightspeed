/// The lock on what an installed template manages: the demo routes refuse to
/// change or delete a managed resource, as the Platform does where it
/// forwards runtime calls. Template applies write the store directly and
/// are not affected. Imports only the store, so every route module can use
/// it without a cycle through the apply path.
import type { Context } from "hono";
import type { TemplateResourceKind } from "@lightspeed-ai/platform-shared";
import type { DemoOwnedResource, DemoStore, UniverseState } from "./store";

/// The template that manages a resource.
export interface TemplateLockOwner { templateId: string; handle: string; displayName: string | null }

/// The template an ownership row belongs to.
export function templateLockOwner(store: DemoStore, row: DemoOwnedResource): TemplateLockOwner {
  const template = store.templates.get(row.templateId);
  return { templateId: row.templateId, handle: template?.handle ?? row.templateId, displayName: template?.content.displayName ?? null };
}

/// The template that manages a resource in the universe, or null.
export function managedBy(store: DemoStore, state: UniverseState, kind: TemplateResourceKind, resourceId: string): TemplateLockOwner | null {
  const row = state.templateResources.find((candidate) => candidate.kind === kind && candidate.resourceId === resourceId);
  return row ? templateLockOwner(store, row) : null;
}

/// The template that manages a workspace's files, or null: a managed
/// workspace is read-only. An open one is written freely.
export function managedWorkspace(store: DemoStore, state: UniverseState, workspaceId: string): TemplateLockOwner | null {
  const row = state.templateResources.find((candidate) => candidate.kind === "workspace" && candidate.resourceId === workspaceId && candidate.contents === "managed");
  return row ? templateLockOwner(store, row) : null;
}

/// The first workspace a profile configuration attaches with `edit` that a
/// template manages, with its template, or null.
export function managedEditAttachment(store: DemoStore, state: UniverseState, config: unknown): { workspaceId: string; owner: TemplateLockOwner } | null {
  const attachments = (config as { features?: { vfs?: { workspaces?: unknown } } } | null | undefined)?.features?.vfs?.workspaces;
  for (const attachment of Array.isArray(attachments) ? attachments as { access?: unknown; workspaceId?: unknown }[] : []) {
    if (attachment?.access !== "edit" || typeof attachment.workspaceId !== "string") continue;
    const owner = managedWorkspace(store, state, attachment.workspaceId);
    if (owner) return { workspaceId: attachment.workspaceId, owner };
  }
  return null;
}

const KIND_LABEL: Record<TemplateResourceKind, string> = {
  credential: "Credential", modelDefault: "Model default", mcpServer: "MCP server", profile: "Profile", workspace: "Workspace",
};

/// The refusal the Platform's web API gives: a 409 that names the template,
/// with a code the web app tells apart from a revision conflict.
export function managedRefusal(c: Context, owner: TemplateLockOwner, kind: TemplateResourceKind, resourceId: string) {
  return lockRefusal(c, owner, `${KIND_LABEL[kind]} ${resourceId} is managed by the template ${owner.handle}; change it in the template.`);
}

/// The refusal of an `edit` attachment of a managed workspace.
export function managedEditRefusal(c: Context, owner: TemplateLockOwner, workspaceId: string) {
  return lockRefusal(c, owner, `Workspace ${workspaceId} is managed by the template ${owner.handle} and is read-only; attach it with read access.`);
}

function lockRefusal(c: Context, owner: TemplateLockOwner, error: string) {
  return c.json({ error, code: "managedByTemplate", templateId: owner.templateId, templateHandle: owner.handle, owner: "template" }, 409);
}
