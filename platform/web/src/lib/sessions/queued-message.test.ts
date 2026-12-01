import { expect, it, vi } from "vitest";
import type { InputItem, RunView } from "@lightspeed-ai/sdk";
import { BlobTooLarge } from "@/lib/blob-preview";
import { queuedMessage, undeliveredMessage } from "./queued-message";

const run = (items: InputItem[]): RunView => ({ id: "queued", status: "queued", source: { type: "input", items } });
const media = { type: "media" as const, blobRef: `sha256:${"b".repeat(64)}`, mime: "image/png", kind: "image" as const, name: "image.png" };

it("loads full referenced text and keeps attachments", async () => {
  const text = "long input ".repeat(1000);
  const load = vi.fn().mockResolvedValue(text);
  expect(await queuedMessage(run([media, { type: "textRef", blobRef: "text" }]), load)).toEqual({
    text, attachments: [{ blobRef: media.blobRef, mime: media.mime, kind: media.kind, name: media.name, size: 0 }],
  });
  expect(load).toHaveBeenCalledWith("text");
});

it("supports attachment-only messages without synthesizing text", async () => {
  const message = await queuedMessage(run([media]), vi.fn());
  expect(message.text).toBe("");
  expect(message.attachments).toHaveLength(1);
});

it.each<{ items: InputItem[] }>([
  { items: [] },
  { items: [{ type: "text", text: " ".repeat(5) }] },
  { items: [{ type: "text", text: "x".repeat(100_001) }] },
  { items: [{ ...media, kind: "audio", mime: "audio/mpeg" }] },
  { items: [{ type: "text", text: "supported" }, { type: "catalog", title: "catalog", text: "must not be dropped" }] },
])("rejects unsupported input before cancellation: %#", async ({ items }) => {
  await expect(queuedMessage(run(items), vi.fn())).rejects.toThrow("cannot be converted");
});

it("propagates a failed blob read before cancellation", async () => {
  await expect(queuedMessage(run([{ type: "textRef", blobRef: "missing" }]), async () => {
    throw new Error("Blob unavailable");
  })).rejects.toThrow("Blob unavailable");
});

it("refuses to convert a queued message too long to load", async () => {
  await expect(queuedMessage(run([{ type: "textRef", blobRef: "huge" }]), async () => {
    throw new BlobTooLarge(64 * 1024 ** 2);
  })).rejects.toThrow("too long to convert to steering");
});

it("reads an undelivered message back with its full text and attachments", async () => {
  const load = vi.fn().mockResolvedValue("long input");
  expect(await undeliveredMessage(run([media, { type: "text", text: "First" }, { type: "textRef", blobRef: "text" }]), load)).toEqual({
    text: "First\n\nlong input",
    attachments: [{ blobRef: media.blobRef, mime: media.mime, kind: media.kind, name: media.name, size: 0 }],
  });
  expect(load).toHaveBeenCalledWith("text");
});

it("leaves an undelivered message's size to the send, which the person can still edit", async () => {
  const message = await undeliveredMessage(run([{ type: "text", text: "x".repeat(100_001) }]), vi.fn());
  expect(message.text).toHaveLength(100_001);
});

it.each<{ items: InputItem[] }>([
  { items: [{ ...media, kind: "audio", mime: "audio/mpeg" }] },
  { items: [{ type: "text", text: "supported" }, { type: "catalog", title: "catalog", text: "must not be dropped" }] },
])("refuses undelivered input the composer cannot hold: %#", async ({ items }) => {
  await expect(undeliveredMessage(run(items), vi.fn())).rejects.toThrow("the composer cannot hold");
});

it("says when an undelivered message is too long to read back", async () => {
  await expect(undeliveredMessage(run([{ type: "textRef", blobRef: "huge" }]), async () => {
    throw new BlobTooLarge(64 * 1024 ** 2);
  })).rejects.toThrow("too long to put back in the composer");
});
