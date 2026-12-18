// @vitest-environment jsdom
import { act, type ReactNode } from "react";
import { createRoot, type Root } from "react-dom/client";
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { MemoryRouter } from "react-router-dom";
import { afterEach, beforeEach, expect, it, vi } from "vitest";
const { organizationActions, universeActions } = await vi.hoisted(() => import("@lightspeed-ai/platform-shared"));
import { PermissionIdentityProvider } from "@/lib/permissions";
import { McpServersPage, mcpConnectionSummary } from "./McpServersPage";
import { settleQueries } from "@/test/settle-queries";

const mocks = vi.hoisted(() => ({ api: vi.fn(), role: "operator" }));
vi.mock("@/api", async (original) => ({ ...await original<typeof import("@/api")>(), api: mocks.api }));
vi.mock("@/lib/universes", () => ({ useActiveUniverse: () => ({ universe: { id: "universe", lightspeedUniverseId: "universe", role: mocks.role, actions: [...universeActions([mocks.role as never])], handle: "test", name: "Test" }, handle: "test", isLoading: false }) }));
// Every select becomes a native control named by its trigger; jsdom cannot lay out the popup.
vi.mock("@/components/ui/select", async () => {
  const React = await import("react");
  function SelectTrigger(_props: { "aria-label"?: string; children?: ReactNode }) {
    return null;
  }
  function Select({ value, onValueChange, children }: { value: string; onValueChange: (value: string) => void; children: ReactNode }) {
    const options: { value: string; label: ReactNode }[] = [];
    let label: string | undefined;
    const visit = (nodes: ReactNode) =>
      React.Children.forEach(nodes, (child) => {
        if (!React.isValidElement(child)) return;
        const props = child.props as { value?: string; children?: ReactNode; "aria-label"?: string };
        if (child.type === SelectTrigger) label = props["aria-label"];
        else if (props.value !== undefined) options.push({ value: props.value, label: props.children });
        else if (props.children) visit(props.children);
      });
    visit(children);
    return (
      <select aria-label={label} value={value} onChange={(event) => onValueChange(event.target.value)}>
        {options.map((option) => <option key={option.value} value={option.value}>{option.label}</option>)}
      </select>
    );
  }
  const Part = () => null;
  return { Select, SelectTrigger, SelectContent: ({ children }: { children?: ReactNode }) => <>{children}</>, SelectItem: Part, SelectValue: Part };
});
const saved = {
  serverId: "tools", displayName: "Research tools", serverUrl: "https://example.test/mcp", defaultServerLabel: "tools",
  execution: "runtime", exposure: "search", approval: "never", allowPrivateNetwork: false, revision: 4,
  authPolicy: { type: "none" }, status: "disabled", allowedTools: null, createdAtMs: 1, updatedAtMs: 2,
};
let servers: typeof saved[];
let root: Root;
let container: HTMLDivElement;
let client: QueryClient;
beforeEach(() => {
  vi.useFakeTimers();
  servers = [saved];
  mocks.role = "operator";
  vi.stubGlobal("IS_REACT_ACT_ENVIRONMENT", true);
  vi.stubGlobal("PointerEvent", MouseEvent);
  mocks.api.mockReset().mockImplementation(async (method: string, path: string, body?: Partial<typeof saved>) => {
    if (method === "GET" && path.endsWith("/mcp-servers")) return servers;
    if (path.endsWith("/credentials")) return [];
    // The universe's own vault and one shared vault, named Team.
    if (path.endsWith("/vaults")) return { vaults: [{ vaultId: "universe", own: true, position: 0, handle: null, displayName: null }, { vaultId: "team", own: false, position: 1, handle: "team", displayName: "Team" }] };
    if (path.endsWith("/discover-auth")) return { oauth: null };
    if (path.endsWith("/tools/discover")) return { status: "success", tools: [] };
    if (method === "POST" && path.endsWith("/mcp-servers")) return { ...saved, serverId: "github" };
    if (method === "PUT") {
      const next = { ...saved, ...body };
      servers = [next];
      return next;
    }
    if (method === "DELETE") { servers = []; return saved; }
    if (path.endsWith("/oauth/start")) return { signInId: "flow", serverRevision: 4, authorizeUrl: "https://example.test/authorize", expiresAtMs: Date.now() + 60_000 };
    if (path.endsWith("/oauth/sign-ins/flow")) return { signInId: "flow", status: "pending" };
    throw new Error(`Unexpected request: ${method} ${path}`);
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
  vi.restoreAllMocks();
  vi.unstubAllGlobals();
});
async function settle() {
  await settleQueries(client);
}
async function show() {
  await act(async () => root.render(
    <QueryClientProvider client={client}><PermissionIdentityProvider userId="user" platformAdmin={false}><MemoryRouter>
      <McpServersPage />
    </MemoryRouter></PermissionIdentityProvider></QueryClientProvider>,
  ));
  await settle();
}
const dialog = () => [...document.body.querySelectorAll<HTMLElement>('[role="dialog"]')].at(-1)!;
const field = (selector: string) => dialog().querySelector(selector);
const button = (text: string) =>
  [...document.body.querySelectorAll<HTMLButtonElement>("button")].find((item) => item.textContent?.trim() === text);
async function click(target: HTMLElement | null | undefined) {
  expect(target).toBeTruthy();
  await act(async () => target!.click());
  await settle();
}
async function type(selector: string, value: string) {
  const input = dialog().querySelector<HTMLInputElement>(selector)!;
  expect(input).not.toBeNull();
  await act(async () => {
    Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, "value")!.set!.call(input, value);
    input.dispatchEvent(new Event("input", { bubbles: true }));
  });
}
async function choose(label: string, value: string) {
  const select = dialog().querySelector<HTMLSelectElement>(`select[aria-label="${label}"]`)!;
  expect(select).not.toBeNull();
  await act(async () => {
    select.value = value;
    select.dispatchEvent(new Event("change", { bubbles: true }));
  });
}
const summary = () =>
  [...dialog().querySelectorAll('[data-slot="settings-disclosure"]')].at(-1)!.querySelector("p")!.textContent;

it("names the server first, then confirms the connection with everything else behind one summary", async () => {
  await show();
  await click(button("Add server"));
  // Step 1: name, URL and description; the id is derived and changed on demand.
  expect(field("#mcp-name")).not.toBeNull();
  expect(field("#mcp-url")).not.toBeNull();
  expect(field("#mcp-description")).not.toBeNull();
  expect(field('select[aria-label="Authentication"]')).toBeNull();
  await type("#mcp-name", "GitHub");
  expect(dialog().textContent).toContain("Profiles reference it as github·Change");
  expect(field("#mcp-id")).toBeNull();
  await click(field('[aria-label="Change server ID"]') as HTMLButtonElement);
  expect((field("#mcp-id") as HTMLInputElement).value).toBe("github");
  await type("#mcp-url", "https://mcp.example.com/mcp");
  await type("#mcp-description", "Issues and pull requests");
  await click(button("Continue"));

  // Step 2: authentication in the open, the rest summarized with its defaults.
  expect(field('select[aria-label="Authentication"]')).not.toBeNull();
  expect(field('select[aria-label="Tool approval"]')).toBeNull();
  expect(summary()).toBe("Lightspeed connects · tools shown up front · no approval·Customize");
  await click(field('[aria-label="Customize connection options"]') as HTMLButtonElement);
  const headings = [...dialog().querySelectorAll('[role="group"][aria-labelledby]')].map(
    (group) => document.getElementById(group.getAttribute("aria-labelledby")!)?.textContent,
  );
  expect(headings).toEqual(["Tools", "Request headers", "Network"]);
  await choose("MCP execution", "runtime");
  await choose("MCP tool exposure", "search");
  await choose("Tool approval", "always");
  expect(summary()).toBe(
    "Lightspeed connects · tools searched on demand · approval: always ask·Hide",
  );
  // Choosing provider execution resets exposure, and the summary follows.
  await choose("MCP execution", "provider");
  expect(summary()).toContain("Model provider connects · approval: always ask");
  await choose("MCP execution", "runtime");
  const submit = dialog().querySelector<HTMLButtonElement>('button[type="submit"]')!;
  expect(submit.textContent).toBe("Add server");
  await click(submit);
  const create = mocks.api.mock.calls.find(([method, path]) => method === "POST" && (path as string).endsWith("/mcp-servers"))?.[2];
  expect(create).toMatchObject({
    serverId: "github",
    displayName: "GitHub",
    description: "Issues and pull requests",
    execution: "runtime",
    exposure: "inject",
    approval: "always",
  });
  expect(create).not.toHaveProperty("access");
});

it("edits on one page with the status switch as the first row", async () => {
  await show();
  await click(container.querySelector<HTMLButtonElement>('[aria-label="Details for Research tools"]'));
  await click(button("Edit server"));
  expect(dialog().querySelector('[aria-label="MCP server creation progress"]')).toBeNull();
  const scroller = dialog().querySelector("form")!.firstElementChild!;
  const first = scroller.firstElementChild!;
  expect(first.textContent).toContain("Research tools");
  expect(first.textContent).toContain("Disabled. It stays configured");
  const enabled = first.querySelector<HTMLElement>('[role="switch"][aria-label="Enabled"]')!;
  expect(enabled).not.toBeNull();
  // Server and connection fields follow on the same page.
  expect(field("#mcp-name")).not.toBeNull();
  expect(field("#mcp-description")).not.toBeNull();
  expect(field("#mcp-id")).toBeNull();
  expect(field('select[aria-label="Authentication"]')).not.toBeNull();
  expect(summary()).toBe("Lightspeed connects · tools searched on demand · no approval·Customize");

  await click(enabled);
  expect(first.textContent).toContain("Enabled. Profiles and sessions can link it.");
  await click(button("Save"));
  const put = mocks.api.mock.calls.find(([method]) => method === "PUT")?.[2];
  expect(put).toMatchObject({ serverId: "tools", revision: 4, status: "active", exposure: "search" });
});

it("reads and writes OAuth policy settings under the runtime's wire names", async () => {
  const authPolicy = {
    type: "requiredOAuth",
    resource: "https://example.test/mcp",
    scopes_default: ["repo"],
    protected_resource_metadata_url: "https://example.test/.well-known/oauth-protected-resource",
    authorization_server: "https://auth.example.test",
  };
  servers = [{ ...saved, authPolicy, status: "needsAuthConfig" }];
  await show();
  await click(container.querySelector<HTMLButtonElement>('[aria-label="Details for Research tools"]'));
  await click(button("Edit server"));
  await click(field('[aria-label="Customize connection options"]') as HTMLButtonElement);
  expect((field("#mcp-oauth-scopes") as HTMLInputElement | null)?.value).toBe("repo");
  expect((field("#mcp-oauth-metadata") as HTMLInputElement | null)?.value).toBe(authPolicy.protected_resource_metadata_url);

  await type("#mcp-oauth-scopes", "repo, read:org");
  await click(button("Save and connect"));
  const put = mocks.api.mock.calls.find(([method]) => method === "PUT")?.[2];
  expect(put.authPolicy).toEqual({ ...authPolicy, scopes_default: ["repo", "read:org"] });
});

it("edits request headers as plain values and credentials and shows only credential names", async () => {
  servers = [{ ...saved, status: "active" }];
  const implementation = mocks.api.getMockImplementation()!;
  mocks.api.mockImplementation(async (method, path, body) => {
    if (path.endsWith("/credentials")) {
      return [
        { credentialId: "cred_upstream", providerId: "static", providerKind: "staticToken", displayName: "Tracker token", status: "active", exposure: "brokered" },
        { credentialId: "cred_oauth", providerId: "crm", providerKind: "mcpOAuth", displayName: "CRM sign-in", status: "active", exposure: "brokered" },
      ];
    }
    return implementation(method, path, body);
  });
  await show();
  await click(container.querySelector<HTMLButtonElement>('[aria-label="Details for Research tools"]'));
  await click(button("Edit server"));
  await click(field('[aria-label="Customize connection options"]') as HTMLButtonElement);

  await click(button("Add header"));
  await type('[aria-label="Header 1 name"]', "X-Upstream-Url");
  await type('[aria-label="Header 1 value"]', "https://tracker.example.com");
  await click(button("Add header"));
  await type('[aria-label="Header 2 name"]', "X-Upstream-Token");
  await choose("Header 2 source", "credential");
  // Only static tokens can be sent as a header.
  const options = [...dialog().querySelectorAll<HTMLOptionElement>('select[aria-label="Header 2 credential"] option')]
    .map((option) => option.textContent);
  expect(options).toEqual(["Choose a credential", "Tracker token (static)"]);

  // An incomplete header is caught before saving.
  await click(button("Save"));
  expect(dialog().textContent).toContain("Choose a credential for the header X-Upstream-Token.");
  expect(mocks.api.mock.calls.some(([method]) => method === "PUT")).toBe(false);

  await choose("Header 2 credential", "cred_upstream");
  expect(summary()).toContain("2 request headers");
  await click(button("Save"));
  const put = mocks.api.mock.calls.find(([method]) => method === "PUT")?.[2];
  expect(put).toMatchObject({
    headers: {
      "X-Upstream-Url": { type: "literal", value: "https://tracker.example.com" },
      "X-Upstream-Token": { type: "credential", credentialId: "cred_upstream" },
    },
  });
  // The saved server authenticates through its header, and the table says so.
  const row = container.querySelector("tbody tr")!;
  expect(row.textContent).toContain("Request headers");
  expect(row.textContent).not.toContain("No authentication");
});

it("steers a header that carries a secret to a credential", async () => {
  servers = [{ ...saved, status: "active" }];
  await show();
  await click(container.querySelector<HTMLButtonElement>('[aria-label="Details for Research tools"]'));
  await click(button("Edit server"));
  await click(field('[aria-label="Customize connection options"]') as HTMLButtonElement);

  await click(button("Add header"));
  await type('[aria-label="Header 1 name"]', "X-Tenant");
  expect(dialog().textContent).not.toContain("This header carries a secret.");
  await type('[aria-label="Header 1 name"]', "X-Api-Key");
  await type('[aria-label="Header 1 value"]', "sk-plain");
  // A plain value would be shown to everyone who can read the server.
  expect(dialog().textContent).toContain("This header carries a secret.");
  await click(button("Save"));
  expect(dialog().textContent).toContain("The header X-Api-Key carries a secret.");
  expect(mocks.api.mock.calls.some(([method]) => method === "PUT")).toBe(false);

  await choose("Header 1 source", "credential");
  expect(dialog().textContent).not.toContain("This header carries a secret.");
});

it("refuses request headers when the model provider connects", async () => {
  servers = [{
    ...saved,
    status: "active",
    headers: { "x-tenant": { type: "literal", value: "acme" } },
  } as typeof saved];
  await show();
  await click(container.querySelector<HTMLButtonElement>('[aria-label="Details for Research tools"]'));
  expect(dialog().textContent).toContain("x-tenant: acme");
  // A plain header is not a credential, so the server still reads as public.
  expect(dialog().textContent).toContain("No authentication");
  await click(button("Edit server"));
  await click(field('[aria-label="Customize connection options"]') as HTMLButtonElement);
  expect((field('[aria-label="Header 1 name"]') as HTMLInputElement).value).toBe("x-tenant");
  await choose("MCP execution", "provider");
  await click(button("Save"));
  expect(dialog().textContent).toContain("Request headers need Lightspeed to connect.");
  expect(mocks.api.mock.calls.some(([method]) => method === "PUT")).toBe(false);
});

it("summarizes OAuth details and private-network access only when they differ", () => {
  expect(mcpConnectionSummary({
    execution: "provider", exposure: "inject", approval: "never", allowPrivateNetwork: true, customOAuthSettings: 2,
  })).toBe("Model provider connects · no approval · private network allowed · 2 custom OAuth settings");
});

it("sorts by display name and gives readers inspectable details without management controls", async () => {
  mocks.role = "viewer";
  servers = [{ ...saved, serverId: "a", displayName: "Zulu" }, { ...saved, serverId: "z", displayName: "Alpha" }];
  await show();
  const table = container.querySelector('table[aria-label="MCP servers"]')!;
  expect([...table.querySelectorAll("thead th")].map((cell) => cell.textContent)).toEqual(["Server", "URL", "Authentication", "Status", "Details"]);
  expect([...table.querySelectorAll("tbody tr")].map((row) => row.querySelector("td [title]")?.getAttribute("title"))).toEqual(["Alpha", "Zulu"]);
  expect(table.querySelectorAll("button")).toHaveLength(2);
  const trigger = table.querySelector<HTMLButtonElement>('[aria-label="Details for Alpha"]')!;
  await click(trigger);
  expect(dialog().textContent).toContain("https://example.test/mcp");
  expect(dialog().textContent).toContain("All advertised tools");
  expect(button("Edit server")).toBeUndefined();
  expect(button("Delete server")).toBeUndefined();
  expect(button("Connect")).toBeUndefined();
  await click(dialog().querySelector<HTMLButtonElement>('[data-slot="dialog-close"]'));
  expect(document.activeElement).toBe(trigger);
  expect(mocks.api.mock.calls.every(([method]) => method === "GET")).toBe(true);
});

it("keeps deletion in details, confirms it, and removes the selected server on success", async () => {
  await show();
  const table = container.querySelector("table")!;
  expect(table.querySelectorAll("button")).toHaveLength(1);
  await click(table.querySelector("button"));
  await click(button("Delete server"));
  expect(mocks.api.mock.calls.some(([method]) => method === "DELETE")).toBe(false);
  const confirmation = document.body.querySelector('[role="alertdialog"]')!;
  expect(confirmation.textContent).toContain("keep working without it");
  await click([...confirmation.querySelectorAll("button")].find((item) => item.textContent === "Delete server"));
  expect(mocks.api.mock.calls.filter(([method]) => method === "DELETE")).toHaveLength(1);
  expect(document.body.querySelector('[role="dialog"]')).toBeNull();
  expect(container.textContent).toContain("No MCP servers yet");
});

it("guards against duplicate deletes and keeps a failed deletion retryable in its confirmation", async () => {
  await show();
  await click(container.querySelector("tbody button"));
  await click(button("Delete server"));
  const confirmation = document.body.querySelector('[role="alertdialog"]')!;
  const submit = confirmation.querySelector<HTMLButtonElement>('[data-slot="alert-dialog-action"]')!;
  const deletes = () => mocks.api.mock.calls.filter(([method]) => method === "DELETE");
  let reject!: (error: Error) => void;
  mocks.api.mockImplementationOnce(() => new Promise((_, no) => { reject = no; }));

  await act(async () => submit.click());
  await settleQueries(client, { pending: true });
  expect(submit.getAttribute("aria-busy")).toBe("true");
  await act(async () => submit.click());
  expect(deletes()).toHaveLength(1);

  await act(async () => reject(new Error("Server is still in use")));
  await settle();
  expect(confirmation.querySelector('[role="alert"]')?.textContent).toBe("Server is still in use");
  expect(dialog().querySelector('[role="alert"]')).toBeNull();
  expect(container.querySelectorAll("tbody tr")).toHaveLength(1);

  await click(submit);
  expect(deletes()).toHaveLength(2);
  expect(document.body.querySelector('[role="alertdialog"]')).toBeNull();
  expect(container.textContent).toContain("No MCP servers yet");
});

it("connects OAuth from details and returns there after dismissing sign-in", async () => {
  servers = [{ ...saved, authPolicy: { type: "requiredOAuth" }, status: "needsAuthConfig" }];
  await show();
  expect(button("Connect")).toBeUndefined();
  expect(container.textContent).toContain("Needs sign-in");
  await click(container.querySelector("tbody button"));
  await click(button("Connect"));
  expect(dialog().textContent).toContain("Connect Research tools with OAuth");
  expect(mocks.api.mock.calls.filter(([, path]) => path.endsWith("/oauth/start"))).toHaveLength(1);
  await click(dialog().querySelector<HTMLButtonElement>('[data-slot="dialog-close"]'));
  expect(document.body.querySelectorAll('[role="dialog"]')).toHaveLength(1);
  expect(dialog().textContent).toContain("Edit server");
});

/// Answers sign-in status reads from `statuses` in turn, repeating the last.
function signInAnswers(statuses: Record<string, unknown>[]) {
  const implementation = mocks.api.getMockImplementation()!;
  mocks.api.mockImplementation(async (method, path, body) => {
    if (path.endsWith("/oauth/sign-ins/flow")) {
      const next = statuses.length > 1 ? statuses.shift()! : statuses[0]!;
      return { signInId: "flow", expiresAtMs: Date.now() + 60_000, createdAtMs: 1, updatedAtMs: 1, ...next };
    }
    return implementation(method, path, body);
  });
}

it("finishes the OAuth dialog when polling sees the sign-in completed, without a completion call", async () => {
  servers = [{ ...saved, authPolicy: { type: "requiredOAuth" }, status: "needsAuthConfig" }];
  signInAnswers([{ status: "pending" }, { status: "completed", credentialId: "fresh" }]);
  const open = vi.fn();
  vi.stubGlobal("open", open);
  await show();
  await click(container.querySelector("tbody button"));
  await click(button("Connect"));
  await click(button("Open the sign-in"));
  expect(open).toHaveBeenCalledWith("https://example.test/authorize", "_blank", "noopener,noreferrer");
  expect(dialog().textContent).toContain("Waiting for you to approve access");
  const serverReads = () => mocks.api.mock.calls.filter(([method, path]) => method === "GET" && path.endsWith("/mcp-servers")).length;
  const credentialReads = () => mocks.api.mock.calls.filter(([, path]) => path.endsWith("/credentials")).length;
  const before = { servers: serverReads(), credentials: credentialReads() };

  await act(async () => { await vi.advanceTimersByTimeAsync(1_500); });
  await settle();

  expect(dialog().textContent).toContain("Connected");
  expect(dialog().textContent).toContain("Research tools is signed in");
  expect(button("Done")).toBeTruthy();
  expect(serverReads()).toBeGreaterThan(before.servers);
  expect(credentialReads()).toBeGreaterThan(before.credentials);
  expect(mocks.api.mock.calls.filter(([method]) => method === "POST").map(([, path]) => path))
    .toEqual(["/api/ui/universes/universe/mcp-servers/tools/oauth/start"]);
});

it("shows a failed OAuth sign-in and starts a new one on retry", async () => {
  servers = [{ ...saved, authPolicy: { type: "requiredOAuth" }, status: "needsAuthConfig" }];
  signInAnswers([{ status: "failed", error: "the server changed during sign-in; connect again" }]);
  await show();
  await click(container.querySelector("tbody button"));
  await click(button("Connect"));
  expect(dialog().textContent).toContain("the server changed during sign-in; connect again");
  expect(dialog().textContent).not.toContain("Connected");
  await click(button("Try again"));
  expect(mocks.api.mock.calls.filter(([, path]) => path.endsWith("/oauth/start"))).toHaveLength(2);
});

it("tells the user an expired OAuth sign-in must start again", async () => {
  servers = [{ ...saved, authPolicy: { type: "requiredOAuth" }, status: "needsAuthConfig" }];
  signInAnswers([{ status: "expired" }]);
  await show();
  await click(container.querySelector("tbody button"));
  await click(button("Connect"));
  expect(dialog().textContent).toContain("This sign-in attempt expired");
  expect(button("Try again")).toBeTruthy();
});

it("reflects refreshed server data and revokes management controls when permissions change", async () => {
  await show();
  await click(container.querySelector("tbody button"));
  await act(async () => client.setQueryData(["mcp-servers", "universe"], [{ ...saved, displayName: "Renamed server", status: "active" }]));
  await settle();
  expect(dialog().textContent).toContain("Renamed server");
  expect(dialog().textContent).toContain("Active");
  mocks.role = "viewer";
  await show();
  expect(dialog().textContent).toContain("Renamed server");
  expect(button("Edit server")).toBeUndefined();
  expect(button("Delete server")).toBeUndefined();
});

const valueless = { credentialId: "tracker", providerId: "static", providerKind: "staticToken", displayName: "Tracker token", status: "active", exposure: "brokered", hasSecret: false };
const withValue = { credentialId: "crm", providerId: "static", providerKind: "staticToken", displayName: "CRM token", status: "active", exposure: "brokered", hasSecret: true };
function credentialsAnswer(credentials: unknown[]) {
  const implementation = mocks.api.getMockImplementation()!;
  mocks.api.mockImplementation(async (method, path, body) =>
    path.endsWith("/credentials") ? credentials : implementation(method, path, body));
}

it("warns on details that a header credential has no value and links operators to Credentials", async () => {
  servers = [{ ...saved, status: "active", headers: { "x-api-key": { type: "credential", credentialId: "tracker" } } } as typeof saved];
  credentialsAnswer([valueless, withValue]);
  await show();
  await click(container.querySelector<HTMLButtonElement>('[aria-label="Details for Research tools"]'));
  const notes = [...dialog().querySelectorAll('[data-slot="info-box"]')];
  expect(notes.map((note) => note.textContent)).toEqual(["Credential Tracker token has no value yet. Set it under Credentials"]);
  expect(notes[0]!.querySelector("a")?.getAttribute("href")).toBe("/u/test/credentials");
});

it("warns readers about a bearer credential without a value but offers them no link", async () => {
  mocks.role = "viewer";
  servers = [{ ...saved, status: "active", authPolicy: { type: "requiredBearer" }, credential: { type: "credential", credentialId: "tracker" } } as typeof saved];
  credentialsAnswer([valueless]);
  await show();
  await click(container.querySelector<HTMLButtonElement>('[aria-label="Details for Research tools"]'));
  const note = dialog().querySelector('[data-slot="info-box"]')!;
  expect(note.textContent).toBe("Credential Tracker token has no value yet.");
  expect(note.querySelector("a")).toBeNull();
});

it("shows no credential warning when every referenced credential has a value", async () => {
  servers = [{ ...saved, status: "active", headers: { "x-api-key": { type: "credential", credentialId: "crm" } } } as typeof saved];
  credentialsAnswer([valueless, withValue]);
  await show();
  await click(container.querySelector<HTMLButtonElement>('[aria-label="Details for Research tools"]'));
  expect(dialog().querySelector('[data-slot="info-box"]')).toBeNull();
});

it("marks credentials without a value in the credential and header pickers", async () => {
  servers = [{ ...saved, status: "active" }];
  credentialsAnswer([valueless, withValue]);
  await show();
  await click(container.querySelector<HTMLButtonElement>('[aria-label="Details for Research tools"]'));
  await click(button("Edit server"));
  await choose("Authentication", "bearer");
  const bearer = [...dialog().querySelectorAll<HTMLOptionElement>('select[aria-label="Credential"] option')].map((option) => option.textContent);
  expect(bearer).toContain("Tracker token (static) (no value yet)");
  expect(bearer).toContain("CRM token (static)");

  await choose("Authentication", "none");
  await click(field('[aria-label="Customize connection options"]') as HTMLButtonElement);
  await click(button("Add header"));
  await choose("Header 1 source", "credential");
  const header = [...dialog().querySelectorAll<HTMLOptionElement>('select[aria-label="Header 1 credential"] option')].map((option) => option.textContent);
  expect(header).toEqual(["Choose a credential", "CRM token (static)", "Tracker token (static) (no value yet)"]);
});

// The universe's own vault and an attached shared vault each hold a credential
// `tracker`; the stored server names the shared one.
const ownTracker = { ...withValue, credentialId: "tracker", displayName: "Own tracker token", vault: "universe" };
const ownCrm = { ...withValue, vault: "universe" };
const sharedServer = {
  ...saved,
  status: "active",
  authPolicy: { type: "requiredBearer" },
  credential: { type: "credential", credentialId: "tracker", vault: "team" },
  headers: { "x-api-key": { type: "credential", credentialId: "tracker", vault: "team" } },
} as typeof saved;

it("keeps the vault of a stored credential and header when an edit leaves their credentials alone", async () => {
  servers = [sharedServer];
  credentialsAnswer([ownTracker, ownCrm]);
  await show();
  await click(container.querySelector<HTMLButtonElement>('[aria-label="Details for Research tools"]'));
  await click(button("Edit server"));
  // The stored credential is not the own vault's credential of the same id.
  const credential = dialog().querySelector<HTMLSelectElement>('select[aria-label="Credential"]')!;
  expect(credential.selectedOptions[0]!.textContent).toBe("tracker (in another vault)");
  await type("#mcp-description", "Only the description changed");
  await click(button("Save"));
  const put = mocks.api.mock.calls.find(([method]) => method === "PUT")?.[2];
  expect(put).toMatchObject({
    description: "Only the description changed",
    credential: { type: "credential", credentialId: "tracker", vault: "team" },
    headers: { "x-api-key": { type: "credential", credentialId: "tracker", vault: "team" } },
  });
});

it("sends the picked credential's vault when an edit changes the credential or a header's credential", async () => {
  servers = [sharedServer];
  credentialsAnswer([ownTracker, ownCrm]);
  await show();
  await click(container.querySelector<HTMLButtonElement>('[aria-label="Details for Research tools"]'));
  await click(button("Edit server"));
  // The same credential id from the own vault is a different credential.
  await choose("Credential", "universe/tracker");
  await click(field('[aria-label="Customize connection options"]') as HTMLButtonElement);
  await choose("Header 1 credential", "universe/crm");
  // A changed vault is a connection change: tools wait for the save.
  expect(dialog().textContent).toContain("Save connection or credential changes before loading its tools.");
  await click(button("Save"));
  const put = mocks.api.mock.calls.find(([method]) => method === "PUT")?.[2];
  expect(put).toMatchObject({
    credential: { type: "credential", credentialId: "tracker", vault: "universe" },
    headers: { "x-api-key": { type: "credential", credentialId: "crm", vault: "universe" } },
  });
});

it("offers a shared vault's credentials, named by their vault, and sends the vault of the one picked", async () => {
  servers = [{ ...saved, status: "active" }];
  const sharedTracker = { ...withValue, credentialId: "tracker", displayName: "Shared tracker token", vault: "team" };
  credentialsAnswer([ownCrm, sharedTracker]);
  await show();
  await click(container.querySelector<HTMLButtonElement>('[aria-label="Details for Research tools"]'));
  await click(button("Edit server"));
  await choose("Authentication", "bearer");
  const options = [...dialog().querySelectorAll<HTMLOptionElement>('select[aria-label="Credential"] option')].map((option) => option.textContent);
  expect(options).toEqual(["Choose a credential", "CRM token (static)", "Shared tracker token (static) · shared from Team"]);
  await choose("Credential", "team/tracker");
  await click(field('[aria-label="Customize connection options"]') as HTMLButtonElement);
  await click(button("Add header"));
  await type('[aria-label="Header 1 name"]', "X-Tracker");
  await choose("Header 1 source", "credential");
  const header = [...dialog().querySelectorAll<HTMLOptionElement>('select[aria-label="Header 1 credential"] option')].map((option) => option.textContent);
  expect(header).toContain("Shared tracker token (static) · shared from Team");
  await choose("Header 1 credential", "team/tracker");
  await click(button("Save"));
  const put = mocks.api.mock.calls.find(([method]) => method === "PUT")?.[2];
  expect(put).toMatchObject({
    credential: { type: "credential", credentialId: "tracker", vault: "team" },
    headers: { "X-Tracker": { type: "credential", credentialId: "tracker", vault: "team" } },
  });
});

it("offers a guided tour for the visible MCP setup fields, scoped to the editor", async () => {
  vi.spyOn(Element.prototype, "getClientRects").mockImplementation(() =>
    [new DOMRect(0, 0, 20, 20)] as unknown as DOMRectList);
  await show();
  await click(button("Add server"));
  const editor = dialog();
  await click(editor.querySelector('[aria-label="Help"]'));
  const items = [...document.querySelectorAll<HTMLElement>('[role="menuitem"]')];
  expect(items.map(item => item.textContent)).toContain("Start guided tour");
  await click(items.find(item => item.textContent === "Page manual"));
  await act(async () => { await vi.advanceTimersByTimeAsync(200); });
  expect(dialog().textContent).toContain("MCP server setup");
  expect([...dialog().querySelectorAll("h3")].map(heading => heading.textContent)).toEqual([
    "Name the server", "Connect to the MCP endpoint",
  ]);
  expect(editor.querySelector("#mcp-name")).not.toBeNull();
  expect(mocks.api.mock.calls.every(([method]) => method === "GET")).toBe(true);
});
