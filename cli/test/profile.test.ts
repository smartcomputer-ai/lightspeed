import { chmod, mkdir, symlink, writeFile } from "node:fs/promises";
import { join } from "node:path";
import type { EnvironmentView } from "@lightspeed-ai/sdk";
import { describe, expect, it } from "vitest";
import { loadApiSchema } from "../src/commands/api-schema.js";
import { describeEnvironment, type Report } from "../src/commands/profile-import.js";
import { profileCommand } from "../src/commands/profile.js";
import { refOf } from "../src/files/index.js";
import { temporaryHome } from "./deployment.js";
import { Refusal, commandRuntime } from "./command-runtime.js";

type Json = Record<string, unknown>;
const missing = (what: string) => () => { throw new Refusal(404, "notFound", `no ${what}`); };
const STORED = { profileId: "support", displayName: "Support", revision: 4, createdAtMs: 1, updatedAtMs: 2, workspaces: { attached: [{ path: "/files", workspaceId: "files", access: "read" }] } };
const put = { "profiles/put": ({ profile }: Json) => ({ profile: { ...profile as object, revision: 5, createdAtMs: 1, updatedAtMs: 3 } }) };
const writes = (calls: { operation: string }[]) => calls.filter(({ operation }) => /put|create|update|commit/.test(operation)).map(({ operation }) => operation);

it("lists, reads, deletes and exports profiles", async () => {
  const { run, json } = await commandRuntime(profileCommand, { "profiles/list": () => ({ profiles: [STORED] }), "profiles/read": () => ({ profile: STORED }), "profiles/delete": () => ({ profile: STORED }) });
  expect(await run("profiles", "list")).toBe("ID       NAME     REVISION\nsupport  Support  4\n");
  expect(await json("profile", "list")).toEqual([STORED]);
  expect(await run("profile", "read", "support")).toContain("Profile id: support\nDisplay name: Support\nRevision: 4\n");
  expect(await run("profile", "delete", "support")).toBe("Deleted profile support.\n");
  const { revision: _revision, createdAtMs: _created, updatedAtMs: _updated, ...document } = STORED;
  expect(JSON.parse(await run("profile", "export", "support"))).toEqual(document);
  await expect(run("profile", "read", "a/b")).rejects.toThrow("Invalid profile ID");
  const empty = await commandRuntime(profileCommand, { "profiles/list": () => ({}) });
  expect(await empty.run("profile", "list")).toBe("No profiles found.\n");
});

it("lists the revisions of a profile and reads an earlier one", async () => {
  const revisions = [{ revision: 3, displayName: "Support\x1b[2J", description: "Answers", savedAtMs: 3_000 }, { revision: 2, savedAtMs: 2_000 }];
  const { calls, run, json } = await commandRuntime(profileCommand, {
    "profiles/revisions/list": ({ before }) => before ? { revisions: [] } : { revisions, nextBefore: 2 },
    "profiles/read": ({ revision }) => ({ profile: { ...STORED, revision: Number(revision) } }),
  });
  expect(await run("profile", "revision", "list", "support")).toBe(
    "REVISION  TIME                      NAME              DESCRIPTION\n"
    + "3         1970-01-01T00:00:03.000Z  Support\\u{1b}[2J  Answers\n"
    + "2         1970-01-01T00:00:02.000Z  —                 —\n"
    + "Older ones: --before 2\n");
  expect(await run("profiles", "revisions", "list", "support", "--before", "2", "--limit", "5")).toBe("No revisions found.\n");
  expect(calls.at(-1)).toMatchObject({ operation: "profiles/revisions/list", params: { profileId: "support", before: "2", limit: "5" } });
  expect(await json("profile", "revision", "list", "support")).toEqual({ revisions, nextBefore: 2 });
  expect(await json("profile", "read", "support", "--revision", "2")).toMatchObject({ revision: 2 });
  expect(calls.at(-1)).toMatchObject({ operation: "profiles/read", params: { profileId: "support", revision: "2" } });
  await expect(run("profile", "read", "support", "--revision", "last")).rejects.toThrow();
});

describe("a profile document", () => {
  it("is refused with the place of the mistake before anything is sent", async () => {
    const { requests, run, write } = await commandRuntime(profileCommand);
    for (const [document, message] of [
      ["{", "is not valid JSON"], ["3", "The profile is not valid: must be an object."], ["[]", "holds no profile"], ['{"displayName":"x"}', "profileId is missing"], ['{"profileId":"-x"}', 'Invalid profile ID "-x"'],
      ['[{"profileId":"a"},{"profileId":"a"}]', "has profile a twice"], ['[{"profileId":"a"},{"profileId":"b","tools":{"webSerch":{}}}]', "Profile 2 is not valid: tools.webSerch is not a known field."],
      ['{"profileId":"a","subagents":{"maxDepth":"3"}}', "subagents.maxDepth must be a whole number"], ['{"profileId":"a","instructions":{"type":"text","text":"x"}}', "instructions must be text"],
      ['{"profileId":"a","config":{}}', "config is not a known field"], ['{"profileId":"a","environmentUse":{}}', "environmentUse.access is missing"],
      ['{"profileId":"a","provision":{"workspaces":[{"path":"x"}]}}', "The profile's provision is not valid: workspaces.0.linkPath is missing."], ['{"profileId":"a","provision":{"vfs":[]}}', "vfs is not a known field"],
    ] as const) {
      await write("profile.json", document);
      for (const verb of ["import", "check"]) await expect(run("profile", verb, "profile.json"), document).rejects.toThrow(message);
    }
    await expect(run("profile", "import", "missing.json")).rejects.toThrow("names no file and is not valid JSON");
    expect(requests()).toBe(0);
  });

  it("creates and updates profiles, one or a list", async () => {
    const { calls, run, runWith, json } = await commandRuntime(profileCommand, { ...put, "profiles/read": ({ profileId }) => profileId === "support" ? { profile: STORED } : missing("profile")() });
    expect(await json("profile", "import", '{"profileId":"review"}')).toMatchObject({ profileId: "review", revision: 5 });
    expect(calls.at(-1)).toMatchObject({ operation: "profiles/put", params: { profile: { profileId: "review" } } });
    const { out } = await runWith({ stdin: '[{"profileId":"support","displayName":"New"},{"profileId":"b"}]' }, "profile", "import", "-", "--json");
    expect(JSON.parse(out)).toMatchObject([{ profileId: "support" }, { profileId: "b" }]);
    expect(calls.filter(({ operation }) => operation === "profiles/put").map(({ params }) => params.expectedRevision)).toEqual([undefined, 4, undefined]);
    expect(await run("profile", "import", '{"profileId":"b"}')).toBe("Imported 1 profile(s).\nID  NAME  REVISION\nb   —     5\n");
  });

  it("leaves a profile alone that says the same in other words", async () => {
    const { calls, json } = await commandRuntime(profileCommand, { ...put, "profiles/read": () => ({ profile: STORED }), "vfs/workspaces/read": () => ({ workspace: {} }) });
    const same = { $schema: "x", profileId: "support", displayName: "Support", description: null, metadata: {}, model: null, tools: { timers: false }, workspaces: { ...STORED.workspaces, skills: false } };
    expect(await json("profile", "import", JSON.stringify(same))).toMatchObject({ revision: 4 });
    expect(writes(calls)).toEqual([]);
    // An empty web search turns it on, so it is not the same as none.
    await json("profile", "import", JSON.stringify({ ...same, tools: { webSearch: {} } }));
    expect(writes(calls)).toEqual(["profiles/put"]);
  });

  it("writes no profile while one of them refers to something that does not exist", async () => {
    const { calls, run } = await commandRuntime(profileCommand, { ...put, "profiles/read": missing("profile"), "mcp/servers/read": missing("server") });
    const document = JSON.stringify([{ profileId: "a" }, { profileId: "b", mcpServers: ["linear"] }]);
    await expect(run("profile", "import", document)).rejects.toThrow("No profile was written. The check found 1 error(s).");
    expect(writes(calls)).toEqual([]);
    await run("profile", "import", document, "--no-check");
    expect(writes(calls)).toEqual(["profiles/put", "profiles/put"]);
  });
});

describe("local folders", () => {
  async function folders(answers = {}) {
    const { dir } = await temporaryHome();
    await mkdir(join(dir, "files"));
    await writeFile(join(dir, "files", "hello.txt"), "hello");
    const ref = refOf("hello");
    const runtime = await commandRuntime(profileCommand, {
      ...put, "profiles/read": missing("profile"), "blobs/has": () => ({ blobs: [{ blobRef: ref, exists: false }] }), "blobs/put": () => ({ blobs: [{ blobRef: ref, bytes: 5 }] }),
      "vfs/snapshots/commit": () => ({ snapshotRef: "sha256:new", files: 1, bytes: 5 }), "vfs/snapshots/read": () => ({}), "vfs/workspaces/read": missing("workspace"), "vfs/workspaces/create": () => ({ workspace: {} }), "vfs/workspaces/update": () => ({ workspace: {} }), ...answers,
    });
    const document = async (folders: Json[], attached: Json[] = []) => {
      const path = join(dir, "profile.json");
      await writeFile(path, JSON.stringify({ profileId: "support", provision: { workspaces: folders, validate: { workspaces: false } }, workspaces: { skills: true, attached } }));
      return path;
    };
    const attached = () => (runtime.calls.at(-1)!.params as { profile: typeof STORED }).profile.workspaces.attached;
    return { ...runtime, dir, document, attached };
  }

  it("become workspaces that the profile attaches, and the profile comes last", async () => {
    const { calls, run, document, attached } = await folders();
    await run("profile", "import", await document([{ path: "files", linkPath: "/work space" }]));
    expect(writes(calls)).toEqual(["blobs/put", "vfs/snapshots/commit", "vfs/workspaces/create", "profiles/put"]);
    expect(calls.find(({ operation }) => operation === "vfs/workspaces/create")!.params).toEqual({ workspaceId: "profile_support_work_space", snapshotRef: "sha256:new" });
    expect(attached()).toEqual([{ path: "/work space", access: "edit", workspaceId: "profile_support_work_space" }]);
    expect(calls.at(-1)!.params.profile).not.toHaveProperty("provision");
  });

  it("move an existing workspace on from the revision that was read, and keep its access", async () => {
    let head = "sha256:old";
    const { calls, run, document, attached } = await folders({ "vfs/workspaces/read": () => ({ workspace: { headSnapshotRef: head, revision: 3 } }) });
    const path = await document([{ path: "files", linkPath: "/files" }], [{ path: "/files", workspaceId: "own", access: "read" }]);
    await run("profile", "import", path);
    expect(calls.find(({ operation }) => operation === "vfs/workspaces/update")!.params).toEqual({ workspaceId: "own", expectedRevision: 3, snapshotRef: "sha256:new" });
    expect(attached()).toEqual([{ path: "/files", access: "read", workspaceId: "own" }]);
    head = "sha256:new";
    calls.length = 0;
    await run("profile", "import", path);
    expect(writes(calls)).not.toContain("vfs/workspaces/update");
  });

  it("need no workspaces section, and do not go together with an environment", async () => {
    const { run, dir, attached } = await folders();
    const provision = { workspaces: [{ path: "files", linkPath: "/files" }] };
    const file = join(dir, "profile.json");
    await writeFile(file, JSON.stringify({ profileId: "support", provision }));
    await run("profile", "import", file, "--no-check");
    expect(attached()).toEqual([{ path: "/files", access: "edit", workspaceId: "profile_support_files" }]);
    await writeFile(file, JSON.stringify({ profileId: "support", provision, environmentUse: { access: "read" } }));
    const checked = await run("profile", "check", file).catch((error: Error) => error.message);
    expect(checked).toContain("The check found 1 error(s).");
  });

  it("never share a workspace, whose files they would replace", async () => {
    const { calls, run, dir, document } = await folders();
    await mkdir(join(dir, "other"));
    const two = await document([{ path: "files", linkPath: "/docs/x" }, { path: "other", linkPath: "/docs_x" }]);
    for (const command of ["import", "check"]) await expect(run("profile", command, two)).rejects.toThrow("would both become the workspace profile_support_docs_x");
    await expect(run("profile", "import", await document([{ path: "", linkPath: "/a" }]))).rejects.toThrow("empty path");
    expect(calls).toEqual([]);
  });

  it("say what they leave out", async () => {
    const { runWith, dir, document } = await folders();
    await symlink("hello.txt", join(dir, "files", "SKILL.md"));
    const { out, err } = await runWith({}, "profile", "import", await document([{ path: "files", linkPath: "/files" }]));
    expect(out + err).toContain("files/SKILL.md: skipping symlink");
  });

  it("are all checked before the first upload", async () => {
    const { calls, run, dir, document } = await folders();
    await symlink(join(dir, "files"), join(dir, "link"));
    await mkdir(join(dir, "locked"));
    await chmod(join(dir, "locked"), 0);
    const bad = [{ path: "missing", linkPath: "/a" }, { path: "link", linkPath: "/b" }, { path: "profile.json", linkPath: "/c" }, { path: "files", linkPath: "/a" }, { path: "locked", linkPath: "/d" }];
    await expect(run("profile", "import", await document([{ path: "files", linkPath: "/files" }, ...bad]))).rejects.toThrow("No profile was written. The check found 5 error(s).");
    await chmod(join(dir, "locked"), 0o700);
    await expect(run("profile", "check", await document(bad.slice(0, 1)))).rejects.toThrow("The check found 1 error(s).");
    await expect(run("profile", "import", '{"profileId":"a","environmentUse":{"access":"read"},"provision":{"workspaces":[{"path":"/","linkPath":"/a"}]}}')).rejects.toThrow("No profile was written.");
    expect(calls).toEqual([]);
  });
});

describe("checking what a profile refers to", () => {
  it("reports as text or JSON, and skips what the document says to skip", async () => {
    const answers = { "mcp/servers/read": missing("server"), "vfs/workspaces/read": missing("workspace") };
    const { calls, run, runWith } = await commandRuntime(profileCommand, answers);
    expect(await run("profile", "check", '{"profileId":"a"}')).toBe("Profile validation passed.\n");
    const profile = { profileId: "a", mcpServers: ["linear"], workspaces: { attached: [{ path: "/a", access: "read", workspaceId: "gone" }] }, environment: { directory: "shop" } };
    await expect(run("profile", "check", JSON.stringify(profile))).rejects.toThrow("The check found 2 error(s).");
    expect(calls.map(({ operation }) => operation)).toEqual(["vfs/workspaces/read", "mcp/servers/read"]);
    const skipped = await runWith({}, "profile", "check", "--json", JSON.stringify({ ...profile, provision: { validate: { mcpServers: false, workspaces: false } } }));
    expect(JSON.parse(skipped.out)).toEqual({ valid: true, notes: [], warnings: [], errors: [] });
  });

  it("looks at the environment it names", async () => {
    const { runWith } = await commandRuntime(profileCommand, {
      "environments/providers/list": () => ({ providers: [] }),
      "environments/read": ({ environmentId }) => ({ environment: { environmentId, state: "open", status: "paused", source: { type: "provisioned", providerId: "incus", templateId: "linux" } } }),
    });
    const document = [{ profileId: "a", environment: { environmentId: "devbox" }, environmentUse: { access: "edit" } }];
    expect(await runWith({}, "profile", "check", JSON.stringify(document))).toEqual({
      out: "Profile validation passed.\n", err: "note: profile a: environment devbox is paused; it wakes on use\nwarning: profile a: environment devbox: provider incus is not available to this universe\n",
    });
  });

  it("knows what each state of an environment means for a session", () => {
    const external = { type: "external", endpoint: "wss://e" };
    const registered = (identityMode: string) => ({ type: "registered", identityMode, connected: false, connectionChangedAtMs: 0, lastSeenAtMs: 0, registrationKeyId: "k" });
    const provisioned = { type: "provisioned", providerId: "incus", templateId: "linux" };
    const kinds = ([state, status, source]: readonly [string, string, object]) => {
      const report: Report = { notes: [], warnings: [], errors: [] };
      describeEnvironment({ environmentId: "e", state, status, source } as EnvironmentView, new Set(["incus"]), report);
      return [report.notes.length, report.warnings.length, report.errors.length];
    };
    expect(([
      ["open", "ready", provisioned], ["open", "stopped", provisioned], ["open", "unknown", provisioned], ["provisioning", "provisioning", provisioned], ["closed", "closed", provisioned], ["failed", "failed", external],
      ["open", "away", registered("persistent")], ["open", "ready", external],
    ] as const).map(kinds)).toEqual([[0, 0, 0], [1, 0, 0], [0, 1, 0], [0, 1, 0], [0, 0, 1], [0, 1, 1], [0, 1, 0], [0, 1, 0]]);
  });
});

it("compares documents by what they mean", async () => {
  const { canonical } = await loadApiSchema();
  const meaning = (value: unknown) => canonical(value, { $ref: "AgentProfileInput" });
  expect(meaning({ displayName: null, metadata: {}, unknown: 1, workspaces: { attached: [] }, tools: { webFetch: false, webSearch: {} }, environmentUse: null })).toEqual({ workspaces: {}, tools: { webSearch: {} } });
  expect(meaning({ metadata: { a: "" }, instructions: "", environmentUse: { access: "read", skills: false } })).toEqual({ metadata: { a: "" }, instructions: "", environmentUse: { access: "read" } });
});
