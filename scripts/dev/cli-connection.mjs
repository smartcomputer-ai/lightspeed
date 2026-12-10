// Private local token files shared by the runtime, operator CLI, and Platform.
import { chmodSync, existsSync, lstatSync, mkdirSync, readFileSync, renameSync, writeFileSync } from "node:fs";
import path from "node:path";
import { randomBytes, randomUUID } from "node:crypto";
import { DevError } from "./errors.mjs";

function writePrivate(file, text) {
  const dir = path.dirname(file);
  mkdirSync(dir, { recursive: true, mode: 0o700 });
  if (lstatSync(dir).isSymbolicLink()) throw new DevError("Development credential directory must not be a symlink.");
  chmodSync(dir, 0o700);
  const temporary = `${file}.${randomUUID()}.tmp`;
  writeFileSync(temporary, text, { mode: 0o600, flag: "wx" });
  renameSync(temporary, file);
}
function readPrivate(file) {
  const stat = lstatSync(file);
  if (!stat.isFile() || (stat.mode & 0o077) !== 0) throw new DevError("Development credentials must be owner-only regular files.");
  return readFileSync(file, "utf8");
}

// Execution environments and frontend processes must not inherit API credentials.
// Model provider keys stay with the launcher, which stores them in the
// development vault; no process reads them from its environment.
export function processEnvironment(env, role) {
  return Object.fromEntries(Object.entries(env).filter(([name]) => {
    if (DEVELOPMENT_PROVIDER_KEYS.some(([, variable]) => variable === name)) return false;
    if (/^LIGHTSPEED_API_TOKEN(?:_|$)/.test(name)) return role === "runtime";
    if (/^LIGHTSPEED_PLATFORM_API_TOKEN(?:_|$)/.test(name)) return role === "platform";
    return true;
  }));
}

function validateToken(secret, source) {
  if (secret.length < 32 || /[^\x21-\x7e]/.test(secret)) {
    throw new DevError(`${source} must contain at least 32 printable ASCII characters without whitespace.`);
  }
  return secret;
}

// A mounted secret may have one final newline, as produced by an editor or echo.
function fileToken(contents) {
  return contents.endsWith("\r\n") ? contents.slice(0, -2)
    : contents.endsWith("\n") ? contents.slice(0, -1) : contents;
}

function readPrivateToken(file) {
  return validateToken(fileToken(readPrivate(file)), "Saved runtime token");
}

function configuredSecret(env, name) {
  const inline = env[name];
  const file = env[`${name}_FILE`];
  if (inline !== undefined && file !== undefined) throw new DevError(`Set ${name} or ${name}_FILE, not both.`);
  const secret = file !== undefined ? fileToken(readFileSync(file, "utf8")) : inline;
  return secret === undefined ? undefined : validateToken(secret, name);
}

export async function prepareCliConnection({ root, env, full, noBootstrap, run }) {
  const directory = path.join(root, ".lightspeed", "cli");
  const handoff = path.join(directory, "connection.json");
  const universe = env.LIGHTSPEED_PG_UNIVERSE_ID;
  await run("development universe", "cargo", ["run", "-p", "temporal-runtime", "--", "universe", "create", "--universe-id", universe, "--handle", "development"], env);
  if (env.LIGHTSPEED_AUTH_MODE === "single") {
    writePrivate(handoff, JSON.stringify({ endpoint: env.LIGHTSPEED_API_URL, single: true, credentialKind: "none", serverKind: "runtime", ownedCredential: false, universe }, null, 2));
    return { handoff, tokenEnvironment: {} };
  }
  if (env.LIGHTSPEED_AUTH_MODE !== "authenticated") throw new DevError("Expected single or authenticated runtime mode.");

  function token(kind, supplied) {
    const file = path.join(directory, `${kind}.token`);
    const saved = supplied === undefined && existsSync(file) ? readPrivateToken(file) : undefined;
    const secret = supplied ?? saved ?? (noBootstrap ? undefined : `lsr_${randomBytes(32).toString("base64url")}`);
    if (!secret) throw new DevError(`No ${kind} runtime token configured. Supply a token or omit --no-token-bootstrap.`);
    validateToken(secret, `The ${kind} runtime token`);
    writePrivate(file, secret);
    return { file, secret };
  }

  const namedCli = configuredSecret(env, "LIGHTSPEED_API_TOKEN_CLI");
  const defaultToken = configuredSecret(env, "LIGHTSPEED_API_TOKEN");
  const cli = token("cli", namedCli ?? defaultToken);
  const usesDefault = namedCli === undefined && defaultToken !== undefined;
  const tokenEnvironment = usesDefault
    ? { LIGHTSPEED_API_TOKEN_FILE: cli.file }
    : { LIGHTSPEED_API_TOKEN_CLI_FILE: cli.file };
  // Replace inline sources with private file paths so process plans never need secrets.
  delete env.LIGHTSPEED_API_TOKEN_CLI;
  if (full) {
    const platform = token("platform", configuredSecret(env, "LIGHTSPEED_PLATFORM_API_TOKEN") ?? configuredSecret(env, "LIGHTSPEED_API_TOKEN_PLATFORM"));
    // A shared secret has one runtime identity. Keep the CLI/default name;
    // Platform still gets its own protected consumer file.
    if (platform.secret !== cli.secret && platform.secret !== defaultToken) {
      tokenEnvironment.LIGHTSPEED_API_TOKEN_PLATFORM_FILE = platform.file;
    } else {
      delete env.LIGHTSPEED_API_TOKEN_PLATFORM_FILE;
    }
    tokenEnvironment.LIGHTSPEED_PLATFORM_API_TOKEN_FILE = platform.file;
    delete env.LIGHTSPEED_API_TOKEN_PLATFORM;
    delete env.LIGHTSPEED_PLATFORM_API_TOKEN;
  }
  // The default token, if used for the CLI, must not also appear under a second name.
  if (usesDefault) {
    delete env.LIGHTSPEED_API_TOKEN;
    delete env.LIGHTSPEED_API_TOKEN_CLI_FILE;
  }
  Object.assign(env, tokenEnvironment);
  writePrivate(handoff, JSON.stringify({ endpoint: env.LIGHTSPEED_API_URL, single: false, credentialKind: "runtimeToken", serverKind: "runtime", credentialFile: cli.file, ownedCredential: false, universe }, null, 2));
  return { handoff, tokenEnvironment };
}

// A deployment-scope request function for development setup: the CLI's
// runtime token, or none in single mode. Null when no credential exists.
function developmentRuntime({ env, handoff, request }) {
  const single = env.LIGHTSPEED_AUTH_MODE === "single";
  const connection = handoff ? JSON.parse(readPrivate(handoff)) : null;
  const secret = single ? null : connection?.credentialFile
    ? readPrivateToken(connection.credentialFile) : configuredSecret(env, "LIGHTSPEED_PLATFORM_API_TOKEN");
  if (!single && !secret) return null;
  const headers = { "content-type": "application/json" };
  if (!single) headers.authorization = `Bearer ${secret}`;
  const base = env.LIGHTSPEED_API_URL.replace(/\/$/, "");
  return (method, path, params) => request(`${base}${path}`, {
    method, headers, redirect: "error", signal: AbortSignal.timeout(10_000),
    ...(params ? { body: JSON.stringify(params) } : {}),
  });
}

// The shared vault ./dev.sh fills from .env and attaches to the development
// universe; the Platform development seed requires it for every Platform
// universe.
export const DEVELOPMENT_VAULT = "development";
const DEVELOPMENT_PROVIDER_KEYS = [["openai", "OPENAI_API_KEY"], ["anthropic", "ANTHROPIC_API_KEY"]];

// The providers the launcher manages in the development vault.
export function developmentProviderIds() {
  return DEVELOPMENT_PROVIDER_KEYS.map(([providerId]) => providerId);
}

// Provider keys configured in .env; empty values and set_your_ placeholders
// count as unset.
export function developmentProviderKeys(env) {
  return DEVELOPMENT_PROVIDER_KEYS.flatMap(([providerId, variable]) => {
    const secret = env[variable]?.trim();
    return secret && !secret.startsWith("set_your_") ? [{ providerId, variable, secret }] : [];
  });
}

// Make the shared development vault match .env: store each configured
// provider key as a model provider, delete each launcher provider whose key
// is no longer configured (the vault belongs to the launcher, so a key removed
// from .env must stop being used), and attach the vault to the development
// universe, keeping any other shared vault the universe uses. Every step is
// idempotent, so restarts refresh the keys. Runs once the runtime is ready and
// before Platform starts. `seeded` says whether the vault now holds
// keys; `removed` names the providers this run deleted from it.
export async function seedDevelopmentVault({ env, handoff, fetch: request = globalThis.fetch }) {
  const keys = developmentProviderKeys(env);
  const send = developmentRuntime({ env, handoff, request });
  if (!send) return { seeded: false, removed: [] };
  async function call(step, method, path, params) {
    const response = await send(method, path, params);
    if (!response.ok) {
      throw new DevError(`Development vault setup failed while ${step} (HTTP ${response.status}).`, {
        hint: "Check the runtime output above. Stored keys need LIGHTSPEED_SECRETS_MASTER_KEY, which scripts/dev/env.sh sets.",
      });
    }
    return response.json();
  }
  const vault = encodeURIComponent(DEVELOPMENT_VAULT);
  const removed = [];
  for (const [providerId] of DEVELOPMENT_PROVIDER_KEYS) {
    if (keys.some(key => key.providerId === providerId)) continue;
    // Not found: the vault or the provider is already gone.
    const deleted = await send("DELETE", `/vaults/${vault}/providers/${providerId}`);
    await deleted.body?.cancel();
    if (deleted.ok) removed.push(providerId);
    else if (deleted.status !== 404) {
      throw new DevError(`Development vault setup failed while removing the ${providerId} key (HTTP ${deleted.status}).`, {
        hint: "Check the runtime output above.",
      });
    }
  }
  if (keys.length === 0) return { seeded: false, removed };
  // Creation is idempotent by handle; a conflict also means it exists.
  const created = await send("POST", "/vaults", { handle: DEVELOPMENT_VAULT, displayName: "Development" });
  await created.body?.cancel();
  if (!created.ok && created.status !== 409) {
    throw new DevError(`Development vault setup failed while creating the vault (HTTP ${created.status}).`);
  }
  for (const { providerId, secret } of keys) {
    await call(`storing the ${providerId} key`, "PUT", `/vaults/${vault}/providers/${providerId}`, {
      config: { type: "modelApiKey" }, secret,
    });
  }
  const universe = `/universes/${encodeURIComponent(env.LIGHTSPEED_PG_UNIVERSE_ID)}/vaults`;
  const { vaults = [] } = await call("reading the development universe's vaults", "GET", universe);
  const shared = vaults.filter(entry => !entry.own).sort((a, b) => a.position - b.position);
  if (!shared.some(entry => entry.handle === DEVELOPMENT_VAULT)) {
    await call("attaching the vault to the development universe", "PUT", universe, {
      vaults: [...shared.map(entry => entry.vaultId), DEVELOPMENT_VAULT],
    });
  }
  return { seeded: true, removed };
}

// The development universe's default models: development policy only,
// chosen by which provider key .env configures. Model ids are the built-in
// catalog's. The Platform's development template names the same models.
export const DEVELOPMENT_DEFAULT_MODELS = {
  openai: {
    agentRun: { providerId: "openai", apiKind: "openai:responses", model: "gpt-6.2-sol" },
    speechToText: { providerId: "openai", apiKind: "openai:audio-transcriptions", model: "gpt-transcribe" },
  },
  anthropic: {
    agentRun: { providerId: "anthropic", apiKind: "anthropic:messages", model: "claude-sonnet-5-5" },
  },
};

// The provider whose models the development defaults name: the first
// configured key in launcher order (OpenAI, then Anthropic), or undefined.
export function developmentModelProvider(env) {
  return developmentProviderKeys(env).map(key => key.providerId).find(id => DEVELOPMENT_DEFAULT_MODELS[id]);
}

// Whether `defaults` holds exactly one provider's development models and
// nothing else, which is what this launcher writes.
function launcherDefaults(defaults) {
  return Object.values(DEVELOPMENT_DEFAULT_MODELS).some(models =>
    ["agentRun", "speechToText"].every(slot => JSON.stringify(defaults[slot] ?? null) === JSON.stringify(models[slot] ?? null)));
}

// Sets the runtime development universe's default models when nobody has
// touched them yet (revision zero), and follows .env when they are still
// exactly what this launcher wrote for another provider. A default someone
// chose or cleared stays as its owner left it. Platform universes get theirs
// from the development template instead. Runs once the runtime is ready.
// Returns the provider whose models were set, or undefined when nothing was
// set.
export async function seedDevelopmentModelDefaults({ env, handoff, fetch: request = globalThis.fetch }) {
  const provider = developmentModelProvider(env);
  const send = developmentRuntime({ env, handoff, request });
  if (!provider || !send) return undefined;
  const endpoint = `/universes/${encodeURIComponent(env.LIGHTSPEED_PG_UNIVERSE_ID)}/model-defaults`;
  async function call(method, path, params) {
    const response = await send(method, path, params);
    // Another setup or a user changed the defaults first; their choice wins.
    if (method === "PUT" && response.status === 409) {
      await response.body?.cancel();
      return null;
    }
    if (!response.ok) throw new DevError(`Development model setup failed (HTTP ${response.status}).`, { hint: "Check the runtime output above." });
    return (await response.json()).defaults;
  }
  let defaults = await call("GET", endpoint);
  const wanted = DEVELOPMENT_DEFAULT_MODELS[provider];
  if (defaults.revision !== 0 && !launcherDefaults(defaults)) return undefined;
  let changed = false;
  for (const slot of ["agentRun", "speechToText"]) {
    const model = wanted[slot] ?? null;
    if (JSON.stringify(defaults[slot] ?? null) === JSON.stringify(model)) continue;
    defaults = await call("PUT", `${endpoint}/${slot}`, { model, expectedRevision: defaults.revision });
    if (!defaults) return undefined;
    changed = true;
  }
  return changed ? provider : undefined;
}

