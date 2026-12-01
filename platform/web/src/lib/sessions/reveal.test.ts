import { describe, expect, it } from "vitest";
import { emptyTranscript } from "./transcript";
import { isFollowDraft, withFollowDrafts } from "./follow";
import { FADE_MS, Playhead, RevealStore, revealBoundary } from "./reveal";

const FRAME = 16;

/// Step frame by frame through `[from, to)` and return the last frame time.
function play(head: Playhead, live: boolean, from: number, to: number, onFrame?: (now: number) => void): number {
  let now = from;
  for (; now < to; now += FRAME) {
    head.step(live, now);
    onFrame?.(now);
  }
  return now;
}

describe("revealBoundary", () => {
  it("shows whole words, and the last one only when released", () => {
    expect(revealBoundary("Hello world", 3, true)).toBe(0);
    expect(revealBoundary("Hello world", 8, true)).toBe(6);
    expect(revealBoundary("Hello wor", 9, false)).toBe(6);
    expect(revealBoundary("Hello wor", 9, true)).toBe(9);
    expect(revealBoundary("Hello world\n", 40, false)).toBe(12);
  });

  it("reveals text without whitespace by character, never splitting a pair", () => {
    const cjk = "漢".repeat(40);
    expect(revealBoundary(cjk, 10, false)).toBe(0);
    expect(revealBoundary(cjk, 30, false)).toBe(30);
    const emoji = `${"x".repeat(30)}😀y`;
    expect(revealBoundary(emoji, 31, false)).toBe(30);
    expect(revealBoundary(emoji, 32, false)).toBe(32);
  });
});

describe("Playhead", () => {
  it("writes bursty drafts out in small steps and finishes the text", () => {
    const full = Array.from({ length: 150 }, (_, index) => `word${index} `).join("");
    const head = new Playhead("", 0);
    let arrived = 0;
    let largest = 0;
    let now = 0;
    while (arrived < full.length) {
      // One draft every 250 ms, a line at a time.
      arrived = Math.min(full.length, arrived + 90);
      head.accept(full.slice(0, arrived));
      let before = head.shown;
      now = play(head, true, now, now + 250, () => {
        expect(head.shown).toBeGreaterThanOrEqual(before);
        expect(head.shown).toBeLessThanOrEqual(arrived);
        largest = Math.max(largest, head.shown - before);
        before = head.shown;
      });
    }
    expect(largest).toBeGreaterThan(0);
    expect(largest).toBeLessThan(30);
    // It trails arrival but never falls far behind.
    expect(full.length - head.shown).toBeLessThan(180);
    play(head, false, now, now + 1500);
    expect(head.shown).toBe(full.length);
    expect(head.busy).toBe(false);
  });

  it("holds a half-arrived word, then shows it once the text goes quiet", () => {
    const text = "Reading the logs from last night and the lo";
    const head = new Playhead("", 0);
    head.accept(text);
    const now = play(head, true, 0, 380, () => {
      expect(head.shown).toBeLessThan(text.length);
      if (head.shown > 0) expect(text[head.shown - 1]).toBe(" ");
    });
    expect(head.busy).toBe(true);
    play(head, true, now, now + 1000);
    expect(head.shown).toBe(text.length);
  });

  it("keeps words new for the fade window, then settles", () => {
    const text = "One two three four five six seven eight nine ten ";
    const head = new Playhead("", 0);
    head.accept(text);
    let now = 0;
    while (head.shown < text.length) now = play(head, false, now, now + FRAME);
    expect(head.fresh).toBeLessThan(head.shown);
    expect(head.busy).toBe(true);
    play(head, false, now, now + FADE_MS + 2 * FRAME);
    expect(head.fresh).toBe(text.length);
    expect(head.busy).toBe(false);
  });

  it("shows at once what arrived while the page was not drawing", () => {
    const text = "word ".repeat(100);
    const head = new Playhead("", 0);
    head.accept(text);
    play(head, true, 0, 48);
    expect(head.shown).toBeLessThan(text.length);
    expect(head.step(true, 5000)).toBe(true);
    expect(head.shown).toBe(text.length);
    // Nothing fades: that text is not being written.
    expect(head.fresh).toBe(text.length);
    expect(head.busy).toBe(false);
  });

  it("shows a text whole when it stops continuing what is on screen", () => {
    const head = new Playhead("", 0);
    head.accept("First attempt at an answer ");
    play(head, true, 0, 200);
    expect(head.shown).toBeGreaterThan(0);
    head.accept("A different answer entirely");
    expect(head.shown).toBe("A different answer entirely".length);
    expect(head.busy).toBe(false);
  });
});

describe("RevealStore", () => {
  const slot = "run:assistant";

  it("starts a draft empty when it arrives live, complete when it was already there", () => {
    const store = new RevealStore();
    expect(store.open("draft-a", "Already here", { slot, live: true, arrived: false })!.shown).toBe(12);
    expect(store.open("draft-b", "Just arrived", { slot, live: true, arrived: true })!.shown).toBe(0);
  });

  it("shows history and replies that never streamed whole", () => {
    const store = new RevealStore();
    expect(store.open("m1", "No draft came first", { slot, live: false, arrived: true })).toBeNull();
    const draft = store.open("draft-a", "Hello wor", { slot, live: true, arrived: true })!;
    play(draft, true, 0, 350);
    expect(draft.shown).toBe(6);
    expect(store.open("old", "Hello world.", { slot, live: false, arrived: false })).toBeNull();
    expect(store.open("other", "Another message", { slot, live: false, arrived: true })).toBeNull();
    expect(store.open("m2", "Hello world.", { slot: "run:reasoning", live: false, arrived: true })).toBeNull();
  });

  it("hands a draft's playhead to the committed text that continues it", () => {
    const store = new RevealStore();
    const draft = store.open("draft-a", "Hello wor", { slot, live: true, arrived: true })!;
    // A second draft in the run with nothing on screen yet must not be taken.
    store.open("draft-b", "Next", { slot, live: true, arrived: true });
    const now = play(draft, true, 0, 350);
    expect(draft.shown).toBe(6);

    const committed = store.open("m1", "Hello world. Done.", { slot, live: false, arrived: true })!;
    expect(committed).toBe(draft);
    expect(committed.shown).toBe(6);
    // The same entry keeps it across a remount, until it is fully written.
    expect(store.open("m1", "Hello world. Done.", { slot, live: false, arrived: false })).toBe(committed);
    play(committed, false, now, now + 1500);
    expect(committed.shown).toBe("Hello world. Done.".length);
    store.close("m1");
    expect(store.open("m1", "Hello world. Done.", { slot, live: false, arrived: false })).toBeNull();
  });
});

it("recognizes the entries the follow overlay adds", () => {
  const state = withFollowDrafts(emptyTranscript(), [
    { kind: "assistant", runId: "run_1", turnId: "turn_1", generation: "attempt1", itemId: "m", text: "Hi" },
  ]);
  expect(state.entries).toHaveLength(1);
  expect(isFollowDraft(state.entries[0]!)).toBe(true);
  expect(isFollowDraft({ key: "evt-12" })).toBe(false);
});
