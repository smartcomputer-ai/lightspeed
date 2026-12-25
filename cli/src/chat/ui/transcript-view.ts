import type { Component } from "@earendil-works/pi-tui";
import { isFollowDraft, type TranscriptEntry } from "@lightspeed-ai/transcript";
import { type Band, EntryRenderer, type EntryOptions } from "./entries.js";
import { fit } from "./text.js";

/** With fewer rows, nothing stays on screen long enough to be complete when it scrolls off. */
const MIN_VISIBLE = 3;
const SEAM_LINES = 8;

interface Drawn {
  entry: TranscriptEntry;
  renderer: EntryRenderer;
  lines: string[];
}

/**
 * The transcript in the terminal's own scrollback.
 *
 * Lines that have scrolled off the screen cannot be changed in place: the
 * renderer has to wipe the scrollback and print everything again, which also
 * loses whatever the terminal showed before the chat. So a changed entry keeps
 * its old lines above the visible screen until the next redraw of everything.
 */
export class TranscriptView implements Component {
  private entries: readonly TranscriptEntry[] = [];
  private drawn = new Map<string, Drawn>();
  private order: Drawn[] = [];
  private width = 0;
  private lines: string[] = [];
  private stale = true;

  /** `visibleRows` is the height left for the transcript. */
  constructor(private options: EntryOptions, private readonly visibleRows: () => number) {}

  setEntries(entries: readonly TranscriptEntry[]): void {
    if (entries === this.entries) return;
    this.entries = entries;
    this.stale = true;
  }

  /** Applies to the whole transcript, so the next frame redraws it. */
  setOptions(options: Partial<EntryOptions>): void {
    this.options = { ...this.options, ...options };
    this.invalidate();
  }

  /** Applies to what is drawn from now on. What is on screen already keeps its look. */
  setBand(band: Band): void { this.options = { ...this.options, band }; }

  invalidate(): void {
    this.drawn.clear();
    this.order = [];
    this.stale = true;
  }

  render(width: number): readonly string[] {
    if (width !== this.width) {
      this.width = width;
      this.invalidate();
    }
    if (!this.stale) return this.lines;
    this.stale = false;
    const keys = new Set(this.entries.map(entry => entry.key));
    const order: Drawn[] = new Array(this.entries.length);
    let below = 0;
    // From the bottom up, because its distance from the bottom decides whether a line can still change.
    for (let index = this.entries.length - 1; index >= 0; index--) {
      const entry = this.entries[index]!;
      order[index] = this.redraw(entry, this.drawn.get(entry.key) ?? this.draftOf(entry, index, keys), below);
      below += order[index]!.lines.length;
    }
    this.order = order;
    this.drawn = new Map(order.map(drawn => [drawn.entry.key, drawn]));
    this.lines = order.flatMap(drawn => drawn.lines);
    return this.lines;
  }

  /** A committed entry takes the place of the live draft that showed it. */
  private draftOf(entry: TranscriptEntry, index: number, keys: ReadonlySet<string>): Drawn | undefined {
    const draft = this.order[index];
    return draft && isFollowDraft(draft.entry) && draft.entry.kind === entry.kind && !keys.has(draft.entry.key) ? draft : undefined;
  }

  private redraw(entry: TranscriptEntry, previous: Drawn | undefined, below: number): Drawn {
    if (previous?.entry === entry) return previous;
    const renderer = previous?.renderer ?? new EntryRenderer();
    const lines = fit(renderer.render(entry, this.width, this.options), this.width);
    const visible = this.visibleRows();
    if (!previous || visible < MIN_VISIBLE) return { entry, renderer, lines };
    const gone = Math.min(previous.lines.length, Math.max(0, below + previous.lines.length - visible));
    if (gone === 0) return { entry, renderer, lines };
    if (gone === previous.lines.length) return { entry, renderer, lines: previous.lines };
    const kept = previous.lines.slice(0, gone);
    const text = entry.kind === "message" || entry.kind === "reasoning";
    // Tools keep their order and mostly their height, so there the position decides.
    return { entry, renderer, lines: text ? join(kept, lines) : [...kept, ...lines.slice(gone)] };
  }
}

/**
 * Continue text that stays as it is with the rest of its new lines. Later text
 * can change how earlier text is laid out, so the place to continue is where the
 * new lines repeat the last kept one. Without such a place, the new lines are
 * right and the old ones have to go.
 */
function join(kept: string[], lines: string[]): string[] {
  for (let last = kept.length - 1; last >= Math.max(0, kept.length - SEAM_LINES); last--) {
    const line = kept[last]!;
    if (!line) continue;
    if (lines[last] === line) return [...kept, ...lines.slice(kept.length)];
    let nearest = -1;
    for (let index = 0; index < lines.length; index++) {
      if (lines[index] === line && (nearest < 0 || Math.abs(index - last) < Math.abs(nearest - last))) nearest = index;
    }
    if (nearest >= 0) return [...kept, ...lines.slice(nearest + kept.length - last)];
  }
  return lines;
}
