import { expect, it } from "vitest";
import { consumeFollow } from "./follow";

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
    drafts => { output.push(drafts.map(d => "text" in d ? d.text : "")); });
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
    latest = drafts[0]?.kind === "message" ? drafts[0].text : undefined;
  });
  expect(latest).toBe(prefix + prefix);
});
