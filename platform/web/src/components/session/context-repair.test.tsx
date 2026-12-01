// @vitest-environment jsdom
import { act } from "react";
import { createRoot, type Root } from "react-dom/client";
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import type { ContextEntryView } from "@lightspeed-ai/sdk";
import { afterEach, beforeEach, expect, it, vi } from "vitest";
import type { SessionRunView } from "@/api";
import { repairTargets, useRepairOffer } from "@/lib/sessions/context-repair";
import { settleQueries } from "@/test/settle-queries";
import { ContextRepairCard } from "./context-repair";

const mocks = vi.hoisted(() => ({ api: vi.fn() }));
vi.mock("@/api", async (original) => ({ ...await original<typeof import("@/api")>(), api: mocks.api }));

const run = {
  id: "run_2",
  status: "failed",
  acceptedAtMs: 1,
  source: { type: "input" },
  failure: { kind: "requestRejected", message: "messages.1.content.0: image input is not supported", entryIds: ["item_6"] },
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
  expect(container.textContent).toContain("The error names context that every new message still sends.");
  await click(button("Repair"));
  expect(document.body.textContent).toContain("image input is not supported");
  const rows = [...document.body.querySelectorAll("[role=alertdialog] li")];
  expect(rows[0]?.textContent).toContain("Your attachment");
  expect(rows[0]?.textContent).toContain("Named by the error");
  expect(rows[0]?.textContent).toContain("image/png");
  expect(rows[1]?.textContent).toContain("Your message");
  expect(rows[1]?.textContent).not.toContain("Named by the error");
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

it("does not say the run's input is sent again when only earlier input is left to repair", async () => {
  // run_3's own input was withdrawn as not delivered; run_2's image is still in context.
  const latest = { ...run, id: "run_3", failure: { kind: "requestRejected", message: "the attached image/png was not sent" } } as SessionRunView;
  await act(async () => root.render(<QueryClientProvider client={client}>
    <ContextRepairCard universeId="u" sessionId="s" run={latest} targets={repairTargets([latest, run], entries)} />
  </QueryClientProvider>));
  expect(container.textContent).toContain("Every new message still sends earlier input to the model.");
  expect(container.textContent).not.toContain("this run's input");
  const filtered = { ...run, failure: { kind: "contentFiltered", message: "the response was filtered" } } as SessionRunView;
  await act(async () => root.render(<QueryClientProvider client={client}>
    <ContextRepairCard universeId="u" sessionId="s" run={filtered} targets={repairTargets([filtered], entries)} />
  </QueryClientProvider>));
  expect(container.textContent).toContain("Every new message sends this run's input to the model again.");
});

it("lists an unattributed rejection's other possible causes, a few at a time", async () => {
  // run_4's input was withdrawn; its last tool batch and five earlier screenshots are still in context.
  const latest = { ...run, id: "run_4", failure: { kind: "requestRejected", message: "invalid request" } } as SessionRunView;
  const screenshots: ContextEntryView[] = [1, 2, 3, 4, 5].map((n) => ({
    id: `item_${n}`, kind: { type: "message", role: "user" }, preview: `[image: shot-${n}.png]`,
    content: { blobRef: `sha256:${n}`, mime: "image/png", mediaHandle: `media:00000000000${n}` },
    source: { type: "runInput", runId: "run_1", inputIndex: n },
  }));
  const tools: ContextEntryView[] = [
    { id: "item_10", kind: { type: "toolCall", callId: "call_1", name: "web_fetch" }, content: { blobRef: "sha256:10" }, source: { type: "tool", runId: "run_4", turnId: "turn_1", batchId: "batch_1" } },
    { id: "item_11", kind: { type: "toolResult", callId: "call_1", isError: false }, text: "<html>…", content: { blobRef: "sha256:11" }, source: { type: "tool", runId: "run_4", turnId: "turn_1", batchId: "batch_1" } },
  ];
  const targets = repairTargets([latest, { ...run, id: "run_1", status: "completed" } as SessionRunView], [...screenshots, ...tools]);
  await act(async () => root.render(<QueryClientProvider client={client}>
    <ContextRepairCard universeId="u" sessionId="s" run={latest} targets={targets} />
  </QueryClientProvider>));
  expect(container.textContent).toContain("If new messages keep failing, earlier context may be the cause.");
  await click(button("Repair"));
  expect(document.body.textContent).toContain("The error does not name an entry. Possible causes:");
  expect(document.body.textContent).toContain("Tool result · web_fetch");
  expect(group("item_11").querySelector("[aria-pressed=true]")?.textContent).toBe("Keep");
  expect(group("item_5")).not.toBeNull();
  expect(document.body.querySelector('[aria-label="Repair item_3"]')).toBeNull();
  await click(button("Show 3 more"));
  expect(document.body.querySelector('[aria-label="Repair item_1"]')).not.toBeNull();
  expect(button("Show 3 more")).toBeUndefined();
});

function Chat() {
  const repair = useRepairOffer({ universeId: "u", sessionId: "s", canControl: true, closed: false, busy: false, runs: [run], entries });
  return repair ? <ContextRepairCard universeId="u" sessionId="s" run={repair.run} targets={repair.targets} /> : null;
}
const event = (seq: number, kind: Record<string, unknown>) => ({ cursor: { seq }, joins: {}, observedAtMs: seq, sessionId: "s", kind });
const failedEvent = event(7, { type: "runFailed", runId: "run_2", kind: "modelFailure", message: run.failure!.message });

it("reads the latest events before offering, and stays hidden after a repair on reload", async () => {
  mocks.api.mockResolvedValueOnce({ events: [failedEvent] });
  await act(async () => root.render(<QueryClientProvider client={client}><Chat /></QueryClientProvider>));
  await settleQueries(client, { minSteps: 4 });
  expect(mocks.api).toHaveBeenCalledWith("GET", "/api/ui/universes/u/sessions/s/events?direction=backward&limit=100", undefined, expect.anything());
  expect(container.textContent).toContain("Repair it to keep chatting");

  // Reload: the entry was replaced with written text after the failure.
  client.clear();
  mocks.api.mockResolvedValueOnce({ events: [failedEvent, event(8, { type: "contextEntriesReplaced", baseRevision: 4, revision: 5, entries: [entries[1]] })] });
  await act(async () => root.render(<QueryClientProvider client={client}><Chat /></QueryClientProvider>));
  await settleQueries(client, { minSteps: 4 });
  expect(mocks.api).toHaveBeenCalledTimes(2);
  expect(client.getQueryData(["session-repair-events", "u", "s", "run_2"])).toMatchObject({ events: [{}, { kind: { type: "contextEntriesReplaced" } }] });
  expect(container.textContent).toBe("");
});
