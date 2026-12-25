import { createHash } from "node:crypto";
import { createReadStream } from "node:fs";
import { readFile, stat } from "node:fs/promises";
import type { BlobPutResult, LightspeedClient } from "@lightspeed-ai/sdk";
import { errorText } from "../chat/session.js";
import { CliError } from "../output.js";
import { buildTree, encodeManifest, type FileEntry, type Manifest, manifestOf, pathParts, refOf, walk } from "./manifest.js";
import type { DirectoryScan, Skipped } from "./scan.js";
import { inParallel, meter, type TransferOptions, withFileErrors } from "./transfer.js";

const MiB = 1024 ** 2;
const MAX_PARTS = 10_000;
/** Larger files go up in a request of their own, which needs less memory than base64 in JSON, */
const STREAM_FROM = MiB;
/** and still larger ones one after another: fetch keeps a request's body in memory until it has the answer. */
const SEQUENTIAL_FROM = 16 * MiB;
const RUNTIME_UPLOAD_LIMIT = 512 * MiB;

/** A file for a workspace: a local file, read only when it is uploaded, or bytes that are already here. */
export interface WorkspaceFile {
  /** Where the workspace has it: absolute, with `/` between the parts. */
  path: string;
  source: { file: string } | { bytes: Uint8Array };
  executable: boolean;
}

export interface SnapshotPlan {
  /** The manifest exactly as the runtime stores it. */
  manifest: unknown;
  /** The reference that committing the manifest yields. */
  snapshotRef: string;
  files: number;
  bytes: number;
}

export interface UploadOptions extends TransferOptions {
  /** Most bytes and files in one `blobs/put` request. */
  putBatchBytes?: number;
  putBatchFiles?: number;
  /** Most references in one `blobs/has` request, which sends them in its URL. */
  hasBatchRefs?: number;
  /** Larger files go up in parts of this size. The runtime limits the size of one upload. */
  partBytes?: number;
}

/** Batches are small because each is in memory several times over, as base64 and as JSON. Larger ones are not faster. */
export const UPLOAD_DEFAULTS = { putBatchBytes: 2 * MiB, putBatchFiles: 128, hasBatchRefs: 64, partBytes: 256 * MiB } as const;

export interface UploadCounts { uploadedBlobs: number; uploadedBytes: number; reusedBlobs: number; reusedBytes: number }

export interface UploadSummary extends UploadCounts {
  root: string;
  snapshotRef: string;
  files: number;
  bytes: number;
  skippedPaths: number;
  warnings?: Skipped[];
}

/** One content to upload, whatever number of files has it. */
interface Content { ref: string; size: number; source: WorkspaceFile["source"] }

/** Hash the files and build the manifest that names them. Sends nothing. `directories` adds empty ones. */
export function planSnapshot(files: readonly WorkspaceFile[], directories: readonly string[] = []): Promise<SnapshotPlan> {
  return withFileErrors(async () => {
    const entries = files.map(({ path, source, executable }) => ({ path, source, entry: { kind: "file", blob_ref: "", size_bytes: 0, executable } as FileEntry }));
    const root = buildTree(entries, directories);
    await inParallel(entries, async ({ source, entry }) => { [entry.blob_ref, entry.size_bytes] = await hashSource(source); }, 8);
    const manifest = manifestOf(root);
    return { manifest, snapshotRef: refOf(encodeManifest(manifest)), ...manifest.totals };
  });
}

async function hashSource(source: WorkspaceFile["source"]): Promise<[ref: string, size: number]> {
  return "bytes" in source ? [refOf(source.bytes), source.bytes.length] : hashFile(source.file);
}

export function hashFile(path: string): Promise<[ref: string, size: number]> {
  return hashChunks(createReadStream(path, { highWaterMark: 256 * 1024 }));
}

async function hashChunks(chunks: AsyncIterable<Uint8Array>): Promise<[ref: string, size: number]> {
  const hash = createHash("sha256");
  let size = 0;
  for await (const chunk of chunks) {
    hash.update(chunk);
    size += chunk.length;
  }
  return [`sha256:${hash.digest("hex")}`, size];
}

/** Upload the blobs that the universe lacks, then commit the manifest. Resolves with the snapshot's reference. */
export async function uploadSnapshot(client: LightspeedClient, files: readonly WorkspaceFile[], plan: SnapshotPlan, options: UploadOptions = {}): Promise<string> {
  await uploadFiles(client, files, plan, options);
  return commitSnapshot(client, plan);
}

/** Upload a scanned directory as a snapshot. */
export async function uploadDirectory(client: LightspeedClient, { root, files, directories, warnings }: DirectoryScan, options: UploadOptions = {}): Promise<UploadSummary> {
  const plan = await planSnapshot(files, directories);
  const counts = await uploadFiles(client, files, plan, options);
  const snapshotRef = await commitSnapshot(client, plan);
  return { root, snapshotRef, files: plan.files, bytes: plan.bytes, ...counts, skippedPaths: warnings.length, ...(warnings.length ? { warnings } : {}) };
}

async function commitSnapshot(client: LightspeedClient, { manifest, files, bytes }: SnapshotPlan): Promise<string> {
  const committed = await client.commitSnapshot({ manifest });
  if (committed.files !== files || committed.bytes !== bytes) {
    throw new CliError(`The server committed ${committed.files} files and ${committed.bytes} bytes, but the snapshot has ${files} files and ${bytes} bytes.`);
  }
  return committed.snapshotRef;
}

/** Upload the blobs that the universe lacks, each once, without committing a snapshot. */
export function uploadFiles(client: LightspeedClient, files: readonly WorkspaceFile[], plan: SnapshotPlan, options: UploadOptions = {}): Promise<UploadCounts> {
  return withFileErrors(async () => {
    const { putBatchBytes, putBatchFiles, hasBatchRefs, partBytes } = { ...UPLOAD_DEFAULTS, ...options };
    const contents = contentsOf(files, plan);
    const existing = await existingBlobs(client, contents.map(({ ref }) => ref), hasBatchRefs);
    const missing = contents.filter(({ ref }) => !existing.has(ref));
    const reused = contents.filter(({ ref }) => existing.has(ref));
    const advance = meter("Uploading", totalSize(missing), options);
    const streamFrom = Math.min(STREAM_FROM, putBatchBytes);
    const small = batches(missing.filter(({ size }) => size <= streamFrom), putBatchFiles, putBatchBytes);
    const large = missing.filter(({ size }) => size > streamFrom && size <= SEQUENTIAL_FROM);
    const settings = { partBytes: Math.max(partBytes, 1), hasBatchRefs, advance };
    await inParallel([...small, ...large], (work, signal) => Array.isArray(work) ? sendBatch(client, work, advance, signal) : sendAlone(client, work, settings, signal));
    await inParallel(missing.filter(({ size }) => size > Math.max(streamFrom, SEQUENTIAL_FROM)), (content, signal) => sendAlone(client, content, settings, signal), 1);
    return { uploadedBlobs: missing.length, uploadedBytes: totalSize(missing), reusedBlobs: reused.length, reusedBytes: totalSize(reused) };
  });
}

function contentsOf(files: readonly WorkspaceFile[], plan: SnapshotPlan): Content[] {
  const entries = new Map(walk((plan.manifest as Manifest).root.entries));
  const contents = new Map<string, Content>();
  for (const { path, source } of files) {
    const entry = entries.get(`/${pathParts(path).join("/")}`);
    if (entry?.kind !== "file") throw new Error(`The plan does not have the file ${path}`);
    if (!contents.has(entry.blob_ref)) contents.set(entry.blob_ref, { ref: entry.blob_ref, size: entry.size_bytes, source });
  }
  return [...contents.values()];
}

async function existingBlobs(client: LightspeedClient, refs: readonly string[], batchRefs: number): Promise<Set<string>> {
  const existing = new Set<string>();
  const size = Math.max(batchRefs, 1);
  const requests = Array.from({ length: Math.ceil(refs.length / size) }, (_, index) => refs.slice(index * size, (index + 1) * size));
  await inParallel(requests, async (blobRefs, signal) => {
    const { blobs = [] } = await client.hasBlobs({ blobRefs, signal });
    if (blobs.length !== blobRefs.length) throw new CliError(`The server answered for ${blobs.length} blobs when asked about ${blobRefs.length}.`);
    for (const { blobRef, exists } of blobs) if (exists) existing.add(blobRef);
  });
  return existing;
}

function batches(contents: readonly Content[], maxFiles: number, maxBytes: number): Content[][] {
  const result: Content[][] = [];
  let bytes = 0;
  for (const content of contents) {
    const last = result.at(-1);
    if (last && last.length < maxFiles && (bytes === 0 || bytes + content.size <= maxBytes)) { last.push(content); bytes += content.size; }
    else { result.push([content]); bytes = content.size; }
  }
  return result;
}

async function sendBatch(client: LightspeedClient, batch: readonly Content[], advance: (bytes: number) => void, signal: AbortSignal): Promise<void> {
  const blobs = await Promise.all(batch.map(async ({ ref, source }) => {
    if ("bytes" in source) return { bytesBase64: Buffer.from(source.bytes).toString("base64") };
    const bytes = await readFile(source.file);
    if (refOf(bytes) !== ref) throw changed(source.file);
    return { bytesBase64: bytes.toString("base64") };
  }));
  const { blobs: stored = [] } = await client.putBlobs({ blobs, signal });
  if (stored.length !== batch.length) throw new CliError(`The server stored ${stored.length} of ${batch.length} files.`);
  batch.forEach((content, index) => checkStored(content, stored[index]!));
  advance(totalSize(batch));
}

interface SendSettings { partBytes: number; hasBatchRefs: number; advance: (bytes: number) => void }

/** Upload one large file. */
async function sendAlone(client: LightspeedClient, content: Content, settings: SendSettings, signal: AbortSignal): Promise<void> {
  const { ref, size, source } = content;
  const { partBytes, advance } = settings;
  const name = "file" in source ? source.file : "generated content";
  const send = async (part: Part) => checkStored(part, await client.uploadBlob(part.ref, ReadableStream.from(counted(readPart(source, part), advance)), { contentLength: part.size, signal }));
  try {
    if ("file" in source && (await stat(source.file)).size !== size) throw changed(name);
    if (size > MAX_PARTS * partBytes) throw new CliError(`${name} would need more than ${MAX_PARTS} parts, which is the most that can be joined. Use a larger --part-bytes.`);
    if (size <= partBytes) await send({ ref, start: 0, size });
    else await sendParts(client, content, send, settings, signal);
  } catch (error) {
    if (signal.aborted || error instanceof CliError) throw error;
    const hint = Math.min(size, partBytes) > RUNTIME_UPLOAD_LIMIT
      ? "Use a smaller --part-bytes, or raise the runtime's LIGHTSPEED_GATEWAY_MAX_BLOB_UPLOAD_BYTES."
      : "If it changed meanwhile, run the command again.";
    throw new CliError(`Cannot upload ${name} (${size} bytes): ${errorText(error).replace(/\.?$/, ".")} ${hint}`, { cause: error });
  }
}

interface Part { ref: string; start: number; size: number }

/** Not through `openAsBlob`, which gets the size of files over 4 GiB wrong. */
function readPart(source: Content["source"], { start, size }: Pick<Part, "start" | "size">): AsyncIterable<Uint8Array> {
  if ("bytes" in source) return new Blob([source.bytes.subarray(start, start + size) as Uint8Array<ArrayBuffer>]).stream();
  return createReadStream(source.file, { start, end: start + size - 1, highWaterMark: 256 * 1024 });
}

async function* counted(chunks: AsyncIterable<Uint8Array>, advance: (bytes: number) => void): AsyncGenerator<Uint8Array> {
  for await (const chunk of chunks) { advance(chunk.length); yield chunk; }
}

/** Upload a file in parts and join them. Parts that the universe has already are skipped, so a later attempt continues. */
async function sendParts(client: LightspeedClient, content: Content, send: (part: Part) => Promise<void>, { partBytes, hasBatchRefs, advance }: SendSettings, signal: AbortSignal): Promise<void> {
  const { ref, size, source } = content;
  const parts: Part[] = [];
  for (let start = 0; start < size; start += partBytes) {
    signal.throwIfAborted();
    const part = { start, size: Math.min(partBytes, size - start) };
    parts.push({ ...part, ref: (await hashChunks(readPart(source, part)))[0] });
  }
  const stored = await existingBlobs(client, [...new Set(parts.map(part => part.ref))], hasBatchRefs);
  for (const part of parts) {
    if (stored.has(part.ref)) { advance(part.size); continue; }
    await send(part);
    stored.add(part.ref);
  }
  checkStored(content, await client.composeBlob(ref, { parts: parts.map(part => part.ref), sizeBytes: size, signal }));
}

function checkStored({ ref, size }: { ref: string; size: number }, stored: BlobPutResult): void {
  if (stored.blobRef !== ref || stored.bytes !== size) throw new CliError(`The server stored ${stored.blobRef} with ${stored.bytes} bytes instead of ${ref} with ${size} bytes. If a file changed meanwhile, run the command again.`);
}

function changed(file: string): CliError {
  return new CliError(`${file} changed while it was read. Run the command again.`);
}

function totalSize(contents: readonly { size: number }[]): number {
  return contents.reduce((total, { size }) => total + size, 0);
}
