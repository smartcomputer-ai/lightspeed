import { resolve } from "node:path";
import { Argument, Command, Option } from "commander";
import type {
  EnvironmentIdentityModeView, EnvironmentIngressAccess, EnvironmentPowerStateView, EnvironmentRegistrationKeyUpdateParams, EnvironmentRegistrationKeyView,
} from "@lightspeed-ai/sdk";
import { errorText } from "../chat/session.js";
import { openConnection, readCredential, type ConnectionOptions } from "../connection.js";
import { CliError, escapeControls, printJson, printLine, printRecord, printTable, UsageError, type Host } from "../output.js";
import { id, metadataOption } from "./resource.js";
import { durationMs, generateSecret, openUniverse, readSecret, secretOptions, subcommand, wantsJson, wholeNumber, type SecretSource } from "./shared.js";

type Metadata = Record<string, string>;
interface ListFlags { provider?: string; registrationKey?: string; includeClosed?: boolean; limit?: number; after?: string; metadata?: Metadata }
interface NewEnvironment { id?: string; requestId: string; displayName?: string; metadata?: Metadata }
interface DeclareFlags { key: string; registrationName: string; displayName?: string; metadata?: Metadata }
interface BindFlags { envName: string; credential?: string; providerId?: string; vault?: string }
interface ProviderFlags { controllerEndpoint: string; displayName?: string; dataRouteBase?: string; credentialFile?: string; credentialEnv?: string; credentialStdin?: boolean; clearCredential?: boolean }
interface PolicyFlags { displayName: string; maxActive?: number; grace?: number; offlineCloseAfter?: number; declaredOnly?: boolean; expiresIn?: number }
interface ModeFlag { mode: EnvironmentIdentityModeView }

export function environmentCommand(globals: () => ConnectionOptions, host: Host = process): Command {
  const environment = new Command("environment").aliases(["environments", "env"]).description("Provision and manage environments, the machines that agents work on").option("--json", "Print JSON");
  const { stdout } = host;
  const open = async () => (await openUniverse(globals, host)).client;
  const line = (text = "") => printLine(escapeControls(text), stdout);
  /** Print a response as JSON, or as text for people. */
  const print = <T extends object>(command: Command, response: T, text: (response: T) => void = response => printRecord(response, stdout)) => {
    if (wantsJson(command)) printJson(response, stdout);
    else text(response);
  };
  const group = (name: string, description: string) => environment.command(name).alias(`${name}s`).description(description);

  metadataOption(subcommand(environment, "list", "List the universe's environments"), "Only environments with this metadata")
    .option("--provider <id>", "Only environments of this provider")
    .option("--registration-key <id>", "Only environments that this registration key admitted")
    .option("--include-closed", "Also list closed environments")
    .option("--limit <number>", "Most environments to list, up to 500; 100 when omitted", wholeNumber)
    .option("--after <id>", "Continue after this environment, as the end of a longer list suggests")
    .action(async ({ provider: providerId, registrationKey: registrationKeyId, ...filter }: ListFlags, command: Command) =>
      print(command, await (await open()).listEnvironments({ providerId, registrationKeyId, ...filter }), ({ environments = [], nextAfter }) => {
        printTable(environments, [["environmentId", "ID"], ["displayName", "NAME"], ["status", "STATUS"], ["state", "STATE"]], "No environments found.", stdout);
        if (nextAfter) line(`More environments: pass --after ${nextAfter}`);
      }));

  subcommand(environment, "read", "Read an environment")
    .argument("<environment>", "environment ID", id)
    .action(async (environmentId: string, _flags: unknown, command: Command) => print(command, (await (await open()).readEnvironment(environmentId)).environment));

  subcommand(environment, "agents", "List the installed agents that an environment offers for sessions")
    .argument("<environment>", "environment ID", id)
    .action(async (environmentId: string, _flags: unknown, command: Command) =>
      print(command, await (await open()).listEnvironmentAgents(environmentId), ({ agents }) =>
        printTable(agents, [["agentId", "ID"], ["displayName", "NAME"], ["driver", "DRIVER"]], "This environment advertises no agents.", stdout)));

  metadataOption(subcommand(environment, "create", "Provision an environment from a provider's template"), "Descriptive metadata")
    .option("--id <id>", "ID of the new environment; chosen by the server when omitted", id)
    .requiredOption("--provider <id>", "Provider that this universe may use")
    .requiredOption("--template <id>", "Template of that provider")
    .requiredOption("--request-id <id>", "Your ID for this request; repeat it when you retry")
    .option("--display-name <name>", "Name shown to people")
    .action(async ({ id: environmentId, provider: providerId, template: templateId, ...rest }: NewEnvironment & { provider: string; template: string }, command: Command) => {
      const { environment } = await (await open()).createEnvironment({ environmentId, providerId, templateId, ...rest });
      if (!wantsJson(command)) line("Provisioning requested. Follow it with `lightspeed environment read`.");
      print(command, environment);
    });

  metadataOption(subcommand(environment, "register", "Register an environment daemon that the runtime can reach at an address"), "Descriptive metadata")
    .argument("<endpoint>", "ws://, wss:// or unix:// address of the daemon")
    .option("--id <id>", "ID of the new environment; chosen by the server when omitted", id)
    .requiredOption("--request-id <id>", "Your ID for this request; repeat it when you retry")
    .option("--display-name <name>", "Name shown to people")
    .action(async (endpoint: string, { id: environmentId, ...rest }: NewEnvironment, command: Command) => {
      if (!/^(wss?|unix):\/\//.test(endpoint)) throw new CliError("The address of the daemon must start with ws://, wss:// or unix://.");
      print(command, (await (await open()).createExternalEnvironment({ environmentId, endpoint, ...rest })).environment);
    });

  metadataOption(subcommand(environment, "declare", "Declare an environment before its machine exists; repeating this changes nothing"), "Descriptive metadata")
    .argument("<environment>", "ID of the environment", id)
    .requiredOption("--key <id>", "Persistent registration key that its daemon will use")
    .requiredOption("--registration-name <name>", "Name that its daemon registers under (LIGHTSPEED_ENVD_REGISTRATION_NAME), such as its pod name")
    .option("--display-name <name>", "Name shown to people")
    .action(async (environmentId: string, { key: registrationKeyId, registrationName: name, ...rest }: DeclareFlags, command: Command) =>
      print(command, await (await open()).putRegisteredEnvironment(environmentId, { registrationKeyId, name, ...rest }), ({ environment, created }) => {
        printRecord(environment, stdout);
        line();
        line(created ? "Declared. It is away until its daemon registers." : "Already declared.");
      }));

  subcommand(environment, "release", "Forget the daemon of a declared environment, so that a new machine can take its place")
    .argument("<environment>", "environment ID", id)
    .action(async (environmentId: string, _flags: unknown, command: Command) =>
      print(command, await (await open()).releaseRegisteredEnvironment(environmentId), ({ environment, released }) => {
        printRecord(environment, stdout);
        line();
        line(released ? "Released. The next daemon its key admits under the registration name is bound to it." : "No daemon was bound.");
      }));

  metadataOption(subcommand(environment, "update", "Replace an environment's display name and metadata; what you omit is cleared"), "New metadata")
    .argument("<environment>", "environment ID", id)
    .option("--display-name <name>", "Name shown to people")
    .action(async (environmentId: string, fields: { displayName?: string; metadata?: Metadata }, command: Command) =>
      print(command, (await (await open()).updateEnvironment(environmentId, fields)).environment));

  subcommand(environment, "close", "Close an environment")
    .argument("<environment>", "environment ID", id)
    .action(async (environmentId: string, _flags: unknown, command: Command) =>
      print(command, await (await open()).closeEnvironment(environmentId), ({ environment: { environmentId, state } }) => line(state === "closed" ? `Closed ${environmentId}.`
        : `Closing ${environmentId}; the provider removes its machine. Follow it with \`lightspeed environment read\`.`)));

  subcommand(environment, "power", "Move a provisioned environment to a power state; it wakes when it is used")
    .argument("<environment>", "environment ID", id)
    .addArgument(new Argument("<state>", "power state").choices(["running", "paused", "suspended", "stopped"]))
    .action(async (environmentId: string, power: EnvironmentPowerStateView, _flags: unknown, command: Command) =>
      print(command, await (await open()).putEnvironmentPower(environmentId, { power }), ({ environment: { environmentId, status } }) => printRecord({ environmentId, status }, stdout)));

  subcommand(environment, "ingress", "Turn HTTPS access from outside on or off")
    .argument("<environment>", "environment ID", id)
    .addOption(new Option("--enable", "Give the environment an HTTPS address").conflicts("disable"))
    .option("--disable", "Take the address away")
    .addOption(new Option("--access <who>", "Who may open it: members of the universe, which is the default, or everyone").choices(["universe", "public"]))
    .action(async (environmentId: string, { enable, disable, access }: { enable?: boolean; disable?: boolean; access?: EnvironmentIngressAccess }, command: Command) => {
      if (!enable && !disable) throw new UsageError("Choose --enable or --disable.");
      print(command, (await (await open()).putEnvironmentIngress(environmentId, { enabled: enable ?? false, access })).environment);
    });

  const template = group("template", "See the templates that this universe's providers offer");
  subcommand(template, "list", "List templates")
    .option("--provider <id>", "Only templates of this provider")
    .action(async ({ provider }: { provider?: string }, command: Command) => {
      const client = await open();
      const list = async (providerId: string) => (await client.listEnvironmentTemplates({ providerId })).templates;
      const failures: string[] = [];
      const providers = provider === undefined ? (await client.listAvailableEnvironmentProviders()).providers : [];
      // One provider that is down does not hide the templates of the others.
      const templates = provider !== undefined ? await list(provider) : (await Promise.all(providers.map(({ providerId }) =>
        list(providerId).catch((error: unknown) => { failures.push(`${providerId}: ${errorText(error)}`); return []; })))).flat();
      for (const failure of failures) printLine(escapeControls(`Cannot list the templates of ${failure}`), host.stderr);
      if (failures.length && failures.length === providers.length) throw new CliError("No provider answered.");
      print(command, { templates }, () =>
        printTable(templates, [["templateId", "ID"], ["displayName", "NAME"], ["providerId", "PROVIDER"], ["powerStates", "POWER"], ["deprecated", "DEPRECATED"]], "No environment templates available.", stdout));
    });
  subcommand(template, "read", "Read a template")
    .argument("<template>", "template ID", id)
    .requiredOption("--provider <id>", "Provider of the template", id)
    .action(async (templateId: string, { provider }: { provider: string }, command: Command) => print(command, (await (await open()).readEnvironmentTemplate(provider, templateId)).template));

  const credential = group("credential", "Supply an environment's variables from stored credentials");
  subcommand(credential, "bind", "Supply a variable from a credential, or from the API key of a model provider")
    .argument("<environment>", "environment ID", id)
    .requiredOption("--env-name <variable>", "Name of the environment variable", id)
    .addOption(new Option("--credential <id>", "Credential with retrievable exposure; commands on the machine get its value").conflicts("providerId"))
    .option("--provider-id <id>", "Model provider whose stored API key is supplied")
    .option("--vault <vault>", "Vault that holds it, by handle or UUID; searched in the universe's vaults when omitted")
    .action(async (environmentId: string, { envName, credential: credentialId, providerId, vault }: BindFlags, command: Command) => {
      if (credentialId === undefined && providerId === undefined) throw new CliError("Say what to supply: --credential or --provider-id.");
      const source = credentialId === undefined ? { type: "providerKey" as const, providerId: providerId!, vault } : { type: "credential" as const, credentialId, vault };
      print(command, await (await open()).bindEnvironmentCredential(environmentId, envName, { source }), ({ credential }) => printRecord(credential, stdout));
    });
  subcommand(credential, "list", "List the variables supplied to an environment")
    .argument("<environment>", "environment ID", id)
    .action(async (environmentId: string, _flags: unknown, command: Command) =>
      print(command, await (await open()).listEnvironmentCredentials(environmentId), ({ credentials = [] }) => credentials.length ? printRecord(credentials, stdout) : line("No credentials bound to this environment.")));
  subcommand(credential, "unbind", "Stop supplying a variable")
    .argument("<environment>", "environment ID", id)
    .requiredOption("--env-name <variable>", "Name of the environment variable", id)
    .action(async (environmentId: string, { envName }: { envName: string }, command: Command) =>
      print(command, await (await open()).unbindEnvironmentCredential(environmentId, envName), ({ credential }) => printRecord(credential, stdout)));

  // The deployment's side, which needs a deployment key and mostly no universe.
  const openDeployment = async () => (await openConnection(globals(), host.env)).client;
  const provider = group("provider", "See the providers that this universe may use, or administer the deployment's providers");
  subcommand(provider, "available", "List the providers that this universe may use, or show one of them")
    .argument("[provider]", "provider ID", id)
    .action(async (providerId: string | undefined, _flags: unknown, command: Command) => {
      const client = await open();
      if (providerId !== undefined) return print(command, (await client.readAvailableEnvironmentProvider(providerId)).provider);
      print(command, await client.listAvailableEnvironmentProviders(), ({ providers }) =>
        printTable(providers, [["providerId", "PROVIDER"], ["displayName", "NAME"]], "No environment providers are available to this universe.", stdout));
    });
  subcommand(provider, "list", "List the deployment's provider controllers (deployment key)")
    .action(async (_flags: unknown, command: Command) =>
      print(command, await (await openDeployment()).listEnvironmentProviders(), ({ providers }) =>
        printTable(providers, [["providerId", "ID"], ["displayName", "NAME"], ["controllerEndpoint", "CONTROLLER"], ["hasCredential", "CREDENTIAL"]], "No environment provider controllers configured.", stdout)));
  subcommand(provider, "read", "Read a provider controller (deployment key); its credential is never shown")
    .argument("<provider>", "provider ID", id)
    .action(async (providerId: string, _flags: unknown, command: Command) => print(command, (await (await openDeployment()).readEnvironmentProvider(providerId)).provider));
  subcommand(provider, "put", "Register or replace a provider controller (deployment key)")
    .argument("<provider>", "provider ID", id)
    .requiredOption("--controller-endpoint <url>", "ws://, wss:// or unix:// address of the controller")
    .option("--display-name <name>", "Name shown to people")
    .option("--data-route-base <url>", "ws:// or wss:// base of the provider's data routes; derived from the controller's address when omitted, and required for unix://")
    .addOption(new Option("--credential-file <path>", "Read the controller's bearer credential from this file, which only you may read; without a source the stored one stays").conflicts(["credentialEnv", "credentialStdin", "clearCredential"]))
    .addOption(new Option("--credential-env <variable>", "Read the credential from this environment variable").conflicts(["credentialStdin", "clearCredential"]))
    .addOption(new Option("--credential-stdin", "Read the credential from standard input").conflicts("clearCredential"))
    .option("--clear-credential", "Remove the stored credential")
    .action(async (providerId: string, { credentialFile, credentialEnv: secretEnv, credentialStdin: secretStdin, ...fields }: ProviderFlags, command: Command) => {
      const credential = credentialFile !== undefined ? await readCredential(resolve(host.cwd(), credentialFile))
        : secretEnv !== undefined || secretStdin ? await readSecret({ secretEnv, secretStdin }, host) : undefined;
      print(command, (await (await openDeployment()).putEnvironmentProvider(providerId, { ...fields, credential })).provider);
    });
  subcommand(provider, "delete", "Delete a provider controller that no universe and no open environment uses (deployment key)")
    .argument("<provider>", "provider ID", id)
    .action(async (providerId: string, _flags: unknown, command: Command) => {
      const { provider } = await (await openDeployment()).deleteEnvironmentProvider(providerId);
      if (!wantsJson(command)) line("Deleted environment provider controller.");
      print(command, provider);
    });

  const binding = group("binding", "Let this universe use a provider, or stop it (deployment key). Through Platform, provider rules decide this");
  subcommand(binding, "put", "Let the selected universe use a provider")
    .argument("<provider>", "provider ID", id)
    .action(async (providerId: string, _flags: unknown, command: Command) => {
      const { client, universe } = await openUniverse(globals, host);
      print(command, (await client.putUniverseEnvironmentProviderBinding(universe, providerId)).binding);
    });
  subcommand(binding, "delete", "Stop the selected universe from using a provider")
    .argument("<provider>", "provider ID", id)
    .action(async (providerId: string, _flags: unknown, command: Command) => {
      const { client, universe } = await openUniverse(globals, host);
      const { binding } = await client.deleteUniverseEnvironmentProviderBinding(universe, providerId);
      if (!wantsJson(command)) line("Deleted environment provider binding.");
      print(command, binding);
    });

  const registrationKey = group("registration-key", "Manage the keys that let environment daemons register themselves");
  const showKey = ({ registrationKey }: { registrationKey: EnvironmentRegistrationKeyView }) => printRecord(registrationKey, stdout);
  const showSecret = (response: { registrationKey: EnvironmentRegistrationKeyView; secret: string }) => {
    showKey(response);
    for (const text of [
      "", "Registration key (shown once, store it now):", `  ${response.secret}`, "", "Start a daemon with:",
      "  LIGHTSPEED_ENVD_GATEWAY_URL=wss://<gateway>/environments/connect", "  LIGHTSPEED_ENVD_REGISTRATION_KEY_FILE=<file holding the key>", "  lightspeed-envd",
    ]) line(text);
  };
  const modeOption = () => new Option("--mode <mode>", "persistent: an environment waits for its daemon to return; ephemeral: it closes after the grace. It cannot change later").choices(["persistent", "ephemeral"]).default("persistent");
  const policyOptions = (command: Command) => command
    .requiredOption("--display-name <name>", "Group name shown for the environments that this key admits")
    .option("--max-active <number>", "Most open environments the key may have at once", wholeNumber)
    .option("--grace <duration>", "Ephemeral keys: how long to wait for a disconnected daemon, such as 90s; 5m when omitted", durationMs)
    .option("--offline-close-after <duration>", "Persistent keys: close an environment whose daemon has been away this long, such as 30d", durationMs)
    .option("--declared-only", "Persistent keys: admit only daemons of environments declared with `environment declare`")
    .option("--expires-in <duration>", "Stop admitting new daemons after this time, such as 7d", durationMs);

  policyOptions(subcommand(registrationKey, "create", "Create a key. Its secret is shown exactly once"))
    .addOption(modeOption())
    .option("--id <id>", "ID of the key; chosen by the server when omitted", id)
    .action(async ({ id: registrationKeyId, mode: identityMode, ...flags }: PolicyFlags & ModeFlag & { id?: string }, command: Command) =>
      print(command, await (await open()).createEnvironmentRegistrationKey({ registrationKeyId, identityMode, ...policy(flags) }), showSecret));
  secretOptions(policyOptions(subcommand(registrationKey, "put", "Declare a key with a secret that you supply; repeating this changes nothing")))
    .argument("<key>", "ID of the key", id)
    .addOption(modeOption())
    .action(async (registrationKeyId: string, { mode: identityMode, ...flags }: PolicyFlags & ModeFlag & SecretSource, command: Command) => {
      const secret = await readSecret(flags, host);
      print(command, await (await open()).putEnvironmentRegistrationKey(registrationKeyId, { identityMode, ...policy(flags), secret }), response => {
        showKey(response);
        line();
        line(response.created ? "Created with the supplied secret." : response.secretReplaced ? "Now answers to the supplied secret. The previous secret is retired." : "Already as declared.");
      });
    });
  registrationKey.command("generate-secret").description("Print a new secret for `registration-key put`. Nothing is sent or saved")
    .action(() => line(generateSecret("registrationKey")));
  subcommand(registrationKey, "list", "List the universe's registration keys")
    .action(async (_flags: unknown, command: Command) =>
      print(command, await (await open()).listEnvironmentRegistrationKeys(), ({ registrationKeys = [] }) => registrationKeys.length ? printRecord(registrationKeys, stdout) : line("No environment registration keys found.")));
  subcommand(registrationKey, "read", "Read a registration key")
    .argument("<key>", "ID of the key", id)
    .action(async (registrationKeyId: string, _flags: unknown, command: Command) => print(command, await (await open()).readEnvironmentRegistrationKey(registrationKeyId), showKey));
  policyOptions(subcommand(registrationKey, "update", "Replace a key's settings; what you omit is cleared"))
    .argument("<key>", "ID of the key", id)
    .action(async (registrationKeyId: string, flags: PolicyFlags, command: Command) => print(command, await (await open()).updateEnvironmentRegistrationKey(registrationKeyId, policy(flags)), showKey));
  subcommand(registrationKey, "rotate", "Give a key a new secret, shown exactly once. Daemons it already admitted keep working")
    .argument("<key>", "ID of the key", id)
    .action(async (registrationKeyId: string, _flags: unknown, command: Command) => print(command, await (await open()).rotateEnvironmentRegistrationKey(registrationKeyId), showSecret));
  subcommand(registrationKey, "revoke", "Stop a key from admitting new daemons")
    .argument("<key>", "ID of the key", id)
    .option("--close-environments", "Also close every open environment that the key admitted")
    .action(async (registrationKeyId: string, { closeEnvironments }: { closeEnvironments?: boolean }, command: Command) =>
      print(command, await (await open()).revokeEnvironmentRegistrationKey(registrationKeyId, { closeEnvironments }), response => {
        showKey(response);
        for (const environmentId of response.closedEnvironmentIds ?? []) line(`closing ${environmentId}`);
      }));

  return environment;
}

function policy({ displayName, maxActive, grace, offlineCloseAfter, declaredOnly, expiresIn }: PolicyFlags): Omit<EnvironmentRegistrationKeyUpdateParams, "registrationKeyId"> {
  return {
    displayName, maxActiveEnvironments: maxActive, ephemeralDisconnectGraceMs: grace, offlineCloseAfterMs: offlineCloseAfter, declaredOnly,
    expiresAtMs: expiresIn === undefined ? undefined : Date.now() + expiresIn,
  };
}
