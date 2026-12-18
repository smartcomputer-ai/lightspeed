// @vitest-environment jsdom
import { act, useState, type ComponentProps } from "react";
import { createRoot, type Root } from "react-dom/client";
import { afterEach, beforeEach, expect, it, vi } from "vitest";
import { waitForUi } from "@/test/wait-for-ui";
import { Dialog, DialogContent, DialogTitle } from "./dialog";
import { NumberInput, parseNumberDraft } from "./number-input";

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

type Options = Omit<ComponentProps<typeof NumberInput>, "value" | "onValueChange" | "onDraftChange" | "nullable">;

/// The field with an owner; `reported` is every value the owner was given.
async function show(initial: number | null, options: Options & { nullable?: boolean } = {}) {
  const reported: Array<number | null> = [];
  function Owner() {
    const [value, setValue] = useState(initial);
    const own = (next: number | null) => {
      reported.push(next);
      setValue(next);
    };
    return <NumberInput {...options} nullable value={value} onValueChange={own} {...(options.nullable ? {} : { nullable: false as never })} />;
  }
  await act(async () => root.render(<Owner />));
  return reported;
}

const field = () => document.querySelector<HTMLInputElement>("[data-slot=number-input]")!;
const focus = () => act(async () => field().focus());
const blur = () => act(async () => field().blur());
const type = (text: string) => act(async () => {
  Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, "value")!.set!.call(field(), text);
  field().dispatchEvent(new Event("input", { bubbles: true }));
});
const press = (key: string, modifiers: KeyboardEventInit = {}) =>
  act(async () => void field().dispatchEvent(new KeyboardEvent("keydown", { key, bubbles: true, cancelable: true, ...modifiers })));

it("keeps a half-typed number, reporting each whole one", async () => {
  const reported = await show(5, { min: -10, step: 0.1 });
  await focus();
  for (const text of ["-", "-0", "-0.", "-0.2", "-0.25"]) {
    await type(text);
    expect(field().value).toBe(text);
  }
  // "-" keeps the 5; "-0" and "-0." are 0.
  expect(reported).toEqual([0, -0.2, -0.25]);
  await blur();
  // Digits beyond the step's are the value's own: they stay, and show.
  expect(field().value).toBe("-0.25");
});

it("holds what it reports to the range, and shows it on the way out", async () => {
  const reported = await show(5, { min: 0, max: 30 });
  await focus();
  await type("45");
  expect(field().value).toBe("45");
  expect(reported).toEqual([30]);
  await blur();
  expect(field().value).toBe("30");
});

it("goes back to the value from before when left without a number", async () => {
  const reported = await show(30);
  await focus();
  await type("3");
  await type("");
  expect(field().value).toBe("");
  // Not the 3 passed on the way to an empty field.
  expect(reported).toEqual([3, 30]);
  await blur();
  expect(field().value).toBe("30");
});

it("reports null for a blank field only when it may be blank", async () => {
  const reported = await show(30, { nullable: true });
  await focus();
  await type("");
  await blur();
  expect(reported).toEqual([null]);
  expect(field().value).toBe("");
  // Stepping a blank field starts from zero.
  await focus();
  await press("ArrowUp");
  expect(reported).toEqual([null, 1]);
});

it("does not report opening and leaving the field", async () => {
  const reported = await show(12.5, { step: 0.05 });
  expect(field().value).toBe("12.50");
  await focus();
  expect(field().value).toBe("12.5");
  await blur();
  expect(field().value).toBe("12.50");
  expect(reported).toEqual([]);
});

it("steps with the arrow keys, by ten with Shift and a tenth with Alt", async () => {
  const reported = await show(0.2, { step: 0.1, max: 2 });
  await focus();
  await press("ArrowUp");
  await press("ArrowUp", { altKey: true });
  await press("ArrowUp", { shiftKey: true });
  await press("ArrowUp", { shiftKey: true });
  await press("ArrowDown");
  // No floating-point leftovers (0.1 + 0.2), and held to the maximum.
  expect(reported).toEqual([0.3, 0.31, 1.31, 2, 1.9]);
});

it("keeps quarter steps exact", async () => {
  const reported = await show(6.5, { step: 0.25 });
  expect(field().value).toBe("6.50");
  await focus();
  await press("ArrowUp");
  expect(reported).toEqual([6.75]);
});

it("takes whole numbers only with integer", async () => {
  const reported = await show(2, { integer: true });
  await focus();
  await type("2.5");
  expect(reported).toEqual([]);
  await press("ArrowUp", { altKey: true });
  expect(reported).toEqual([3]);
  expect(field().inputMode).toBe("numeric");
});

it("does not step when it is read-only", async () => {
  const reported = await show(2, { readOnly: true });
  await focus();
  await press("ArrowUp");
  expect(reported).toEqual([]);
});

it("lets a form validate the exact draft on blur, bounds steps and undoes to the original text", async () => {
  const changes: string[] = [];
  function Owner() {
    const [text, setText] = useState("");
    return <NumberInput integer min={1} max={50} value={text} onDraftChange={(next) => {
      changes.push(next);
      setText(next);
    }} />;
  }
  await act(async () => root.render(<Owner />));
  await focus();
  for (const text of ["-", "0", "1.5", "999"]) await type(text);
  await blur();
  expect(field().value).toBe("999");
  expect(changes).toEqual(["-", "0", "1.5", "999"]);
  await focus();
  await press("ArrowUp");
  expect(field().value).toBe("50");
  await press("Escape");
  expect(field().value).toBe("999");
  await type("0");
  await press("ArrowUp");
  expect(field().value).toBe("1");
  await type("");
  await blur();
  expect(changes.at(-1)).toBe("");
});

it("parses finite decimal drafts without treating empty, incomplete or hex input as numbers", () => {
  for (const draft of ["", " ", ".", "e", "0x10", "1e999", "Infinity"]) {
    expect(parseNumberDraft(draft)).toBeNaN();
  }
  expect(parseNumberDraft("0")).toBe(0);
  expect(parseNumberDraft("-0.25")).toBe(-0.25);
  expect(parseNumberDraft("1e-3")).toBe(0.001);
});

it("undoes an edit with Escape without closing the dialog around it", async () => {
  const onOpenChange = vi.fn();
  function Owner() {
    const [value, setValue] = useState(20);
    return (
      <Dialog open onOpenChange={onOpenChange}>
        <DialogContent><DialogTitle>Limits</DialogTitle><NumberInput value={value} onValueChange={setValue} /></DialogContent>
      </Dialog>
    );
  }
  await act(async () => root.render(<Owner />));
  await waitForUi(() => expect(field()).toBeTruthy());
  await focus();
  await type("45");
  await press("Escape");
  expect(field().value).toBe("20");
  expect(onOpenChange).not.toHaveBeenCalled();
  // Stepping is an edit too.
  await press("ArrowUp");
  await press("Escape");
  expect(field().value).toBe("20");
  expect(onOpenChange).not.toHaveBeenCalled();
  // Nothing left to undo: the dialog gets it.
  await press("Escape");
  expect(onOpenChange).toHaveBeenCalledTimes(1);
});
