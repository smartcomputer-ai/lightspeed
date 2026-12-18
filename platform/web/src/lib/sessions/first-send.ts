import { sessionMessageSchema, sha256Hex } from "@lightspeed-ai/platform-shared";
import { hashKey } from "@tanstack/react-query";
import { api, type ProfileSource, type SessionRunAccepted, type SessionView } from "@/api";
import type { ComposerMessage } from "@/components/session/composer";
import type { EnvironmentAgentSelection } from "@/components/session/environment-agent-form";
import type { SentAttachment } from "@/lib/composer-attachments";
import { SETTINGS, settings } from "@/lib/settings";
import { sessionDraftKey } from "./draft";
import { postUntilAccepted } from "./held-request";

export function wireAttachment({ blobRef, mime, kind, name }: SentAttachment) {
  return { blobRef, mime, kind, name };
}

export function messageBody(message: ComposerMessage) {
  return {
    text: message.text,
    ...(message.attachments.length ? { attachments: message.attachments.map(wireAttachment) } : {}),
    ...(message.options ? { options: message.options } : {}),
  };
}

// Restoring a draft can reorder object fields. Use the same stable JSON
// serialization as query keys so a reload preserves the retry identity.
const fingerprint = (request: unknown) => sha256Hex(new TextEncoder().encode(hashKey([request])));

/// Only a retry of the same input should rejoin the original run.
export function firstMessageRetry(draftKey: string, message: ComposerMessage) {
  const attempt = settings.get(SETTINGS.firstSend(draftKey));
  return attempt && attempt.fingerprint === fingerprint(messageBody(message)) ? attempt.submissionId : undefined;
}

type Setup = { profile: ProfileSource } | { engine: EnvironmentAgentSelection };

/// Creation and first input are separate admissions. Before creation, keep
/// the original draft intact. Once created, any retry belongs to that session.
/// Store writes update the in-memory cache synchronously, including when the
/// browser refuses persistent storage.
export async function startWithMessage(universeId: string, draftKey: string, setup: Setup, message: ComposerMessage) {
  const sessions = `/api/ui/universes/${universeId}/sessions`;
  const body = messageBody(message);
  const pending = SETTINGS.firstSend(draftKey);
  const saved = settings.get(pending);
  const digest = fingerprint([setup, body]);
  const submissionId = saved?.fingerprint === digest ? saved.submissionId : crypto.randomUUID();
  const checked = sessionMessageSchema.safeParse({ ...body, submissionId });
  if (!checked.success) throw new Error(checked.error.issues[0]!.message);

  const choice = settings.get(SETTINGS.composerRunChoice(draftKey));
  const draftSetup = settings.get(SETTINGS.newSessionSetup(draftKey));
  const attachments = settings.get(SETTINGS.composerAttachments(draftKey));
  await Promise.allSettled([settings.set(pending, { submissionId, fingerprint: digest }), settings.flush()]);
  const session = await postUntilAccepted(
    () => api<SessionView>("POST", sessions, { ...setup, submissionId }),
    () => true,
  );
  if (!session) throw new Error("Session creation was interrupted.");
  const target = sessionDraftKey(universeId, session.id);
  const writes: Promise<void>[] = [];
  try {
    await postUntilAccepted(
      () => api<SessionRunAccepted>("POST", `${sessions}/${session.id}/messages`, { ...body, submissionId }),
      () => true,
    );
  } catch (cause) {
    const error = cause instanceof Error ? cause.message : String(cause);
    writes.push(
      settings.set(SETTINGS.composerDraft(target), message.text),
      settings.set(SETTINGS.composerAttachments(target), message.attachments.map((file) => ({
        ...wireAttachment(file), size: file.size, id: crypto.randomUUID(),
      }))),
      settings.set(SETTINGS.firstSend(target), { submissionId, fingerprint: fingerprint(body), error }),
    );
  }
  if ("profile" in setup && Object.keys(choice).length) {
    writes.push(settings.set(SETTINGS.composerRunChoice(target), choice));
  }
  // Another tab may already have started preparing a different message.
  const current = settings.get(pending)?.submissionId === submissionId;
  if (current) writes.push(settings.reset(pending));
  if (current && settings.get(SETTINGS.composerDraft(draftKey)).trim() === message.text
    && settings.get(SETTINGS.composerRunChoice(draftKey)) === choice
    && settings.get(SETTINGS.newSessionSetup(draftKey)) === draftSetup
    && settings.get(SETTINGS.composerAttachments(draftKey)) === attachments) {
    writes.push(
      settings.reset(SETTINGS.newSessionSetup(draftKey)),
      settings.reset(SETTINGS.composerRunChoice(draftKey)),
      settings.reset(SETTINGS.composerAttachments(draftKey)),
      settings.reset(SETTINGS.composerDraft(draftKey)),
    );
  }
  await Promise.allSettled([...writes, settings.flush()]);
  return session;
}
