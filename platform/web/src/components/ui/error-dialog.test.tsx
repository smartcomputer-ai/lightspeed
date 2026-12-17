// @vitest-environment jsdom
import { act, useState, type ComponentProps } from "react";
import { createRoot, type Root } from "react-dom/client";
import { afterEach, beforeEach, expect, it, vi } from "vitest";
import { waitForUi } from "@/test/wait-for-ui";
import { ErrorDialog } from "./error-dialog";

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

function Screen(options: Partial<ComponentProps<typeof ErrorDialog>>) {
  const [open, setOpen] = useState(false);
  return (
    <>
      <button id="open" onClick={() => setOpen(true)}>Save</button>
      <ErrorDialog title="Couldn't save the bot" message="Your changes are still here." {...options} open={open} onOpenChange={setOpen} />
    </>
  );
}

const dialog = () => document.querySelector<HTMLElement>('[role="alertdialog"]');
const button = (name: string) => [...dialog()!.querySelectorAll("button")].find((each) => each.textContent?.trim() === name);
const open = async () => {
  await act(async () => container.querySelector<HTMLButtonElement>("#open")!.click());
  await waitForUi(() => expect(dialog()).not.toBeNull());
};

async function show(options: Partial<ComponentProps<typeof ErrorDialog>> = {}) {
  await act(async () => root.render(<Screen {...options} />));
  await open();
}

it("is named and described by its title and message, starting on Close", async () => {
  await show({ actions: <button>Try again</button> });
  const text = (attribute: string) => document.getElementById(dialog()!.getAttribute(attribute)!)!.textContent;
  expect(text("aria-labelledby")).toBe("Couldn't save the bot");
  expect(text("aria-describedby")).toBe("Your changes are still here.");
  await waitForUi(() => expect(document.activeElement).toBe(button("Close")));
  // No report, so nothing to show.
  expect(button("Show details")).toBeUndefined();
});

it("lists the causes with their hints", async () => {
  await show({ causesLabel: "Fields to fix", causes: [{ label: "Schedule", message: "has four fields, not five", hint: "triggers[0].cron" }, { label: "Model", message: "is missing" }] });
  expect(dialog()!.textContent).toContain("Fields to fix");
  expect([...dialog()!.querySelectorAll("li")].map((item) => item.textContent)).toEqual([
    "Schedule: has four fields, not fivetriggers[0].cron",
    "Model: is missing",
  ]);
});

it("shows the report on request, hidden again the next time", async () => {
  await show({ details: "HTTP 429" });
  expect(dialog()!.querySelector("pre")).toBeNull();
  await act(async () => button("Show details")!.click());
  expect(dialog()!.querySelector("pre")!.textContent).toBe("HTTP 429");
  const toggle = button("Hide details")!;
  expect(toggle.getAttribute("aria-expanded")).toBe("true");
  expect(document.getElementById(toggle.getAttribute("aria-controls")!)!.dataset.slot).toBe("code-block");
  await act(async () => button("Close")!.click());
  await waitForUi(() => expect(dialog()).toBeNull());
  await open();
  expect(dialog()!.querySelector("pre")).toBeNull();
});
