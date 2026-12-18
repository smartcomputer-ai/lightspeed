import { DRAFT_PREFIX } from "@/lib/settings/registry";

/** Shared by normal sessions and every bot conversation showing that session. */
export function sessionDraftKey(universeId: string, sessionId: string): string {
  return `${DRAFT_PREFIX}${JSON.stringify([universeId, sessionId])}`;
}

/** A separate namespace, even if a real session happens to be named "new". */
export function newSessionDraftKey(universeId: string, userId: string): string {
  return `${DRAFT_PREFIX}new:${JSON.stringify([universeId, userId])}`;
}
