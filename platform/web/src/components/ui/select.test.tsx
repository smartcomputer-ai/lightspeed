// @vitest-environment jsdom
import { act, useState } from "react";
import { createRoot } from "react-dom/client";
import { describe, expect, it } from "vitest";
import { renderToString } from "react-dom/server";
import {
  Select,
  SelectContent,
  SelectItem,
  SelectTrigger,
  SelectValue,
} from "./select";

/// The visible trigger label (the hidden form input legitimately carries the
/// raw value).
const triggerText = (node: React.ReactElement) =>
  renderToString(node).match(/data-slot="select-value"[^>]*>([^<]*)</)?.[1] ?? "";

describe("Select value label", () => {
  it("shows the selected item's label in the closed trigger, not its raw value", () => {
    const templates = [
      { key: "incus-dev:dev-small-v1", name: "Development VM (small)" },
      { key: "incus-dev:dev-large-v1", name: "Development VM (large)" },
    ];
    const label = triggerText(
      <Select value="incus-dev:dev-large-v1">
        <SelectTrigger><SelectValue /></SelectTrigger>
        <SelectContent>
          {templates.map((template) => (
            <SelectItem key={template.key} value={template.key}>{template.name}</SelectItem>
          ))}
        </SelectContent>
      </Select>,
    );
    expect(label).toBe("Development VM (large)");
  });

  it("keeps a SelectValue render function authoritative", () => {
    const label = triggerText(
      <Select value="b">
        <SelectTrigger>
          <SelectValue>{(value: string) => `custom ${value}`}</SelectValue>
        </SelectTrigger>
        <SelectContent>
          <SelectItem value="a">Alpha</SelectItem>
          <SelectItem value="b">Beta</SelectItem>
        </SelectContent>
      </Select>,
    );
    expect(label).toBe("custom b");
  });

  it("finds items nested in fragments and static lists", () => {
    const label = triggerText(
      <Select value="readOnly">
        <SelectTrigger><SelectValue /></SelectTrigger>
        <SelectContent>
          <>
            <SelectItem value="none">No file tools</SelectItem>
            <SelectItem value="readOnly">Read only</SelectItem>
          </>
          <SelectItem value="edit">Edit files</SelectItem>
        </SelectContent>
      </Select>,
    );
    expect(label).toBe("Read only");
  });
});

describe("Select value changes", () => {
  type Change = [value: unknown, reason: string];

  /// Mirrors the credential pickers: the saved value shows as a temporary
  /// "(unavailable)" item only while it is still selected.
  function Picker({ changes }: { changes: Change[] }) {
    const [value, setValue] = useState<string | null>("revoked");
    return (
      <Select
        open
        value={value}
        onValueChange={(next, details) => {
          changes.push([next, details.reason]);
          setValue(next);
        }}
      >
        <SelectTrigger><SelectValue placeholder="Choose a credential" /></SelectTrigger>
        <SelectContent>
          {value === "revoked" && <SelectItem value="revoked">revoked (unavailable)</SelectItem>}
          <SelectItem value={null}>None</SelectItem>
          <SelectItem value="b">Credential B</SelectItem>
        </SelectContent>
      </Select>
    );
  }

  async function pick(label: string, changes: Change[]) {
    const container = document.createElement("div");
    document.body.append(container);
    const root = createRoot(container);
    await act(async () => root.render(<Picker changes={changes} />));
    const item = [...document.querySelectorAll<HTMLElement>("[data-slot=select-item]")]
      .find((node) => node.textContent === label);
    await act(async () => item!.click());
    const shown = container.querySelector("[data-slot=select-value]")?.textContent;
    await act(async () => root.unmount());
    container.remove();
    return shown;
  }

  it("keeps the picked value when the previously selected item disappears", async () => {
    const changes: Change[] = [];
    expect(await pick("Credential B", changes)).toBe("Credential B");
    expect(changes).toEqual([["b", "item-press"]]);
  });

  it("still reports a value of null the user picks", async () => {
    const changes: Change[] = [];
    await pick("None", changes);
    expect(changes).toEqual([[null, "item-press"]]);
  });
});
