// @vitest-environment jsdom
import { act } from "react";
import { createRoot, type Root } from "react-dom/client";
import { afterEach, beforeEach, expect, it, vi } from "vitest";
import type { SessionEvent } from "@/api";
import { sectionsByRun, type RunSection } from "@/lib/sessions/run-sections";
import { projectSubmissions, type LocalSubmission } from "@/lib/sessions/submissions";
import { applyEvents, emptyTranscript, type ActiveRun, type TranscriptEntry, type TranscriptToolCall } from "@/lib/sessions/transcript";
import { RunSectionView } from "./run-section";

let root: Root;
let container: HTMLDivElement;

beforeEach(() => {
  vi.stubGlobal("IS_REACT_ACT_ENVIRONMENT", true);
  vi.stubGlobal("ResizeObserver", class { observe() {} disconnect() {} });
  container = document.createElement("div");
  document.body.append(container);
  root = createRoot(container);
});

afterEach(async () => {
  await act(async () => root.unmount());
  container.remove();
  vi.restoreAllMocks();
  vi.unstubAllGlobals();
});

const read = (callId: string, over: Partial<TranscriptToolCall> = {}): TranscriptToolCall => ({
  callId, toolId: "env.read_file", toolName: "read_file", status: "succeeded", isError: false,
  argumentsJson: '{"path":"/w/a.ts"}', output: "contents",
  display: { group: "explore", verb: "Read", target: "/w/a.ts" },
  startedAtMs: 1_700_000_000_000, finishedAtMs: 1_700_000_000_340, durationMs: 340, outputBytes: 412,
  ...over,
});

function finished(status: "completed" | "failed" = "failed"): RunSection {
  const entries: TranscriptEntry[] = [
    { kind: "message", key: "ask", role: "user", text: "Fix the test", runId: "r1" },
    { kind: "reasoning", key: "think", text: "**Look at the reaper**", runId: "r1" },
    { kind: "tool-group", key: "batch", runId: "r1", status: "completedWithErrors", calls: [
      read("c1"),
      read("c2", { toolId: "env.run_process", toolName: "exec_command", status: "failed", isError: true, error: "exit 101",
        display: { group: "execute", verb: "Run", target: "cargo clippy" } }),
    ] },
    { kind: "message", key: "note", role: "assistant", text: "Interim progress note.", runId: "r1" },
    { kind: "message", key: "reply", role: "assistant", text: "All fixed.", runId: "r1" },
    { kind: "run-summary", key: "done", runId: "r1", status, usageComplete: true, durationMs: 38_000,
      contextTokens: 44_000, usage: { inputTokens: 10_000, outputTokens: 2_000, modelCalls: 3 },
      ...(status === "failed" ? { error: "retries exhausted" } : {}) },
  ];
  return sectionsByRun(entries, null)[0] as RunSection;
}

async function render(section: RunSection, options: {
  activeRun?: ActiveRun | null; collapse?: boolean; stats?: boolean;
} = {}) {
  await act(async () => root.render(<RunSectionView
    section={section}
    activeRun={options.activeRun ?? null}
    showRunStatistics={options.stats ?? true}
    collapseCompletedRuns={options.collapse ?? true}
  />));
}
const STRIP = 'button[aria-label$="this run\'s activity"]';
const strip = () => container.querySelector<HTMLButtonElement>(STRIP)!;

it("keeps the recorded final answer visible when trailing reasoning is collapsed", async () => {
  const entries: TranscriptEntry[] = [
    { kind: "message", key: "input", role: "user", text: "super", runId: "r1" },
    { kind: "message", key: "answer", role: "assistant", text: "Awesome!", runId: "r1", contentRef: "sha256:answer" },
    { kind: "reasoning", key: "reasoning", text: "Keep it light.", runId: "r1" },
    { kind: "run-summary", key: "done", runId: "r1", status: "completed", usageComplete: true, outputContentRef: "sha256:answer" },
  ];
  await render(sectionsByRun(entries, null)[0] as RunSection);
  expect(strip().getAttribute("aria-expanded")).toBe("false");
  expect(container.textContent).toContain("Awesome!");
  expect(container.textContent).not.toContain("Keep it light.");
});

it("offers copy only on the final reply, including when activity is expanded", async () => {
  await render(finished("completed"), { collapse: false });
  const buttons = container.querySelectorAll('[aria-label="Copy reply"]');
  expect(buttons).toHaveLength(1);
  expect(buttons[0]!.closest('[data-slot="message"]')?.textContent).toBe("All fixed.");
  await render({ kind: "run", key: "live", live: true, work: [
    { kind: "message", key: "progress", role: "assistant", text: "Working…" },
  ] });
  expect(container.querySelector('[aria-label="Copy reply"]')).toBeNull();
});

it("names the provider when it rejected the run's request", async () => {
  const section = finished();
  section.summary = { ...section.summary!, failureKind: "requestRejected", error: "prompt is too long" };
  await render(section);
  expect(container.textContent).toContain("The provider rejected the request: prompt is too long");
  expect(container.textContent).not.toContain("Run failed");
});

it("folds a finished run behind one strip that names the outcome, keeps the reply visible, and mounts nothing inside", async () => {
  await render(finished());
  expect(container.textContent).toContain("Fix the test");
  expect(container.textContent).toContain("All fixed.");
  expect(strip().textContent).toContain("Failed after 38s");
  expect(strip().textContent).toContain("2 tool calls");
  expect(strip().textContent).not.toContain("1 failed");
  expect(strip().querySelector(".text-destructive")?.textContent).toBe("Failed after 38s");
  expect(container.textContent).toContain("Run failed: retries exhausted");
  expect(container.textContent).not.toContain("Interim progress note.");
  expect(container.textContent).not.toContain("cargo clippy");
  // Folded: the statistics sit on the strip, shown from medium widths up.
  const triggers = container.querySelectorAll('[aria-label="Run statistics"]');
  expect(triggers).toHaveLength(1);
  expect(triggers[0]!.className).toContain("md:inline-flex");
  expect(strip().parentElement).toBe(triggers[0]!.parentElement);
});

it("opens on click, then reveals a row's details with the meta line, and follows the preference when it changes", async () => {
  await render(finished("completed"));
  expect(strip().textContent).toContain("Worked for 38s");
  await act(async () => strip().click());
  expect(container.textContent).toContain("Interim progress note.");
  expect(container.textContent).toContain("Thinking");
  // Opened: a second copy leads the work for narrow screens only.
  const opened = container.querySelector('.border-t')!;
  expect(opened.firstElementChild?.textContent).toBe("Context 44k·Usage 12k");
  expect(opened.firstElementChild?.className).toContain("md:hidden");
  expect(container.querySelectorAll('[aria-label="Run statistics"]')).toHaveLength(2);
  expect(container.textContent).toContain("cargo clippy");
  expect(container.textContent).not.toContain("exit 101");
  expect(container.textContent).not.toContain("contents");

  const row = container.querySelector<HTMLButtonElement>('button[aria-label="Read /w/a.ts"]')!;
  await act(async () => row.click());
  expect(container.textContent).toContain("contents");
  const meta = container.querySelector('[aria-label="Call details"]')!.textContent;
  expect(meta).toContain("read_file");
  expect(meta).toContain("c1");
  expect(meta).toContain("0.3s");
  expect(meta).toContain("412 B");
  expect(meta).toMatch(/started \d\d:\d\d:\d\d\.\d\d\d/);

  const command = container.querySelector<HTMLButtonElement>('button[aria-label="Run cargo clippy"]')!;
  expect(command.parentElement!.parentElement!.className).not.toContain("bg-destructive");
  const failedLabel = command.parentElement!.querySelector("span.text-amber-700")!;
  expect(failedLabel.textContent).toBe("failed");
  expect(failedLabel.className).toContain("dark:text-amber-300");
  expect(failedLabel.parentElement!.className).toContain("text-muted-foreground");
  const failedIcon = command.parentElement!.querySelector('svg[aria-label="Failed"]')!;
  expect(failedIcon.getAttribute("class")).toContain("text-amber-700 dark:text-amber-300");
  await act(async () => command.click());
  expect(container.textContent).toContain("exit 101");
  expect(container.querySelector('pre[class*="border-destructive"]')).toBeNull();

  await act(async () => strip().click());
  expect(container.textContent).not.toContain("cargo clippy");
  await render(finished("completed"), { collapse: false });
  expect(container.textContent).toContain("cargo clippy");
  await render(finished("completed"), { collapse: true });
  expect(container.textContent).not.toContain("cargo clippy");
});

it.each(["env.read_file", "env.run_process", "env.job_run"])(
  "omits the failure badge when the run's only call is %s", async (toolId) => {
    const section = finished("completed");
    section.work = [{ kind: "tool-group", key: "batch", status: "completedWithErrors", calls: [
      read("only", { toolId, toolName: "custom_name", status: "failed", isError: true }),
    ] }];
    await render(section);
    expect(strip().textContent).toContain("Worked for 38s");
    expect(strip().textContent).toContain("1 tool call");
    expect(strip().textContent).not.toContain("failed");
    expect(strip().querySelector(".text-destructive")).toBeNull();
  },
);

it("counts only other tool failures in a mixed run's badge", async () => {
  const section = finished("completed");
  const batch = section.work.find((entry) => entry.kind === "tool-group")!;
  batch.calls.push(read("send", {
    toolId: "channel.send", toolName: "send_message", status: "failed", isError: true,
    error: "Delivery failed", display: { group: "other", verb: "Send", target: "Alice" },
  }));
  await render(section);
  expect(strip().textContent).toContain("3 tool calls");
  expect(strip().querySelector(".text-destructive")?.textContent).toBe("1 failed");
  await act(async () => strip().click());
  expect(container.textContent).toContain("Delivery failed");
  const send = container.querySelector<HTMLButtonElement>('button[aria-label="Send Alice"]')!;
  expect(send.parentElement!.parentElement!.className).toContain("bg-destructive");
});

it("drops the statistics from the strip and the opened run when the preference is off", async () => {
  await render(finished("completed"), { stats: false });
  expect(container.querySelector('[aria-label="Run statistics"]')).toBeNull();
  expect(strip().textContent).toContain("Worked for 38s");
  await act(async () => strip().click());
  expect(container.querySelector('[aria-label="Run statistics"]')).toBeNull();
  expect(container.textContent).toContain("cargo clippy");
});

it("streams a live run open with a status row instead of a strip", async () => {
  const entries: TranscriptEntry[] = [
    { kind: "message", key: "ask", role: "user", text: "Retry", runId: "r2" },
    { kind: "tool-group", key: "batch", runId: "r2", status: "running", calls: [read("c1", { status: "running", finishedAtMs: undefined, durationMs: undefined })] },
  ];
  const activeRun: ActiveRun = { runId: "r2", label: "running tools", cancelling: false, startedAtMs: Date.now() - 41_000 };
  const section = sectionsByRun(entries, activeRun)[0] as RunSection;
  await render(section, { activeRun });
  expect(container.querySelector(STRIP)).toBeNull();
  expect(container.querySelector('button[aria-label="Read /w/a.ts"]')).not.toBeNull();
  expect(container.textContent).toContain("Read");
  const status = container.querySelector('[role="status"]')!;
  expect(status.textContent).toContain("running tools…");
  expect(status.textContent).toMatch(/4\ds$/);
});

it("shows run activity on send and switches to thinking when the server starts generation", async () => {
  const submission: LocalSubmission = { id: "local", kind: "run", text: "Try again", runId: null, queued: false };
  const state = emptyTranscript();
  const section = projectSubmissions(state, [submission]).sections[0] as RunSection;
  await render(section);
  const status = container.querySelector('[role="status"]');
  expect(status?.textContent).toBe("starting…");

  const event = (seq: number, kind: SessionEvent["kind"]): SessionEvent => ({
    sessionId: "s1", cursor: { seq }, observedAtMs: Date.now(), joins: {}, kind,
  });
  const started = applyEvents(state, [
    event(1, { type: "runAccepted", runId: "r1", submissionId: "local", source: { type: "input", entries: [] } }),
    event(2, { type: "runStarted", runId: "r1" }),
    event(3, { type: "turnGenerationRequested", runId: "r1", turnId: "t1" }),
  ]);
  const live = projectSubmissions(started, [submission]).sections[0] as RunSection;
  expect(live.key).toBe(section.key);
  await render(live, { activeRun: started.activeRun });
  expect(container.querySelector('[role="status"]')).toBe(status);
  expect(status?.textContent).toContain("thinking…");
  expect(container.textContent).toContain("Try again");
});

it("shows a run that did no tool work as one quiet line with its statistics and no strip", async () => {
  const entries: TranscriptEntry[] = [
    { kind: "message", key: "ask", role: "user", text: "Hi", runId: "r3" },
    { kind: "message", key: "reply", role: "assistant", text: "Hello!", runId: "r3" },
    { kind: "run-summary", key: "done", runId: "r3", status: "completed", usageComplete: true, durationMs: 2_000, contextTokens: 900 },
  ];
  const section = sectionsByRun(entries, null)[0] as RunSection;
  await render(section);
  expect(container.textContent).toContain("Hi");
  expect(container.textContent).toContain("Hello!");
  expect(container.textContent).toContain("2.0s");
  expect(container.textContent).toContain("Context 900");
  expect(container.querySelector(STRIP)).toBeNull();

  await render(section, { stats: false });
  expect(container.textContent).toBe("HiHello!");
  expect(container.firstElementChild?.children).toHaveLength(2);

  await render(section, { stats: true });
  expect(container.textContent).toContain("2.0s");
  expect(container.textContent).toContain("Context 900");
});

it("coalesces consecutive context updates into one row of chips inside the work", async () => {
  const entries: TranscriptEntry[] = [
    { kind: "message", key: "ask", role: "user", text: "Go", runId: "r4" },
    { kind: "system", key: "cat-1", text: "Sub-agent catalog", superseded: true },
    { kind: "system", key: "cat-2", text: "Sub-agent catalog (updated)" },
    { kind: "tool-group", key: "batch", runId: "r4", status: "succeeded", calls: [read("c1")] },
    { kind: "run-summary", key: "done", runId: "r4", status: "completed", usageComplete: true },
  ];
  await render(sectionsByRun(entries, null)[0] as RunSection, { collapse: false });
  const chips = container.querySelectorAll('[aria-label="Context updates"]');
  expect(chips).toHaveLength(1);
  expect(chips[0]!.children).toHaveLength(2);
  expect(chips[0]!.children[0]!.className).toContain("opacity-50");
});


it("keeps the code activity icon on a folded run and its row when expanded", async () => {
  const section = finished("completed");
  section.work = [{ kind: "tool-group", key: "code-batch", status: "succeeded", calls: [read("code-1", {
    toolName: "code_execute", argumentsJson: '{"code":"text(1)"}',
    display: { group: "code", verb: "Run code", target: "JavaScript", detail: "1 line" },
  })] }];
  await render(section);
  expect(strip().querySelector("[data-icon-role=CodeToolIcon]")).not.toBeNull();
  expect(strip().innerHTML).toContain("text-fuchsia-700");
  await act(async () => strip().click());
  expect(container.textContent).toContain("Run codeJavaScript1 line");
  expect(container.querySelector('button[aria-label="Run code JavaScript"] [data-icon-role=CodeToolIcon]')).not.toBeNull();
});
