import { decodeHttpRequest, problemResponse } from "../../../test/http-fixture.js";
import { universeActions, type UniverseRole } from "@lightspeed-ai/platform-shared";
import { Hono } from "hono";
import { unmanagedDb } from "../../test/unmanaged-db.js";
import { unzipSync } from "fflate";
import {
  type WorkspaceUploadLimits,
  workspaceUploadSchema,
  moveWorkspaceEntries,
  removeWorkspaceEntries,
  topLevelWorkspacePaths,
  WorkspaceTransferError,
} from "@lightspeed-ai/platform-shared";
import { afterEach, beforeEach, expect, it, vi } from "vitest";
import type { ApiVariables, AppContext } from "../context.js";
import { emptyManifest, type VfsManifest } from "../vfs.js";
import { gatewayRoutes } from "./gateway.js";

const identity = vi.hoisted(() => ({ role: "contributor" }));
vi.mock("./universes.js", () => ({
  universeForRequest: vi.fn(async () => ({
    universe: {
      lightspeedUniverseId: "universe",

    },
    handle: "test",
    role: identity.role,
    actions: universeActions([identity.role as UniverseRole]), caller: { actorId: "member", actions: universeActions([identity.role as UniverseRole]) },
  })),
}));

let manifest: VfsManifest;
let committedManifest: VfsManifest | null;
let revision: number;
let calls: string[];
let blobs: Map<string, string>;
let failBlob: boolean;
let race: boolean;
let workspaceDeleted: boolean;
let displayName: string | undefined;
it("deletes a folder recursively in one revision and leaves siblings intact", async () => {
  await upload({}, [
    ...entries,
    { kind: "file", path: "keep.txt", contentBase64: "AA==" },
  ]);
  const response = await app().request(
    "/u/workspaces/docs/entries?path=reports&expectedRevision=1",
    { method: "DELETE" },
  );
  expect(response.status).toBe(200);
  expect(revision).toBe(2);
  expect(Object.keys(manifest.root.entries)).toEqual(["keep.txt"]);
  expect(manifest.totals).toEqual({ files: 1, bytes: 1 });
});

it("protects folder deletion with permissions and revision checks", async () => {
  await upload();
  calls = [];
  identity.role = "viewer";
  expect(
    (
      await app().request(
        "/u/workspaces/docs/entries?path=reports&expectedRevision=1",
        { method: "DELETE" },
      )
    ).status,
  ).toBe(403);
  expect(calls).toEqual([]);
  identity.role = "contributor";
  expect(
    (
      await app().request(
        "/u/workspaces/docs/entries?path=reports&expectedRevision=0",
        { method: "DELETE" },
      )
    ).status,
  ).toBe(409);
  expect(calls).not.toContain("vfs/snapshots/commit");
  for (const query of [
    "path=reports",
    "path=..&expectedRevision=1",
    "path=&expectedRevision=1",
  ]) {
    expect(
      (
        await app().request(`/u/workspaces/docs/entries?${query}`, {
          method: "DELETE",
        })
      ).status,
    ).toBe(400);
  }
  expect(
    (
      await app().request(
        "/u/workspaces/docs/entries?path=missing&expectedRevision=1",
        { method: "DELETE" },
      )
    ).status,
  ).toBe(404);
  expect(revision).toBe(1);
});
it("enforces and reports the deployment's configured upload limits", async () => {
  const limits = { maxBytes: 4, maxEntries: 2 };
  const tree = await app(limits).request("/u/workspaces/docs/tree");
  expect(((await tree.json()) as { uploadLimits: unknown }).uploadLimits).toEqual(limits);

  const send = (items: unknown[]) =>
    app(limits).request("/u/workspaces/docs/upload", {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: JSON.stringify({ expectedRevision: revision, entries: items }),
    });
  calls = [];
  const tooLarge = await send([
    { kind: "file", path: "big.bin", contentBase64: Buffer.alloc(5).toString("base64") },
  ]);
  expect(tooLarge.status).toBe(400);
  const tooMany = await send([
    { kind: "directory", path: "a" },
    { kind: "directory", path: "b" },
    { kind: "directory", path: "c" },
  ]);
  expect(tooMany.status).toBe(400);
  expect(calls).not.toContain("blobs/put");

  const fits = await send([
    { kind: "file", path: "small.bin", contentBase64: Buffer.alloc(4).toString("base64") },
  ]);
  expect(fits.status).toBe(200);
});

it("validates the full upload size without recursive regex overflow", () => {
  const contentBase64 = Buffer.alloc(32 * 1024 ** 2).toString(
    "base64",
  );
  const entry = { kind: "file", path: "large.bin", contentBase64 };
  expect(
    workspaceUploadSchema.safeParse({ expectedRevision: 0, entries: [entry] })
      .success,
  ).toBe(true);
  expect(
    workspaceUploadSchema.safeParse({
      expectedRevision: 0,
      entries: [entry, { ...entry, path: "extra", contentBase64: "AA==" }],
    }).success,
  ).toBe(false);
  for (const contentBase64 of ["!AAA", "A===", "AAA", "AA=A"]) {
    expect(
      workspaceUploadSchema.safeParse({
        expectedRevision: 0,
        entries: [{ ...entry, contentBase64 }],
      }).success,
    ).toBe(false);
  }
});
beforeEach(() => {
  identity.role = "contributor";
  manifest = emptyManifest();
  committedManifest = null;
  revision = 0;
  calls = [];
  blobs = new Map();
  failBlob = false;
  race = false;
  workspaceDeleted = false;
  displayName = undefined;
  vi.stubGlobal(
    "fetch",
    vi.fn(async (_url: unknown, init: RequestInit) => {
      const request = decodeHttpRequest(_url as string | Request | URL, init);
      calls.push(request.method);
      let result: unknown;
      switch (request.method) {
        case "vfs/workspaces/delete":
          expect(request.params).toEqual({ workspaceId: "docs" });
          if (workspaceDeleted)
            return problemResponse({ type: "about:blank", title: "workspace not found", detail: "workspace not found", status: 404, kind: "notFound" });
          workspaceDeleted = true;
          result = {
            workspace: {
              workspaceId: "docs",
              revision,
              headSnapshotRef: "snapshot",
            },
          };
          break;
        case "vfs/workspaces/read":
          result = {
            workspace: {
              workspaceId: "docs",
              revision,
              headSnapshotRef: "snapshot",
              displayName,
            },
          };
          break;
        case "vfs/snapshots/read":
          expect(request.params.snapshotRef).toBe("snapshot");
          result = { manifest: structuredClone(manifest) };
          break;
        case "blobs/put": {
          if (failBlob)
            return problemResponse({ type: "about:blank", title: "storage failed", detail: "storage failed", status: 500, kind: "internal" });
          const ref = `blob${blobs.size}`;
          const bytesBase64 = request.params.blobs[0].bytesBase64;
          blobs.set(ref, bytesBase64);
          result = {
            blobs: [
              {
                blobRef: ref,
                bytes: Buffer.from(bytesBase64, "base64").length,
              },
            ],
          };
          break;
        }
        case "blobs/compose": {
          const { blobRef, parts, sizeBytes } = request.params;
          expect(parts).toEqual([blobRef]);
          const data = blobs.get(blobRef);
          if (data === undefined || Buffer.from(data, "base64").length !== sizeBytes)
            return problemResponse({ type: "about:blank", title: "Invalid reference", detail: "Invalid reference or length", status: 400, kind: "invalidRequest" });
          result = { blobRef, bytes: sizeBytes };
          break;
        }
        case "vfs/snapshots/commit":
          committedManifest = request.params.manifest;
          result = { snapshotRef: "next" };
          break;
        case "vfs/workspaces/update":
          expect(request.params.expectedRevision).toBe(revision);
          if (race)
            return problemResponse({ type: "about:blank", title: "conflict", detail: "conflict", status: 409, kind: "conflict" });
          if (request.params.displayName !== undefined) {
            expect(request.params.snapshotRef).toBe("snapshot");
            displayName = request.params.displayName;
          } else {
            if (!committedManifest)
              throw new Error("Expected a committed snapshot");
            manifest = committedManifest;
          }
          revision++;
          result = {
            workspace: {
              workspaceId: "docs",
              revision,
              displayName,
              headSnapshotRef: "snapshot",
            },
          };
          break;
        case "blobs/read":
          return new Response(Buffer.from(blobs.get(request.params.blobRef)!, "base64"), { headers: { "content-type": "application/octet-stream" } });
        default:
          throw new Error(`Unexpected operation ${request.method}`);
      }
      return Response.json(result);
    }),
  );
});
afterEach(() => vi.unstubAllGlobals());

function app(workspaceUploadLimits?: WorkspaceUploadLimits) {
  const app = new Hono<{ Variables: ApiVariables }>();
  app.route(
    "/",
    gatewayRoutes({
      db: unmanagedDb,
      env: {
        lightspeedApiUrl: "https://engine.example/api/v1",
        lightspeedApiToken: "lsr_fixture",
        workspaceUploadLimits,
      },
    } as AppContext),
  );
  return app;
}
const entries = [
  { kind: "directory", path: "reports/empty" },
  {
    kind: "file",
    path: "reports/résumé #1?.pdf",
    contentBase64: Buffer.from([0, 255, 12, 4]).toString("base64"),
    mediaType: "application/pdf",
  },
  {
    kind: "file",
    path: "reports/notes.txt",
    contentBase64: Buffer.from("notes").toString("base64"),
  },
];
async function upload(extra = {}, items = entries) {
  return app().request("/u/workspaces/docs/upload", {
    method: "POST",
    headers: { "content-type": "application/json" },
    body: JSON.stringify({
      expectedRevision: revision,
      entries: items,
      ...extra,
    }),
  });
}

it.each(["viewer", "contributor"])(
  "refuses workspace deletion by a %s before contacting the engine",
  async (role) => {
    identity.role = role;
    const response = await app().request("/u/workspaces/docs", {
      method: "DELETE",
    });
    expect(response.status).toBe(403);
    expect(calls).toEqual([]);
    expect(workspaceDeleted).toBe(false);
  },
);

it.each(["operator", "owner"])(
  "deletes a workspace as %s without deleting its snapshots or blobs",
  async (role) => {
    await upload();
    const original = structuredClone(manifest);
    const originalBlobs = new Map(blobs);
    calls = [];
    identity.role = role;
    const response = await app().request("/u/workspaces/docs", {
      method: "DELETE",
    });
    expect(response.status).toBe(200);
    expect(await response.json()).toMatchObject({
      workspace: { workspaceId: "docs" },
    });
    expect(workspaceDeleted).toBe(true);
    expect(calls).toEqual(["vfs/workspaces/delete"]);
    expect(manifest).toEqual(original);
    expect(blobs).toEqual(originalBlobs);
    expect(
      (await app().request("/u/workspaces/docs", { method: "DELETE" })).status,
    ).toBe(404);
  },
);

async function rename(path: string, name: string, expectedRevision = revision) {
  return app().request("/u/workspaces/docs/rename", {
    method: "POST",
    headers: { "content-type": "application/json" },
    body: JSON.stringify({ path, name, expectedRevision }),
  });
}

async function renameWorkspace(name: string, expectedRevision = revision) {
  return app().request("/u/workspaces/docs", {
    method: "PATCH",
    headers: { "content-type": "application/json" },
    body: JSON.stringify({ displayName: name, expectedRevision }),
  });
}
it.each(["operator", "owner"])(
  "renames a workspace as %s without changing its ID or snapshot",
  async (role) => {
    await upload();
    const original = structuredClone(manifest);
    const originalBlobs = new Map(blobs);
    calls = [];
    identity.role = role;
    const response = await renameWorkspace("  Project notes 🗒  ");
    expect(response.status).toBe(200);
    expect(await response.json()).toMatchObject({
      workspace: {
        workspaceId: "docs",
        displayName: "Project notes 🗒",
        headSnapshotRef: "snapshot",
        revision: 2,
      },
    });
    expect(calls).toEqual(["vfs/workspaces/read", "vfs/workspaces/update"]);
    expect(manifest).toEqual(original);
    expect(blobs).toEqual(originalBlobs);
  },
);
it.each(["viewer", "contributor"])(
  "refuses workspace renaming by a %s",
  async (role) => {
    identity.role = role;
    expect((await renameWorkspace("New name")).status).toBe(403);
    expect(calls).toEqual([]);
  },
);
it("validates workspace names and rejects stale or racing renames", async () => {
  identity.role = "operator";
  for (const name of ["", "   ", "x".repeat(101)])
    expect((await renameWorkspace(name)).status).toBe(400);
  expect(calls).toEqual([]);
  expect((await renameWorkspace("New", 1)).status).toBe(409);
  expect(calls).not.toContain("vfs/workspaces/update");
  race = true;
  expect((await renameWorkspace("New")).status).toBe(409);
  expect(revision).toBe(0);
  expect(displayName).toBeUndefined();
});

it("renames files and folders atomically while preserving content, metadata and empty folders", async () => {
  await upload();
  const original = structuredClone(manifest);
  calls = [];
  expect((await rename("reports", "renamed #? 🗂")).status).toBe(200);
  expect(manifest.root.entries["renamed #? 🗂"]).toEqual(
    original.root.entries.reports,
  );
  expect(manifest.root.entries.reports).toBeUndefined();
  expect(manifest.totals).toEqual(original.totals);
  expect(revision).toBe(2);
  expect(calls.filter((call) => call === "vfs/workspaces/update")).toHaveLength(
    1,
  );
  expect(calls).not.toContain("blobs/put");
  const directory = manifest.root.entries["renamed #? 🗂"]!;
  if (directory.kind !== "directory") throw new Error("Expected directory");
  const file = structuredClone(directory.entries["résumé #1?.pdf"]);
  expect((await rename("renamed #? 🗂/résumé #1?.pdf", "new.pdf")).status).toBe(
    200,
  );
  const renamedDirectory = manifest.root.entries["renamed #? 🗂"]!;
  if (renamedDirectory.kind !== "directory")
    throw new Error("Expected directory");
  expect(renamedDirectory.entries["new.pdf"]).toEqual(file);
  expect(renamedDirectory.entries["résumé #1?.pdf"]).toBeUndefined();
  expect((await rename("renamed #? 🗂/empty", "__proto__")).status).toBe(200);
  const archive = await app().request(
    `/u/workspaces/docs/download?${new URLSearchParams({ path: "renamed #? 🗂" })}`,
  );
  const files = unzipSync(new Uint8Array(await archive.arrayBuffer()));
  expect(files["renamed #? 🗂/__proto__/"]).toEqual(new Uint8Array());
  expect(files["renamed #? 🗂/new.pdf"]).toEqual(
    new Uint8Array([0, 255, 12, 4]),
  );
});

it("refuses rename collisions, missing sources and unsafe names without changing the workspace", async () => {
  await upload();
  const original = structuredClone(manifest);
  calls = [];
  expect((await rename("reports/notes.txt", "empty")).status).toBe(409);
  expect((await rename("reports/empty", "notes.txt")).status).toBe(409);
  expect((await rename("missing", "new")).status).toBe(404);
  for (const name of [
    "",
    ".",
    "..",
    "../escape",
    "nested/name",
    "back\\slash",
    "bad\u0000name",
  ]) {
    expect((await rename("reports", name)).status).toBe(400);
  }
  expect((await rename("", "root")).status).toBe(400);
  expect(manifest).toEqual(original);
  expect(revision).toBe(1);
  expect(calls).not.toContain("vfs/snapshots/commit");
});

it("guards renames with contributor permissions and revision checks, including a racing update", async () => {
  await upload();
  const original = structuredClone(manifest);
  calls = [];
  identity.role = "viewer";
  expect((await rename("reports", "new")).status).toBe(403);
  expect(calls).toEqual([]);
  identity.role = "contributor";
  expect((await rename("reports", "new", 0)).status).toBe(409);
  expect(calls).not.toContain("vfs/snapshots/commit");
  race = true;
  expect((await rename("reports", "new")).status).toBe(409);
  expect(revision).toBe(1);
  expect(manifest).toEqual(original);
});

it("creates an empty folder without blobs and preserves it in workspace ZIP downloads", async () => {
  expect(
    (await upload({}, [{ kind: "directory", path: "empty" }])).status,
  ).toBe(200);
  expect(manifest.root.entries).toEqual({
    empty: { kind: "directory", entries: {} },
  });
  expect(manifest.totals).toEqual({ files: 0, bytes: 0 });
  expect(revision).toBe(1);
  expect(calls).not.toContain("blobs/put");
  const archive = await app().request("/u/workspaces/docs/download");
  expect(archive.status).toBe(200);
  const unzipped = unzipSync(new Uint8Array(await archive.arrayBuffer()));
  expect(unzipped["docs/empty/"]).toEqual(new Uint8Array());
});

it("uploads binary files and empty folders in one revision, then downloads files, folders and the workspace", async () => {
  expect((await upload()).status).toBe(200);
  expect(revision).toBe(1);
  expect(manifest.totals).toEqual({ files: 2, bytes: 9 });
  expect(calls.filter((call) => call === "vfs/workspaces/update")).toHaveLength(
    1,
  );
  identity.role = "viewer";
  const file = await app().request(
    `/u/workspaces/docs/download?${new URLSearchParams({ path: "reports/résumé #1?.pdf" })}`,
  );
  expect(file.status).toBe(200);
  expect(file.headers.get("content-disposition")).toContain(
    "r%C3%A9sum%C3%A9%20%231%3F.pdf",
  );
  expect(new Uint8Array(await file.arrayBuffer())).toEqual(
    new Uint8Array([0, 255, 12, 4]),
  );
  for (const path of ["reports", ""]) {
    const archive = await app().request(
      `/u/workspaces/docs/download?path=${path}`,
    );
    expect(archive.headers.get("content-type")).toBe("application/zip");
    const unzipped = unzipSync(new Uint8Array(await archive.arrayBuffer()));
    const prefix = path ? "reports" : "docs/reports";
    expect(unzipped[`${prefix}/empty/`]).toEqual(new Uint8Array());
    expect(unzipped[`${prefix}/résumé #1?.pdf`]).toEqual(
      new Uint8Array([0, 255, 12, 4]),
    );
    expect(new TextDecoder().decode(unzipped[`${prefix}/notes.txt`])).toBe(
      "notes",
    );
  }
});

it("rejects viewers before uploads or commits, including directory-only uploads", async () => {
  identity.role = "viewer";
  expect(
    (await upload({}, [{ kind: "directory", path: "empty" }])).status,
  ).toBe(403);
  expect(calls).toEqual([]);
});

it("detects stale revisions and path conflicts before writing blobs", async () => {
  expect((await upload({ expectedRevision: 12 })).status).toBe(409);
  expect(calls).toEqual(["vfs/workspaces/read"]);
  await upload();
  calls = [];
  expect((await upload()).status).toBe(409);
  expect(calls).not.toContain("blobs/put");
  expect((await upload({ replace: true })).status).toBe(200);
});

it("verifies every staged reference and its length before publishing", async () => {
  const blobRef = "sha256:" + "a".repeat(64);
  const file = { kind: "file", path: "data", blobRef, sizeBytes: 4 };
  expect((await upload({ entries: [file] })).status).toBe(400);
  blobs.set(blobRef, Buffer.from("data").toString("base64"));
  expect((await upload({ entries: [file, { ...file, path: "wrong", sizeBytes: 0 }] })).status).toBe(400);
  expect(calls).not.toContain("vfs/snapshots/commit");
  expect(revision).toBe(0);
  expect((await upload({ entries: [file] })).status).toBe(200);
  expect(manifest.root.entries.data).toMatchObject({ blob_ref: blobRef, size_bytes: 4 });
  expect(calls).not.toContain("blobs/put");
});

it("never commits a partial upload after a blob failure", async () => {
  failBlob = true;
  expect((await upload()).status).toBe(502);
  expect(revision).toBe(0);
  expect(calls).not.toContain("vfs/snapshots/commit");
});

it("uses the engine revision guard when another writer wins the race", async () => {
  race = true;
  const response = await upload();
  expect(response.status).toBe(409);
  expect(revision).toBe(0);
});

it.each(["../secret", "/absolute", "a//b", "a\\b", "a/./b", "a\u0000b"])(
  "rejects unsafe upload paths: %s",
  async (path) => {
    expect((await upload({}, [{ kind: "directory", path }])).status).toBe(400);
    expect(calls).toEqual([]);
  },
);

it("handles prototype-like filenames as ordinary own properties", async () => {
  expect(
    (
      await upload({}, [
        { kind: "file", path: "__proto__/constructor", contentBase64: "AA==" },
      ])
    ).status,
  ).toBe(200);
  const result = await app().request(
    "/u/workspaces/docs/download?path=__proto__%2Fconstructor",
  );
  expect(new Uint8Array(await result.arrayBuffer())).toEqual(
    new Uint8Array([0]),
  );
});

it("returns a missing-path error and exports an empty workspace as a valid ZIP", async () => {
  expect(
    (await app().request("/u/workspaces/docs/download?path=missing")).status,
  ).toBe(404);
  const result = await app().request("/u/workspaces/docs/download");
  expect(
    Object.keys(unzipSync(new Uint8Array(await result.arrayBuffer()))),
  ).toEqual(["docs/"]);
});

async function move(path: string, destination: string, expectedRevision = revision) {
  return app().request("/u/workspaces/docs/move", {
    method: "POST",
    headers: { "content-type": "application/json" },
    body: JSON.stringify({ path, destination, expectedRevision }),
  });
}

it("moves subtrees and files in one revision without copying blobs or losing empty folders", async () => {
  await upload({}, [...entries, { kind: "directory", path: "archive" }]);
  const original = structuredClone(manifest);
  calls = [];
  expect((await move("reports", "archive/reports")).status).toBe(200);
  expect(manifest.root.entries.reports).toBeUndefined();
  const archive = manifest.root.entries.archive!;
  if (archive.kind !== "directory") throw new Error("Expected directory");
  expect(archive.entries.reports).toEqual(original.root.entries.reports);
  expect(manifest.totals).toEqual(original.totals);
  expect(revision).toBe(2);
  expect(calls).toEqual([
    "vfs/workspaces/read", "vfs/snapshots/read",
    "vfs/snapshots/commit", "vfs/workspaces/update",
  ]);
  expect((await move("archive/reports/résumé #1?.pdf", "__proto__")).status).toBe(200);
  const result = await app().request("/u/workspaces/docs/download?path=__proto__");
  expect(new Uint8Array(await result.arrayBuffer())).toEqual(new Uint8Array([0, 255, 12, 4]));
  expect((await move("archive/reports/empty", "empty")).status).toBe(200);
  expect(manifest.root.entries.empty).toEqual({ kind: "directory", entries: {} });
  expect(manifest.totals).toEqual(original.totals);
});

it("rejects invalid moves without changing the workspace", async () => {
  await upload();
  const original = structuredClone(manifest);
  calls = [];
  for (const [path, destination, status] of [
    ["reports", "reports/empty/reports", 400],
    ["reports/notes.txt", "reports/empty", 409],
    ["reports/empty", "reports/notes.txt/empty", 409],
    ["reports", "missing/reports", 404],
    ["missing", "new", 404],
    ["", "root", 400],
    ["reports", "", 400],
    ["reports", "../escape", 400],
    ["reports", "/absolute", 400],
    ["reports", "a//b", 400],
    ["reports", "a\\b", 400],
  ] as const) {
    expect((await move(path, destination)).status, `${path} -> ${destination}`).toBe(status);
  }
  expect(manifest).toEqual(original);
  expect(revision).toBe(1);
  expect(calls).not.toContain("vfs/snapshots/commit");
});

it("guards moves with permissions and revisions, including concurrent updates", async () => {
  await upload();
  const original = structuredClone(manifest);
  calls = [];
  identity.role = "viewer";
  expect((await move("reports/notes.txt", "notes.txt")).status).toBe(403);
  expect(calls).toEqual([]);
  identity.role = "contributor";
  expect((await move("reports/notes.txt", "notes.txt", 0)).status).toBe(409);
  expect(calls).not.toContain("vfs/snapshots/commit");
  race = true;
  expect((await move("reports/notes.txt", "notes.txt")).status).toBe(409);
  expect(revision).toBe(1);
  expect(manifest).toEqual(original);
});

const batchFile = { kind: "file" as const, blob_ref: "blob", size_bytes: 2, executable: false };
function batchManifest(): VfsManifest {
  return {
    ...emptyManifest(),
    root: {
      entries: {
        archive: { kind: "directory", entries: { "taken.txt": batchFile } },
        docs: {
          kind: "directory",
          entries: { "a.txt": batchFile, nested: { kind: "directory", entries: { "b.txt": batchFile } } },
        },
        "taken.txt": batchFile,
        "top.txt": batchFile,
      },
    },
    totals: { files: 5, bytes: 10 },
  };
}

it("acts once on paths inside another selected folder", () => {
  expect(topLevelWorkspacePaths(["docs/a.txt", "docs", "docs-old/x", "docs/nested/b.txt", "top.txt", "top.txt"]))
    .toEqual(["docs", "docs-old/x", "top.txt"]);
  const removed = removeWorkspaceEntries(batchManifest(), ["docs/nested/b.txt", "docs", "top.txt"]);
  expect(Object.keys(removed.root.entries)).toEqual(["archive", "taken.txt"]);
  expect(removed.totals).toEqual({ files: 2, bytes: 4 });
  const moved = moveWorkspaceEntries(batchManifest(), ["docs/nested", "docs/nested/b.txt", "top.txt"], "archive");
  const archive = moved.root.entries.archive;
  if (archive?.kind !== "directory") throw new Error("Expected directory");
  expect(Object.keys(archive.entries).sort()).toEqual(["nested", "taken.txt", "top.txt"]);
  expect(moved.totals).toEqual({ files: 5, bytes: 10 });
});

it("leaves entries already in the target folder where they are", () => {
  const source = batchManifest();
  expect(moveWorkspaceEntries(source, ["taken.txt", "top.txt"], "")).toEqual(source);
  const moved = moveWorkspaceEntries(source, ["taken.txt", "docs/a.txt"], "");
  expect(Object.keys(moved.root.entries).sort()).toEqual(["a.txt", "archive", "docs", "taken.txt", "top.txt"]);
});

it("refuses a whole batch move that would nest a folder in itself or collide", () => {
  const source = batchManifest();
  const refusal = (paths: string[], parent: string) => {
    try {
      moveWorkspaceEntries(source, paths, parent);
    } catch (error) {
      if (error instanceof WorkspaceTransferError) return error.status;
      throw error;
    }
    throw new Error("Expected a refusal");
  };
  expect(refusal(["top.txt", "docs"], "docs")).toBe(409);
  expect(refusal(["top.txt", "docs"], "docs/nested")).toBe(409);
  expect(refusal(["top.txt", "taken.txt"], "archive")).toBe(409);
  expect(refusal(["top.txt"], "docs/nested/b.txt")).toBe(409);
  expect(refusal(["taken.txt", "archive/taken.txt"], "docs")).toBe(409);
  expect(refusal(["missing", "top.txt"], "archive")).toBe(404);
  expect(refusal(["top.txt"], "missing")).toBe(404);
  expect(refusal(["top.txt", "top.txt"], "archive")).toBe(400);
  expect(source).toEqual(batchManifest());
});

async function batch(action: "delete" | "move", body: object) {
  return app().request(`/u/workspaces/docs/entries/${action}`, {
    method: "POST",
    headers: { "content-type": "application/json" },
    body: JSON.stringify({ expectedRevision: revision, ...body }),
  });
}

it("deletes and moves a selection with a single commit each", async () => {
  await upload({}, [
    ...entries,
    { kind: "directory", path: "archive" },
    { kind: "file", path: "one.txt", contentBase64: "AA==" },
    { kind: "file", path: "two.txt", contentBase64: "AA==" },
  ]);
  calls = [];
  expect((await batch("move", { paths: ["one.txt", "reports"], parent: "archive" })).status).toBe(200);
  expect(calls).toEqual([
    "vfs/workspaces/read", "vfs/snapshots/read",
    "vfs/snapshots/commit", "vfs/workspaces/update",
  ]);
  expect(revision).toBe(2);
  const archive = manifest.root.entries.archive!;
  if (archive.kind !== "directory") throw new Error("Expected directory");
  expect(Object.keys(archive.entries).sort()).toEqual(["one.txt", "reports"]);
  calls = [];
  expect((await batch("delete", { paths: ["archive/reports/notes.txt", "archive", "two.txt"] })).status).toBe(200);
  expect(calls.filter((call) => call === "vfs/snapshots/commit")).toHaveLength(1);
  expect(revision).toBe(3);
  expect(manifest.root.entries).toEqual({});
  expect(manifest.totals).toEqual({ files: 0, bytes: 0 });
});

it("guards batch deletes and moves with permissions, validation and revisions", async () => {
  await upload({}, [...entries, { kind: "directory", path: "archive" }]);
  const original = structuredClone(manifest);
  calls = [];
  identity.role = "viewer";
  expect((await batch("delete", { paths: ["reports"] })).status).toBe(403);
  expect((await batch("move", { paths: ["reports"], parent: "archive" })).status).toBe(403);
  expect(calls).toEqual([]);
  identity.role = "contributor";
  for (const body of [
    { paths: [] },
    { paths: ["reports", "reports"] },
    { paths: ["../escape"] },
    { paths: [""] },
    { paths: Array.from({ length: 10_001 }, (_, index) => `f${index}`) },
  ]) {
    expect((await batch("delete", body)).status, JSON.stringify(body).slice(0, 60)).toBe(400);
    expect((await batch("move", { ...body, parent: "archive" })).status).toBe(400);
  }
  expect((await batch("move", { paths: ["reports"], parent: "/abs" })).status).toBe(400);
  expect((await batch("move", { paths: ["reports"] })).status).toBe(400);
  expect(calls).toEqual([]);
  expect((await batch("delete", { paths: ["reports"], expectedRevision: 0 })).status).toBe(409);
  expect((await batch("move", { paths: ["reports"], parent: "archive", expectedRevision: 0 })).status).toBe(409);
  expect((await batch("move", { paths: ["archive", "reports"], parent: "reports/empty" })).status).toBe(409);
  expect((await batch("delete", { paths: ["reports", "missing"] })).status).toBe(404);
  race = true;
  expect((await batch("delete", { paths: ["reports"] })).status).toBe(409);
  expect(revision).toBe(1);
  expect(manifest).toEqual(original);
});
