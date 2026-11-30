// @vitest-environment jsdom
import { act } from "react";
import { createRoot, type Root } from "react-dom/client";
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import type { ContextEntryView } from "@lightspeed-ai/sdk";
import { afterEach, beforeEach, expect, it, vi } from "vitest";
import type { SessionRunView } from "@/api";
import { repairTargets } from "@/lib/sessions/context-repair";
import { settleQueries } from "@/test/settle-queries";
import { ContextRepairCard } from "./context-repair";

const mocks = vi.hoisted(() => ({ api: vi.fn() }));
vi.mock("@/api", async (original) => ({ ...await original<typeof import("@/api")>(), api: mocks.api }));

const run = {
  id: "run_2",
  status: "failed",
  acceptedAtMs: 1,
  source: { type: "input" },
  failure: { kind: "modelFailure", message: "DeepSeek Chat Completions accepts text input only; context entry 6 is image/png" },
} as SessionRunView;
const entries: ContextEntryView[] = [
  {
    id: "item_5", kind: { type: "message", role: "user" }, text: "What is in this chart?",
    content: { blobRef: "sha256:05", mime: "text/plain" }, source: { type: "runInput", runId: "run_2", inputIndex: 0 },
  },
  {
    id: "item_6", kind: { type: "message", role: "user" }, preview: "[image: chart.png]",
    content: { blobRef: "sha256:06", mime: "image/png", mediaHandle: "media:3f9a2c1d4e7b" },
    source: { type: "runInput", runId: "run_2", inputIndex: 1 },
  },
];

let root: Root;
let container: HTMLDivElement;
let client: QueryClient;
beforeEach(() => {
  vi.useFakeTimers();
  vi.stubGlobal("IS_REACT_ACT_ENVIRONMENT", true);
  vi.stubGlobal("PointerEvent", MouseEvent);
  mocks.api.mockReset();
  client = new QueryClient({ defaultOptions: { queries: { retry: false, gcTime: Infinity } } });
  container = document.createElement("div"); document.body.append(container); root = createRoot(container);
});
afterEach(async () => {
  await act(async () => root.unmount());
  client.clear(); container.remove(); vi.useRealTimers(); vi.unstubAllGlobals();
});

async function show() {
  await act(async () => root.render(<QueryClientProvider client={client}>
    <ContextRepairCard universeId="u" sessionId="s" run={run} targets={repairTargets([run], entries)} />
  </QueryClientProvider>));
}
const button = (label: string) => [...document.body.querySelectorAll<HTMLButtonElement>("button")].find((node) => node.textContent === label);
const group = (entryId: string) => document.body.querySelector(`[aria-label="Repair ${entryId}"]`)!;
async function click(target: HTMLElement | undefined | null) {
  await act(async () => target!.click());
  await settleQueries(client, { minSteps: 4 });
}

it("redacts the entry the error names and hides once repaired", async () => {
  mocks.api.mockResolvedValue({ contextRevision: 9, results: [{ entryId: "item_6", status: "replaced" }] });
  await show();
  expect(container.textContent).toContain("Repair it to keep chatting");
  await click(button("Repair"));
  expect(document.body.textContent).toContain("context entry 6 is image/png");
  expect(group("item_6").querySelector("[aria-pressed=true]")?.textContent).toBe("Redact");
  expect(group("item_5").querySelector("[aria-pressed=true]")?.textContent).toBe("Keep");

  await click([...document.body.querySelectorAll<HTMLButtonElement>("[data-slot=alert-dialog-action]")][0]);
  expect(mocks.api).toHaveBeenCalledWith("POST", "/api/ui/universes/u/sessions/s/context/replace", {
    entries: [{ entryId: "item_6", text: "[image: chart.png · media:3f9a2c1d4e7b · removed by operator]" }],
  });
  expect(container.textContent).toBe("");
});

it("sends written text and keeps the dialog open on a refused entry", async () => {
  mocks.api.mockResolvedValue({
    contextRevision: 9,
    results: [
      { entryId: "item_6", status: "replaced" },
      { entryId: "item_5", status: "failed", failure: { kind: "invalid", message: "text is too large" } },
    ],
  });
  await show();
  await click(button("Repair"));
  await click(group("item_5").querySelector<HTMLButtonElement>("button:last-child"));
  const textarea = document.body.querySelector<HTMLTextAreaElement>('[aria-label="Replacement text for item_5"]')!;
  await act(async () => {
    Object.getOwnPropertyDescriptor(HTMLTextAreaElement.prototype, "value")!.set!.call(textarea, "Describe a chart.");
    textarea.dispatchEvent(new Event("input", { bubbles: true }));
  });
  await click([...document.body.querySelectorAll<HTMLButtonElement>("[data-slot=alert-dialog-action]")][0]);
  expect(mocks.api.mock.calls[0]?.[2]).toEqual({
    entries: [
      { entryId: "item_6", text: "[image: chart.png · media:3f9a2c1d4e7b · removed by operator]" },
      { entryId: "item_5", text: "Describe a chart." },
    ],
  });
  expect(document.body.querySelector("[role=alert]")?.textContent).toContain("item_5: text is too large");
  expect(container.textContent).toContain("Repair it to keep chatting");
});
