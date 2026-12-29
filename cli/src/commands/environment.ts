import { resolve } from "node:path";
import { Argument, Command, InvalidArgumentError, Option } from "commander";
import { LightspeedApiError, type LightspeedClient } from "@lightspeed-ai/sdk";
import type {
  EnvironmentDestinationInput, EnvironmentIdentityModeView, EnvironmentIngressAccess, EnvironmentNetworkInput, EnvironmentNetworkView, EnvironmentPowerStateView,
  EnvironmentRegistrationKeyUpdateParams, EnvironmentRegistrationKeyView, EnvironmentVariableDeliveryView, EnvironmentVariableInput, EnvironmentVariableSourceView, EnvironmentVariableView,
  EnvironmentWorkspaceAccess, EnvironmentWorkspaceInput, EnvironmentWorkspaceLeftBehindReason, EnvironmentWorkspaceSyncView, EnvironmentWorkspaceView,
} from "@lightspeed-ai/sdk";
import { errorText } from "../chat/session.js";
import { openConnection, readCredential, type ConnectionOptions } from "../connection.js";
import { CliError, escapeControls, printJson, printLine, printRecord, printTable, UsageError, type Host } from "../output.js";
import { id, metadataOption } from "./resource.js";
import { durationMs, generateSecret, keyValue, openUniverse, readSecret, secretOptions, subcommand, wantsJson, wholeNumber, type SecretSource } from "./shared.js";

type Metadata = Record<string, string>;
type Destinations = Record<string, EnvironmentDestinationInput>;
interface ListFlags { provider?: string; registrationKey?: string; includeClosed?: boolean; limit?: number; after?: string; metadata?: Metadata }
interface NewEnvironment { id?: string; requestId: string; displayName?: string; metadata?: Metadata }
interface DeclareFlags { key: string; registrationName: string; displayName?: string; metadata?: Metadata }
interface NetworkFlags { restrictNetwork?: boolean; allow?: Destinations }
interface CreateFlags extends NewEnvironment, NetworkFlags { provider: string; template: string; variable?: Record<string, string>; workspace?: Workspaces; editWorkspace?: Workspaces }
type Workspaces = Record<string, string | undefined>;
interface SourceFlags { value?: string; credential?: string; providerId?: string; vault?: string }
interface VariableFlags extends SourceFlags { as?: EnvironmentVariableDeliveryView; description?: string; createOnly?: boolean }
interface ConnectFlags { access: EnvironmentWorkspaceAccess; path?: string; description?: string; exclude?: string[]; maxNewFiles?: number; maxNewBytes?: number; maxFileBytes?: number; metadata?: Metadata; createOnly?: boolean; force?: boolean }
interface AllowFlags { host: string; port?: number[]; description?: string; createOnly?: boolean }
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
  const showWorkspaces = ({ workspaces }: { workspaces: EnvironmentWorkspaceView[] }) => {
    const rows = workspaces.map(({ sync, disconnecting, folderPath, path, ...rest }) => ({
      ...rest, folder: folderPath ?? path, state: disconnecting ? "disconnecting" : SYNC_STATES[sync.status], since: new Date(sync.sinceMs).toISOString(), revision: sync.revision, message: sync.message ?? undefined,
    }));
    printTable(rows, [["workspaceId", "WORKSPACE"], ["folder", "FOLDER"], ["access", "ACCESS"], ["state", "STATE"], ["since", "SINCE"], ["revision", "REVISION"], ...column(rows, "message", "REASON"), ...column(rows, "description", "DESCRIPTION")],
      "No workspaces are connected to this environment.", stdout);
    for (const { workspaceId, sync } of workspaces) for (const text of exceptions(workspaceId, sync)) line(text);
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
    .option("--variable <name=value>", "Plain setting for its commands, which everyone who sees the environment can read (repeatable). For a secret, use `environment variable set`", keyValue)
    .option("--workspace <workspace[=folder]>", "Workspace that is a folder on it with access read; the folder has the workspace's name when omitted (repeatable)", workspaceFolder)
    .option("--edit-workspace <workspace[=folder]>", "The same with access edit: changes on the machine go to the workspace too (repeatable)", workspaceFolder)
    .option("--restrict-network", "Let it reach only its destinations; refused if the template cannot enforce that")
    .option("--allow <name=host[:port,...]>", "Destination that it may reach, on port 443 when omitted (repeatable). Put an IPv6 address in brackets to give a port: db=[fd00::5]:5432", destination)
    .action(async ({ id: environmentId, provider: providerId, template: templateId, variable, workspace, editWorkspace, restrictNetwork, allow, ...rest }: CreateFlags, command: Command) => {
      const variables = variable && Object.fromEntries(Object.entries(variable).map(([name, value]) => [name, { source: { type: "value" as const, value } }]));
      const twice = Object.keys(workspace ?? {}).find(name => Object.hasOwn(editWorkspace ?? {}, name));
      if (twice !== undefined) throw new UsageError(`Give ${twice} to --workspace or to --edit-workspace, not to both.`);
      const workspaces = (workspace || editWorkspace) && { ...folders(workspace, "read"), ...folders(editWorkspace, "edit") };
      const network: EnvironmentNetworkInput | undefined = restrictNetwork || allow ? { access: restrictNetwork ? "restricted" : "open", destinations: allow } : undefined;
      const { environment } = await (await open()).createEnvironment({ environmentId, providerId, templateId, variables, workspaces, network, ...rest });
      if (!wantsJson(command)) {
        line("Provisioning requested. Follow it with `lightspeed environment read`.");
        if (network?.access === "open") line("Its network is open: without --restrict-network, --allow only notes what it is meant to reach.");
      }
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

  const variable = group("variable", "Set the variables that the commands on an environment get: plain settings, and secrets from stored credentials");
  subcommand(variable, "set", "Set a variable, or replace it. Commands that start later get it")
    .argument("<environment>", "environment ID", id)
    .argument("<name>", "name of the variable", id)
    .addOption(new Option("--value <text>", "Plain setting. Everyone who sees the environment can read it, so never a secret").conflicts(["credential", "providerId", "vault"]))
    .addOption(new Option("--credential <id>", "Credential with retrievable exposure; commands on the machine get its value").conflicts("providerId"))
    .option("--provider-id <id>", "Model provider whose stored API key is supplied")
    .option("--vault <vault>", "Vault that holds the credential or provider, by handle or UUID; searched in the universe's vaults when omitted")
    .addOption(new Option("--as <delivery>", "value: the variable holds the content, which is the default; file: it holds the path of a private file with the content").choices(["value", "file"]))
    .option("--description <text>", "What it is for, shown to people and to agents that run commands on the machine")
    .option("--create-only", "Refuse to replace a variable that exists")
    .action(async (environmentId: string, name: string, { as, description, createOnly, ...from }: VariableFlags, command: Command) => {
      const input: EnvironmentVariableInput = { source: variableSource(from), as, description };
      print(command, await (await open()).putEnvironmentVariables(environmentId, { variables: { [name]: input }, createOnly }), ({ variables }) => printRecord(variables, stdout));
    });
  subcommand(variable, "list", "List the variables of an environment. Secrets are never shown")
    .argument("<environment>", "environment ID", id)
    .action(async (environmentId: string, _flags: unknown, command: Command) =>
      print(command, await (await open()).listEnvironmentVariables(environmentId), ({ variables }) => {
        const rows = variables.map(variable => ({ ...variable, from: describeSource(variable) }));
        printTable(rows, [["name", "NAME"], ["from", "FROM"], ...column(rows, "description", "DESCRIPTION"), ...column(rows, "problem", "PROBLEM")], "This environment has no variables.", stdout);
      }));
  subcommand(variable, "delete", "Delete a variable; the credential or provider that it names stays")
    .argument("<environment>", "environment ID", id)
    .argument("<name>", "name of the variable", id)
    .action(async (environmentId: string, name: string, _flags: unknown, command: Command) =>
      print(command, await (await open()).deleteEnvironmentVariable(environmentId, name), ({ variable }) => line(`Deleted ${variable.name}. Running programs keep what they have.`)));

  const workspace = group("workspace", "Connect workspaces to an environment: each is a folder there, and Lightspeed keeps both sides the same");
  metadataOption(subcommand(workspace, "connect", "Connect a workspace, or change its connection; what you omit gets its default again, except the folder"), "Descriptive metadata")
    .argument("<environment>", "environment ID", id)
    .argument("<workspace>", "workspace ID", id)
    .addOption(new Option("--access <access>", "read: changes in the workspace go to the machine; edit: changes on the machine go to the workspace too").choices(["read", "edit"]).default("read"))
    .option("--path <folder>", "Folder on the machine, new or empty: an absolute path, or one below the directory that commands start in. It has the workspace's name when omitted, and cannot change later")
    .option("--description <text>", "What it is for, shown to people and to agents that use the machine")
    .option("--exclude <pattern>", "What stays on the machine, as in a .gitignore; !pattern brings something back (repeatable)", (value: string, previous: string[] = []) => [...previous, value])
    .option("--max-new-files <number>", "Hold a folder back that has more new files; 5000 when omitted", wholeNumber)
    .option("--max-new-bytes <number>", "Hold a folder back that has more new bytes; 2 GiB when omitted", wholeNumber)
    .option("--max-file-bytes <number>", "Hold a new file back that is larger; 1 GiB when omitted", wholeNumber)
    .option("--create-only", "Refuse to change a workspace that is connected")
    .option("--force", "Switch from edit to read without a last sync, such as when the machine is away. When it comes back, its versions of the workspace's files are kept as a revision, and its other files stay there")
    .action(async (environmentId: string, workspaceId: string, { exclude: patterns, maxNewFiles, maxNewBytes, maxFileBytes, createOnly, force, ...settings }: ConnectFlags, command: Command) => {
      const limits = [maxNewFiles, maxNewBytes, maxFileBytes].some(limit => limit !== undefined) ? { maxNewFiles, maxNewBytes, maxFileBytes } : undefined;
      const client = await open();
      const connected = client.putEnvironmentWorkspaces(environmentId, { workspaces: { [workspaceId]: { ...settings, patterns, limits } }, createOnly, force });
      print(command, await connected.catch(async error => {
        throw settings.access === "read" && !force && await staysEditable(client, environmentId, workspaceId, error)
          ? new CliError(`${errorText(error)}\nTo switch to read without this last sync, run the command again with --force.`, { cause: error }) : error;
      }), showWorkspaces);
    });
  subcommand(workspace, "list", "List the connected workspaces, how far each is synced, and what stays only on the machine")
    .argument("<environment>", "environment ID", id)
    .action(async (environmentId: string, _flags: unknown, command: Command) => print(command, await (await open()).listEnvironmentWorkspaces(environmentId), showWorkspaces));
  subcommand(workspace, "disconnect", "Sync a last time and disconnect. The folder stays on the machine as an ordinary one")
    .argument("<environment>", "environment ID", id)
    .argument("<workspace>", "workspace ID", id)
    .option("--force", "Disconnect without a last sync, such as when the machine is gone. Changes that were not synced stay only there")
    .action(async (environmentId: string, workspaceId: string, { force }: { force?: boolean }, command: Command) =>
      print(command, await (await open()).deleteEnvironmentWorkspace(environmentId, workspaceId, { force }), ({ workspace: { folderPath, path } }) =>
        line(`Disconnected ${workspaceId}. ${folderPath ?? path} stays on the machine as an ordinary folder.`)));

  const network = environment.command("network").description("Say where an environment may connect to: anywhere, or only to its destinations");
  const showNetwork = ({ network }: { network: EnvironmentNetworkView }) => {
    line(describeNetwork(network));
    line();
    const rows = network.destinations.map(({ ports, ...rest }) => ({ ...rest, ports: ports.join(",") }));
    printTable(rows, [["name", "NAME"], ["host", "HOST"], ["ports", "PORTS"], ...column(rows, "state", "STATE"), ...column(rows, "description", "DESCRIPTION"), ...column(rows, "message", "MESSAGE")], "No destinations.", stdout);
  };
  subcommand(network, "show", "Show the destinations of an environment, and whether a restriction is enforced")
    .argument("<environment>", "environment ID", id)
    .action(async (environmentId: string, _flags: unknown, command: Command) => print(command, await (await open()).readEnvironmentNetwork(environmentId), showNetwork));
  for (const [name, access, description] of [
    ["open", "open", "Block nothing. The destinations then only say what the machine is meant to reach"], ["restrict", "restricted", "Let the machine reach its destinations and nothing else"],
  ] as const) {
    subcommand(network, name, description)
      .argument("<environment>", "environment ID", id)
      .action(async (environmentId: string, _flags: unknown, command: Command) => print(command, await (await open()).updateEnvironmentNetwork(environmentId, { access }), showNetwork));
  }
  subcommand(network, "allow", "Add a destination, or replace the one with this name")
    .argument("<environment>", "environment ID", id)
    .argument("<name>", "name of the destination, such as ledger-db", id)
    .requiredOption("--host <host>", "DNS name, *.name for everything below it, IP address, or range such as 10.20.0.0/16")
    .option("--port <number>", "TCP port, 443 when omitted (repeatable)", (value: string, previous: number[] = []) => [...previous, port(value)])
    .option("--description <text>", "What it is for")
    .option("--create-only", "Refuse to replace a destination that exists")
    .action(async (environmentId: string, name: string, { host: address, port: ports, description, createOnly }: AllowFlags, command: Command) =>
      print(command, await (await open()).updateEnvironmentNetwork(environmentId, { destinations: { [name]: { host: address, ports, description } }, createOnly }), showNetwork));
  subcommand(network, "remove", "Remove a destination")
    .argument("<environment>", "environment ID", id)
    .argument("<name>", "name of the destination", id)
    .action(async (environmentId: string, name: string, _flags: unknown, command: Command) => print(command, await (await open()).updateEnvironmentNetwork(environmentId, { removeDestinations: [name] }), showNetwork));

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

function variableSource({ value, credential: credentialId, providerId, vault }: SourceFlags): EnvironmentVariableSourceView {
  if (value !== undefined) return { type: "value", value };
  if (credentialId !== undefined) return { type: "credential", credentialId, vault };
  if (providerId !== undefined) return { type: "providerKey", providerId, vault };
  throw new UsageError("Say what the variable holds: --value, --credential or --provider-id.");
}

const SHOWN_VALUE = 40;

function describeSource({ source, as }: EnvironmentVariableView): string {
  const from = source.type === "credential" ? `credential ${source.credentialId}` : source.type === "providerKey" ? `provider ${source.providerId}`
    : `value ${source.value.length > SHOWN_VALUE ? `${source.value.slice(0, SHOWN_VALUE)}…` : source.value}`;
  return as === "file" ? `${from} (as file)` : from;
}

/** Whether a switch to read was refused because the machine could not sync a last time. The runtime has no code of its own for it. */
async function staysEditable(client: LightspeedClient, environmentId: string, workspaceId: string, error: unknown): Promise<boolean> {
  if (!(error instanceof LightspeedApiError) || error.kind !== "rejected") return false;
  // The refusal says more than a failure of this question would.
  const { workspaces } = await client.listEnvironmentWorkspaces(environmentId).catch(() => ({ workspaces: [] }));
  return workspaces.some(connection => connection.workspaceId === workspaceId && connection.access === "edit");
}

const SYNC_STATES: Record<EnvironmentWorkspaceSyncView["status"], string> = { upToDate: "up to date", syncing: "syncing", waiting: "waiting", stopped: "stopped" };

const LEFT_BEHIND: Record<EnvironmentWorkspaceLeftBehindReason, string> = {
  generated: "generated by a program",
  ignored: "excluded by an ignore file or a pattern",
  tooManyNew: "too many new files at once; exclude them, or let them through with --exclude '!pattern' or a higher limit",
  tooLarge: "too large",
  changesTooOften: "changes too often, so it is saved only now and then",
  notAFile: "a link or a device",
  unsupportedName: "its name cannot be saved",
  unreadable: "cannot be read",
  notStorable: "this machine cannot store it",
  other: "held back by the machine",
};

/** What is not the same on both sides, although the sync works. */
function exceptions(workspaceId: string, { leftBehind = [], refused = [] }: EnvironmentWorkspaceSyncView): string[] {
  return [
    ...leftBehind.length ? ["", `Only on the machine, not saved in ${workspaceId}:`] : [],
    ...leftBehind.map(({ path, files, filesTruncated, reason }) => `  ${path}: ${filesTruncated ? "more than " : ""}${files.toLocaleString("en-US")} ${files === 1 ? "file" : "files"} (${LEFT_BEHIND[reason]})`),
    ...refused.length ? ["", `Files of ${workspaceId} that the machine could not take:`] : [],
    ...refused.map(({ path, message }) => `  ${path}: ${message}`),
  ];
}

function folders(workspaces: Workspaces = {}, access: EnvironmentWorkspaceAccess): Record<string, EnvironmentWorkspaceInput> {
  return Object.fromEntries(Object.entries(workspaces).map(([workspaceId, path]) => [workspaceId, { access, path }]));
}

/** Collects `workspace` and `workspace=folder`. */
function workspaceFolder(text: string, previous: Workspaces = {}): Workspaces {
  const [, name, path] = /^([^=]+)(?:=(.+))?$/s.exec(text) ?? [];
  if (name === undefined) throw new InvalidArgumentError("Use workspace or workspace=folder.");
  if (Object.hasOwn(previous, name)) throw new InvalidArgumentError(`${name} is there twice. A workspace has one folder on a machine.`);
  return { ...previous, [name]: path };
}

function describeNetwork({ access, enforcement }: EnvironmentNetworkView): string {
  if (access === "open") return "Open: Lightspeed blocks nothing. The destinations only say what the machine is meant to reach.";
  const more = enforcement && "message" in enforcement && enforcement.message ? ` ${sentence(enforcement.message)}` : "";
  switch (enforcement?.status) {
    case "enforced": return "Restricted and enforced: the machine reaches its destinations and nothing else.";
    case "pending": return `Restricted, but the latest change is pending. Until it is applied, the rules from before it are in place.${more}`;
    default: return `Restricted, but NOT ENFORCED: the machine can still connect to other addresses.${more}`;
  }
}

/** The server gives a reason without a capital letter and a full stop. */
function sentence(reason: string): string {
  return `${reason.charAt(0).toUpperCase()}${reason.slice(1)}${/[.!?]$/.test(reason) ? "" : "."}`;
}

/** A table column that is left out while it is empty for every row. */
function column<Row extends object, Key extends keyof Row & string>(rows: readonly Row[], key: Key, title: string): [Key, string][] {
  return rows.some(row => row[key] !== undefined) ? [[key, title]] : [];
}

function port(value: string): number {
  const number = wholeNumber(value);
  if (number < 1 || number > 65_535) throw new InvalidArgumentError("A port is a number from 1 to 65535.");
  return number;
}

/** Collects `name=host[:port,port]`. Only an IPv6 address has several colons, and it needs brackets if ports follow. */
function destination(rule: string, previous: Destinations = {}): Destinations {
  const split = rule.indexOf("=");
  const name = rule.slice(0, split);
  const target = rule.slice(split + 1);
  const [, host, ports] = /^\[([^\]]+)\](?::(.*))?$/.exec(target) ?? /^([^:]+)(?::([^:]*))?$/.exec(target) ?? /^([^[\]]*:[^[\]]*:[^[\]]*)$/.exec(target) ?? [];
  if (split < 1 || !host) throw new InvalidArgumentError("Use name=host or name=host:port,port, with an IPv6 address in brackets.");
  if (Object.hasOwn(previous, name)) throw new InvalidArgumentError(`${name} is there twice. Give every destination a name of its own.`);
  return { ...previous, [name]: { host, ports: ports?.split(",").map(port) } };
}
