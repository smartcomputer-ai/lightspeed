// Measures connected workspaces with many files: how long everything takes that people
// and agents wait for, and what it costs the runtime and the machines.
//
//   node scripts/bench/workspaces.mjs --help
import { spawn } from "node:child_process";
import { createHash, randomBytes } from "node:crypto";
import { once } from "node:events";
import { createReadStream, existsSync } from "node:fs";
import { mkdir, open, readFile, rm, writeFile } from "node:fs/promises";
import os from "node:os";
import path from "node:path";
import { setTimeout as sleep } from "node:timers/promises";
import { fileURLToPath } from "node:url";
import { parseArgs } from "node:util";
import { redact } from "../dev/errors.mjs";
import { Agent, Connection, changeFile, createLibrary, fileName, until } from "./library.mjs";
import { median, table } from "./report.mjs";
import { Stack } from "./stack.mjs";
import { watched } from "./usage.mjs";

const root = fileURLToPath(new URL("../../", import.meta.url));
const release = path.join(root, process.env.CARGO_TARGET_DIR ?? "target", "release");

const LIBRARY = "library";
const FILE_BYTES = 3_000;
/** What the machines do on their own after a change has settled. */
const QUIET_MS = 6_000;

/** A web application with the usual tools: a few hundred packages. */
const PACKAGE = {
  name: "bench", version: "1.0.0", private: true,
  dependencies: { express: "^5.0.0", lodash: "^4.17.21", react: "^19.0.0", "react-dom": "^19.0.0", "date-fns": "^4.0.0" },
  devDependencies: { eslint: "^9.0.0", jest: "^30.0.0", prettier: "^3.0.0", typescript: "^5.0.0", vite: "^7.0.0", webpack: "^5.0.0" },
};

/** The parts in their order. Each begins with quiet machines and leaves them so. */
const PARTS = { first, idle, commands, changes, ends, many, npm, large };

const HELP = `Measures connected workspaces with many files.

  node scripts/bench/workspaces.mjs [options]

  --runtime <binary>    default: target/release/lightspeed-runtime
  --daemon <binary>     default: target/release/lightspeed-envd
  --files <number>      files in the workspace, of ${FILE_BYTES} bytes each (default: 50000)
  --folders <number>    folders that they are in (default: 1000)
  --rounds <number>     how often each time is measured (default: 5)
  --first <number>      how often the first sync is measured (default: 3)
  --distance <ms>       distance of the distant machine, in each direction (default: 20)
  --only <parts>        only these, with commas: ${Object.keys(PARTS).join(", ")}
  --json <file>         also write all numbers to this file
  --log <file>          write what the runtime and the daemons log to this file
  --help                show this text`;

export function readOptions(args) {
  const { values } = parseArgs({ args, options: {
    runtime: { type: "string", default: path.join(release, "lightspeed-runtime") },
    daemon: { type: "string", default: path.join(release, "lightspeed-envd") },
    files: { type: "string", default: "50000" },
    folders: { type: "string", default: "1000" },
    rounds: { type: "string", default: "5" },
    first: { type: "string", default: "3" },
    distance: { type: "string", default: "20" },
    only: { type: "string", default: Object.keys(PARTS).join(",") },
    json: { type: "string" },
    log: { type: "string" },
    help: { type: "boolean", default: false },
  } });
  const number = (name) => {
    const value = Number(values[name]);
    if (!Number.isInteger(value) || value < 1) throw new Error(`--${name} must be a whole number of at least 1.`);
    return value;
  };
  const only = values.only.split(",");
  const unknown = only.find((part) => !Object.hasOwn(PARTS, part));
  if (unknown !== undefined) throw new Error(`--only does not know "${unknown}". The parts are ${Object.keys(PARTS).join(", ")}.`);
  return {
    help: values.help,
    runtime: path.resolve(values.runtime),
    daemon: path.resolve(values.daemon),
    files: number("files"),
    folders: number("folders"),
    rounds: number("rounds"),
    first: number("first"),
    distanceMs: number("distance"),
    parts: Object.keys(PARTS).filter((part) => only.includes(part)),
    json: values.json && path.resolve(values.json),
    log: values.log && path.resolve(values.log),
  };
}

/** Times and costs, each under the name it has in the report. */
export class Results {
  times = new Map();
  costs = new Map();

  time(name, machine, ms) {
    const row = this.times.get(name) ?? {};
    (row[machine] ??= []).push(ms);
    this.times.set(name, row);
  }

  cost(phase, tookMs, usage) {
    for (const [name, each] of Object.entries(usage)) {
      const key = `${phase}\n${name}`;
      this.costs.set(key, [...this.costs.get(key) ?? [], { phase, name, tookMs, ...each }]);
    }
  }

  toString() {
    const machines = ["near", "distant"];
    const times = [...this.times].map(([name, row]) => [name, ...machines.map((machine) => row[machine] ? seconds(median(row[machine])) : "")]);
    const costs = [...this.costs.values()].map((each) => {
      const middle = (field) => median(each.map((one) => one[field]));
      return [each[0].phase, each[0].name, seconds(middle("tookMs")), seconds(middle("processorMs")), megabytes(middle("beforeBytes")), megabytes(middle("peakBytes")), megabytes(middle("residentBytes"))];
    });
    return [
      "Medians in seconds", "",
      table([["", "Near", "Distant"], ...times], 1), "",
      "Processor time in seconds, and memory in MB", "",
      table([["While", "Process", "Took", "Processor", "Before", "Most", "After"], ...costs], 2),
    ].join("\n");
  }
}

function seconds(ms) {
  return (ms / 1_000).toFixed(ms < 9_995 ? 3 : 1);
}

function megabytes(bytes) {
  return String(Math.round(bytes / 1e6));
}

/** The stack, two machines with the library, and the same two without it. */
class Bench {
  results = new Results();
  notes = [];
  machines = {};
  agents = {};

  constructor(stack, options) {
    Object.assign(this, { stack, options });
  }

  async start() {
    const { stack, options: { distanceMs, files, folders } } = this;
    await stack.startRuntime();
    progress("Starting the daemons");
    for (const [name, distance] of [["near", 0], ["distant", distanceMs], ["near-plain", 0], ["distant-plain", distanceMs]]) {
      this.machines[name] = await stack.addMachine(name, distance);
      this.agents[name] = await new Agent(stack, name).start();
    }
    progress(`Uploading ${files} files`);
    const startedAt = performance.now();
    await createLibrary(stack, LIBRARY, { files, folders, fileBytes: FILE_BYTES });
    this.results.time("Upload the workspace through the API", "near", performance.now() - startedAt);
  }

  connection(machine, workspaceId = LIBRARY) {
    return new Connection(this.stack, machine, workspaceId);
  }

  /** A path below the folder of a workspace. */
  file(machine, name, workspaceId = LIBRARY) {
    return path.join(this.machines[machine].work, workspaceId, name);
  }

  processes(...machines) {
    return { runtime: this.stack.runtimePid, ...Object.fromEntries(machines.map((name) => [`daemon ${name}`, this.machines[name].pid])) };
  }

  /** Runs `work` and notes what it cost. */
  async costing(phase, machines, work) {
    const { result, tookMs, usage } = await watched(this.processes(...machines), work);
    this.results.cost(phase, tookMs, usage);
    return result;
  }

  /** The library is connected and complete, whatever parts ran before. */
  async library(machine) {
    const connection = this.connection(machine);
    if (!await connection.sync()) await connection.connect(LIBRARY, "edit");
    await connection.upToDate();
    return connection;
  }

  async quiet() {
    for (const machine of ["near", "distant"]) await this.library(machine);
    await sleep(QUIET_MS);
  }
}

/** A new connection, and a command that waits for it. */
async function first(bench) {
  const { options, results } = bench;
  for (const machine of ["near", "distant"]) {
    const connection = bench.connection(machine);
    for (let round = 0; round < options.first; round++) {
      progress(`First sync on the ${machine} machine, ${round + 1} of ${options.first}`);
      const last = round === options.first - 1;
      const folder = last ? LIBRARY : `${LIBRARY}-${round}`;
      await sleep(QUIET_MS);
      const count = `ls ${folder} | wc -l`;
      await bench.costing(`First sync, ${machine}`, [machine], async () => {
        let connectedAt;
        const run = bench.agents[machine].run([count], {
          before: async () => {
            await connection.connect(folder, "edit");
            connectedAt = performance.now();
          },
          check: ([text]) => { if (!new RegExp(`\\b${options.folders}\\b`).test(text)) throw new Error(`The command did not wait for the folder:\n${text}`); },
        });
        await until("the connection", () => connectedAt);
        await connection.upToDate();
        results.time("First sync of a new connection", machine, performance.now() - connectedAt);
        results.time("A command that starts right after connecting", machine, (await run).commandsMs[0]);
      });
      if (last) continue;
      await connection.disconnect();
      await rm(bench.file(machine, "", folder), { recursive: true });
    }
  }
}

/** What a connection costs that nobody uses. */
async function idle(bench) {
  await bench.quiet();
  const transactions = async () => Number(await bench.stack.query("SELECT xact_commit FROM pg_stat_database WHERE datname = current_database()"));
  progress("Idle for a minute");
  const before = await transactions();
  await bench.costing("Idle for a minute", ["near", "distant", "near-plain"], () => sleep(60_000));
  bench.notes.push(`Transactions in the database while idle for a minute: ${await transactions() - before}`);
}

/** Commands when nothing has changed, with and without a connected workspace. */
async function commands(bench) {
  const { options, results } = bench;
  await bench.quiet();
  for (const machine of ["near", "distant"]) {
    progress(`Commands on the ${machine} machine`);
    const plain = `${machine}-plain`;
    for (const each of [plain, machine]) await bench.agents[each].run(["true", "true"]);
    for (let block = 0; block < 3; block++) {
      for (const [each, name] of [[plain, "Command without connected workspaces"], [machine, "Command with nothing changed"]]) {
        const { commandsMs, endMs } = await bench.agents[each].run(Array(options.rounds).fill("true"));
        for (const ms of commandsMs) results.time(name, machine, ms);
        results.time(each === plain ? "End of a run without connected workspaces" : "End of a run with nothing changed", machine, endMs);
      }
    }
    // The first command writes, and the next one starts at once.
    for (let round = 0; round < options.rounds; round++) {
      const { commandsMs } = await bench.agents[machine].run([`echo ${round} > ${LIBRARY}/d1/own.txt`, "true"]);
      results.time("Command after one that changed a file", machine, commandsMs[1]);
    }
    await bench.quiet();
  }
  await bench.connection("near").connect(null, "read");
  await bench.quiet();
  await bench.agents.near.run(["true", "true"]);
  const { commandsMs } = await bench.agents.near.run(Array(options.rounds * 3).fill("true"));
  for (const ms of commandsMs) results.time("Command with nothing changed, read only", "near", ms);
  await bench.connection("near").connect(null, "edit");
  await bench.quiet();
}

/** One changed file, in both directions. */
async function changes(bench) {
  const { stack, options, results } = bench;
  await bench.quiet();
  for (const machine of ["near", "distant"]) {
    progress(`Changes on the ${machine} machine`);
    for (let round = 0; round < options.rounds; round++) {
      const name = fileName(round, options.folders);
      const text = `${machine} ${round} ${randomBytes(4).toString("hex")}`;
      const from = performance.now();
      await writeFile(bench.file(machine, name), text);
      await until("a change of the machine in the workspace", async () => await stack.file(LIBRARY, name) === text);
      results.time("One file from the machine to the workspace", machine, performance.now() - from);
      await bench.quiet();

      const changedAt = await savedAt(bench, name, `${text} again`);
      await until("a change of the workspace on the machine", async () => await readFile(bench.file(machine, name), "utf8") === `${text} again`, { everyMs: 5 });
      results.time("One file from the workspace to the machine", machine, performance.now() - changedAt);
      await bench.quiet();

      const check = (expected) => ([text]) => { if (!text.includes(expected)) throw new Error(`The command does not see the change:\n${text}`); };
      const { commandsMs } = await bench.agents[machine].run([`cat ${LIBRARY}/${name}`], {
        before: () => changeFile(stack, LIBRARY, name, `${text} for a command`), check: check(`${text} for a command`),
      });
      results.time("Command right after a change in the workspace", machine, commandsMs[0]);
      await bench.quiet();

      const own = await bench.agents[machine].run([`cat ${LIBRARY}/${name}`], {
        before: () => writeFile(bench.file(machine, name), `${text} by a program`), check: check(`${text} by a program`),
      });
      results.time("Command right after a change on the machine", machine, own.commandsMs[0]);
      await bench.quiet();
    }
  }
}

async function savedAt({ stack }, name, text) {
  await changeFile(stack, LIBRARY, name, text);
  return performance.now();
}

/** From the last answer of the model until the run has ended, with everything saved. */
async function ends(bench) {
  const { stack, options, results } = bench;
  await bench.quiet();
  for (const machine of ["near", "distant"]) {
    for (const count of [1, 1_000]) {
      progress(`End of a run after ${count} changed files on the ${machine} machine`);
      for (let round = 0; round < options.rounds; round++) {
        const text = `${machine} ${round} ${randomBytes(4).toString("hex")}`;
        // One in each folder, as a program would that updates a header.
        const write = `i=0; while [ $i -lt ${count} ]; do echo "${text} $i" > ${LIBRARY}/d$i/end.txt; i=$((i+1)); done`;
        const { endMs } = await bench.agents[machine].run([write]);
        const saved = await stack.file(LIBRARY, `d${count - 1}/end.txt`);
        if (saved?.trim() !== `${text} ${count - 1}`) throw new Error(`The run ended before its changes were saved: ${saved}`);
        results.time(`End of a run after ${count.toLocaleString("en")} changed ${count === 1 ? "file" : "files"}`, machine, endMs);
        await bench.quiet();
      }
    }
  }
}

/** A program writes far more files than the workspace may have. */
async function many(bench) {
  const { stack, results } = bench;
  const count = 200_000;
  await bench.quiet();
  progress(`A program writes ${count} files`);
  const folder = bench.file("near", "output");
  await bench.costing("200,000 files in one folder", ["near"], async () => {
    const script = `const fs = require("fs");
      for (let i = 0; i < ${count}; i++) {
        const folder = process.argv[1] + "/part" + Math.floor(i / 1000);
        if (i % 1000 === 0) fs.mkdirSync(folder, { recursive: true });
        fs.writeFileSync(folder + "/" + i, "result " + i);
      }`;
    const startedAt = performance.now();
    const writer = spawn(process.execPath, ["-e", script, folder], { stdio: "inherit" });
    const written = once(writer, "exit").then(([code]) => {
      if (code !== 0) throw new Error(`The program that writes files ended with ${code}.`);
      results.time("The program that writes 200,000 files", "near", performance.now() - startedAt);
      return true;
    });
    let done = false;
    written.then(() => { done = true; }, () => {});
    for (let round = 0; !done || round < 3; round++) {
      const text = `meanwhile ${round}`;
      const from = performance.now();
      await writeFile(bench.file("near", "other.txt"), text);
      await until("a file next to the large folder", async () => await stack.file(LIBRARY, "other.txt") === text);
      results.time("Another file of the same workspace meanwhile", "near", performance.now() - from);
      const [own] = (await bench.agents.near.run(["true"])).commandsMs;
      results.time("Command on the same machine meanwhile", "near", own);
      const [other] = (await bench.agents["near-plain"].run(["true"])).commandsMs;
      results.time("Command on another machine meanwhile", "near", other);
    }
    await written;
  });
  const sync = await until("the report of the large folder", async () => {
    const sync = await bench.connection("near").sync();
    return sync.leftBehind?.some((left) => left.path === "output" && left.reason === "tooManyNew") && sync;
  });
  const { files } = sync.leftBehind.find((left) => left.path === "output");
  bench.notes.push(`Held back: output, ${files} files${sync.leftBehind.some((left) => left.path === "output" && left.filesTruncated) ? " or more" : ""}`);
  if (await stack.file(LIBRARY, "output/part0/0") !== undefined) throw new Error("Files of the large folder are in the workspace.");
  await bench.quiet();
  const { commandsMs } = await bench.agents.near.run(Array(10).fill("true"));
  for (const ms of commandsMs) results.time("Command next to the held back folder", "near", ms);
  await rm(folder, { recursive: true });
  await bench.quiet();
}

/** Real packages, in a connected folder and in an ordinary one. */
async function npm(bench) {
  const { stack, options, results } = bench;
  await bench.quiet();
  const install = "npm install --ignore-scripts --no-audit --no-fund --loglevel=error";
  const prepare = async (folder) => {
    await rm(folder, { recursive: true, force: true });
    await mkdir(folder, { recursive: true });
    await writeFile(path.join(folder, "package.json"), JSON.stringify(PACKAGE, null, 2));
  };
  const plain = path.join(bench.machines.near.work, "ordinary");
  const connected = bench.file("near", "app");
  progress("Filling the cache of npm");
  await prepare(plain);
  await bench.agents.near.run([`cd ordinary && ${install}`]);
  for (let round = 0; round < options.first; round++) {
    progress(`npm install, ${round + 1} of ${options.first}`);
    await prepare(plain);
    await sleep(QUIET_MS);
    const ordinary = await bench.agents.near.run([`cd ordinary && ${install}`]);
    results.time("npm install in an ordinary folder", "near", ordinary.commandsMs[0]);
    await prepare(connected);
    await bench.quiet();
    const { commandsMs, endMs } = await bench.agents.near.run([`cd ${LIBRARY}/app && ${install}`, "true"]);
    results.time("npm install in the connected folder", "near", commandsMs[0]);
    results.time("The next command", "near", commandsMs[1]);
    results.time("The end of that run", "near", endMs);
  }
  await until("package-lock.json in the workspace", () => stack.file(LIBRARY, "app/package-lock.json"));
  if (!existsSync(path.join(connected, "node_modules/react/package.json"))) throw new Error("npm did not install anything.");
  if (await stack.file(LIBRARY, "app/node_modules/react/package.json") !== undefined) throw new Error("node_modules is in the workspace.");
  await bench.quiet();
  const left = (await bench.connection("near").sync()).leftBehind?.find(({ path }) => path === "app/node_modules");
  if (left?.reason !== "generated") throw new Error("node_modules is not reported.");
  bench.notes.push(`npm installed ${left.files} files, which stay on the machine`);
  const { commandsMs } = await bench.agents.near.run(Array(10).fill("true"));
  for (const ms of commandsMs) results.time("Command next to node_modules", "near", ms);
  for (const folder of [plain, connected]) await rm(folder, { recursive: true });
  await bench.quiet();
}

/** One file of 1 GB, from one machine to the workspace and from there to another. */
async function large(bench) {
  const { stack, results } = bench;
  const workspaceId = "large";
  const size = 1_000_000_000;
  await stack.universe("POST", "/vfs/workspaces", { workspaceId });
  const near = bench.connection("near", workspaceId);
  await near.connect(workspaceId, "edit");
  await near.upToDate();
  progress("Writing a file of 1 GB");
  const elsewhere = path.join(bench.machines.near.work, "large.bin");
  const file = await open(elsewhere, "w");
  const chunk = randomBytes(1_000_000);
  for (let index = 0; index < size / chunk.length; index++) {
    chunk.writeUInt32LE(index);
    await file.write(chunk);
  }
  await file.close();
  const digest = await digestOf(elsewhere);
  for (const [machine, connection] of [["near", near], ["distant", bench.connection("distant", workspaceId)]]) {
    progress(`1 GB, ${machine}`);
    const name = `${machine}.bin`;
    if (machine === "distant") {
      await bench.costing(`1 GB from the workspace, ${machine}`, [machine], async () => {
        const from = performance.now();
        await connection.connect(workspaceId, "edit");
        await connection.upToDate();
        results.time("1 GB from the workspace to the machine", machine, performance.now() - from);
      });
      if (await digestOf(bench.file(machine, "near.bin", workspaceId)) !== digest) throw new Error("The large file is damaged.");
      continue;
    }
    await spawnDone("cp", [elsewhere, bench.file(machine, name, workspaceId)]);
    await bench.costing(`1 GB to the workspace, ${machine}`, [machine], async () => {
      const from = performance.now();
      await until("the large file in the workspace", async () => (await stack.universe("GET", `/vfs/workspaces/${workspaceId}`)).workspace.bytes === size, { everyMs: 100 });
      results.time("1 GB from the machine to the workspace", machine, performance.now() - from);
    });
    await near.upToDate();
    await near.disconnect();
    await rm(bench.file(machine, "", workspaceId), { recursive: true });
    await bench.costing(`1 GB from the workspace, ${machine}`, [machine], async () => {
      const from = performance.now();
      await connection.connect(workspaceId, "edit");
      await connection.upToDate();
      results.time("1 GB from the workspace to the machine", machine, performance.now() - from);
    });
    if (await digestOf(bench.file(machine, name, workspaceId)) !== digest) throw new Error("The large file is damaged.");
  }
  // From the distant machine under another content, which the store does not have.
  const changed = bench.file("distant", "near.bin", workspaceId);
  const handle = await open(changed, "r+");
  await handle.write(randomBytes(16), 0, 16, 0);
  await handle.close();
  await bench.costing("1 GB to the workspace, distant", ["distant"], async () => {
    const from = performance.now();
    const { workspace: { headSnapshotRef } } = await stack.universe("GET", `/vfs/workspaces/${workspaceId}`);
    await until("the changed file in the workspace", async () => (await stack.universe("GET", `/vfs/workspaces/${workspaceId}`)).workspace.headSnapshotRef !== headSnapshotRef, { everyMs: 100 });
    results.time("1 GB from the machine to the workspace", "distant", performance.now() - from);
  });
  for (const machine of ["near", "distant"]) {
    await bench.connection(machine, workspaceId).upToDate();
    await bench.connection(machine, workspaceId).disconnect();
    await rm(bench.file(machine, "", workspaceId), { recursive: true });
  }
  await rm(elsewhere);
}

async function digestOf(file) {
  const hash = createHash("sha256");
  for await (const chunk of createReadStream(file, { highWaterMark: 1 << 20 })) hash.update(chunk);
  return hash.digest("hex");
}

async function spawnDone(command, args) {
  const [code] = await once(spawn(command, args, { stdio: "ignore" }), "exit");
  if (code !== 0) throw new Error(`${command} ended with ${code}.`);
}

function progress(text) {
  console.log(`${new Date().toLocaleTimeString("en-GB")}  ${text}`);
}

async function measure(stack, options) {
  const bench = new Bench(stack, options);
  const loadBefore = os.loadavg()[0];
  await bench.start();
  try {
    for (const part of options.parts) await PARTS[part](bench);
  } finally {
    // Whatever was measured before something failed is worth reading.
    const { results, notes } = bench;
    console.log(`\n${results}\n\n${[...notes, `Load average: ${loadBefore.toFixed(1)} to ${os.loadavg()[0].toFixed(1)}`].join("\n")}`);
    if (options.json) {
      const computer = { platform: os.platform(), arch: os.arch(), cpu: os.cpus()[0]?.model, cpus: os.cpus().length };
      const { files, folders, distanceMs } = options;
      await writeFile(options.json, `${JSON.stringify({
        measuredAt: new Date().toISOString(), computer, files, folders, distanceMs, times: Object.fromEntries(results.times), costs: [...results.costs.values()].flat(), notes,
      }, null, 2)}\n`);
    }
  }
}

async function main() {
  const options = readOptions(process.argv.slice(2));
  if (options.help) return console.log(HELP);
  for (const [name, file] of [["runtime", options.runtime], ["daemon", options.daemon]]) {
    if (!existsSync(file)) throw new Error(`There is no ${name} at ${file}. See scripts/bench/README.md for how to build it.`);
  }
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
