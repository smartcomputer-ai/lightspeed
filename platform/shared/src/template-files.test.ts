import { createHash } from "node:crypto";
import { describe, expect, it } from "vitest";
import { MAX_TEMPLATE_FILE_BYTES, MAX_TEMPLATE_FILES, templateContentSchema, templateRuleInputSchema, type TemplateFile } from "./platform-api.js";
import {
  manifestsEqual, manifestTotals, normaliseTemplatePath, pathsOverlap, sha256Hex, templateBlobRef, templateFileBytes, templateFileLeaves,
  templateTextStorable, workspaceLeaves, workspaceManifest, type TemplateManifest, type TemplateManifestEntry,
} from "./template-files.js";
import { WorkspaceTransferError } from "./workspace-transfers.js";

const ref = (text: string) => `sha256:${createHash("sha256").update(text).digest("hex")}`;
const file = (text: string, executable = false): TemplateManifestEntry => ({ kind: "file", blob_ref: ref(text), size_bytes: Buffer.byteLength(text), executable });
const manifest = (entries: Record<string, TemplateManifestEntry>): TemplateManifest & { schema_version: string } =>
  ({ schema_version: "lightspeed.vfs.snapshot.v1", root: { entries }, totals: manifestTotals(entries) });
const directory = (entries: Record<string, TemplateManifestEntry>): TemplateManifestEntry => ({ kind: "directory", entries });

describe("template paths", () => {
  it("normalises surrounding slashes and refuses what is not a relative path", () => {
    expect(normaliseTemplatePath("/.agents/skills/")).toBe(".agents/skills");
    expect(normaliseTemplatePath("prompts/010-style.md")).toBe("prompts/010-style.md");
    for (const invalid of ["", "/", "a//b", "a/./b", "../a", "a\\b", "a\u0000b", "a\u007fb", "a".repeat(4097)]) expect(normaliseTemplatePath(invalid)).toBeNull();
  });

  it("text with a NUL character cannot be stored as content", () => {
    expect(templateTextStorable("plain text\n")).toBe(true);
    expect(templateTextStorable("")).toBe(true);
    expect(templateTextStorable("h\u0000i\u0000")).toBe(false);
    expect(templateTextStorable("padded\u0000\u0000")).toBe(false);
  });

  it("overlap is equality or one path inside the other, by whole segments", () => {
    expect(pathsOverlap("a/b", "a/b")).toBe(true);
    expect(pathsOverlap("a/b", "a/b/c")).toBe(true);
    expect(pathsOverlap("a/b/c", "a/b")).toBe(true);
    expect(pathsOverlap("a/b", "a/bc")).toBe(false);
    expect(pathsOverlap("a/b", "a/c")).toBe(false);
  });
});

describe("workspace manifests", () => {
  it("hashes like SHA-256 for every padding length", () => {
    for (let length = 0; length < 200; length++) {
      const bytes = new Uint8Array(length).map((_, index) => (index * 31 + length) & 0xff);
      expect(sha256Hex(bytes)).toBe(createHash("sha256").update(bytes).digest("hex"));
    }
    expect(templateBlobRef(new TextEncoder().encode("abc"))).toBe("sha256:ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad");
  });

  it("builds file entries from text or base64, executable when asked", () => {
    expect(workspaceManifest([
      { path: "a.md", content: "héllo" },
      { path: "bin/run.sh", contentBase64: Buffer.from("#!/bin/sh\n").toString("base64"), executable: true },
    ])).toEqual(manifest({ "a.md": file("héllo"), bin: directory({ "run.sh": file("#!/bin/sh\n", true) }) }));
  });

  it("builds the whole workspace from files and directories, with the folders they imply", () => {
    const files: TemplateFile[] = [
      { path: ".agents/prompts/010-style.md", content: "Plain" },
      { path: ".agents/skills/review", directory: [{ path: "SKILL.md", content: "# Review" }, { path: "scripts/check.sh", content: "exit 0", executable: true }] },
    ];
    const built = workspaceManifest(files);
    expect(built).toEqual(manifest({
      ".agents": directory({
        prompts: directory({ "010-style.md": file("Plain") }),
        skills: directory({ review: directory({ "SKILL.md": file("# Review"), scripts: directory({ "check.sh": file("exit 0", true) }) }) }),
      }),
    }));
    expect(built.totals).toEqual({ files: 3, bytes: 5 + 8 + 6 });
    expect(workspaceLeaves(files).map(leaf => [leaf.path, leaf.blobRef, leaf.executable])).toEqual([
      [".agents/prompts/010-style.md", ref("Plain"), false],
      [".agents/skills/review/SKILL.md", ref("# Review"), false],
      [".agents/skills/review/scripts/check.sh", ref("exit 0"), true],
    ]);
    expect(templateFileLeaves(files[1]!)).toHaveLength(2);
    expect(templateFileBytes(files[1]!)).toBe(14);
  });

  it("builds an empty workspace from no files", () => {
    expect(workspaceManifest(undefined)).toEqual(manifest({}));
    expect(workspaceManifest([])).toEqual(manifest({}));
    expect(workspaceLeaves(undefined)).toEqual([]);
  });

  it("refuses entries that collide, which the contract already refuses", () => {
    expect(() => workspaceManifest([{ path: "d", directory: [{ path: "a", content: "" }, { path: "a/b", content: "" }] }])).toThrow(WorkspaceTransferError);
    expect(() => workspaceManifest([{ path: "a", content: "" }, { path: "a/b", content: "" }])).toThrow(WorkspaceTransferError);
    expect(() => workspaceManifest([{ path: "a", content: "" }, { path: "a", content: "" }])).toThrow(WorkspaceTransferError);
  });

  it("compares manifests by blob ref, size and executable bit, not media type", () => {
    const built = workspaceManifest([{ path: "d/a.md", content: "a" }]);
    const withMedia = manifest({ d: directory({ "a.md": { kind: "file", blob_ref: ref("a"), size_bytes: 1, executable: false, media_type: "text/markdown" } }) });
    expect(manifestsEqual(built, withMedia)).toBe(true);
    expect(manifestsEqual(built, structuredClone(built))).toBe(true);
    expect(manifestsEqual(built, manifest({ d: directory({ "a.md": file("a", true) }) }))).toBe(false);
    expect(manifestsEqual(built, manifest({ d: directory({ "a.md": file("b") }) }))).toBe(false);
    expect(manifestsEqual(built, manifest({ d: directory({ "a.md": file("a"), extra: file("") }) }))).toBe(false);
    expect(manifestsEqual(built, manifest({ d: file("a") }))).toBe(false);
    expect(manifestsEqual(manifest({}), workspaceManifest([]))).toBe(true);
  });
});

describe("the template contract's files and rules", () => {
  const parse = (content: unknown) => templateContentSchema.safeParse(content);

  it("accepts vaults and workspaces with files in each form", () => {
    expect(parse({
      vaults: ["analyst-keys"],
      workspaces: [
        { workspaceId: "team-docs", displayName: "Team docs" },
        { workspaceId: "notes", contents: "open", files: [{ path: "README.md", content: "Notes." }] },
        { workspaceId: "acme-skills", contents: "managed", files: [
          { path: ".agents/prompts/010-style.md", content: "Write in plain English.\n" },
          { path: "bin/tool", contentBase64: "AAEC", executable: true },
          { path: ".agents/skills/release-review", directory: [{ path: "SKILL.md", content: "# Release review" }] },
        ] },
      ],
    }).success).toBe(true);
  });

  it("refuses paths that are not normalised and files with no or two contents", () => {
    for (const files of [
      [{ path: "/a.md", content: "" }],
      [{ path: "a/../b", content: "" }],
      [{ path: "a" }],
      [{ path: "a", content: "", contentBase64: "" }],
      [{ path: "a", content: "", directory: [] }],
      [{ path: "a", contentBase64: "not base64" }],
      [{ path: "d", directory: [{ path: "x/", content: "" }] }],
    ]) expect(parse({ workspaces: [{ workspaceId: "w", files }] }).success).toBe(false);
  });

  it("refuses overlapping entries, duplicate inner paths and a path that is both a file and a folder", () => {
    expect(parse({ workspaces: [{ workspaceId: "w", files: [{ path: "a", content: "" }, { path: "a", content: "" }] }] }).success).toBe(false);
    expect(parse({ workspaces: [{ workspaceId: "w", files: [{ path: "a/b", content: "" }, { path: "a", directory: [] }] }] }).success).toBe(false);
    expect(parse({ workspaces: [{ workspaceId: "w", files: [{ path: "a", content: "" }, { path: "ab", content: "" }] }] }).success).toBe(true);
    expect(parse({ workspaces: [{ workspaceId: "w", files: [{ path: "d", directory: [{ path: "x", content: "" }, { path: "x", content: "" }] }] }] }).success).toBe(false);
    expect(parse({ workspaces: [{ workspaceId: "w", files: [{ path: "d", directory: [{ path: "x", content: "" }, { path: "x-y", content: "" }, { path: "x/y", content: "" }] }] }] }).success).toBe(false);
  });

  it("refuses an unknown contents mode", () => {
    expect(parse({ workspaces: [{ workspaceId: "w", contents: "managed" }] }).success).toBe(true);
    expect(parse({ workspaces: [{ workspaceId: "w", contents: "locked" }] }).success).toBe(false);
  });

  it("refuses duplicate workspaces and vaults, and invalid workspace ids", () => {
    expect(parse({ workspaces: [{ workspaceId: "w" }, { workspaceId: "w" }] }).success).toBe(false);
    expect(parse({ workspaces: [{ workspaceId: "Upper" }] }).success).toBe(false);
    expect(parse({ vaults: ["a", "a"] }).success).toBe(false);
    expect(parse({ vaults: ["a", "b", "c", "d", "e", "f", "g", "h"] }).success).toBe(false);
  });

  it("enforces the size of one file and the number of files", () => {
    const big = "x".repeat(MAX_TEMPLATE_FILE_BYTES + 1);
    expect(parse({ workspaces: [{ workspaceId: "w", files: [{ path: "big", content: big }] }] }).success).toBe(false);
    expect(parse({ workspaces: [{ workspaceId: "w", files: [{ path: "big", contentBase64: Buffer.from(big).toString("base64") }] }] }).success).toBe(false);
    const many = Array.from({ length: MAX_TEMPLATE_FILES / 2 + 1 }, (_, index) => ({ path: `f${index}`, content: "" }));
    expect(parse({ workspaces: [{ workspaceId: "a", files: [{ path: "d", directory: many }] }, { workspaceId: "b", files: [{ path: "d", directory: many }] }] }).success).toBe(false);
    expect(parse({ workspaces: [{ workspaceId: "a", files: [{ path: "d", directory: many }] }] }).success).toBe(true);
  });

  it("refuses a starter rule that takes over", () => {
    expect(templateRuleInputSchema.safeParse({ scope: "deployment", mode: "required", starter: true }).success).toBe(true);
    expect(templateRuleInputSchema.safeParse({ scope: "deployment", mode: "offered", starter: true }).success).toBe(true);
    expect(templateRuleInputSchema.safeParse({ scope: "deployment", mode: "required", starter: true, takeOver: true }).success).toBe(false);
  });
});
