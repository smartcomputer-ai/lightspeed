import { BlobTooLarge } from "@/lib/blob-preview";
import type { MediaKind, RunView } from "@lightspeed-ai/sdk";
import { sessionSteerSchema } from "@lightspeed-ai/platform-shared";
import { ApiError } from "@/api";
import type { ComposerMessage } from "@/components/session/composer";
import { SETTINGS, settings } from "@/lib/settings";

export interface QueuedMessageRecovery {
  id: string;
  scope: string;
  message: ComposerMessage;
  error: string;
  sending?: boolean;
}

// A cancelled run can be restored only once, including across reloads and
// lost POST responses. Run submission ids are scoped to the session.
export const queuedRecoverySubmissionId = (runId: string) => `queued-steer:${runId}`;

export function steeringWasNotSubmitted(error: unknown): boolean {
  return error instanceof ApiError && error.status === 409
    && typeof error.body === "object" && error.body !== null
    && "kind" in error.body && error.body.kind === "steering_not_submitted";
}

export function readQueuedRecovery(scope: string): QueuedMessageRecovery[] {
  return settings.get(SETTINGS.queuedSteering(scope)).map((item) => ({
    id: item.id,
    scope,
    error: item.error,
    message: { text: item.message.text, attachments: item.message.attachments.map((attachment) => ({ ...attachment, size: 0 })) },
  }));
}

/** Save before cancellation so interrupted conversions can be recovered after reload. */
export function storeQueuedRecovery(scope: string, id: string, recovery?: QueuedMessageRecovery) {
  const saved = readQueuedRecovery(scope).filter((item) => item.id !== id);
  if (recovery) saved.push(recovery);
  settings.set(SETTINGS.queuedSteering(scope), saved.map((item) => ({
    id: item.id, error: item.error, message: {
      text: item.message.text,
      attachments: item.message.attachments.map(({ blobRef, mime, kind, name }) => ({ blobRef, mime, kind, name })),
    },
  }))).catch(() => {
    // Recovery still works within this page when storage is blocked.
  });
}

/// What reading a run's input back says when it cannot become a composer
/// message, in the words of the action that asked.
interface InputWording {
  tooLong: string;
  unsupported: string;
}

const QUEUED_WORDING: InputWording = {
  tooLong: "This queued message is too long to convert to steering.",
  unsupported: "This queued message contains input that cannot be converted to steering.",
};

const UNDELIVERED_WORDING: InputWording = {
  tooLong: "This message is too long to put back in the composer.",
  unsupported: "This message contains input the composer cannot hold.",
};

/// The run's recorded input as a composer message: its text, with text
/// stored by reference read back in full, and its attachments.
async function inputMessage(
  run: RunView,
  loadText: (blobRef: string) => Promise<string>,
  wording: InputWording,
): Promise<{ text: string; attachments: Array<{ blobRef: string; mime: string; kind: MediaKind; name: string }> }> {
  const texts: string[] = [];
  const attachments = [];
  for (const item of run.source.items) {
    switch (item.type) {
      case "text": texts.push(item.text); break;
      case "textRef":
        try {
          texts.push(await loadText(item.blobRef));
        } catch (error) {
          if (error instanceof BlobTooLarge) throw new Error(wording.tooLong);
          throw error;
        }
        break;
      case "media": attachments.push({
        blobRef: item.blobRef, mime: item.mime, kind: item.kind,
        name: item.name ?? (item.kind === "image" ? "Image" : "Document"),
      }); break;
      default: throw new Error(wording.unsupported);
    }
  }
  return { text: texts.join("\n\n"), attachments };
}

/** Recover complete input before cancelling; queue labels are bounded previews. */
export async function queuedMessage(
  run: RunView,
  loadText: (blobRef: string) => Promise<string>,
): Promise<ComposerMessage> {
  // Validate against the existing route before removing anything from the queue.
  const result = sessionSteerSchema.safeParse(await inputMessage(run, loadText, QUEUED_WORDING));
  if (!result.success) throw new Error("This queued message cannot be converted to steering.");
  return { text: result.data.text, attachments: result.data.attachments.map((attachment) => ({ ...attachment, size: 0 })) };
}

/** The input of a run whose message no model received, for the composer:
 * what was typed and attached, to be changed and sent again. Sending
 * validates it, so nothing is refused here for its size or count. */
export async function undeliveredMessage(
  run: RunView,
  loadText: (blobRef: string) => Promise<string>,
): Promise<ComposerMessage> {
  const { text, attachments } = await inputMessage(run, loadText, UNDELIVERED_WORDING);
  return {
    text,
    attachments: attachments.map(({ kind, ...attachment }) => {
      if (kind !== "image" && kind !== "document") throw new Error(UNDELIVERED_WORDING.unsupported);
      return { ...attachment, kind, size: 0 };
    }),
  };
}
