import { useEffect, useState, type FormEvent } from "react";
import { useMutation, useQueryClient } from "@tanstack/react-query";
import { api, type SessionView } from "@/api";
import { Button } from "@/components/ui/button";
import {
  Dialog,
  DialogContent,
  DialogDescription,
  DialogFooter,
  DialogHeader,
  DialogTitle,
} from "@/components/ui/dialog";
import { Field, FieldLabel } from "@/components/ui/field";
import { Input } from "@/components/ui/input";

/// The longest name the Platform accepts, as for a new session.
export const SESSION_NAME_MAX_LENGTH = 200;

/// Renames a session, of any engine and in any state.
export function RenameSessionDialog({
  universeId,
  sessionId,
  currentName,
  currentNameSource,
  open,
  onOpenChange,
}: {
  universeId: string;
  sessionId: string;
  currentName: string | null | undefined;
  currentNameSource?: SessionView["displayNameSource"];
  open: boolean;
  onOpenChange: (open: boolean) => void;
}) {
  const queryClient = useQueryClient();
  const [name, setName] = useState(currentName ?? "");
  useEffect(() => {
    if (open) setName(currentName ?? "");
  }, [open, currentName]);
  const rename = useMutation({
    mutationFn: (displayName: string | null) =>
      api<SessionView>("PUT", `/api/ui/universes/${universeId}/sessions/${sessionId}/name`, { displayName }),
    onSuccess: async (session) => {
      onOpenChange(false);
      queryClient.setQueryData<SessionView>(["session", universeId, sessionId], (current) =>
        current ? { ...current, displayName: session.displayName, displayNameSource: session.displayNameSource } : current);
      await Promise.all([
        queryClient.invalidateQueries({ queryKey: ["session", universeId, sessionId] }),
        queryClient.invalidateQueries({ queryKey: ["sessions", universeId] }),
      ]);
    },
  });
  const trimmed = name.trim();
  // Confirming an existing label can make it a user choice.
  const unchanged = trimmed === (currentName ?? "") && (!trimmed || currentNameSource === "user");
  const submit = (event: FormEvent) => {
    event.preventDefault();
    if (unchanged || rename.isPending) return;
    rename.mutate(trimmed || null);
  };
  return (
    <Dialog
      open={open}
      onOpenChange={(next) => {
        onOpenChange(next);
        if (next) rename.reset();
      }}
    >
      <DialogContent>
        <form onSubmit={submit} className="grid gap-4">
          <DialogHeader>
            <DialogTitle>Rename session</DialogTitle>
          <DialogDescription>Leave the field empty to clear the session name.</DialogDescription>
          </DialogHeader>
          <Field>
            <FieldLabel htmlFor="rename-session-name">Name</FieldLabel>
            <Input
              id="rename-session-name"
              value={name}
              maxLength={SESSION_NAME_MAX_LENGTH}
              onChange={(event) => setName(event.target.value)}
              placeholder={sessionId}
              autoFocus
            />
          </Field>
          {rename.error && <p className="text-sm text-destructive">{rename.error.message}</p>}
          <DialogFooter>
            <Button type="button" variant="outline" onClick={() => onOpenChange(false)}>
              Cancel
            </Button>
            <Button type="submit" disabled={unchanged || rename.isPending}>
              {rename.isPending ? "Renaming…" : "Rename"}
            </Button>
          </DialogFooter>
        </form>
      </DialogContent>
    </Dialog>
  );
}
