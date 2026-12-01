import { createElement } from "react";
import { renderToStaticMarkup, renderToString } from "react-dom/server";
import { describe, expect, it } from "vitest";
import type { SessionEvent, SessionItem } from "@/api";
import { applyEvents, emptyTranscript, type TranscriptToolCall, type TranscriptToolGroup } from "@/lib/sessions/transcript";
import {
  ToolGroupTrace,
  TranscriptLinksContext,
  batchTitle,
  shortenTarget,
  subagentSessionId,
  type TranscriptLinks,
} from "./tool-trace";

const call = (over: Partial<TranscriptToolCall> = {}): TranscriptToolCall => ({
  callId: "call-1", toolName: "read_file", status: "succeeded", isError: false, ...over,
});
const group = (calls: TranscriptToolCall[], status: TranscriptToolGroup["status"] = "succeeded"): TranscriptToolGroup =>
  ({ kind: "tool-group", key: "batch", status, calls });
const render = (entry: TranscriptToolGroup, links?: TranscriptLinks) => {
  const trace = createElement(ToolGroupTrace, { group: entry });
  return renderToStaticMarkup(links ? createElement(TranscriptLinksContext.Provider, { value: links }, trace) : trace);
};
const text = (html: string) => html.replace(/<[^>]+>/g, " ").replace(/\s+/g, " ").trim();

describe("tool trace names", () => {
  it.each(["exec_command", "Bash", "run_process"])("renders the recorded name %s for the same builtin", (toolName) => {
    const html = renderToString(createElement(ToolGroupTrace, {
      group: group([call({ toolId: "env.run_process", toolName })]),
    }));
    expect(html).toContain(toolName);
    expect(html).not.toContain("env.run_process");
  });
});

describe("step rows", () => {
  it("shows an external command's failed result with its activity and duration", () => {
    const command = "cargo test --workspace --locked";
    const committed = (seq: number, entry: Omit<SessionItem, "content" | "source">): SessionEvent => ({
      sessionId: "session", cursor: { seq }, observedAtMs: seq, joins: { runId: "run" },
      kind: { type: "externalEntriesCommitted", entries: [{
        ...entry, content: { blobRef: `sha256:${entry.id}`, mime: "text/plain", providerKind: null },
        source: { type: "externalAgent", runId: "run" },
      }] },
    });
    const step = (status: "running" | "failed", durationMs?: number) => ({
      summary: { group: "execute" as const, verb: "Run", target: command },
      toolName: command, status, isError: status === "failed", ...(durationMs ? { durationMs } : {}),
    });
    const state = applyEvents(emptyTranscript(), [
      committed(1, { id: "i-1-call", providerItemId: "c1", kind: { type: "toolCall", callId: "i-1-call", name: command },
        text: '{"cwd":"/workspace"}', display: step("running") }),
      committed(2, { id: "i-1-result", providerItemId: "c1", kind: { type: "toolResult", callId: "i-1-call", isError: true },
        text: "exit 1", display: step("failed", 1200) }),
    ]);
    const entry = state.entries[0];
    if (entry?.kind !== "tool-group") throw new Error("Expected a tool group");
    const html = render(entry);
    expect(text(html)).toBe(`Run ${command} failed · 1.2s`);
    expect(html).toContain('data-icon-role="ExecuteToolIcon"');
    expect(html).toContain("text-blue-700");
    expect(html).toContain('class="text-amber-700 dark:text-amber-300">failed</span>');
    expect(html).not.toContain("destructive");
  });

  it("shows an unclassified external title once without appending its working directory", () => {
    const html = render(group([call({
      external: true, toolName: "Inspect the workspace", argumentsJson: '{"cwd":"/workspace"}',
    })]));
    expect(text(html)).toBe("Inspect the workspace");
  });

  it("gives code orchestration a distinct icon and color without showing the source", () => {
    const html = render(group([call({
      toolName: "code_execute", argumentsJson: '{"code":"text(secret)"}',
      display: { group: "code", verb: "Run code", target: "JavaScript", detail: "1 line" },
    })]));
    expect(text(html)).toBe("Run code JavaScript 1 line");
    expect(html).toContain('data-icon-role="CodeToolIcon"');
    expect(html).toContain("text-fuchsia-700");
    expect(html).not.toContain("secret");
  });

  it("renders a finished call as one quiet row: verb, target, duration, and no badge", () => {
    const html = render(group([call({
      display: { group: "explore", verb: "Read", target: "/workspace/notes.md" }, durationMs: 340,
    })]));
    expect(text(html)).toBe("Read /workspace/notes.md 0.3s");
    expect(html).not.toMatch(/Done|Completed|Succeeded/);
  });

  it("marks a failed call with its first error line while the details stay closed", () => {
    const html = render(group([call({
      toolId: "channel.send", status: "failed", isError: true, error: "Delivery failed\nconnection reset",
      display: { group: "other", verb: "Send", target: "Alice" }, durationMs: 12_000,
    })], "completedWithErrors"));
    expect(text(html)).toBe("Send Alice failed · 12s Delivery failed");
    expect(html).toContain("text-destructive");
    expect(html).toContain("bg-destructive/5");
    expect(html).not.toContain("connection reset");
  });

  it.each(["env.read_file", "env.run_process", "env.job_run"])(
    "gives a failed %s call an amber status with details closed", (toolId) => {
      const html = render(group([call({
        toolId, status: "failed", isError: true, error: "exit 101\nerror: unused variable",
        display: { group: "execute", verb: "Run", target: "cargo clippy" }, durationMs: 12_000,
      })], "completedWithErrors"));
      expect(text(html)).toBe("Run cargo clippy failed · 12s");
      expect(html).toContain('class="text-amber-700 dark:text-amber-300">failed</span>');
      expect(html).not.toContain("destructive");
      expect(html).toContain('data-icon-role="FailedIcon"');
      expect(html).not.toContain("exit 101");
    },
  );

  it("shows environment batch failures in amber", () => {
    const calls = ["env.run_process", "env.job_read"].map((toolId, index) => call({
      callId: `c${index}`, toolId, status: "failed", isError: true,
    }));
    const html = render(group(calls, "completedWithErrors"));
    expect(text(html)).toContain("2 failed");
    expect(html).toContain("text-amber-700 dark:text-amber-300");
    expect(html).not.toContain("destructive");
    expect(html).toContain('data-icon-role="FailedIcon"');
  });

  it("emphasizes a mixed batch when an external tool fails", () => {
    const html = render(group([
      call({ toolId: "env.run_process", status: "failed", isError: true }),
      call({ callId: "external", toolId: "channel.send", status: "failed", isError: true }),
    ], "completedWithErrors"));
    expect(text(html)).toContain("2 failed");
    expect(html).toContain("text-destructive");
    expect(html).toContain('data-icon-role="FailedIcon"');
  });

  it("shows cancelled and waiting states without inventing a duration", () => {
    expect(text(render(group([call({ status: "cancelled", display: { group: "execute", verb: "Run", target: "sleep 9" } })], "cancelled"))))
      .toBe("Run sleep 9 cancelled");
    expect(text(render(group([call({ status: "running", display: { group: "agent", verb: "Await", target: "promise_3" } })], "waiting"))))
      .toBe("Await promise_3 waiting");
  });

  it("names a batch from its rows and counts its failures", () => {
    const reads = [1, 2, 3].map((index) => call({
      callId: `c${index}`, display: { group: "explore", verb: "Read", target: `/w/${index}.ts` }, startedAtMs: 100, finishedAtMs: 100 + index * 100,
    }));
    const html = render(group(reads));
    expect(text(html)).toContain("Read 3 files 0.3s");
    expect(html).not.toMatch(/Done/);
    expect(batchTitle([call({ display: { group: "explore", verb: "Read" } }), call({ display: { group: "execute", verb: "Run" } })])).toBe("2 tool calls");
    expect(batchTitle([call({ display: { group: "mcp", verb: "stripe" } }), call({ display: { group: "mcp", verb: "stripe" } })])).toBe("stripe × 2");

    const mixed = render(group([reads[0]!, call({ callId: "bad", status: "failed", isError: true, display: { group: "explore", verb: "Read" } })], "completedWithErrors"));
    expect(text(mixed)).toContain("Read 2 files 1 failed");
  });

  it("names peer bots on emit rows and shows self-emits as such", () => {
    const links: TranscriptLinks = { botName: (id) => ({ escalations: "Escalations" })[id] };
    const peer = render(group([call({
      toolName: "bot_emit", argumentsJson: '{"to":"escalations","kind":"bug.confirmed"}',
      display: { group: "bot", verb: "Emit", target: "to escalations", detail: "bug.confirmed · reply requested" },
    })]), links);
    expect(text(peer)).toBe("Emit to Escalations bug.confirmed · reply requested");
    const self = render(group([call({
      toolName: "bot_emit", display: { group: "bot", verb: "Emit", target: "to self", detail: "research.followup" },
    })]), links);
    expect(text(self)).toBe("Emit to self research.followup");
  });

  it("links a delegate row to the child session named in the result envelope", () => {
    const html = render(group([call({
      toolName: "agent_run", output: '{"agent":"reviewer","session_id":"child-7","status":"completed"}',
      display: { group: "agent", verb: "Delegate", target: "reviewer", detail: "Review the diff" },
    })]), { sessionHref: (id) => `/u/acme/sessions/${id}` });
    expect(html).toContain('href="/u/acme/sessions/child-7"');
    expect(text(html)).toContain("open session");
    expect(subagentSessionId('{"sessionId":"x"}')).toBe("x");
    expect(subagentSessionId("not json")).toBeNull();
    expect(subagentSessionId('{"promise":"promise_3"}')).toBeNull();
  });

  it("shortens long environment paths on the row and keeps the full path as the title", () => {
    const full = "/Users/lukas/dev/lightspeed/.lightspeed-dev/envd/workspace/agent_node_demo.js";
    expect(shortenTarget(full)).toBe("…/lightspeed/.lightspeed-dev/envd/workspace/agent_node_demo.js");
    expect(shortenTarget("/short/path.ts")).toBe("/short/path.ts");
    expect(shortenTarget("x".repeat(80))).toBe("x".repeat(80));
    const html = render(group([call({ display: { group: "explore", verb: "Read", target: full } })]));
    expect(html).toContain(`title="${full}"`);
    expect(text(html)).toBe("Read …/lightspeed/.lightspeed-dev/envd/workspace/agent_node_demo.js");
  });

  it("labels a call whose start is outside the loaded window", () => {
    const html = render(group([call({ toolName: "Tool activity (continued)", status: "running", continuation: true })], "running"));
    expect(text(html)).toBe("Tool activity started before the loaded history");
  });
});
