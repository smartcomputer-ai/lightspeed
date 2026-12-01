// @vitest-environment jsdom
import { act } from "react";
import { createRoot, type Root } from "react-dom/client";
import { afterEach, beforeEach, expect, it, vi } from "vitest";
import type { RunSection } from "@/lib/sessions/run-sections";
import type { TranscriptEntry } from "@/lib/sessions/transcript";
import { RunSectionView } from "./run-section";
import { TranscriptMotionProvider } from "./transcript-motion";

let root: Root;
let container: HTMLDivElement;
let frames: Map<number, FrameRequestCallback>;
let clock: number;

beforeEach(() => {
  vi.stubGlobal("IS_REACT_ACT_ENVIRONMENT", true);
  vi.stubGlobal("ResizeObserver", class { observe() {} disconnect() {} });
  frames = new Map();
  clock = 0;
  let handle = 0;
  vi.stubGlobal("requestAnimationFrame", (callback: FrameRequestCallback) => {
    frames.set(++handle, callback);
    return handle;
  });
  vi.stubGlobal("cancelAnimationFrame", (id: number) => frames.delete(id));
  container = document.createElement("div");
  document.body.append(container);
  root = createRoot(container);
});
afterEach(async () => {
  await act(async () => root.unmount());
  container.remove();
  vi.unstubAllGlobals();
});

/// Draw frames 16 ms apart for `ms`.
async function advance(ms: number) {
  for (let elapsed = 0; elapsed < ms; elapsed += 16) {
    clock += 16;
    const due = [...frames.values()];
    frames.clear();
    await act(async () => due.forEach((callback) => callback(clock)));
  }
}

const input = { kind: "message", key: "input", role: "user", text: "Why did it fail?", runId: "run" } as const;
const liveRun = (work: TranscriptEntry[]): RunSection => ({ kind: "run", key: "input", runId: "run", live: true, input, work });
const assistantDraft = (text: string): TranscriptEntry => ({
  kind: "message", key: 'draft-["run","turn","attempt","m"]', role: "assistant", runId: "run", text,
});

async function render(sections: RunSection[], ready = true) {
  await act(async () => root.render(
    <TranscriptMotionProvider sections={sections} ready={ready} historyRevision={0}>
      {sections.map((section) => <RunSectionView key={section.key} section={section}
        activeRun={section.live ? { runId: "run", label: "responding", cancelling: false } : null}
        showRunStatistics={false} collapseCompletedRuns />)}
    </TranscriptMotionProvider>,
  ));
}

/// A live view whose run box has finished entering.
async function startRun() {
  await render([]);
  await render([liveRun([])]);
  const box = container.querySelector('[role="status"]')!.parentElement!;
  const event = new Event("animationend", { bubbles: true });
  Object.defineProperty(event, "animationName", { value: "transcript-enter" });
  await act(async () => box.dispatchEvent(event));
}

const reply = () => container.querySelector('[data-variant="ghost"]')!;
const partial = "The import failed at step three of five while the worker was joining the orders tab";
const full = `${partial}le against customers. I can page the join.`;

it("writes a live draft out word by word and lets the committed reply finish the sentence", async () => {
  await startRun();
  await render([liveRun([assistantDraft(partial)])]);
  expect(reply().textContent).toBe("");
  // The row is written into, so it makes no entrance of its own.
  expect(reply().closest(".transcript-enter")).toBeNull();

  await advance(160);
  const written = reply().textContent!;
  expect(written.length).toBeGreaterThan(0);
  expect(written.length).toBeLessThan(partial.length);
  expect(partial.startsWith(written)).toBe(true);
  expect(partial[written.length - 1] === " " || partial[written.length] === " ").toBe(true);
  expect(reply().querySelector(".stream-word")).not.toBeNull();

  // The message commits and the run ends in one update: the reply leaves the
  // run box under a new key.
  const committed: TranscriptEntry = { kind: "message", key: "m1", role: "assistant", runId: "run", text: full };
  await render([{ ...liveRun([]), live: false, reply: committed }]);
  expect(reply().closest(".transcript-enter")).toBeNull();
  expect(reply().textContent!.length).toBeLessThan(full.length);
  expect(reply().textContent!.startsWith(written.trimEnd())).toBe(true);

  await advance(1500);
  expect(reply().textContent).toBe(full);
  // Settled text is drawn plainly.
  expect(reply().querySelector("span")).toBeNull();
  expect(frames.size).toBe(0);
});

it("shows a draft that was already there when the view went live whole", async () => {
  await render([], false);
  await render([liveRun([assistantDraft(partial)])]);
  expect(reply().textContent).toBe(partial);
  expect(reply().querySelector(".stream-word")).toBeNull();
  // Text that arrives from here on is written out.
  await render([liveRun([assistantDraft(full)])]);
  expect(reply().textContent).toBe(partial);
  await advance(1500);
  expect(reply().textContent).toBe(full);
});

it("shows everything at once under reduced motion", async () => {
  const preference = { matches: true, addEventListener: vi.fn(), removeEventListener: vi.fn() };
  vi.stubGlobal("matchMedia", vi.fn(() => preference));
  await startRun();
  await render([liveRun([assistantDraft(partial)])]);
  expect(reply().textContent).toBe(partial);
  expect(reply().querySelector("span")).toBeNull();
  expect(frames.size).toBe(0);
});

it("paces thinking without the fade and titles the row from what arrived", async () => {
  await startRun();
  const thinking = "**Checking the join**\n\nThe worker read every row of the orders table into memory before joining";
  await render([liveRun([{ kind: "reasoning", key: 'draft-["run","turn","attempt","r"]', runId: "run", text: thinking }])]);
  const row = container.querySelector<HTMLButtonElement>('button[aria-label="Thinking"]')!;
  expect(row.textContent).toContain("Checking the join");
  await act(async () => row.click());
  await advance(160);
  const body = row.closest("div")!.parentElement!.lastElementChild!;
  expect(body.textContent!.length).toBeGreaterThan(0);
  expect(body.textContent!.length).toBeLessThan("Checking the join".length + thinking.length);
  expect(body.querySelector("span")).toBeNull();
  await advance(1500);
  expect(body.textContent).toContain("before joining");
});

it("leaves a reply that never streamed to its usual entrance", async () => {
  await startRun();
  const committed: TranscriptEntry = { kind: "message", key: "m1", role: "assistant", runId: "run", text: full };
  await render([{ ...liveRun([]), live: false, reply: committed }]);
  expect(reply().textContent).toBe(full);
  expect(reply().closest(".transcript-enter")).not.toBeNull();
});
