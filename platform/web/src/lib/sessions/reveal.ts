/// Pacing for live text. Drafts reach the browser a few times a second, each
/// carrying a line or two, so showing them as they land moves a reply in
/// jumps. A playhead trails the arrived text instead and advances every
/// frame at a speed set by its backlog: it keeps up with any model, and the
/// reader sees steady writing. Nothing here touches the DOM or the clock;
/// the caller supplies frame times.

/// How far the playhead trails arrival while text is still coming. It has to
/// exceed the gap between drafts, or the playhead runs dry before the next
/// one lands and the writing stutters.
const TRAIL_MS = 350;
/// The same once the text is complete: the tail finishes sooner.
const DRAIN_MS = 200;
/// The slowest the playhead moves while anything is left, per millisecond.
const MIN_RATE = 0.06;
/// Speed changes ease over this long, so a new draft does not lurch.
const EASE_MS = 120;
/// The speed the text has been written at lately, averaged over this long.
const CRUISE_MS = 500;
/// A live text that has not grown for this long has paused or ended. Longer
/// than the gap between drafts, so a steady stream never counts as quiet.
const QUIET_MS = 400;
/// A gap between frames this long means the page was not drawing (a hidden
/// tab, a long task). What arrived meanwhile appears at once.
const STALL_MS = 250;
/// More than any draft brings; a reconnect or a restored tab, not a stream.
const MAX_BACKLOG = 2000;
/// Without whitespace this close behind the playhead (CJK, a long URL), the
/// text is revealed by character.
const LONG_WORD = 24;
const FRAME_MS = 16;

/// How long a word counts as new after it appears. It covers the fade in
/// index.css (`--content-transition-duration`), which must finish before the
/// word loses its class.
export const FADE_MS = 240;

function isSpace(code: number): boolean {
  return code <= 32 || code === 0xa0 || code === 0x3000;
}

/// Markdown is parsed in full on every visible change, so long texts change
/// less often: 30 times a second up to about 8,000 characters, 8 at 30,000.
function commitInterval(length: number): number {
  return Math.min(120, Math.max(33, length / 250));
}

/// How much of `text` to show for a playhead at `position`: whole words only,
/// so no word is seen half-typed. `release` lets the text's last word show
/// before any whitespace follows it.
export function revealBoundary(text: string, position: number, release: boolean): number {
  const end = Math.min(text.length, Math.floor(position));
  if (end >= text.length && release) return text.length;
  const floor = Math.max(0, end - LONG_WORD);
  for (let index = end; index > floor; index -= 1) {
    if (isSpace(text.charCodeAt(index - 1))) return index;
  }
  if (floor === 0) return 0;
  // Never split a surrogate pair.
  const code = text.charCodeAt(end - 1);
  return end < text.length && code >= 0xd800 && code <= 0xdbff ? end - 1 : end;
}

/// One text's reveal state. It outlives the component that draws it: a row
/// that remounts, or a committed message that takes over from its draft,
/// continues where the writing was.
export class Playhead {
  /// The latest text this playhead was given.
  source: string;
  /// Characters of `source` on screen, in UTF-16 units.
  shown: number;
  /// Words from this offset on appeared within the last `FADE_MS`.
  fresh: number;
  private position: number;
  private rate = 0;
  private cruise = 0;
  private at: number | null = null;
  private grew = true;
  private grewAt = 0;
  private committedAt = -Infinity;
  private marks: Array<{ at: number; from: number }> = [];

  constructor(source: string, start: number) {
    this.source = source;
    this.position = this.shown = this.fresh = start;
  }

  /// Whether another frame would change what is on screen.
  get busy(): boolean {
    return this.shown < this.source.length || this.marks.length > 0;
  }

  /// Take the text as it is now. Text that no longer continues what is on
  /// screen (a new attempt, a replaced item) is shown whole.
  accept(text: string): void {
    if (text === this.source) return;
    if (!text.startsWith(this.source.slice(0, this.shown))) this.snap(text.length);
    this.source = text;
    this.grew = true;
  }

  /// Advance to the frame at `now`. Returns whether `shown` or `fresh` changed.
  step(live: boolean, now: number): boolean {
    const text = this.source;
    const elapsed = this.at === null ? FRAME_MS : now - this.at;
    if (this.grew) {
      this.grew = false;
      this.grewAt = now;
    }
    // While text keeps coming the playhead holds a reserve behind it. Once
    // the text is complete or has paused there is nothing to wait for.
    const flowing = live && now - this.grewAt < QUIET_MS;
    const backlog = text.length - this.position;
    if (backlog > 0) {
      if (elapsed > STALL_MS || backlog > MAX_BACKLOG) {
        this.snap(text.length);
        this.at = null;
        return true;
      }
      // A speed proportional to the backlog alone would trickle out the last
      // words; the rest is written at the pace the text has had so far.
      const target = Math.max(backlog / (live ? TRAIL_MS : DRAIN_MS), flowing ? 0 : this.cruise, MIN_RATE);
      this.rate += (target - this.rate) * (1 - Math.exp(-elapsed / EASE_MS));
      if (flowing) this.cruise += (this.rate - this.cruise) * (1 - Math.exp(-elapsed / CRUISE_MS));
      this.position = Math.min(text.length, this.position + this.rate * elapsed);
    } else {
      this.rate = 0;
    }

    let changed = false;
    const boundary = revealBoundary(text, this.position, !flowing);
    if (boundary > this.shown && (boundary === text.length || now - this.committedAt >= commitInterval(text.length))) {
      this.marks.push({ at: now, from: this.shown });
      this.shown = boundary;
      this.committedAt = now;
      changed = true;
    }
    while (this.marks.length && now - this.marks[0]!.at >= FADE_MS) this.marks.shift();
    // The fade boundary moves with the text; on its own only to settle.
    if (changed || !this.marks.length) {
      const fresh = this.marks.length ? this.marks[0]!.from : this.shown;
      if (fresh !== this.fresh) {
        this.fresh = fresh;
        changed = true;
      }
    }
    this.at = this.busy ? now : null;
    return changed;
  }

  private snap(to: number): void {
    this.position = this.shown = this.fresh = to;
    this.rate = this.cruise = 0;
    this.marks = [];
  }
}

/// The playheads of one transcript view.
export class RevealStore {
  private heads = new Map<string, Playhead>();
  /// Live drafts per slot (a run's assistant text or its thinking), waiting
  /// for the committed entry that replaces them.
  private drafts = new Map<string, Map<string, Playhead>>();

  /// The playhead for an entry, or null when the entry is simply shown whole:
  /// history, and replies that never streamed.
  ///
  /// A live draft gets one when it is first seen, starting empty if it
  /// arrived while the view was live and complete otherwise. A committed
  /// entry that arrives takes over the playhead of the draft whose visible
  /// text it continues, so the writing carries on across the replacement.
  open(key: string, text: string, entry: { slot: string | null; live: boolean; arrived: boolean }): Playhead | null {
    let head = this.heads.get(key);
    if (!head) {
      if (entry.live) {
        head = new Playhead(text, entry.arrived ? 0 : text.length);
        if (entry.slot) {
          const drafts = this.drafts.get(entry.slot) ?? new Map<string, Playhead>();
          this.drafts.set(entry.slot, drafts);
          drafts.set(key, head);
        }
      } else {
        head = entry.arrived && entry.slot ? this.adopt(entry.slot, text) : undefined;
        if (!head) return null;
      }
      this.heads.set(key, head);
    }
    head.accept(text);
    return head;
  }

  /// Forget a playhead whose text is fully on screen.
  close(key: string): void {
    this.heads.delete(key);
  }

  private adopt(slot: string, text: string): Playhead | undefined {
    const drafts = this.drafts.get(slot);
    if (!drafts) return undefined;
    let best: [string, Playhead] | undefined;
    for (const candidate of drafts) {
      const draft = candidate[1];
      // A draft with nothing on screen yet would match any text.
      if (draft.shown === 0 || (best && draft.shown <= best[1].shown)) continue;
      if (text.startsWith(draft.source.slice(0, draft.shown))) best = candidate;
    }
    if (!best) return undefined;
    drafts.delete(best[0]);
    this.heads.delete(best[0]);
    return best[1];
  }
}
