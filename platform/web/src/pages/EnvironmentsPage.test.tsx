// @vitest-environment jsdom
import { act } from "react";
import { createRoot, type Root } from "react-dom/client";
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { afterEach, beforeEach, expect, it, vi } from "vitest";
const { organizationActions, universeActions } = await vi.hoisted(() => import("@lightspeed-ai/platform-shared"));
import { ApiError, type Environment, type EnvironmentRegistrationKey, type EnvironmentTemplate } from "@/api";
import { PermissionIdentityProvider } from "@/lib/permissions";
import { EnvironmentsPage } from "./EnvironmentsPage";
import { settleQueries } from "@/test/settle-queries";

const mocks = vi.hoisted(() => ({ api: vi.fn(), role: "viewer", canMintRegistrationKeys: undefined as boolean | undefined, applications: true }));
vi.mock("@/api", async (original) => ({ ...await original<typeof import("@/api")>(), api: mocks.api }));
vi.mock("@/lib/universes", () => ({
  useActiveUniverse: () => ({ universe: { id: "universe", role: mocks.role, actions: [...universeActions([mocks.role as never])], canMintRegistrationKeys: mocks.canMintRegistrationKeys }, handle: "test", isLoading: false }),
  useFeature: (key: string) => key === "applications" && mocks.applications,
}));

function environment(
  id: string,
  source: Environment["source"],
  status: Environment["status"] = "ready",
  state: Environment["state"] = "open",
): Environment {
  return {
    environmentId: id, displayName: id, source, state, status,
    stateChangedAtMs: 1, createdAtMs: 1, updatedAtMs: 1, requestId: id,
  };
}
const template: EnvironmentTemplate = {
  providerId: "incus", templateId: "dev", displayName: "Dev box", deprecated: false,
  powerStates: ["running", "paused"], publicIngress: true,
};
const provisioned = environment("Build box", {
  type: "provisioned", providerId: "incus", templateId: "dev", targetId: "target",
  observed: { phase: "active", power: "paused", observedAtMs: 1 },
}, "paused");
const registered = environment("Runner", {
  type: "registered", daemonId: "daemon", registrationKeyId: "key-id", identityMode: "persistent",
  connected: false, connectionChangedAtMs: 1, lastSeenAtMs: 1,
}, "away");
const external = environment("External box", { type: "external", endpoint: "ws://example.test/" });
/// Declared under `key-id` as "build-01"; no daemon has registered yet.
const declaredSource: Extract<Environment["source"], { type: "registered" }> = {
  type: "registered", registrationKeyId: "key-id", name: "build-01", identityMode: "persistent",
  connected: false, connectionChangedAtMs: 1, lastSeenAtMs: 1,
};
const declared = environment("Declared box", declaredSource, "away");
const declaredWithDaemon = environment("Declared box", { ...declaredSource, daemonId: "daemon-1" }, "away");
const registrationKey: EnvironmentRegistrationKey = {
  registrationKeyId: "key-id", displayName: "Build machines", keyPrefix: "lsrk_abc", identityMode: "persistent",
  declaredOnly: true, ephemeralDisconnectGraceMs: 300_000, offlineCloseAfterMs: 600_000, status: "active",
  registeredEnvironmentCount: 1, activeEnvironmentCount: 1, createdAtMs: 1, updatedAtMs: 1,
};
let rows: Environment[];
let keys: EnvironmentRegistrationKey[];
let root: Root;
let container: HTMLDivElement;
let client: QueryClient;

/// `GET /environments[?includeClosed=true&after=…]` serves one page of `rows`.
function environmentPage(path: string) {
  const query = new URLSearchParams(path.split("?")[1] ?? "");
  const includeClosed = query.get("includeClosed") === "true";
  return { environments: rows.filter((row) => includeClosed || row.state !== "closed"), nextAfter: null };
}
const isEnvironmentList = (path: string) => path.split("?")[0]!.endsWith("/environments");
const listReads = () => mocks.api.mock.calls.filter(([, path]) => isEnvironmentList(path)).map(([, path]) => path as string);
const agentChecks = () => mocks.api.mock.calls.filter(([, path]) => path.endsWith("/agents"));

beforeEach(() => {
  vi.useFakeTimers();
  vi.stubGlobal("IS_REACT_ACT_ENVIRONMENT", true);
  vi.stubGlobal("PointerEvent", MouseEvent);
  window.localStorage.clear();
  mocks.role = "viewer";
  mocks.canMintRegistrationKeys = undefined;
  mocks.applications = true;
  rows = [registered, external, provisioned];
  keys = [];
  mocks.api.mockReset().mockImplementation(async (method: string, path: string) => {
    if (method !== "GET") return {};
    if (isEnvironmentList(path)) return environmentPage(path);
    if (path.endsWith("/environment-registration-keys")) return keys;
    if (path.endsWith("/environment-templates")) return [template];
    if (path.endsWith("/secrets")) return { credentials: [], providers: [] };
    if (path.endsWith("/hints")) return { devEnvdEndpoint: null };
    if (path.endsWith("/applications")) return { applications: [], services: [], canPublish: mocks.role === "operator", allowPublic: true };
    if (path.endsWith("/environment-providers") || path.endsWith("/credentials")) return [];
    throw new Error(`Unexpected request: ${path}`);
  });
  client = new QueryClient({ defaultOptions: { queries: { retry: false, gcTime: Infinity } } });
  container = document.createElement("div");
  document.body.append(container);
  root = createRoot(container);
});
afterEach(async () => {
  await act(async () => root.unmount());
  client.clear();
  container.remove();
  vi.useRealTimers();
  vi.unstubAllGlobals();
});
async function settle(options?: { pending?: boolean }) {
  await settleQueries(client, options);
}
async function show(options?: { pending?: boolean }) {
  await act(async () => root.render(
    <QueryClientProvider client={client}><PermissionIdentityProvider userId="user" platformAdmin={false}>
      <EnvironmentsPage />
    </PermissionIdentityProvider></QueryClientProvider>,
  ));
  await settle(options);
}
async function details(name: string) {
  const button = container.querySelector<HTMLButtonElement>(`button[aria-label="Details for ${name}"]`)!;
  await act(async () => button.click());
  await settle();
  return button;
}
const dialog = () => document.body.querySelector<HTMLElement>('[role="dialog"]')!;
async function closeDetails() {
  await act(async () => dialog().querySelector<HTMLButtonElement>('[data-slot="dialog-close"]')!.click());
  await settle();
}
const buttonLabels = () => [...dialog().querySelectorAll("button")].map((button) => button.textContent);
const buttonIn = (scope: ParentNode, label: string) =>
  [...scope.querySelectorAll("button")].find((button) => button.textContent === label)!;
const dialogTitled = (title: string) =>
  [...document.body.querySelectorAll<HTMLElement>('[role="dialog"], [role="alertdialog"]')].find((element) =>
    document.getElementById(element.getAttribute("aria-labelledby")!)?.textContent === title)!;
async function click(element: HTMLElement) {
  await act(async () => element.click());
  await settle();
}
async function type(id: string, value: string) {
  const field = document.getElementById(id) as HTMLInputElement;
  await act(async () => {
    Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, "value")!.set!.call(field, value);
    field.dispatchEvent(new Event("input", { bubbles: true }));
  });
}
const writes = () => mocks.api.mock.calls.filter(([method]) => method !== "GET");
/// The enrollment section lists keys behind a disclosure.
async function showRegistrationKeys() {
  mocks.role = "operator";
  await show();
  await click([...container.querySelectorAll("button")].find((button) => button.textContent?.startsWith("Registration keys"))!);
}

it("shows one sorted semantic inventory with source-specific signals and lazy modal details", async () => {
  await show();
  const table = container.querySelector('table[aria-label="Environments"]')!;
  expect([...table.querySelectorAll("thead th")].map((cell) => cell.textContent)).toEqual(["Environment", "Source", "Status", "Details"]);
  expect([...table.querySelectorAll("tbody tr")].map((row) => row.querySelector("td [title]")?.getAttribute("title"))).toEqual([
    "Build box", "External box", "Runner",
  ]);
  expect(table.textContent).toContain("Paused");
  expect(table.textContent).toContain("incus · Dev box");
  expect(table.textContent).toContain("Disconnected");
  expect(table.textContent).toContain("Last seen");
  expect(table.textContent).toContain("key-id");
  expect(table.textContent).toContain("ws://example.test/");
  expect(listReads()).toEqual(["/api/ui/universes/universe/environments"]);
  expect(mocks.api.mock.calls.some(([, path]) => path.endsWith("/credentials"))).toBe(false);
  expect(mocks.api.mock.calls.some(([, path]) => path.endsWith("/environment-registration-keys"))).toBe(false);
  expect(dialog()).toBeNull();
  const button = await details("Runner");
  expect(button.getAttribute("aria-haspopup")).toBe("dialog");
  expect(document.getElementById(dialog().getAttribute("aria-labelledby")!)?.textContent).toBe("Runner");
  expect(dialog().textContent).toContain("daemon");
  expect(dialog().textContent).toContain("Persistent · waits for its daemon to reconnect");
  expect(dialog().closest("table")).toBeNull();
  expect(table.querySelectorAll("tbody tr")).toHaveLength(3);
  expect(table.textContent).not.toContain("Secret environment variables");
  expect(mocks.api.mock.calls.filter(([, path]) => path.endsWith("/credentials")).map(([, path]) => path)).toEqual([
    "/api/ui/universes/universe/environments/Runner/credentials",
  ]);
  expect(dialog().textContent).not.toContain("Close environment");
  expect(buttonLabels()).not.toContain("Check agents");
  expect(agentChecks()).toHaveLength(0);
  await closeDetails();
  expect(dialog()).toBeNull();
  expect(document.activeElement).toBe(button);
  expect(table.querySelectorAll("tbody tr")).toHaveLength(3);
});

it("checks agents on request and keeps the result visible after a failed recheck", async () => {
  mocks.role = "contributor";
  const path = "/api/ui/universes/universe/environments/Build%20box/agents";
  const fallback = mocks.api.getMockImplementation()!;
  const agents = [
    { agentId: "codex", displayName: "Codex", driver: "acp" },
    { agentId: "claude-code", displayName: "Claude Team", driver: "acp" },
    { agentId: "custom-build", displayName: "Build agent", driver: "other" },
  ];
  mocks.api.mockImplementation(async (method: string, request: string) => {
    if (request !== path) return fallback(method, request);
    if (agentChecks().length > 1) throw new ApiError(409, { error: "Daemon unavailable" });
    return { agents };
  });

  await show();
  const table = container.querySelector('table[aria-label="Environments"]')!;
  expect([...table.querySelectorAll("thead th")].map((cell) => cell.textContent)).toEqual(["Environment", "Source", "Agents", "Status", "Details"]);
  const row = table.querySelector("tbody tr")!;
  const agentCell = row.querySelectorAll("td")[2]!;
  expect(agentCell.textContent).toBe("Unknown");
  expect(agentChecks()).toHaveLength(0);

  await details("Build box");
  expect(dialog().textContent).toContain("Checking agents may wake this environment.");
  expect(agentChecks()).toHaveLength(0);
  await click(buttonIn(dialog(), "Check agents"));
  expect(agentChecks().map(([, url]) => url)).toEqual([path]);
  expect([...agentCell.querySelectorAll("[data-icon-role]")].map((icon) => icon.getAttribute("data-icon-role")))
    .toEqual(["OpenAiLogo", "AnthropicLogo"]);
  expect(agentCell.textContent).toContain("+1");
  const inventory = dialog().querySelector('section[aria-labelledby]')!;
  expect([...inventory.querySelectorAll("li")].map((item) => item.textContent))
    .toEqual(["CodexcodexACP", "Claude Teamclaude-codeACP", "Build agentcustom-buildother"]);
  expect(inventory.querySelector("time")?.dateTime).toMatch(/^\d{4}-\d{2}-\d{2}T/);

  await closeDetails();
  await details("Build box");
  expect(dialog().textContent).toContain("Claude Team");
  expect(agentChecks()).toHaveLength(1);
  await click(buttonIn(dialog(), "Check agents"));
  expect(agentChecks()).toHaveLength(2);
  expect(dialog().querySelector('[role="alert"]')?.textContent).toContain("Daemon unavailable");
  expect(dialog().textContent).toContain("Claude Team");
  expect(agentCell.textContent).toContain("+1");
});

it("distinguishes a checked empty catalog from an unknown one", async () => {
  mocks.role = "operator";
  const fallback = mocks.api.getMockImplementation()!;
  mocks.api.mockImplementation(async (method: string, path: string) => {
    if (path.endsWith("/environments/External%20box/agents")) return { agents: [] };
    return fallback(method, path);
  });
  await show();
  const cells = container.querySelectorAll('table[aria-label="Environments"] tbody tr td:nth-child(3)');
  expect([...cells].map((cell) => cell.textContent)).toEqual(["Unknown", "Unknown", "Unknown"]);
  await details("External box");
  await click(buttonIn(dialog(), "Check agents"));
  expect([...cells].map((cell) => cell.textContent)).toEqual(["Unknown", "None", "Unknown"]);
  expect(dialog().textContent).toContain("This environment advertises no agents.");
});

it("opens details from the row and dismisses them with Escape", async () => {
  await show();
  const cell = container.querySelector("tbody td")!;
  await act(async () => (cell as HTMLElement).click());
  await settle();
  expect(dialog().textContent).toContain("Build box");
  await act(async () => dialog().dispatchEvent(new KeyboardEvent("keydown", { key: "Escape", bubbles: true })));
  await settle();
  expect(dialog()).toBeNull();
});

it.each(["viewer", "operator"])("preserves source-specific controls for %s", async (role) => {
  mocks.role = role;
  const operator = role === "operator";
  await show();
  await details("Build box");
  expect(buttonLabels().includes("Close environment")).toBe(operator);
  expect(buttonLabels().includes("Rename…")).toBe(operator);
  // Power buttons offer the template's states other than the observed one.
  expect(buttonLabels().includes("Resume")).toBe(operator);
  expect(buttonLabels()).not.toContain("Pause");
  expect(buttonLabels()).not.toContain("Suspend");
  expect(buttonLabels().includes("Publish application…")).toBe(operator);
  expect(container.textContent?.includes("Enrollment")).toBe(operator);
  await closeDetails();
  for (const name of ["Runner", "External box"]) {
    await details(name);
    expect(buttonLabels().includes("Close environment")).toBe(operator);
    expect(buttonLabels().includes("Rename…")).toBe(operator);
    expect(buttonLabels()).not.toContain("Resume");
    expect(buttonLabels()).not.toContain("Publish application…");
    expect(dialog().textContent).not.toContain("Application");
    await closeDetails();
  }
});

it("hides publishing while the universe's Applications feature is off", async () => {
  mocks.role = "operator";
  mocks.applications = false;
  await show();
  await details("Build box");
  expect(buttonLabels()).not.toContain("Publish application…");
  expect(dialog().textContent).not.toContain("Application");
  expect(mocks.api.mock.calls.some(([, path]) => String(path).endsWith("/applications"))).toBe(false);
  // The rest of an Operator's controls stay.
  expect(buttonLabels()).toContain("Rename…");
});

it("keeps open details current as the environment changes", async () => {
  await show();
  await details("Build box");
  expect(dialog().textContent).toContain("Paused");
  await act(async () => client.setQueryData(["environments", "universe", "pages", false], {
    pages: [{
      environments: rows.map((row) => row.environmentId === provisioned.environmentId ? { ...row, status: "ready" } : row),
      nextAfter: null,
    }],
    pageParams: [null],
  }));
  await settle();
  expect(dialog().textContent).toContain("Ready");
  expect(dialog().textContent).not.toContain("Paused");
});

it("shows the lifecycle message in the inventory and the details", async () => {
  rows = [{ ...provisioned, state: "failed", status: "failed", stateMessage: "Image dev is missing" }];
  await show();
  const table = container.querySelector('table[aria-label="Environments"]')!;
  expect(table.textContent).toContain("Failed");
  expect(table.textContent).toContain("Image dev is missing");
  await details("Build box");
  expect(dialog().textContent).toContain("Failure");
  expect(dialog().textContent).toContain("Image dev is missing");
});

it("opens rename as a nested dialog and returns to environment details", async () => {
  mocks.role = "operator";
  await show();
  await details("Build box");
  const renameButton = [...dialog().querySelectorAll("button")].find((button) => button.textContent === "Rename…")!;
  await act(async () => renameButton.click());
  await settle();
  const rename = [...document.body.querySelectorAll<HTMLElement>('[role="dialog"]')].find((element) =>
    document.getElementById(element.getAttribute("aria-labelledby")!)?.textContent === "Rename Build box",
  )!;
  expect(rename).toBeTruthy();
  const cancel = [...rename.querySelectorAll("button")].find((button) => button.textContent === "Cancel")!;
  await act(async () => cancel.click());
  await settle();
  expect(document.body.querySelectorAll('[role="dialog"]')).toHaveLength(1);
  expect(dialog().textContent).toContain("Build box");
});

it("hides closed environments until asked and then shows why they closed", async () => {
  rows = [{ ...registered, state: "closed", status: "closed", closeReason: "keyRevoked", closedAtMs: 1 }];
  await show();
  expect(container.textContent).toContain("No open environments");
  expect(container.querySelector("table")).toBeNull();
  await act(async () => container.querySelector<HTMLButtonElement>('[role="switch"]')!.click());
  await settle();
  expect(listReads()).toContain("/api/ui/universes/universe/environments?includeClosed=true");
  const table = container.querySelector("table")!;
  expect(table.textContent).toContain("Runner");
  expect(table.textContent).toContain("Closed when its registration key was revoked");
  await details("Runner");
  expect(dialog().textContent).toContain("Close reason");
});

it("loads further pages on demand", async () => {
  const implementation = mocks.api.getMockImplementation()!;
  mocks.api.mockImplementation(async (method, path) => {
    if (!isEnvironmentList(path)) return implementation(method, path);
    return path.includes("after=page-2")
      ? { environments: [external], nextAfter: null }
      : { environments: [provisioned], nextAfter: "page-2" };
  });
  await show();
  expect(container.querySelectorAll("tbody tr")).toHaveLength(1);
  const more = [...container.querySelectorAll("button")].find((button) => button.textContent === "Load more")!;
  await act(async () => more.click());
  await settle();
  expect(container.querySelectorAll("tbody tr")).toHaveLength(2);
  expect([...container.querySelectorAll("button")].some((button) => button.textContent === "Load more")).toBe(false);
});

it("shows empty inventory independently of provider metadata failures", async () => {
  rows = [];
  const implementation = mocks.api.getMockImplementation()!;
  mocks.api.mockImplementation(async (method, path) => {
    if (path.endsWith("/environment-providers")) throw new Error("Provider offline");
    return implementation(method, path);
  });
  await show();
  expect(container.textContent).toContain("No open environments");
  expect(container.textContent).toContain("Environment providers unavailable");
});

it("retains usable inventory when enrollment metadata fails", async () => {
  mocks.role = "operator";
  const implementation = mocks.api.getMockImplementation()!;
  mocks.api.mockImplementation(async (method, path) => {
    if (path.endsWith("/environment-registration-keys")) throw new Error("Keys unavailable");
    return implementation(method, path);
  });
  await show();
  expect(container.querySelector("table")?.textContent).toContain("Runner");
  expect(container.querySelector("table")?.textContent).toContain("key-id");
  expect(container.textContent).toContain("Registration keys unavailable");
});

it("shows loading and inventory failure without a false empty state", async () => {
  const implementation = mocks.api.getMockImplementation()!;
  let reject!: (error: Error) => void;
  mocks.api.mockImplementation((method, path) => isEnvironmentList(path)
    ? new Promise((_, fail) => { reject = fail; }) : implementation(method, path));
  await show({ pending: true });
  expect(container.textContent).toContain("Loading…");
  expect(container.textContent).not.toContain("No open environments");
  await act(async () => reject(new Error("Inventory unavailable")));
  await settle();
  expect(container.textContent).toContain("Environments unavailable");
  expect(container.textContent).not.toContain("No open environments");
});

it("polls only while Lightspeed drives a lifecycle transition", async () => {
  await show();
  const before = listReads().length;
  await act(async () => { await vi.advanceTimersByTimeAsync(10_000); });
  expect(listReads().length).toBe(before);
  rows = [{ ...provisioned, state: "provisioning", status: "provisioning" }];
  await act(async () => { await client.invalidateQueries({ queryKey: ["environments", "universe"] }); });
  await settle();
  const polling = listReads().length;
  await act(async () => { await vi.advanceTimersByTimeAsync(10_000); });
  expect(listReads().length).toBeGreaterThan(polling);
});

it("shows a declared environment as waiting until its daemon registers", async () => {
  mocks.role = "operator";
  rows = [declared];
  await show();
  const table = container.querySelector('table[aria-label="Environments"]')!;
  expect(table.textContent).toContain("Disconnected");
  expect(table.textContent).toContain("Waiting for its daemon to register as build-01");
  expect(table.textContent).not.toContain("Last seen");
  await details("Declared box");
  expect(dialog().textContent).toContain("Registration name");
  expect(dialog().textContent).toContain("build-01");
  expect(dialog().textContent).toContain("None bound");
  expect(dialog().textContent).not.toContain("undefined");
  expect(dialog().textContent).not.toContain("Last seen");
  expect(buttonLabels()).toContain("Rename…");
  expect(buttonLabels()).not.toContain("Release daemon");
});

it("releases the daemon of a declared environment after confirmation", async () => {
  mocks.role = "operator";
  rows = [declaredWithDaemon, registered];
  await show();
  await details("Runner");
  expect(buttonLabels()).not.toContain("Release daemon");
  await closeDetails();
  await details("Declared box");
  expect(dialog().textContent).toContain("daemon-1");
  await click(buttonIn(dialog(), "Release daemon"));
  expect(writes()).toEqual([]);
  const confirm = dialogTitled("Release the daemon of Declared box?");
  expect(confirm.textContent).toContain("disconnected");
  rows = [declared, registered];
  await click(buttonIn(confirm, "Release daemon"));
  expect(writes()).toEqual([["POST", "/api/ui/universes/universe/environments/Declared%20box/release"]]);
  expect(dialogTitled("Release the daemon of Declared box?")).toBeUndefined();
  expect(dialog().textContent).toContain("None bound");
  expect(buttonLabels()).not.toContain("Release daemon");
});

it("does not offer releasing a daemon to a viewer", async () => {
  rows = [declaredWithDaemon];
  await show();
  await details("Declared box");
  expect(dialog().textContent).toContain("daemon-1");
  expect(buttonLabels()).not.toContain("Release daemon");
});

it("keeps a key's declared-only policy when another field is edited", async () => {
  keys = [registrationKey, { ...registrationKey, registrationKeyId: "open-key", displayName: "Open pool", declaredOnly: undefined }];
  await showRegistrationKeys();
  const keyRow = (name: string) => [...container.querySelectorAll<HTMLElement>("div.rounded-xl")]
    .find((row) => row.querySelector("p")?.textContent === name)!;
  expect(keyRow("Build machines").textContent).toContain("declared environments only");
  expect(keyRow("Open pool").textContent).not.toContain("declared environments only");
  await click(buttonIn(keyRow("Build machines"), "Edit"));
  const declaredOnly = () => dialogTitled("Edit “Build machines”").querySelector<HTMLElement>('[role="switch"]')!;
  expect(declaredOnly().getAttribute("aria-checked")).toBe("true");
  expect(dialogTitled("Edit “Build machines”").textContent).toContain("Only admit declared environments");
  await type("registration-key-name", "Build fleet");
  await click(buttonIn(dialogTitled("Edit “Build machines”"), "Save"));
  expect(writes()).toEqual([["PUT", "/api/ui/universes/universe/environment-registration-keys/key-id", {
    displayName: "Build fleet", offlineCloseAfterMs: 600_000, declaredOnly: true,
  }]]);

  mocks.api.mockClear();
  await click(buttonIn(keyRow("Build machines"), "Edit"));
  await click(declaredOnly());
  expect(declaredOnly().getAttribute("aria-checked")).toBe("false");
  await click(buttonIn(dialogTitled("Edit “Build machines”"), "Save"));
  expect(writes()).toEqual([["PUT", "/api/ui/universes/universe/environment-registration-keys/key-id", {
    displayName: "Build machines", offlineCloseAfterMs: 600_000,
  }]]);
});

it.each([[true, true], [false, false]])("offers minting and rotating keys only when the caller may mint (%s)", async (canMint, offered) => {
  mocks.canMintRegistrationKeys = canMint;
  keys = [registrationKey];
  await showRegistrationKeys();
  const keyRow = [...container.querySelectorAll<HTMLElement>("div.rounded-xl")].find((row) => row.querySelector("p")?.textContent === "Build machines")!;
  expect(buttonIn(container, "Registration key") !== undefined).toBe(offered);
  expect(buttonIn(keyRow, "Rotate") !== undefined).toBe(offered);
  // Operators keep managing the keys either way.
  expect(buttonIn(keyRow, "Edit")).toBeDefined();
  expect(buttonIn(keyRow, "Revoke")).toBeDefined();
  expect(container.textContent?.includes("only admins create and rotate them")).toBe(!offered);
});

it("mints a registration key under a chosen id, and reopens the id field when that id is taken", async () => {
  mocks.role = "operator";
  await show();
  await click(buttonIn(container, "Registration key"));
  const mint = () => dialogTitled("Mint a registration key");
  const toggle = () => mint().querySelector<HTMLButtonElement>('[aria-label="Change key ID"]')!;
  expect(mint().textContent).toContain("Generated key ID");
  expect(document.getElementById("registration-key-id")).toBeNull();
  await type("registration-key-name", "CI runners");
  await click(toggle());
  await type("registration-key-id", " ci ");
  await click(toggle());
  expect(document.getElementById("registration-key-id")).toBeNull();
  expect(mint().textContent).toContain("Key ID ci");

  const taken = 'key ID "ci" belongs to a revoked key and cannot be reused; leave it blank to generate a new ID or choose another';
  mocks.api.mockRejectedValueOnce(new ApiError(409, { error: taken }));
  await click(buttonIn(mint(), "Mint key"));
  expect(writes()).toEqual([["POST", "/api/ui/universes/universe/environment-registration-keys", {
    identityMode: "persistent", displayName: "CI runners", registrationKeyId: "ci",
  }]]);
  expect(mint().textContent).toContain(taken);
  expect(document.getElementById("registration-key-id")?.getAttribute("aria-invalid")).toBe("true");

  // Editing the id clears the refusal; blank goes back to a generated id.
  await type("registration-key-id", "");
  expect(mint().textContent).not.toContain(taken);
  mocks.api.mockResolvedValueOnce({ registrationKey: { ...registrationKey, displayName: "CI runners" }, secret: "lsrk_secret" });
  await click(buttonIn(mint(), "Mint key"));
  expect(writes().at(-1)).toEqual(["POST", "/api/ui/universes/universe/environment-registration-keys", {
    identityMode: "persistent", displayName: "CI runners",
  }]);
  expect((document.getElementById("registration-key-secret") as HTMLInputElement).value).toBe("lsrk_secret");
});

it("keeps the registration key available for manual copying after clipboard failure", async () => {
  mocks.role = "operator";
  await show();
  await click(buttonIn(container, "Registration key"));
  await type("registration-key-name", "CI runners");
  mocks.api.mockResolvedValueOnce({ registrationKey, secret: "lsrk_secret" });
  await click(buttonIn(dialogTitled("Mint a registration key"), "Mint key"));

  const writeText = vi.fn().mockRejectedValueOnce(new Error("denied")).mockResolvedValue(undefined);
  vi.stubGlobal("navigator", { clipboard: { writeText } });
  const key = dialogTitled("Copy the registration key");
  await click(buttonIn(key, "Copy"));
  expect(key.querySelector('[role="alert"]')?.textContent).toContain("copy it manually");
  expect(key.querySelector<HTMLInputElement>("#registration-key-secret")?.value).toBe("lsrk_secret");
  await click(buttonIn(key, "Copy"));
  expect(writeText).toHaveBeenCalledWith("lsrk_secret");
  expect(buttonIn(key, "Copied")).toBeDefined();
  expect(key.querySelector('[role="alert"]')).toBeNull();
});

it("keeps fractional disconnect times and rejects fractional environment counts", async () => {
  keys = [registrationKey];
  await showRegistrationKeys();
  await click(buttonIn(container, "Edit"));
  const save = () => buttonIn(dialogTitled("Edit “Build machines”"), "Save");
  await type("registration-key-offline", "1.25");
  await type("registration-key-max", "1.25");
  expect(save().disabled).toBe(true);
  await type("registration-key-max", "");
  await click(save());
  expect(writes()).toEqual([["PUT", "/api/ui/universes/universe/environment-registration-keys/key-id", {
    displayName: "Build machines", offlineCloseAfterMs: 75_000, declaredOnly: true,
  }]]);
});

it("offers the declared-only policy for persistent keys only", async () => {
  keys = [{ ...registrationKey, identityMode: "ephemeral", declaredOnly: undefined, offlineCloseAfterMs: null }];
  await showRegistrationKeys();
  expect(buttonIn(container, "Declare environment")).toBeUndefined();
  await click(buttonIn(container, "Edit"));
  expect(document.getElementById("registration-key-grace")).not.toBeNull();
  expect(dialogTitled("Edit “Build machines”").querySelector('[role="switch"]')).toBeNull();
});

it("declares an environment under a persistent key", async () => {
  keys = [registrationKey];
  await showRegistrationKeys();
  await click(buttonIn(container, "Declare environment"));
  const declare = dialogTitled("Declare an environment under “Build machines”");
  expect(buttonIn(declare, "Declare").disabled).toBe(true);
  await type("declared-environment-id", "build-box-02");
  await type("declared-environment-name", " build-02 ");
  expect(buttonIn(declare, "Declare").disabled).toBe(false);
  await click(buttonIn(declare, "Declare"));
  expect(writes()).toEqual([["POST", "/api/ui/universes/universe/environments/registered", {
    environmentId: "build-box-02", registrationKeyId: "key-id", name: "build-02",
  }]]);
  expect(dialogTitled("Declare an environment under “Build machines”")).toBeUndefined();
  expect(listReads().length).toBeGreaterThan(1);
});

it("lists the providers this universe may use", async () => {
  const implementation = mocks.api.getMockImplementation()!;
  mocks.api.mockImplementation(async (method, path) => path.endsWith("/environment-providers")
    ? [
      { providerId: "incus-eu", displayName: "Incus EU" },
      { providerId: "gpu" },
    ]
    : implementation(method, path));
  await show();
  await settle();
  expect(container.textContent).toContain("2 available");
  const trigger = [...container.querySelectorAll<HTMLButtonElement>("button")].find((button) => button.textContent?.startsWith("Providers"))!;
  await act(async () => trigger.click());
  const table = container.querySelector('table[aria-label="Providers"]')!;
  expect(table.textContent).toContain("Incus EU");
  expect(table.textContent).not.toContain("All universes");
});
