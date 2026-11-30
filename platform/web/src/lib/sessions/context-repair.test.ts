import type { ContextEntryView } from "@lightspeed-ai/sdk";
import { describe, expect, it } from "vitest";
import type { SessionRunView } from "@/api";
import { defaultChoices, namedEntryIds, redactionPlaceholder, repairOffer, repairTargets, replacements } from "./context-repair";

function entry(id: string, overrides: Partial<ContextEntryView> = {}): ContextEntryView {
  return {
    id,
    kind: { type: "message", role: "user" },
    content: { blobRef: `sha256:${id}`, mime: "text/plain" },
    ...overrides,
  };
}
const image = (id: string, runId: string) => entry(id, {
  content: { blobRef: `sha256:${id}`, mime: "image/png", mediaHandle: "media:3f9a2c1d4e7b" },
  preview: "[image: chart.png]",
  source: { type: "runInput", runId, inputIndex: 1 },
});
const failed = (id: string, message: string, kind: "modelFailure" | "requestRejected" | "limitExceeded" = "modelFailure") =>
  ({ id, status: "failed", acceptedAtMs: 1, source: { type: "input" }, failure: { kind, message } }) as SessionRunView;
const completed = (id: string) => ({ id, status: "completed", acceptedAtMs: 1, source: { type: "input" } }) as SessionRunView;

describe("redactionPlaceholder", () => {
  it("matches the CLI's placeholders", () => {
    expect(redactionPlaceholder(image("item_1", "run_1"))).toBe("[image: chart.png · media:3f9a2c1d4e7b · removed by operator]");
    expect(redactionPlaceholder(entry("item_2", { text: "hello" }))).toBe("[message removed by operator]");
    expect(redactionPlaceholder(entry("item_3", { kind: { type: "toolResult", callId: "call_1", isError: false } })))
      .toBe("[tool result removed by operator]");
    expect(redactionPlaceholder(entry("item_4", { kind: { type: "message", role: "assistant" } }))).toBeNull();
  });
});

describe("namedEntryIds", () => {
  it("reads the entries an adapter names", () => {
    expect(namedEntryIds("DeepSeek Chat Completions accepts text input only; context entry 12 is image/png"))
      .toEqual(["item_12"]);
    expect(namedEntryIds("context window exceeded; item_9 is the largest entry at about 400 tokens")).toEqual(["item_9"]);
    expect(namedEntryIds("messages.3.content.1.image: unsupported")).toEqual([]);
    expect(namedEntryIds(undefined)).toEqual([]);
  });
});

describe("repairTargets", () => {
  const text = entry("item_5", { text: "what is in this chart?", source: { type: "runInput", runId: "run_2", inputIndex: 0 } });
  const picture = image("item_6", "run_2");
  const older = image("item_2", "run_1");
  const reply = entry("item_3", { kind: { type: "message", role: "assistant" }, source: { type: "assistantOutput", runId: "run_1", turnId: "turn_1" } });
  const context = [older, reply, text, picture];

  it("offers the failed run's input, with named entries first", () => {
    const targets = repairTargets([failed("run_2", "context entry 2 is image/png"), completed("run_1")], context);
    expect(targets.map((target) => [target.entry.id, target.named])).toEqual([
      ["item_2", true], ["item_5", false], ["item_6", false],
    ]);
    expect(defaultChoices(targets)).toEqual({
      item_2: { action: "redact" }, item_5: { action: "keep" }, item_6: { action: "keep" },
    });
  });

  it("defaults to the run's media when nothing is named", () => {
    const targets = repairTargets([failed("run_2", "provider error", "requestRejected"), completed("run_1")], context);
    expect(targets.map((target) => target.entry.id)).toEqual(["item_5", "item_6"]);
    expect(defaultChoices(targets)).toEqual({ item_5: { action: "keep" }, item_6: { action: "redact" } });
  });

  it("offers nothing for a finished, output-side or already repaired run", () => {
    expect(repairTargets([completed("run_2")], context)).toEqual([]);
    expect(repairTargets([failed("run_2", "turn limit", "limitExceeded")], context)).toEqual([]);
    const redacted = { ...picture, text: "[image: chart.png · media:3f9a2c1d4e7b · removed by operator]" };
    const repaired = { ...text, text: "[message removed by operator]" };
    expect(repairTargets([failed("run_2", "rejected")], [repaired, redacted])).toEqual([]);
  });
});

describe("failed streaks", () => {
  // An image breaks run_1; "hi" then fails the same way in run_2.
  const picture = image("item_2", "run_1");
  const hi = entry("item_4", { text: "hi", source: { type: "runInput", runId: "run_2", inputIndex: 0 } });
  const earlier = entry("item_1", { text: "hello", source: { type: "runInput", runId: "run_0", inputIndex: 0 } });
  const runs = [failed("run_2", "provider error", "requestRejected"), failed("run_1", "provider error", "requestRejected"), completed("run_0")];

  it("offers every failed run's input since the last completed run", () => {
    const targets = repairTargets(runs, [earlier, picture, hi]);
    expect(targets.map((target) => target.entry.id)).toEqual(["item_2", "item_4"]);
    expect(defaultChoices(targets)).toEqual({ item_2: { action: "redact" }, item_4: { action: "keep" } });
  });

  it("keeps everything by default when nothing points at an entry", () => {
    const targets = repairTargets(runs, [earlier, hi]);
    expect(defaultChoices(targets)).toEqual({ item_4: { action: "keep" } });
  });
});

describe("repairOffer", () => {
  const input = image("item_6", "run_2");
  const offer = (overrides: Partial<Parameters<typeof repairOffer>[0]> = {}) => repairOffer({
    canControl: true, closed: false, busy: false, runs: [failed("run_2", "rejected")], entries: [input], ...overrides,
  });

  it("offers the latest failed run to a caller who controls the idle session", () => {
    expect(offer()).toMatchObject({ run: { id: "run_2" }, targets: [{ entry: { id: "item_6" } }] });
  });

  it("hides without controlSession, while busy, once closed, or when the latest run did not fail", () => {
    expect(offer({ canControl: false })).toBeNull();
    expect(offer({ busy: true })).toBeNull();
    expect(offer({ closed: true })).toBeNull();
    expect(offer({ runs: [completed("run_3"), failed("run_2", "rejected")] })).toBeNull();
    expect(offer({ entries: [] })).toBeNull();
  });
});

describe("replacements", () => {
  it("sends placeholders and written text, and skips kept or empty entries", () => {
    const targets = [image("item_6", "run_2"), entry("item_5"), entry("item_7")].map((entry) => ({ entry, named: false }));
    expect(replacements(targets, {
      item_6: { action: "redact" },
      item_5: { action: "replace", text: "Describe the chart in words instead." },
      item_7: { action: "replace", text: "  " },
    })).toEqual([
      { entryId: "item_6", text: "[image: chart.png · media:3f9a2c1d4e7b · removed by operator]" },
      { entryId: "item_5", text: "Describe the chart in words instead." },
    ]);
  });
});
