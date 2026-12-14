// @vitest-environment jsdom
import { act, createRef, type Ref } from "react";
import { createRoot, type Root } from "react-dom/client";
import { afterEach, beforeEach, expect, it, vi } from "vitest";
import { collectHelp, helpOutputProps, helpTarget, listenForHelp, type HelpTopic } from "./help-target";

let root: Root;
let container: HTMLDivElement;
beforeEach(() => {
  vi.stubGlobal("IS_REACT_ACT_ENVIRONMENT", true);
  // jsdom lays nothing out: an element counts as rendered unless it sits in a
  // [data-unrendered] subtree, which stands in for display: none.
  vi.spyOn(Element.prototype, "getClientRects").mockImplementation(function (this: Element) {
    return (this.closest("[data-unrendered]") ? [] : [new DOMRect(0, 0, 10, 10)]) as unknown as DOMRectList;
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

const topic = (title: string, priority?: number): HelpTopic => ({ title, content: `About ${title}`, priority });
const titles = () => collectHelp(container).map((entry) => entry.topic.title);

it("collects visible topics by priority, then in document order", async () => {
  const [first, second, prerequisite, third] = [topic("First"), topic("Second"), topic("Prerequisite", 5), topic("Third")];
  await act(async () => root.render(
    <>
      <button {...helpTarget(first)}>One</button>
      <section {...helpTarget(second)}>
        <span {...helpTarget(prerequisite)}>Needs a key</span>
      </section>
      <button {...helpTarget(third)}>Three</button>
    </>,
  ));
  expect(titles()).toEqual(["Prerequisite", "First", "Second", "Third"]);
});

it("leaves out topics the reader cannot see, and the help's own output", async () => {
  await act(async () => root.render(
    <>
      <button {...helpTarget(topic("Shown"))}>Shown</button>
      <div hidden><button {...helpTarget(topic("Hidden"))}>Hidden</button></div>
      <div inert><button {...helpTarget(topic("Inert"))}>Inert</button></div>
      <div data-unrendered=""><button {...helpTarget(topic("Not rendered"))}>Not rendered</button></div>
      <div style={{ visibility: "hidden" }}><button {...helpTarget(topic("Invisible"))}>Invisible</button></div>
      <div {...helpOutputProps}><button {...helpTarget(topic("Inside the manual"))}>Inside</button></div>
    </>,
  ));
  expect(titles()).toEqual(["Shown"]);
});

it("keeps topics under a modal overlay's aria-hidden marking of the page", async () => {
  // A modal dialog, menu or select hides the rest of the page from assistive
  // technology this way while it is open; the reader still sees it.
  await act(async () => root.render(
    <div aria-hidden="true">
      <button {...helpTarget(topic("Under the menu"))}>Under the menu</button>
    </div>,
  ));
  expect(titles()).toEqual(["Under the menu"]);
});

it("explains a control forwarded to a wrapper and its input once, but keeps distinct nested topics", async () => {
  const shared = topic("Search");
  await act(async () => root.render(
    <>
      <label {...helpTarget(shared)}><input {...helpTarget(shared)} /></label>
      <fieldset {...helpTarget(topic("Schedule"))}>
        <input {...helpTarget(topic("Time zone"))} />
      </fieldset>
    </>,
  ));
  const entries = collectHelp(container);
  expect(entries.map((entry) => entry.topic.title)).toEqual(["Search", "Schedule", "Time zone"]);
  expect(entries[0]!.element.tagName).toBe("LABEL");
});

it("includes the scope's own element and keeps an element's key across reads", async () => {
  const section = createRef<HTMLElement>();
  await act(async () => root.render(
    <section {...helpTarget(topic("Screen"), section)}><button {...helpTarget(topic("Action"))}>Act</button></section>,
  ));
  const first = collectHelp(section.current!);
  expect(first.map((entry) => entry.topic.title)).toEqual(["Screen", "Action"]);
  expect(collectHelp(section.current!).map((entry) => entry.key)).toEqual(first.map((entry) => entry.key));
});

it("forwards the element to the caller's ref and tells listeners as targets come and go", async () => {
  const objectRef = createRef<HTMLButtonElement>();
  const calls: Array<HTMLButtonElement | null> = [];
  const functionRef: Ref<HTMLButtonElement> = (element) => { calls.push(element); };
  const heard = vi.fn();
  const stop = listenForHelp(heard);
  await act(async () => root.render(
    <>
      <button {...helpTarget(topic("Object"), objectRef)}>Object</button>
      <button {...helpTarget(topic("Function"), functionRef)}>Function</button>
    </>,
  ));
  expect(objectRef.current?.textContent).toBe("Object");
  expect(calls.map((element) => element?.textContent)).toEqual(["Function"]);
  expect(heard).toHaveBeenCalledTimes(2);
  await act(async () => root.render(<></>));
  expect(objectRef.current).toBeNull();
  expect(calls.at(-1)).toBeNull();
  expect(heard).toHaveBeenCalledTimes(4);
  stop();
});

it("does not reattach a target that re-renders with the same topic", async () => {
  const same = topic("Stable");
  const heard = vi.fn();
  const stop = listenForHelp(heard);
  await act(async () => root.render(<button {...helpTarget(same)}>Stable</button>));
  await act(async () => root.render(<button {...helpTarget(same)} className="changed">Stable</button>));
  expect(heard).toHaveBeenCalledTimes(1);
  stop();
});
