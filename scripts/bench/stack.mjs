// Everything the benchmark needs, only for itself: PostgreSQL, Temporal and MinIO in
// Docker, the runtime, and a daemon for each kind of machine. All of it is on free ports,
// has names of its own, and is removed by `stop`.
import { randomBytes } from "node:crypto";
import { appendFileSync, existsSync, mkdirSync, mkdtempSync, rmSync, writeFileSync } from "node:fs";
import net from "node:net";
import { once } from "node:events";
import { tmpdir } from "node:os";
import path from "node:path";
import { setTimeout as sleep } from "node:timers/promises";
import { fileURLToPath } from "node:url";
import { launchCommand, stopCommands } from "../dev/processes.mjs";
import { waitForService } from "../dev/startup.mjs";
import { startModel } from "./model.mjs";
import { startProxy } from "./proxy.mjs";

const COMPOSE_FILE = fileURLToPath(new URL("../dev/docker-compose.yaml", import.meta.url));
const UNIVERSE = "00000000-0000-4000-8000-000000000001";
const BUCKET = "bench";
const DYNAMIC_CONFIG = "--dynamic-config-value";
const DATABASE_FILE = "--db-filename";

/** The containers and the ports in them that the benchmark connects to. */
const SERVICES = { postgres: [5432], temporal: [7233], minio: [9000], mc: [] };

/**
 * The services of `./dev.sh`, with the same images and settings, but nothing by which
 * they could meet the containers and volumes of a developer. Temporal keeps its database
 * in memory unless asked for the file, because the disk can take longer than the runtime.
 */
export function benchServices({ services }, { temporalDefaults = false, temporalOnDisk = false } = {}) {
  const volumes = {};
  const temporalCommand = without(services.temporal.command, [
    ...(temporalDefaults ? [DYNAMIC_CONFIG] : []),
    ...(temporalOnDisk ? [] : [DATABASE_FILE]),
  ]);
  const own = Object.fromEntries(Object.entries(SERVICES).map(([name, ports]) => {
    const { image, command, environment, user, healthcheck, volumes: mounts = [], profiles } = services[name];
    for (const { source } of mounts) volumes[source] = {};
    return [name, {
      image, environment, user, healthcheck, profiles,
      command: name === "temporal" ? temporalCommand : command,
      volumes: mounts.map(({ source, target }) => ({ type: "volume", source, target })),
      ports: ports.map((port) => `127.0.0.1::${port}`),
    }];
  }));
  return { services: own, volumes };
}

/** The dynamic settings that a command of the Temporal server contains. */
export function dynamicConfig(command) {
  return command.filter((_, index) => command[index - 1] === DYNAMIC_CONFIG);
}

/** The command without these options and their values. */
function without(command, options) {
  return command.filter((argument, index) => !options.includes(argument) && !options.includes(command[index - 1]));
}

export class Stack {
  #project = `lightspeed-bench-${randomBytes(4).toString("hex")}`;
  #directory = mkdtempSync(path.join(tmpdir(), "lightspeed-bench-"));
  #composeFile = path.join(this.#directory, "docker-compose.json");
  #processes = [];
  #closers = [];
  #stopping = false;
  #crash = Promise.withResolvers();
  #options;
  #api;
  #postgres;

  /** What the processes print goes to the file that the options name. */
  #write = (text) => { if (this.#options.log) appendFileSync(this.#options.log, `${new Date().toISOString()} ${text}`); };

  /** Rejects if the runtime or a daemon ends by itself. */
  crashed = this.#crash.promise;

  constructor(options) {
    this.#options = options;
    this.crashed.catch(() => {});
  }

  /** The runtime, and the machines on which `commands.mjs` runs its commands. */
  async start() {
    const gateway = await this.startRuntime();
    this.#options.progress("Starting the daemons");
    const { port } = await this.addMachine("near");
    const { port: distant } = await this.#keep(startProxy(port, this.#options.distanceMs));
    await this.#connect("distant", distant);
    await this.#startRegisteredDaemon("registered", gateway);
  }

  /** Everything but machines. */
  async startRuntime() {
    const { progress } = this.#options;
    progress("Starting PostgreSQL, Temporal and MinIO");
    const services = await this.#startServices();
    this.temporalSettings = dynamicConfig(services.temporal.command);
    progress("Starting the runtime");
    this.model = await this.#keep(startModel());
    const gateway = await this.#launchRuntime(services);
    await this.#declareProviders();
    return gateway;
  }

  /**
   * A machine with a daemon of its own, that far away in each direction. Answers the
   * directory in which its commands begin, the process and the port of the daemon.
   */
  async addMachine(environmentId, distanceMs = 0) {
    const port = await freePort();
    const daemon = this.#startDaemon(environmentId, ["--listen", `127.0.0.1:${port}`]);
    await waitForService({ name: "The daemon", port }, { isStopping: () => this.#stopping });
    const reached = distanceMs ? (await this.#keep(startProxy(port, distanceMs))).port : port;
    await this.#connect(environmentId, reached);
    return { ...daemon, port };
  }

  async #startServices() {
    const resolved = await this.#run("docker compose config", "docker",
      ["compose", "--project-name", this.#project, "--file", COMPOSE_FILE, "--profile", "*", "config", "--format", "json"], { captureStdout: true });
    const compose = benchServices(JSON.parse(resolved), this.#options);
    const { postgres, minio } = compose.services;
    this.#postgres = postgres.environment;
    writeFileSync(this.#composeFile, JSON.stringify(compose));
    await this.#compose(["up", "--detach", "--wait", "postgres", "temporal", "minio"]);
    const { MINIO_ROOT_USER: user, MINIO_ROOT_PASSWORD: password } = minio.environment;
    await this.#compose(["run", "--rm", "--no-TTY", "--no-deps", "--env", `MC_HOST_local=http://${user}:${password}@minio:9000`, "mc", "mb", `local/${BUCKET}`]);
    this.postgresUrl = `postgres://${postgres.environment.POSTGRES_USER}:${postgres.environment.POSTGRES_PASSWORD}@${await this.#address("postgres")}/${postgres.environment.POSTGRES_DB}`;
    return compose.services;
  }

  async #launchRuntime({ minio }) {
    const [api, webhooks, gateway] = [await freePort(), await freePort(), await freePort()];
    const env = {
      ...this.#environment(),
      LIGHTSPEED_AUTH_MODE: "single",
      LIGHTSPEED_PG_UNIVERSE_ID: UNIVERSE,
      LIGHTSPEED_POSTGRES_URL: this.postgresUrl,
      LIGHTSPEED_SECRETS_MASTER_KEY: randomBytes(32).toString("base64"),
      LIGHTSPEED_GATEWAY_BIND: `127.0.0.1:${api}`,
      LIGHTSPEED_PUBLIC_BIND: `127.0.0.1:${webhooks}`,
      LIGHTSPEED_ENVIRONMENT_GATEWAY_BIND: `127.0.0.1:${gateway}`,
      LIGHTSPEED_ALLOW_EXTERNAL_ENVIRONMENTS: "true",
      LIGHTSPEED_OBJECT_STORE_ENDPOINT: `http://${await this.#address("minio")}`,
      LIGHTSPEED_OBJECT_STORE_BUCKET: BUCKET,
      LIGHTSPEED_OBJECT_STORE_FORCE_PATH_STYLE: "true",
      AWS_ACCESS_KEY_ID: minio.environment.MINIO_ROOT_USER,
      AWS_SECRET_ACCESS_KEY: minio.environment.MINIO_ROOT_PASSWORD,
      TEMPORAL_ADDRESS: await this.#address("temporal"),
      ANTHROPIC_BASE_URL: this.model.url,
    };
    await this.#run("migration", this.#options.runtime, ["migrate"], { env });
    const runtime = this.#launch("runtime", this.#options.runtime, [], { env });
    this.#supervise(runtime);
    this.runtimePid = runtime.child.pid;
    this.#api = `http://127.0.0.1:${api}`;
    await waitForService({ name: "The runtime", url: `${this.#api}/health` }, { isStopping: () => this.#stopping });
    return gateway;
  }

  /** The built-in Anthropic provider needs a key, although the scripted model reads none. */
  async #declareProviders() {
    const providers = `/api/v1/vaults/${UNIVERSE}/providers`;
    const endpoint = { baseUrl: this.model.url, apiKinds: ["openai:responses", "openai:completions"] };
    await this.api("PUT", `${providers}/bench`, { config: { type: "modelEndpoint", endpoint } });
    await this.api("PUT", `${providers}/anthropic`, { config: { type: "modelApiKey" }, secret: "unused" });
  }

  /** A machine that the runtime connects to. */
  async #connect(environmentId, port) {
    await this.universe("POST", "/external-environments", { requestId: environmentId, environmentId, endpoint: `ws://127.0.0.1:${port}` });
  }

  /** A machine that connects to the runtime. */
  async #startRegisteredDaemon(environmentId, gateway) {
    const registrationKeyId = "bench";
    const { secret } = await this.universe("POST", "/environment-registration-keys", { registrationKeyId, displayName: "Benchmark", identityMode: "persistent" });
    await this.universe("PUT", `/environments/${environmentId}/registration`, { registrationKeyId, name: environmentId });
    const keyFile = path.join(this.#directory, "registration-key");
    writeFileSync(keyFile, secret, { mode: 0o600 });
    this.#startDaemon(environmentId, ["--gateway-url", `ws://127.0.0.1:${gateway}/environments/connect`,
      "--registration-key-file", keyFile, "--registration-name", environmentId]);
    for (const deadline = Date.now() + 30_000; ; await sleep(200)) {
      const { environment } = await this.universe("GET", `/environments/${environmentId}`);
      if (environment.status === "ready") return;
      if (Date.now() > deadline) throw new Error(`The daemon did not register: its environment is still ${environment.status}.`);
    }
  }

  #startDaemon(name, args) {
    const [work, state] = ["work", "state"].map((folder) => path.join(this.#directory, name, folder));
    for (const folder of [work, state]) mkdirSync(folder, { recursive: true });
    const daemon = this.#launch(`daemon ${name}`, this.#options.daemon, ["--cwd", work, "--state-dir", state, ...args]);
    this.#supervise(daemon);
    return { work, pid: daemon.child.pid };
  }

  /** Calls the runtime's API below its one universe. */
  universe(method, url, body) {
    return this.api(method, `/api/v1/universes/${UNIVERSE}${url}`, body);
  }

  async api(method, url, body) {
    const response = await this.#fetch(url, {
      method, body: body && JSON.stringify(body), headers: body && { "content-type": "application/json" },
    });
    const text = await response.text();
    if (!response.ok) throw new Error(`${method} ${url} failed with ${response.status}: ${text}`);
    return JSON.parse(text);
  }

  /** The text of a file in a workspace, or `undefined` if there is none. */
  async file(workspaceId, name) {
    const response = await this.#fetch(`/api/v1/universes/${UNIVERSE}/vfs/workspaces/${workspaceId}/files/content?path=${encodeURIComponent(`/${name}`)}`);
    const text = await response.text();
    if (response.status === 404) return undefined;
    if (!response.ok) throw new Error(`Reading ${name} failed with ${response.status}: ${text}`);
    return text;
  }

  #fetch(url, options) {
    return fetch(`${this.#api}${url}`, options).catch(async (error) => {
      // If the runtime crashed, its output says more than the lost connection.
      await Promise.race([this.crashed, sleep(1_000)]);
      throw error;
    });
  }

  /** The events of a session in Temporal's history. */
  async history(sessionId) {
    const output = await this.#compose(["exec", "--no-TTY", "temporal", "temporal", "workflow", "show",
      "--address", "127.0.0.1:7233", "--workflow-id", `${UNIVERSE}/${sessionId}`, "--output", "json"], { captureStdout: true });
    return JSON.parse(output).events;
  }

  /** The answer of a query to the database. */
  async query(sql) {
    const { POSTGRES_USER, POSTGRES_DB } = this.#postgres;
    return (await this.#compose(["exec", "--no-TTY", "postgres", "psql", "--username", POSTGRES_USER, "--dbname", POSTGRES_DB,
      "--tuples-only", "--no-align", "--command", sql], { captureStdout: true })).trim();
  }

  /** Stops and removes everything, no matter how far `start` came. */
  async stop() {
    this.#stopping = true;
    for (const close of this.#closers) close();
    await stopCommands(this.#processes, { graceMs: 5_000, write: () => {} });
    try {
      if (existsSync(this.#composeFile)) {
        await launchCommand({
          name: "docker compose down", command: "docker", cwd: this.#directory, env: process.env,
          args: [...this.#composeArguments(), "--profile", "*", "down", "--volumes", "--timeout", "2"],
        }, { write: () => {} }).done;
      }
    } catch (error) {
      throw new Error(`Docker could not remove everything. Do it with: docker compose --project-name ${this.#project} down --volumes`, { cause: error });
    } finally {
      rmSync(this.#directory, { recursive: true, force: true });
    }
  }

  /** The runtime and the daemons see nothing of the caller's settings, `.env` files and shell profile. */
  #environment() {
    const log = this.#options.log && { RUST_LOG: "info,temporal_runtime=debug" };
    return { PATH: process.env.PATH, HOME: this.#directory, TMPDIR: this.#directory, ...log };
  }

  async #keep(starting) {
    const service = await starting;
    this.#closers.push(service.close);
    return service;
  }

  #composeArguments() {
    return ["compose", "--project-name", this.#project, "--file", this.#composeFile];
  }

  #compose(args, options) {
    return this.#run(`docker compose ${args[0]}`, "docker", [...this.#composeArguments(), ...args], { env: process.env, ...options });
  }

  /** Docker chose the port on this computer. */
  async #address(service) {
    return (await this.#compose(["port", service, String(SERVICES[service][0])], { captureStdout: true })).trim();
  }

  async #run(name, command, args, options) {
    return (await this.#launch(name, command, args, { env: process.env, ...options }).done).stdout;
  }

  #launch(name, command, args, { env = this.#environment(), ...options } = {}) {
    if (this.#stopping) throw new Error("The benchmark is stopping.");
    const record = launchCommand({ name, command, args, cwd: this.#directory, env }, { write: this.#write, ...options });
    record.done.catch(() => {});
    this.#processes.push(record);
    return record;
  }

  #supervise(record) {
    record.done.then(
      () => this.#crash.reject(new Error(`${record.name} ended by itself.`)),
      (error) => this.#crash.reject(error),
    );
  }
}

/** Nothing listens on this port right now. */
async function freePort() {
  const server = net.createServer().listen(0, "127.0.0.1");
  await once(server, "listening");
  const { port } = server.address();
  server.close();
  await once(server, "close");
  return port;
}
