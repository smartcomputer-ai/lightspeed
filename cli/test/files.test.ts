import { execFileSync } from "node:child_process";
import { chmod, lstat, mkdir, mkdtemp, readdir, readFile, realpath, rm, stat, symlink, writeFile } from "node:fs/promises";
import { createServer } from "node:http";
import type { AddressInfo } from "node:net";
import { tmpdir } from "node:os";
import { dirname, join } from "node:path";
import { LightspeedClient } from "@lightspeed-ai/sdk";
import { Agent, getGlobalDispatcher, setGlobalDispatcher } from "undici";
import { describe, expect, it, onTestFinished } from "vitest";
import { redactingFetch } from "../src/connection.js";
import {
  downloadSnapshot, encodeManifest, type Manifest, manifestOf, planSnapshot, scanDirectory, scanLinkedDirectory, SNAPSHOT_LIMITS, uploadDirectory, uploadFiles, uploadSnapshot, type WorkspaceFile,
} from "../src/files/index.js";
import { CliError } from "../src/output.js";
import { type FileRuntime, sha, startFileRuntime } from "./files-runtime.js";

const file = (path: string, content: string | Uint8Array, executable = false): WorkspaceFile => ({ path, source: { bytes: Buffer.from(content as string) }, executable });

async function directory(contents: Record<string, string | Uint8Array> = {}): Promise<string> {
  const dir = await realpath(await mkdtemp(join(tmpdir(), "lightspeed-files-")));
  onTestFinished(() => rm(dir, { recursive: true, force: true }));
  for (const [path, content] of Object.entries(contents)) {
    await mkdir(dirname(join(dir, path)), { recursive: true });
    await writeFile(join(dir, path), content);
  }
  return dir;
}

async function start(): Promise<{ runtime: FileRuntime; client: LightspeedClient }> {
  const runtime = await startFileRuntime();
  onTestFinished(() => runtime.close());
  return { runtime, client: new LightspeedClient({ endpoint: runtime.url, universe: "one" }) };
}

/** Put a snapshot into the runtime without going through an upload. */
async function snapshot(runtime: FileRuntime, files: WorkspaceFile[], directories: string[] = []): Promise<string> {
  const { manifest, snapshotRef } = await planSnapshot(files, directories);
  runtime.manifests.set(snapshotRef, manifest);
  for (const { source } of files) if ("bytes" in source) runtime.add(source.bytes);
  return snapshotRef;
}

describe("the manifest", () => {
  // The references come from `encode_snapshot_manifest` in the runtime's crate `vfs`.
  it("has the reference that the runtime gives it", async () => {
    expect(await planSnapshot([])).toMatchObject({ snapshotRef: "sha256:16ae4c84c06975f8e881bd09b5d264f155ad80802e1233c3e334e50f4427fccb", files: 0, bytes: 0 });
    expect(await planSnapshot([file("/README.md", "# hello\n"), file("/src/lib.rs", "pub fn ok() {}\n"), file("/scripts/build.sh", "#!/bin/sh\n", true)]))
      .toMatchObject({ snapshotRef: "sha256:a33be8946eb1ea3623718afb6ef319f8ebc6a3e2373ce75fa3d82cd706dfcc0f", files: 3, bytes: 33 });
  });

  it("sorts and escapes names as the runtime does", async () => {
    const plan = await planSnapshot([
      file("/10", "ten"), file("/9", "nine"), file("/2/1", "a"), file("/2/01", "b"), file("/__proto__", "p"), file("/constructor/__proto__/x", "p"), file("/empty.txt", ""),
      file("/Grüße.txt", "composed"), file("/Gru\u0308ße.txt", "decomposed"), file("/日本/語.txt", "wide"), file("/\u{1F600}.txt", "outside the basic plane"), file("/\uFF5E.txt", "sorts before it"),
      file('/quo"te\\back.txt', "escaped"), file("/tab\tline\n\x01\x7f\u2028.txt", "control"), file("/..odd", "dots"),
    ], ["/empty/inner", "/2"]);
    expect(plan).toMatchObject({ snapshotRef: "sha256:52122544891627442253f70503d282d69daf3c19d5e182dad0304510c58f2444", files: 15, bytes: 89 });
    // It survives the way to the server, where the order of an object's keys means nothing.
    expect(sha(encodeManifest(JSON.parse(JSON.stringify(plan.manifest))))).toBe(plan.snapshotRef);
  });

  it("writes every field as the runtime does", () => {
    const manifest = manifestOf({ "a.txt": { kind: "file", blob_ref: sha("a"), size_bytes: 1, media_type: "text/plain", executable: false }, dir: { kind: "directory", entries: {} } });
    expect(encodeManifest(manifest)).toBe('{"schema_version":"lightspeed.vfs.snapshot.v1","root":{"entries":{'
      + `"a.txt":{"kind":"file","blob_ref":"${sha("a")}","size_bytes":1,"media_type":"text/plain","executable":false},"dir":{"kind":"directory","entries":{}}}},"totals":{"files":1,"bytes":1}}`);
  });

  it("refuses paths that a workspace cannot have", async () => {
    for (const path of ["", "/", "//a", "a//b", "/a/", "/./a", "/a/../b", "/a\0b", "/\ud800"]) await expect(planSnapshot([file(path, "x")]), JSON.stringify(path)).rejects.toThrow(CliError);
    await expect(planSnapshot([file("a.txt", "1"), file("/a.txt", "2")])).rejects.toThrow("/a.txt twice");
    for (const files of [[file("/src", "x"), file("/src/lib.rs", "y")], [file("/src/lib.rs", "y"), file("/src", "x")]]) await expect(planSnapshot(files)).rejects.toThrow(CliError);
    await expect(planSnapshot([file("/src", "x")], ["/src/empty"])).rejects.toThrow(CliError);
  });
});

describe("reading a directory", () => {
  it("lists files, empty directories and the executable bit, and says what it skips", async () => {
    const dir = await directory({ "b.txt": "b", "a/tool": "#!/bin/sh\n", "a/owner-only": "x", ".hidden": "h" });
    await mkdir(join(dir, "empty/inner"), { recursive: true });
    await chmod(join(dir, "a/tool"), 0o755);
    await chmod(join(dir, "a/owner-only"), 0o700);
    await symlink("b.txt", join(dir, "link"));
    execFileSync("mkfifo", [join(dir, "pipe")]);
    const scan = await scanDirectory(dir);
    expect(scan.files.map(({ path, executable }) => [path, executable])).toEqual([["/.hidden", false], ["/a/owner-only", true], ["/a/tool", true], ["/b.txt", false]]);
    expect(scan.directories).toEqual(["/a", "/empty", "/empty/inner"]);
    expect(scan.warnings).toEqual([{ path: join(dir, "link"), message: "skipping symlink" }, { path: join(dir, "pipe"), message: "skipping non-file filesystem entry" }]);
  });

  it("takes only a directory, and a link to one only with a slash", async () => {
    const dir = await directory({ "real/a.txt": "a" });
    await symlink("real", join(dir, "link"));
    await expect(scanDirectory(join(dir, "link"))).rejects.toThrow("symbolic link");
    await expect(scanDirectory(join(dir, "real/a.txt"))).rejects.toThrow("not a directory");
    await expect(scanDirectory(join(dir, "missing"))).rejects.toThrow(`Cannot access ${join(dir, "missing")}: no such file or directory.`);
    expect((await scanDirectory(`${dir}/link/`)).root).toBe(join(dir, "real"));
  });

  it("keeps to the limits", async () => {
    const dir = await directory({ "a.txt": "1234", "b.txt": "56", "c/d/e.txt": "7" });
    const scan = (limits: Partial<typeof SNAPSHOT_LIMITS>) => scanDirectory(dir, { ...SNAPSHOT_LIMITS, ...limits });
    expect((await scan({ maxFiles: 3, maxFileBytes: 4, maxTotalBytes: 7, maxDepth: 3 })).files).toHaveLength(3);
    for (const limits of [{ maxFiles: 2 }, { maxFileBytes: 3 }, { maxTotalBytes: 6 }, { maxDepth: 2 }]) await expect(scan(limits), JSON.stringify(limits)).rejects.toThrow("limit");
  });

  it("reads a link as what it points to, for a configuration document", async () => {
    const dir = await directory({ "skill/shared/SKILL.md": "# Review\n" });
    await symlink("shared/SKILL.md", join(dir, "skill/SKILL.md"));
    await symlink("shared", join(dir, "skill/linked"));
    await symlink("skill", join(dir, "review"));
    for (const name of ["skill", "review"]) {
      const { files, warnings } = await scanLinkedDirectory(join(dir, name));
      expect(files.map(({ path }) => path)).toEqual(["/SKILL.md", "/linked/SKILL.md", "/shared/SKILL.md"]);
      expect(warnings).toEqual([]);
      expect((await planSnapshot(files)).bytes).toBe(27);
    }
  });

  it("refuses a link that leaves the directory, loops or leads nowhere", async () => {
    const dir = await directory({ "outside.md": "x", "skill-other/x": "x" });
    for (const [target, problem] of [["../outside.md", "Only links that stay inside"], ["../skill-other", "Only links that stay inside"], ["missing.md", "a link to nothing"], [".", "links to a directory that contains it"]] as const) {
      await rm(join(dir, "skill"), { recursive: true, force: true });
      await mkdir(join(dir, "skill"));
      await symlink(target, join(dir, "skill/link"));
      await expect(scanLinkedDirectory(join(dir, "skill")), target).rejects.toThrow(problem);
    }
    await rm(join(dir, "skill/link"));
    execFileSync("mkfifo", [join(dir, "skill/pipe")]);
    await expect(scanLinkedDirectory(join(dir, "skill"))).rejects.toThrow("neither a file nor a directory");
  });

  it("reads only the visible names of a mounted ConfigMap", async () => {
    const dir = await directory({ "..2026_11_13.1234/SKILL.md": "# Skill\n", "..2026_11_13.1234/scripts/run.sh": "echo\n" });
    await symlink("..2026_11_13.1234", join(dir, "..data"));
    await symlink("..data/SKILL.md", join(dir, "SKILL.md"));
    await symlink("..data/scripts", join(dir, "scripts"));
    expect((await scanLinkedDirectory(dir)).files.map(({ path }) => path)).toEqual(["/SKILL.md", "/scripts/run.sh"]);
  });
});

describe("uploading", () => {
  it("sends each content once, and none that the universe has", async () => {
    const { runtime, client } = await start();
    const dir = await directory({ "README.md": "hello\n", "src/lib.rs": "pub fn ok() {}\n", "src/copy.rs": "pub fn ok() {}\n" });
    runtime.add("hello\n");
    const summary = await uploadDirectory(client, await scanDirectory(dir));
    expect(summary).toEqual({ root: dir, snapshotRef: expect.stringContaining("sha256:"), files: 3, bytes: 36, uploadedBlobs: 1, uploadedBytes: 15, reusedBlobs: 1, reusedBytes: 6, skippedPaths: 0 });
    expect(runtime.requests).toMatchObject([{ operation: "has", count: 2 }, { operation: "put", count: 1 }, { operation: "commit" }]);
    const again = await uploadDirectory(client, await scanDirectory(dir));
    expect(again).toMatchObject({ uploadedBlobs: 0, reusedBlobs: 2 });
    expect(runtime.of("put")).toHaveLength(1);
  });

  it("answers with the server's reference, and refuses other totals", async () => {
    const { runtime, client } = await start();
    const files = [file("/a", "a")];
    const plan = await planSnapshot(files);
    expect(runtime.manifests.has(await uploadSnapshot(client, files, plan))).toBe(true);
    await expect(uploadSnapshot(client, files, { ...plan, files: 2 })).rejects.toThrow("committed 1 files");
  });

  it("splits its requests, and runs a few of them at a time", async () => {
    const { runtime, client } = await start();
    runtime.faults.together = 4;
    const files = Array.from({ length: 30 }, (_, index) => file(`/${index}`, `content ${index}`));
    await uploadFiles(client, files, await planSnapshot(files), { hasBatchRefs: 4, putBatchFiles: 3 });
    expect(runtime.of("has").map(({ count }) => count).sort()).toEqual([2, 4, 4, 4, 4, 4, 4, 4]);
    expect(runtime.of("put").map(({ count }) => count)).toEqual(Array(10).fill(3));
    expect(runtime.peak()).toBe(4);
    runtime.blobs.clear();
    runtime.requests.length = 0;
    await uploadFiles(client, files, await planSnapshot(files), { putBatchBytes: 25 });
    expect(runtime.of("put").every(({ count }) => count === 2)).toBe(true);
    expect(runtime.of("commit")).toEqual([]);
  });

  it("streams a large file and joins one that needs parts, skipping parts that are there", async () => {
    const { runtime, client } = await start();
    const bytes = Uint8Array.from({ length: 50 }, (_, index) => index);
    const dir = await directory({ "large.bin": bytes, "small.txt": "small" });
    const scan = await scanDirectory(dir);
    expect(await uploadDirectory(client, scan, { putBatchBytes: 16 })).toMatchObject({ uploadedBlobs: 2, uploadedBytes: 55 });
    expect(runtime.of("upload")).toEqual([{ operation: "upload", ref: sha(bytes) }]);
    expect(runtime.of("put")).toMatchObject([{ count: 1 }]);

    const parts = [bytes.slice(0, 16), bytes.slice(16, 32), bytes.slice(32, 48), bytes.slice(48)].map(sha);
    runtime.blobs.clear();
    runtime.requests.length = 0;
    runtime.add(bytes.slice(16, 32));
    expect(await uploadDirectory(client, scan, { putBatchBytes: 16, partBytes: 16 })).toMatchObject({ uploadedBlobs: 2, uploadedBytes: 55 });
    expect(runtime.of("upload").map(({ ref }) => ref)).toEqual([parts[0], parts[2], parts[3]]);
    expect(runtime.of("compose")).toEqual([{ operation: "compose", ref: sha(bytes), body: { parts, sizeBytes: 50 } }]);
    expect(runtime.blobs.get(sha(bytes))).toEqual(Buffer.from(bytes));
  });

  it("waits for the server to join the parts, however long that takes", { timeout: 20_000 }, async () => {
    const standard = getGlobalDispatcher();
    onTestFinished(() => setGlobalDispatcher(standard));
    const server = createServer((request, response) => {
      request.resume();
      setTimeout(() => response.writeHead(200, { "content-type": "application/json" }).end(JSON.stringify({ blobRef: "sha256:x", bytes: 1 })), 3_000);
    });
    await new Promise<void>(resolve => server.listen(0, "127.0.0.1", resolve));
    onTestFinished(() => { server.closeAllConnections(); server.close(); });
    // Stands for the five minutes that Node waits.
    setGlobalDispatcher(new Agent({ headersTimeout: 500 }));
    const client = new LightspeedClient({ endpoint: `http://127.0.0.1:${(server.address() as AddressInfo).port}`, universe: "one", fetch: redactingFetch() });
    const [composed, other] = await Promise.allSettled([client.composeBlob("sha256:x", { parts: ["sha256:y"], sizeBytes: 1 }), client.hasBlobs({ blobRefs: ["sha256:x"] })]);
    expect(composed).toEqual({ status: "fulfilled", value: { blobRef: "sha256:x", bytes: 1 } });
    expect(other).toMatchObject({ status: "rejected", reason: { cause: { cause: { code: "UND_ERR_HEADERS_TIMEOUT" } } } });
  });

  it("sends repeated parts once", async () => {
    const { runtime, client } = await start();
    const files = [file("/same.bin", new Uint8Array(48).fill(9))];
    await uploadFiles(client, files, await planSnapshot(files), { putBatchBytes: 8, partBytes: 16 });
    expect(runtime.of("upload")).toHaveLength(1);
    expect(runtime.of("compose")[0]!.body.parts).toHaveLength(3);
    await expect(uploadFiles(client, [file("/many", new Uint8Array(10_001))], await planSnapshot([file("/many", new Uint8Array(10_001))]), { putBatchBytes: 0, partBytes: 1 })).rejects.toThrow("--part-bytes");
  });

  it("commits nothing when a file changes or the server refuses", async () => {
    const { runtime, client } = await start();
    const dir = await directory({ "small.txt": "before" });
    const { files } = await scanDirectory(dir);
    const plan = await planSnapshot(files);
    await writeFile(join(dir, "small.txt"), "after!");
    for (const putBatchBytes of [100, 1]) await expect(uploadSnapshot(client, files, plan, { putBatchBytes })).rejects.toThrow(/small\.txt.*changed/);
    runtime.faults.refuseUpload = "too large";
    await expect(uploadSnapshot(client, files, await planSnapshot(files), { putBatchBytes: 1 })).rejects.toThrow(/Cannot upload .*small\.txt \(6 bytes\): too large\./);
    expect(runtime.of("commit")).toEqual([]);
  });

  it("reports its progress for as many bytes as people wait for", async () => {
    const { client } = await start();
    const files = [file("/large.bin", new Uint8Array(9 * 1024 ** 2))];
    const shown: string[] = [];
    await uploadFiles(client, files, await planSnapshot(files), { progress: text => shown.push(text) });
    expect(shown.at(-1)).toBe("Uploading 9.0 MiB of 9.0 MiB (100%)");
    await uploadFiles(client, [file("/small", "x")], await planSnapshot([file("/small", "x")]), { progress: text => shown.push(text) });
    expect(shown.at(-1)).toContain("9.0 MiB");
  });
});

describe("downloading", () => {
  const partials = async (dir: string) => (await readdir(dir)).filter(name => name.startsWith(".lightspeed-partial"));

  it("writes what is missing or different and keeps the rest", async () => {
    const { runtime, client } = await start();
    const ref = await snapshot(runtime, [file("/README.md", "hello\n"), file("/bin/tool", "#!/bin/sh\n", true), file("/changed", "new"), file("/none", "")], ["/empty/inner"]);
    const dir = await directory({ "README.md": "hello\n", changed: "old", extra: "stays" });
    await chmod(join(dir, "README.md"), 0o755);
    expect(await downloadSnapshot(client, ref, dir)).toEqual({
      destination: dir, snapshotRef: ref, files: 4, bytes: 19, directories: 3, createdDirectories: 3, writtenFiles: 3, writtenBytes: 13,
      reusedFiles: 1, reusedBytes: 6, downloadedBlobs: 3, downloadedBytes: 13,
    });
    expect(await readFile(join(dir, "bin/tool"), "utf8")).toBe("#!/bin/sh\n");
    expect((await stat(join(dir, "bin/tool"))).mode & 0o111).not.toBe(0);
    expect((await stat(join(dir, "README.md"))).mode & 0o111).toBe(0);
    expect(await readFile(join(dir, "changed"), "utf8")).toBe("new");
    expect(await readFile(join(dir, "extra"), "utf8")).toBe("stays");
    expect((await stat(join(dir, "empty/inner"))).isDirectory()).toBe(true);
    expect(await downloadSnapshot(client, ref, dir)).toMatchObject({ createdDirectories: 0, writtenFiles: 0, reusedFiles: 4, downloadedBlobs: 0 });
  });

  it("downloads repeated content once, and several files at a time", async () => {
    const { runtime, client } = await start();
    runtime.faults.together = 8;
    const files = Array.from({ length: 20 }, (_, index) => file(`/${index}`, `content ${index % 10}`, index >= 10));
    const dir = await directory();
    expect(await downloadSnapshot(client, await snapshot(runtime, files), join(dir, "new/place"))).toMatchObject({ writtenFiles: 20, downloadedBlobs: 10, downloadedBytes: 90 });
    expect(runtime.of("read")).toHaveLength(10);
    expect(runtime.peak()).toBe(8);
    for (const { path, executable } of files) {
      expect(await readFile(join(dir, "new/place", path), "utf8")).toBe(`content ${Number(path.slice(1)) % 10}`);
      expect(((await stat(join(dir, "new/place", path))).mode & 0o111) !== 0).toBe(executable);
    }
  });

  it("never writes through or over a symbolic link", async () => {
    const { runtime, client } = await start();
    const ref = await snapshot(runtime, [file("/linked/file.txt", "outside\n"), file("/top.txt", "top")]);
    const outside = await directory({ "target.txt": "untouched" });
    const into = await directory();
    await symlink(outside, join(into, "linked"));
    await expect(downloadSnapshot(client, ref, into)).rejects.toThrow("symbolic link");
    await rm(join(into, "linked"));
    await symlink(join(outside, "target.txt"), join(into, "top.txt"));
    await expect(downloadSnapshot(client, ref, into)).rejects.toThrow("symbolic link");
    await symlink(into, join(outside, "destination"));
    await expect(downloadSnapshot(client, ref, join(outside, "destination"))).rejects.toThrow("symbolic link");
    expect(await readdir(outside)).toEqual(["destination", "target.txt"]);
    expect(await readFile(join(outside, "target.txt"), "utf8")).toBe("untouched");
  });

  it("does not replace a directory with a file or a file with a directory", async () => {
    const { runtime, client } = await start();
    const ref = await snapshot(runtime, [file("/a", "file"), file("/b/c", "nested")]);
    await expect(downloadSnapshot(client, ref, await directory({ "a/keep": "x" }))).rejects.toThrow("a directory is there already");
    await expect(downloadSnapshot(client, ref, await directory({ b: "x" }))).rejects.toThrow("a file is there already");
  });

  it("refuses a manifest that it cannot trust before it writes anything", async () => {
    const { runtime, client } = await start();
    const dir = await directory();
    const entry = { kind: "file", blob_ref: runtime.add("x"), size_bytes: 1, executable: false };
    const good = { schema_version: "lightspeed.vfs.snapshot.v1", root: { entries: { a: entry } }, totals: { files: 1, bytes: 1 } };
    const bad: [string, unknown][] = [
      ...["..", ".", "", "a/b", "../../a", "/etc/x", "a\0"].map((name): [string, unknown] => [name, { ...good, root: { entries: { dir: { kind: "directory", entries: { [name]: entry } } } } }]),
      ["schema", { ...good, schema_version: "v2" }], ["totals", { ...good, totals: { files: 1, bytes: 2 } }], ["nothing", null], ["entries", { ...good, root: { entries: [entry] } }],
      ["kind", { ...good, root: { entries: { a: { ...entry, kind: "symlink" } } } }], ["ref", { ...good, root: { entries: { a: { ...entry, blob_ref: "sha256:../x" } } } }], ["size", { ...good, root: { entries: { a: { ...entry, size_bytes: -1 } } } }],
    ];
    for (const [name, manifest] of bad) {
      // The fixture answers with the manifest's totals, which some of these lack.
      runtime.manifests.set("sha256:bad", Object.assign(Object.create({ totals: {} }), manifest));
      await expect(downloadSnapshot(client, "sha256:bad", join(dir, "new")), name).rejects.toThrow(CliError);
    }
    expect(await readdir(dir)).toEqual([]);
    expect(runtime.of("read")).toEqual([]);
    runtime.manifests.set("sha256:good", good);
    expect(await downloadSnapshot(client, "sha256:good", join(dir, "new"))).toMatchObject({ writtenFiles: 1 });
  });

  it("continues an interrupted download", async () => {
    const { runtime, client } = await start();
    const content = "0123456789abcdefghij";
    const ref = await snapshot(runtime, [file("/data.bin", content)]);
    const dir = await directory();
    const written = async () => { const [partial] = await partials(dir); return partial !== undefined && (await stat(join(dir, partial))).size === 6; };
    runtime.faults.cutDownload = { after: 6, seen: written };
    await expect(downloadSnapshot(client, ref, dir)).rejects.toThrow(/stopped after 6 of 20 bytes.*Run the command again to continue it/);
    const [partial] = await partials(dir);
    expect(await readdir(dir)).toEqual([partial]);
    expect(await readFile(join(dir, partial!), "utf8")).toBe("012345");
    expect(await downloadSnapshot(client, ref, dir)).toMatchObject({ downloadedBytes: 14 });
    expect(runtime.of("read").map(({ range }) => range)).toEqual([undefined, "bytes=6-"]);
    expect(await readFile(join(dir, "data.bin"), "utf8")).toBe(content);
    expect(await readdir(dir)).toEqual(["data.bin"]);
  });

  it("starts over when the server ignores ranges, and discards a partial file that is wrong", async () => {
    const { runtime, client } = await start();
    const content = "0123456789abcdefghij";
    const ref = await snapshot(runtime, [file("/data.bin", content)]);
    const dir = await directory();
    const partial = join(dir, `.lightspeed-partial-${sha(content).slice(7, 23)}`);
    runtime.faults.ignoreRanges = true;
    await writeFile(partial, "0123");
    expect(await downloadSnapshot(client, ref, dir)).toMatchObject({ downloadedBytes: 20 });
    runtime.faults.ignoreRanges = false;
    await rm(join(dir, "data.bin"));
    await writeFile(partial, "XXXX");
    await expect(downloadSnapshot(client, ref, dir)).rejects.toThrow("not the content");
    expect(await readdir(dir)).toEqual([]);
    await downloadSnapshot(client, ref, dir);
    expect(await readFile(join(dir, "data.bin"), "utf8")).toBe(content);
    await rm(join(dir, "data.bin"));
    await symlink("/dev/null", partial);
    await expect(downloadSnapshot(client, ref, dir)).rejects.toThrow("in the way");
  });

  it("leaves no file behind whose content is not the one named", async () => {
    const { runtime, client } = await start();
    const ref = await snapshot(runtime, [file("/a", "right"), file("/b", "left")]);
    const dir = await directory({ a: "older" });
    for (const wrong of ["wrong", "right and too long", "short"]) {
      runtime.blobs.set(sha("right"), Buffer.from(wrong));
      await expect(downloadSnapshot(client, ref, dir), wrong).rejects.toThrow("not the content");
      expect(await readFile(join(dir, "a"), "utf8")).toBe("older");
      expect(await partials(dir)).toEqual([]);
    }
  });

  it("refuses two names that are the same file here, and writes both elsewhere", async () => {
    const { runtime, client } = await start();
    const probe = await directory({ a: "" });
    const ignoresCase = await stat(join(probe, "A")).then(() => true, () => false);
    for (const [one, other] of [["/README", "/readme"], ["/Docs/x", "/docs/y"]] as const) {
      const dir = await directory();
      const download = downloadSnapshot(client, await snapshot(runtime, [file(one, "one"), file(other, "other")]), dir);
      if (ignoresCase) {
        await expect(download).rejects.toThrow("are the same name on this file system");
        expect(await readdir(dir)).toEqual([]);
      } else {
        await download;
        expect([await readFile(join(dir, one), "utf8"), await readFile(join(dir, other), "utf8")]).toEqual(["one", "other"]);
      }
    }
  });

  it("round-trips a directory", async () => {
    const { runtime, client } = await start();
    const source = await directory({ "日本/語.txt": "wide", "\u{1F600}.txt": "smile", ["__proto__"]: "p", "10": "ten", "9": "nine", "back\\slash": "b", none: "", "bin/run": "run" });
    await chmod(join(source, "bin/run"), 0o755);
    await mkdir(join(source, "empty"));
    const scan = await scanDirectory(source);
    const { snapshotRef } = await uploadDirectory(client, scan);
    const target = join(await directory(), "copy");
    await downloadSnapshot(client, snapshotRef, target);
    const copy = await scanDirectory(target);
    expect((await planSnapshot(copy.files, copy.directories)).snapshotRef).toBe((await planSnapshot(scan.files, scan.directories)).snapshotRef);
    expect((runtime.manifests.get(snapshotRef) as Manifest).totals.files).toBe(8);
    expect((await lstat(join(target, "bin/run"))).mode & 0o111).not.toBe(0);
  });
});
