// @vitest-environment jsdom
import { afterEach, expect, it, vi } from "vitest";
import { ApiError } from "@/api";
import { SETTINGS, settings } from "@/lib/settings";
import { newSessionDraftKey, sessionDraftKey } from "./draft";
import { firstMessageRetry, startWithMessage } from "./first-send";

const post = vi.hoisted(() => vi.fn());
vi.mock("@/api", async (original) => ({ ...await original<typeof import("@/api")>(), api: post }));

const draft = newSessionDraftKey("universe", "author");
const session = sessionDraftKey("universe", "created");
const setup = { profile: { kind: "named", profileId: "writer" } } as const;
const message = { text: "Review the release notes", attachments: [] };
const start = () => startWithMessage("universe", draft, setup, message);

afterEach(async () => {
  await settings.flush();
  localStorage.clear();
  post.mockReset();
});

it("keeps the draft after a lost creation response, rejoining the same session on retry", async () => {
  void settings.set(SETTINGS.composerDraft(draft), message.text);
  await settings.set(SETTINGS.newSessionSetup(draft), { profileId: "writer", inline: null, external: false, agent: null });
  await settings.set(SETTINGS.composerRunChoice(draft), { reasoningEffort: "low" });
  post.mockRejectedValueOnce(new Error("Offline"))
    .mockResolvedValueOnce({ id: "created" })
    .mockResolvedValueOnce({ run: { id: "first" } });
  await expect(start()).rejects.toThrow("Offline");
  expect(settings.get(SETTINGS.composerDraft(draft))).toBe(message.text);
  expect(settings.get(SETTINGS.newSessionSetup(draft)).profileId).toBe("writer");
  await start();
  expect(post.mock.calls[0]).toEqual(post.mock.calls[1]);
  expect(post.mock.calls[2]![2].submissionId).toBe(post.mock.calls[0]![2].submissionId);
  expect(settings.get(SETTINGS.composerDraft(draft))).toBe("");
  expect(settings.get(SETTINGS.newSessionSetup(draft)).profileId).toBeNull();
  expect(settings.get(SETTINGS.firstSend(draft))).toBeNull();
  expect(settings.get(SETTINGS.composerRunChoice(session))).toEqual({ reasoningEffort: "low" });
  expect(settings.get(SETTINGS.composerRunChoice(draft))).toEqual({});
});

it("reuses the creation key when a restored setup has a different field order", async () => {
  post.mockRejectedValueOnce(new Error("Offline"))
    .mockResolvedValueOnce({ id: "created" })
    .mockResolvedValueOnce({ run: { id: "first" } });
  const config = { maxTurns: 3 };
  const instructions = { type: "text", text: "Be brief." } as const;
  await expect(startWithMessage("universe", draft, {
    profile: { kind: "inline", profile: { instructions, config } },
  }, message)).rejects.toThrow("Offline");
  await startWithMessage("universe", draft, {
    profile: { kind: "inline", profile: { config, instructions } },
  }, message);
  expect(post.mock.calls[1]![2].submissionId).toBe(post.mock.calls[0]![2].submissionId);
});

it("follows pending admission and delivery with one key, even for attachment-only input", async () => {
  const pending = new ApiError(409, { kind: "operationPending" });
  const file = { name: "photo.png", blobRef: "sha256:" + "3".repeat(64), kind: "image", mime: "image/png" } as const;
  post.mockRejectedValueOnce(pending).mockResolvedValueOnce({ id: "created" })
    .mockRejectedValueOnce(pending).mockResolvedValueOnce({ run: { id: "first" } });
  await startWithMessage("universe", draft, setup, { text: "", attachments: [{ ...file, size: 256 }] });
  const id = post.mock.calls[0]![2].submissionId;
  expect(post.mock.calls.map((call) => call[2].submissionId)).toEqual([id, id, id, id]);
  expect(post.mock.calls[3]![2].attachments).toEqual([file]);
});

it("rotates the key for changed intent and only retries an identical first message", async () => {
  post.mockRejectedValueOnce(new Error("Offline"))
    .mockResolvedValueOnce({ id: "created" })
    .mockRejectedValueOnce(new Error("Response lost"));
  await expect(start()).rejects.toThrow("Offline");
  await startWithMessage("universe", draft, { profile: { kind: "inline", profile: {} } }, message);
  const secondId = post.mock.calls[1]![2].submissionId;
  expect(secondId).not.toBe(post.mock.calls[0]![2].submissionId);
  expect(firstMessageRetry(session, message)).toBe(secondId);
  expect(firstMessageRetry(session, { ...message, text: "Amended" })).toBeUndefined();
  expect(firstMessageRetry(session, { ...message, options: { reasoningEffort: "high" } })).toBeUndefined();
});

it("does not clear another tab’s newer draft", async () => {
  void settings.set(SETTINGS.composerDraft(draft), message.text);
  post.mockImplementationOnce(async () => {
    await settings.set(SETTINGS.composerRunChoice(draft), { model: "another" });
    return { id: "created" };
  }).mockResolvedValueOnce({ run: { id: "first" } });
  await start();
  expect(settings.get(SETTINGS.composerDraft(draft))).toBe(message.text);
  expect(settings.get(SETTINGS.composerRunChoice(draft))).toEqual({ model: "another" });
});

it("validates before creation and separates users, universes and real sessions", async () => {
  expect(draft).not.toBe(newSessionDraftKey("universe", "other"));
  expect(draft).not.toBe(newSessionDraftKey("other", "author"));
  expect(draft).not.toBe(sessionDraftKey("universe", "author"));
  await expect(startWithMessage("universe", draft, setup, { text: " ", attachments: [] })).rejects.toThrow();
  expect(post).not.toHaveBeenCalled();
});
