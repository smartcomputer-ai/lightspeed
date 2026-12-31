import { openAsBlob } from "node:fs";
import { writeFile } from "node:fs/promises";
import { basename, extname, resolve } from "node:path";
import { Option, type Command } from "commander";
import { LightspeedApiError, type LightspeedClient, type ModelCallParams, type ModelCallResponse, type ModelFile, type ModelOperation } from "@lightspeed-ai/sdk";
import type { ConnectionOptions } from "../connection.js";
import { CliError, escapeControls, printJson, printLine, UsageError, type Host } from "../output.js";
import { readJson } from "./profile-import.js";
import { openUniverse, repeated, subcommand, wantsJson } from "./shared.js";

export const OPERATIONS: readonly ModelOperation[] = ["generate", "decide", "image", "transcribe"];

interface CallFlags { operation?: ModelOperation; file?: string[]; input?: string; options?: string; output?: string }
type Input = Record<string, unknown>;

export function callCommand(model: Command, globals: () => ConnectionOptions, host: Host): void {
  subcommand(model, "call", "Ask a model once, without a session: text or JSON, decisions, images or a transcript")
    .argument("<model>", "PROVIDER/API/MODEL, from the columns of `lightspeed model list`")
    .argument("[prompt...]", "Text for the model: its content, or what an image shows")
    .addOption(new Option("--operation <operation>", "What the model does. Follows from its API when left out").choices(OPERATIONS))
    .option("--file <path>", "File to look at, edit or transcribe (repeatable). It is sent to the model's provider", repeated)
    .option("--input <file or JSON>", "Other fields of the input, such as instructions, schema or questions; - reads them from standard input")
    .option("--options <file or JSON>", "Settings that the model has, such as {\"quality\":\"low\"}")
    .option("--output <path>", "Where to save the image that the model makes. Several get a number. Default: the next free name in this directory")
    .action(async (id: string, words: string[], flags: CallFlags, command: Command) => {
      const model = modelRoute(id);
      const operation = flags.operation ?? operationOf(model.apiKind);
      const [given, options] = [await jsonObject(flags.input, "--input", host), await jsonObject(flags.options, "--options", host)];
      const { client } = await openUniverse(globals, host);
      const files: ModelFile[] = [];
      for (const path of flags.file ?? []) files.push(await upload(client, resolve(host.cwd(), path)));
      const input = { ...given, ...inputOf(operation, words.join(" "), files, given ?? {}) };
      // The runtime checks the input, and its errors name the field.
      const response = await ask(client, { model, operation, input, ...options && { options } } as unknown as ModelCallParams, host);
      const json = wantsJson(command);
      // First, because the answer is paid for whatever happens to its images.
      if (json) printJson(response, host.stdout);
      if (response.images) return saveImages(client, response.images, flags.output, json ? host.stderr : host.stdout, host);
      if (json) return;
      if (response.text != null) printLine(printable(response.text), host.stdout);
      else printJson(response.json ?? response.answers, host.stdout);
    });
}

/** The name of a model can have slashes itself. */
function modelRoute(id: string) {
  const [, providerId, apiKind, model] = /^([^/]+)\/([^/]+)\/(.+)$/.exec(id) ?? [];
  if (!providerId || !apiKind || !model) throw new UsageError(`${id} is not PROVIDER/API/MODEL, such as openai/openai:responses/MODEL. \`lightspeed model list --operation generate\` shows the three parts.`);
  return { providerId, apiKind, model };
}

function operationOf(apiKind: string): ModelOperation {
  const api = apiKind.slice(apiKind.indexOf(":") + 1);
  return api === "decisions" ? "decide" : api === "images" ? "image" : api === "audio-transcriptions" ? "transcribe" : "generate";
}

async function jsonObject(source: string | undefined, flag: string, host: Host): Promise<Input | undefined> {
  if (source === undefined) return undefined;
  const { value } = await readJson(source, host);
  if (value === null || typeof value !== "object" || Array.isArray(value)) throw new CliError(`${flag} needs a JSON object.`);
  return value as Input;
}

/** What the prompt and the files are for the operation. They come after content from `--input`. */
function inputOf(operation: ModelOperation, prompt: string, files: ModelFile[], given: Input): Input {
  if (operation === "image") return { ...prompt && { prompt }, ...files.length && { images: files } };
  if (operation === "transcribe") {
    if (files.length > 1) throw new UsageError("Transcribe one file at a time.");
    return { ...prompt && { prompt }, ...files.length && { audio: files[0] } };
  }
  if (!prompt && !files.length) return {};
  const content = given.content === undefined ? [] : typeof given.content === "string" ? [{ text: given.content }] : given.content as unknown[];
  return { content: [...content, ...prompt ? [{ text: prompt }] : [], ...files] };
}

async function upload(client: LightspeedClient, path: string): Promise<ModelFile> {
  let file: Blob;
  try { file = await openAsBlob(path); }
  catch (error) { throw new CliError(`Cannot read ${path}: ${error instanceof Error ? error.message : error}`); }
  const { blobRef } = await client.uploadFile(file);
  return { blobRef, name: basename(path) };
}

/** An incomplete answer is an error, but what did arrive can still be useful. */
async function ask(client: LightspeedClient, params: ModelCallParams, host: Host): Promise<ModelCallResponse> {
  try { return await client.callModel(params); }
  catch (error) {
    const text = error instanceof LightspeedApiError ? error.data.partialText : undefined;
    if (text) printLine(`The incomplete answer:\n${printable(text)}\n`, host.stderr);
    throw error;
  }
}

/** The images are paid for, so one that can't be saved doesn't keep the others from it, and its reference is printed. */
async function saveImages(client: LightspeedClient, images: NonNullable<ModelCallResponse["images"]>, output: string | undefined, out: NodeJS.WritableStream, host: Host): Promise<void> {
  const failed: string[] = [];
  for (const [index, image] of images.entries()) {
    try {
      const bytes = await client.readBlobBytes(image.blobRef);
      // The name comes from the server, which has no say about the directory.
      const path = output === undefined ? await saveAsNew(basename(image.name) || "image", bytes, host) : images.length === 1 ? output : numbered(output, index + 1);
      if (output !== undefined) await writeFile(resolve(host.cwd(), path), bytes);
      printLine(escapeControls(`${path}  ${image.width}x${image.height}`), out);
    } catch (error) { failed.push(`${image.blobRef}: ${error instanceof Error ? error.message : error}`); }
  }
  if (failed.length) throw new CliError(`Not saved:\n${failed.join("\n")}\nThe runtime keeps them for a while, and its API returns each by this reference.`);
}

/** Saves under the next free name, so that a second call keeps the images of the first. */
async function saveAsNew(name: string, bytes: Uint8Array, host: Host): Promise<string> {
  for (let number = 1; ; number++) {
    const path = number === 1 ? name : numbered(name, number);
    try {
      await writeFile(resolve(host.cwd(), path), bytes, { flag: "wx" });
      return path;
    } catch (error) { if ((error as NodeJS.ErrnoException).code !== "EEXIST") throw error; }
  }
}

function numbered(path: string, number: number): string {
  const extension = extname(path);
  return `${path.slice(0, path.length - extension.length)}-${number}${extension}`;
}

/** Text keeps its lines, and nothing in it can drive the terminal. */
function printable(text: string): string {
  return text.split("\n").map(line => escapeControls(line)).join("\n");
}
