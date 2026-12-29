// Memory and processor time of the runtime and the daemons.
import { execFile } from "node:child_process";
import { promisify } from "node:util";

const INTERVAL_MS = 250;

/** What `ps` says of these processes: resident bytes and milliseconds of processor time. */
export async function usageOf(pids) {
  const { stdout } = await promisify(execFile)("ps", ["-o", "pid=,rss=,time=", "-p", pids.join(",")]);
  return parseUsage(stdout);
}

export function parseUsage(text) {
  return new Map(text.trim().split("\n").map((line) => {
    const [pid, rss, time] = line.trim().split(/\s+/);
    return [Number(pid), { residentBytes: Number(rss) * 1024, processorMs: processorMs(time) }];
  }));
}

/** `1-02:03:04`, `02:03:04` or `3:04.56`, in milliseconds. */
function processorMs(time) {
  const [days, clock] = time.includes("-") ? time.split("-") : ["0", time];
  const seconds = clock.split(":").reduce((total, part) => total * 60 + Number(part), 0);
  return Math.round((Number(days) * 86_400 + seconds) * 1_000);
}

/**
 * Watches named processes while `work` runs. Resolves to its result, how long it took,
 * and for each name the processor time it used and its memory: before, at most and after.
 */
export async function watched(processes, work) {
  const pids = Object.values(processes);
  const peaks = new Map(pids.map((pid) => [pid, 0]));
  const look = async () => {
    const usage = await usageOf(pids);
    for (const [pid, { residentBytes }] of usage) peaks.set(pid, Math.max(peaks.get(pid), residentBytes));
    return usage;
  };
  const before = await look();
  let looking = Promise.resolve();
  const timer = setInterval(() => { looking = looking.then(look).catch(() => {}); }, INTERVAL_MS);
  const startedAt = performance.now();
  try {
    const result = await work();
    const tookMs = performance.now() - startedAt;
    clearInterval(timer);
    await looking;
    const after = await look();
    const usage = Object.fromEntries(Object.entries(processes).map(([name, pid]) => [name, {
      processorMs: after.get(pid).processorMs - before.get(pid).processorMs,
      beforeBytes: before.get(pid).residentBytes,
      residentBytes: after.get(pid).residentBytes,
      peakBytes: peaks.get(pid),
    }]));
    return { result, tookMs, usage };
  } finally {
    clearInterval(timer);
  }
}
