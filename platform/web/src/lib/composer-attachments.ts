import { useCallback, useEffect, useRef, useState } from "react";
import type { BlobPutResponse } from "@lightspeed-ai/sdk";
import {
  MAX_MESSAGE_ATTACHMENTS,
  attachmentAllowed,
  attachmentLimit,
  attachmentNoun,
  attachmentSummary,
  attachmentType,
  type AttachmentKind,
  type MessageAttachment,
  type ModelInputType,
} from "@lightspeed-ai/platform-shared";
import { api } from "@/api";
import { blobBase64 } from "@/lib/blob-base64";
import { SETTINGS, settings } from "@/lib/settings";
import type { StoredAttachment } from "@/lib/settings/registry";

/// One file in the composer. Uploads start when the file is added, so
/// sending is instant; only a ready attachment is sent.
export interface ComposerAttachment {
  id: string;
  name: string;
  mime: string;
  kind: AttachmentKind;
  size: number;
  status: "uploading" | "ready" | "failed";
  blobRef?: string;
  error?: string;
  /// Object URL of a picked image, for its thumbnail. Absent for documents
  /// and for attachments restored from a saved draft.
  previewUrl?: string;
}

/// An attachment handed to the page on send. Its preview URL now belongs to
/// the page, which shows it in the optimistic transcript echo.
export interface SentAttachment extends MessageAttachment {
  size: number;
  previewUrl?: string;
}

export function formatBytes(bytes: number): string {
  if (bytes < 1024) return `${bytes} B`;
  if (bytes < 1024 * 1024) return `${Math.round(bytes / 1024)} KB`;
  const mib = bytes / (1024 * 1024);
  return `${mib < 10 ? mib.toFixed(1) : Math.round(mib)} MB`;
}

/// The short type label shown on a chip, e.g. "PDF" or "PNG".
export function attachmentLabel(attachment: Pick<ComposerAttachment, "mime" | "name">): string {
  return attachmentType(attachment.mime, attachment.name)?.label ?? "File";
}

/// Checks a picked file against the model's accepted types and limits.
/// `inputTypes` are what the model reads, absent when unknown; `modelLabel`
/// names it in refusals. Returns the accepted MIME type and kind, or why the
/// file is refused.
export function checkAttachment(
  file: Pick<File, "name" | "type" | "size">,
  apiKind: string | undefined,
  inputTypes?: readonly ModelInputType[],
  modelLabel?: string,
): { mime: string; kind: AttachmentKind } | { refusal: string } {
  const type = attachmentType(file.type, file.name);
  if (!type) return { refusal: `${file.name} is not a type the model can read.` };
  if (!attachmentAllowed(type, inputTypes)) {
    return { refusal: `${file.name}: ${modelLabel ?? "this model"} cannot read ${attachmentNoun(type)}.` };
  }
  if (file.size === 0) return { refusal: `${file.name} is empty.` };
  const limit = attachmentLimit(type, apiKind);
  if (file.size > limit) {
    return { refusal: `${file.name} is ${formatBytes(file.size)}. ${type.label} files can be up to ${formatBytes(limit)}.` };
  }
  return { mime: type.mime, kind: type.kind };
}

/// Ready attachments as kept beside the draft; uploads still running or
/// failed are not kept.
function stored(items: readonly ComposerAttachment[]): StoredAttachment[] {
  return items.filter((item) => item.status === "ready" && item.blobRef)
    .map(({ id, name, mime, kind, size, blobRef }) => ({ id, name, mime, kind, size, blobRef: blobRef! }));
}

function refusalNotice(refusals: string[], inputTypes: readonly ModelInputType[] | undefined): string {
  if (refusals.length === 0) return "";
  const first = refusals[0]!;
  const more = refusals.length > 1 ? ` ${refusals.length - 1} more ${refusals.length === 2 ? "file was" : "files were"} not attached.` : "";
  const summary = attachmentSummary(inputTypes);
  const help = /type the model can read|cannot read/.test(refusals.join(" ")) ? ` Attach ${summary.charAt(0).toLowerCase()}${summary.slice(1)}.` : "";
  return `${first}${more}${help}`;
}

/// Why attachments already in the composer cannot be sent to the model the
/// next message runs with (it was switched after they were added), or
/// undefined when all of them can.
export function unreadableAttachmentsNotice(
  items: readonly { mime: string; name: string; size?: number }[],
  inputTypes: readonly ModelInputType[] | undefined,
  modelLabel: string | undefined,
  apiKind?: string,
): string | undefined {
  const nouns = new Set<string>();
  for (const item of items) {
    const type = attachmentType(item.mime, item.name);
    if (!type) continue;
    if (!attachmentAllowed(type, inputTypes)) nouns.add(attachmentNoun(type));
    else if (item.size && item.size > attachmentLimit(type, apiKind)) {
      return `Remove ${item.name} or change the model. ${modelLabel ?? "This model"} accepts ${type.label} files up to ${formatBytes(attachmentLimit(type, apiKind))}.`;
    }
  }
  if (nouns.size === 0) return undefined;
  const order = ["images", "PDFs"];
  const list = [...nouns].sort((left, right) => (order.indexOf(left) + 1 || 9) - (order.indexOf(right) + 1 || 9));
  return `Remove the ${list.join(" and ")}: ${modelLabel ?? "this model"} cannot read ${list.join(" or ")}.`;
}

/// Composer attachments for one draft. Ready attachments are saved beside
/// the draft text, so they survive navigation the way the text does; a
/// restored attachment points at an uploaded blob and has no thumbnail.
export function useComposerAttachments(
  universeId: string | undefined,
  apiKind: string | undefined,
  draftKey: string,
  inputTypes?: readonly ModelInputType[],
  modelLabel?: string,
) {
  const setting = SETTINGS.composerAttachments(draftKey);
  const [items, setItems] = useState<ComposerAttachment[]>(() =>
    settings.get(setting).map((item) => ({ ...item, status: "ready" as const })));
  const [notice, setNotice] = useState<string>();
  const itemsRef = useRef(items);
  itemsRef.current = items;
  const files = useRef(new Map<string, File>());
  const uploads = useRef(new Map<string, AbortController>());

  useEffect(() => {
    settings.set(setting, stored(items)).catch(() => {
      // Attachments stay usable in this view when storage is blocked or full.
    });
  }, [setting, items]);
  useEffect(() => () => {
    for (const controller of uploads.current.values()) controller.abort();
    for (const item of itemsRef.current) if (item.previewUrl) URL.revokeObjectURL(item.previewUrl);
  }, []);

  const update = (id: string, patch: Partial<ComposerAttachment>) =>
    setItems((current) => current.map((item) => (item.id === id ? { ...item, ...patch } : item)));

  const upload = useCallback(async (id: string, file: File) => {
    if (!universeId) return;
    const controller = new AbortController();
    uploads.current.get(id)?.abort();
    uploads.current.set(id, controller);
    update(id, { status: "uploading", error: undefined });
    try {
      const bytesBase64 = await blobBase64(file, controller.signal);
      const result = await api<BlobPutResponse>("POST", `/api/ui/universes/${universeId}/attachments`, { bytesBase64 }, controller.signal);
      const blobRef = result.blobs?.[0]?.blobRef;
      if (!blobRef) throw new Error("The upload did not return a reference.");
      if (controller.signal.aborted) return;
      files.current.delete(id);
      update(id, { status: "ready", blobRef });
    } catch (cause) {
      if (controller.signal.aborted) return;
      update(id, { status: "failed", error: cause instanceof Error ? cause.message : "Upload failed." });
    } finally {
      if (uploads.current.get(id) === controller) uploads.current.delete(id);
    }
  }, [universeId]);

  const add = useCallback((picked: readonly File[]) => {
    const refusals: string[] = [];
    const accepted: ComposerAttachment[] = [];
    const present = itemsRef.current;
    for (const file of picked) {
      if (present.length + accepted.length >= MAX_MESSAGE_ATTACHMENTS) {
        refusals.push(`A message can carry up to ${MAX_MESSAGE_ATTACHMENTS} files.`);
        break;
      }
      // The same file picked twice is attached once.
      if ([...present, ...accepted].some((item) => item.name === file.name && item.size === file.size)) continue;
      const checked = checkAttachment(file, apiKind, inputTypes, modelLabel);
      if ("refusal" in checked) {
        refusals.push(checked.refusal);
        continue;
      }
      const id = crypto.randomUUID();
      files.current.set(id, file);
      accepted.push({
        id, name: file.name, mime: checked.mime, kind: checked.kind, size: file.size, status: "uploading",
        ...(checked.kind === "image" && typeof URL.createObjectURL === "function" ? { previewUrl: URL.createObjectURL(file) } : {}),
      });
    }
    setNotice(refusalNotice(refusals, inputTypes) || undefined);
    if (!accepted.length) return;
    setItems((current) => [...current, ...accepted]);
    for (const item of accepted) void upload(item.id, files.current.get(item.id)!);
  }, [apiKind, inputTypes, modelLabel, upload]);

  const remove = useCallback((id: string) => {
    uploads.current.get(id)?.abort();
    uploads.current.delete(id);
    files.current.delete(id);
    const item = itemsRef.current.find((candidate) => candidate.id === id);
    if (item?.previewUrl) URL.revokeObjectURL(item.previewUrl);
    setItems((current) => current.filter((candidate) => candidate.id !== id));
  }, []);

  const retry = useCallback((id: string) => {
    const file = files.current.get(id);
    if (file) void upload(id, file);
    else remove(id);
  }, [upload, remove]);

  /// A new session submits a snapshot. The draft keeps its files and owns
  /// the local preview URLs until the page navigates away.
  const snapshot = (withPreviews = false): SentAttachment[] =>
    itemsRef.current.flatMap((item): SentAttachment[] => item.status === "ready" && item.blobRef
      ? [{ blobRef: item.blobRef, mime: item.mime, kind: item.kind, name: item.name, size: item.size, ...(withPreviews && item.previewUrl ? { previewUrl: item.previewUrl } : {}) }]
      : []);

  /// In an open session the transcript echo takes ownership of the previews.
  const take = () => {
    const sent = snapshot(true);
    files.current.clear();
    itemsRef.current = [];
    setItems([]);
    setNotice(undefined);
    return sent;
  };

  /// Puts attachments that are already uploaded back into an empty composer,
  /// for a message sent before and now edited again. They have no thumbnail,
  /// like attachments restored from a saved draft.
  const restore = useCallback((attachments: readonly MessageAttachment[]) => {
    const restored = attachments.slice(0, MAX_MESSAGE_ATTACHMENTS).map((attachment): ComposerAttachment => ({
      id: crypto.randomUUID(), name: attachment.name, mime: attachment.mime, kind: attachment.kind,
      size: 0, status: "ready", blobRef: attachment.blobRef,
    }));
    itemsRef.current = restored;
    setItems(restored);
    setNotice(undefined);
  }, []);

  return {
    items,
    notice,
    dismissNotice: () => setNotice(undefined),
    add,
    remove,
    retry,
    take,
    snapshot,
    restore,
    /// Set when an attachment is one the model cannot read; sending is
    /// blocked until it is removed or the model changes back.
    unreadable: unreadableAttachmentsNotice(items, inputTypes, modelLabel, apiKind),
    uploading: items.some((item) => item.status === "uploading"),
    failed: items.some((item) => item.status === "failed"),
    ready: items.filter((item) => item.status === "ready").length,
  };
}
