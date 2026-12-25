import { Command, Option } from "commander";
import type { CredentialPutResponse, CredentialStatus, CredentialView, LightspeedClient } from "@lightspeed-ai/sdk";
import type { ConnectionOptions } from "../connection.js";
import { CliError, escapeControls, printJson, printLine, printRecord, printTable, UsageError, type Host } from "../output.js";
import { camelCase, readSecretText, signInElsewhere } from "./flags.js";
import { id } from "./resource.js";
import { repeated, secretOptions, subcommand, wantsJson, wholeNumber, type SecretSource } from "./shared.js";
import { openAttachedVaults, openVault, type VaultScope } from "./vault-scope.js";

interface PutOptions extends SecretSource {
  providerId?: string;
  displayName?: string;
  subjectHint?: string;
  scope?: string[];
  audience?: string;
  expiresAtMs?: number;
  retrievable?: boolean;
  dryRun?: boolean;
}

interface AppOptions {
  id?: string;
  appId: string;
  privateKeyFile?: string;
  privateKeyEnv?: string;
  privateKeyStdin?: boolean;
  apiBaseUrl?: string;
  displayName?: string;
}

interface InstallationOptions {
  app: string;
  account?: string;
  installationId?: number;
  credentialId?: string;
  displayName?: string;
  retrievable?: boolean;
}

export function credentialCommand(globals: () => ConnectionOptions, host: Host = process): Command {
  const credential = new Command("credential").alias("credentials").description("Manage reusable external credentials and GitHub Apps")
    .option("--vault <handle>", "Work in this shared vault, by handle or UUID, instead of the selected universe's own vault. Through Platform this needs a Platform Admin", id);
  const { stdout } = host;
  const sharedVault = () => credential.opts<{ vault?: string }>().vault;
  const open = () => openVault(globals, sharedVault(), host);
  const print = (response: { credential: CredentialView }, command: Command, heading?: string) => {
    if (wantsJson(command)) return printJson(response, stdout);
    if (heading !== undefined) printLine(heading, stdout);
    printRecord(response.credential, stdout);
    if (lacksSecret(response.credential)) printLine(escapeControls(noSecretNotice(response.credential.credentialId, sharedVault())), stdout);
  };

  secretOptions(subcommand(credential, "put", "Declare a token credential: afterwards the credential of this id exists with these settings and holds exactly this secret. Repeating the command changes nothing; settings left out are cleared"))
    .argument("<credential-id>", "The credential's id", id)
    .option("--provider-id <id>", 'Provider recorded on the credential; "static" when omitted. Cannot be changed afterwards')
    .option("--display-name <name>", "Name shown to people")
    .option("--subject-hint <text>", "Whom the credential stands for, such as an account or user name")
    .option("--scope <scope>", "Scope to record (repeatable)", repeated)
    .option("--audience <url>", "Audience the credential is bound to; for MCP, the server URL")
    .option("--expires-at-ms <time>", "When the secret expires, in Unix milliseconds", wholeNumber)
    .option("--retrievable", "Let the plain secret be bound into environments and leased to trusted services. Without it the secret stays inside the runtime. Cannot be changed afterwards")
    .option("--dry-run", "Report what would change without changing it")
    .action(async (credentialId: string, options: PutOptions, command: Command) => {
      const { providerId, displayName, subjectHint, scope: scopes, audience, expiresAtMs, retrievable, dryRun } = options;
      const secret = await requireSecret(options, host);
      const { client, vault } = await open();
      const response = await client.putCredential(vault, credentialId, {
        providerId, exposure: exposure(retrievable), secret, displayName, subjectHint, scopes, audience, expiresAtMs, dryRun,
      });
      print(response, command, putOutcome(response, dryRun));
    });

  secretOptions(subcommand(credential, "replace", "Set or replace the secret of a token credential. Its id, its settings and everything that refers to it stay"))
    .argument("<credential-id>", "The token credential", id)
    .option("--expires-at-ms <time>", "When the new secret expires, in Unix milliseconds. The old secret's expiry is not kept", wholeNumber)
    .action(async (credentialId: string, options: SecretSource & { expiresAtMs?: number }, command: Command) => {
      const secret = await requireSecret(options, host);
      const { client, vault } = await open();
      const { providerId, exposure, displayName, subjectHint, scopes, audience, metadata } = (await client.readCredential(vault, credentialId)).credential;
      print(await client.putCredential(vault, credentialId, {
        providerId, exposure, secret, displayName, subjectHint, scopes, audience, metadata, expiresAtMs: options.expiresAtMs,
      }), command);
    });

  subcommand(credential, "list", "List credentials")
    .addOption(new Option("--status <status>", "Only credentials in this state").choices(["active", "needs-reauth", "revoked", "failed"]))
    .option("--include-attached", "Also list the credentials of the shared vaults that the universe uses, after its own")
    .action(async (options: { status?: string; includeAttached?: boolean }, command: Command) => {
      const status = options.status && camelCase(options.status) as CredentialStatus;
      let credentials: CredentialView[];
      let names: Map<string, string> | undefined;
      if (options.includeAttached) {
        const attached = await openAttachedVaults(globals, sharedVault(), host);
        credentials = attached.vaults.flatMap(vault => vault.credentials ?? []).filter(item => !status || item.status === status);
        ({ names } = attached);
      } else {
        const { client, vault } = await open();
        ({ credentials = [] } = await client.listCredentials(vault, { status: status || undefined }));
      }
      if (wantsJson(command)) return printJson({ credentials }, stdout);
      printTable(credentials.map(item => ({
        ...item, status: item.status + (lacksSecret(item) ? " (no secret)" : ""), vault: names?.get(item.vault) ?? item.vault,
      })), [
        ["credentialId", "ID"], ["displayName", "NAME"], ["providerKind", "KIND"], ["status", "STATUS"], ["subjectHint", "SUBJECT"],
        ...names ? [["vault", "VAULT"] as const] : [],
      ], "No credentials found.", stdout);
    });

  subcommand(credential, "read", "Read a credential's settings and state, never its secret")
    .argument("<credential-id>", "The credential", id)
    .action(async (credentialId: string, _options: unknown, command: Command) => {
      const { client, vault } = await open();
      print(await client.readCredential(vault, credentialId), command);
    });

  subcommand(credential, "revoke", "Revoke a credential")
    .argument("<credential-id>", "The credential", id)
    .action(async (credentialId: string, _options: unknown, command: Command) => {
      const { client, vault } = await open();
      print(await client.revokeCredential(vault, credentialId), command);
    });

  signInElsewhere(credential, "Sign-in happens in the Platform: open Credentials in the web app.");
  credential.addCommand(githubCommand(open, print, host));
  return credential;
}

function githubCommand(open: () => Promise<VaultScope>, print: (response: { credential: CredentialView }, command: Command) => void, host: Host): Command {
  const { stdout } = host;
  const github = new Command("github").description("Manage GitHub Apps and the credentials of their installations");
  const app = github.command("app").description("Manage GitHub Apps");

  subcommand(app, "create", "Register a GitHub App with its private key, which is stored encrypted")
    .option("--id <id>", "Id of the new provider; generated when omitted")
    .requiredOption("--app-id <id>", "GitHub's numeric id of the App, from its settings page")
    .addOption(new Option("--private-key-file <path>", "Read the PEM private key from this file").conflicts(["privateKeyEnv", "privateKeyStdin"]))
    .addOption(new Option("--private-key-env <variable>", "Read the PEM private key from this environment variable").conflicts("privateKeyStdin"))
    .option("--private-key-stdin", "Read the PEM private key from standard input")
    .option("--api-base-url <url>", "REST API address of a GitHub Enterprise Server")
    .option("--display-name <name>", "Name shown to people")
    .action(async (options: AppOptions, command: Command) => {
      const { id: providerId, appId, privateKeyFile: file, privateKeyEnv: env, privateKeyStdin: stdin, apiBaseUrl, displayName } = options;
      const secret = await readSecretText({ file, env, stdin }, "private key", host, true);
      if (secret === undefined) throw new UsageError("Say where the private key comes from: --private-key-file, --private-key-env or --private-key-stdin.");
      const { client, vault } = await open();
      const response = await client.createProvider(vault, { providerId, displayName, config: { type: "githubApp", appId, apiBaseUrl }, secret });
      if (wantsJson(command)) printJson(response, stdout);
      else printRecord(response.provider, stdout);
    });

  subcommand(app, "list", "List the registered GitHub Apps")
    .action(async (_options: unknown, command: Command) => {
      const { client, vault } = await open();
      const apps = ((await client.listProviders(vault)).providers ?? []).filter(({ config }) => config.type === "githubApp");
      if (wantsJson(command)) printJson(apps, stdout);
      else printTable(apps, [["providerId", "ID"], ["displayName", "NAME"], ["status", "STATUS"]], "No GitHub Apps configured.", stdout);
    });

  subcommand(app, "read", "Read a registered GitHub App")
    .argument("<provider-id>", "The GitHub App", id)
    .action(async (providerId: string, _options: unknown, command: Command) => {
      const { client, vault } = await open();
      await requireGithubApp(client, vault, providerId);
      const response = await client.readProvider(vault, providerId);
      if (wantsJson(command)) printJson(response, stdout);
      else printRecord(response.provider, stdout);
    });

  subcommand(app, "delete", "Delete a registered GitHub App and its private key")
    .argument("<provider-id>", "The GitHub App", id)
    .action(async (providerId: string, _options: unknown, command: Command) => {
      const { client, vault } = await open();
      await requireGithubApp(client, vault, providerId);
      const response = await client.deleteProvider(vault, providerId);
      if (wantsJson(command)) printJson(response, stdout);
      else printLine(escapeControls(`Deleted GitHub App ${response.provider.providerId}.`), stdout);
    });

  const installation = github.command("installation").description("Manage the installations of a GitHub App and their credentials");

  subcommand(installation, "list", "List the App's installations, live from GitHub")
    .requiredOption("--app <provider-id>", "The GitHub App", id)
    .action(async ({ app }: { app: string }, command: Command) => {
      const { client, vault } = await open();
      const response = await client.listProviderInstallations(vault, app);
      if (wantsJson(command)) return printJson(response, stdout);
      printTable(response.installations ?? [], [["installationId", "ID"], ["accountLogin", "ACCOUNT"], ["repositorySelection", "REPOSITORIES"]],
        "No GitHub installations found.", stdout);
    });

  subcommand(installation, "connect", "Connect an installation as a credential, whose short-lived tokens are made on demand")
    .requiredOption("--app <provider-id>", "The GitHub App", id)
    .option("--account <login>", "User or organization that the App is installed on. Without it or --installation-id, the App's only installation is connected")
    .option("--installation-id <id>", "Id of the installation, from `installation list`", wholeNumber)
    .option("--credential-id <id>", "Id of the new credential; generated when omitted")
    .option("--display-name <name>", "Name shown to people")
    .option("--retrievable", "Let the tokens be bound into environments and leased to trusted services. Cannot be changed afterwards")
    .action(async ({ app, account, installationId, credentialId, displayName, retrievable }: InstallationOptions, command: Command) => {
      const { client, vault } = await open();
      print(await client.connectProviderInstallation(vault, app, { exposure: exposure(retrievable), installationId, account, credentialId, displayName }), command);
    });

  return github;
}

/** A provider id may also name a model provider, which these commands must not touch. */
async function requireGithubApp(client: LightspeedClient, vault: string, providerId: string): Promise<void> {
  const { provider } = await client.readProvider(vault, providerId);
  if (provider.config.type !== "githubApp") throw new CliError(`${providerId} is not a GitHub App.`);
}

async function requireSecret({ secretEnv: env, secretFile: file, secretStdin: stdin }: SecretSource, host: Host): Promise<string> {
  const secret = await readSecretText({ env, file, stdin }, "secret", host);
  if (secret === undefined) throw new UsageError("Say where the secret comes from: --secret-env, --secret-file or --secret-stdin.");
  return secret;
}

function exposure(retrievable = false) {
  return retrievable ? "retrievable" : "brokered";
}

function putOutcome({ created, secretReplaced }: CredentialPutResponse, dryRun = false): string {
  if (created) return dryRun ? "Would create the credential." : "Credential created.";
  if (secretReplaced) return dryRun ? "Would replace the credential's secret." : "Credential now holds the supplied secret.";
  return dryRun ? "Would not replace the credential's secret." : "Credential is as declared.";
}

/** A token credential can exist before its secret. The other kinds get theirs on demand. */
function lacksSecret({ providerKind, hasSecret }: CredentialView): boolean {
  return providerKind === "staticToken" && !hasSecret;
}

function noSecretNotice(credentialId: string, sharedVault: string | undefined): string {
  const [where, vault] = sharedVault === undefined ? ["in the UI or ", ""] : ["", ` --vault ${sharedVault}`];
  return `No secret yet: anything using this credential fails until one is set ${where}with \`lightspeed credential replace ${credentialId}${vault}\`.`;
}
