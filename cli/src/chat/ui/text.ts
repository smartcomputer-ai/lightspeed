import { stripTerminalSequences, truncateToWidth, visibleWidth, wrapTextWithAnsi } from "@earendil-works/pi-tui";

/** Remove everything from outside text that could control the terminal. Keeps line breaks; tabs become spaces. */
export function clean(text: string): string {
  return stripTerminalSequences(text.replace(/\r\n?/g, "\n")).replace(/\t/g, "    ").replace(/[\u0000-\u0009\u000b-\u001f\u007f-\u009f]/g, "");
}

export function oneLine(text: string): string {
  return clean(text).replace(/\s+/g, " ").trim();
}

/** A line wider than the terminal ends the interface, so none may pass, whatever it contains. */
export function fit(lines: readonly string[], width: number): string[] {
  return lines.map(line => visibleWidth(line) > width ? truncateToWidth(line, width, "…") : line);
}

/** Wrap text behind a marker, with later lines aligned to the first. */
export function hanging(marker: string, text: string, width: number, style: (line: string) => string = line => line): string[] {
  const indent = visibleWidth(marker);
  return wrapTextWithAnsi(text, Math.max(1, width - indent)).map((line, index) => (index ? " ".repeat(indent) : marker) + style(line));
}

export function duration(ms: number): string {
  if (ms < 1_000) return `${ms}ms`;
  if (ms < 60_000) return `${(ms / 1_000).toFixed(1)}s`;
  const seconds = Math.floor(ms / 1_000);
  return seconds < 3_600 ? `${Math.floor(seconds / 60)}m ${String(seconds % 60).padStart(2, "0")}s` : `${Math.floor(seconds / 3_600)}h ${Math.floor(seconds % 3_600 / 60)}m`;
}

/** Whole seconds, for a clock that runs. */
export function elapsed(ms: number): string {
  return ms < 60_000 ? `${Math.max(0, Math.floor(ms / 1_000))}s` : duration(ms);
}

export function count(value: number): string {
  if (value < 1_000) return String(value);
  return value < 1_000_000 ? `${(value / 1_000).toFixed(1)}k` : `${(value / 1_000_000).toFixed(1)}M`;
}

export function plural(value: number, noun: string): string {
  return `${value} ${noun}${value === 1 ? "" : "s"}`;
}

export function ago(ms: number): string {
  const minutes = Math.floor(Math.max(0, ms) / 60_000);
  if (minutes < 1) return "just now";
  if (minutes < 60) return `${minutes}m ago`;
  return minutes < 1_440 ? `${Math.floor(minutes / 60)}h ago` : `${Math.floor(minutes / 1_440)}d ago`;
}
