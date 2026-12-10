/// Templates: stored documents of universe resources (credentials without a
/// value, model defaults, MCP servers, profiles, shared vaults and
/// workspaces) that the Platform applies to the universes its rules reach. An
/// installed template manages what it wrote: those resources are read-only in
/// the universe, follow the template, and are removed when it is uninstalled.
/// A starter template is handed out as a copy instead, which is the
/// universe's own. Platform Admins see every template under Admin →
/// Templates; a universe sees the ones linked or offered to it, and which of
/// its resources a template manages.
import { useMutation, useQuery, useQueryClient, type QueryClient } from "@tanstack/react-query";
import { useMemo } from "react";
import {
  DEFAULT_UNIVERSE_ICON,
  UNIVERSE_ICON_COLORS,
  UNIVERSE_ICONS,
  type OfferedUniverseIconName,
  type UniverseIconColor,
  type TemplateEntryKind,
  type TemplateLinkView,
  type TemplatePlan,
  type TemplateResourceKind,
  type TemplateOwnedResource,
  type TemplateOwner,
  type TemplateRuleView,
  type TemplateWorkspaceContents,
  type VaultRuleScope,
} from "@lightspeed-ai/platform-shared";
import { ApiError } from "@/api";
import { platformApi } from "@/lib/platform-api";
import type { ResourceStatusInfo } from "@/lib/resource-status";

export const adminTemplatesPath = "/admin/platform/templates";
export const adminTemplatePath = (handle: string) => `${adminTemplatesPath}/${encodeURIComponent(handle)}`;

/// Every template, for Platform Admins.
export function useTemplates() {
  return useQuery({
    queryKey: ["templates"],
    queryFn: async () => (await platformApi("platform/templates/list", {})).templates,
  });
}

/// How often links are read again while one of them is pending or removing.
/// The Platform applies a pending link, and removes what an uninstalled one
/// managed, in the background, a few seconds after the change, and nothing
/// else announces it.
export const PENDING_LINK_POLL_MS = 3_000;

type LinkState = Pick<TemplateLinkView, "templateId" | "universeId" | "status">;

/// Whether the background still has work on a link: an apply, or a removal.
export function linkInProgress(link: Pick<TemplateLinkView, "status"> | null | undefined): boolean {
  return link?.status === "pending" || link?.status === "removing";
}

function pendingLinks(links: readonly LinkState[]): Set<string> {
  return new Set(links.filter(linkInProgress).map((link) => `${link.universeId}:${link.templateId}`));
}

/// Whether a link that was pending or removing before is no longer, or is
/// gone: its apply or removal has changed the universe's resources, whose
/// reads are then out of date.
function linksSettled(before: readonly LinkState[] | undefined, after: readonly LinkState[]): boolean {
  if (!before) return false;
  const still = pendingLinks(after);
  return [...pendingLinks(before)].some((key) => !still.has(key));
}

/// The reads an apply or a removal changes in a universe: its resources,
/// its workspaces and their files, and its shared vaults.
const TEMPLATE_RESOURCE_QUERIES = [
  "mcp-servers", "profiles", "profile", "secrets", "credentials", "model-defaults", "models",
  "workspaces", "workspace-tree", "workspace-file", "universe-vaults", "universe-vault-choices",
] as const;

function invalidateTemplateResources(client: QueryClient): Promise<void> {
  return Promise.all(TEMPLATE_RESOURCE_QUERIES.map((key) => client.invalidateQueries({ queryKey: [key] }))).then(() => undefined);
}

/// One template with its document and, for Platform Admins, every link.
/// Read again while a link is pending.
export function useTemplate(reference: string) {
  const client = useQueryClient();
  const queryKey = ["template", reference];
  return useQuery({
    queryKey,
    queryFn: async () => {
      const before = client.getQueryData<{ links: LinkState[] }>(queryKey)?.links;
      const result = await platformApi("platform/templates/read", { template: reference });
      if (linksSettled(before, result.links)) {
        void client.invalidateQueries({ queryKey: ["templates"] });
        void client.invalidateQueries({ queryKey: ["universe-templates"] });
        void invalidateTemplateResources(client);
      }
      return result;
    },
    refetchInterval: (query) => query.state.data?.links.some(linkInProgress) ? PENDING_LINK_POLL_MS : false,
  });
}

/// The templates linked or offered to a universe, and the resources they own
/// there. The whole result is kept, so a partial answer never fails the query.
/// Read again while a link is pending or removing; once one settles, the
/// universe's resources are read again too.
export function useUniverseTemplates(universeId: string, enabled = true) {
  const client = useQueryClient();
  const queryKey = ["universe-templates", universeId];
  const linksOf = (templates: ReadonlyArray<{ link: LinkState | null }>) => templates.flatMap((entry) => entry.link ? [entry.link] : []);
  return useQuery({
    queryKey,
    queryFn: async () => {
      const before = client.getQueryData<{ templates: Array<{ link: LinkState | null }> }>(queryKey)?.templates;
      const result = await platformApi("platform/universes/templates/read", { universe: universeId });
      if (linksSettled(before && linksOf(before), linksOf(result.templates))) void invalidateTemplateResources(client);
      return result;
    },
    enabled,
    refetchInterval: (query) => query.state.data?.templates.some((entry) => linkInProgress(entry.link)) ? PENDING_LINK_POLL_MS : false,
  });
}

/// A universe's stored document and its install, when it has one: the
/// sections `config apply` of the universe's document manages through the
/// Platform. Read again while its install is pending or removing; once it
/// settles, the universe's resources and their owners are read again too.
export function useUniverseDocument(universeId: string, enabled = true) {
  const client = useQueryClient();
  const queryKey = ["universe-document", universeId];
  return useQuery({
    queryKey,
    queryFn: async () => {
      const before = client.getQueryData<{ link: LinkState | null }>(queryKey)?.link;
      const result = await platformApi("platform/universes/document/read", { universe: universeId });
      if (linksSettled(before ? [before] : undefined, result.link ? [result.link] : [])) {
        void client.invalidateQueries({ queryKey: ["universe-templates", universeId] });
        void invalidateTemplateResources(client);
      }
      return result;
    },
    enabled,
    refetchInterval: (query) => linkInProgress(query.state.data?.link) ? PENDING_LINK_POLL_MS : false,
  });
}

/// Which template, if any, manages a resource of the universe. Resource pages
/// show managed resources read-only with it. While the read is loading or
/// failed nothing is marked and the pages offer their usual actions; the
/// Platform still refuses a write to a managed resource.
export function useTemplateOwnership(universeId: string | undefined) {
  const templates = useUniverseTemplates(universeId ?? "", Boolean(universeId));
  const resources = templates.data?.resources;
  return useMemo(() => templateOwnership(resources ?? []), [resources]);
}

/// A workspace a template or the universe document owns, with what its
/// declaration says of its contents: a `managed` workspace is read-only
/// throughout, an `open` one is written freely but is not deleted or renamed.
export type WorkspaceOwner = TemplateOwnedResource & { contents: TemplateWorkspaceContents };

/// Lookups over the resources installed templates manage.
export function templateOwnership(resources: readonly TemplateOwnedResource[]) {
  const owner = (kind: TemplateResourceKind, resourceId: string): TemplateOwnedResource | undefined =>
    resources.find((resource) => resource.kind === kind && resource.resourceId === resourceId);
  return {
    owner,
    /// The owner of a workspace and its contents; a declaration without
    /// `contents` is open.
    workspaceOwner: (workspaceId: string): WorkspaceOwner | undefined => {
      const found = owner("workspace", workspaceId);
      return found && { ...found, contents: found.contents ?? "open" };
    },
  };
}

/// The Platform's refusal of a write to a resource an installed template or
/// the universe document manages, or null for any other error. Its message
/// names the template, or the document.
export function templateLockRefusal(error: unknown): { message: string; owner: TemplateOwner; templateId: string | null; templateHandle: string | null } | null {
  if (!(error instanceof ApiError) || error.status !== 409) return null;
  const body = error.body as { code?: unknown; owner?: unknown; templateId?: unknown; templateHandle?: unknown } | null;
  if (body?.code !== "managedByTemplate") return null;
  return {
    message: error.message,
    owner: body.owner === "document" ? "document" : "template",
    templateId: typeof body.templateId === "string" ? body.templateId : null,
    templateHandle: typeof body.templateHandle === "string" ? body.templateHandle : null,
  };
}

/// How the universe document is named wherever it owns something. Its
/// install is stored as a template with an internal handle, which is never
/// shown.
export const UNIVERSE_DOCUMENT_NAME = "the universe document";

/// Whether a template handle a plan or report gives is the universe
/// document's: its internal handle, or the name the Platform shows for it.
export function isUniverseDocumentHandle(handle: string | null | undefined): boolean {
  return handle === UNIVERSE_DOCUMENT_NAME || Boolean(handle?.startsWith("universe-document:"));
}

/// Who manages a resource, as a sentence names it: "template Starter kit",
/// or "the universe document".
export function ownerName(owner: Pick<TemplateOwnedResource, "owner" | "templateHandle" | "templateDisplayName">): string {
  return owner.owner === "document" ? UNIVERSE_DOCUMENT_NAME : `template ${templateName(owner)}`;
}

/// Where a managed resource is changed: "the template" or "the document".
export function ownerSource(owner: Pick<TemplateOwnedResource, "owner">): string {
  return owner.owner === "document" ? "the document" : "the template";
}

/// How an owned workspace is marked: "Managed by template Skills kit" for
/// a managed one, whose files the owner keeps; "Created by template Notes"
/// for an open one, whose files are the universe's.
export function workspaceOwnerLabel(owner: WorkspaceOwner): string {
  return `${owner.contents === "managed" ? "Managed" : "Created"} by ${ownerName(owner)}`;
}

/// What a template change touches: the lists, one template's links, and each
/// universe's templates and the resources their applies wrote or removed.
export function invalidateTemplateReach(client: QueryClient, refetchType: "active" | "none" = "active"): Promise<void> {
  return Promise.all(
    ["templates", "template", "universe-templates", "universe-document", ...TEMPLATE_RESOURCE_QUERIES]
      .map((key) => client.invalidateQueries({ queryKey: [key], refetchType })),
  ).then(() => undefined);
}

/// Sets every link of a template to be applied again.
export function useApplyTemplate(templateId: string) {
  const client = useQueryClient();
  return useMutation({
    mutationFn: () => platformApi("platform/templates/apply", { template: templateId }),
    onSuccess: () => void invalidateTemplateReach(client),
  });
}

/// How a template is named to people: its display name, else its handle.
export function templateName(template: { displayName?: string | null; handle?: string | null; templateHandle?: string | null; templateDisplayName?: string | null }): string {
  return template.displayName?.trim() || template.templateDisplayName?.trim() || template.handle || template.templateHandle || "Template";
}

const SCOPE_LABELS: Record<Exclude<VaultRuleScope, "organization">, string> = { deployment: "All universes", personalOrganizations: "Personal" };

/// One rule in a few words, such as "research · required, takes over" or
/// "Personal · offered, starter copy".
export function templateRuleLabel(rule: Pick<TemplateRuleView, "scope" | "organizationHandle" | "organizationId" | "mode" | "takeOver"> & { starter?: boolean }): string {
  const target = rule.scope === "organization" ? rule.organizationHandle ?? rule.organizationId ?? "organization" : SCOPE_LABELS[rule.scope];
  return `${target} · ${rule.mode}${rule.takeOver ? ", takes over" : ""}${rule.starter ? ", starter copy" : ""}`;
}

const SCOPE_ORDER: Record<VaultRuleScope, number> = { deployment: 0, organization: 1, personalOrganizations: 2 };
/// A template's rules in a few words, broadest scope first.
export function templateRulesSummary(rules: readonly TemplateRuleView[]): string {
  if (rules.length === 0) return "Not installed by any rule";
  return rules.slice().sort((left, right) => SCOPE_ORDER[left.scope] - SCOPE_ORDER[right.scope]
    || (left.organizationHandle ?? left.organizationId ?? "").localeCompare(right.organizationHandle ?? right.organizationId ?? ""))
    .map(templateRuleLabel).join(", ");
}

/// A link's state as a badge: pending, applied, or incomplete when an entry
/// was skipped or failed; copied for a starter copy, and removing while an
/// uninstall removes what the template managed. An applied link whose
/// template has changed since is out of date until it is applied again.
export function templateLinkStatus(link: Pick<TemplateLinkView, "status" | "upToDate" | "report">): ResourceStatusInfo {
  if (link.status === "pending") return { label: "Pending", tone: "pending", description: link.report?.error };
  if (link.status === "removing") return { label: "Removing…", tone: "pending", description: link.report?.error ?? "Removing what the template managed" };
  if (link.status === "copied") return { label: "Copied", tone: "neutral", description: "A copy, now the universe's own" };
  if (link.status === "incomplete") return { label: "Incomplete", tone: "warning", description: "Some entries were skipped or failed" };
  if (!link.upToDate) return { label: "Out of date", tone: "warning", description: "Applied before the template last changed" };
  return { label: "Applied", tone: "positive" };
}

export const RESOURCE_KIND_LABELS: Record<TemplateEntryKind, string> = {
  credential: "Credential",
  modelDefault: "Model default",
  mcpServer: "MCP server",
  profile: "Profile",
  vault: "Shared vault",
  workspace: "Workspace",
};

/// The metadata keys that give a template its picture: `icon` names one of
/// the universe illustrations and `iconColor` one of their tints. Either
/// left out, or naming nothing known, falls back to the default
/// illustration, untinted.
export const TEMPLATE_ICON_KEY = "icon";
export const TEMPLATE_ICON_COLOR_KEY = "iconColor";

export function templateAppearance(metadata: Readonly<Record<string, string>>): { icon: OfferedUniverseIconName; iconColor: UniverseIconColor } {
  const icon = metadata[TEMPLATE_ICON_KEY];
  const iconColor = metadata[TEMPLATE_ICON_COLOR_KEY];
  return {
    icon: (UNIVERSE_ICONS as readonly string[]).includes(icon ?? "") ? icon as OfferedUniverseIconName : DEFAULT_UNIVERSE_ICON,
    iconColor: (UNIVERSE_ICON_COLORS as readonly string[]).includes(iconColor ?? "") ? iconColor as UniverseIconColor : "default",
  };
}

/// Kind names inside a sentence or a count: "1 MCP server", "2 profiles".
const RESOURCE_KIND_SINGULARS: Record<TemplateEntryKind, string> = {
  credential: "credential",
  modelDefault: "model default",
  mcpServer: "MCP server",
  profile: "profile",
  vault: "shared vault",
  workspace: "workspace",
};
const RESOURCE_KIND_PLURALS: Record<TemplateEntryKind, string> = {
  credential: "credentials",
  modelDefault: "model defaults",
  mcpServer: "MCP servers",
  profile: "profiles",
  vault: "shared vaults",
  workspace: "workspaces",
};

/// The order kinds are summed up in: what people reach for first.
const KIND_SUMMARY_ORDER: readonly TemplateEntryKind[] = ["mcpServer", "profile", "credential", "modelDefault", "workspace", "vault"];

export interface KindCount { kind: TemplateEntryKind; count: number; label: string }

/// How many entries of each kind there are, in a fixed order, each with its
/// label: "2 MCP servers", "1 profile". Kinds with none are left out.
export function kindCounts(entries: ReadonlyArray<{ kind: TemplateEntryKind }>): KindCount[] {
  return KIND_SUMMARY_ORDER.flatMap((kind) => {
    const count = entries.filter((entry) => entry.kind === kind).length;
    if (count === 0) return [];
    return [{ kind, count, label: `${count} ${(count === 1 ? RESOURCE_KIND_SINGULARS : RESOURCE_KIND_PLURALS)[kind]}` }];
  });
}

/// The entries of each kind, in the same order as `kindCounts`, for listing
/// what a template adds.
export function entriesByKind<Entry extends { kind: TemplateEntryKind }>(entries: readonly Entry[]): Array<{ kind: TemplateEntryKind; label: string; entries: Entry[] }> {
  return KIND_SUMMARY_ORDER.flatMap((kind) => {
    const ofKind = entries.filter((entry) => entry.kind === kind);
    if (ofKind.length === 0) return [];
    const label = (ofKind.length === 1 ? RESOURCE_KIND_SINGULARS : RESOURCE_KIND_PLURALS)[kind];
    return [{ kind, label: label.charAt(0).toUpperCase() + label.slice(1), entries: ofKind }];
  });
}

/// A resource's name within its kind: the id, or for a model default the slot
/// it fills, "agent runs".
export function resourceShortLabel(kind: TemplateEntryKind, resourceId: string): string {
  return kind === "modelDefault" ? MODEL_SLOT_LABELS[resourceId] ?? resourceId : resourceId;
}

const MODEL_SLOT_LABELS: Record<string, string> = { agentRun: "agent runs", speechToText: "speech-to-text" };
/// A resource as people read it: "MCP server warehouse", "Model default for
/// agent runs", "Workspace team-docs".
export function resourceLabel(kind: TemplateEntryKind, resourceId: string): string {
  if (kind === "modelDefault") return `Model default for ${MODEL_SLOT_LABELS[resourceId] ?? resourceId}`;
  return `${RESOURCE_KIND_LABELS[kind]} ${resourceId}`;
}

/// A stable key for an entry of a plan or report.
export function templateEntryKey(entry: { kind: TemplateEntryKind; resourceId: string }): string {
  return `${entry.kind}/${entry.resourceId}`;
}

/// What a plan would do to each entry. A plan is a preview, worked out
/// before anything is saved, so it speaks of what will happen; an apply's
/// report says what did.
export const PLAN_ACTION_LABELS: Record<TemplatePlan["entries"][number]["action"], string> = {
  create: "Will create",
  update: "Will replace",
  unchanged: "Unchanged",
  takeOver: "Will take over",
  attach: "Will attach",
  present: "Already present",
  skip: "Will skip",
  remove: "Will remove",
  release: "Will release",
};

/// The same actions as counts in a summary: "2 to create".
const PLAN_ACTION_COUNTS: Record<TemplatePlan["entries"][number]["action"], string> = {
  create: "to create",
  update: "to replace",
  unchanged: "unchanged",
  takeOver: "to take over",
  attach: "to attach",
  present: "already present",
  skip: "to skip",
  remove: "to remove",
  release: "to release",
};

/// What a plan would do in a few words, such as "2 to create, 1 to skip".
export function planEntriesSummary(entries: TemplatePlan["entries"]): string {
  if (entries.length === 0) return "Nothing to write";
  const counts = new Map<string, number>();
  for (const entry of entries) counts.set(entry.action, (counts.get(entry.action) ?? 0) + 1);
  return (Object.keys(PLAN_ACTION_COUNTS) as (keyof typeof PLAN_ACTION_COUNTS)[])
    .filter((action) => counts.has(action))
    .map((action) => `${counts.get(action)} ${PLAN_ACTION_COUNTS[action]}`)
    .join(", ");
}

/// A timestamp from the Platform API in the reader's locale.
export function formatTemplateTime(value: string | null | undefined): string {
  if (!value) return "Never";
  const date = new Date(value);
  return Number.isNaN(date.getTime()) ? value : new Intl.DateTimeFormat(undefined, { dateStyle: "medium", timeStyle: "short" }).format(date);
}
