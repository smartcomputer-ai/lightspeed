/// A session's descriptive data: metadata and automatic deletion. Both are
/// stored beside the session, not in its config, so every engine has them.
import { useEffect, useState } from "react";
import { api, type SessionView } from "@/api";
import {
  metadataToRows,
  rowsToMetadata,
  sameMetadata,
  type MetadataRow,
} from "@/components/session/metadata-editor";
import { Input } from "@/components/ui/input";
import { useActionPermissions } from "@/lib/permissions";

const DAY_MS = 86_400_000;

export const SESSION_METADATA_DESCRIPTION = "Descriptive key/value pairs for finding this session in the list. Keys are limited to 64 bytes, values to 256 bytes, and the lightspeed. prefix is reserved.";
export const SESSION_RETENTION_DESCRIPTION = "Delete the retained session tree automatically after its root session closes.";

/// Drafts of a session's metadata and retention, reset whenever the stored
/// values change. `write` sends only what differs from the stored values.
export function useSessionDataDraft(universeId: string, sessionId: string, session: SessionView | undefined) {
  const canSetRetention = useActionPermissions(universeId).can("setSessionRetention");
  const [metadataRows, setMetadataRows] = useState<MetadataRow[]>([]);
  const [originalMetadata, setOriginalMetadata] = useState<Record<string, string>>({});
  const [retentionDays, setRetentionDays] = useState("");
  const [originalRetentionDays, setOriginalRetentionDays] = useState("");
  const metadataKey = JSON.stringify(session?.metadata ?? {});
  const retentionKey = JSON.stringify(session?.retention ?? {});

  useEffect(() => {
    if (!session) return;
    const metadata = session.metadata ?? {};
    setMetadataRows(metadataToRows(metadata));
    setOriginalMetadata(metadata);
  }, [metadataKey]);

  useEffect(() => {
    if (!session) return;
    const duration = session.retention.deleteAfterCloseMs;
    const days = duration == null ? "" : String(duration / DAY_MS);
    setRetentionDays(days);
    setOriginalRetentionDays(days);
  }, [retentionKey]);

  const metadata = rowsToMetadata(metadataRows);
  const metadataDirty = !sameMetadata(metadata, originalMetadata);
  const retentionDirty = retentionDays.trim() !== originalRetentionDays;
  const days = retentionDays.trim() ? Number(retentionDays) : null;
  const retentionError = days !== null && (!Number.isFinite(days) || days <= 0)
    ? "Automatic deletion must be a positive number of days."
    : null;

  const write = async () => {
    const path = `/api/ui/universes/${universeId}/sessions/${sessionId}`;
    if (metadataDirty) {
      // A complete map: the put replaces, an empty map clears.
      await api<SessionView>("PUT", `${path}/metadata`, { metadata });
      setOriginalMetadata(metadata);
    }
    if (retentionDirty && canSetRetention) {
      await api<SessionView>("PUT", `${path}/retention`, {
        deleteAfterCloseMs: days === null ? null : Math.round(days * DAY_MS),
      });
      setOriginalRetentionDays(retentionDays.trim());
    }
  };

  return {
    metadataRows, setMetadataRows,
    retentionDays, setRetentionDays, retentionError,
    canSetRetention,
    dirty: metadataDirty || retentionDirty,
    write,
  };
}

/// The retention control. Only a root session owns its tree's retention; a
/// delegated child points at its root instead.
export function SessionRetentionField({ session, value, error, disabled, onChange }: {
  session: SessionView | undefined;
  value: string;
  error: string | null;
  disabled: boolean;
  onChange: (days: string) => void;
}) {
  const rootSessionId = session?.retention.rootSessionId;
  if (session && rootSessionId !== session.id) {
    return (
      <p className="text-sm text-muted-foreground">
        Retained with root session{" "}
        <a className="font-mono underline" href={`./${encodeURIComponent(rootSessionId ?? "")}`}>
          {rootSessionId}
        </a>. Change automatic deletion from the root.
      </p>
    );
  }
  return (
    <div className="grid max-w-xs gap-1.5">
      <label className="text-xs font-medium" htmlFor="session-retention-days">
        Delete after close (days)
      </label>
      <Input
        id="session-retention-days"
        type="number"
        min="0.000001"
        step="any"
        value={value}
        onChange={(event) => onChange(event.target.value)}
        placeholder="Keep until manually deleted"
        disabled={disabled}
      />
      <p className="text-xs text-muted-foreground">
        Deletes this session and its delegated children after the root closes. Leave blank to keep the tree.
      </p>
      {error && <p className="text-xs text-destructive">{error}</p>}
    </div>
  );
}
