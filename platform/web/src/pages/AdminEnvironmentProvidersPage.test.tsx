// @vitest-environment jsdom
import { act, type ReactNode } from "react";
import { createRoot, type Root } from "react-dom/client";
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { afterEach, beforeEach, expect, it, vi } from "vitest";
import { AdminEnvironmentProvidersPage } from "./AdminEnvironmentProvidersPage";
import { waitForUi } from "@/test/wait-for-ui";

const mocks = vi.hoisted(() => ({ api: vi.fn() }));
vi.mock("@/api", async (original) => ({ ...await original<typeof import("@/api")>(), api: mocks.api }));
// JSDOM has no popup layout; a native select stands in for the distribution fields.
vi.mock("@/components/ui/select", async () => {
  const React = await import("react");
  function SelectTrigger(_props: { children?: ReactNode }) {
    return null;
  }
  function Select({ value, onValueChange, children }: { value: string; onValueChange: (value: string) => void; children: ReactNode }) {
    const options: { value: string; label: ReactNode }[] = [];
    const visit = (nodes: ReactNode) => React.Children.forEach(nodes, (child) => {
      if (!React.isValidElement(child) || child.type === SelectTrigger) return;
      const props = child.props as { value?: string; children?: ReactNode };
      if (props.value !== undefined) options.push({ value: props.value, label: props.children });
      else if (props.children) visit(props.children);
    });
    visit(children);
    return <select value={value} onChange={(event) => onValueChange(event.target.value)}>
      {options.map((option) => <option key={option.value} value={option.value}>{option.label}</option>)}
    </select>;
  }
  const Part = () => null;
  return { Select, SelectTrigger, SelectContent: ({ children }: { children?: ReactNode }) => <>{children}</>, SelectItem: Part, SelectValue: Part };
});

const provider = (providerId: string, overrides: Record<string, unknown> = {}) => ({
  providerId, controllerEndpoint: `wss://${providerId}.internal/control`, hasCredential: false,
  effectiveDataRouteBase: `wss://${providerId}.internal/routes`, ...overrides,
});
let providers: unknown[];
const rulesPath = "/api/v1/platform/environment-providers/incus-a/rules";
const distribution = {
  rules: [{ providerId: "incus-a", scope: "deployment", mode: "required", organizationId: null, organizationHandle: null }],
  universes: [
    { universeId: "a", handle: "alpha", providerIds: ["incus-a"], sync: { status: "pending", error: null } },
    { universeId: "b", handle: "beta", providerIds: [], sync: { status: "failed", error: "engine timeout" } },
  ],
};
let root: Root;
let container: HTMLDivElement;
let client: QueryClient;
beforeEach(() => {
  vi.stubGlobal("IS_REACT_ACT_ENVIRONMENT", true);
  vi.stubGlobal("PointerEvent", MouseEvent);
  providers = [
    provider("incus-b", { displayName: "Incus B", hasCredential: true, dataRouteBase: "wss://routes.internal", effectiveDataRouteBase: "wss://routes.internal" }),
    provider("incus-a"),
  ];
  mocks.api.mockReset().mockImplementation(async (method: string, path: string) => {
    if (method === "GET" && path === "/api/ui/admin/environment-providers") return providers;
    if (path === "/api/v1/platform/environment-provider-rules") return distribution;
    if (path === "/api/v1/platform/organizations") return { organizations: [{ id: "org-1", name: "Acme", personal: false }] };
    if (path === rulesPath) return { changes: [] };
    if (method !== "GET") return {};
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
  vi.unstubAllGlobals();
});

async function show() {
  await act(async () => root.render(<QueryClientProvider client={client}><AdminEnvironmentProvidersPage /></QueryClientProvider>));
  await waitForUi(() => expect(container.querySelectorAll("section").length).toBe(providers.length));
}
const sections = () => [...container.querySelectorAll<HTMLElement>("section")];
const section = (providerId: string) => sections().find((node) => node.textContent?.includes(providerId))!;
const buttonIn = (scope: ParentNode, label: string) => [...scope.querySelectorAll<HTMLButtonElement>("button")].find((node) => node.textContent?.trim() === label);
const dialog = () => document.querySelector<HTMLElement>('[role="dialog"]');
const alertDialog = () => document.querySelector<HTMLElement>('[role="alertdialog"]');
const writes = () => mocks.api.mock.calls.filter(([method]) => method !== "GET");
async function type(selector: string, value: string) {
  const node = document.querySelector<HTMLInputElement>(selector)!;
  await act(async () => {
    Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, "value")!.set!.call(node, value);
    node.dispatchEvent(new Event("input", { bubbles: true }));
  });
}
const submit = () => act(async () => dialog()!.querySelector("form")!.requestSubmit());

it("lists providers by id with their routes, credential, distribution, usage and sync status", async () => {
  await show();
  expect(sections().map((node) => node.querySelector("h2")?.textContent)).toEqual(["incus-a", "Incus B"]);
  expect(section("incus-a").textContent).toContain("no credential");
  expect(section("incus-a").textContent).toContain("Data routes wss://incus-a.internal/routes (derived)");
  expect(section("incus-b").textContent).toContain("credential");
  expect(section("incus-b").textContent).not.toContain("(derived)");
  expect(section("incus-a").textContent).toContain("Required");
  expect(section("incus-a").textContent).toContain("1 universe · alpha");
  expect(section("incus-b").textContent).toContain("No universes attached");
  expect(container.textContent).toContain("Sync pending");
  expect(container.textContent).toContain("Sync failed. engine timeout");
  expect(container.textContent).not.toContain("Bind universe");
});

it("says when no provider is registered", async () => {
  providers = [];
  await act(async () => root.render(<QueryClientProvider client={client}><AdminEnvironmentProvidersPage /></QueryClientProvider>));
  await waitForUi(() => expect(container.textContent).toContain("No environment providers are registered."));
});

it.each([
  { name: "a missing id", fields: { "#provider-endpoint": "wss://x/control" }, error: "a provider id is required" },
  { name: "a missing endpoint", fields: { "#provider-id": "incus-c" }, error: "a controller endpoint is required" },
  { name: "an http endpoint", fields: { "#provider-id": "incus-c", "#provider-endpoint": "https://x/control" }, error: "must be a ws://, wss:// or unix:// URL" },
  { name: "an http data route", fields: { "#provider-id": "incus-c", "#provider-endpoint": "wss://x/control", "#provider-data-route-base": "http://x/routes" }, error: "the data route base must be a ws:// or wss:// URL" },
  { name: "a unix controller without data routes", fields: { "#provider-id": "incus-c", "#provider-endpoint": "unix:///run/incus.sock" }, error: "a unix:// controller needs a data route base" },
])("refuses to register a provider with $name", async ({ fields, error }) => {
  await show();
  await act(async () => buttonIn(container, "Register provider")!.click());
  await waitForUi(() => expect(dialog()?.textContent).toContain("Register environment provider"));
  for (const [selector, value] of Object.entries(fields)) await type(selector, value);
  await submit();
  expect(dialog()!.textContent).toContain(error);
  expect(writes()).toHaveLength(0);
});

it("registers a provider with only the fields that were filled in", async () => {
  await show();
  await act(async () => buttonIn(container, "Register provider")!.click());
  await waitForUi(() => expect(dialog()).not.toBeNull());
  await type("#provider-id", " incus-c ");
  await type("#provider-endpoint", " wss://incus-c.internal:19090/control ");
  expect(document.querySelector<HTMLInputElement>("#provider-data-route-base")!.placeholder).toBe("wss://incus-c.internal:19090/routes");
  await type("#provider-credential", "secret");
  await submit();
  await waitForUi(() => expect(dialog()).toBeNull());
  expect(mocks.api).toHaveBeenCalledWith("PUT", "/api/ui/admin/environment-providers/incus-c", {
    controllerEndpoint: "wss://incus-c.internal:19090/control",
    credential: "secret",
  });
});

it("edits a provider under its fixed id and can drop the stored credential", async () => {
  await show();
  await act(async () => buttonIn(section("incus-b"), "Edit")!.click());
  await waitForUi(() => expect(dialog()?.textContent).toContain("Edit Incus B"));
  expect(document.querySelector<HTMLInputElement>("#provider-id")!.disabled).toBe(true);
  const credential = document.querySelector<HTMLInputElement>("#provider-credential")!;
  expect(credential.placeholder).toBe("Unchanged");
  const clear = [...dialog()!.querySelectorAll<HTMLInputElement>('input[type="checkbox"]')].find((node) => node.closest("label")?.textContent?.includes("Remove the stored credential"))!;
  await act(async () => clear.click());
  expect(credential.disabled).toBe(true);
  await act(async () => buttonIn(dialog()!, "Save")!.click());
  await waitForUi(() => expect(dialog()).toBeNull());
  expect(mocks.api).toHaveBeenCalledWith("PUT", "/api/ui/admin/environment-providers/incus-b", {
    displayName: "Incus B",
    controllerEndpoint: "wss://incus-b.internal/control",
    dataRouteBase: "wss://routes.internal",
    clearCredential: true,
  });
});

async function select(index: number, value: string) {
  const node = section("incus-a").querySelectorAll("select")[index]!;
  await act(async () => {
    node.value = value;
    node.dispatchEvent(new Event("change", { bubbles: true }));
  });
}

it.each(["personalOrganizations", "organization"])("adds a %s rule without losing the deployment rule", async (scope) => {
  await show();
  await select(0, scope);
  const add = buttonIn(section("incus-a"), "Add rule")!;
  if (scope === "organization") {
    expect(add.disabled).toBe(true);
    await select(1, "org-1");
  }
  await act(async () => add.click());
  const rules = [{ scope: "deployment", mode: "required" },
    { scope, mode: "offered", ...(scope === "organization" ? { organization: "org-1" } : {}) }];
  await waitForUi(() => expect(writes()).toEqual([
    ["PUT", rulesPath, { rules, dryRun: true }],
    ["PUT", rulesPath, { rules, dryRun: false }],
  ]));
});

it("warns before revocation even when the environment inventory is unavailable", async () => {
  const original = mocks.api.getMockImplementation()!;
  mocks.api.mockImplementation((method, path) => path === rulesPath ? { changes: [
    { universeId: "a", handle: "alpha", before: ["incus-a"], after: [], affectedEnvironments: null },
  ] } : original(method, path));
  await show();
  await act(async () => section("incus-a").querySelector<HTMLButtonElement>('[aria-label="Remove the rule for All universes"]')!.click());
  await waitForUi(() => expect(alertDialog()?.textContent).toContain("Usage unknown"));
  expect(writes()).toEqual([["PUT", rulesPath, { rules: [], dryRun: true }]]);
  await act(async () => buttonIn(alertDialog()!, "Remove access")!.click());
  await waitForUi(() => expect(writes()[1]).toEqual(["PUT", rulesPath, { rules: [], dryRun: false }]));
});

it("does not commit when the preview fails", async () => {
  const original = mocks.api.getMockImplementation()!;
  mocks.api.mockImplementation((method, path) => {
    if (path === rulesPath) throw new Error("Cannot preview changes");
    return original(method, path);
  });
  await show();
  await act(async () => buttonIn(section("incus-a"), "Update rule")!.click());
  await waitForUi(() => expect(container.textContent).toContain("Cannot preview changes"));
  expect(writes()).toEqual([["PUT", rulesPath, { rules: [{ scope: "deployment", mode: "offered" }], dryRun: true }]]);
});

it("deletes a provider after confirmation and shows why the engine refused", async () => {
  mocks.api.mockImplementation(async (method: string, path: string) => {
    if (method === "DELETE") throw new Error("provider still has bindings");
    return path.endsWith("/environment-providers") ? providers : distribution;
  });
  await show();
  await act(async () => buttonIn(section("incus-a"), "Delete")!.click());
  await waitForUi(() => expect(alertDialog()?.textContent).toContain("Delete provider incus-a?"));
  await act(async () => buttonIn(alertDialog()!, "Delete provider")!.click());
  await waitForUi(() => expect(alertDialog()?.textContent).toContain("provider still has bindings"));
  expect(mocks.api).toHaveBeenCalledWith("DELETE", "/api/ui/admin/environment-providers/incus-a");
});
