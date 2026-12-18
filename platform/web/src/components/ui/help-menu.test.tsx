// @vitest-environment jsdom
import { act, useRef } from "react";
import { createRoot, type Root } from "react-dom/client";
import { afterEach, beforeEach, expect, it, vi } from "vitest";
import { waitForUi } from "@/test/wait-for-ui";
import { HelpMenu } from "./help-menu";
import { helpTarget, type HelpTopic } from "./help-target";

let root: Root;
let container: HTMLDivElement;
beforeEach(() => {
  vi.stubGlobal("IS_REACT_ACT_ENVIRONMENT", true);
  // jsdom lays nothing out: every connected element counts as rendered.
  vi.spyOn(Element.prototype, "getClientRects").mockImplementation(function (this: Element) {
    return (this.isConnected ? [new DOMRect(0, 0, 10, 10)] : []) as unknown as DOMRectList;
  });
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

const SELECT: HelpTopic = { title: "Select calls", content: "Tick the calls you trust." };
const APPROVE: HelpTopic = { title: "Approve a selection", content: () => <ol><li>Check the total.</li><li>Approve.</li></ol> };
const RESET: HelpTopic = { title: "Reset the example", content: "Start over." };

/// A small documented screen; `topics` picks which features it shows.
function Screen({ topics }: { topics: HelpTopic[] }) {
  const scope = useRef<HTMLDivElement>(null);
  return (
    <div ref={scope}>
      <HelpMenu scope={scope} manualTitle="Tool approvals" />
      {topics.map((topic) => <button key={topic.title} {...helpTarget(topic)}>{topic.title}</button>)}
    </div>
  );
}

const render = (topics: HelpTopic[]) => act(async () => root.render(<Screen topics={topics} />));
const helpButton = () => container.querySelector<HTMLButtonElement>('[aria-label="Help"]')!;
const menuItems = () => [...document.querySelectorAll<HTMLElement>('[role="menuitem"]')];
const manual = () => [...document.querySelectorAll<HTMLElement>('[role="dialog"]')].find((dialog) => dialog.textContent?.includes("Tool approvals"));
const step = () => document.querySelector<HTMLElement>("[data-slot=help-tour-step]");
const buttonIn = (scope: ParentNode, name: string) =>
  [...scope.querySelectorAll<HTMLButtonElement>("button")].find((button) => button.textContent?.trim() === name || button.getAttribute("aria-label") === name)!;

async function openMenu() {
  await act(async () => helpButton().click());
  return waitForUi(() => {
    expect(menuItems().length).toBeGreaterThan(0);
    return menuItems().map((item) => item.textContent?.trim());
  });
}

async function choose(name: string) {
  await openMenu();
  const item = menuItems().find((candidate) => candidate.textContent?.trim() === name)!;
  await act(async () => item.click());
}

it("offers the manual alone for one topic, and the tour from two", async () => {
  await render([SELECT]);
  expect(await openMenu()).toEqual(["Page manual"]);
  await act(async () => document.dispatchEvent(new KeyboardEvent("keydown", { key: "Escape", bubbles: true })));
  await render([SELECT, APPROVE]);
  await waitForUi(() => expect(menuItems()).toHaveLength(0));
  expect(await openMenu()).toEqual(["Page manual", "Start guided tour"]);
});

it("lists the screen's topics in the manual, rich content included", async () => {
  await render([SELECT, APPROVE]);
  await choose("Page manual");
  const dialog = await waitForUi(() => manual()!);
  expect([...dialog.querySelectorAll("h3")].map((heading) => heading.textContent)).toEqual(["Select calls", "Approve a selection"]);
  expect(dialog.querySelector("ol")?.textContent).toBe("Check the total.Approve.");
  expect(buttonIn(dialog, "Start guided tour")).toBeDefined();
});

it("tours the topics in order and returns focus to Help when finished", async () => {
  await render([SELECT, APPROVE]);
  await choose("Start guided tour");
  await waitForUi(() => expect(step()?.textContent).toContain("Step 1 of 2"));
  expect(step()!.querySelector("h2")?.textContent).toBe("Select calls");
  expect(buttonIn(container, "Select calls").hasAttribute("data-help-current")).toBe(true);
  expect(buttonIn(step()!, "Previous").disabled).toBe(true);
  // Started from the menu, there is no manual to go back to.
  expect(buttonIn(step()!, "Back to manual")).toBeUndefined();

  await act(async () => buttonIn(step()!, "Next").click());
  await waitForUi(() => expect(step()?.textContent).toContain("Step 2 of 2"));
  expect(step()!.querySelector("h2")?.textContent).toBe("Approve a selection");
  expect(buttonIn(container, "Select calls").hasAttribute("data-help-current")).toBe(false);

  await act(async () => buttonIn(step()!, "Finish").click());
  await waitForUi(() => expect(step()).toBeNull());
  expect(document.activeElement).toBe(helpButton());
});

it("starts the tour at a manual topic's Show me, and goes back to the manual", async () => {
  await render([SELECT, APPROVE]);
  await choose("Page manual");
  const dialog = await waitForUi(() => manual()!);
  await act(async () => buttonIn(dialog, "Show me: Approve a selection").click());
  await waitForUi(() => expect(step()?.textContent).toContain("Step 2 of 2"));
  expect(manual()).toBeUndefined();

  // The compact arrow controls keep their names and the original return target.
  await act(async () => buttonIn(step()!, "Previous").click());
  await waitForUi(() => expect(step()?.textContent).toContain("Step 1 of 2"));
  expect(buttonIn(step()!, "Next")).toBeDefined();
  await act(async () => buttonIn(step()!, "Back to manual").click());
  const again = await waitForUi(() => manual()!);
  expect(step()).toBeNull();
  await waitForUi(() => expect(document.activeElement).toBe(buttonIn(again, "Show me: Approve a selection")));
});

it("ends the tour on Escape", async () => {
  await render([SELECT, APPROVE]);
  await choose("Start guided tour");
  await waitForUi(() => expect(step()).not.toBeNull());
  await act(async () => (document.activeElement ?? document.body).dispatchEvent(new KeyboardEvent("keydown", { key: "Escape", bubbles: true })));
  await waitForUi(() => expect(step()).toBeNull());
});

it("follows the screen during the tour: a feature that appears joins it", async () => {
  await render([SELECT, APPROVE]);
  await choose("Start guided tour");
  await waitForUi(() => expect(step()?.textContent).toContain("Step 1 of 2"));
  await render([SELECT, APPROVE, RESET]);
  await waitForUi(() => expect(step()?.textContent).toContain("Step 1 of 3"));
});
