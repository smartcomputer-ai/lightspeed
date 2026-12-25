import { expect, it } from "vitest";
import { credentialCommand } from "../src/commands/credential.js";
import { credentialView, GITHUB_APP, OPENAI, SHARED, commandRuntime, UNIVERSE, universeVaults } from "./command-runtime.js";

const put = (created: boolean, secretReplaced: boolean) => () => ({ credential: credentialView({ displayName: "Tracker" }), created, secretReplaced });

it("declares a credential with exactly the settings given", async () => {
  const { calls, runWith } = await commandRuntime(credentialCommand, { "credentials/put": put(false, true) });
  const env = { TRACKER: "tracker-secret" };
  const { out } = await runWith({ env }, "credential", "put", "tracker-token", "--secret-env", "TRACKER", "--display-name", "Tracker", "--audience", "https://tracker.example.com/mcp", "--dry-run");
  expect(out).toMatch(/^Would replace the credential's secret\.\nCredential id: tracker-token\n/);
  expect(out).not.toContain("tracker-secret");
  expect(calls).toEqual([{ operation: "credentials/put", params: {
    vault: UNIVERSE, credentialId: "tracker-token", exposure: "brokered", secret: "tracker-secret", displayName: "Tracker", audience: "https://tracker.example.com/mcp", dryRun: true,
  } }]);

  await runWith({ env }, "credentials", "put", "tracker-token", "--secret-env", "TRACKER", "--retrievable", "--provider-id", "tracker", "--subject-hint", "ci",
    "--scope", "read", "--scope", "write", "--expires-at-ms", "99");
  expect(calls.at(-1)!.params).toEqual({
    vault: UNIVERSE, credentialId: "tracker-token", exposure: "retrievable", secret: "tracker-secret", providerId: "tracker", subjectHint: "ci", scopes: ["read", "write"], expiresAtMs: 99,
  });
});

it("says what a declaration did or would do", async () => {
  for (const [created, replaced, done, planned] of [
    [true, false, "Credential created.", "Would create the credential."],
    [false, true, "Credential now holds the supplied secret.", "Would replace the credential's secret."],
    [false, false, "Credential is as declared.", "Would not replace the credential's secret."],
  ] as const) {
    const { runWith } = await commandRuntime(credentialCommand, { "credentials/put": put(created, replaced) });
    const args = ["credential", "put", "tracker-token", "--secret-stdin"];
    expect((await runWith({ stdin: "s" }, ...args)).out.split("\n")[0]).toBe(done);
    expect((await runWith({ stdin: "s" }, ...args, "--dry-run")).out.split("\n")[0]).toBe(planned);
  }
});

it("replaces only the secret, and does not keep the old one's expiry", async () => {
  const settings = { displayName: "Tracker", subjectHint: "ci", scopes: ["read"], audience: "https://tracker.example.com/mcp", metadata: { owner: "ops" } };
  const { calls, runWith } = await commandRuntime(credentialCommand, {
    "credentials/read": () => ({ credential: credentialView({ ...settings, expiresAtMs: 99 }) }), "credentials/put": put(false, true),
  });
  const { out } = await runWith({ stdin: "new-secret\n" }, "credential", "replace", "tracker-token", "--secret-stdin", "--json");
  expect(JSON.parse(out)).toMatchObject({ secretReplaced: true, credential: { credentialId: "tracker-token" } });
  expect(calls.map(({ operation }) => operation)).toEqual(["credentials/read", "credentials/put"]);
  expect(calls[1]!.params).toEqual({ vault: UNIVERSE, credentialId: "tracker-token", providerId: "static", exposure: "brokered", secret: "new-secret", ...settings });
});

it("reads a secret of any form from one source", async () => {
  const { calls, runWith, write } = await commandRuntime(credentialCommand, { "credentials/put": put(true, false) });
  const secret = async (options: Parameters<typeof runWith>[0], ...source: string[]) => {
    await runWith(options, "credential", "put", "key", ...source);
    return calls.at(-1)!.params.secret;
  };
  await write("key", "-----BEGIN KEY-----\nabc\n-----END KEY-----\n");
  expect(await secret({}, "--secret-file", "key")).toBe("-----BEGIN KEY-----\nabc\n-----END KEY-----");
  expect(await secret({ env: { KEY: " as it is\n" } }, "--secret-env", "KEY")).toBe(" as it is\n");
  expect(await secret({ stdin: "\n pässword \n" }, "--secret-stdin")).toBe("pässword");
});

it("refuses a missing, empty or doubled secret source before it sends anything", async () => {
  const { requests, runWith, write } = await commandRuntime(credentialCommand);
  await write("blank", " \n");
  await write("binary", Buffer.from([0xff, 0xfe, 0x00]));
  for (const command of ["put", "replace"]) {
    const attempt = (...source: string[]) => runWith({ env: { EMPTY: "", TOKEN: "token" } }, "credential", command, "cred", ...source);
    await expect(attempt()).rejects.toThrow("--secret-env, --secret-file or --secret-stdin");
    await expect(attempt("--secret-env", "UNSET")).rejects.toThrow("UNSET is not set.");
    await expect(attempt("--secret-env", "EMPTY")).rejects.toThrow("The secret is empty.");
    await expect(attempt("--secret-file", "blank")).rejects.toThrow("The secret is empty.");
    await expect(attempt("--secret-file", "binary")).rejects.toThrow("not UTF-8");
    await expect(attempt("--secret-stdin")).rejects.toThrow("The secret is empty.");
    await expect(attempt("--secret-env", "TOKEN", "--secret-stdin")).rejects.toMatchObject({ code: "commander.conflictingOption" });
    // A secret is never an argument, where other processes and the shell's history would see it.
    await expect(attempt("--secret", "plaintext")).rejects.toMatchObject({ code: "commander.unknownOption" });
  }
  expect(requests()).toBe(0);
});

it("says when a token credential has no secret, and how to set it", async () => {
  const unset = credentialView({ hasSecret: false });
  const { run } = await commandRuntime(credentialCommand, {
    "credentials/read": () => ({ credential: unset }),
    "credentials/list": () => ({ credentials: [unset, credentialView({ credentialId: "set" }), credentialView({ credentialId: "repos", providerKind: "gitHubApp", hasSecret: false })] }),
  });
  expect(await run("credential", "read", "tracker-token")).toContain("set in the UI or with `lightspeed credential replace tracker-token`.\n");
  expect(await run("credential", "read", "tracker-token", "--vault", "research-shared")).toContain("with `lightspeed credential replace tracker-token --vault research-shared`.\n");
  expect(await run("credential", "list")).toBe([
    "ID             NAME  KIND         STATUS              SUBJECT",
    "tracker-token  —     staticToken  active (no secret)  —",
    "set            —     staticToken  active              —",
    "repos          —     gitHubApp    active              —", "",
  ].join("\n"));
});

it("works in a shared vault with --vault anywhere, and in the universe's own vault otherwise", async () => {
  const { calls, run, runWith } = await commandRuntime(credentialCommand, {
    "credentials/list": () => ({ credentials: [] }), "credentials/revoke": () => ({ credential: credentialView({ status: "revoked" }) }), "vaults/list": () => universeVaults({}, {}),
  });
  expect(await run("credential", "--vault", "research shared", "list", "--status", "needs-reauth")).toBe("No credentials found.\n");
  expect(calls).toEqual([{ operation: "credentials/list", params: { vault: "research shared", status: "needsReauth" } }]);
  // A shared vault needs no universe.
  await runWith({ env: { LIGHTSPEED_UNIVERSE: undefined } }, "credential", "revoke", "tracker-token", "--vault", SHARED);
  expect(calls.at(-1)).toEqual({ operation: "credentials/revoke", params: { vault: SHARED, credentialId: "tracker-token" } });
  await expect(runWith({ env: { LIGHTSPEED_UNIVERSE: undefined } }, "credential", "list")).rejects.toThrow("pass --vault for a shared vault");
  // An unset shell variable must not address another vault or credential.
  await expect(run("credential", "list", "--vault", "")).rejects.toMatchObject({ code: "commander.invalidArgument" });
  await expect(run("credential", "revoke", "")).rejects.toMatchObject({ code: "commander.invalidArgument" });

  // A universe's own vault has its UUID, which the vault list gives for a handle.
  await run("--universe", "research", "credential", "list");
  expect(calls.slice(-2)).toEqual([{ operation: "vaults/list", universe: "research", params: {} }, { operation: "credentials/list", params: { vault: UNIVERSE } }]);
});

it("lists the credentials of attached vaults with the vault of each", async () => {
  const { calls, run, json, requests } = await commandRuntime(credentialCommand, {
    "vaults/list": () => universeVaults({ credentials: [credentialView({ credentialId: "own", status: "revoked" })] }, { credentials: [credentialView({ vault: SHARED })] }),
  });
  const table = await run("credential", "list", "--include-attached");
  expect(table).toMatch(/^ID .*  VAULT$/m);
  expect(table).toMatch(/^own .*  \(own\)$/m);
  expect(table).toMatch(/^tracker-token .*  research-shared$/m);
  expect(await json("credential", "list", "--include-attached", "--status", "active")).toEqual({ credentials: [credentialView({ vault: SHARED })] });
  expect(calls.every(({ operation }) => operation === "vaults/list")).toBe(true);
  const before = requests();
  await expect(run("credential", "list", "--include-attached", "--vault", "research-shared")).rejects.toThrow("Leave out --vault");
  expect(requests()).toBe(before);
});

it("manages GitHub Apps, and leaves model providers alone", async () => {
  const { calls, run, json, write } = await commandRuntime(credentialCommand, {
    "providers/create": () => ({ provider: GITHUB_APP }), "providers/list": () => ({ providers: [GITHUB_APP, OPENAI] }),
    "providers/read": ({ providerId }) => ({ provider: providerId === "github" ? GITHUB_APP : OPENAI }), "providers/delete": () => ({ provider: GITHUB_APP }),
  });
  await write("app.pem", "private-key\n");
  await expect(run("credential", "github", "app", "create", "--app-id", "1")).rejects.toThrow("--private-key-file, --private-key-env or --private-key-stdin");
  expect(calls).toEqual([]);
  await run("credential", "github", "app", "create", "--id", "github", "--app-id", "1", "--private-key-file", "app.pem");
  expect(calls.at(-1)).toEqual({ operation: "providers/create", params: { vault: UNIVERSE, providerId: "github", config: { type: "githubApp", appId: "1" }, secret: "private-key\n" } });
  expect(await json("credential", "github", "app", "list")).toEqual([GITHUB_APP]);
  expect(await run("credential", "github", "app", "read", "github")).toContain("Provider id: github\n");
  expect(await run("credential", "github", "app", "delete", "github", "--vault", "research-shared")).toBe("Deleted GitHub App github.\n");
  const before = calls.length;
  await expect(run("credential", "github", "app", "delete", "model:openai")).rejects.toThrow("model:openai is not a GitHub App.");
  expect(calls.slice(before).map(({ operation }) => operation)).toEqual(["providers/read"]);
});

it("connects a GitHub installation as a credential", async () => {
  const { calls, run } = await commandRuntime(credentialCommand, {
    "providers/installations/list": () => ({ installations: [{ installationId: 7, accountLogin: "research", repositorySelection: "all" }] }),
    "providers/installations/connect": () => ({ credential: credentialView({ credentialId: "repos", providerKind: "gitHubApp", hasSecret: false }) }),
  });
  expect(await run("credential", "github", "installation", "list", "--app", "github")).toBe("ID  ACCOUNT   REPOSITORIES\n7   research  all\n");
  const connected = await run("credential", "github", "installation", "connect", "--app", "github", "--installation-id", "7", "--credential-id", "repos", "--retrievable");
  expect(connected).not.toContain("No secret yet");
  expect(calls.at(-1)!.params).toEqual({ vault: UNIVERSE, providerId: "github", exposure: "retrievable", installationId: 7, credentialId: "repos" });
});

it("sends whoever wants to sign in to the Platform, without a request", async () => {
  const { requests, run } = await commandRuntime(credentialCommand);
  for (const args of [[], ["client1", "--no-wait", "--json"], ["mcp:crm", "--vault", "research-shared"]]) {
    await expect(run("credential", "login", ...args)).rejects.toThrow("Sign-in happens in the Platform: open Credentials in the web app.");
  }
  expect(requests()).toBe(0);
});
