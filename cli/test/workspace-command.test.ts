import { execFile } from "node:child_process";
import { mkdir, readdir, readFile, symlink, writeFile } from "node:fs/promises";
import { join } from "node:path";
import { fileURLToPath } from "node:url";
import { describe, expect, it, onTestFinished } from "vitest";
import { workspaceCommand } from "../src/commands/workspace.js";
import { ChatRuntime } from "./chat-runtime.js";
import { run, temporaryHome } from "./deployment.js";
import { sha, startFileRuntime } from "./files-runtime.js";

async function setup() {
  const runtime = await startFileRuntime();
  onTestFinished(() => runtime.close());
  const { dir, env } = await temporaryHome();
  const workspace = (...args: string[]) => run(workspaceCommand, ["workspace", ...args], { env: { ...env, LIGHTSPEED_API_URL: runtime.url }, cwd: dir });
  return { runtime, dir, workspace, json: async (...args: string[]) => JSON.parse(await workspace(...args, "--json")) };
}

describe("lightspeed workspace", () => {
  it("creates, reads, lists, updates and deletes workspaces", async () => {
    const { runtime, workspace, json } = await setup();
    expect(await workspace("list")).toBe("No workspaces found.\n");
    expect(await json("list")).toEqual([]);
    expect(await json("create", "--id", "w1", "--display-name", "One", "sha256:a")).toMatchObject({ workspaceId: "w1", displayName: "One", headSnapshotRef: "sha256:a" });
    expect(await workspace("create")).toContain("Workspace id: ws_2\nDisplay name: —\n");
    expect(runtime.of("POST workspaces").map(({ body }) => body)).toEqual([{ workspaceId: "w1", displayName: "One", snapshotRef: "sha256:a" }, {}]);
    expect(await workspace("list")).toBe("ID    NAME  FILES  BYTES  REVISION\nw1    One   0      0      0\nws_2  —     0      0      0\n");
    await expect(workspace("update", "w1", "sha256:b", "--expected-revision", "7")).rejects.toThrow("the workspace changed");
    expect(await json("update", "w1", "sha256:b", "--expected-revision", "0")).toMatchObject({ headSnapshotRef: "sha256:b", revision: 1 });
    expect(await json("update", "w1", "sha256:c", "--display-name", "Two")).toMatchObject({ displayName: "Two", revision: 2 });
    expect(runtime.of("PATCH workspaces").map(({ body }) => body)).toEqual([
      { snapshotRef: "sha256:b", expectedRevision: 7 }, { snapshotRef: "sha256:b", expectedRevision: 0 }, { snapshotRef: "sha256:c", displayName: "Two" },
    ]);
    expect(await workspace("read", "w1")).toContain("Head snapshot ref: sha256:c");
    expect(await workspace("delete", "w1")).toBe("Deleted workspace w1.\n");
    expect(await json("delete", "ws_2")).toMatchObject({ workspaceId: "ws_2" });
    await expect(workspace("read", "w1")).rejects.toThrow("not found");
  });

  it("uploads and downloads a snapshot, with paths relative to where it runs", async () => {
    const { runtime, dir, workspace, json } = await setup();
    await mkdir(join(dir, "source"));
    await writeFile(join(dir, "source/a.txt"), "a");
    await symlink("a.txt", join(dir, "source/link\x1b[2J"));
    const uploaded = await json("snapshots", "upload", "source");
    const warning = { path: join(dir, "source/link\x1b[2J"), message: "skipping symlink" };
    expect(uploaded).toEqual({ root: join(dir, "source"), snapshotRef: expect.any(String), files: 1, bytes: 1, uploadedBlobs: 1, uploadedBytes: 1, reusedBlobs: 0, reusedBytes: 0, skippedPaths: 1, warnings: [warning] });
    const text = await workspace("snapshot", "upload", "source");
    expect(text).toBe(`Snapshot ref: ${uploaded.snapshotRef}\nFiles: 1\nBytes: 1\nUploaded blobs: 0\nUploaded bytes: 0\nReused blobs: 1\nReused bytes: 1\nSkipped paths: 1\nWarning: ${dir}/source/link\\u{1b}[2J: skipping symlink\n`);
    await expect(workspace("snapshot", "upload", "source", "--max-files", "0")).rejects.toThrow("more than 0 files");
    await writeFile(join(dir, "source/a.txt"), "changed");
    await workspace("snapshot", "upload", "source", "--put-batch-bytes", "1", "--part-bytes", "4", "--has-batch-refs", "1");
    expect(runtime.of("compose").map(({ body }) => body)).toEqual([{ parts: [sha("chan"), sha("ged")], sizeBytes: 7 }]);

    expect(await json("snapshot", "download", uploaded.snapshotRef, "copy")).toMatchObject({ destination: join(dir, "copy"), files: 1, writtenFiles: 1, downloadedBytes: 1 });
    expect(await readFile(join(dir, "copy/a.txt"), "utf8")).toBe("a");
    expect(await workspace("snapshot", "download", uploaded.snapshotRef, "copy")).toContain("Reused files: 1\n");
    await expect(workspace("snapshot", "download", "sha256:unknown", "nothing")).rejects.toThrow("snapshot not found");
    // An unset shell variable does not stand for the current directory.
    await expect(workspace("snapshot", "download", uploaded.snapshotRef, "")).rejects.toThrow("must not be empty");
    await expect(workspace("snapshot", "upload", "")).rejects.toThrow("must not be empty");
    expect((await readdir(dir)).sort()).not.toContain("a.txt");
  });
});

describe("lightspeed workspace revision", () => {
  const revisions = [
    { revision: 3, snapshotRef: "sha256:a", files: 2, bytes: 20, createdAtMs: 3_000, kind: "restore", sourceRevision: 1, author: { kind: "principal", id: "ada\x1b[2J" } },
    { revision: 2, snapshotRef: "sha256:b", files: 1, bytes: 10, createdAtMs: 2_000, kind: "keptVersion", author: { kind: "system" } },
  ];

  async function revisionSetup() {
    const runtime = new ChatRuntime();
    const url = await runtime.start();
    onTestFinished(() => runtime.stop());
    const answers: Record<string, (params: any) => unknown> = {
      "vfs/workspaces/revisions/list": ({ before }) => before ? { revisions: [] } : { revisions, nextBefore: 2 },
      "vfs/workspaces/revisions/restore": ({ workspaceId }) => ({ workspace: { workspaceId, revision: 4 } }),
    };
    runtime.override = ({ operation, params }) => answers[operation] && { status: 200, body: answers[operation](params) };
    const { dir, env } = await temporaryHome();
    const workspace = (...args: string[]) => run(workspaceCommand, ["workspace", ...args], { env: { ...env, LIGHTSPEED_API_URL: url }, cwd: dir });
    return { runtime, workspace };
  }

  it("lists earlier states and restores one", async () => {
    const { runtime, workspace } = await revisionSetup();
    expect(await workspace("revision", "list", "docs")).toBe(
      "REVISION  TIME                      CHANGE        BY                      FILES  BYTES  SNAPSHOT\n"
      + "3         1970-01-01T00:00:03.000Z  restore of 1  principal ada\\u{1b}[2J  2      20     sha256:a\n"
      + "2         1970-01-01T00:00:02.000Z  kept version  system                  1      10     sha256:b\n"
      + "Older ones: --before 2\n");
    expect(await workspace("revisions", "list", "docs", "--before", "2", "--limit", "5")).toBe("No revisions found.\n");
    expect(JSON.parse(await workspace("revision", "list", "docs", "--json"))).toEqual({ revisions, nextBefore: 2 });
    expect(JSON.parse(await workspace("revision", "restore", "docs", "0", "--expected-revision", "3", "--json"))).toEqual({ workspaceId: "docs", revision: 4 });
    await expect(workspace("revision", "restore", "docs", "last")).rejects.toThrow();
    const calls = runtime.calls.filter(({ operation }) => operation.includes("revisions")).map(({ params }) => params);
    expect(calls.at(1)).toMatchObject({ workspaceId: "docs" });
    expect(calls.at(-1)).toMatchObject({ workspaceId: "docs", revision: "0", expectedRevision: 3 });
  });
});

describe("lightspeed chat --upload", { timeout: 20_000 }, () => {
  const main = fileURLToPath(new URL("../src/main.ts", import.meta.url));

  it("attaches a new workspace with the directory's files, next to the ones that are there", async () => {
    const runtime = new ChatRuntime();
    const url = await runtime.start();
    onTestFinished(() => runtime.stop());
    const { dir, env } = await temporaryHome();
    await mkdir(join(dir, "source"));
    await writeFile(join(dir, "source/a.txt"), "a");
    const other = { path: "/other", workspaceId: "other", access: "read" };
    const session = runtime.create("s1");
    session.chosen = { configRevision: 4, config: { instructions: "Help.", workspaces: { skills: true, attached: [other, { path: "/files", workspaceId: "old", access: "edit" }] } } };
    const uploads: Record<string, (params: any) => unknown> = {
      "blobs/has": ({ blobRefs }) => ({ blobs: [blobRefs].flat().map((blobRef: string) => ({ blobRef, exists: false })) }),
      "blobs/put": () => ({ blobs: [{ blobRef: sha("a"), bytes: 1 }] }),
      "vfs/snapshots/commit": ({ manifest }) => ({ snapshotRef: "sha256:uploaded", ...manifest.totals }),
      "vfs/workspaces/create": ({ snapshotRef }) => ({ workspace: { workspaceId: `from-${snapshotRef}` } }),
    };
    runtime.override = ({ operation, params }) => uploads[operation] && { status: 200, body: uploads[operation](params) };
    const chat = (...args: string[]) => new Promise<{ code: number; stderr: string }>(resolve => {
      execFile(process.execPath, ["--import", "tsx", main, "chat", ...args], { env: { ...env, PATH: process.env.PATH, LIGHTSPEED_API_URL: url }, cwd: fileURLToPath(new URL("..", import.meta.url)) },
        (error, _stdout, stderr) => resolve({ code: error ? Number(error.code) : 0, stderr }));
    });
    const source = join(dir, "source");
    expect(await chat("-s", "s1", "--json", "--upload", source, "--workspace-path", "/files", "--workspace-access", "read")).toEqual({ code: 0, stderr: "" });
    const attached = [other, { workspaceId: "from-sha256:uploaded", path: "/files", access: "read" }];
    expect(runtime.calls.findLast(({ operation }) => operation === "session/config/put")!.params).toMatchObject({ expectedConfigRevision: 4, config: { instructions: "Help.", workspaces: { skills: true, attached } } });
    // A session is never taken away from its profile, or its files mixed with those of an environment.
    for (const [chosen, message] of [[{ profile: { profileId: "coder" } }, "uses the profile coder"], [{ config: { environmentUse: { access: "exec" } } }, "works on an environment"]] as const) {
      session.chosen = { configRevision: 5, ...chosen };
      expect(await chat("-s", "s1", "--json", "--workspace", "w1")).toMatchObject({ code: 1, stderr: expect.stringContaining(message) });
    }
    expect(session.chosen).toMatchObject({ configRevision: 5 });

    const before = runtime.calls.length;
    expect(await chat("-s", "new", "--json", "--upload", join(dir, "missing"))).toMatchObject({ code: 1, stderr: expect.stringContaining("no such file or directory") });
    expect(runtime.calls.slice(before).map(({ operation }) => operation)).not.toContain("session/start");
    expect((await chat("--upload", source, "--workspace", "w1", "hello")).code).toBe(2);
    expect((await chat("--upload", source, "--environment", "e", "--agent", "a", "hello")).code).toBe(2);
  });
});
