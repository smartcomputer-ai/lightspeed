// The development supervisor.
//
// Stateful dependencies run in Docker Compose. The runtime runs from the
// checkout, so cargo keeps its normal edit loop. A product built on the runtime
// can add its own profiles and processes, see `launch`.
import {
  DEVELOPMENT_VAULT,
  developmentProviderIds,
  developmentProviderKeys,
  prepareCliConnection,
  developmentModelProvider,
  processEnvironment,
  seedDevelopmentModelDefaults,
  seedDevelopmentVault,
} from "./cli-connection.mjs";
import { spawnSync } from "node:child_process";
import {
  closeSync,
  mkdirSync,
  openSync,
  readFileSync,
  rmSync,
  writeFileSync,
} from "node:fs";
import path from "node:path";
import { fileURLToPath } from "node:url";
import { startProcesses, waitForService as awaitService, tcpUp } from "./startup.mjs";
import { DevError, formatFailure } from "./errors.mjs";
import { launchCommand, commandFailure, exitDescription, nextRestart, RESTART_POLICY, stopCommands } from "./processes.mjs";

const devDir = path.dirname(fileURLToPath(import.meta.url));
/** The checkout of the runtime, where cargo runs. */
const runtimeRoot = path.join(devDir, "..", "..");
const infraDir = path.join(devDir, "infra");

/** Each profile says whether it runs the runtime and needs the infrastructure. */
const PROFILES = {
  runtime: { runtime: true, infra: true, help: ["Infrastructure and the migrated runtime."] },
  infra: { infra: true, help: ["Postgres, pgAdmin, MinIO, and Temporal only."] },
};
let product = {};
/** Where `.env` and the launcher's state are. */
let repoRoot = runtimeRoot;
let profiles = PROFILES;
let supervisorStatePath;
const actions = new Set(["start", "stop", "down", "reset", "status"]);
const debug = process.argv.includes("--debug");
const children = [];
let cli;
let stopping = false;
// Set once the stack has started: from then on a process marked `restart`
// is restarted when it exits, rather than stopping the stack.
let running = false;
const restartHistory = new Map();
let phase = "reading command arguments";
let infrastructureTouched = false;

/**
 * Run the command line. `product` adds what a product on top of the runtime needs:
 *
 * - `root`: where `.env` and the launcher's state are.
 * - `profiles` and `defaultProfile`. A profile may set `node` if it needs the npm packages,
 *   `platform` if it needs the Platform's runtime token, and `aliases`.
 * - `environmentFile`: a shell file to load instead of `env.sh`.
 * - `environment(context)`: more variables for every process.
 * - `plan(context)`: more `processes`, `ports`, `readiness` checks and `tools`. A process with
 *   `needsVault` starts once the development vault holds the keys from `.env`.
 * - `describePlan(plan)` and `describeRunning(plan)`: more lines for the terminal.
 */
export async function launch(extension = {}) {
  product = extension;
  repoRoot = product.root ?? runtimeRoot;
  profiles = { ...product.profiles, ...PROFILES };
  supervisorStatePath = path.join(repoRoot, ".lightspeed", "dev-supervisor.json");
  try {
    await main();
  } catch (error) {
    await fail(error);
  }
}

async function main() {
  cli = parseCli(process.argv.slice(2));
  if (cli.needs) return console.log(needs(cli).join(" "));
  if (cli.help) return printHelp();
  process.once("SIGINT", () => void shutdown(0));
  process.once("SIGTERM", () => void shutdown(0));
  phase = "loading the development environment";
  try {
    process.loadEnvFile(path.join(repoRoot, ".env"));
  } catch (error) {
    if (error?.code !== "ENOENT") throw error;
  }
  const baseEnv = loadDevEnvironment();
  if (cli.action !== "start") {
    phase = `running ./dev.sh ${cli.action}`;
    return await runDevelopmentAction(cli, baseEnv);
  }

  phase = `configuring the ${cli.profile} profile`;
  const plan = createPlan(cli.profile, baseEnv);
  if (cli.planOnly) return printPlan(plan);
  validateProviderCredentials(plan, cli.requireApiKeys);
  ensureLocalTooling(plan);
  phase = `starting the ${cli.profile} profile`;
  if (plan.profile !== "infra") {
    assertSupervisorStopped();
    claimSupervisor(plan.profile);
  }
  // Check host ports before starting Docker or running migrations.
  for (const port of plan.ports) {
    if (await tcpUp(port.port) || await tcpUp(port.port, "::1")) {
      throw new DevError(`Port ${port.port} (${port.name}) is already in use.`, {
        hint: `Check the listener with lsof -nP -iTCP:${port.port} -sTCP:LISTEN. Stop it if appropriate, then retry.`,
      });
    }
  }
  if (plan.infra) {
    infrastructureTouched = true;
    phase = "starting Docker infrastructure";
    await runChecked("infra", path.join(infraDir, "up.sh"), [], baseEnv);
  }
  if (plan.profile === "infra") return;

  for (const preparation of plan.preparations) {
    phase = `running ${preparation.name}`;
    await runChecked(preparation.name, preparation.command, preparation.args, preparation.env);
  }

  if (plan.runtime) {
    phase = "preparing the development CLI connection";
    const prepared = await prepareCliConnection({ root: repoRoot, env: plan.env, full: profiles[plan.profile].platform ?? false, noBootstrap: cli.noTokenBootstrap, run: runChecked });
    for (const processPlan of plan.processes) {
      for (const name of ["LIGHTSPEED_API_TOKEN", "LIGHTSPEED_API_TOKEN_FILE", "LIGHTSPEED_API_TOKEN_CLI", "LIGHTSPEED_API_TOKEN_CLI_FILE", "LIGHTSPEED_API_TOKEN_PLATFORM", "LIGHTSPEED_API_TOKEN_PLATFORM_FILE", "LIGHTSPEED_PLATFORM_API_TOKEN", "LIGHTSPEED_PLATFORM_API_TOKEN_FILE"]) {
        if (plan.env[name] === undefined) delete processPlan.env[name];
        else processPlan.env[name] = plan.env[name];
      }
      processPlan.env = processEnvironment(processPlan.env, processPlan.name);
    }
    plan.cliHandoff = prepared.handoff;
  }
  // A process may need the development vault, with the .env keys, to exist
  // before it starts.
  let vaultSeeding;
  const seedVault = () => vaultSeeding ??= (async () => {
    phase = "seeding the development vault";
    const { seeded, removed } = await seedDevelopmentVault({ env: plan.env, handoff: plan.cliHandoff });
    const providers = developmentProviderKeys(plan.env).map(key => key.providerId).join(", ");
    if (removed.length) console.log(`[vault] Removed the keys no longer in .env (${removed.join(", ")}) from the shared vault ${DEVELOPMENT_VAULT}.`);
    if (seeded) console.log(`[vault] Stored the .env keys (${providers}) in the shared vault ${DEVELOPMENT_VAULT} and attached it to the development universe.`);
    else if (providers) console.log("[vault] No development credential available; add provider keys per universe with lightspeed model provider put.");
    return seeded;
  })();
  if (plan.runtime) {
    for (const processPlan of plan.processes) if (processPlan.needsVault) processPlan.beforeStart = async () => { await seedVault(); };
  }
  phase = `starting services for ${plan.profile}`;
  await startProcesses(plan.processes, { start: startProcess, wait: waitForService, isStopping: () => stopping });
  if (stopping) return;
  phase = `waiting for ${plan.profile} services to become ready`;
  await waitForReadiness(plan);
  if (!stopping && plan.runtime) {
    await seedVault();
    if (stopping) return;
    phase = "seeding development model defaults";
    const provider = await seedDevelopmentModelDefaults({ env: plan.env, handoff: plan.cliHandoff });
    if (provider) console.log(`[models] Set the development universe's default models (${provider}).`);
    else if (!developmentModelProvider(plan.env)) console.log("[models] No development model key; choose universe defaults with lightspeed model defaults set.");
  }
  if (!stopping) {
    printRunning(plan);
    if (plan.cliHandoff) console.log("CLI connection ready: lightspeed connect dev");
    else if (plan.runtime) console.log("No CLI credential prepared; use lightspeed connect add with your own key.");
    phase = `running the ${plan.profile} profile`;
    running = true;
  }
}

async function fail(error) {
  if (stopping) return;
  console.error(formatFailure(error, { phase, debug }));
  await shutdown(1);
}

function parseCli(argv) {
  const args = [...argv];
  const needs = removeFlag(args, "--needs");
  const help = removeFlag(args, "--help") || removeFlag(args, "-h");
  const planOnly = removeFlag(args, "--plan");
  removeFlag(args, "--debug");
  const requireApiKeys = removeFlag(args, "--require-api-keys");
  const noEnvd = removeFlag(args, "--no-envd");
  const noTokenBootstrap = removeFlag(args, "--no-token-bootstrap");
  let action = "start";
  let profile = product.defaultProfile ?? "runtime";

  if (actions.has(args[0])) action = args.shift();
  if (action === "start" && args[0] !== undefined && !args[0].startsWith("-")) {
    const name = args.shift();
    profile = Object.keys(profiles).find((candidate) => candidate === name || profiles[candidate].aliases?.includes(name));
    if (!profile) throw new TypeError(`Unknown command or profile: ${name}`);
  }

  let volumes = false;
  if (action === "down") {
    volumes = removeFlag(args, "--volumes") || removeFlag(args, "-v");
  }
  if (args.length > 0) {
    throw new TypeError(`unexpected development arguments: ${args.join(" ")}`);
  }
  if (planOnly && action !== "start") {
    throw new TypeError("--plan is supported only for start profiles");
  }
  if (requireApiKeys && action !== "start") {
    throw new TypeError("--require-api-keys is supported only when starting a profile");
  }
  if (noEnvd && action !== "start") {
    throw new TypeError("--no-envd is supported only when starting a profile");
  }

  if (noTokenBootstrap && action !== "start") throw new TypeError("--no-token-bootstrap is supported only when starting a profile");
  return { action, profile, planOnly, help, needs, volumes, requireApiKeys, noEnvd, noTokenBootstrap };
}

/** The tools that a command needs, for the wrapper script to check first. */
function needs({ action, profile, planOnly, help }) {
  if (help || planOnly || action === "stop") return [];
  if (action === "status" || action === "down") return ["docker"];
  if (action === "reset") return ["docker", "cargo"];
  const { infra, runtime, node } = profiles[profile];
  return [...infra ? ["docker"] : [], ...runtime ? ["cargo"] : [], ...node ? ["node"] : []];
}

function removeFlag(args, flag) {
  const index = args.indexOf(flag);
  if (index === -1) return false;
  args.splice(index, 1);
  return true;
}

function loadDevEnvironment() {
  const result = spawnSync(
    "bash",
    ["-c", 'source "$1" >/dev/null && env -0', "bash", product.environmentFile ?? path.join(devDir, "env.sh")],
    { cwd: repoRoot, env: process.env, encoding: "buffer" },
  );
  if (result.status !== 0) {
    process.stderr.write(result.stderr ?? Buffer.from(""));
    throw new Error("could not load scripts/dev/env.sh");
  }
  return Object.fromEntries(
    result.stdout
      .toString()
      .split("\0")
      .filter(Boolean)
      .map((entry) => {
        const separator = entry.indexOf("=");
        return [entry.slice(0, separator), entry.slice(separator + 1)];
      }),
  );
}

function createPlan(profile, sourceEnv) {
  const { runtime = false, infra = false } = profiles[profile];
  const runtimeApi = sourceEnv.LIGHTSPEED_API_URL ?? "http://127.0.0.1:18080/api/v1";
  const runtimePort = addressPort(sourceEnv.LIGHTSPEED_GATEWAY_BIND, 18_080);
  const publicBind = sourceEnv.LIGHTSPEED_PUBLIC_BIND ?? "127.0.0.1:18082";
  const publicPort = addressPort(publicBind, 18_082, "LIGHTSPEED_PUBLIC_BIND");
  const environmentBind = sourceEnv.LIGHTSPEED_ENVIRONMENT_GATEWAY_BIND ?? "127.0.0.1:18083";
  const environmentPort = addressPort(environmentBind, 18_083, "LIGHTSPEED_ENVIRONMENT_GATEWAY_BIND");
  const temporalAddress =
    sourceEnv.TEMPORAL_ADDRESS ?? `127.0.0.1:${sourceEnv.TEMPORAL_PORT ?? "7233"}`;
  const runtimeAuthMode =
    sourceEnv.LIGHTSPEED_AUTH_MODE ?? "authenticated";
  // Local environment daemon: a directly attached `lightspeed-envd` on the
  // developer machine (no provider; registered as an external environment).
  const envdEnabled = runtime && !cli.noEnvd && (sourceEnv.LIGHTSPEED_DEV_ENVD ?? "on") !== "off";
  const envdListen = sourceEnv.LIGHTSPEED_ENVD_LISTEN ?? "127.0.0.1:19091";
  const envdPort = addressPort(envdListen, 19_091);
  const envdWorkspace =
    sourceEnv.LIGHTSPEED_DEV_ENVD_CWD ?? path.join(repoRoot, ".lightspeed-dev", "envd", "workspace");
  const envdEndpoint = `ws://${envdListen.startsWith(":") ? "127.0.0.1" : envdListen.split(":")[0]}:${envdPort}/`;
  const context = { profile, sourceEnv, runtimeApi, runtimeAuthMode, envdEndpoint: envdEnabled ? envdEndpoint : undefined, positivePort };
  const env = {
    ...sourceEnv,
    LIGHTSPEED_API_URL: runtimeApi,
    LIGHTSPEED_AUTH_MODE: runtimeAuthMode,
    LIGHTSPEED_PUBLIC_BIND: publicBind,
    LIGHTSPEED_ENVIRONMENT_GATEWAY_BIND: environmentBind,
    LIGHTSPEED_ENVIRONMENT_GATEWAY_URL: sourceEnv.LIGHTSPEED_ENVIRONMENT_GATEWAY_URL ?? `http://127.0.0.1:${environmentPort}`,
    LIGHTSPEED_MCP_PRIVATE_NETWORKS:
      sourceEnv.LIGHTSPEED_MCP_PRIVATE_NETWORKS ?? "localhost,127.0.0.1,::1",
    TEMPORAL_ADDRESS: temporalAddress,
    ...(envdEnabled ? { LIGHTSPEED_ALLOW_EXTERNAL_ENVIRONMENTS: sourceEnv.LIGHTSPEED_ALLOW_EXTERNAL_ENVIRONMENTS ?? "true" } : {}),
    ...product.environment?.(context),
  };

  const processes = [];
  const preparations = [];
  const ports = [];
  const readiness = [];

  if (runtime) {
    const runtimeReadiness = [
      { name: "runtime gateway", url: `http://127.0.0.1:${runtimePort}/health` },
      { name: "runtime public", url: `http://127.0.0.1:${publicPort}/health` },
      { name: "environment gateway", url: `http://127.0.0.1:${environmentPort}/health` },
    ];
    ports.push({ name: "runtime gateway", port: runtimePort });
    ports.push({ name: "runtime public", port: publicPort });
    ports.push({ name: "environment gateway", port: environmentPort });
    readiness.push(...runtimeReadiness);
    preparations.push({
      name: "runtime migration",
      command: "cargo",
      args: ["run", "-p", "temporal-runtime", "--", "migrate"],
      env,
    });
    processes.push({
      name: "runtime",
      command: "cargo",
      args: ["run", "-p", "temporal-runtime"],
      cwd: runtimeRoot,
      env,
      // The runtime ends itself when it loses its gateway lease, for example
      // after the host slept past the lease. A fresh process takes a new one.
      // Its readiness checks run again after each restart.
      restart: { readiness: runtimeReadiness },
    });
    if (envdEnabled) {
      mkdirSync(envdWorkspace, { recursive: true });
      ports.push({ name: "environment daemon", port: envdPort });
      readiness.push({ name: "environment daemon", port: envdPort });
      processes.push({
        name: "envd",
        command: "cargo",
        args: ["run", "-p", "environment-daemon", "--bin", "lightspeed-envd"],
        cwd: runtimeRoot,
        env: {
          ...env,
          LIGHTSPEED_ENVD_LISTEN: envdListen,
          LIGHTSPEED_ENVD_CWD: envdWorkspace,
          LIGHTSPEED_ENVD_STATE_DIR: path.join(envdWorkspace, "..", "state"),
        },
      });
    }
  }

  const added = product.plan?.({ ...context, env }) ?? {};
  ports.push(...added.ports ?? []);
  readiness.push(...added.readiness ?? []);
  processes.push(...added.processes ?? []);

  return {
    profile,
    runtime,
    infra,
    env,
    preparations,
    processes: processes.map(processPlan => ({ ...processPlan, env: processEnvironment(processPlan.env, processPlan.name) })),
    ports: uniquePorts(ports),
    readiness,
    envd: envdEnabled ? { endpoint: envdEndpoint, workspace: envdWorkspace } : null,
    tools: added.tools ?? [],
  };
}

function positivePort(raw, fallback, name) {
  if (raw === undefined || raw === "") return fallback;
  const value = Number(raw);
  if (!Number.isSafeInteger(value) || value <= 0 || value > 65_535) {
    throw new TypeError(`${name} must be an integer between 1 and 65535`);
  }
  return value;
}

function addressPort(address, fallback, name = "LIGHTSPEED_GATEWAY_BIND") {
  if (!address) return fallback;
  const separator = address.lastIndexOf(":");
  return positivePort(address.slice(separator + 1), fallback, name);
}

function uniquePorts(ports) {
  const seen = new Map();
  for (const entry of ports) {
    const existing = seen.get(entry.port);
    if (existing) {
      throw new TypeError(
        `development port ${entry.port} is assigned to both ${existing} and ${entry.name}`,
      );
    }
    seen.set(entry.port, entry.name);
  }
  return ports;
}

function ensureLocalTooling(plan) {
  for (const tool of plan.tools) {
    const check = spawnSync("test", ["-x", tool]);
    if (check.status !== 0) {
      throw new DevError(`Missing executable: ${path.relative(repoRoot, tool)}.`, {
        hint: "Run npm install from the repository root, then retry.",
      });
    }
  }
}

function validateProviderCredentials(plan, requireApiKeys) {
  if (!plan.runtime) {
    if (requireApiKeys) {
      throw new TypeError("--require-api-keys applies only to profiles that run the runtime");
    }
    return;
  }
  if (developmentProviderKeys(plan.env).length > 0) return;
  if (requireApiKeys) {
    throw new Error(
      `no OPENAI_API_KEY or ANTHROPIC_API_KEY is configured; set one in .env for the shared ${DEVELOPMENT_VAULT} vault or drop --require-api-keys and add keys per universe with lightspeed model provider put`,
    );
  }
  console.warn(`
[credentials] No OPENAI_API_KEY or ANTHROPIC_API_KEY is configured in .env, so the
[credentials] shared ${DEVELOPMENT_VAULT} vault holds no provider keys; startup removes any
[credentials] key an earlier run stored there.
[credentials] Starting anyway: add provider API keys per universe with
[credentials] lightspeed model provider put. Sessions fail until a key exists for their provider.
[credentials] Pass --require-api-keys to make this fatal (for CI).`);
}

async function runDevelopmentAction(options, env) {
  if (options.action === "stop") {
    await stopSupervisor();
    return;
  }
  if (options.action === "down") {
    await stopSupervisor();
    infrastructureTouched = true;
    await runChecked(
      "infra",
      path.join(infraDir, "down.sh"),
      options.volumes ? ["--volumes"] : [],
      env,
    );
    infrastructureTouched = false;
    return;
  }
  if (options.action === "reset") {
    const supervisor = readSupervisorState();
    if (supervisor) {
      throw new Error(
        `development supervisor is running (profile ${supervisor.profile}, pid ${supervisor.pid}); run ./dev.sh stop before resetting state`,
      );
    }
    infrastructureTouched = true;
    await runChecked("infra", path.join(infraDir, "reset.sh"), [], env);
    infrastructureTouched = false;
    // An explicit reset invalidates the saved keys along with their database records.
    // Only clear them after success; ordinary startup must still require existing keys.
    rmSync(path.join(repoRoot, ".lightspeed", "cli"), { recursive: true, force: true });
    console.log("[reset] Cleared saved development credentials. Start ./dev.sh to provision runtime tokens, then run lightspeed connect dev to refresh the CLI connection.");
    return;
  }
  const supervisor = readSupervisorState();
  console.log(
    supervisor
      ? `Host supervisor: running (profile ${supervisor.profile}, pid ${supervisor.pid}, started ${supervisor.startedAt})`
      : "Host supervisor: stopped",
  );
  await runChecked(
    "infra",
    "docker",
    [
      "compose",
      "--project-name",
      env.COMPOSE_PROJECT_NAME ?? "lightspeed-dev",
      "-f",
      path.join(devDir, "docker-compose.yaml"),
      "ps",
    ],
    env,
  );
}

function assertSupervisorStopped() {
  const supervisor = readSupervisorState();
  if (!supervisor) return;
  throw new DevError(`A development supervisor is already running (${supervisor.profile}, pid ${supervisor.pid}).`, {
    hint: "Use ./dev.sh status to inspect it. To switch profiles, run ./dev.sh stop first; Docker services and data are preserved.",
  });
}

function claimSupervisor(profile) {
  mkdirSync(path.dirname(supervisorStatePath), { recursive: true });
  const state = {
    version: 1,
    pid: process.pid,
    profile,
    startedAt: new Date().toISOString(),
  };
  let descriptor;
  try {
    descriptor = openSync(supervisorStatePath, "wx", 0o600);
    writeFileSync(descriptor, `${JSON.stringify(state, null, 2)}\n`, "utf8");
  } catch (error) {
    if (error?.code === "EEXIST") {
      throw new Error(
        "development supervisor state appeared during startup; run ./dev.sh status and retry",
      );
    }
    throw error;
  } finally {
    if (descriptor !== undefined) closeSync(descriptor);
  }
  process.once("exit", () => {
    try { clearSupervisorState(process.pid); }
    catch (error) { console.error(formatFailure(error, { phase: "removing supervisor state", debug })); }
  });
}

function readSupervisorState() {
  let state;
  try {
    state = JSON.parse(readFileSync(supervisorStatePath, "utf8"));
  } catch (error) {
    if (error?.code === "ENOENT") return null;
    rmSync(supervisorStatePath, { force: true });
    return null;
  }
  if (
    state?.version !== 1 ||
    !Number.isSafeInteger(state.pid) ||
    typeof state.profile !== "string" ||
    typeof state.startedAt !== "string" ||
    !isSupervisorProcess(state.pid)
  ) {
    rmSync(supervisorStatePath, { force: true });
    return null;
  }
  return state;
}

function isSupervisorProcess(pid) {
  try {
    process.kill(pid, 0);
  } catch {
    return false;
  }
  const result = spawnSync("ps", ["-p", String(pid), "-o", "command="], {
    encoding: "utf8",
  });
  return result.status === 0 && result.stdout.includes("scripts/dev/stack.mjs");
}

async function stopSupervisor() {
  const supervisor = readSupervisorState();
  if (!supervisor) {
    console.log("Host supervisor is not running.");
    return;
  }
  console.log(
    `[supervisor] stopping ${supervisor.profile} development stack (pid ${supervisor.pid})`,
  );
  process.kill(supervisor.pid, "SIGTERM");
  const deadline = Date.now() + 30_000;
  while (isSupervisorProcess(supervisor.pid) && Date.now() < deadline) {
    await delay(100);
  }
  if (isSupervisorProcess(supervisor.pid)) {
    throw new Error(
      `development supervisor pid ${supervisor.pid} did not stop; infrastructure was left running`,
    );
  }
  clearSupervisorState(supervisor.pid);
  console.log("Host supervisor stopped.");
}

function clearSupervisorState(expectedPid) {
  try {
    const state = JSON.parse(readFileSync(supervisorStatePath, "utf8"));
    if (state?.pid === expectedPid) rmSync(supervisorStatePath, { force: true });
  } catch (error) {
    if (error?.code !== "ENOENT") rmSync(supervisorStatePath, { force: true });
  }
}

function delay(milliseconds) {
  return new Promise((resolve) => setTimeout(resolve, milliseconds));
}

async function waitForReadiness(plan) {
  if (plan.readiness.length === 0) return;
  console.log("\nWaiting for application services...");
  await Promise.all(plan.readiness.map(waitForService));
  for (const service of plan.readiness) console.log(`  ready  ${service.name}`);
}

async function waitForService(service) {
  try {
    await awaitService(service, { isStopping: () => stopping });
  } catch (error) {
    for (const record of children.filter((record) => !record.closed && record.tail().trim())) {
      error.details ??= [];
      error.details.push(`Recent ${record.name} output:`, ...record.tail().trimEnd().split("\n").slice(-8).map((line) => `  ${line}`));
    }
    throw error;
  }
}

async function runChecked(name, command, args, env, options = {}) {
  console.log(`[${name}] ${displayCommand(command, args)}`);
  const record = launchCommand({ name, command, args, env, cwd: runtimeRoot }, options);
  children.push(record);
  return await record.done;
}

function startProcess(processPlan) {
  if (stopping) return;
  console.log(`[${processPlan.name}] Starting ${displayCommand(processPlan.command, processPlan.args)}`);
  const record = launchCommand(processPlan);
  children.push(record);
  record.done.then(
    () => processExited(processPlan, record, commandFailure(processPlan, { code: 0, tail: record.tail() })),
    (error) => processExited(processPlan, record, error),
  );
  return record;
}

function processExited(processPlan, record, error) {
  if (stopping) return;
  // Before the stack is running, an exit is a startup failure.
  if (!processPlan.restart || !running) return fail(error);
  const history = restartHistory.get(processPlan.name) ?? [];
  restartHistory.set(processPlan.name, history);
  const delayMs = nextRestart(history);
  if (delayMs === null) {
    error.hint = `${processPlan.name} exited ${RESTART_POLICY.delaysMs.length + 1} times within ${RESTART_POLICY.windowMs / 60_000} minutes, so the launcher stopped restarting it. ${error.hint ?? ""}`.trim();
    return fail(error);
  }
  console.error(`[supervisor] ${processPlan.name} ${exitDescription(record)}; restarting in ${delayMs / 1_000}s (restart ${history.length} of ${RESTART_POLICY.delaysMs.length} allowed within ${RESTART_POLICY.windowMs / 60_000} minutes)`);
  void restartProcess(processPlan, record, delayMs).catch(fail);
}

async function restartProcess(processPlan, previous, delayMs) {
  // Descendants of the exited process may still hold its ports.
  await stopCommands([previous]);
  await delay(delayMs);
  if (stopping) return;
  const record = startProcess(processPlan);
  // A restart may rebuild first, so allow it longer than startup. If the new
  // process exits meanwhile, its own exit handling takes over.
  const gone = () => stopping || record.closed;
  try {
    await Promise.all(processPlan.restart.readiness.map(service =>
      awaitService(service, { isStopping: gone, timeoutMs: 10 * 60_000 })));
  } catch (error) {
    console.error(`[supervisor] ${processPlan.name} restarted but is not ready: ${error.message} Stop and start ./dev.sh if it does not recover.`);
    return;
  }
  if (!gone()) console.log(`[supervisor] ${processPlan.name} is ready again`);
}

async function shutdown(exitCode) {
  if (stopping) return;
  stopping = true;
  await stopCommands(children);
  if (infrastructureTouched) {
    console.error("[cleanup] Docker infrastructure was left in place; some services may still be running. Check ./dev.sh status; use ./dev.sh down to stop it.");
  }
  process.exit(exitCode);
}

function printPlan(plan) {
  console.log(`profile: ${plan.profile}`);
  console.log(`infrastructure: ${plan.infra ? "postgres, pgadmin, minio, temporal" : "none"}`);
  for (const preparation of plan.preparations) {
    console.log(
      `prepare: ${preparation.name} -> ${displayCommand(preparation.command, preparation.args)}`,
    );
  }
  for (const processPlan of plan.processes) {
    console.log(
      `process: ${processPlan.name} -> ${displayCommand(processPlan.command, processPlan.args)}`,
    );
    if (processPlan.startAfter) {
      console.log(`  after: ${processPlan.startAfter.name} -> ${processPlan.startAfter.url ?? processPlan.startAfter.port}`);
    }
    if (processPlan.restart) {
      console.log(`  restart: when it exits after startup, then waits for ${processPlan.restart.readiness.map(service => service.name).join(", ")}`);
    }
  }
  for (const service of plan.readiness) {
    console.log(`ready: ${service.name} -> ${service.url ?? service.port}`);
  }
  console.log(`runtime auth: ${plan.env.LIGHTSPEED_AUTH_MODE}`);
  for (const line of product.describePlan?.(plan) ?? []) console.log(line);
  if (plan.runtime) {
    const providers = developmentProviderKeys(plan.env).map(key => key.providerId);
    // Startup deletes from the vault every launcher key .env no longer sets,
    // so the plan names those too: a key stored by an earlier run is not kept.
    const removed = developmentProviderIds().filter(providerId => !providers.includes(providerId));
    const kept = providers.length ? `${providers.join(", ")} from .env` : "no keys from .env";
    console.log(`development vault: ${DEVELOPMENT_VAULT} (${kept}${removed.length ? `; startup removes any stored ${removed.join(" or ")} key` : ""})`);
  }
  console.log(
    `environment daemon: ${plan.envd ? `${plan.envd.endpoint} (workspace ${plan.envd.workspace})` : "off"}`,
  );
}

function printRunning(plan) {
  console.log("\nLightspeed development stack is running:");
  console.log(`  profile       ${plan.profile}`);
  if (plan.runtime) {
    console.log(`  runtime       ${plan.env.LIGHTSPEED_API_URL}`);
    if (plan.envd) console.log(`  envd          ${plan.envd.endpoint}  (attach: lightspeed environment register)`);
  }
  for (const line of product.describeRunning?.(plan) ?? []) console.log(`  ${line}`);
  console.log(
    plan.infra
      ? "\nPress Ctrl-C to stop host processes; infrastructure remains available.\n"
      : "\nPress Ctrl-C to stop.\n",
  );
}

function displayCommand(command, args) {
  const relative = path.isAbsolute(command) ? path.relative(repoRoot, command) : command;
  return [relative, ...args].join(" ");
}

function printHelp() {
  const names = Object.keys(profiles);
  const defaultProfile = product.defaultProfile ?? "runtime";
  const width = Math.max(...names.map(name => name.length)) + 2;
  console.log(`Usage:
  ./dev.sh                                 Start the ${defaultProfile} profile
  ./dev.sh [start] <profile>               Start ${names.slice(0, -1).join(", ")} or ${names.at(-1)}
  ./dev.sh [profile] --require-api-keys    Fail without OPENAI_API_KEY or ANTHROPIC_API_KEY in
                                           .env, which fill the shared development vault
                                           (default only warns)
  ./dev.sh [profile] --no-token-bootstrap  Use configured or saved runtime tokens; do not generate tokens
  ./dev.sh [profile] --no-envd             Do not start the local environment daemon
                                           (same as LIGHTSPEED_DEV_ENVD=off)
  ./dev.sh [profile] --debug               Include launcher stack traces in errors
  ./dev.sh --plan <profile>                Print a profile without starting it
  ./dev.sh status                          Show host supervisor and infrastructure
  ./dev.sh stop                            Stop host processes; keep infrastructure
  ./dev.sh down [--volumes]                Stop host processes and infrastructure
  ./dev.sh reset                           Reset Postgres and MinIO development state

Profiles:
${names.map(name => `  ${name.padEnd(width)}${profiles[name].help.join(`\n  ${" ".repeat(width)}`)}`).join("\n")}`);
}
