import { BlobTooLarge } from "@/lib/blob-preview";
import type { RunView } from "@lightspeed-ai/sdk";
import type { ComposerMessage } from "@/components/session/composer";

const unsupported = "This message contains input the composer cannot hold.";

/** The input of a run whose message no model received, for the composer:
 * what was typed and attached, to be changed and sent again. Sending
 * validates it, so nothing is refused here for its size or count. */
export async function undeliveredMessage(
  run: RunView,
  loadText: (blobRef: string) => Promise<string>,
): Promise<ComposerMessage> {
  const texts: string[] = [];
  const attachments: ComposerMessage["attachments"] = [];
  if (run.source.type !== "input") throw new Error(unsupported);
  for (const item of run.source.items) {
    switch (item.type) {
      case "text": texts.push(item.text); break;
      case "textRef":
        try {
          texts.push(await loadText(item.blobRef));
        } catch (error) {
          if (error instanceof BlobTooLarge) throw new Error("This message is too long to put back in the composer");
          throw error;
        }
        break;
      case "media":
        if (item.kind !== "image" && item.kind !== "document") throw new Error(unsupported);
        attachments.push({
          blobRef: item.blobRef, mime: item.mime, kind: item.kind, size: 0,
          name: item.name ?? (item.kind === "image" ? "Image" : "Document"),
        });
        break;
      default: throw new Error(unsupported);
    }
  }
  return { text: texts.join("\n\n"), attachments };
}
