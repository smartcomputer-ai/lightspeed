import { Argument, Command, InvalidArgumentError, Option } from "commander";
import type {
  CredentialProviderConfigInput, CredentialProviderPutResponse, CredentialProviderView, LightspeedClient, ModelConfig, ModelDefaultSlot, ModelDefaultsResponse, ModelOperation,
} from "@lightspeed-ai/sdk";
import type { ConnectionOptions } from "../connection.js";
import { CliError, escapeControls, printJson, printLine, printRecord, printTable, UsageError, type Host } from "../output.js";
import { callCommand, OPERATIONS } from "./model-call.js";
import { camelCase, onOrOff, readSecretText, requestHeaders } from "./flags.js";
import { id } from "./resource.js";
import { openUniverse, repeated, subcommand, wantsJson, wholeNumber } from "./shared.js";
import { openAttachedVaults, openVault } from "./vault-scope.js";

interface ProviderOptions {
  apiKeyFile?: string;
  apiKeyEnv?: string;
  apiKeyStdin?: boolean;
  /** False with `--no-auth`. */
  auth: boolean;
  clearSecret?: boolean;
  credential?: string;
  audience?: string;
  baseUrl?: string;
  apiKind?: string[];
  header?: string[];
  headerCredential?: string[];
  displayName?: string;
  bindable?: boolean;
  dryRun?: boolean;
}

export function modelCommand(globals: () => ConnectionOptions, host: Host = process): Command {
  const model = new Command("model").alias("models").description("Discover models and configure model providers");
  const { stdout, stderr } = host;

  subcommand(model, "list", "List the models that the universe's providers offer")
    .option("--all", "Include models that the catalog marks hidden")
    .addOption(new Option("--operation <operation>", "Only models that can be asked for this, also those that can't run an agent").choices(OPERATIONS))
    .action(async ({ all, operation }: { all?: boolean; operation?: ModelOperation }, command: Command) => {
      const { client } = await openUniverse(globals, host);
      const response = await client.listModels({ operation, selectableOnly: all ? undefined : true });
      if (wantsJson(command)) return printJson(response, stdout);
      printTable(response.models ?? [], [["providerId", "PROVIDER"], ["apiKind", "API"], ["model", "MODEL"]],
        "No models available. Configure a provider with `lightspeed model provider put`.", stdout);
      for (const { providerId, error } of response.providers ?? []) {
        if (error != null) printLine(escapeControls(`${providerId}: ${error}`), stderr);
      }
    });

  callCommand(model, globals, host);
  model.addCommand(defaultsCommand(globals, host));
  model.addCommand(providerCommand(globals, host));
  return model;
}

// The model that new work takes where nothing names one

const API_KINDS: Record<ModelDefaultSlot, readonly string[]> = {
  agentRun: ["openai:responses", "openai:completions", "anthropic:messages"],
  speechToText: ["openai:audio-transcriptions"],
};

function defaultsCommand(globals: () => ConnectionOptions, host: Host): Command {
  const defaults = new Command("defaults").description("Read, set or clear the universe's default models").option("--json", "Print JSON");
  const print = (response: ModelDefaultsResponse, command: Command) => {
    if (wantsJson(command)) return printJson(response.defaults, host.stdout);
    printLine(`Model defaults (revision ${response.defaults.revision})`, host.stdout);
    for (const slot of Object.keys(API_KINDS) as ModelDefaultSlot[]) {
      const model = response.defaults[slot];
      printLine(escapeControls(`${slot}: ${model ? `${model.providerId} / ${model.apiKind} / ${model.model}` : "unset"}`), host.stdout);
    }
  };
  // Sent once: only the caller can judge a write against the state that a conflict reveals.
  const put = async (slot: ModelDefaultSlot, model: ModelConfig | null, expectedRevision: number | undefined, command: Command) => {
    const { client } = await openUniverse(globals, host);
    print(await client.putModelDefaults({ slot, model, expectedRevision }), command);
  };
  const slotArgument = () => new Argument("<slot>", "agent-run or speech-to-text").argParser(defaultSlot);

  subcommand(defaults, "read", "Read the default models and their revision")
    .action(async (_options: unknown, command: Command) => {
      const { client } = await openUniverse(globals, host);
      print(await client.readModelDefaults(), command);
    });

  subcommand(defaults, "set", "Set the provider, API and model for one use")
    .addArgument(slotArgument())
    .requiredOption("--provider <id>", "Model provider")
    .requiredOption("--api-kind <kind>", "API of the provider, such as anthropic:messages")
    .requiredOption("--model <model>", "Model")
    .option("--expected-revision <revision>", "Refuse the change if the defaults are at another revision", wholeNumber)
    .action(async (slot: ModelDefaultSlot, options: { provider: string; apiKind: string; model: string; expectedRevision?: number }, command: Command) => {
      const { provider: providerId, apiKind, model, expectedRevision } = options;
      for (const [flag, value] of [["--provider", providerId], ["--model", model]] as const) {
        if (!value || value.trim() !== value || Buffer.byteLength(value) > 512) throw new CliError(`${flag} must have 1 to 512 bytes and no whitespace around it.`);
      }
      if (!API_KINDS[slot].includes(apiKind)) throw new CliError(`The API kind ${apiKind} cannot be used for ${slot}. Use ${API_KINDS[slot].join(" or ")}.`);
      await put(slot, { providerId, apiKind, model }, expectedRevision, command);
    });

  subcommand(defaults, "clear", "Clear one default. Existing sessions keep their model")
    .addArgument(slotArgument())
    .option("--expected-revision <revision>", "Refuse the change if the defaults are at another revision", wholeNumber)
    .action((slot: ModelDefaultSlot, { expectedRevision }: { expectedRevision?: number }, command: Command) => put(slot, null, expectedRevision, command));

  return defaults;
}

function defaultSlot(value: string): ModelDefaultSlot {
  const slot = camelCase(value);
  if (slot !== "agentRun" && slot !== "speechToText") throw new InvalidArgumentError("Use agent-run or speech-to-text.");
  return slot;
}

// Providers

const KEY_SOURCES = ["apiKeyFile", "apiKeyEnv", "apiKeyStdin", "auth", "clearSecret", "credential"];

function providerCommand(globals: () => ConnectionOptions, host: Host): Command {
  const provider = new Command("provider").alias("providers").description("Configure model providers and their credentials")
    .option("--vault <handle>", "Work in this shared vault, by handle or UUID, instead of the selected universe's own vault. A provider in a shared vault takes an API key or no authentication. Through Platform this needs a Platform Admin", id);
  const { stdout } = host;
  const sharedVault = () => provider.opts<{ vault?: string }>().vault;
  const open = () => openVault(globals, sharedVault(), host);
  const printNotice = (view: CredentialProviderView) => {
    if (lacksApiKey(view)) printLine(escapeControls(noApiKeyNotice(view.providerId, sharedVault())), stdout);
  };
  const keySource = (flags: string, description: string) => {
    const option = new Option(flags, description);
    return option.conflicts(KEY_SOURCES.filter(name => name !== option.attributeName()));
  };

  const put = subcommand(provider, "put", "Declare a model provider: afterwards it exists with these settings and this credential, which is an API key (stored encrypted), a credential from a sign-in, or none. Without a key source the stored key is kept. Repeating the command changes nothing")
    .argument("<provider-id>", "Id that sessions select, such as openai or anthropic", id)
    .addOption(keySource("--api-key-file <path>", "Read the API key from this file"))
    .addOption(keySource("--api-key-env <variable>", "Read the API key from this environment variable"))
    .addOption(keySource("--api-key-stdin", "Read the API key from standard input"))
    .addOption(keySource("--credential <id>", "Use this stored OAuth credential, sent as a refreshed bearer token, instead of an API key"))
    .addOption(keySource("--no-auth", "The endpoint takes no credential. Needs --base-url"))
    .addOption(keySource("--clear-secret", "Remove the stored API key; runs that use the provider fail until one is set again"))
    .option("--audience <url>", "With --credential: the audience of its access token, usually the provider's API address")
    .option("--base-url <url>", "API address of a compatible provider")
    .option("--api-kind <kind>", "API that the endpoint serves (repeatable). Needs --base-url", repeated)
    .option("--header <name=value>", "Extra request header with a plain value that every reader of the provider sees (repeatable). Needs --base-url", repeated)
    .option("--header-credential <name=credential-id>", "Extra request header with the secret of a token credential (repeatable). Needs --base-url", repeated)
    .option("--display-name <name>", "Name shown to people");
  onOrOff(put, "bindable",
    "Let the stored API key be bound into environments. Without either flag the setting is kept, and a new provider takes its vault's default: allowed in a universe's own vault, refused in a shared one",
    "Refuse to bind the stored API key into environments")
    .option("--dry-run", "Report what would change without changing it")
    .action(async (providerId: string, options: ProviderOptions, command: Command) => {
      const { apiKeyFile: file, apiKeyEnv: env, apiKeyStdin: stdin, clearSecret, displayName, bindable, dryRun } = options;
      const config = providerConfig(options);
      if (config.type === "modelOAuth" && sharedVault() !== undefined) {
        throw new CliError("--credential cannot be used with --vault: a model provider in a shared vault takes an API key or no authentication. Declare one that uses an OAuth credential on a universe.");
      }
      const secret = await readSecretText({ file, env, stdin }, "API key", host);
      const { client, vault } = await open();
      const response = await client.putProvider(vault, registryId(providerId), { displayName, config, secret, clearSecret, bindable, dryRun });
      if (wantsJson(command)) return printJson(response, stdout);
      printRecord(response.provider, stdout);
      printLine(`\n${putOutcome(response, options)}`, stdout);
      printNotice(response.provider);
    });

  subcommand(provider, "list", "List the configured model providers")
    .option("--include-attached", "Also list the providers of the shared vaults that the universe uses, after its own")
    .action(async ({ includeAttached }: { includeAttached?: boolean }, command: Command) => {
      let listed: CredentialProviderView[];
      let names: Map<string, string> | undefined;
      if (includeAttached) {
        const attached = await openAttachedVaults(globals, sharedVault(), host);
        listed = attached.vaults.flatMap(vault => vault.providers ?? []);
        ({ names } = attached);
      } else {
        const { client, vault } = await open();
        ({ providers: listed = [] } = await client.listProviders(vault));
      }
      const providers = listed.filter(isModelProvider);
      if (wantsJson(command)) return printJson(providers, stdout);
      printTable(providers.map(item => ({
        ...item, status: item.status + (lacksApiKey(item) ? " (no API key)" : ""), vault: names?.get(item.vault) ?? item.vault,
      })), [
        ["providerId", "ID"], ["displayName", "NAME"], ["providerKind", "KIND"], ["status", "STATUS"], ...names ? [["vault", "VAULT"] as const] : [],
      ], "No model providers configured.", stdout);
    });

  subcommand(provider, "read", "Read a model provider's settings and state, never its credential")
    .argument("<provider-id>", "The model provider", id)
    .action(async (providerId: string, _options: unknown, command: Command) => {
      const { client, vault } = await open();
      const view = await readModelProvider(client, vault, providerId);
      if (wantsJson(command)) return printJson(view, stdout);
      printRecord(view, stdout);
      printNotice(view);
    });

  subcommand(provider, "delete", "Delete a model provider and its stored credential")
    .argument("<provider-id>", "The model provider", id)
    .action(async (providerId: string, _options: unknown, command: Command) => {
      const { client, vault } = await open();
      await readModelProvider(client, vault, providerId);
      const response = await client.deleteProvider(vault, registryId(providerId));
      if (wantsJson(command)) printJson(response, stdout);
      else printLine(escapeControls(`Deleted model provider ${response.provider.providerId}.`), stdout);
    });

  return provider;
}

function providerConfig(options: ProviderOptions): CredentialProviderConfigInput {
  const { baseUrl, apiKind: apiKinds, header, headerCredential, auth, credential: credentialId, audience } = options;
  if (audience !== undefined && credentialId === undefined) throw new UsageError("--audience needs --credential.");
  if (baseUrl === undefined) {
    if (apiKinds || header || headerCredential || !auth) throw new UsageError("--api-kind, --header, --header-credential and --no-auth need --base-url.");
    return credentialId === undefined ? { type: "modelApiKey" } : { type: "modelOAuth", credentialId, audience };
  }
  if (!apiKinds) throw new CliError("--base-url needs at least one --api-kind.");
  const endpoint = { baseUrl, apiKinds, headers: requestHeaders(header, headerCredential) };
  if (credentialId !== undefined) return { type: "modelOAuth", credentialId, audience, endpoint };
  return { type: auth ? "modelApiKey" : "modelEndpoint", endpoint };
}

/** Model providers share a registry with GitHub Apps, where their ids have a prefix. */
function registryId(providerId: string): string {
  return providerId.startsWith("model:") ? providerId : `model:${providerId}`;
}

function isModelProvider({ config }: CredentialProviderView): boolean {
  return config.type !== "githubApp";
}

async function readModelProvider(client: LightspeedClient, vault: string, providerId: string): Promise<CredentialProviderView> {
  const { provider } = await client.readProvider(vault, registryId(providerId));
  if (!isModelProvider(provider)) throw new CliError(`${providerId} is not a model provider.`);
  return provider;
}

function putOutcome({ created, secretReplaced }: CredentialProviderPutResponse, { clearSecret, dryRun }: ProviderOptions): string {
  if (created) return dryRun ? "Would be created." : "Created.";
  if (!secretReplaced) return dryRun ? "Settings would be applied; the API key is unchanged." : "Declared; the API key is unchanged.";
  const change = clearSecret ? "removed" : "replaced";
  return dryRun ? `Would be updated; the stored API key would be ${change}.` : `Updated; the stored API key was ${change}.`;
}

/** A provider can exist before its API key, but every use of it fails. */
function lacksApiKey({ providerKind, hasSecret }: CredentialProviderView): boolean {
  return providerKind === "modelApiKey" && !hasSecret;
}

/** `put` declares the other settings too, so the notice says so. */
function noApiKeyNotice(providerId: string, sharedVault: string | undefined): string {
  const [where, vault] = sharedVault === undefined ? ["under Models, or ", ""] : ["", ` --vault ${sharedVault}`];
  return `No API key yet: runs using this provider fail until one is set ${where}with \`lightspeed models provider put ${providerId.replace(/^model:/, "")}${vault}\` and an API key source, which declares its other settings too.`;
}
