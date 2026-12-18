import { externalSessionEngineSchema, profileIdSchema } from "@lightspeed-ai/platform-shared";
import type { AttachmentKind } from "@lightspeed-ai/platform-shared";
import { z } from "zod";
import type { RunChoice } from "@/lib/composer-model";
import {
  DEFAULT_SESSION_LIST_PREFERENCES,
  parseSessionListPreferences,
  parseSessionMetadataFilter,
  type SessionListPreferences,
} from "@/lib/sessions/list-preferences";
import type { DesignOverrides } from "@/devtools/design-tokens";
import type { ExpiringEntries } from "./browser-storage";
import { defineSetting, defineSettingFamily, deviceOverride } from "./setting";

/// Every setting the web UI keeps, declared once. Code reads and writes them
/// through the settings store (`settings`, `useSetting`), never through
/// browser storage. The keys are the ones each setting had before the store,
/// so nothing stored is lost, and index.html still reads the theme before
/// first paint.
///
/// Modules imported here must not import the settings in turn: parsers that
/// live beside their feature are imported from modules without that import.

export type Theme = "light" | "dark" | "system";

/// The theme before the user picks one. index.html repeats it for first paint.
export const DEFAULT_THEME: Theme = "dark";

/// Whether to reduce motion: always, never, or as the system asks.
export type ReducedMotion = "on" | "off" | "system";

const boolean = (stored: unknown) => (typeof stored === "boolean" ? stored : undefined);
const width = (stored: unknown) =>
  typeof stored === "number" && Number.isFinite(stored) && stored > 0 ? Math.round(stored) : undefined;
const record = (value: unknown): Record<string, unknown> | undefined =>
  value && typeof value === "object" && !Array.isArray(value) ? value as Record<string, unknown> : undefined;
const strings = (value: unknown): Record<string, string> | undefined => {
  const object = record(value);
  if (!object) return undefined;
  return Object.fromEntries(Object.entries(object).filter(([, entry]) => typeof entry === "string")) as Record<string, string>;
};

/// A display preference of the signed-in user, kept with the others in one
/// object per user.
const display = (field: string, defaultValue: boolean) =>
  defineSettingFamily(`display.${field}`, (userId: string) => ({
    key: `lightspeed:user-preferences:${userId}`,
    field,
    defaultValue,
    parse: boolean,
    override: "display" as const,
  }));

/// A width dragged on one screen, which would not suit another: kept on the
/// device. Widths used to be stored with the display preferences and are
/// still read from there until they are set again.
const layoutWidth = (field: string) =>
  defineSettingFamily(`layout.${field}`, (userId: string) => ({
    persistence: "device" as const,
    key: `lightspeed:layout:${userId}`,
    field,
    legacy: { key: `lightspeed:user-preferences:${userId}`, field, format: "json" as const },
    defaultValue: null as number | null,
    parse: width,
    isEmpty: (value: number | null) => value === null,
  }));

/// A ready attachment saved beside a composer draft.
export interface StoredAttachment {
  id: string;
  name: string;
  mime: string;
  kind: AttachmentKind;
  size: number;
  blobRef: string;
}

/// A new session has no runtime identity. Keep its setup beside the device's
/// draft until the first message, never in a profile or in the session list.
const newSessionSetup = z.object({
  profileId: z.union([z.literal(""), profileIdSchema]).nullable(),
  inline: z.object({
    metadata: z.record(z.string(), z.string()).optional(),
    retention: z.object({ deleteAfterCloseMs: z.number().positive() }).nullish(),
    config: z.record(z.string(), z.unknown()).optional(),
    instructions: z.discriminatedUnion("type", [
      z.object({ type: z.literal("text"), text: z.string() }),
      z.object({ type: z.literal("textRef"), blobRef: z.string() }),
    ]).optional(),
  }).nullable(),
  external: z.boolean(),
  agent: externalSessionEngineSchema.nullable(),
});
const firstSend = z.object({ submissionId: z.uuid(), fingerprint: z.string(), error: z.string().optional() });

const EMPTY_RUN_CHOICE: RunChoice = Object.freeze({});
const EMPTY_LIST: readonly never[] = Object.freeze([]);
const EMPTY_FILTER: Record<string, string> = Object.freeze({}) as Record<string, string>;
const EMPTY_DESIGN: DesignOverrides = Object.freeze({ shared: {}, light: {}, dark: {} });

const environmentAgentInventory = z.object({
  checkedAtMs: z.number().int().min(0).max(8_640_000_000_000_000),
  agents: z.array(z.object({ agentId: z.string(), displayName: z.string(), driver: z.string() })),
  // Absent from an inventory saved before environments listed their MCP servers.
  mcpServers: z.array(z.object({ name: z.string(), displayName: z.string() })).default([]),
});

/// The id of the item open last in one of a universe's lists, which the list
/// reopens when it opens bare on a wide screen. Null: nothing remembered.
const lastOpened = (key: string) => ({
  key,
  format: "text" as const,
  defaultValue: null as string | null,
  parse: (stored: unknown) => (typeof stored === "string" && stored ? stored : undefined),
  isEmpty: (id: string | null) => !id,
});

/// A user's own default profile for new sessions; a null profileId is "no
/// profile", chosen over a universe default.
export interface PersonalProfileDefault {
  profileId: string | null;
}

/// A workspace and the file open last in it.
export interface WorkspaceFile {
  workspaceId: string;
  path: string;
}

/// How many workspaces keep the file open last in them, per universe.
export const RECENT_WORKSPACE_FILES = 20;

/// A workspace and the folders left open in its file tree.
export interface WorkspaceFolders {
  workspaceId: string;
  paths: readonly string[];
}

/// How many open folders a workspace keeps; the rest reopen closed.
export const OPEN_WORKSPACE_FOLDERS = 200;

/// Drafts and the choices kept beside them, for sessions since deleted too:
/// dropped after a month without use.
export const DRAFT_PREFIX = "lightspeed:sessions:draft:";
const MONTH_MS = 30 * 24 * 60 * 60 * 1000;
export const EXPIRING_SETTINGS: readonly ExpiringEntries[] = [
  { prefix: DRAFT_PREFIX, maxAgeMs: MONTH_MS },
  // Expire recovery copies written by older clients.
  { prefix: "lightspeed:sessions:queued-steering:", maxAgeMs: MONTH_MS },
];

/// Drafts change on every keystroke: they reach storage a moment later,
/// and at once when the page is hidden.
const DRAFT_WRITE_DELAY_MS = 250;

export const SETTINGS = {
  // Synced: follow the user once settings are saved with the account.

  /// Light, dark, or the system's.
  theme: defineSetting<Theme>("theme", {
    key: "lightspeed:theme",
    format: "text",
    defaultValue: DEFAULT_THEME,
    parse: (stored) => (stored === "light" || stored === "dark" || stored === "system" ? stored : undefined),
    override: "theme",
  }),
  /// Show the starscape behind the universe icon, in the new session view,
  /// and behind creation dialogs. The onboarding welcome always shows it.
  starscape: defineSetting<boolean>("starscape", {
    key: "lightspeed:starscape",
    format: "text",
    defaultValue: true,
    parse: (stored) => (stored === "on" ? true : stored === "off" ? false : undefined),
    serialize: (on) => (on ? "on" : "off"),
    isEmpty: (on) => on,
    override: "theme",
  }),
  /// Turn animations and transitions off. "system" follows the operating
  /// system's setting. index.html reads it before first paint.
  reducedMotion: defineSetting<ReducedMotion>("reducedMotion", {
    key: "lightspeed:reduced-motion",
    format: "text",
    defaultValue: "system",
    parse: (stored) => (stored === "on" || stored === "off" || stored === "system" ? stored : undefined),
    isEmpty: (choice) => choice === "system",
    override: "display",
  }),
  /// Show context and token usage on finished runs.
  showRunStatistics: display("showRunStatistics", false),
  /// Show what a session can reach (environment, files, MCP servers, …) in
  /// the strip under its header.
  showSessionResources: display("showSessionResources", true),
  /// Fold a finished run's tool calls, thinking, and interim notes behind one
  /// strip; applies when a session or older history loads.
  collapseCompletedRuns: display("collapseCompletedRuns", true),
  /// The main menu shows icons only.
  sidebarCollapsed: display("sidebarCollapsed", false),
  /// Meta toolbars that expand on hover (page headers) stay expanded, as
  /// tags, until unlocked.
  keepMetaExpanded: display("keepMetaExpanded", false),
  /// What the session list includes and which metadata columns it shows, per universe.
  sessionList: defineSettingFamily("sessionList", (universeId: string) => ({
    key: `lightspeed:sessions:list-preferences:${universeId}`,
    defaultValue: DEFAULT_SESSION_LIST_PREFERENCES,
    parse: parseSessionListPreferences,
  })),
  /// The session list's metadata filter, per universe; the URL can also set it.
  sessionMetadataFilter: defineSettingFamily("sessionMetadataFilter", (universeId: string) => ({
    key: `lightspeed:sessions:metadata-filter:${universeId}`,
    defaultValue: EMPTY_FILTER,
    parse: parseSessionMetadataFilter,
  })),
  /// The profile this user starts new sessions from in a universe, over the
  /// universe's default (see lib/sessions/default-profile.ts). Null follows
  /// the universe; a null profileId starts without a profile.
  defaultSessionProfile: defineSettingFamily("defaultSessionProfile", (universeId: string) => ({
    key: `lightspeed:sessions:default-profile:${universeId}`,
    defaultValue: null as PersonalProfileDefault | null,
    parse: (stored: unknown): PersonalProfileDefault | undefined => {
      const value = record(stored);
      if (!value) return undefined;
      if (value.profileId === null) return { profileId: null };
      return typeof value.profileId === "string" && value.profileId ? { profileId: value.profileId } : undefined;
    },
    isEmpty: (choice: PersonalProfileDefault | null) => choice === null,
  })),
  /// The handle of the universe opened last, for the landing redirect.
  lastUniverse: defineSetting<string | null>("lastUniverse", {
    key: "lightspeed:last-universe",
    format: "text",
    defaultValue: null,
    parse: (stored) => (typeof stored === "string" && stored ? stored : undefined),
    isEmpty: (handle) => !handle,
  }),
  /// The session opened last in a universe.
  lastSession: defineSettingFamily("lastSession", (universeId: string) =>
    lastOpened(`lightspeed:sessions:last:${universeId}`)),
  /// The bot opened last in a universe.
  lastBot: defineSettingFamily("lastBot", (universeId: string) =>
    lastOpened(`lightspeed:bots:last:${universeId}`)),
  /// The workspace opened last in a universe.
  lastWorkspace: defineSettingFamily("lastWorkspace", (universeId: string) =>
    lastOpened(`lightspeed:workspaces:last:${universeId}`)),
  /// The file open last in each of a universe's workspaces, the workspace
  /// used most recently first; only the latest few workspaces are kept.
  lastWorkspaceFiles: defineSettingFamily("lastWorkspaceFiles", (universeId: string) => ({
    key: `lightspeed:workspaces:last-files:${universeId}`,
    defaultValue: EMPTY_LIST as readonly WorkspaceFile[],
    parse: (stored: unknown): readonly WorkspaceFile[] | undefined => {
      if (!Array.isArray(stored)) return undefined;
      return stored.flatMap((value): WorkspaceFile[] => {
        const item = record(value);
        return item && typeof item.workspaceId === "string" && typeof item.path === "string" && item.path
          ? [{ workspaceId: item.workspaceId, path: item.path }]
          : [];
      }).slice(0, RECENT_WORKSPACE_FILES);
    },
    isEmpty: (files: readonly WorkspaceFile[]) => files.length === 0,
  })),
  /// The folders left open in the file tree of each of a universe's
  /// workspaces, the workspace used most recently first; only the latest
  /// few workspaces are kept.
  workspaceOpenFolders: defineSettingFamily("workspaceOpenFolders", (universeId: string) => ({
    key: `lightspeed:workspaces:open-folders:${universeId}`,
    defaultValue: EMPTY_LIST as readonly WorkspaceFolders[],
    parse: (stored: unknown): readonly WorkspaceFolders[] | undefined => {
      if (!Array.isArray(stored)) return undefined;
      return stored.flatMap((value): WorkspaceFolders[] => {
        const item = record(value);
        return item && typeof item.workspaceId === "string" && Array.isArray(item.paths)
          ? [{
            workspaceId: item.workspaceId,
            paths: item.paths.filter((path): path is string => typeof path === "string" && path !== "").slice(0, OPEN_WORKSPACE_FOLDERS),
          }]
          : [];
      }).slice(0, RECENT_WORKSPACE_FILES);
    },
    isEmpty: (folders: readonly WorkspaceFolders[]) => folders.length === 0,
  })),
  /// The welcome dialog was turned off ("Don't show anymore").
  welcomeDismissed: defineSetting<boolean>("welcomeDismissed", {
    key: "lightspeed:welcome-dismissed",
    format: "text",
    defaultValue: false,
    parse: (stored) => (stored === "true" ? true : undefined),
    serialize: (dismissed) => String(dismissed),
    isEmpty: (dismissed) => !dismissed,
  }),

  // Device: never leave this browser.

  /// The main menu's dragged width in pixels; null keeps the default.
  sidebarWidth: layoutWidth("sidebarWidth"),
  /// The dragged width of every page's list column, so it holds from page to
  /// page; null keeps the default.
  listWidth: layoutWidth("listWidth"),
  /// The last inventory of agents and MCP servers this user checked for this
  /// environment instance.
  environmentAgentInventory: defineSettingFamily("environmentAgentInventory", (userId: string, universeId: string, environmentInstance: string) => ({
    persistence: "device" as const,
    key: `lightspeed:environment-agents:${JSON.stringify([userId, universeId, environmentInstance])}`,
    defaultValue: null as z.infer<typeof environmentAgentInventory> | null,
    parse: (stored: unknown) => environmentAgentInventory.safeParse(stored).data,
  })),
  newSessionSetup: defineSettingFamily("newSessionSetup", (draftKey: string) => ({
    persistence: "device" as const,
    key: `${draftKey}:setup`,
    defaultValue: { profileId: null, inline: null, external: false, agent: null } as z.infer<typeof newSessionSetup>,
    parse: (stored: unknown) => newSessionSetup.safeParse(stored).data,
  })),
  firstSend: defineSettingFamily("firstSend", (draftKey: string) => ({
    persistence: "device" as const,
    key: `${draftKey}:first-send`,
    defaultValue: null as z.infer<typeof firstSend> | null,
    parse: (stored: unknown) => firstSend.safeParse(stored).data,
  })),
  /// A composer's unsent text, by draft key (see `sessionDraftKey` in
  /// lib/sessions/draft.ts).
  composerDraft: defineSettingFamily("composerDraft", (draftKey: string) => ({
    persistence: "device" as const,
    key: draftKey,
    format: "text" as const,
    defaultValue: "",
    parse: (stored: unknown) => (typeof stored === "string" ? stored : undefined),
    isEmpty: (text: string) => text === "",
    writeDelayMs: DRAFT_WRITE_DELAY_MS,
  })),
  /// The model and effort a composer sends with, where they differ from the session's.
  composerRunChoice: defineSettingFamily("composerRunChoice", (draftKey: string) => ({
    persistence: "device" as const,
    key: `${draftKey}:run`,
    defaultValue: EMPTY_RUN_CHOICE,
    parse: (stored: unknown): RunChoice | undefined => {
      const value = record(stored);
      if (!value) return undefined;
      return {
        ...(typeof value.model === "string" && value.model ? { model: value.model } : {}),
        ...(typeof value.reasoningEffort === "string" && value.reasoningEffort ? { reasoningEffort: value.reasoningEffort } : {}),
      };
    },
    isEmpty: (choice: RunChoice) => Object.keys(choice).length === 0,
  })),
  /// A composer's uploaded attachments, kept with its draft.
  composerAttachments: defineSettingFamily("composerAttachments", (draftKey: string) => ({
    persistence: "device" as const,
    key: `${draftKey}:attachments`,
    defaultValue: EMPTY_LIST as readonly StoredAttachment[],
    parse: (stored: unknown): readonly StoredAttachment[] | undefined => {
      if (!Array.isArray(stored)) return undefined;
      return stored.flatMap((value): StoredAttachment[] => {
        const item = record(value);
        return item && typeof item.id === "string" && typeof item.name === "string" && typeof item.mime === "string"
          && (item.kind === "image" || item.kind === "document") && typeof item.size === "number"
          && typeof item.blobRef === "string"
          ? [{ id: item.id, name: item.name, mime: item.mime, kind: item.kind, size: item.size, blobRef: item.blobRef }]
          : [];
      });
    },
    isEmpty: (items: readonly StoredAttachment[]) => items.length === 0,
  })),
  /// The mode a workspace file was last shown in (Preview, Source, …), by
  /// file: one object per workspace, a field per path. Empty: the file's
  /// provider's default mode. Kept on this device only.
  workspaceFileMode: defineSettingFamily("workspaceFileMode", (universeId: string, workspaceId: string, path: string) => ({
    persistence: "device" as const,
    key: `lightspeed:workspaces:file-modes:${universeId}:${workspaceId}`,
    field: path,
    defaultValue: "",
    parse: (stored: unknown) => (typeof stored === "string" ? stored : undefined),
    isEmpty: (mode: string) => mode === "",
  })),
  /// Design token overrides from the debug tools' design editor. Every open
  /// window follows them as a control moves, so they reach storage once a frame.
  designOverrides: defineSetting<DesignOverrides>("designOverrides", {
    persistence: "device",
    key: "lightspeed:design-overrides",
    defaultValue: EMPTY_DESIGN,
    parse: (stored) => {
      const value = record(stored);
      const shared = strings(value?.shared);
      const light = strings(value?.light);
      const dark = strings(value?.dark);
      if (!value || !shared || !light || !dark) return undefined;
      // The shadow inputs are migrated by the design tools (loadOverrides).
      return { shared, light, dark, ...(record(value.shadow) ? { shadow: value.shadow as DesignOverrides["shadow"] } : {}) };
    },
    isEmpty: (overrides) =>
      !Object.keys(overrides.shared).length && !Object.keys(overrides.light).length && !Object.keys(overrides.dark).length,
    writeDelayMs: 16,
  }),

  // Tab: last until the tab closes.

  /// The debug toolbar is shown (Ctrl+D).
  debugToolbarOpen: defineSetting<boolean>("debugToolbarOpen", {
    persistence: "tab",
    key: "lightspeed:debug-toolbar",
    format: "text",
    defaultValue: false,
    parse: (stored) => (stored === "1" ? true : stored === "0" ? false : undefined),
    serialize: (open) => (open ? "1" : "0"),
  }),

  /// Whether this device keeps its own values for a group of synced settings.
  /// Not offered in Preferences until settings are saved with the account:
  /// before that, both layers live in the same browser.
  deviceOverride,
} as const;

