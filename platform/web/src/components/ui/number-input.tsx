import { useRef, useState, type ComponentProps } from "react";
import { Input } from "@/components/ui/input";
import { cn } from "@/lib/utils";

/// What reads as a number. "", "-" and "." are only the start of one.
const NUMBER = /^[-+]?(\d+\.?\d*|\.\d+)(e[-+]?\d+)?$/i;
const WHOLE_NUMBER = /^[-+]?\d+$/;

/// How many decimal places a number is written with: 2 for 0.25.
function places(value: number): number {
  const [digits = "", exponent = "0"] = String(value).split("e");
  return Math.max(0, (digits.split(".")[1]?.length ?? 0) - Number(exponent));
}

type NumberInputProps = Omit<ComponentProps<typeof Input>, "type" | "value" | "defaultValue" | "onChange" | "min" | "max" | "step"> & {
  min?: number;
  max?: number;
  /** What the arrow keys add or take away: ten times it with Shift, a tenth with Alt. */
  step?: number;
  /** Whole numbers only: a typed decimal is not taken, and Alt steps as usual. */
  integer?: boolean;
  /** Decimal places to fill up to while the field is not being edited; the step's by default. */
  decimals?: number;
} & (
  | { nullable?: false; value: number; onValueChange: (value: number) => void }
  /** The field may be left blank, which is `null`: "no limit", "use the default". */
  | { nullable: true; value: number | null; onValueChange: (value: number | null) => void }
);

/// A number field that can be typed into freely. While it is being edited it
/// shows exactly what was typed, so a half-typed "-" or "0." stays put
/// instead of snapping back to the last value.
///
/// Meanwhile its owner always holds what leaving the field would keep: the
/// number as typed, held to `min` and `max`; or, while the text is not a
/// number, the value from before the edit. Escape puts that value back, and
/// then does not also close a dialog around the field.
///
/// It is a text field, not a `type="number"` one: a browser reports a
/// half-typed number there as blank, and changes the value when the page is
/// scrolled over it. Everything an Input takes (id, placeholder, aria-*) goes
/// through, so it works in a Field with a label.
export function NumberInput({
  value,
  onValueChange,
  nullable = false,
  min = -Infinity,
  max = Infinity,
  step = 1,
  integer = false,
  decimals = integer ? 0 : places(step),
  className,
  onFocus,
  onBlur,
  onKeyDown,
  ...props
}: NumberInputProps) {
  /// What has been typed, until the field is left; null with nothing typed.
  const [draft, setDraft] = useState<string | null>(null);
  const [editing, setEditing] = useState(false);
  /// The value from before the edit, to go back to.
  const entered = useRef(value);

  const bound = (next: number) => Math.min(max, Math.max(min, next));
  const report = (next: number | null) => {
    // Opening and leaving the field is not a change.
    if (!Object.is(next, value)) (onValueChange as (value: number | null) => void)(next);
  };

  /// The value a text stands for, or the one from before the edit when it is
  /// not a number. Typed numbers are held to the range but never rounded.
  const read = (text: string): number | null => {
    const trimmed = text.trim();
    if (trimmed === "" && nullable) return null;
    if (!(integer ? WHOLE_NUMBER : NUMBER).test(trimmed)) return entered.current;
    const parsed = Number(trimmed);
    // Adding 0 turns a typed "-0" into 0.
    return Number.isFinite(parsed) ? bound(parsed + 0) : entered.current;
  };

  const stepBy = (direction: 1 | -1, size: "step" | "ten" | "tenth") => {
    const from = (draft === null ? value : read(draft)) ?? 0;
    const amount = size === "ten" ? step * 10 : size === "tenth" ? step / 10 : step;
    // Keep the digits the value and the step have, and drop what adding two
    // floating-point numbers leaves behind them (0.1 + 0.2).
    const keep = Math.max(places(from), places(step) + (size === "tenth" ? 1 : 0));
    setDraft(null);
    report(bound(Number((from + direction * amount).toFixed(Math.min(keep, 20)))));
  };

  // Being edited it shows the value as it is. Otherwise zeros fill it up to
  // `decimals`; digits beyond them are shown, since the value has them.
  const shown = value === null ? "" : editing || places(value) >= decimals ? String(value) : value.toFixed(decimals);

  return (
    <Input
      data-slot="number-input"
      autoComplete="off"
      {...props}
      type="text"
      inputMode={integer ? "numeric" : "decimal"}
      value={draft ?? shown}
      className={cn("tabular-nums", className)}
      onFocus={(event) => {
        entered.current = value;
        setEditing(true);
        onFocus?.(event);
      }}
      onChange={(event) => {
        // Text written in while the field is not being edited (a browser
        // filling in a form) leaves no draft behind.
        if (editing) setDraft(event.target.value);
        report(read(event.target.value));
      }}
      onBlur={(event) => {
        setDraft(null);
        setEditing(false);
        onBlur?.(event);
      }}
      onKeyDown={(event) => {
        onKeyDown?.(event);
        if (event.defaultPrevented || props.readOnly || props.disabled) return;
        if (event.key === "Enter") {
          // Settles the edit; a form around the field still submits.
          setDraft(null);
          entered.current = value;
        } else if (event.key === "Escape") {
          // With nothing to undo, Escape belongs to what is around the field.
          const before = entered.current === null ? "" : String(entered.current);
          if (Object.is(value, entered.current) && (draft === null || draft === before)) return;
          event.stopPropagation();
          setDraft(null);
          report(entered.current);
        } else if (event.key === "ArrowUp" || event.key === "ArrowDown") {
          event.preventDefault();
          stepBy(event.key === "ArrowUp" ? 1 : -1, event.shiftKey ? "ten" : event.altKey && !integer ? "tenth" : "step");
        }
      }}
    />
  );
}
