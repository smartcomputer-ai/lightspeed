// @vitest-environment jsdom
import { act, createElement } from "react";
import { createRoot } from "react-dom/client";
import { describe, expect, it, vi } from "vitest";
import { waitForUi } from "@/test/wait-for-ui";
import { CronBuilder, cronBuilderFromExpression, cronFromBuilder, type CronBuilderState } from "./cron-builder";

const base: CronBuilderState = {
  frequency: "daily",
  interval: 15,
  minute: 0,
  time: "09:30",
  weekday: 1,
  monthday: 1,
};

describe("visual cron builder", () => {
  it("keeps the starting interval during an empty edit and applies the bounded preview", async () => {
    vi.stubGlobal("IS_REACT_ACT_ENVIRONMENT", true);
    const container = document.body.appendChild(document.createElement("div"));
    const root = createRoot(container);
    const onChange = vi.fn();
    try {
      await act(async () => root.render(createElement(CronBuilder, { value: "*/15 * * * *", onChange })));
      await act(async () => container.querySelector("button")!.click());
      const input = await waitForUi(() => {
        const interval = document.querySelector<HTMLInputElement>("#cron-builder-interval");
        expect(interval).not.toBeNull();
        return interval!;
      });
      await act(async () => input.focus());
      const type = (text: string) => act(async () => {
        Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, "value")!.set!.call(input, text);
        input.dispatchEvent(new Event("input", { bubbles: true }));
      });
      await type("");
      expect(input.value).toBe("");
      expect(document.querySelector("code")?.textContent).toBe("*/15 * * * *");
      await type("70");
      expect(document.querySelector("code")?.textContent).toBe("*/59 * * * *");
      const apply = [...document.querySelectorAll("button")].find((button) => button.textContent === "Use schedule");
      await act(async () => apply!.click());
      expect(onChange).toHaveBeenCalledWith("*/59 * * * *");
    } finally {
      await act(async () => root.unmount());
      container.remove();
      vi.unstubAllGlobals();
    }
  });

  it("generates the supported five-field schedules", () => {
    expect(cronFromBuilder({ ...base, frequency: "minutes", interval: 10 })).toBe("*/10 * * * *");
    expect(cronFromBuilder({ ...base, frequency: "hourly", minute: 12 })).toBe("12 * * * *");
    expect(cronFromBuilder({ ...base, frequency: "daily" })).toBe("30 9 * * *");
    expect(cronFromBuilder({ ...base, frequency: "weekdays" })).toBe("30 9 * * 1-5");
    expect(cronFromBuilder({ ...base, frequency: "weekly", weekday: 4 })).toBe("30 9 * * 4");
    expect(cronFromBuilder({ ...base, frequency: "monthly", monthday: 20 })).toBe("30 9 20 * *");
  });

  it("initializes from common existing expressions", () => {
    expect(cronBuilderFromExpression("*/20 * * * *")).toMatchObject({ frequency: "minutes", interval: 20 });
    expect(cronBuilderFromExpression("45 6 * * 1-5")).toMatchObject({ frequency: "weekdays", time: "06:45" });
    expect(cronBuilderFromExpression("0 18 * * 5")).toMatchObject({ frequency: "weekly", weekday: 5, time: "18:00" });
    expect(cronBuilderFromExpression("15 7 12 * *")).toMatchObject({ frequency: "monthly", monthday: 12, time: "07:15" });
  });
});
