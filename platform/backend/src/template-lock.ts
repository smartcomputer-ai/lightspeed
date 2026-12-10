import { and, eq, inArray, sql } from "drizzle-orm";
import { schema, type Db } from "@lightspeed-ai/platform-db";
import { type TemplateOwner as OwnerKind, type TemplateResourceKind, type TemplateWorkspaceContents } from "@lightspeed-ai/platform-shared";
import { canonicalJson, credentialMatches, DOCUMENT_OWNER, editAttachments, ownerPhrase, rowContents, workspaceContents } from "./template-plan.js";

/// The lock on what installed templates manage. A resource with a row in
/// the ownership record is changed in its template, never in the universe:
/// every write a member makes through the Platform is checked here. A
/// pending claim (a row whose write is not confirmed yet) and a row of an
/// install being removed count as owned until the row is gone. A workspace
/// is owned whole: nobody deletes or renames it, and nobody moves the head
/// of, or attaches with `edit`, a managed one. The
/// Platform's own applies write with the deployment client and are not
/// checked. This module looks rows up and decides; the universe client
/// reads live state and refuses.

/// The template that manages a resource. A universe's document install is
/// named "the universe document" rather than by its internal handle.
export interface TemplateOwner {
  templateId: string;
  handle: string;
  displayName: string | null;
  owner: OwnerKind;
}

/// The owner of a workspace, and whether its contents are managed (read-only)
/// or open.
export interface WorkspaceOwner extends TemplateOwner {
  contents: TemplateWorkspaceContents;
}

/// Ownership lookups for one universe, by its Platform id.
export interface TemplateLock {
  managedBy(kind: Exclude<TemplateResourceKind, "workspace">, resourceId: string): Promise<TemplateOwner | null>;
  workspaceOwner(workspaceId: string): Promise<WorkspaceOwner | null>;
}

export function templateLock(db: Db, universeId: string): TemplateLock {
  return {
    managedBy: (kind, resourceId) => managedBy(db, universeId, kind, resourceId),
    workspaceOwner: workspaceId => workspaceOwner(db, universeId, workspaceId),
  };
}

/// The template managing a resource in the universe, or null.
export async function managedBy(db: Db, universeId: string, kind: TemplateResourceKind, resourceId: string): Promise<TemplateOwner | null> {
  const [row] = await ownedRows(db, universeId, kind, resourceId);
  return row ? (await owners(db, [row.templateId])).get(row.templateId) ?? null : null;
}

/// The template that owns a workspace in the universe, with the workspace's
/// contents as the owner's stored content declares them, or, once it no
/// longer declares the workspace (its removal is pending), as it was last
/// written; a claim not written yet counts as open. Null for a workspace no
/// template owns.
export async function workspaceOwner(db: Db, universeId: string, workspaceId: string): Promise<WorkspaceOwner | null> {
  const [row] = await ownedRows(db, universeId, "workspace", workspaceId);
  if (!row) return null;
  const owner = (await owners(db, [row.templateId])).get(row.templateId);
  if (!owner) return null;
  // Only the declaration's `contents`: a template's content holds its files.
  const t = schema.templates;
  const [template] = await db.select({
    declared: sql<{ contents: unknown } | null>`(SELECT jsonb_build_object('contents', w -> 'contents') FROM jsonb_array_elements(CASE WHEN jsonb_typeof(${t.content} -> 'workspaces') = 'array' THEN ${t.content} -> 'workspaces' ELSE '[]'::jsonb END) AS w WHERE w ->> 'workspaceId' = ${workspaceId} LIMIT 1)`,
  }).from(t).where(eq(t.id, row.templateId));
  return { ...owner, contents: (template?.declared ? workspaceContents(template.declared) : undefined) ?? rowContents(row) ?? "open" };
}

async function ownedRows(db: Db, universeId: string, kind: TemplateResourceKind, resourceId: string): Promise<Array<{ templateId: string; entryHash: string | null }>> {
  const r = schema.universeTemplateResources;
  return db.select({ templateId: r.templateId, entryHash: r.entryHash }).from(r)
    .where(and(eq(r.universeId, universeId), eq(r.kind, kind), eq(r.resourceId, resourceId)));
}

/// Templates by id. A soft-deleted template still manages what its
/// removal has not reached yet.
async function owners(db: Db, templateIds: string[]): Promise<Map<string, TemplateOwner>> {
  const t = schema.templates;
  const rows = await db.select({ templateId: t.id, handle: t.handle, displayName: t.displayName, universeId: t.universeId }).from(t).where(inArray(t.id, templateIds));
  return new Map(rows.map(({ universeId, ...row }) => [row.templateId, universeId === null
    ? { ...row, owner: "template" as const }
    : { ...row, handle: DOCUMENT_OWNER, displayName: null, owner: "document" as const }]));
}

/// What a write addresses that a template could manage, and what it may
/// still do there:
/// - `nothing`: refused outright on a managed resource, or on any owned
///   workspace (deleting it);
/// - `signIn`: an MCP server put that changes only the sign-in;
/// - `value`: a credential put that changes only the secret;
/// - `update`: a workspace update, which may not rename an owned workspace
///   and may not move a managed one's head.
export type LockTarget =
  | { kind: Exclude<TemplateResourceKind, "workspace">; resourceId: string; allows: "nothing" | "signIn" | "value" }
  | { kind: "workspace"; workspaceId: string; allows: "nothing" | "update" };

/// The lock target of a universe method, or null for a method the lock does
/// not cover: reads, creating a workspace, binding or discovering, and any
/// other kind. A write without a usable id (the runtime refuses it, or mints
/// a fresh id) is not a target either. Credential methods reach only the
/// universe's own vault through a universe, which the caller checks first.
/// A credential dry run writes nothing.
export function lockTarget(method: string, params: Record<string, unknown>): LockTarget | null {
  const resource = (kind: Exclude<TemplateResourceKind, "workspace">, resourceId: unknown, allows: "nothing" | "signIn" | "value" = "nothing"): LockTarget | null =>
    typeof resourceId === "string" && resourceId ? { kind, resourceId, allows } : null;
  const workspace = (allows: "nothing" | "update"): LockTarget | null =>
    typeof params.workspaceId === "string" && params.workspaceId ? { kind: "workspace", workspaceId: params.workspaceId, allows } : null;
  switch (method) {
    case "mcp/servers/put": return resource("mcpServer", record(params.server)?.serverId, "signIn");
    case "mcp/servers/delete": return resource("mcpServer", params.serverId);
    case "profiles/put":
    case "profiles/create": return resource("profile", record(params.profile)?.profileId);
    case "profiles/delete": return resource("profile", params.profileId);
    case "models/defaults/put": return resource("modelDefault", params.slot);
    case "credentials/create":
    case "credentials/revoke": return resource("credential", params.credentialId);
    case "credentials/put": return params.dryRun === true ? null : resource("credential", params.credentialId, "value");
    case "vfs/workspaces/update": return workspace("update");
    case "vfs/workspaces/delete": return workspace("nothing");
    default: return null;
  }
}

/// Fields of a stored MCP server that are not part of its input.
const SERVER_RECORD_FIELDS: ReadonlySet<string> = new Set(["revision", "createdAtMs", "updatedAtMs"]);
/// Fields a sign-in changes: the bound credential, and the status it resolves.
const SIGN_IN_FIELDS: ReadonlySet<string> = new Set(["credential", "status"]);

/// Auth policies a member signs in on.
const OAUTH_POLICIES: ReadonlySet<unknown> = new Set(["optionalOAuth", "requiredOAuth"]);

/// Whether an MCP server put changes nothing but what an OAuth sign-in
/// writes on the live server: every other field equal (an absent field
/// equals null); the credential kept, or bound to another one when the live
/// server has an OAuth policy; and the status kept, or moved from
/// `needsAuthConfig` to `active`. Re-enabling a server, rebinding a
/// credential on a server without an OAuth policy, or clearing one are
/// changes to the template's settings.
export function signInOnly(input: unknown, live: unknown): boolean {
  const next = record(input);
  const current = record(live);
  if (!next || !current) return false;
  const statusKept = next.status === current.status || (current.status === "needsAuthConfig" && next.status === "active");
  if (!statusKept) return false;
  const credentialKept = canonicalJson(withoutNulls(next.credential)) === canonicalJson(withoutNulls(current.credential));
  if (!credentialKept && !(OAUTH_POLICIES.has(record(current.authPolicy)?.type) && record(next.credential))) return false;
  const settings = (server: Record<string, unknown>) => Object.fromEntries(Object.entries(server)
    .filter(([field, value]) => value !== null && value !== undefined && !SIGN_IN_FIELDS.has(field) && !SERVER_RECORD_FIELDS.has(field)));
  return canonicalJson(settings(next)) === canonicalJson(settings(current));
}

/// Whether a credential put only sets the value: every setting a template
/// controls as the live credential has it, and the same provider and
/// exposure, with the runtime's defaults (`static`, `brokered`) for an
/// absent one. An expiry belongs to the secret: a put that sets a secret
/// gives the new secret's expiry, or none, whatever the live one is. A put
/// without a secret keeps the live secret, so it must keep its expiry too.
export function credentialValueOnly(params: Record<string, unknown>, live: unknown): boolean {
  const current = record(live);
  if (!current) return false;
  return credentialMatches(params, current)
    && (params.secret != null || (params.expiresAtMs ?? null) === (current.expiresAtMs ?? null))
    && (params.providerId ?? "static") === current.providerId
    && (params.exposure ?? "brokered") === current.exposure;
}

/// The workspaces a write attaches with `edit`: in a profile's
/// configuration (`profiles/put`, `profiles/create`), a session's
/// (`session/config/put`), or a new session's own or inline profile's
/// (`session/start`). A run's configuration attaches nothing.
export function editAttachmentsOf(method: string, params: Record<string, unknown>): string[] {
  switch (method) {
    case "profiles/put":
    case "profiles/create": return editAttachments(record(params.profile)?.config);
    case "session/config/put": return editAttachments(params.config);
    case "session/start": {
      const profile = record(params.profile);
      return [...new Set([...editAttachments(params.config), ...(profile?.kind === "inline" ? editAttachments(record(profile.profile)?.config) : [])])];
    }
    default: return [];
  }
}

const KIND_LABEL: Readonly<Record<TemplateResourceKind, string>> = {
  credential: "Credential", modelDefault: "Model default", mcpServer: "MCP server", profile: "Profile", workspace: "Workspace",
};

/// The refusal of a write to a managed resource: a change to it, or a head
/// move of a managed workspace.
export function lockMessage(kind: TemplateResourceKind, resourceId: string, owner: Pick<TemplateOwner, "handle" | "owner">): string {
  return `${KIND_LABEL[kind]} ${resourceId} is managed by ${ownerName(owner)}; change it in the ${owner.owner === "document" ? "document" : "template"}.`;
}

/// The refusal of deleting or renaming an owned workspace, open or managed:
/// only an uninstall, or dropping it from the universe document, ends it.
export function workspaceOwnedMessage(workspaceId: string, owner: Pick<TemplateOwner, "handle" | "owner">): string {
  return `Workspace ${workspaceId} belongs to ${ownerName(owner)}; it cannot be deleted or renamed while ${owner.owner === "document" ? "the document declares it" : "the template is installed"}.`;
}

/// The refusal of attaching a managed workspace with `edit`.
export function managedAttachmentMessage(workspaceId: string, owner: Pick<TemplateOwner, "handle" | "owner">): string {
  return `Workspace ${workspaceId} is managed by ${ownerName(owner)} and read-only; attach it with read access.`;
}

function ownerName(owner: Pick<TemplateOwner, "handle" | "owner">): string {
  return owner.owner === "document" ? DOCUMENT_OWNER : ownerPhrase(owner.handle);
}

/// An object without its null and absent fields, or null for no object.
function withoutNulls(value: unknown): Record<string, unknown> | null {
  const object = record(value);
  return object ? Object.fromEntries(Object.entries(object).filter(([, field]) => field !== null && field !== undefined)) : null;
}

function record(value: unknown): Record<string, unknown> | undefined {
  return value && typeof value === "object" && !Array.isArray(value) ? value as Record<string, unknown> : undefined;
}
