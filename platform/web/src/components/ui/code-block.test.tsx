// @vitest-environment jsdom
import { act } from "react";
import { createRoot, type Root } from "react-dom/client";
import { afterEach, beforeEach, expect, it, vi } from "vitest";
import { CodeBlock } from "./code-block";

let root: Root;
let container: HTMLDivElement;
const writeText = vi.fn<(text: string) => Promise<void>>();
beforeEach(() => {
  vi.useFakeTimers();
  vi.stubGlobal("IS_REACT_ACT_ENVIRONMENT", true);
  vi.stubGlobal("navigator", { clipboard: { writeText } });
  writeText.mockReset();
  container = document.createElement("div");
  document.body.append(container);
  root = createRoot(container);
});
afterEach(async () => {
  await act(async () => root.unmount());
  container.remove();
  Reflect.deleteProperty(document, "execCommand");
  vi.unstubAllGlobals();
  vi.useRealTimers();
});

const CODE = '{\n  "path": "notes/today.md"\n}';
const button = () => container.querySelector("button")!;
const render = () => act(async () => root.render(<CodeBlock language="JSON" code={CODE} />));

it("copies the code as it is and says so for a moment", async () => {
  writeText.mockResolvedValue();
  await render();
  expect(container.querySelector("pre")!.textContent).toBe(CODE);
  expect(button().getAttribute("aria-label")).toBe("Copy");
  await act(async () => button().click());
  expect(writeText).toHaveBeenCalledWith(CODE);
  expect(button().getAttribute("aria-label")).toBe("Copied");
  await act(async () => vi.advanceTimersByTime(2000));
  expect(button().getAttribute("aria-label")).toBe("Copy");
});

it("does not claim an updated preview was copied when the old request finishes", async () => {
  let finish!: () => void;
  writeText.mockImplementation(() => new Promise<void>((resolve) => { finish = resolve; }));
  await render();
  await act(async () => button().click());
  await act(async () => root.render(<CodeBlock code="Updated" />));
  await act(async () => finish());
  expect(button().getAttribute("aria-label")).toBe("Copy");
});

it("copies the selected text and restores focus without the clipboard API", async () => {
  vi.stubGlobal("navigator", {});
  let selected = "";
  document.execCommand = (command) => {
    const area = document.querySelector("textarea")!;
    // jsdom's select() sets the selection without moving focus.
    area.focus();
    selected = area.value.slice(area.selectionStart, area.selectionEnd);
    return command === "copy";
  };
  await render();
  await act(async () => button().focus());
  await act(async () => button().click());
  expect(selected).toBe(CODE);
  expect(document.querySelector("textarea")).toBeNull();
  expect(document.activeElement).toBe(button());
  expect(button().getAttribute("aria-label")).toBe("Copied");
});

it.each(["refuses", "throws"])("cleans up and restores focus when the copy fallback %s", async (failure) => {
  writeText.mockRejectedValue(new Error("denied"));
  document.execCommand = vi.fn(() => {
    if (failure === "throws") throw new Error("Copy unavailable");
    return false;
  });
  await render();
  await act(async () => button().focus());
  await act(async () => button().click());
  expect(button().getAttribute("aria-label")).toBe("Copy failed");
  expect(document.querySelector("textarea")).toBeNull();
  expect(document.activeElement).toBe(button());
});
