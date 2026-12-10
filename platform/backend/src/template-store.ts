import { manifestTotals, TEMPLATE_SNAPSHOT_SCHEMA_VERSION, type TemplateManifest, type TemplateManifestEntry, type TemplateWorkspace } from "@lightspeed-ai/platform-shared";
import type { LightspeedClient } from "@lightspeed-ai/sdk";
import type { AppContext } from "./context.js";
import { deploymentClient } from "./runtime-client.js";
import { deleteWorkspace, readSnapshotManifest, writeWorkspace } from "./template-workspaces.js";
import type { VfsManifest } from "./vfs.js";

/// The template store: the runtime universe that holds the files of
/// templates' workspaces. Blobs belong to a universe, and a template is
/// applied to many, so its files cannot live in any one of them. The CLI
/// uploads a template's files to the store and commits one snapshot per
/// workspace; the template names the snapshots, and an apply copies their
/// blobs into the universe it installs to.
///
/// The store has a fixed id, `TEMPLATE_STORE_UNIVERSE_ID`, and the Platform
/// creates it the first time it is needed; creating a universe is
/// idempotent, so Platforms sharing a runtime agree without recording
/// anything. The Platform is its only reader. It is not in the `universes`
/// table, so it belongs to no organization, has no members and is in no
/// universe list. It is not the nil UUID: the runtime uses that id as a
/// placeholder scope, and a real universe under it would turn a missed
/// rescoping into a read of the store.
///
/// Each template also has a workspace there, `template-<template id>`,
/// whose head holds the template's files with each declared workspace as a
/// top-level folder, so that they can be browsed. Templates never write
/// into one another's workspace. The workspace is a view: the template
/// names its snapshots, which keep the files whatever happens to it.

/// How the Platform's runtime routes name the store, in place of a universe:
/// `/api/v1/universes/_template-store/...`. A universe handle cannot start
/// with `_` and a UUID has none, so it names no universe.
export const TEMPLATE_STORE_REFERENCE = "_template-store";

/// The template store's runtime universe id, the same in every deployment.
export const TEMPLATE_STORE_UNIVERSE_ID = "254992bd-ac3b-4d01-b2fb-0089820ecbbf";

/// The universe metadata that marks the store, for whoever lists the
/// runtime's universes directly.
export const TEMPLATE_STORE_METADATA = { "platform.role": "template-store" } as const;

/// Whether the store is known to exist, by context: a test's context has its
/// own runtime.
const ensured = new WeakMap<object, Promise<string>>();

/// The template store's runtime universe id, creating the store the first
/// time it is asked for. A failure is not remembered: the next call tries
/// again.
export function templateStoreUniverseId(ctx: Pick<AppContext, "env">): Promise<string> {
  let pending = ensured.get(ctx.env);
  if (!pending) {
    // Protected, so that no expiry or deletion through the runtime takes
    // template files away. An existing store keeps its settings.
    pending = deploymentClient(ctx.env).call("deployment/universes/create", {
      universeId: TEMPLATE_STORE_UNIVERSE_ID, protected: true, metadata: { ...TEMPLATE_STORE_METADATA },
    }, { signal: AbortSignal.timeout(30_000) }).then(() => TEMPLATE_STORE_UNIVERSE_ID);
    ensured.set(ctx.env, pending);
    pending.catch(() => { if (ensured.get(ctx.env) === pending) ensured.delete(ctx.env); });
  }
  return pending;
}

/// A client for the template store, acting with the Platform's own runtime
/// credential.
export async function templateStoreClient(ctx: Pick<AppContext, "env">): Promise<LightspeedClient> {
  return deploymentClient(ctx.env, await templateStoreUniverseId(ctx));
}

/// The workspace in the store that shows a template's files.
export function templateStoreWorkspaceId(templateId: string): string {
  return `template-${templateId}`;
}

/// Time for each runtime call that keeps a template's workspace in step.
const STORE_CALL_MS = 30_000;

/// Move a template's store workspace to its files: each declared workspace
/// with a snapshot becomes a top-level folder of one snapshot, committed in
/// the store from blobs already there. A template without snapshots has no
/// workspace. A snapshot that cannot be read leaves the workspace as it is.
export async function showTemplateFiles(ctx: Pick<AppContext, "env">, templateId: string, workspaces: readonly TemplateWorkspace[]): Promise<void> {
  const named = workspaces.filter(workspace => workspace.snapshotRef !== undefined);
  const call = () => ({ signal: AbortSignal.timeout(STORE_CALL_MS) });
  const workspaceId = templateStoreWorkspaceId(templateId);
  // Removing a workspace never creates the store: a store that does not
  // exist has none, which counts as removed.
  if (!named.length) return deleteWorkspace(deploymentClient(ctx.env, TEMPLATE_STORE_UNIVERSE_ID), workspaceId, call);
  const client = await templateStoreClient(ctx);
  const source = { client, universeId: TEMPLATE_STORE_UNIVERSE_ID };
  const entries: Record<string, TemplateManifestEntry> = {};
  for (const workspace of named) {
    const manifest = await readSnapshotManifest(source, workspace.snapshotRef!, call);
    if (!manifest) return;
    entries[workspace.workspaceId] = { kind: "directory", entries: manifest.root.entries as Record<string, TemplateManifestEntry> };
  }
  const manifest: TemplateManifest & { schema_version: string } = { schema_version: TEMPLATE_SNAPSHOT_SCHEMA_VERSION, root: { entries }, totals: manifestTotals(entries) };
  await writeWorkspace(client, { workspaceId, contents: "managed" }, {
    manifest, empty: false,
    commit: async (target, options) => (await target.call("vfs/snapshots/commit", { manifest: manifest as VfsManifest }, options())).snapshotRef,
  }, call);
}

/// Delete a template's store workspace. Its snapshots stay.
export async function forgetTemplateFiles(ctx: Pick<AppContext, "env">, templateId: string): Promise<void> {
  await deleteWorkspace(deploymentClient(ctx.env, TEMPLATE_STORE_UNIVERSE_ID), templateStoreWorkspaceId(templateId), () => ({ signal: AbortSignal.timeout(STORE_CALL_MS) }));
}
