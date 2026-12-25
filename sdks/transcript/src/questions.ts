import { unified } from "unified";
import remarkGfm from "remark-gfm";
import remarkParse from "remark-parse";
import type { InteractionChoiceView, InteractionFieldView, InteractionValue, InteractionView } from "@lightspeed-ai/sdk";
import type { TranscriptEntry, TranscriptQuestion, TranscriptToolGroup } from "./transcript.js";

/// Questions show once, where they were asked. The reducer places a question
/// row at its request event; this pass, run on every derivation so the order
/// in which the pieces arrive does not matter, removes what would repeat it:
///
/// - the native `ask_user` call that raised it (a failed call raised none
///   and stays);
/// - the block in an external agent's message that restates the question
///   and its options;
/// - the user message that delivered an answer shown on a settled row.
///
/// Unchanged entries keep their identity, so memoized sections still match.
export function foldQuestions(entries: TranscriptEntry[]): TranscriptEntry[] {
  const questions = entries.filter((entry): entry is TranscriptQuestion => entry.kind === "question");
  if (questions.length === 0) return entries;

  const hiddenCalls = new Set(questions.flatMap((question) => question.toolCallId ? [question.toolCallId] : []));
  const settledOrigins = new Set(questions.flatMap((question) =>
    question.status === "answered" || question.status === "dismissed"
      ? [`interaction:${question.interaction.interactionId}`] : []));
  const trimmedMessages = new Map<TranscriptMessage, string>();
  for (const question of questions) {
    if (question.toolCallId) continue;
    const copies = questionCopies(question.interaction);
    if (!copies.length) continue;
    for (let index = entries.length - 1; index >= 0; index -= 1) {
      const entry = entries[index]!;
      if (entry.kind !== "message" || entry.role !== "assistant" || !entry.external
        || entry.runId !== question.runId || trimmedMessages.has(entry)) continue;
      const remaining = withoutRepeatedQuestion(entry, copies);
      if (remaining === undefined || (!remaining && (entry.media?.length || entry.citations?.length))) continue;
      trimmedMessages.set(entry, remaining);
      break;
    }
  }

  const folded: TranscriptEntry[] = [];
  for (const entry of entries) {
    if (entry.kind === "message") {
      const remaining = trimmedMessages.get(entry);
      if (remaining !== undefined) {
        if (remaining) folded.push({ ...entry, text: remaining });
      } else if (entry.role !== "user" || !entry.origin || !settledOrigins.has(entry.origin) || entry.media?.length) {
        folded.push(entry);
      }
    } else if (entry.kind === "tool-group" && entry.calls.some((call) => hiddenCalls.has(call.callId))) {
      const group = withoutCalls(entry, hiddenCalls);
      if (group) folded.push(group);
    } else {
      folded.push(entry);
    }
  }
  return folded;
}

type TranscriptMessage = Extract<TranscriptEntry, { kind: "message" }>;
const markdown = unified().use(remarkParse).use(remarkGfm);
type MarkdownBlock = ReturnType<typeof markdown.parse>["children"][number];
type Inline = Extract<MarkdownBlock, { type: "paragraph" }>["children"][number];
const messageBlocks = new WeakMap<TranscriptMessage, MarkdownBlock[]>();

type QuestionCopy = { titles: string[]; options: InteractionChoiceView[] | null };

function questionCopies({ subject, fields = [] }: InteractionView): QuestionCopy[] {
  if (subject.kind !== "question") return [];
  if (fields.length > 1) {
    const copies: QuestionCopy[] = [];
    for (const field of fields) {
      const title = normalizeText(field.title ?? "");
      if (!title || field.input.type !== "choice") return [];
      copies.push({ titles: [title], options: field.input.options });
    }
    return copies;
  }
  const [field] = fields;
  const titles = [subject.message, field?.title ?? ""].map(normalizeText).filter(Boolean);
  return titles.length ? [{ titles, options: field?.input.type === "choice" ? field.input.options : null }] : [];
}

/// Work from Markdown blocks so formatting does not spoil a match and links,
/// code blocks, unlisted choices, and any surrounding text stay visible.
function withoutRepeatedQuestion(entry: TranscriptMessage, copies: QuestionCopy[]): string | undefined {
  let blocks = messageBlocks.get(entry);
  if (!blocks) {
    blocks = markdown.parse(entry.text).children;
    messageBlocks.set(entry, blocks);
  }
  const fragments: string[] = [];
  let lastEnd = 0;
  for (const [index, block] of blocks.entries()) {
    const { titles, options } = copies[fragments.length]!;
    let start = block.position?.start.offset;
    const titleEnd = block.position?.end.offset;
    if (start === undefined || titleEnd === undefined || start < lastEnd) continue;
    if (!titles.includes(blockText(block) ?? "")) {
      // Adjacent ACP chunks can end a paragraph with the question on its
      // own line. Preserve the preceding lines if the list confirms it.
      if (!options || block.type !== "paragraph") continue;
      const lastLine = entry.text.lastIndexOf("\n", titleEnd - 1) + 1;
      if (lastLine <= start) continue;
      const [line] = markdown.parse(entry.text.slice(lastLine, titleEnd)).children;
      if (!titles.includes(blockText(line) ?? "")) continue;
      start = lastLine;
    }
    const following = blocks[index + 1];
    if (options) {
      if (following?.type !== "list" || following.children.length !== options.length
        || !following.children.every((item, optionIndex) => {
          if (item.checked != null || item.children.length !== 1) return false;
          const label = blockText(item.children[0]);
          const option = options[optionIndex]!;
          return label === normalizeText(option.label ?? option.value) || label === normalizeText(option.value);
        })) continue;
    } else if (blocks.length !== 1) {
      continue;
    }
    const end = options ? following?.position?.end.offset : titleEnd;
    if (end === undefined) continue;
    fragments.push(entry.text.slice(lastEnd, start));
    lastEnd = end;
    if (fragments.length === copies.length) {
      fragments.push(entry.text.slice(lastEnd));
      // Preserve indentation in the retained Markdown, including code blocks.
      return fragments.map((text) => text.replace(/^(?:[ \t]*\r?\n)+|(?:\r?\n[ \t]*)+$/g, ""))
        .filter((text) => text.trim()).join("\n\n");
    }
  }
}

function blockText(block: MarkdownBlock | undefined): string | undefined {
  if (block?.type !== "paragraph" && block?.type !== "heading") return;
  const text = inlineText(block.children);
  return text === undefined ? undefined : normalizeText(text);
}

function inlineText(children: Inline[]): string | undefined {
  let text = "";
  for (const child of children) {
    if (child.type === "text" || child.type === "inlineCode") text += child.value;
    else if (child.type === "break") text += " ";
    else if (child.type === "strong" || child.type === "emphasis") {
      const inner = inlineText(child.children);
      if (inner === undefined) return;
      text += inner;
    } else return;
  }
  return text;
}

function normalizeText(text: string): string {
  return text.trim().replace(/\s+/g, " ");
}

const filteredGroups = new WeakMap<TranscriptToolGroup, { hidden: string; group: TranscriptToolGroup | null }>();

function withoutCalls(group: TranscriptToolGroup, hidden: Set<string>): TranscriptToolGroup | null {
  const removed = group.calls.filter((call) => hidden.has(call.callId)).map((call) => call.callId).join("\n");
  const cached = filteredGroups.get(group);
  if (cached?.hidden === removed) return cached.group;
  const calls = group.calls.filter((call) => !hidden.has(call.callId));
  const result = calls.length ? { ...group, calls } : null;
  filteredGroups.set(group, { hidden: removed, group: result });
  return result;
}

/// The questions an interaction asks: its own message for a single field,
/// each field's title for a form of several.
export function questionTitles(interaction: InteractionView): string[] {
  const fields = interaction.fields ?? [];
  if (fields.length > 1) {
    const titled = fields.flatMap((field) => field.title?.trim() ? [field.title.trim()] : []);
    if (titled.length) return titled;
  }
  const subject = interaction.subject;
  return [subject.kind === "question" ? subject.message : subject.kind === "externalAgent" ? subject.title : subject.toolName];
}

/// A field's answer as people read it: option labels, not values; lists
/// joined with commas; yes or no.
export function answerLabel(field: InteractionFieldView, value: InteractionValue | undefined): string | null {
  if (value === undefined) return null;
  if (typeof value === "boolean") return value ? "yes" : "no";
  const label = (item: string) => field.input.type === "choice"
    ? field.input.options.find((option) => option.value === item)?.label ?? item
    : item;
  if (Array.isArray(value)) return value.length ? value.map(label).join(", ") : null;
  return typeof value === "number" ? String(value) : label(value);
}
