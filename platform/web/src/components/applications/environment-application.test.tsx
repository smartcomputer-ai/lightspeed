// @vitest-environment jsdom
import { act } from "react";
import { createRoot, type Root } from "react-dom/client";
import { MemoryRouter } from "react-router-dom";
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import type { ApplicationList, ApplicationView } from "@lightspeed-ai/platform-shared";
import type { Environment } from "@/api";
import { waitForUi } from "@/test/wait-for-ui";
import { EnvironmentApplication } from "./environment-application";

const mocks = vi.hoisted(() => ({ api: vi.fn() }));
vi.mock("@/api", async (original) => ({ ...await original<typeof import("@/api")>(), api: mocks.api }));

const LIST = "/api/ui/universes/universe/applications";
function environment(state: Environment["state"] = "open", type: "provisioned" | "external" = "provisioned"): Environment {
  return {
    environmentId: "box", displayName: "Box", state, status: "ready", requestId: "box",
    stateChangedAtMs: 1, createdAtMs: 1, updatedAtMs: 1,
    source: type === "provisioned"
      ? { type: "provisioned", providerId: "incus", templateId: "dev" }
      : { type: "external", endpoint: "ws://box.test" },
  } as Environment;
}
const published: ApplicationView = {
  id: "app-box", organizationId: "team", universeId: "u-1", name: "Box dashboard", enabled: true, clientId: null, canManage: true,
  endpoint: { origin: "https://5f1c.apps.example.test", access: "private", target: { kind: "environment", environmentId: "box" } },
};

let list: ApplicationList;
let container: HTMLDivElement;
let root: Root;
let client: QueryClient;
beforeEach(() => {
  vi.stubGlobal("IS_REACT_ACT_ENVIRONMENT", true);
  vi.stubGlobal("PointerEvent", MouseEvent);
  list = { applications: [], services: [], canPublish: true, allowPublic: true };
  mocks.api.mockReset().mockImplementation(async (method: string) => {
    if (method === "GET") return list;
    if (method === "DELETE") return { unpublished: true };
    return { application: published };
  });
  client = new QueryClient({ defaultOptions: { queries: { retry: false } } });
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

async function show(target = environment(), { configurable = true, available = true } = {}) {
  await act(async () => root.render(
    <MemoryRouter>
      <QueryClientProvider client={client}>
        <EnvironmentApplication universeId="universe" environment={target} environmentName="Box" configurable={configurable}
          available={available} applicationsPath="/u/test/applications" />
      </QueryClientProvider>
    </MemoryRouter>,
  ));
  await waitForUi(() => expect(client.isFetching()).toBe(0));
}
const buttons = (scope: ParentNode = document.body) => [...scope.querySelectorAll("button")];
const button = (label: string, scope: ParentNode = document.body) => buttons(scope).find((node) => node.textContent?.trim() === label);
const click = (element: HTMLElement) => act(async () => element.click());
const form = () => document.querySelector<HTMLFormElement>('form[aria-label="Publish application"]');
const writes = () => mocks.api.mock.calls.filter(([method]) => method !== "GET").map(([method, path, body]) => ({ method, path, body }));
async function type(node: HTMLInputElement, value: string) {
  await act(async () => {
    Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, "value")!.set!.call(node, value);
    node.dispatchEvent(new Event("input", { bubbles: true }));
  });
}

describe("EnvironmentApplication", () => {
  it("publishes privately by default under the environment's name", async () => {
    await show();
    expect(container.textContent).toContain("Not published.");
    await click(button("Publish application…")!);
    expect(form()!.querySelector("input")!.value).toBe("Box");
    expect(button("Private", form()!)!.getAttribute("aria-pressed")).toBe("true");
    expect(form()!.textContent).toContain("Lightspeed authenticates visitors: only members who can use this universe's resources can open it.");
    await type(form()!.querySelector("input")!, "  Box dashboard  ");
    await act(async () => form()!.requestSubmit());
    await waitForUi(() => expect(form()).toBeNull());
    expect(writes()).toEqual([{ method: "POST", path: LIST, body: {
      name: "Box dashboard", access: "private", target: { kind: "environment", environmentId: "box" },
    } }]);
  });

  it("publishes publicly only when chosen and allowed", async () => {
    await show();
    await click(button("Publish application…")!);
    await click(button("Public", form()!)!);
    expect(form()!.textContent).toContain("Anyone with the address can open it. Lightspeed does not authenticate visitors.");
    await act(async () => form()!.requestSubmit());
    await waitForUi(() => expect(writes()[0]?.body).toMatchObject({ access: "public" }));

    await act(async () => root.unmount());
    root = createRoot(container);
    mocks.api.mockClear();
    list = { ...list, allowPublic: false };
    client.clear();
    await show();
    await click(button("Publish application…")!);
    expect(button("Public", form()!)!.disabled).toBe(true);
    expect(form()!.textContent).toContain("Public access is not allowed here.");
  });

  it("keeps the dialog open with the refusal", async () => {
    mocks.api.mockImplementation(async (method: string) => {
      if (method === "GET") return list;
      throw new Error("this environment is already published");
    });
    await show();
    await click(button("Publish application…")!);
    await act(async () => form()!.requestSubmit());
    await waitForUi(() => expect(form()!.textContent).toContain("this environment is already published"));
  });

  it("shows the published address and who can open it, without integration hints", async () => {
    list = { ...list, applications: [published] };
    await show();
    expect(container.textContent).toContain("Box dashboard");
    expect(container.querySelector("a[href='https://5f1c.apps.example.test']")).not.toBeNull();
    expect(container.textContent).toContain("Private");
    expect(container.textContent).toContain("Lightspeed authenticates visitors");
    expect(container.textContent).not.toContain("/.lightspeed/me");
    expect(container.querySelector("a[href='/u/test/applications']")?.textContent).toBe("Applications");
    expect(button("Publish application…")).toBeUndefined();
  });

  it("unpublishes only after confirming", async () => {
    list = { ...list, applications: [published] };
    await show();
    await click(button("Unpublish")!);
    const confirm = document.querySelector<HTMLElement>('[role="alertdialog"]')!;
    expect(confirm.textContent).toContain("Its address stops working and the application is removed.");
    expect(writes()).toEqual([]);
    await click(button("Unpublish", confirm)!);
    await waitForUi(() => expect(writes()).toEqual([{ method: "DELETE", path: `${LIST}/app-box/publication`, body: undefined }]));
  });

  it("keeps OAuth out of unpublishing an application with an OAuth integration", async () => {
    list = { ...list, applications: [{ ...published, clientId: "lsa_box" }] };
    await show();
    expect(container.textContent).not.toContain("lsa_box");
    await click(button("Unpublish")!);
    const confirm = document.querySelector<HTMLElement>('[role="alertdialog"]')!.textContent!;
    expect(confirm).toContain("Its address stops working. Publishing again gives it a new address.");
    expect(confirm).not.toMatch(/OAuth|sign in/i);
  });

  it("offers nothing to change to those who cannot manage it", async () => {
    list = { ...list, applications: [{ ...published, canManage: false }], canPublish: false };
    await show(environment(), { configurable: false });
    expect(button("Unpublish")).toBeUndefined();
    expect(container.textContent).toContain("Box dashboard");
    list = { ...list, applications: [] };
    client.clear();
    await show(environment(), { configurable: false });
    expect(button("Publish application…")).toBeUndefined();
  });

  it("publishes only open environments whose template supports it", async () => {
    await show(environment("closing"));
    expect(button("Publish application…")).toBeUndefined();
    await show(environment(), { available: false });
    expect(container.textContent).toBe("");
    // A closed environment's application can still be cleaned up.
    list = { ...list, applications: [published] };
    client.clear();
    await show(environment("closed"), { available: false });
    expect(button("Unpublish")).toBeDefined();
  });

  it("does not ask for applications of environments that cannot be published", async () => {
    await show(environment("open", "external"));
    expect(container.textContent).toBe("");
    expect(mocks.api).not.toHaveBeenCalled();
  });
});
