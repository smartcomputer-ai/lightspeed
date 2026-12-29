// The workspace with many files that `workspaces.mjs` connects, and what an agent and a
// person do with it.
import { createHash } from "node:crypto";
import { setTimeout as sleep } from "node:timers/promises";
import { succeeded } from "./cases.mjs";

const FILES_PER_UPLOAD = 500;
const UPLOADS_AT_ONCE = 4;
/** How often a state is looked at that somebody waits for. */
const LOOK_MS = 20;
const PATIENCE_MS = 10 * 60_000;

/** Where file number `index` is. */
export function fileName(index, folders) {
  return `d${index % folders}/f${index}.txt`;
}

/** Text of exactly `bytes` bytes that no other file has. */
export function fileContent(index, bytes) {
  return `${index} `.padEnd(bytes, `line ${index}\n`).slice(0, bytes);
}

/** A snapshot with these files, as the runtime takes it from a client. */
export function manifestOf(files) {
  const root = { entries: {} };
  let bytes = 0;
  for (const { name, ref, size } of files) {
    const parts = name.split("/");
    let folder = root;
    for (const part of parts.slice(0, -1)) folder = folder.entries[part] ??= { kind: "directory", entries: {} };
    folder.entries[parts.at(-1)] = { kind: "file", blob_ref: ref, size_bytes: size, executable: false };
    bytes += size;
  }
  return { schema_version: "lightspeed.vfs.snapshot.v1", root, totals: { files: files.length, bytes } };
}

/** Uploads the files and makes a workspace of them. */
export async function createLibrary(stack, workspaceId, { files, folders, fileBytes }) {
  const all = Array.from({ length: files }, (_, index) => ({ name: fileName(index, folders), size: fileBytes, index }));
  const uploads = Array.from({ length: Math.ceil(files / FILES_PER_UPLOAD) }, (_, index) => all.slice(index * FILES_PER_UPLOAD, (index + 1) * FILES_PER_UPLOAD));
  const upload = async () => {
    for (let batch = uploads.pop(); batch; batch = uploads.pop()) {
      const contents = batch.map(({ index }) => Buffer.from(fileContent(index, fileBytes)));
      batch.forEach((file, index) => { file.ref = `sha256:${createHash("sha256").update(contents[index]).digest("hex")}`; });
      await stack.universe("POST", "/blobs/batch", { blobs: contents.map((content) => ({ bytesBase64: content.toString("base64") })) });
    }
  };
  await Promise.all(Array.from({ length: UPLOADS_AT_ONCE }, upload));
  const { snapshotRef } = await stack.universe("POST", "/vfs/snapshots", { manifest: manifestOf(all) });
  await stack.universe("POST", "/vfs/workspaces", { workspaceId, snapshotRef });
}

/** What a person does in the web app: one changed file. */
export async function changeFile(stack, workspaceId, name, text) {
  const { blobs: [{ blobRef }] } = await stack.universe("POST", "/blobs/batch", { blobs: [{ bytesBase64: Buffer.from(text).toString("base64") }] });
  await stack.universe("PATCH", `/vfs/workspaces/${workspaceId}/files`, { changes: [{ type: "put", path: `/${name}`, blobRef }] });
}

/** Resolves as soon as `look` answers something, to that. */
export async function until(what, look, { everyMs = LOOK_MS, patienceMs = PATIENCE_MS } = {}) {
  for (const deadline = Date.now() + patienceMs; ; await sleep(everyMs)) {
    const found = await look();
    if (found) return found;
    if (Date.now() > deadline) throw new Error(`Waited too long for ${what}.`);
  }
}

/** A connection of a workspace to a machine. */
export class Connection {
  constructor(stack, environmentId, workspaceId) {
    Object.assign(this, { stack, environmentId, workspaceId });
  }

  get #url() { return `/environments/${this.environmentId}/workspaces`; }

  connect(path, access) {
    return this.stack.universe("PUT", this.#url, { workspaces: { [this.workspaceId]: { access, path } } });
  }

  async sync() {
    const { workspaces = [] } = await this.stack.universe("GET", this.#url);
    return workspaces.find(({ workspaceId }) => workspaceId === this.workspaceId)?.sync;
  }

  /** Until the folder has the latest revision of the workspace. */
  upToDate() {
    return until(`${this.workspaceId} on ${this.environmentId}`, async () => {
      const sync = await this.sync();
      if (sync?.status === "stopped") throw new Error(`The sync stopped: ${sync.message}`);
      const { workspace } = await this.stack.universe("GET", `/vfs/workspaces/${this.workspaceId}`);
      return sync?.status === "upToDate" && sync.revision === workspace.revision && sync;
    });
  }

  disconnect() {
    return this.stack.universe("DELETE", `${this.#url}/${this.workspaceId}?force=true`);
  }
}

/** A session on one machine, whose model runs commands. */
export class Agent {
  constructor(stack, environmentId) {
    Object.assign(this, { stack, sessionId: `agent-${environmentId}`, environmentId });
  }

  async start() {
    const model = { providerId: "bench", apiKind: "openai:responses", model: "bench" };
    const environment = { environmentId: this.environmentId };
    await this.stack.universe("POST", "/sessions", { sessionId: this.sessionId, config: { model, environmentUse: { access: "exec" } }, environment });
    return this;
  }

  /**
   * One run with these commands, one after the other. `before` is called when the model is
   * about to ask for the first one. Resolves to the milliseconds of each command, the time
   * from the last answer of the model to the end of the run, and the texts of the results.
   */
  async run(commands, { before, check = succeeded } = {}) {
    let answeredAt;
    const texts = [];
    const steps = commands.map((cmd, index) => ({
      calls: async () => {
        if (index === 0) await before?.();
        return [["exec_command", { cmd, yield_time_ms: 30_000 }]];
      },
      check: ([text]) => {
        check([text]);
        texts.push(text);
        answeredAt = performance.now();
      },
    }));
    const times = this.stack.model.play(steps);
    times.catch(() => {}); // It can already fail before the request below returns.
    const input = { type: "input", items: [{ type: "text", text: "Go." }] };
    const { run } = await this.stack.universe("POST", `/sessions/${this.sessionId}/runs`, { source: input });
    const url = `/sessions/${this.sessionId}/runs/${run.id}`;
    const ended = until(`the end of ${url}`, async () => {
      const { run: { status, failure } } = await this.stack.universe("GET", url);
      if (["failed", "cancelled"].includes(status)) throw new Error(`The run ${status}: ${failure?.message ?? "no reason given"}`);
      return status === "completed";
    }, { everyMs: 10, patienceMs: 30 * 60_000 }).then(() => performance.now());
    const [commandsMs, endedAt] = await Promise.all([times, ended]);
    return { commandsMs, endMs: endedAt - answeredAt, texts };
  }
}
