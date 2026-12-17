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

it("says when the copy failed, keeping the focus on the button", async () => {
  writeText.mockRejectedValue(new Error("denied"));
  // The fallback for pages without the clipboard API fails as well.
  document.execCommand = vi.fn(() => false);
  await render();
  await act(async () => button().focus());
  await act(async () => button().click());
  expect(button().getAttribute("aria-label")).toBe("Copy failed");
  expect(document.activeElement).toBe(button());
});
