import { expect, it } from "vitest";
import type { SessionDraftItemView } from "@lightspeed-ai/sdk";
import type { SessionEvent } from "@/api";
import { consumeFollow, withFollowDrafts } from "./follow";
import { applyEvents, emptyTranscript } from "./transcript";

const head = {seq: 2};
const key = { generation: "attempt1", runId:"run_1", turnId:"turn_1", itemId:"m" };
const snapshot = { head, revision:1, items:[{ ...key,kind:"assistant",text:"Hé",startOffset:0,endOffset:3 }] };
function stream(frames: [string, unknown][]) {
  return new Response(frames.map(([event, params]) =>
    `event: session/follow/${event}\ndata: ${JSON.stringify(params)}\n\n`).join("")).body!;
}

it("applies byte ranges and replaces drafts when a message commits", async () => {
  const output: string[][] = [];
  const heads: number[] = [];
  await consumeFollow(stream([["snapshot", snapshot], ["delta", {
    head,fromRevision:1,revision:2,changes:[{...key,type:"append",fromOffset:3,text:"llo",startOffset:1,endOffset:6}]
  }], ["events",{events:[{cursor:{seq:3}}],through:{seq:3}}], ["delta",{
    head:{seq:3},fromRevision:2,revision:3,changes:[{...key,type:"remove"}]
  }]]), 2, () => { throw new Error("unexpected read"); }, (_, head) => heads.push(head),
    drafts => { output.push(withFollowDrafts(emptyTranscript(), drafts).entries.map(d => "text" in d ? d.text : "")); });
  expect(output).toEqual([["Hé"],["…éllo"],[]]);
  expect(heads).toEqual([3]);
});

it("detects a missed revision before adding its text", async () => {
  const body = stream([["snapshot", snapshot], ["delta",{head,fromRevision:2,revision:3,changes:[]}]]);
  await expect(consumeFollow(body, 2, () => {throw new Error();}, () => {}, () => {})).rejects.toThrow("out of date");
});

it("restores the whole draft across same-revision snapshot hydration frames", async () => {
  const prefix = "é".repeat(32_768);
  const end = 65_536;
  const frames: [string,unknown][] = [["snapshot",{head,revision:7,items:[{...key,kind:"assistant",text:prefix,startOffset:0,endOffset:end}]}],
    ["delta",{head,fromRevision:7,revision:7,changes:[{...key,type:"append",text:prefix,startOffset:0,fromOffset:end,endOffset:end*2}]}]];
  let latest: string | undefined;
  await consumeFollow(stream(frames), 2, () => {throw new Error();}, () => {}, drafts => {
    latest = drafts[0]?.text;
  });
  expect(latest).toBe(prefix + prefix);
});

it("folds each ACP tool draft into its original row as output arrives and commits", () => {
  const runId = "run_1";
  const call = (seq: number, title: string): SessionEvent => ({
    sessionId: "session", joins: { runId }, cursor: { seq }, observedAtMs: seq,
    kind: { type: "externalTranscriptItemCommitted", item: {
      kind: "toolCall", itemId: `instance-${seq}-call`, nativeId: `native-${seq}`, title, textTruncated: false,
    } },
  });
  const draft = (seq: number, text: string): SessionDraftItemView => ({
    kind: "tool", itemId: `instance-${seq}-result`, generation: "instance", runId,
    startOffset: 0, endOffset: text.length, text,
  });
  const state = applyEvents(emptyTranscript(), [call(1, "Build A"), call(2, "Build B")], "external");
  const title = draft(1, "Build A");
  const output = draft(2, "Compiling B");
  expect(withFollowDrafts(state, [output, title]).entries).toMatchObject([
    { key: "instance-1-call", calls: [{ toolName: "Build A" }] },
    { key: "instance-2-call", calls: [{ toolName: "Build B", output: "Compiling B" }] },
  ]);
  expect(withFollowDrafts(state, [output, title]).entries[0]).toBe(state.entries[0]);
  expect(state.entries[1]).not.toHaveProperty("calls.0.output");
  const result: SessionEvent = {
    ...call(3, "Build B"),
    kind: { type: "externalTranscriptItemCommitted", item: {
      kind: "toolResult", itemId: output.itemId, nativeId: "native-2",
      status: "failed", text: "Build B failed", textTruncated: false, durationMs: 1200,
    } },
  };
  const committed = applyEvents(state, [result], "external");
  expect(withFollowDrafts(committed, [title]).entries).toMatchObject([
    { key: "instance-1-call", calls: [{ toolName: "Build A", status: "running" }] },
    { key: "instance-2-call", calls: [{ status: "failed", output: "Build B failed", durationMs: 1200 }] },
  ]);
  expect(withFollowDrafts(emptyTranscript(), [output]).entries).toMatchObject([
    { kind: "tool-group", runId, calls: [{ status: "running", output: "Compiling B" }] },
  ]);
  const resultOnly = applyEvents(emptyTranscript(), [result], "external");
  expect(withFollowDrafts(resultOnly, [output]).entries).toEqual(resultOnly.entries);
});
