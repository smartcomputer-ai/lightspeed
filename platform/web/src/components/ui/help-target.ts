import type { ReactNode, Ref, RefCallback } from "react";

/// Inline help: a topic authored beside the feature it explains, read by the
/// screen's help menu (ui/help-menu) as one entry of its manual and one step
/// of its guided tour. Writing the help where the feature is used keeps both
/// in step with the screen: change the workflow, and its one topic changes
/// with it.
///
/// The DOM carries only a `data-help` marker on the target element; the
/// topic itself (rich React content included) stays in a WeakMap keyed by
/// that element, so nothing is serialized and a removed element takes its
/// topic with it.

/// A topic: what the manual shows as one section and the tour as one step.
/// Topics with a larger `priority` come first (a prerequisite before the
/// steps that need it); ties follow document order.
export type HelpTopic = {
  /** Task-based title, such as "Approve a tool call". */
  title: string;
  /** Plain text (line breaks kept) or rich content; a function renders only while the topic is read. */
  content: ReactNode | (() => ReactNode);
  /** Larger comes first. Defaults to 0. */
  priority?: number;
};

/// One topic found on the screen: the element it explains, and a key that
/// stays with that element while it lives (so rich content keeps its React
/// state when topics reorder).
export type HelpEntry = { key: number; element: Element; topic: HelpTopic };

// The attribute that marks a help target, and the one that marks the help's
// own output (manual and tour), which is never collected as a topic.
const TARGET = "data-help";
const OUTPUT = "data-help-output";

const topics = new WeakMap<Element, HelpTopic>();
const keys = new WeakMap<Element, number>();
let nextKey = 0;
// One ref callback per topic and forwarded ref, so re-rendering with the
// same topic does not detach and reattach the target.
const callbacks = new WeakMap<HelpTopic, WeakMap<object, RefCallback<Element>>>();
const noRef = {};
const listeners = new Set<() => void>();

/// Hears a target attach or detach: the open help menu refreshes on it.
/// Returns the unsubscribe.
export function listenForHelp(listener: () => void): () => void {
  listeners.add(listener);
  return () => {
    listeners.delete(listener);
  };
}

function notify() {
  listeners.forEach((listener) => listener());
}

/// Binds a topic to the element it explains: spread the result onto a native
/// element or any component that passes its props and ref through
/// (`<Button {...helpTarget(topic)}>`). Pass the element's own ref as `ref`
/// to keep it working; React 19 ref cleanups are preserved.
export function helpTarget<T extends Element = Element>(topic: HelpTopic, ref?: Ref<T>): { "data-help": ""; ref: RefCallback<T> } {
  let refs = callbacks.get(topic);
  if (!refs) callbacks.set(topic, (refs = new WeakMap()));
  const slot = ref ?? noRef;
  let attach = refs.get(slot) as RefCallback<T> | undefined;
  if (!attach) {
    attach = (element) => {
      if (!element) return;
      topics.set(element, topic);
      // Forward to the caller's ref, function or object.
      const cleanup = typeof ref === "function" ? ref(element) : undefined;
      if (ref && typeof ref !== "function") ref.current = element;
      notify();
      return () => {
        topics.delete(element);
        if (typeof cleanup === "function") cleanup();
        else if (typeof ref === "function") ref(null);
        else if (ref) ref.current = null;
        notify();
      };
    };
    refs.set(slot, attach as RefCallback<Element>);
  }
  return { [TARGET]: "", ref: attach } as { "data-help": ""; ref: RefCallback<T> };
}

// Hidden from the reader: a hidden or inert ancestor (an inert preview copy,
// a closed drawer). Inside the help's own output nothing is collected.
// aria-hidden is no sign: a modal overlay (a dialog, a menu, a select) sets
// it on the rest of the page while it is open, and the app uses it only for
// decoration, which a reader can see.
const CONCEALED = `[hidden], [inert], [${OUTPUT}]`;

/// The topics of a screen that a reader can see now (scrolled out of view
/// counts as visible; hidden, collapsed or unmounted does not), sorted by
/// priority and then document order.
export function collectHelp(root: Document | Element): HelpEntry[] {
  const targets = [...root.querySelectorAll(`[${TARGET}]`)];
  if (root instanceof Element && root.matches(`[${TARGET}]`)) targets.unshift(root);
  const entries: HelpEntry[] = [];
  const included = new Set<Element>();
  for (const element of targets) {
    const topic = topics.get(element);
    if (!topic || element.closest(CONCEALED)) continue;
    // Not rendered (display: none, or inside it), or made invisible.
    if (!element.getClientRects().length || getComputedStyle(element).visibility !== "visible") continue;
    // A composed control can forward one topic to both a wrapper and its
    // input: the outermost element explains it, once.
    let parent = element.parentElement?.closest(`[${TARGET}]`);
    while (parent && !(included.has(parent) && topics.get(parent) === topic)) {
      parent = parent.parentElement?.closest(`[${TARGET}]`);
    }
    if (parent) continue;
    included.add(element);
    const key = keys.get(element) ?? ++nextKey;
    keys.set(element, key);
    entries.push({ key, element, topic });
  }
  // Stable: equal priorities keep document order.
  return entries.sort((a, b) => (b.topic.priority ?? 0) - (a.topic.priority ?? 0));
}

/// Marks the help's own output (the manual, a tour step), whose content may
/// contain targets of its own that must not join the screen's topics.
export const helpOutputProps = { [OUTPUT]: "" } as const;
