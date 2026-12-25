import { CliError } from "../output.js";

export interface TransferOptions {
  /** Called with what a person may want to see while a transfer runs. */
  progress?: (text: string) => void;
}

const MiB = 1024 ** 2;
const REPORT_FROM = 8 * MiB;
const REPORT_EVERY_MS = 200;

/** Work on a few items at a time. The first failure stops the others and is thrown once they have stopped. */
export async function inParallel<Item>(items: readonly Item[], work: (item: Item, signal: AbortSignal) => Promise<void>, limit = 4): Promise<void> {
  const stop = new AbortController();
  const queue = items.values();
  const worker = async () => {
    try { for (const item of queue) { await work(item, stop.signal); if (stop.signal.aborted) return; } }
    catch (error) { stop.abort(error); }
  };
  await Promise.all(Array.from({ length: Math.min(limit, items.length) }, worker));
  if (stop.signal.aborted) throw stop.signal.reason;
}

/** Turns a problem with a local file into a message for the person at the terminal. */
export async function withFileErrors<Result>(work: () => Promise<Result>): Promise<Result> {
  try { return await work(); }
  catch (error) {
    if (!(error instanceof Error && "syscall" in error)) throw error;
    const reason = /^[A-Z]+: ([^,]+)/.exec(error.message)?.[1] ?? error.message;
    throw new CliError("path" in error ? `Cannot access ${error.path}: ${reason}.` : `${error.message}.`, { cause: error });
  }
}

/** Counts bytes and reports them now and then, unless there are too few to wait for. */
export function meter(verb: string, total: number, { progress }: TransferOptions): (bytes: number) => void {
  let done = 0;
  let reported = 0;
  return bytes => {
    done += bytes;
    const now = Date.now();
    if (!progress || total < REPORT_FROM || (now - reported < REPORT_EVERY_MS && done < total)) return;
    reported = now;
    progress(`${verb} ${size(done)} of ${size(total)} (${Math.floor(done / total * 100)}%)`);
  };
}

function size(bytes: number): string {
  return bytes >= 1024 * MiB ? `${(bytes / 1024 / MiB).toFixed(2)} GiB` : `${(bytes / MiB).toFixed(1)} MiB`;
}

/** Run a transfer with its progress on the terminal's last line, if a person is watching. */
export async function withProgress<Result>(stderr: NodeJS.WritableStream, quiet: boolean, transfer: (options: TransferOptions) => Promise<Result>): Promise<Result> {
  if (quiet || !("isTTY" in stderr && stderr.isTTY)) return transfer({});
  try { return await transfer({ progress: text => { stderr.write(`\r\x1b[K${text}`); } }); }
  finally { stderr.write("\r\x1b[K"); }
}
