import type { AutocompleteItem, AutocompleteProvider, AutocompleteSuggestions } from "@earendil-works/pi-tui";
import { CliError } from "../output.js";

/** What slash commands can do. The interface implements it. */
export interface ChatActions {
  pickModel(name?: string): Promise<void>;
  pickEffort(value?: string): Promise<void>;
  pickMaxTokens(value?: string): Promise<void>;
  pickSession(id?: string): Promise<void>;
  newSession(): Promise<void>;
  pickSkill(id?: string): Promise<void>;
  interrupt(): Promise<void>;
  steer(text: string): Promise<void>;
  respond(action: "accept" | "decline", id: string | undefined, text: string | undefined): Promise<void>;
  toggle(option: "stats" | "details", value?: boolean): void;
  showStatus(): void;
  showHelp(): void;
  refresh(): Promise<void>;
  exit(): void;
}

export interface SlashCommand {
  name: string;
  aliases?: string[];
  /** Shown behind the name. In brackets when it may be left out. */
  hint?: string;
  description: string;
  run(actions: ChatActions, args: string): void | Promise<void>;
}

const optional = (args: string) => args || undefined;

function onOff(name: string, args: string): boolean | undefined {
  if (args === "") return undefined;
  if (args === "on" || args === "off") return args === "on";
  throw new CliError(`Use /${name}, /${name} on or /${name} off`);
}

/** A response may leave out the request's ID, interaction_<n>, while only one is open. */
function target(args: string): { id?: string; text?: string } {
  const [first = "", ...rest] = args.split(/\s+/);
  if (!/^interaction_\d+$/.test(first)) return args ? { text: args } : {};
  const text = rest.join(" ");
  return { id: first, ...(text ? { text } : {}) };
}

export const COMMANDS: readonly SlashCommand[] = [
  { name: "model", hint: "[name]", description: "Choose the model for the next runs", run: (actions, args) => actions.pickModel(optional(args)) },
  { name: "effort", aliases: ["thinking"], hint: "[level]", description: "Choose how much the model thinks", run: (actions, args) => actions.pickEffort(optional(args)) },
  { name: "max-tokens", aliases: ["tokens"], hint: "[number]", description: "Limit the length of a response", run: (actions, args) => actions.pickMaxTokens(optional(args)) },
  { name: "sessions", aliases: ["session", "resume"], hint: "[id]", description: "Open another session", run: (actions, args) => actions.pickSession(optional(args)) },
  { name: "new", description: "Start a new session", run: actions => actions.newSession() },
  { name: "skill", aliases: ["skills"], hint: "[id]", description: "Use one of the session's skills", run: (actions, args) => actions.pickSkill(optional(args)) },
  { name: "interrupt", aliases: ["stop", "cancel"], description: "Stop the active run", run: actions => actions.interrupt() },
  {
    name: "steer", hint: "<message>", description: "Send the active run a message", run: (actions, args) => {
      if (!args) throw new CliError("Use /steer <message>");
      return actions.steer(args);
    },
  },
  { name: "approve", hint: "[id]", description: "Approve what the agent asked for", run: (actions, args) => { const { id, text } = target(args); return actions.respond("accept", id ?? text, undefined); } },
  { name: "reject", hint: "[id] [note]", description: "Reject it, or dismiss a question", run: (actions, args) => { const { id, text } = target(args); return actions.respond("decline", id, text); } },
  {
    name: "answer", hint: "[id] <answer>", description: "Answer an open question", run: (actions, args) => {
      const { id, text } = target(args);
      if (!text) throw new CliError("Use /answer <answer>");
      return actions.respond("accept", id, text);
    },
  },
  { name: "details", hint: "[on|off]", description: "Show what tools were given and returned", run: (actions, args) => actions.toggle("details", onOff("details", args)) },
  { name: "stats", hint: "[on|off]", description: "Show time and token use of each run", run: (actions, args) => actions.toggle("stats", onOff("stats", args)) },
  { name: "status", description: "Show the connection and session", run: actions => actions.showStatus() },
  { name: "refresh", description: "Reload the session", run: actions => actions.refresh() },
  { name: "help", aliases: ["?"], description: "Show commands and keys", run: actions => actions.showHelp() },
  { name: "quit", aliases: ["exit"], description: "Leave the chat", run: actions => actions.exit() },
];

/** The command a line of input names, or undefined when it is a message. A path such as /tmp/log is a message. */
export function parseCommand(input: string): { command: SlashCommand; args: string } | undefined {
  const match = /^\/([a-z][a-z-]*|\?)(?:\s+([\s\S]*))?$/i.exec(input.trim());
  if (!match) return undefined;
  const name = match[1]!.toLowerCase();
  const command = COMMANDS.find(({ name: known, aliases }) => known === name || aliases?.includes(name));
  if (!command) throw new CliError(`Unknown command /${name}. /help lists the commands.`);
  return { command, args: match[2]?.trim() ?? "" };
}

/** Completes command names. Paths on this computer mean nothing to an agent elsewhere, so they are never offered. */
export class CommandCompletions implements AutocompleteProvider {
  async getSuggestions(lines: string[], line: number, column: number): Promise<AutocompleteSuggestions | null> {
    const match = line === 0 ? /^\/([a-z-]*)$/i.exec((lines[0] ?? "").slice(0, column)) : null;
    if (!match) return null;
    const typed = match[1]!.toLowerCase();
    const items = COMMANDS.filter(({ name, aliases }) => [name, ...aliases ?? []].some(known => known.startsWith(typed)))
      .map(({ name, hint, description }) => ({ value: name, label: `/${name}${hint ? ` ${hint}` : ""}`, description }));
    return items.length ? { items, prefix: match[0] } : null;
  }

  applyCompletion(lines: string[], cursorLine: number, column: number, item: AutocompleteItem, prefix: string) {
    const line = lines[cursorLine] ?? "";
    const before = `${line.slice(0, column - prefix.length)}/${item.value} `;
    return { lines: lines.with(cursorLine, before + line.slice(column).trimStart()), cursorLine, cursorCol: before.length };
  }

  shouldTriggerFileCompletion(): boolean { return false; }
}
