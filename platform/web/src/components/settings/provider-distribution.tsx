import { useState } from "react";
import { useMutation, useQueryClient, type QueryClient } from "@tanstack/react-query";
import type { ProviderSyncStatus, UniverseEnvironmentProviderChange } from "@lightspeed-ai/platform-shared";
import {
  AlertDialog, AlertDialogAction, AlertDialogCancel, AlertDialogContent, AlertDialogDescription,
  AlertDialogFooter, AlertDialogHeader, AlertDialogTitle,
} from "@/components/ui/alert-dialog";

export function refreshProviders(client: QueryClient) {
  return Promise.all(["admin-environment-providers", "environment-provider-rules", "universe-environment-providers",
    "environment-providers", "environment-templates", "environments"].map((key) => client.invalidateQueries({ queryKey: [key] })));
}

export function providerSyncInterval(statuses: ProviderSyncStatus[]) {
  if (statuses.some((sync) => sync.status === "pending")) return 3000;
  return statuses.some((sync) => sync.status === "failed") ? 30000 : false;
}

export function ProviderSync({ sync }: { sync: ProviderSyncStatus }) {
  if (sync.status === "synced") return null;
  return sync.status === "pending"
    ? <span role="status" className="text-sm text-muted-foreground">Sync pending. Access may still be changing.</span>
    : <span role="alert" className="text-sm text-destructive">Sync failed. {sync.error ?? "Access may be out of date."}</span>;
}

// Preview the exact replacement being submitted. Keep the original payload
// for confirmation even if the form changes while the preview is in flight.
export function useProviderChange<T>(
  put: (input: T, dryRun: boolean) => Promise<{ changes: UniverseEnvironmentProviderChange[] }>,
  onSaved?: () => void,
) {
  const client = useQueryClient();
  const [review, setReview] = useState<{ input: T; changes: UniverseEnvironmentProviderChange[] } | null>(null);
  const save = useMutation({
    mutationFn: async ({ input, confirmed }: { input: T; confirmed?: boolean }) => {
      if (!confirmed) {
        const { changes } = await put(input, true);
        const revoked = changes.filter((change) => change.before.some((id) => !change.after.includes(id)));
        if (revoked.length) {
          setReview({ input, changes: revoked });
          return;
        }
      }
      await put(input, false);
      await refreshProviders(client);
      onSaved?.();
    },
  });
  const confirmation = review && (
    <AlertDialog open onOpenChange={(open) => { if (!open) setReview(null); }}>
      <AlertDialogContent className="max-h-[90dvh] overflow-y-auto">
        <AlertDialogHeader>
          <AlertDialogTitle>Remove provider access?</AlertDialogTitle>
          <AlertDialogDescription>
            These universes will lose access to open environments on the removed providers.
            Removing access does not close the environments.
          </AlertDialogDescription>
        </AlertDialogHeader>
        <ul className="grid gap-2 text-sm">
          {review.changes.map(({ universeId, handle, affectedEnvironments, before, after }) => (
            <li key={universeId} className="break-words">
              <strong>{handle}</strong> · {before.filter((id) => !after.includes(id)).join(", ")} ·{" "}
              {affectedEnvironments === null ? "Usage unknown" : `${affectedEnvironments} open environment${affectedEnvironments === 1 ? "" : "s"}`}
            </li>
          ))}
        </ul>
        <AlertDialogFooter>
          <AlertDialogCancel>Cancel</AlertDialogCancel>
          <AlertDialogAction variant="destructive" onClick={() => { setReview(null); save.mutate({ input: review.input, confirmed: true }); }}>
            Remove access
          </AlertDialogAction>
        </AlertDialogFooter>
      </AlertDialogContent>
    </AlertDialog>
  );
  return {
    submit: (input: T) => save.mutate({ input }),
    pending: save.isPending,
    feedback: <>{confirmation}{save.error && <p role="alert" className="text-sm text-destructive">{save.error.message}</p>}</>,
  };
}
