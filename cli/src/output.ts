/** A message for the person at the terminal, shown without a stack trace. */
export class CliError extends Error {
  override readonly name = "CliError";
}

/** The command was called the wrong way. Ends with exit code 2, like a mistake that the option parser finds. */
export class UsageError extends CliError {}

/** What a command takes from the process, so a test can stand in for it. */
export interface Host {
  readonly env: NodeJS.ProcessEnv;
  readonly stdin: NodeJS.ReadableStream & { readonly isTTY?: boolean };
  readonly stdout: NodeJS.WritableStream;
  readonly stderr: NodeJS.WritableStream;
  cwd(): string;
}

type Column<Row> = readonly [key: keyof Row & string, title: string];

const SHORT_ESCAPES: Record<string, string> = { "\n": "\\n", "\r": "\\r", "\t": "\\t" };

/** Make control characters visible, so text from a server cannot drive the terminal. */
export function escapeControls(text: string): string {
  return text.replace(/\p{Cc}/gu, character => SHORT_ESCAPES[character] ?? `\\u{${character.charCodeAt(0).toString(16)}}`);
}

export function printLine(text = "", out: NodeJS.WritableStream = process.stdout): void {
  out.write(`${text}\n`);
}

export function printJson(value: unknown, out: NodeJS.WritableStream = process.stdout): void {
  // JSON leaves DEL and the C1 controls unescaped, and terminals act on them.
  const json = JSON.stringify(value, null, 2).replace(/[\x7f-\x9f]/g, character => `\\u00${character.charCodeAt(0).toString(16)}`);
  printLine(json, out);
}

export function printTable<Row extends object>(
  rows: readonly Row[], columns: readonly Column<Row>[], emptyText: string, out: NodeJS.WritableStream = process.stdout,
): void {
  if (!rows.length) return printLine(emptyText, out);
  const lines = [columns.map(([, title]) => title), ...rows.map(row => columns.map(([key]) => cell(row[key])))];
  const widths = columns.map((_, index) => Math.max(...lines.map(line => width(line[index]!))));
  for (const line of lines) {
    printLine(line.map((text, index) => text + " ".repeat(widths[index]! - width(text))).join("  ").trimEnd(), out);
  }
}

/** Print an object as labelled lines, with nested objects and lists indented. */
export function printRecord(value: object, out: NodeJS.WritableStream = process.stdout): void {
  printLine(render(value, ""), out);
}

function render(value: unknown, indent: string): string {
  if (value === null || typeof value !== "object") return indent + cell(value);
  if (Array.isArray(value)) return value.map(item => render(item, indent)).join("\n\n") || `${indent}(none)`;
  const lines = Object.entries(value).filter(([, field]) => field !== undefined).map(([key, field]: [string, unknown]) =>
    indent + label(key) + (field !== null && typeof field === "object" ? `:\n${render(field, `${indent}  `)}` : `: ${cell(field)}`));
  return lines.join("\n") || `${indent}(none)`;
}

/** `displayName` becomes `Display name`. */
function label(key: string): string {
  const words = escapeControls(key).replace(/(?<!^)\p{Lu}/gu, " $&").toLowerCase();
  return words.charAt(0).toUpperCase() + words.slice(1);
}

function cell(value: unknown): string {
  if (value === null || value === undefined) return "—";
  return escapeControls(typeof value === "string" ? value : JSON.stringify(value));
}

function width(text: string): number {
  return [...text].length;
}
