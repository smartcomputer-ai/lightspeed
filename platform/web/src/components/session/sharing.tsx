import { useMutation, useQueryClient } from "@tanstack/react-query";
import { PrivateIcon, SharedIcon } from "@/icons";
import type { ResourceAccessSummary } from "@lightspeed-ai/sdk";
import { api } from "@/api";
import {
  AlertDialog,
  AlertDialogAction,
  AlertDialogCancel,
  AlertDialogContent,
  AlertDialogDescription,
  AlertDialogFooter,
  AlertDialogHeader,
  AlertDialogTitle,
} from "@/components/ui/alert-dialog";
import { Tooltip, TooltipContent, TooltipTrigger } from "@/components/ui/tooltip";
import { useActionPermissions, usePermissionIdentity } from "@/lib/permissions";

/**
 * Who sees a session. Work is private until shared: the header marks both
 * (a lock, or people once shared); lists pass `quiet` to mark only shared
 * work.
 */
export function SharingMark({
  access,
  quiet = false,
}: {
  access: ResourceAccessSummary | undefined;
  quiet?: boolean;
}) {
  if (!access) return null;
  const shared = access.visibility === "universe";
  if (quiet && !shared) return null;
  const Icon = shared ? SharedIcon : PrivateIcon;
  return (
    <Tooltip>
      <TooltipTrigger
        render={
          <span
            className="flex shrink-0 text-muted-foreground"
            aria-label={shared ? "Shared" : "Private"}
          />
        }
      >
        <Icon className="size-3.5" />
      </TooltipTrigger>
      <TooltipContent>
        {shared
          ? "Shared — every member of the universe sees this"
          : "Private — only its creator and admins see this"}
      </TooltipContent>
    </Tooltip>
  );
}

/**
 * Whether the signed-in user created this work or may act on others'
 * private work: who may share or delete a session. The server decides again.
 */
export function useSessionOwner(universeId: string, access: ResourceAccessSummary | undefined): boolean {
  const userId = usePermissionIdentity();
  const permissions = useActionPermissions(universeId);
  if (permissions.can("accessPrivateSessions")) return true;
  return access?.createdBy?.kind === "actor" && access.createdBy.id === userId;
}

/**
 * Whether this session can be shared by the signed-in user: a private
 * root session they own. A sub-agent's session follows its root.
 */
export function useCanShareSession(
  universeId: string,
  access: ResourceAccessSummary | undefined,
  delegated: boolean,
): boolean {
  const owner = useSessionOwner(universeId, access);
  return Boolean(access) && access?.visibility !== "universe" && !delegated && owner;
}

/** Shares a session with the universe, confirmed. */
export function ShareSessionDialog({
  universeId,
  sessionId,
  open,
  onOpenChange,
}: {
  universeId: string;
  sessionId: string;
  open: boolean;
  onOpenChange: (open: boolean) => void;
}) {
  const queryClient = useQueryClient();
  const share = useMutation({
    mutationFn: () => api<{ access: ResourceAccessSummary }>("POST", `/api/ui/universes/${universeId}/sessions/${sessionId}/share`),
    onSuccess: async () => {
      onOpenChange(false);
      await Promise.all([
        queryClient.invalidateQueries({ queryKey: ["session", universeId, sessionId] }),
        queryClient.invalidateQueries({ queryKey: ["sessions", universeId] }),
      ]);
    },
  });
  return (
    <AlertDialog
      open={open}
      onOpenChange={(next) => {
        onOpenChange(next);
        if (next) share.reset();
      }}
    >
      <AlertDialogContent>
        <AlertDialogHeader>
          <AlertDialogTitle>Share with the universe?</AlertDialogTitle>
          <AlertDialogDescription>
            Every member will see this session and its sub-agents, and continue it according to their
            role. You or an Owner can make it private again.
          </AlertDialogDescription>
        </AlertDialogHeader>
        {share.error && <p className="text-sm text-destructive">{share.error.message}</p>}
        <AlertDialogFooter>
          <AlertDialogCancel>Cancel</AlertDialogCancel>
          <AlertDialogAction disabled={share.isPending} onClick={() => share.mutate()}>
            Share
          </AlertDialogAction>
        </AlertDialogFooter>
      </AlertDialogContent>
    </AlertDialog>
  );
}

/**
 * Whether the signed-in user may make this shared session private again: a
 * shared root session they created, or any one for an Owner. A sub-agent's
 * session follows its root; a bot's sessions stay shared (the caller says
 * which sessions belong to a bot).
 */
export function useCanUnshareSession(
  universeId: string,
  access: ResourceAccessSummary | undefined,
  delegated: boolean,
): boolean {
  const owner = useSessionOwner(universeId, access);
  const permissions = useActionPermissions(universeId);
  return access?.visibility === "universe" && !delegated && owner && permissions.can("shareSession");
}

/**
 * Makes a shared session private again, confirmed: only its creator and the
 * universe's Owners see it afterwards. Others keep what they already saw.
 */
export function UnshareSessionDialog({
  universeId,
  sessionId,
  open,
  onOpenChange,
}: {
  universeId: string;
  sessionId: string;
  open: boolean;
  onOpenChange: (open: boolean) => void;
}) {
  const queryClient = useQueryClient();
  const unshare = useMutation({
    mutationFn: () => api<{ access: ResourceAccessSummary }>("POST", `/api/ui/universes/${universeId}/sessions/${sessionId}/unshare`),
    onSuccess: async () => {
      onOpenChange(false);
      await Promise.all([
        queryClient.invalidateQueries({ queryKey: ["session", universeId, sessionId] }),
        queryClient.invalidateQueries({ queryKey: ["sessions", universeId] }),
      ]);
    },
  });
  return (
    <AlertDialog
      open={open}
      onOpenChange={(next) => {
        onOpenChange(next);
        if (next) unshare.reset();
      }}
    >
      <AlertDialogContent>
        <AlertDialogHeader>
          <AlertDialogTitle>Make this session private?</AlertDialogTitle>
          <AlertDialogDescription>
            Only its creator and the universe Owners will see this session and its sub-agents.
            Everyone else loses access, including people who wrote in it.
          </AlertDialogDescription>
        </AlertDialogHeader>
        {unshare.error && <p className="text-sm text-destructive">{unshare.error.message}</p>}
        <AlertDialogFooter>
          <AlertDialogCancel>Cancel</AlertDialogCancel>
          <AlertDialogAction disabled={unshare.isPending} onClick={() => unshare.mutate()}>
            Make private
          </AlertDialogAction>
        </AlertDialogFooter>
      </AlertDialogContent>
    </AlertDialog>
  );
}
