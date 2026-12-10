// @vitest-environment jsdom
import { act } from "react";
import { createRoot, type Root } from "react-dom/client";
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { afterEach, beforeEach, expect, it, vi } from "vitest";
import type { DeploymentModelCatalogReadResponse } from "@lightspeed-ai/sdk";
import { AdminModelCatalogPage } from "./AdminModelCatalogPage";
import { waitForUi } from "@/test/wait-for-ui";

const mocks = vi.hoisted(() => ({ api: vi.fn() }));
vi.mock("@/api", async (original) => ({ ...await original<typeof import("@/api")>(), api: mocks.api }));

const SITE = "/etc/lightspeed/site.yaml";
let catalog: DeploymentModelCatalogReadResponse;
let root: Root;
let container: HTMLDivElement;
let client: QueryClient;

beforeEach(() => {
  vi.stubGlobal("IS_REACT_ACT_ENVIRONMENT", true);
  catalog = {
    sources: [
      { name: "builtin/models-dev.yaml", kind: "builtIn", revision: "529494573fbccece5b8c605a4a374eebdb450306" },
      { name: "builtin/lightspeed.yaml", kind: "builtIn" },
      { name: SITE, kind: "deployment" },
    ],
    providers: [{ providerId: "litellm", deny: { patterns: ["*-preview"], source: SITE } }],
    models: [
      {
        key: "gpt-5.5",
        name: "GPT-5.5",
        match: [{ pattern: "gpt-5.4", source: "builtin/lightspeed.yaml" }],
        limits: { input: 922000, output: 64000, context: 1050000 },
        input: ["text", "image", "pdf"],
        tools: true,
        reasoningEfforts: ["none", "low", "medium", "high", "xhigh"],
        defaults: { reasoningEffort: "medium" },
        fieldSources: { "limits.output": SITE, name: "builtin/models-dev.yaml", reasoningEfforts: "builtin/lightspeed.yaml" },
      },
      {
        key: "deepseek-v4-pro",
        name: "DeepSeek V4 Pro",
        input: ["text"],
        fieldSources: { input: "builtin/lightspeed.yaml", name: "builtin/models-dev.yaml" },
      },
      {
        providerId: "litellm",
        key: "*-preview",
        visibility: "denied",
        reason: "Not approved",
        pricing: { input: "0.5", output: "2" },
        fieldSources: { visibility: SITE, reason: SITE, "pricing.input": SITE, "pricing.output": SITE },
      },
    ],
  };
  mocks.api.mockReset().mockImplementation(async (method: string, path: string) => {
    if (method === "GET" && path === "/api/ui/admin/model-catalog") return catalog;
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
  await act(async () => root.render(<QueryClientProvider client={client}><AdminModelCatalogPage /></QueryClientProvider>));
  await waitForUi(() => expect(container.querySelector('[aria-label="Catalog entries"]')).not.toBeNull());
}
const region = (label: string) => container.querySelector<HTMLElement>(`section[aria-label="${label}"]`)!;
const rows = () => [...container.querySelectorAll<HTMLElement>("tr[data-entry]")].map((row) => row.dataset.entry);
const cells = (key: string) => [...container.querySelector(`tr[data-entry="${key}"]`)!.querySelectorAll("td")].map((cell) => cell.textContent);
async function search(value: string) {
  const input = container.querySelector<HTMLInputElement>('input[aria-label="Search catalog entries"]')!;
  await act(async () => {
    Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, "value")!.set!.call(input, value);
    input.dispatchEvent(new Event("input", { bubbles: true }));
  });
}

it("lists the sources in order and the provider lists", async () => {
  await show();
  const sources = [...region("Sources").querySelectorAll("li")].map((item) => item.textContent);
  expect(sources).toEqual([
    "1.builtin/models-dev.yamlBuilt-inmodels.dev 529494573fbc",
    "2.builtin/lightspeed.yamlBuilt-in",
    `3.${SITE}Deployment`,
  ]);
  expect(container.querySelector('[aria-label="Default models"]')).toBeNull();
  const policy = region("Provider policy").querySelector("tbody tr")!;
  expect([...policy.querySelectorAll("td")].map((cell) => cell.textContent)).toEqual([
    "litellm", "Every model", `*-previewfrom ${SITE}`,
  ]);
});

it("shows each entry's merged facts with its scope", async () => {
  await show();
  // One row per model, sorted by key.
  expect(rows()).toEqual(["*-preview", "deepseek-v4-pro", "gpt-5.5"]);
  // Only the facts an entry sets, each labelled; an effort run reads as a range.
  expect(cells("gpt-5.5")).toEqual([
    "gpt-5.5GPT-5.5",
    "Limits922k in · 64k outReadstext, image, pdfToolsyesEffortsnone–xhighDefaultsmedium effort",
  ]);
  // A model only a provider describes is headed by that provider.
  expect(cells("*-preview")).toEqual(["*-preview", "litellmPrice$0.5/$2denied"]);
});

it("shows a model's provider entries as lines of its one row", async () => {
  catalog = {
    ...catalog,
    models: [
      ...catalog.models,
      {
        providerId: "openai",
        key: "GPT-5.5",
        pricing: { input: "1.25", output: "10" },
        fieldSources: { "pricing.input": "builtin/models-dev.yaml", "pricing.output": "builtin/models-dev.yaml" },
      },
    ],
  };
  await show();
  expect(rows()).toEqual(["*-preview", "deepseek-v4-pro", "gpt-5.5"]);
  const lines = [...container.querySelectorAll('tr[data-entry="gpt-5.5"] [data-scope]')].map((line) => [(line as HTMLElement).dataset.scope, line.textContent]);
  expect(lines).toEqual([
    ["", "Limits922k in · 64k outReadstext, image, pdfToolsyesEffortsnone–xhighDefaultsmedium effort"],
    ["openai", "openaiPrice$1.25/$10"],
  ]);
  await act(async () => container.querySelector<HTMLButtonElement>('button[aria-label="Show details of gpt-5.5"]')!.click());
  const headings = [...container.querySelectorAll('tr[data-entry-detail="gpt-5.5"] h3')].map((heading) => heading.textContent);
  expect(headings.slice(0, 2)).toEqual(["Any provider", "Also matches"]);
  expect(headings).toContain("openai");
});

it("filters entries by key, name, provider or match pattern", async () => {
  await show();
  await search("deepseek");
  expect(rows()).toEqual(["deepseek-v4-pro"]);
  expect(region("Entries").textContent).toContain("1 of 3 models");
  await search("LITELLM");
  expect(rows()).toEqual(["*-preview"]);
  await search("gpt-5.4");
  expect(rows()).toEqual(["gpt-5.5"]);
  await search("nothing-like-it");
  expect(rows()).toEqual([]);
  expect(region("Entries").textContent).toContain("No model matches “nothing-like-it”.");
});

it("expands an entry to its match patterns and the file behind each field", async () => {
  await show();
  const toggle = container.querySelector<HTMLButtonElement>('button[aria-label="Show details of gpt-5.5"]')!;
  expect(toggle.getAttribute("aria-expanded")).toBe("false");
  await act(async () => toggle.click());
  const detail = container.querySelector<HTMLElement>('tr[data-entry-detail="gpt-5.5"]')!;
  // Where each field comes from stays folded away until asked for.
  expect(detail.querySelector("details")!.open).toBe(false);
  expect(detail.querySelector("summary")!.textContent).toBe("Where each field comes from");
  expect(detail.querySelector('[aria-label="Match patterns"]')!.textContent).toBe("gpt-5.4 from builtin/lightspeed.yaml");
  const sources = [...detail.querySelectorAll('[aria-label="Field sources"] dt')].map((term) => [term.textContent, term.nextElementSibling?.textContent]);
  expect(sources).toEqual([
    ["limits.output", SITE],
    ["name", "builtin/models-dev.yaml"],
    ["reasoningEfforts", "builtin/lightspeed.yaml"],
  ]);
  await act(async () => container.querySelector<HTMLButtonElement>('button[aria-label="Hide details of gpt-5.5"]')!.click());
  expect(container.querySelector('tr[data-entry-detail="gpt-5.5"]')).toBeNull();
});

it("says when only the built-in data applies and no provider has a list", async () => {
  catalog = { ...catalog, sources: catalog.sources.slice(0, 2), providers: [] };
  await show();
  expect(region("Sources").textContent).toContain("Built-in data only: this deployment names no catalog files.");
  expect(region("Provider policy").textContent).toContain("No provider has an allow or deny list");
});

it("reports a catalog that cannot be read", async () => {
  mocks.api.mockRejectedValue(new Error("runtime unavailable"));
  await act(async () => root.render(<QueryClientProvider client={client}><AdminModelCatalogPage /></QueryClientProvider>));
  await waitForUi(() => expect(container.textContent).toContain("runtime unavailable"));
});
