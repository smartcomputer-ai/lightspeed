import { runFailureText, type TranscriptEntry, type TranscriptRunSummary } from "@lightspeed-ai/transcript";
import type { InteractionView } from "@lightspeed-ai/sdk";
import { CliError, printJson } from "../output.js";
import { interactionText } from "./answers.js";
import type { ChatSession } from "./session.js";
import { statsText, toolTitle } from "./ui/entries.js";
import { clean, oneLine } from "./ui/text.js";

export interface OnceOptions {
  json: boolean;
  stats: boolean;
  stdout: NodeJS.WritableStream;
  stderr: NodeJS.WritableStream;
}

/** Exit codes of a single message. */
export const ONCE_EXIT = { completed: 0, failed: 1, needsResponse: 3 } as const;

/**
 * Send one message, wait for its run and print the reply. The reply alone goes
 * to standard output; progress and problems go to standard error.
 */
export async function sendOnce(chat: ChatSession, message: string, { json, stats, stdout, stderr }: OnceOptions): Promise<number> {
  const progress = (text: string) => { if (!json) stderr.write(`${oneLine(text)}\n`); };
  progress(`session ${chat.id}`);
  const { runId } = await chat.send(message);
  const outcome = await finished(chat, runId, progress);
  chat.stop();
  const { summary, request } = outcome;
  const reply = replyText(chat, runId, summary);
  if (json) {
    printJson({
      sessionId: chat.id, runId, status: request ? "waiting" : summary?.status ?? "cancelled", reply,
      ...(outcome.error ? { error: outcome.error } : {}), ...(request ? { request } : {}), entries: runEntries(chat, runId),
    }, stdout);
  } else {
    if (reply) stdout.write(`${clean(reply)}\n`);
    if (outcome.error) stderr.write(`${outcome.error}\n`);
    if (request) stderr.write(`${request.runId === runId ? "The run waits" : "An earlier run waits"} for a response: ${oneLine(interactionText(request))}\nRespond with: lightspeed chat --session ${chat.id}\n`);
    if (stats && summary) progress(statsText(summary));
  }
  return request ? ONCE_EXIT.needsResponse : outcome.error ? ONCE_EXIT.failed : ONCE_EXIT.completed;
}

interface Outcome {
  /** Missing when the run never started. */
  summary?: TranscriptRunSummary;
  error?: string;
  /** What keeps the run, or the one before it, waiting for a person. */
  request?: InteractionView;
}

/** Wait until the run ends, cannot go on without a person, or can no longer be followed. */
function finished(chat: ChatSession, runId: string, progress: (text: string) => void): Promise<Outcome> {
  const reported = new Set<string>();
  return new Promise((resolve, reject) => {
    const look = () => {
      for (const entry of runEntries(chat, runId)) {
        if (entry.kind !== "tool-group") continue;
        for (const call of entry.calls) if (!reported.has(call.callId)) { reported.add(call.callId); progress(`tool ${toolTitle(call)}`); }
      }
      const { state } = chat;
      const summary = chat.entries.find((entry): entry is TranscriptRunSummary => entry.kind === "run-summary" && entry.runId === runId);
      if (summary) return resolve({ summary, ...(summary.status === "failed" ? { error: clean(runFailureText(summary)) } : summary.status === "cancelled" ? { error: "The run was cancelled." } : {}) });
      if (state.runPhases.get(runId) === "terminal") return resolve({ error: "The run was cancelled before it started." });
      if (chat.closed) return resolve({ error: "The session was closed before the run ended." });
      const active = state.activeRun?.runId;
      const request = chat.interactions.find(interaction => interaction.blocking && (interaction.runId === runId || interaction.runId === active));
      if (request) resolve({ request });
    };
    chat.onChange = look;
    chat.onStream = stream => {
      if (stream.kind === "retrying") progress(`connection lost, trying again: ${stream.message}`);
      if (stream.kind === "ended") reject(new CliError(`The session can no longer be followed: ${stream.message}`));
    };
    void chat.follow();
    look();
  });
}

function runEntries(chat: ChatSession, runId: string): TranscriptEntry[] {
  return chat.entries.filter(entry => "runId" in entry && entry.runId === runId);
}

/** The message that the run recorded as its output. The agent can say more after it, for example about commands that still run. */
function replyText(chat: ChatSession, runId: string, summary?: TranscriptRunSummary): string {
  const messages = runEntries(chat, runId).flatMap(entry => entry.kind === "message" && entry.role === "assistant" ? [entry] : []);
  return (messages.findLast(({ contentRef }) => contentRef === summary?.outputContentRef) ?? messages.at(-1))?.text ?? "";
}
