// @vitest-environment jsdom
import { act } from "react";
import { createRoot, type Root } from "react-dom/client";
import { afterEach, beforeEach, expect, it, vi } from "vitest";
import { MarkdownContent } from "./markdown-content";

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

async function render(markdown: string, freshFrom?: number | null) {
  await act(async () => root.render(<MarkdownContent freshFrom={freshFrom}>{markdown}</MarkdownContent>));
}

const fresh = () => [...container.querySelectorAll(".stream-word")].map((element) => element.textContent);

it("draws settled text without any spans", async () => {
  await render("The quick **brown** fox");
  expect(container.querySelector("span")).toBeNull();
});

it("marks the words past the offset and leaves earlier blocks untouched", async () => {
  const markdown = "A settled paragraph.\n\nThe quick **brown** fox";
  await render(markdown, markdown.indexOf("brown"));
  const [settled, writing] = container.querySelectorAll("p");
  expect(settled!.querySelector("span")).toBeNull();
  expect(writing!.textContent).toBe("The quick brown fox");
  expect([...writing!.querySelectorAll("span")].map((span) => span.textContent)).toEqual(["The ", "quick ", "brown", " fox"]);
  expect(fresh()).toEqual(["brown", " fox"]);
  expect(writing!.querySelector("strong .stream-word")!.textContent).toBe("brown");
});

it("keeps code blocks exact and fades inline code as one piece", async () => {
  await render("Run `npm test` now\n\n```\nlet a = 1\n```", 0);
  expect(container.querySelector("pre span")).toBeNull();
  expect(container.querySelector("pre")!.textContent).toBe("let a = 1\n");
  const code = container.querySelector("p code")!;
  expect(code.classList.contains("stream-word")).toBe(true);
  expect(code.querySelector("span")).toBeNull();
  expect(fresh()).toEqual(["Run ", "npm test", " now"]);
});

it("marks words inside lists and tables", async () => {
  await render("- first item\n- second item\n\n| a | b |\n| - | - |\n| one | two |", 0);
  expect(fresh()).toEqual(["first ", "item", "second ", "item", "a", "b", "one", "two"]);
});

it("keeps each word's element as the text grows, so a running fade stays on its word", async () => {
  await render("One two ", 0);
  const before = [...container.querySelectorAll("span")];
  expect(fresh()).toEqual(["One ", "two"]);
  await render("One two three ", "One ".length);
  const after = [...container.querySelectorAll("span")];
  expect(after.slice(0, 2)).toEqual(before);
  expect(fresh()).toEqual(["two ", "three"]);
});

it("does not fade a phrase again when markdown restructures it", async () => {
  // Until the closing marker arrives the phrase is plain text with asterisks.
  await render("Read **the manual", 0);
  const markdown = "Read **the manual** first";
  await render(markdown, markdown.indexOf("first"));
  expect(container.querySelector("strong")!.textContent).toBe("the manual");
  expect(fresh()).toEqual([" first"]);
});
