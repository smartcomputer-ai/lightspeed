// @vitest-environment jsdom
import { act, useState, type ComponentProps } from "react";
import { createRoot, type Root } from "react-dom/client";
import { afterEach, beforeEach, expect, it, vi } from "vitest";
import { waitForUi } from "@/test/wait-for-ui";
import { ConfirmDialog } from "./confirm-dialog";

let root: Root;
let container: HTMLDivElement;
beforeEach(() => {
  vi.stubGlobal("IS_REACT_ACT_ENVIRONMENT", true);
  container = document.createElement("div");
  document.body.append(container);
  root = createRoot(container);
});
afterEach(async () => {
  await act(async () => root.unmount());
  container.remove();
  vi.unstubAllGlobals();
});

type Options = Partial<ComponentProps<typeof ConfirmDialog>>;

function Screen(options: Options) {
  const [open, setOpen] = useState(false);
  return (
    <>
      <button id="open" onClick={() => setOpen(true)}>Delete…</button>
      <ConfirmDialog title="Delete this bot?" confirmLabel="Delete bot" onConfirm={() => undefined} {...options} open={open} onOpenChange={setOpen} />
    </>
  );
}

const opener = () => container.querySelector<HTMLButtonElement>("#open")!;
const dialog = () => document.querySelector<HTMLElement>('[role="alertdialog"]');
const button = (name: string) => [...dialog()!.querySelectorAll("button")].find((each) => each.textContent?.trim() === name)!;
const press = (name: string) => act(async () => button(name).click());
const escape = () => act(async () => void document.activeElement!.dispatchEvent(new KeyboardEvent("keydown", { key: "Escape", bubbles: true, cancelable: true })));
const closed = () => waitForUi(() => expect(dialog()).toBeNull());

async function show(options: Options = {}) {
  await act(async () => root.render(<Screen {...options} />));
  await act(async () => {
    opener().focus();
    opener().click();
  });
  await waitForUi(() => expect(dialog()).not.toBeNull());
}

/// A promise settled from the test.
function deferred() {
  let resolve!: () => void;
  let reject!: (reason: unknown) => void;
  const promise = new Promise<void>((yes, no) => {
    resolve = yes;
    reject = no;
  });
  return { promise, resolve, reject };
}

it("starts on Cancel and gives the focus back when dismissed", async () => {
  const onConfirm = vi.fn();
  await show({ onConfirm });
  await waitForUi(() => expect(document.activeElement).toBe(button("Cancel")));
  await press("Cancel");
  await closed();
  expect(onConfirm).not.toHaveBeenCalled();
  await waitForUi(() => expect(document.activeElement).toBe(opener()));
});

it("closes at once after a handler that returns nothing", async () => {
  const onConfirm = vi.fn();
  await show({ onConfirm });
  await press("Delete bot");
  await closed();
  expect(onConfirm).toHaveBeenCalledTimes(1);
});

it("stays, busy, until the action settles", async () => {
  const running = deferred();
  const onConfirm = vi.fn(() => running.promise);
  await show({ onConfirm });
  await press("Delete bot");
  expect(button("Delete bot").getAttribute("aria-busy")).toBe("true");
  expect(button("Cancel").disabled).toBe(true);
  // Neither a second press nor Escape gets through.
  await press("Delete bot");
  await escape();
  expect(onConfirm).toHaveBeenCalledTimes(1);
  expect(dialog()).not.toBeNull();
  await act(async () => running.resolve());
  await closed();
});

it("keeps the dialog open with the reason when the action fails", async () => {
  const onConfirm = vi.fn<() => Promise<void>>().mockRejectedValueOnce(new Error("The server can't be reached.")).mockResolvedValueOnce();
  await show({ onConfirm });
  await press("Delete bot");
  expect(dialog()!.querySelector('[role="alert"]')!.textContent).toBe("The server can't be reached.");
  expect(button("Cancel").disabled).toBe(false);
  await press("Delete bot");
  await closed();
  // The next question starts without it.
  await act(async () => opener().click());
  await waitForUi(() => expect(dialog()).not.toBeNull());
  expect(dialog()!.querySelector('[role="alert"]')).toBeNull();
});

it("reports a handler that throws straight away", async () => {
  await show({ onConfirm: () => { throw new Error("Nothing selected."); } });
  await press("Delete bot");
  expect(dialog()!.querySelector('[role="alert"]')!.textContent).toBe("Nothing selected.");
});

it("leaves a later question alone when an earlier action settles", async () => {
  const running = deferred();
  const onOpenChange = vi.fn();
  const render = (open: boolean) => act(async () => root.render(
    <ConfirmDialog open={open} onOpenChange={onOpenChange} title="Delete this bot?" confirmLabel="Delete bot" onConfirm={() => running.promise} />,
  ));
  await render(true);
  await waitForUi(() => expect(dialog()).not.toBeNull());
  await press("Delete bot");
  // The screen closes it itself and asks again.
  await render(false);
  await render(true);
  await act(async () => running.resolve());
  expect(onOpenChange).not.toHaveBeenCalled();
});

it("holds the action back while confirmDisabled", async () => {
  await show({ confirmDisabled: true });
  expect(button("Delete bot").disabled).toBe(true);
});
