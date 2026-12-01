// @vitest-environment jsdom
import { act } from "react";
import { createRoot, type Root } from "react-dom/client";
import { afterEach, beforeEach, expect, it, vi } from "vitest";
import { TranscriptLinksContext } from "./tool-trace";
import { TranscriptEntryView, UndeliveredResendContext, UserBand, type UndeliveredResend } from "./transcript-view";

let root: Root;
let container: HTMLDivElement;
let height: number;
let resize: () => void;
const disconnect = vi.fn();

beforeEach(() => {
  height = 40;
  disconnect.mockClear();
  vi.stubGlobal("IS_REACT_ACT_ENVIRONMENT", true);
  vi.stubGlobal("ResizeObserver", class {
    constructor(callback: () => void) { resize = callback; }
    observe() {}
    disconnect = disconnect;
  });
  vi.spyOn(HTMLElement.prototype, "scrollHeight", "get").mockImplementation(() => height);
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

it.each([["user:operator", "muted"], [undefined, "muted"]])("uses the standard muted palette for origin %s without adding a label", async (origin, variant) => {
  await act(async () => root.render(<TranscriptEntryView entry={{ kind: "message", key: "message", role: "user", text: "Hello", origin }} />));
  expect(container.querySelector('[data-slot="bubble"]')?.getAttribute("data-variant")).toBe(variant);
  expect(container.textContent).toBe("Hello");
  expect(container.querySelector("button")).toBeNull();
});

it("links a passive note to its sending session", async () => {
  await act(async () => root.render(
    <TranscriptLinksContext.Provider value={{ sessionHref: (id) => `/sessions/${id}` }}>
      <TranscriptEntryView entry={{ kind: "agent-note", key: "note", senderSessionId: "reviewer", text: "One finding." }} />
    </TranscriptLinksContext.Provider>,
  ));
  expect(container.querySelector("a")?.getAttribute("href")).toBe("/sessions/reviewer");
  expect(container.querySelector("a")?.textContent).toBe("reviewer");
  expect(container.textContent).toContain("One finding.");
});

it.each(["user:operator", "event"])("collapses and expands overflowing messages from %s", async (origin) => {
  // jsdom does not retain gradient stops containing calc() in its CSSOM.
  const maskImage = vi.spyOn(CSSStyleProperties.prototype, "maskImage", "set");
  height = 700;
  const text = "Long input\n".repeat(50) + "Last line";
  await act(async () => root.render(<TranscriptEntryView entry={{ kind: "message", key: "long", role: "user", text, origin, steering: true }} />));
  const button = container.querySelector("button")!;
  const content = document.getElementById(button.getAttribute("aria-controls")!)!;
  expect(button.textContent).toBe("Show more");
  expect(button.getAttribute("aria-expanded")).toBe("false");
  expect(content.style.maxHeight).toBe("160px");
  expect(maskImage).toHaveBeenLastCalledWith("linear-gradient(to bottom, black calc(100% - 48px), transparent)");
  expect(content.textContent).toContain("Last line");
  await act(async () => button.click());
  expect(button.textContent).toBe("Show less");
  expect(button.getAttribute("aria-expanded")).toBe("true");
  expect(content.style.maxHeight).toBe("");
  expect(maskImage).toHaveBeenLastCalledWith("");
  await act(async () => button.click());
  expect(content.style.maxHeight).toBe("160px");
});

it("rechecks overflow on resize and text changes, and disconnects on unmount", async () => {
  await act(async () => root.render(<UserBand text="A message" />));
  expect(container.querySelector("button")).toBeNull();
  height = 400;
  await act(async () => resize());
  expect(container.querySelector("button")?.textContent).toBe("Show more");
  height = 20;
  await act(async () => root.render(<UserBand text="Shorter" />));
  expect(container.querySelector("button")).toBeNull();
  expect(disconnect).toHaveBeenCalledOnce();
  await act(async () => root.render(null));
  expect(disconnect).toHaveBeenCalledTimes(2);
});

it("shows a delivered bot event with a teal source icon and groups its number and time on the right", async () => {
  const text = "── event #418 · bug.confirmed · bot:support-triage · 14:02\nCursor pagination returns duplicates.\nSecond line.";
  await act(async () => root.render(
    <TranscriptLinksContext.Provider value={{ botName: (id) => ({ "support-triage": "Support Triage" })[id] }}>
      <TranscriptEntryView entry={{ kind: "message", key: "event", role: "user", text, origin: "event" }} />
    </TranscriptLinksContext.Provider>,
  ));
  const content = container.textContent!;
  expect(content).toContain("Support Triage");
  expect(content).toContain("bug.confirmed");
  expect(content).toContain("#418");
  expect(content).toContain("14:02");
  expect(content).toContain("Cursor pagination returns duplicates.\nSecond line.");
  expect(content).not.toContain("── event");
  const bubble = container.querySelector('[data-slot="bubble"]')!;
  expect(bubble.getAttribute("data-variant")).toBe("muted");
  expect(bubble.className).not.toMatch(/border-l-|rounded-l-|teal/);
  expect(bubble.querySelector("svg")?.getAttribute("class")).toContain("text-teal-700 dark:text-teal-300");
  const metadata = bubble.querySelector(".tabular-nums")!;
  expect(metadata.textContent).toBe("#418·14:02");
  expect(metadata.className).toContain("ml-auto");
});

it("names non-bot event sources by their family and leaves unknown headers alone", async () => {
  const text = "── event #7 · pull_request.opened · webhook:github · Sep 3 09:15\nPR #12 opened.";
  await act(async () => root.render(<TranscriptEntryView entry={{ kind: "message", key: "event", role: "user", text, origin: "event" }} />));
  expect(container.textContent).toContain("github webhook");
  expect(container.textContent).toContain("PR #12 opened.");
  expect(container.querySelector("[data-icon-role=InboxIcon]")?.getAttribute("class")).toContain("text-teal-700 dark:text-teal-300");
  await act(async () => root.render(<TranscriptEntryView entry={{ kind: "message", key: "plain", role: "user", text: "just text", origin: "event" }} />));
  expect(container.textContent).toBe("just text");
});

const withdrawnInput = {
  kind: "message" as const, key: "item_1", role: "user" as const, runId: "run_1", undelivered: true as const,
  text: "What does this chart show?",
  media: [{ handle: "media:cccccccccccc", blobRef: `sha256:${"c".repeat(64)}`, mime: "image/png", kind: "image" as const, name: "chart.png" }],
};
const resendButton = () => [...container.querySelectorAll("button")].find((button) => button.textContent === "Edit and resend");
async function showWithdrawn(entry: Parameters<typeof TranscriptEntryView>[0]["entry"], resend: UndeliveredResend | null) {
  await act(async () => root.render(
    <UndeliveredResendContext.Provider value={resend}>
      <TranscriptEntryView entry={entry} />
    </UndeliveredResendContext.Provider>,
  ));
}

it("shows a withdrawn message muted, with its media, as not delivered", async () => {
  await showWithdrawn(withdrawnInput, null);
  const content = container.querySelector('[data-slot="bubble-content"]')!;
  expect(content.className).toContain("border-dashed");
  expect(content.className).toContain("text-muted-foreground");
  expect(content.textContent).toContain("What does this chart show?");
  expect(container.querySelector('[aria-label="Media"]')).not.toBeNull();
  const line = container.querySelector("[data-undelivered]")!;
  expect(line.textContent).toBe("Not delivered");
  expect(line.className).toContain("text-xs text-muted-foreground");
  // Without permission to send there is nothing to act on.
  expect(resendButton()).toBeUndefined();
});

it("leaves a delivered message as it was", async () => {
  const onResend = vi.fn();
  await showWithdrawn({ ...withdrawnInput, undelivered: undefined }, { onResend });
  expect(container.querySelector("[data-undelivered]")).toBeNull();
  expect(container.querySelector('[data-slot="bubble-content"]')!.className).not.toContain("border-dashed");
  expect(resendButton()).toBeUndefined();
});

it("offers to edit and resend a withdrawn run input to a caller who may send", async () => {
  const onResend = vi.fn();
  await showWithdrawn(withdrawnInput, { onResend });
  expect(container.querySelector("[data-undelivered]")!.textContent).toBe("Not delivered·Edit and resend");
  expect(resendButton()!.disabled).toBe(false);
  await act(async () => resendButton()!.click());
  expect(onResend).toHaveBeenCalledExactlyOnceWith("run_1");
});

it("disables the action with its reason while the composer holds a draft, and while a message is read back", async () => {
  const onResend = vi.fn();
  const reason = "Send or clear the message in the composer first.";
  await showWithdrawn(withdrawnInput, { onResend, blockedReason: reason });
  expect(resendButton()!.disabled).toBe(true);
  expect(resendButton()!.parentElement!.title).toBe(reason);
  await act(async () => resendButton()!.click());
  expect(onResend).not.toHaveBeenCalled();
  await showWithdrawn(withdrawnInput, { onResend, loadingRunId: "run_1" });
  expect(resendButton()!.disabled).toBe(true);
  expect(resendButton()!.querySelector("svg")).not.toBeNull();
});

it.each([
  ["steering", { steering: true, steeringId: "steering_1" }],
  ["a delivered bot event", { origin: "event", text: "── event #7 · build.failed · webhook:ci · 09:15\nThe build failed." }],
  ["input with no known run", { runId: undefined }],
])("marks withdrawn %s as not delivered without offering to resend it", async (_label, overrides) => {
  await showWithdrawn({ ...withdrawnInput, ...overrides }, { onResend: vi.fn() });
  expect(container.querySelector("[data-undelivered]")!.textContent).toBe("Not delivered");
  expect(resendButton()).toBeUndefined();
});
