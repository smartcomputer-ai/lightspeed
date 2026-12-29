// Measures the time that the runtime adds to an agent's command.
//
//   node scripts/bench/commands.mjs --help
import { accessSync, constants, writeFileSync } from "node:fs";
import os from "node:os";
import path from "node:path";
import { setTimeout as sleep } from "node:timers/promises";
import { fileURLToPath } from "node:url";
import { parseArgs } from "node:util";
import { redact } from "../dev/errors.mjs";
import { CASES, DISTANT, NEAR, caseRows } from "./cases.mjs";
import { summarizeHistory } from "./history.mjs";
import { formatReport, median, p90 } from "./report.mjs";
import { Stack } from "./stack.mjs";

const root = fileURLToPath(new URL("../../", import.meta.url));
const release = path.join(root, process.env.CARGO_TARGET_DIR ?? "target", "release");
const WARMUP = 3;

const HELP = `Measures the time that the runtime adds to an agent's command.

  node scripts/bench/commands.mjs [options]

  --runtime <binary>    default: target/release/lightspeed-runtime
  --daemon <binary>     default: target/release/lightspeed-envd
  --rounds <number>     measured rounds of each case, after ${WARMUP} to warm up (default: 12)
  --distance <ms>       distance of the distant machine, in each direction (default: 20)
  --temporal-defaults   use the default settings of the Temporal server, not those of ./dev.sh
  --temporal-on-disk    let it write its database to a file as in ./dev.sh, not keep it in memory
  --json <file>         also write all numbers to this file
  --help                show this text`;

export function readOptions(args) {
  const { values } = parseArgs({ args, options: {
    runtime: { type: "string", default: path.join(release, "lightspeed-runtime") },
    daemon: { type: "string", default: path.join(release, "lightspeed-envd") },
    rounds: { type: "string", default: "12" },
    distance: { type: "string", default: "20" },
    "temporal-defaults": { type: "boolean", default: false },
    "temporal-on-disk": { type: "boolean", default: false },
    json: { type: "string" },
    help: { type: "boolean", default: false },
  } });
  const number = (name, least) => {
    const value = Number(values[name]);
    if (!Number.isInteger(value) || value < least) throw new Error(`--${name} must be a whole number of at least ${least}.`);
    return value;
  };
  return {
    help: values.help,
    runtime: path.resolve(values.runtime),
    daemon: path.resolve(values.daemon),
    rounds: number("rounds", 1),
    distanceMs: number("distance", 1),
    temporalDefaults: values["temporal-defaults"],
    temporalOnDisk: values["temporal-on-disk"],
    json: values.json && path.resolve(values.json),
  };
}

function requireBinary(name, file) {
  try { accessSync(file, constants.X_OK); }
  catch {
    throw new Error(`There is no ${name} at ${file}. Build an optimized one in ${root} with:

  cargo build --release -p temporal-runtime -p environment-daemon

or name another one with --${name}.`);
  }
}

async function measure(stack, { rounds, distanceMs, temporalDefaults, temporalOnDisk, json }) {
  const loadBefore = os.loadavg()[0];
  await stack.start();
  const cases = [];
  for (const each of CASES) {
    progress(each.rows[0].name + (each.id.startsWith("short-") ? ` (${each.api})` : ""));
    const load = os.loadavg()[0];
    const times = await play(stack, each, rounds);
    cases.push(...caseRows(each, times, WARMUP).map((row) => ({ ...row, medianMs: median(row.samplesMs), p90Ms: p90(row.samplesMs), loadAverage: load })));
  }
  progress("Reading Temporal's history");
  const history = summarizeHistory(await stack.history(NEAR), { skip: WARMUP });
  const medianOf = (id) => cases.find((row) => row.case === id).medianMs;
  const report = {
    temporalSettings: stack.temporalSettings,
    temporalOnDisk,
    loadAverage: [loadBefore, os.loadavg()[0]],
    rounds,
    distanceMs,
    // With its default settings, the server's waiting hides the distance.
    roundTrips: temporalDefaults ? undefined : (medianOf(DISTANT) - medianOf(NEAR)) / (2 * distanceMs),
    cases,
    history,
  };
  console.log(`\n${formatReport(report)}`);
  if (json) {
    const computer = { platform: os.platform(), arch: os.arch(), cpu: os.cpus()[0]?.model, cpus: os.cpus().length };
    writeFileSync(json, `${JSON.stringify({ measuredAt: new Date().toISOString(), computer, ...report }, null, 2)}\n`);
  }
}

/** One session, whose model goes through all rounds of the case in one run. */
async function play(stack, { id, api, machine, round }, rounds) {
  const sessionId = id;
  const model = { providerId: api.startsWith("anthropic") ? "anthropic" : "bench", apiKind: api, model: "bench" };
  const environment = { environmentId: machine };
  await stack.universe("POST", "/sessions", { sessionId, config: { model, environmentUse: { access: "exec" } }, environment });
  const times = stack.model.play(Array.from({ length: WARMUP + rounds }, () => round).flat());
  times.catch(() => {}); // It can already fail before the request below returns.
  const input = { type: "input", items: [{ type: "text", text: "Go." }] };
  const { run } = await stack.universe("POST", `/sessions/${sessionId}/runs`, { source: input });
  const done = new AbortController();
  try {
    return await Promise.race([times, runFailure(stack, `/sessions/${sessionId}/runs/${run.id}`, done.signal)]);
  } finally {
    done.abort();
  }
}

/** Without this, a run that fails would leave the model waiting forever. */
async function runFailure(stack, url, signal) {
  for (;;) {
    await sleep(2_000, undefined, { signal });
    const { run } = await stack.universe("GET", url);
    if (["failed", "cancelled"].includes(run.status)) throw new Error(`The run ${run.status}: ${run.failure?.message ?? "no reason given"}`);
  }
}

function progress(text) {
  console.log(`${new Date().toLocaleTimeString("en-GB")}  ${text}`);
}

async function main() {
  const options = readOptions(process.argv.slice(2));
  if (options.help) return console.log(HELP);
  requireBinary("runtime", options.runtime);
  requireBinary("daemon", options.daemon);
  const stack = new Stack({ ...options, progress });
  const interrupted = Promise.withResolvers();
  for (const signal of ["SIGINT", "SIGTERM", "SIGHUP"]) process.on(signal, () => interrupted.reject(new Error(`Stopped by ${signal}.`)));
  try {
    await Promise.race([measure(stack, options), stack.crashed, interrupted.promise]);
  } finally {
    progress("Removing everything again");
    await stack.stop();
  }
}

if (import.meta.main) {
  try {
    await main();
    process.exit(0);
  } catch (error) {
    console.error(redact([`\n${error.message}`, ...(error.details ?? []), ...(error.cause ? [String(error.cause.message ?? error.cause)] : [])].join("\n")));
    process.exit(1);
  }
}
