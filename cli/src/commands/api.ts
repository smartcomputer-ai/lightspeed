import { open, rm, type FileHandle } from "node:fs/promises";
import { resolve as resolvePath } from "node:path";
import { Command, Option } from "commander";
import { OPERATION_INFO, prepareHttpRequest, type OperationId, type OperationParams } from "@lightspeed-ai/sdk";
import { HTTP_OPERATIONS } from "@lightspeed-ai/sdk/server";
import { errorText } from "../chat/session.js";
import { openConnection, type Connection } from "../connection.js";
import { CliError, printJson, printLine, type Host } from "../output.js";
import { openUniverse, readJsonFile, type CommandFactory } from "./shared.js";

type Params = Record<string, unknown>;

/** Runs an operation that the runtime's catalog does not have, such as one of Platform's. Undefined if it does not know the operation either. */
export type OperationResolver = (operation: string, params: Params, connection: Connection) => Promise<unknown> | undefined;

/** Where a response has a secret that is shown only once. */
export const SECRET_FIELDS = ["secret", "clientSecret"] as const;

/** Where a newly issued secret goes. */
export interface SecretOutput { outputSecret?: string; showSecret?: boolean }

export const apiCommand = apiCommandWith();

/** Operations that issue a secret which is shown only once. They must not run before it is clear where it goes. */
export const SECRET_OPERATIONS: ReadonlySet<string> = new Set<OperationId>(["environments/registration-keys/create", "environments/registration-keys/rotate"]);

/** `issuesSecret` names the resolver's operations of that kind. */
export function apiCommandWith(resolver?: OperationResolver, issuesSecret: (operation: string) => boolean = () => false): CommandFactory {
  return (globals, host = process) => secretOutputOptions(new Command("api").description("Call an API operation with JSON parameters"))
    .argument("<operation>", "operation ID, such as profiles/list")
    .option("--params <file>", "JSON file with the operation's parameters; none when omitted")
    .action(async (operation: string, { params: file, ...output }: SecretOutput & { params?: string }) => {
      const params = file === undefined ? {} : await readJsonFile(file, host);
      if (params === null || typeof params !== "object" || Array.isArray(params)) throw new CliError("The parameters must be a JSON object.");
      const known = isOperation(operation);
      if (known) checkRequest(operation, params as Params);
      else if (!resolver) throw new CliError(`Unknown operation ${operation}.`);
      const call = async () => {
        if (known) {
          const { client } = OPERATION_INFO[operation].scope === "universe" ? await openUniverse(globals, host) : await openConnection(globals(), host.env);
          return client.call(operation, params as OperationParams<typeof operation>);
        }
        const response = resolver!(operation, params as Params, await openConnection(globals(), host.env));
        if (!response) throw new CliError(`Unknown operation ${operation}.`);
        return response;
      };
      printJson(await keepSecret(output, SECRET_OPERATIONS.has(operation) || issuesSecret(operation), host, call) ?? null, host.stdout);
    });
}

export function secretOutputOptions(command: Command): Command {
  return command
    .addOption(new Option("--output-secret <file>", "Write a newly issued secret to this new file, which only you may read").conflicts("showSecret"))
    .option("--show-secret", "Print a newly issued secret with the response");
}

/** Run a request that may issue a secret. The secret goes to the chosen file, and stays in the response only for `--show-secret`. */
export async function keepSecret<T>({ outputSecret, showSecret }: SecretOutput, required: boolean, host: Host, request: () => Promise<T>): Promise<T> {
  if (required && !showSecret && outputSecret === undefined) throw new CliError("This issues a key that is shown only once. Pass --output-secret <file> or --show-secret.");
  const path = outputSecret === undefined ? undefined : resolvePath(host.cwd(), outputSecret);
  let file: FileHandle | undefined;
  if (path !== undefined) {
    // Before the request, because a secret that cannot be saved is lost.
    try { file = await open(path, "wx", 0o600); }
    catch (error) { throw new CliError(`Cannot create ${path} for the secret: ${errorText(error)}`); }
  }
  let saved = false;
  try {
    const response = await request();
    const field = SECRET_FIELDS.find(name => response !== null && typeof response === "object" && typeof (response as Params)[name] === "string");
    if (field === undefined) return response;
    const secret = (response as Params)[field] as string;
    try {
      await file?.writeFile(`${secret}\n`);
      await file?.sync();
    } catch (error) {
      printLine(secret, host.stderr);
      throw new CliError(`Cannot write the secret to ${path}: ${errorText(error)}. It is printed above, because it is shown only once.`);
    }
    saved = true;
    if (showSecret) return response;
    if (!file) printLine("The secret is left out. Pass --output-secret <file> or --show-secret to get one.", host.stderr);
    return { ...response, [field]: undefined };
  } finally {
    await file?.close();
    if (path !== undefined && !saved) await rm(path, { force: true });
  }
}

function isOperation(operation: string): operation is OperationId {
  return Object.hasOwn(OPERATION_INFO, operation);
}

function checkRequest(operation: OperationId, params: Params): void {
  if (HTTP_OPERATIONS[operation].transfer !== "json") {
    throw new CliError(`${operation} streams or transfers a file, and this command only handles JSON. Use the command of that resource.`);
  }
  try { prepareHttpRequest(operation, params as OperationParams<OperationId>, { endpoint: "http://localhost", universe: "any" }); }
  catch (error) { throw new CliError(`${errorText(error)}.`); }
}
