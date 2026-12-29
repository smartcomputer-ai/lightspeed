import { type DefaultTextStyle, Markdown, truncateToWidth } from "@earendil-works/pi-tui";
import {
  answerLabel, isEmphasizedToolFailure, isFailedToolCall, isTerminalToolStatus, questionTitles, runFailureText, toolTarget,
  type TranscriptEntry, type TranscriptQuestion, type TranscriptRunSummary, type TranscriptToolCall,
} from "@lightspeed-ai/transcript";
import { blue, bold, cyan, dim, green, magenta, markdownTheme, red, yellow } from "./theme.js";
import { clean, count, duration, hanging, oneLine, plural } from "./text.js";

export interface EntryOptions {
  /** Show each call's arguments and output. */
  details: boolean;
  /** Show timing and token use under each finished run. */
  stats: boolean;
  band: Band;
}

/** Colors a whole line of the person's own message. */
export type Band = (line: string, width: number) => string;

const DETAIL_LINES = 12;
const LIVE_LINES = 6;

/** Draws one transcript entry. Keeps what an entry's next version can reuse, which matters while an answer streams in. */
export class EntryRenderer {
  private markdown: Markdown | undefined;

  render(entry: TranscriptEntry, width: number, options: EntryOptions): string[] {
    switch (entry.kind) {
      case "message":
        return entry.role === "user" ? [...userLines(clean(entry.text) || mediaNames(entry.media), width, options.band, entry.steering), ...(entry.undelivered ? [dim("  Not added to the conversation.")] : []), ""]
          : [...this.formatted(dim("• "), entry.text, width), ""];
      case "reasoning": return [...this.formatted(dim("∙ "), entry.text, width, { color: dim, italic: true }), ""];
      case "tool-group": return [...entry.calls.flatMap(call => toolLines(call, width, options)), ""];
      case "question": return [...questionLines(entry, width), ""];
      case "agent-note": return [...hanging(dim("∙ "), `Note from ${oneLine(entry.senderSessionId)}: ${clean(entry.text)}`, width, dim), ""];
      case "runtime-note": return [...hanging(dim("∙ "), `Note to the agent: ${clean(entry.text)}`, width, dim), ""];
      case "marker": return [...hanging(dim("∙ "), oneLine(entry.text), width, entry.tone === "error" ? red : dim), ""];
      case "run-summary": return summaryLines(entry, width, options.stats);
      // Instructions and catalogs are the agent's configuration, not conversation.
      case "system": return [];
    }
  }

  private formatted(marker: string, text: string, width: number, style?: DefaultTextStyle): string[] {
    this.markdown ??= new Markdown("", 0, 0, markdownTheme, style, { preserveOrderedListMarkers: true });
    this.markdown.setText(clean(text));
    // The padding at the end of each line would end up in copied text.
    return this.markdown.render(Math.max(1, width - 2)).map((line, index) => ((index ? "  " : marker) + line).trimEnd());
  }
}

export function userLines(text: string, width: number, band: Band, steering = false): string[] {
  const lines = hanging(bold(cyan("› ")), text, width);
  if (steering) lines.push(dim("  sent while the run was active"));
  return lines.map(line => band(line, width));
}

function mediaNames(media: Extract<TranscriptEntry, { kind: "message" }>["media"]): string {
  return (media ?? []).map(item => `[${item.kind}: ${oneLine(item.name ?? item.mime)}]`).join(" ");
}

const GROUP_COLORS: Record<string, (text: string) => string> = { explore: cyan, edit: yellow, execute: text => text, code: blue, mcp: magenta, agent: magenta, bot: green };

export function toolTitle(call: TranscriptToolCall): string {
  const { display } = call;
  const parts = display ? [display.verb, display.target, display.detail] : [call.toolName, toolTarget(call.argumentsJson)];
  return oneLine(parts.filter(Boolean).join(" "));
}

function toolLines(call: TranscriptToolCall, width: number, options: EntryOptions): string[] {
  const failed = isFailedToolCall(call), loud = isEmphasizedToolFailure(call), done = isTerminalToolStatus(call.status);
  const mark = failed ? (loud ? red : dim)("✗ ") : call.status === "cancelled" ? dim("– ") : done ? green("✓ ") : yellow("• ");
  const time = done && call.durationMs !== undefined && call.durationMs >= 1_000 ? ` ${duration(call.durationMs)}` : "";
  const color = GROUP_COLORS[call.display?.group ?? ""] ?? dim;
  const lines = [mark + color(truncateToWidth(toolTitle(call), Math.max(1, width - 2 - time.length), "…")) + dim(time)];
  const block = (text: string, limit: number, style: (line: string) => string, tail = false) => {
    const all = clean(text).trimEnd().split("\n");
    const shown = tail ? all.slice(-limit) : all.slice(0, limit);
    const rest = all.length - shown.length;
    lines.push(...shown.map(line => `  ${style(truncateToWidth(line, Math.max(1, width - 2), "…"))}`));
    if (rest > 0 && !tail) lines.push(dim(`  … ${plural(rest, "more line")}`));
  };
  if (options.details && call.argumentsJson) block(call.argumentsJson, DETAIL_LINES, dim);
  if (failed && (call.error || (loud && call.output))) block(call.error || call.output!, options.details ? DETAIL_LINES : 2, loud ? red : dim);
  else if (options.details && call.output) block(call.output, DETAIL_LINES, dim);
  else if (!done && call.output) block(call.output, LIVE_LINES, dim, true);
  return lines;
}

function questionLines(entry: TranscriptQuestion, width: number): string[] {
  const lines = questionTitles(entry.interaction).flatMap(title => hanging(yellow("? "), clean(title), width, bold));
  if (entry.status === "answered") {
    const answers = (entry.interaction.fields ?? []).flatMap(field => answerLabel(field, entry.values?.[field.id]) ?? []);
    lines.push(...hanging("  ", clean(answers.join(" · ") || "answered"), width, green));
  } else if (entry.status !== "open") {
    lines.push(...hanging("  ", `${entry.status}${entry.note ? `: ${oneLine(entry.note)}` : ""}`, width, dim));
  }
  return lines;
}

function summaryLines(entry: TranscriptRunSummary, width: number, stats: boolean): string[] {
  const lines = entry.status === "failed" ? hanging(red("✗ "), clean(runFailureText(entry)), width, red)
    : entry.status === "cancelled" ? [dim("∙ Interrupted")] : [];
  const text = stats ? statsText(entry) : "";
  if (text) lines.push(...hanging(dim("∙ "), text, width, dim));
  return lines.length ? [...lines, ""] : [];
}

export function statsText({ durationMs, usage, toolCalls, contextTokens }: TranscriptRunSummary): string {
  const cached = usage?.inputTokens && usage.cachedInputTokens ? ` (${Math.floor(usage.cachedInputTokens * 100 / usage.inputTokens)}% cached)` : "";
  return [
    durationMs === undefined ? "" : duration(durationMs),
    usage?.inputTokens === undefined ? "" : `in ${count(usage.inputTokens)}${cached}`,
    usage?.outputTokens === undefined ? "" : `out ${count(usage.outputTokens)}`,
    usage?.modelCalls ? plural(usage.modelCalls, "model call") : "",
    toolCalls ? plural(toolCalls, "tool call") : "",
    contextTokens === undefined ? "" : `context ${count(contextTokens)}`,
  ].filter(Boolean).join(" · ");
}
