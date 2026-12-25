import { Command, Option } from "commander";
import type {
  McpServerAuthPolicy, McpServerCredential, McpServerStatus, McpServerView, RemoteMcpApprovalPolicy, RemoteMcpExecution, RemoteMcpExposure,
} from "@lightspeed-ai/sdk";
import type { ConnectionOptions } from "../connection.js";
import { CliError, escapeControls, printJson, printLine, printRecord, printTable, UsageError, type Host } from "../output.js";
import { camelCase, onOrOff, requestHeaders, signInElsewhere } from "./flags.js";
import { id } from "./resource.js";
import { openUniverse, repeated, subcommand, wantsJson, wholeNumber } from "./shared.js";

interface PutOptions {
  url: string;
  label: string;
  expectedRevision?: number;
  displayName?: string;
  description?: string;
  allowedTool?: string[];
  execution: RemoteMcpExecution;
  exposure: RemoteMcpExposure;
  approval: RemoteMcpApprovalPolicy;
  deferLoading?: boolean;
  allowPrivateNetwork?: boolean;
  status: string;
  authPolicy: keyof typeof AUTH_POLICIES;
  credential?: string;
  credentialVault?: string;
  oauthResource?: string;
  oauthScope?: string[];
  oauthMetadataUrl?: string;
  oauthAuthorizationServer?: string;
  header?: string[];
  headerCredential?: string[];
}

const AUTH_POLICIES = {
  "none": "none", "optional-bearer": "optionalBearer", "required-bearer": "requiredBearer", "optional-oauth": "optionalOAuth", "required-oauth": "requiredOAuth",
} as const;
const STATUSES = ["active", "needs-auth-config", "unverified", "disabled"];
const CREDENTIAL_VAULT = "Vault that holds the credential: a shared vault of the universe, by handle or UUID, or the universe's UUID for its own vault. Without it the credential is looked up through the universe's vaults";

export function mcpCommand(globals: () => ConnectionOptions, host: Host = process): Command {
  const mcp = new Command("mcp").alias("mcps").description("Manage MCP servers and their credentials");
  const { stdout } = host;
  const open = async () => (await openUniverse(globals, host)).client;
  const print = (response: { server: McpServerView }, command: Command) => {
    if (wantsJson(command)) printJson(response, stdout);
    else printRecord(response.server, stdout);
  };

  subcommand(mcp, "tools", "List the tools that a registered MCP server offers now")
    .argument("<server-id>", "The MCP server", id)
    .action(async (serverId: string, _options: unknown, command: Command) => {
      const response = await (await open()).discoverMcpServerTools(serverId);
      if (response.status === "success" && !wantsJson(command)) {
        return printTable(response.tools, [["name", "NAME"], ["description", "DESCRIPTION"]], "The server advertises no tools.", stdout);
      }
      if (wantsJson(command)) printJson(response, stdout);
      else printRecord(response, stdout);
      if (response.status === "failure") throw new CliError(`MCP tool discovery failed: ${response.message}`);
    });

  const put = subcommand(mcp, "put", "Create an MCP server, or replace all its settings")
    .argument("<server-id>", "Id of the server in this universe", id)
    .requiredOption("--url <url>", "Address of the MCP server")
    .requiredOption("--label <label>", "Label that model providers see")
    .option("--expected-revision <revision>", "Replace the server only if it is at this revision", wholeNumber)
    .option("--display-name <name>", "Name shown to people")
    .option("--description <text>", "Description")
    .option("--allowed-tool <tool>", "Offer only this tool (repeatable)", repeated)
    .addOption(new Option("--execution <where>", "Who connects to the server and runs its tools. With provider, a retried generation can run a tool again").choices(["provider", "runtime"]).default("runtime"))
    .addOption(new Option("--exposure <how>", "How the model sees tools that the runtime runs").choices(["inject", "search"]).default("inject"))
    .addOption(new Option("--approval <when>", "When a tool call needs approval").choices(["always", "never"]).default("never"));
  onOrOff(put, "defer-loading", "Let the provider load the tools when it needs them", "Load the tools up front")
    .option("--allow-private-network", "Let the server use the deployment's allowed private addresses")
    .addOption(new Option("--status <status>", "Status to record").choices(STATUSES).default("active"))
    .addOption(new Option("--auth-policy <policy>", "Authentication that the server takes").choices(Object.keys(AUTH_POLICIES)).default("none"))
    .option("--credential <id>", "Credential for the server")
    .option("--credential-vault <vault>", CREDENTIAL_VAULT)
    .option("--oauth-resource <url>", "OAuth resource URL (RFC 8707); the server's address when omitted")
    .option("--oauth-scope <scope>", "Default OAuth scope (repeatable)", repeated)
    .option("--oauth-metadata-url <url>", "Protected resource metadata URL (RFC 9728), tried before the well-known addresses")
    .option("--oauth-authorization-server <url>", "Preferred authorization server when the metadata lists several")
    .option("--header <name=value>", "Extra request header with a plain value that every reader of the server sees (repeatable). Needs runtime execution", repeated)
    .option("--header-credential <name=credential-id>", "Extra request header with the secret of a token credential (repeatable). Needs runtime execution", repeated)
    .action(async (serverId: string, options: PutOptions, command: Command) => {
      const { credential: credentialId, credentialVault: vault, expectedRevision, execution, exposure, approval, deferLoading, displayName, description } = options;
      if (vault !== undefined && credentialId === undefined) throw new UsageError("--credential-vault needs --credential.");
      const authPolicy = authPolicyOf(options);
      const headers = requestHeaders(options.header, options.headerCredential);
      const status = camelCase(options.status) as McpServerStatus;
      print(await (await open()).putMcpServer({
        server: {
          serverId, displayName, serverUrl: options.url, defaultServerLabel: options.label, description, allowedTools: options.allowedTool,
          execution, exposure, approval, deferLoading, allowPrivateNetwork: options.allowPrivateNetwork, authPolicy, headers,
          credential: credentialId === undefined ? undefined : { type: "credential", credentialId, vault },
          status: status === "active" && requiresAuth(authPolicy) && credentialId === undefined ? "needsAuthConfig" : status,
        },
        expectedRevision,
      }), command);
    });

  subcommand(mcp, "list", "List the registered MCP servers")
    .addOption(new Option("--status <status>", "Only servers in this state").choices(STATUSES))
    .action(async ({ status }: { status?: string }, command: Command) => {
      const response = await (await open()).listMcpServers({ status: status === undefined ? undefined : camelCase(status) as McpServerStatus });
      if (wantsJson(command)) return printJson(response, stdout);
      printTable(response.servers ?? [], [["serverId", "ID"], ["displayName", "NAME"], ["status", "STATUS"], ["execution", "EXECUTION"], ["serverUrl", "URL"]],
        "No MCP servers registered.", stdout);
    });

  subcommand(mcp, "read", "Read an MCP server")
    .argument("<server-id>", "The MCP server", id)
    .action(async (serverId: string, _options: unknown, command: Command) => print(await (await open()).readMcpServer(serverId), command));

  subcommand(mcp, "delete", "Delete an MCP server")
    .argument("<server-id>", "The MCP server", id)
    .action(async (serverId: string, _options: unknown, command: Command) => {
      const response = await (await open()).deleteMcpServer(serverId);
      if (wantsJson(command)) printJson(response, stdout);
      else printLine(escapeControls(`Deleted MCP server ${response.server.serverId}.`), stdout);
    });

  /** Write the server as it is with another credential, unless it changes in the meantime. */
  const replaceCredential = async (serverId: string, credential: McpServerCredential | undefined, command: Command) => {
    const client = await open();
    const { revision, createdAtMs: _created, updatedAtMs: _updated, ...server } = (await client.readMcpServer(serverId)).server;
    let { status } = server;
    if (credential && status === "needsAuthConfig") status = "active";
    if (!credential && requiresAuth(server.authPolicy)) status = "needsAuthConfig";
    print(await client.putMcpServer({ server: { ...server, credential, status }, expectedRevision: revision }), command);
  };
  const credential = mcp.command("credential").alias("credentials").description("Set or clear the credential of an MCP server");

  subcommand(credential, "set", "Use an existing credential for the server")
    .argument("<server-id>", "The MCP server", id)
    .requiredOption("--credential <id>", "The credential")
    .option("--credential-vault <vault>", CREDENTIAL_VAULT)
    .action((serverId: string, { credential: credentialId, credentialVault: vault }: { credential: string; credentialVault?: string }, command: Command) =>
      replaceCredential(serverId, { type: "credential", credentialId, vault }, command));

  subcommand(credential, "clear", "Remove the server's credential")
    .argument("<server-id>", "The MCP server", id)
    .action((serverId: string, _options: unknown, command: Command) => replaceCredential(serverId, undefined, command));

  signInElsewhere(mcp, "Sign-in happens in the Platform: open the MCP server in the web app and choose Connect.");
  return mcp;
}

function authPolicyOf(options: PutOptions): McpServerAuthPolicy {
  const { oauthResource, oauthScope, oauthMetadataUrl, oauthAuthorizationServer, url } = options;
  const type = AUTH_POLICIES[options.authPolicy];
  if (type === "optionalOAuth" || type === "requiredOAuth") {
    return { type, resource: oauthResource ?? url, scopes_default: oauthScope, protected_resource_metadata_url: oauthMetadataUrl, authorization_server: oauthAuthorizationServer };
  }
  if ([oauthResource, oauthScope, oauthMetadataUrl, oauthAuthorizationServer].some(option => option !== undefined)) {
    throw new CliError("The --oauth-* options need --auth-policy optional-oauth or required-oauth.");
  }
  return { type };
}

function requiresAuth({ type }: McpServerAuthPolicy): boolean {
  return type === "requiredBearer" || type === "requiredOAuth";
}
