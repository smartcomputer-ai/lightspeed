// @vitest-environment jsdom
import { act, createRef, type ComponentProps } from "react";
import { createRoot } from "react-dom/client";
import { afterEach, beforeEach, expect, it, vi } from "vitest";
import type { ModelOption } from "@/api";
import { waitForUi } from "@/test/wait-for-ui";
import { SessionComposer, type ComposerHandle } from "./composer";
import { SETTINGS, settings } from "@/lib/settings";

const mocks = vi.hoisted(() => ({ api: vi.fn() }));
vi.mock("@/api", async (original) => ({ ...(await original<typeof import("@/api")>()), api: mocks.api }));
vi.mock("@/components/ui/popover", () => import("@/components/ui/popover.test-double"));

Object.assign(globalThis, { IS_REACT_ACT_ENVIRONMENT: true });
let root: ReturnType<typeof createRoot>;
let container: HTMLDivElement;
let uploads: Array<(blobRef: string) => void>;
beforeEach(() => {
  uploads = [];
  mocks.api.mockReset();
  mocks.api.mockImplementation(() => new Promise((resolve) => {
    uploads.push((blobRef) => resolve({ blobs: [{ blobRef, bytes: 3 }] }));
  }));
});
afterEach(async () => {
  await act(async () => root?.unmount());
  container?.remove();
  localStorage.clear();
});

const config = {
  model: { providerId: "openai", apiKind: "openai:responses", model: "gpt-6.2-sol" },
  generation: { reasoningEffort: "high", maxOutputTokens: 4000 },
};
const models: ModelOption[] = ["gpt-6.2-sol", "gpt-6-cyber"].map((model) => ({
  providerId: "openai", apiKind: "openai:responses", model, displayName: model,
  capabilities: { reasoningEfforts: ["low", "medium", "high"] }, source: "provider", fetchedAtMs: 0,
}));

async function setup({ runActive = true, canSteer = true, steeringUnavailableReason = undefined as string | undefined, text = "  Change direction  ", onSaveDefault = vi.fn(async () => {}), options = models, newSession = false } = {}) {
  localStorage.setItem("composer-test", text);
  container = document.createElement("div");
  document.body.append(container);
  root = createRoot(container);
  const onSend = vi.fn();
  const onDraftChange = vi.fn();
  const handle = createRef<ComposerHandle>();
  const dropTarget = createRef<HTMLElement>();
  const render = async (props: Partial<ComponentProps<typeof SessionComposer>> = {}) => {
    await act(async () => root.render(
      <section ref={dropTarget}>
        <SessionComposer ref={handle} onDraftChange={onDraftChange} draftKey="composer-test" runActive={runActive}
          canSteer={canSteer} steeringUnavailableReason={steeringUnavailableReason} error={null} onSend={onSend} onStop={vi.fn()}
          attachments={{ universeId: "u1", apiKind: "anthropic:messages" }}
          model={{ config, models: options, canSaveDefault: true, onSaveDefault }} newSession={newSession}
          dropTarget={newSession ? dropTarget : undefined} {...props} />
      </section>,
    ));
  };
  await render();
  return { onSend, onSaveDefault, onDraftChange, handle, render };
}
const button = (label: string) =>
  [...document.querySelectorAll("button")].find((node) => node.getAttribute("aria-label") === label || node.textContent === label)!;
const textarea = () => container.querySelector("textarea")!;
async function press(key: string, init: KeyboardEventInit = {}) {
  await act(async () => textarea().dispatchEvent(new KeyboardEvent("keydown", { key, bubbles: true, ...init })));
}
async function attach(...files: File[]) {
  const input = container.querySelector<HTMLInputElement>('input[type="file"]')!;
  Object.defineProperty(input, "files", { value: files, configurable: true });
  await act(async () => input.dispatchEvent(new Event("change", { bubbles: true })));
}
const png = (name = "screen.png", size = 3) => new File([new Uint8Array(size)], name, { type: "image/png" });
async function drag(target: Element, type: string, file = png()) {
  const event = new Event(type, { bubbles: true, cancelable: true });
  Object.defineProperty(event, "dataTransfer", { value: { types: ["Files"], files: [file] } });
  await act(async () => target.dispatchEvent(event));
  return event;
}

it.each([[true, true, "Queue message", "queue"], [false, false, "Send message", null]] as const)(
  "keeps the primary send action for runActive=%s", async (active, steerable, label, mode) => {
    const { onSend } = await setup({ runActive: active, canSteer: steerable });
    await act(async () => button(label).click());
    expect(onSend).toHaveBeenCalledWith({ text: "Change direction", attachments: [] }, mode);
    expect(textarea().value).toBe("");
    await settings.flush();
    expect(localStorage.getItem("composer-test")).toBeNull();
  },
);

it("preserves keyboard steering and does not send while composing text", async () => {
  const { onSend } = await setup();
  await press("Enter", { isComposing: true });
  expect(onSend).not.toHaveBeenCalled();
  await press("Enter", { ctrlKey: true });
  expect(onSend).toHaveBeenCalledWith({ text: "Change direction", attachments: [] }, "steer");
});

it("keeps the draft and explains when nothing can be steered", async () => {
  const { onSend } = await setup({ canSteer: false });
  await press("Enter", { metaKey: true });
  expect(onSend).not.toHaveBeenCalled();
  expect(textarea().value).toBe("  Change direction  ");
  expect(container.textContent).toContain("There is no run to steer right now");
});

it("hides the steering menu and explains the engine restriction without submitting the draft", async () => {
  const reason = "External agents can only receive follow-ups as a new run.";
  const { onSend } = await setup({ canSteer: false, steeringUnavailableReason: reason });
  expect(container.querySelector('[aria-label="Queue or steer"]')).toBeNull();
  await press("Enter", { metaKey: true });
  expect(onSend).not.toHaveBeenCalled();
  expect(textarea().value.trim()).toBe("Change direction");
  expect(container.textContent).toContain(reason);
  await press("Enter");
  expect(onSend).toHaveBeenCalledWith({ text: "Change direction", attachments: [] }, "queue");
});

it("uploads attachments on pick and sends them with the message", async () => {
  const { onSend } = await setup({ runActive: false });
  await attach(png());
  await waitForUi(() => expect(uploads).toHaveLength(1));
  expect(mocks.api).toHaveBeenCalledWith("POST", "/api/ui/universes/u1/attachments", { bytesBase64: btoa("\0\0\0") }, expect.any(AbortSignal));
  expect(container.textContent).toContain("Uploading…");
  await act(async () => uploads[0]!(`sha256:${"a".repeat(64)}`));
  expect(container.textContent).toContain("PNG · 3 B");
  await act(async () => button("Send message").click());
  expect(onSend).toHaveBeenCalledWith({
    text: "Change direction",
    attachments: [{ blobRef: `sha256:${"a".repeat(64)}`, mime: "image/png", kind: "image", name: "screen.png", size: 3, previewUrl: expect.stringMatching(/^blob:/) }],
  }, null);
  expect(container.querySelector('[aria-label="Attachments"]')).toBeNull();
});

it("waits for uploads when Enter is pressed early, then sends", async () => {
  const { onSend } = await setup({ runActive: false, text: "" });
  await attach(png());
  await press("Enter");
  expect(onSend).not.toHaveBeenCalled();
  await waitForUi(() => expect(uploads).toHaveLength(1));
  await act(async () => uploads[0]!(`sha256:${"b".repeat(64)}`));
  expect(onSend).toHaveBeenCalledWith(expect.objectContaining({ text: "", attachments: [expect.objectContaining({ name: "screen.png" })] }), null);
});

it("limits drag and drop to the capsule for existing sessions", async () => {
  await setup();
  expect((await drag(container.querySelector("section")!, "drop")).defaultPrevented).toBe(false);
  expect(container.querySelector('[aria-label="Attachments"]')).toBeNull();
  expect((await drag(textarea(), "drop")).defaultPrevented).toBe(true);
  await waitForUi(() => expect(uploads).toHaveLength(1));
});

it("accepts drops across the new session pane and keeps the first message available after creation fails", async () => {
  const { onSend, render } = await setup({ newSession: true, runActive: false, canSteer: false });
  expect(document.activeElement).toBe(textarea());
  const pane = container.querySelector("section")!;
  await drag(pane, "dragenter");
  expect(container.textContent).toContain("Drop images");
  expect((await drag(pane, "dragover")).defaultPrevented).toBe(true);
  expect((await drag(pane, "drop")).defaultPrevented).toBe(true);
  expect(container.textContent).not.toContain("Drop images");
  await press("Enter");
  expect(onSend).not.toHaveBeenCalled();
  await waitForUi(() => expect(uploads).toHaveLength(1));
  const blobRef = `sha256:${"c".repeat(64)}`;
  await act(async () => uploads[0]!(blobRef));
  const message = {
    text: "Change direction",
    attachments: [{ name: "screen.png", mime: "image/png", kind: "image", size: 3, blobRef }],
  };
  expect(onSend).toHaveBeenCalledExactlyOnceWith(message, null);
  await render({ submitting: true });
  expect(textarea().readOnly).toBe(true);
  expect(button("Remove screen.png").disabled).toBe(true);
  expect(button("Send message").disabled).toBe(true);
  await drag(pane, "drop", png("extra.png"));
  expect(container.textContent).not.toContain("extra.png");
  await press("Enter");
  expect(onSend).toHaveBeenCalledTimes(1);
  await render({ error: "Could not create the session." });
  expect(textarea().value).toBe("  Change direction  ");
  expect(textarea().readOnly).toBe(false);
  expect(container.querySelector('[aria-label="Attachments"] img')).not.toBeNull();
  await settings.flush();
  expect(localStorage.getItem("composer-test")).toBe("  Change direction  ");
  expect(JSON.parse(localStorage.getItem("composer-test:attachments")!)).toMatchObject([{ blobRef }]);
  await act(async () => button("Send message").click());
  expect(onSend).toHaveBeenNthCalledWith(2, message, null);
  expect(mocks.api).toHaveBeenCalledTimes(1);
});

it("keeps composing while setup blocks submission and cancels an early send if setup becomes invalid", async () => {
  const { onSend, render } = await setup({ newSession: true, runActive: false });
  await attach(png());
  await press("Enter");
  await render({ sendDisabled: true });
  await waitForUi(() => expect(uploads).toHaveLength(1));
  await act(async () => uploads[0]!(`sha256:${"c".repeat(64)}`));
  await press("Enter");
  expect(button("Send message").disabled).toBe(true);
  expect(textarea().disabled).toBe(false);
  await render();
  expect(onSend).not.toHaveBeenCalled();
  await press("Enter");
  expect(onSend).toHaveBeenCalledTimes(1);
});

it("blocks sending an existing attachment to an external agent without discarding it", async () => {
  const { onSend, render } = await setup({ newSession: true, runActive: false, text: "" });
  await attach(png());
  await waitForUi(() => expect(uploads).toHaveLength(1));
  await render({ model: undefined, attachments: undefined });
  expect((await drag(container.querySelector("section")!, "drop", png("extra.png"))).defaultPrevented).toBe(true);
  expect(container.textContent).not.toContain("extra.png");
  await act(async () => uploads[0]!(`sha256:${"d".repeat(64)}`));
  expect(container.textContent).toContain("External agents cannot receive attachments");
  expect(button("Attach files")).toBeUndefined();
  await press("Enter");
  expect(onSend).not.toHaveBeenCalled();
  await render();
  expect(container.textContent).not.toContain("External agents cannot receive attachments");
  await press("Enter");
  expect(onSend).toHaveBeenCalledExactlyOnceWith(expect.objectContaining({
    text: "", attachments: [expect.objectContaining({ name: "screen.png" })],
  }), null);
});

it("refuses unsupported and oversized files at pick time", async () => {
  await setup({ runActive: false });
  await attach(new File(["x"], "notes.docx", { type: "application/msword" }), png("huge.png", 6 * 1024 * 1024));
  expect(mocks.api).not.toHaveBeenCalled();
  expect(container.textContent).toContain("notes.docx is not a type the model can read.");
  expect(container.textContent).toContain("1 more file was not attached.");
  await act(async () => button("Dismiss").click());
  await attach(png("huge.png", 6 * 1024 * 1024));
  // Anthropic's per-image limit is lower than the runtime's.
  expect(container.textContent).toContain("huge.png is 6.0 MB. PNG files can be up to 5.0 MB.");
});

it("blocks sending while an upload has failed until it is removed", async () => {
  mocks.api.mockRejectedValueOnce(new Error("Gateway unavailable"));
  const { onSend } = await setup({ runActive: false });
  await attach(png());
  await waitForUi(() => expect(container.textContent).toContain("Upload failed"));
  await act(async () => button("Send message").click());
  expect(onSend).not.toHaveBeenCalled();
  expect(container.textContent).toContain("Remove or retry the attachments that failed to upload.");
  await act(async () => button("Remove screen.png").click());
  await act(async () => button("Send message").click());
  expect(onSend).toHaveBeenCalledWith({ text: "Change direction", attachments: [] }, null);
});

it("restores ready attachments with the draft", async () => {
  localStorage.setItem("composer-test:attachments", JSON.stringify([
    { id: "a", name: "offer.pdf", mime: "application/pdf", kind: "document", size: 2048, blobRef: `sha256:${"c".repeat(64)}` },
  ]));
  await setup({ runActive: false });
  expect(container.textContent).toContain("offer.pdf");
  expect(container.textContent).toContain("PDF · 2 KB");
});

it("sends model choices as run options and saves them as the session default", async () => {
  const { onSend, onSaveDefault } = await setup({ runActive: false });
  const pill = [...container.querySelectorAll("button")].find((node) => node.getAttribute("aria-label")?.startsWith("Model:"))!;
  expect(pill.textContent).toContain("gpt-6.2-sol");
  expect(pill.textContent).toContain("High");
  await act(async () => button("gpt-6-cyber").click());
  await act(async () => button("Low").click());
  expect(document.body.textContent).toContain("Applies to each message you send from here.");
  await act(async () => button("Save as session default").click());
  expect(onSaveDefault).toHaveBeenCalledWith({
    model: { providerId: "openai", apiKind: "openai:responses", model: "gpt-6-cyber" },
    generation: { reasoningEffort: "low", maxOutputTokens: 4000 },
  });
  // Saving clears the override; choose again and send with it.
  await act(async () => button("gpt-6-cyber").click());
  await act(async () => button("Send message").click());
  expect(onSend).toHaveBeenCalledWith({
    text: "Change direction",
    attachments: [],
    options: { model: { providerId: "openai", apiKind: "openai:responses", model: "gpt-6-cyber" } },
  }, null);
});

it("does not send run options with steering", async () => {
  localStorage.setItem("composer-test:run", JSON.stringify({ reasoningEffort: "low" }));
  const { onSend } = await setup();
  await press("Enter", { ctrlKey: true });
  expect(onSend).toHaveBeenCalledWith({ text: "Change direction", attachments: [] }, "steer");
});

const sentImage = { blobRef: `sha256:${"d".repeat(64)}`, mime: "image/png", kind: "image" as const, name: "chart.png", size: 0 };

it("refills an empty composer with a sent message's text and attachments, and keeps them as the draft", async () => {
  const { onSend, onDraftChange, handle } = await setup({ runActive: false, text: "" });
  expect(onDraftChange).toHaveBeenLastCalledWith(false);
  let refilled = false;
  await act(async () => { refilled = handle.current!.refill({ text: "What does this chart show?", attachments: [sentImage] }); });
  expect(refilled).toBe(true);
  expect(textarea().value).toBe("What does this chart show?");
  expect(document.activeElement).toBe(textarea());
  expect(textarea().selectionStart).toBe("What does this chart show?".length);
  const chips = container.querySelector('[aria-label="Attachments"]')!;
  expect(chips.textContent).toContain("chart.png");
  // A sent attachment has no known size to show.
  expect(chips.textContent).toContain("PNG");
  expect(chips.textContent).not.toContain("0 B");
  expect(onDraftChange).toHaveBeenLastCalledWith(true);
  await settings.flush();
  expect(localStorage.getItem("composer-test")).toBe("What does this chart show?");
  expect(JSON.parse(localStorage.getItem("composer-test:attachments")!)).toMatchObject([{ name: "chart.png", blobRef: sentImage.blobRef }]);

  // The point of editing: drop the image, then send.
  await act(async () => button("Remove chart.png").click());
  await act(async () => button("Send message").click());
  expect(onSend).toHaveBeenCalledWith({ text: "What does this chart show?", attachments: [] }, null);
  expect(onDraftChange).toHaveBeenLastCalledWith(false);
});

it("refills attachments alone and still moves focus to the message field", async () => {
  const { onSend, handle } = await setup({ runActive: false, text: "" });
  await act(async () => { handle.current!.refill({ text: "", attachments: [sentImage] }); });
  expect(document.activeElement).toBe(textarea());
  await act(async () => button("Send message").click());
  expect(onSend).toHaveBeenCalledWith({ text: "", attachments: [sentImage] }, null);
});

it("keeps the draft it holds when asked to refill", async () => {
  const { onDraftChange, handle } = await setup({ runActive: false });
  expect(onDraftChange).toHaveBeenLastCalledWith(true);
  let refilled = true;
  await act(async () => { refilled = handle.current!.refill({ text: "Another message", attachments: [sentImage] }); });
  expect(refilled).toBe(false);
  expect(textarea().value).toBe("  Change direction  ");
  expect(container.querySelector('[aria-label="Attachments"]')).toBeNull();
});

// gpt-6.2-sol reads images and PDFs; gpt-6-cyber reads images only.
const readers: ModelOption[] = models.map((option) => ({
  ...option, inputTypes: option.model === "gpt-6.2-sol" ? ["text", "image", "pdf"] : ["text", "image"],
}));
const pdf = (name = "offer.pdf") => new File([new Uint8Array(3)], name, { type: "application/pdf" });

it("limits the file picker to what the model reads", async () => {
  await setup({ runActive: false, options: readers });
  expect(container.querySelector('input[type="file"]')!.getAttribute("accept")).toContain("application/pdf");
  await act(async () => button("gpt-6-cyber").click());
  const accept = container.querySelector('input[type="file"]')!.getAttribute("accept")!;
  expect(accept).not.toContain("application/pdf");
  expect(accept).toContain("image/png");
  expect(button("Attach files").getAttribute("title")).toBe("Attach files. Images (PNG, JPEG, WebP, GIF) and text files (TXT, Markdown, CSV, JSON). You can also drop or paste them.");
  await attach(pdf());
  expect(mocks.api).not.toHaveBeenCalled();
  expect(container.textContent).toContain("offer.pdf: gpt-6-cyber cannot read PDFs.");
});

it("blocks sending an attachment the newly chosen model cannot read", async () => {
  const { onSend } = await setup({ runActive: false, options: readers });
  await attach(pdf());
  await waitForUi(() => expect(uploads).toHaveLength(1));
  await act(async () => uploads[0]!(`sha256:${"e".repeat(64)}`));
  await act(async () => button("gpt-6-cyber").click());
  expect(container.textContent).toContain("Remove the PDFs: gpt-6-cyber cannot read PDFs.");
  await act(async () => button("Send message").click());
  expect(onSend).not.toHaveBeenCalled();
  await act(async () => button("Remove offer.pdf").click());
  expect(container.textContent).not.toContain("cannot read PDFs");
  await act(async () => button("Send message").click());
  expect(onSend).toHaveBeenCalledWith(expect.objectContaining({ attachments: [] }), null);
});

it("follows the profile's model when a first-message choice is reset without remounting", async () => {
  const { onSend, render } = await setup({ newSession: true, runActive: false, options: readers });
  await attach(pdf());
  await waitForUi(() => expect(uploads).toHaveLength(1));
  await act(async () => uploads[0]!(`sha256:${"e".repeat(64)}`));
  await act(async () => button("gpt-6-cyber").click());
  await press("Enter");
  expect(onSend).not.toHaveBeenCalled();
  expect(container.textContent).toContain("cannot read PDFs.");
  await act(async () => settings.reset(SETTINGS.composerRunChoice("composer-test")));
  await render({ model: { config, models: readers, canSaveDefault: false } });
  expect(container.textContent).not.toContain("cannot read PDFs.");
  expect(button("Save as session default")).toBeUndefined();
  await press("Enter");
  expect(onSend).toHaveBeenCalledExactlyOnceWith({
    text: "Change direction", attachments: [expect.objectContaining({ name: "offer.pdf" })],
  }, null);
});

it("labels the model's default effort when nothing is chosen", async () => {
  const withDefault = models.map((option) => ({ ...option, defaults: { reasoningEffort: "medium" } }));
  container = document.createElement("div");
  document.body.append(container);
  root = createRoot(container);
  await act(async () => root.render(<SessionComposer draftKey="composer-default" runActive={false} canSteer={false} error={null}
    onSend={vi.fn()} onStop={vi.fn()}
    model={{ config: { model: config.model }, models: withDefault, canSaveDefault: false, onSaveDefault: vi.fn() }} />));
  const pill = [...container.querySelectorAll("button")].find((node) => node.getAttribute("aria-label")?.startsWith("Model:"))!;
  expect(pill.textContent).toContain("Medium");
  expect(button("Model default · Medium")).toBeDefined();
});
