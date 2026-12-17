import { useState } from "react";
import { Button } from "@/components/ui/button";
import { InlineCode } from "@/components/ui/code-block";
import { Dialog, DialogClose, DialogContent, DialogDescription, DialogFooter, DialogHeader, DialogTitle, DialogTrigger } from "@/components/ui/dialog";
import { Field, FieldDescription, FieldError, FieldLabel } from "@/components/ui/field";
import { NumberInput } from "@/components/ui/number-input";
import { Table, TableBody, TableCard, TableCell, TableHead, TableHeader, TableRow } from "@/components/ui/table";
import { ComponentDocs } from "./component-docs";

/// The examples of the number field (ui/number-input) in the UI overview.
/// The settings, bots and prices are made up.

/// What the owner of a field holds, shown under it as it is typed.
function Held({ value }: { value: number | null }) {
  return <FieldDescription>Holds <InlineCode>{String(value)}</InlineCode></FieldDescription>;
}

/// The point of the field: what it shows while typing, beside what it reports.
export function NumberTypingExample() {
  const [offset, setOffset] = useState(5);
  const [turns, setTurns] = useState(20);
  const [tokens, setTokens] = useState<number | null>(null);
  return (
    <>
      <Field>
        <FieldLabel htmlFor="number-offset">Offset (-10 to 10)</FieldLabel>
        <NumberInput id="number-offset" value={offset} onValueChange={setOffset} min={-10} max={10} step={0.1} />
        <Held value={offset} />
      </Field>
      <Field>
        <FieldLabel htmlFor="number-turns">Max turns (1 to 50)</FieldLabel>
        <NumberInput id="number-turns" integer value={turns} onValueChange={setTurns} min={1} max={50} />
        <Held value={turns} />
      </Field>
      <Field>
        <FieldLabel htmlFor="number-tokens">Max output tokens</FieldLabel>
        <NumberInput id="number-tokens" nullable integer value={tokens} onValueChange={setTokens} min={1} step={100} placeholder="No limit" />
        <Held value={tokens} />
      </Field>
    </>
  );
}

export function NumberStepsExample() {
  const [temperature, setTemperature] = useState(0.7);
  const [budget, setBudget] = useState(12.5);
  const [seconds, setSeconds] = useState(90);
  return (
    <>
      <Field>
        <FieldLabel htmlFor="number-temperature">Temperature</FieldLabel>
        <NumberInput id="number-temperature" value={temperature} onValueChange={setTemperature} min={0} max={2} step={0.1} />
        <FieldDescription>Steps of 0.1; Alt for 0.01.</FieldDescription>
      </Field>
      <Field>
        <FieldLabel htmlFor="number-budget">Budget (USD)</FieldLabel>
        <NumberInput id="number-budget" value={budget} onValueChange={setBudget} min={0} step={0.25} />
        <FieldDescription>Steps of 0.25, so two decimals.</FieldDescription>
      </Field>
      <Field>
        <FieldLabel htmlFor="number-timeout">Timeout (seconds)</FieldLabel>
        <NumberInput id="number-timeout" integer value={seconds} onValueChange={setSeconds} min={0} max={3600} step={15} />
        <FieldDescription>Steps of 15; Shift for 150.</FieldDescription>
      </Field>
    </>
  );
}

export function NumberStatesExample() {
  const [retries, setRetries] = useState<number | null>(null);
  const missing = retries === null;
  return (
    <>
      <Field data-disabled="true">
        <FieldLabel htmlFor="number-disabled">Disabled</FieldLabel>
        <NumberInput id="number-disabled" value={8} onValueChange={() => undefined} disabled />
      </Field>
      <Field>
        <FieldLabel htmlFor="number-readonly">Read-only</FieldLabel>
        <NumberInput id="number-readonly" value={8} onValueChange={() => undefined} readOnly />
      </Field>
      <Field data-invalid={missing || undefined}>
        <FieldLabel htmlFor="number-required">Retries (required)</FieldLabel>
        <NumberInput
          id="number-required"
          nullable
          integer
          min={0}
          value={retries}
          onValueChange={setRetries}
          aria-invalid={missing || undefined}
          aria-describedby={missing ? "number-required-error" : undefined}
        />
        {missing && <FieldError id="number-required-error">Enter how often to retry.</FieldError>}
      </Field>
    </>
  );
}

type Limit = { bot: string; tokens: number; price: number };

const LIMITS: Limit[] = [
  { bot: "planner", tokens: 120_000, price: 3 },
  { bot: "writer", tokens: 80_000, price: 1.25 },
  { bot: "reviewer", tokens: 40_000, price: 0.5 },
];

const cost = (limit: Limit) => (limit.tokens / 1_000_000) * limit.price;
const usd = (value: number) => `$${value.toFixed(3)}`;

/// Fields in a table: each is named by its row, and the total follows along.
export function NumberTableExample() {
  const [limits, setLimits] = useState(LIMITS);
  const change = (bot: string, patch: Partial<Limit>) =>
    setLimits((rows) => rows.map((row) => (row.bot === bot ? { ...row, ...patch } : row)));
  return (
    <TableCard>
      <Table>
        <TableHeader>
          <TableRow>
            <TableHead>Bot</TableHead>
            <TableHead className="w-40 text-right">Tokens per run</TableHead>
            <TableHead className="w-40 text-right">USD per million</TableHead>
            <TableHead className="w-28 text-right">Cost per run</TableHead>
          </TableRow>
        </TableHeader>
        <TableBody>
          {limits.map((row) => (
            <TableRow key={row.bot}>
              <TableCell>{row.bot}</TableCell>
              <TableCell>
                <NumberInput aria-label={`Tokens per run, ${row.bot}`} className="h-8 text-right" integer min={0} step={1000} value={row.tokens} onValueChange={(tokens) => change(row.bot, { tokens })} />
              </TableCell>
              <TableCell>
                <NumberInput aria-label={`USD per million tokens, ${row.bot}`} className="h-8 text-right" min={0} step={0.05} value={row.price} onValueChange={(price) => change(row.bot, { price })} />
              </TableCell>
              <TableCell className="text-right tabular-nums">{usd(cost(row))}</TableCell>
            </TableRow>
          ))}
          <TableRow>
            <TableCell className="font-medium" colSpan={3}>All bots</TableCell>
            <TableCell className="text-right font-medium tabular-nums">{usd(limits.reduce((sum, row) => sum + cost(row), 0))}</TableCell>
          </TableRow>
        </TableBody>
      </Table>
    </TableCard>
  );
}

/// Escape in the field undoes the edit; only the next one closes the dialog.
export function NumberDialogExample() {
  const [days, setDays] = useState<number | null>(30);
  return (
    <Dialog>
      <DialogTrigger render={<Button variant="outline" />}>Edit retention</DialogTrigger>
      <DialogContent>
        <DialogHeader>
          <DialogTitle>Retention</DialogTitle>
          <DialogDescription>Change the number and press Escape: the edit is undone and the dialog stays. Press it again to close the dialog.</DialogDescription>
        </DialogHeader>
        <Field>
          <FieldLabel htmlFor="number-days">Keep sessions for (days)</FieldLabel>
          <NumberInput id="number-days" nullable integer min={1} max={3650} value={days} onValueChange={setDays} placeholder="Forever" />
          <FieldDescription>Leave it blank to keep them forever.</FieldDescription>
        </Field>
        <DialogFooter>
          <DialogClose render={<Button />}>Done</DialogClose>
        </DialogFooter>
      </DialogContent>
    </Dialog>
  );
}

const USAGE = `import { Field, FieldLabel } from "@/components/ui/field";
import { NumberInput } from "@/components/ui/number-input";

const [turns, setTurns] = useState(20);
const [tokens, setTokens] = useState<number | null>(null);

<Field>
  <FieldLabel htmlFor="max-turns">Max turns (1 to 50)</FieldLabel>
  <NumberInput id="max-turns" integer min={1} max={50} value={turns} onValueChange={setTurns} />
</Field>

// May be left blank, which is null.
<NumberInput nullable integer min={1} value={tokens} onValueChange={setTokens} placeholder="No limit" />`;

export function NumberInputDocs() {
  return (
    <ComponentDocs
      file="limits.tsx"
      code={USAGE}
      use={[
        "Use it for numbers people type or nudge: limits, timeouts, budgets, model settings.",
        "State the range and the unit in the label or the description. A number outside the range is held to it, which surprises less when the range is written down.",
        "Choose the step people would think in. The decimals follow from it: a step of 0.25 shows 12.50.",
        <>Make it <InlineCode>nullable</InlineCode> when blank has a meaning, and say which in the placeholder, such as No limit.</>,
      ]}
      avoid={[
        "Don't use it for digits nobody calculates with, such as a code or an id. Those are an Input.",
        "Don't keep a text copy of the value next to it. The field remembers what is being typed, and its owner always holds a value it can save.",
        <>Don't round in <InlineCode>onValueChange</InlineCode>. Digits beyond the step are kept and shown.</>,
      ]}
      accessibility={[
        "Up and Down change the value by the step, by ten times it with Shift and by a tenth of it with Alt. With whole numbers, Alt steps as usual.",
        "Escape puts back the value from before the edit, without closing a dialog around the field. With nothing to undo, it closes the dialog as always.",
        "Enter settles the edit and submits a form around the field. Leaving the field settles it too; left without a number, it goes back to the value from before.",
        "It is a text field, so phones show their number pad, and scrolling the page over it never changes the value. Screen readers do not announce its range: write it in the label or the description.",
        <>Name it with a FieldLabel through <InlineCode>id</InlineCode>, or with <InlineCode>aria-label</InlineCode> where a row or column already says what it is.</>,
      ]}
      props={[
        { name: "value", type: "number (or null when nullable)", description: "The number the owner holds." },
        { name: "onValueChange", type: "(value) => void", description: "Called while typing, each time the value changes. Always within the range." },
        { name: "nullable", type: "boolean", default: "false", description: <>Lets the field be blank, which is <InlineCode>null</InlineCode>.</> },
        { name: "integer", type: "boolean", default: "false", description: "Takes whole numbers only." },
        { name: "min, max", type: "number", optional: true, description: "The range a typed or stepped number is held to." },
        { name: "step", type: "number", default: "1", description: "What the arrow keys add or take away." },
        { name: "decimals", type: "number", default: "the step's", description: "Decimal places to fill up to with zeros while the field is not being edited." },
        {
          name: "…props",
          type: "Input's props",
          optional: true,
          description: <>Everything else an Input takes: <InlineCode>id</InlineCode>, <InlineCode>placeholder</InlineCode>, <InlineCode>disabled</InlineCode>, <InlineCode>readOnly</InlineCode>, <InlineCode>aria-*</InlineCode>.</>,
        },
      ]}
    />
  );
}
