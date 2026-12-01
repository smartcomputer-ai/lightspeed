import { useState } from "react";
import { useMutation, useQueryClient } from "@tanstack/react-query";
import type { ContextEntryView, ContextReplaceResponse } from "@lightspeed-ai/sdk";
import { api, type SessionRunView } from "@/api";
import { WarningIcon } from "@/icons";
import { Button } from "@/components/ui/button";
import { ButtonGroup } from "@/components/ui/button-group";
import { Textarea } from "@/components/ui/textarea";
import {
  AlertDialog, AlertDialogAction, AlertDialogCancel, AlertDialogContent, AlertDialogDescription,
  AlertDialogFooter, AlertDialogHeader, AlertDialogTitle,
} from "@/components/ui/alert-dialog";
import { defaultChoices, repairEventsKey, replacements, type RepairChoice, type RepairTarget } from "@/lib/sessions/context-repair";

/// Below a failed run: what is still in context goes to the model with every
/// later run. Repair swaps what the model sees for an entry; the transcript
/// keeps the original. Mount only for the session's latest run, once it has
/// stopped, for a caller who may control the session.
export function ContextRepairCard({ universeId, sessionId, run, targets }: {
  universeId: string;
  sessionId: string;
  run: SessionRunView;
  targets: RepairTarget[];
}) {
  const [open, setOpen] = useState(false);
  const [repaired, setRepaired] = useState(false);
  if (repaired || targets.length === 0) return null;
  return (
    <div className="flex min-w-0 flex-wrap items-center gap-2 rounded-lg border border-destructive/30 px-3 py-2 text-xs text-muted-foreground">
      <WarningIcon className="size-3.5 shrink-0 text-destructive" aria-hidden="true" />
      <span className="min-w-0 flex-1">{cardText(run, targets)}</span>
      <Button size="xs" variant="outline" onClick={() => setOpen(true)}>Repair</Button>
      {open && <ContextRepairDialog
        universeId={universeId}
        sessionId={sessionId}
        run={run}
        targets={targets}
        onClose={() => setOpen(false)}
        onRepaired={() => { setOpen(false); setRepaired(true); }}
      />}
    </div>
  );
}

/// What the card says. Input a rejected request withdrew is never a target,
/// and its message reads "Not delivered" right above, so the card speaks of
/// this run's input only when some of it is still in context.
function cardText(run: SessionRunView, targets: readonly RepairTarget[]): string {
  if (targets.some((target) => target.reason === "named")) {
    return "The error names context that every new message still sends. Repair it to keep chatting.";
  }
  const input = targets.filter((target) => target.reason === "input");
  if (input.some(({ entry }) => entry.source && "runId" in entry.source && entry.source.runId === run.id)) {
    return "Every new message sends this run's input to the model again. Repair it to keep chatting.";
  }
  if (input.length > 0) return "Every new message still sends earlier input to the model. Repair it to keep chatting.";
  return "If new messages keep failing, earlier context may be the cause. Repair it to keep chatting.";
}

/// Other possible causes shown before "Show more".
const CANDIDATES_SHOWN = 3;

function ContextRepairDialog({ universeId, sessionId, run, targets, onClose, onRepaired }: {
  universeId: string;
  sessionId: string;
  run: SessionRunView;
  targets: RepairTarget[];
  onClose: () => void;
  onRepaired: () => void;
}) {
  const queryClient = useQueryClient();
  const [choices, setChoices] = useState<Record<string, RepairChoice>>(() => defaultChoices(targets));
  const entries = replacements(targets, choices);
  const repair = useMutation({
    mutationFn: () => api<ContextReplaceResponse>(
      "POST",
      `/api/ui/universes/${encodeURIComponent(universeId)}/sessions/${encodeURIComponent(sessionId)}/context/replace`,
      { entries },
    ),
    onSuccess: (response) => {
      void queryClient.invalidateQueries({ queryKey: ["session", universeId, sessionId] });
      void queryClient.invalidateQueries({ queryKey: repairEventsKey(universeId, sessionId) });
      if (!response.results.some((result) => result.status === "failed")) onRepaired();
    },
  });
  const failures = repair.data?.results.filter((result) => result.status === "failed") ?? [];
  const [showAll, setShowAll] = useState(false);
  const firstCandidate = targets.findIndex((target) => target.reason === "candidate");
  const candidates = firstCandidate < 0 ? 0 : targets.length - firstCandidate;
  const hidden = showAll ? 0 : Math.max(0, candidates - CANDIDATES_SHOWN);
  const shown = hidden > 0 ? targets.slice(0, targets.length - hidden) : targets;
  const choose = (entryId: string, choice: RepairChoice) => setChoices((current) => ({ ...current, [entryId]: choice }));

  return <AlertDialog open onOpenChange={(open) => { if (!open && !repair.isPending) onClose(); }}>
    <AlertDialogContent className="sm:max-w-lg">
      <AlertDialogHeader>
        <AlertDialogTitle>Repair rejected context</AlertDialogTitle>
        <AlertDialogDescription>
          Choose what the model sees instead. The transcript keeps the original, and only the
          model&apos;s context changes.
        </AlertDialogDescription>
      </AlertDialogHeader>
      {run.failure?.message && (
        <p className="flex items-start gap-1.5 text-xs text-destructive">
          <WarningIcon className="mt-px size-3.5 shrink-0" aria-hidden="true" />
          <span className="[overflow-wrap:anywhere]">{run.failure.message}</span>
        </p>
      )}
      <ul className="flex max-h-[50vh] min-w-0 flex-col gap-2 overflow-y-auto">
        {shown.map((target, index) => {
          const { entry, reason } = target;
          const choice = choices[entry.id] ?? { action: "keep" };
          const media = mediaFacts(entry);
          return (
            <li key={entry.id} className="flex min-w-0 flex-col gap-2">
              {index === firstCandidate && (
                <p className="text-xs text-muted-foreground">
                  {index === 0 ? "The error does not name an entry. Possible causes:" : "Other possible causes:"}
                </p>
              )}
              <div className="flex min-w-0 flex-col gap-2 rounded-lg border p-3">
                <div className="flex min-w-0 flex-wrap items-baseline gap-x-2 text-xs text-muted-foreground">
                  <span className="font-medium text-foreground">{entryLabel(target)}</span>
                  {reason === "named" && <span className="text-destructive">Named by the error</span>}
                  {media && <span>{media}</span>}
                  <span className="ml-auto font-mono">{entry.id}</span>
                </div>
                <p className="line-clamp-3 min-w-0 text-sm [overflow-wrap:anywhere]">{entryPreview(entry)}</p>
                <ButtonGroup aria-label={`Repair ${entry.id}`}>
                  {(["keep", "redact", "replace"] as const).map((action) => (
                    <Button
                      key={action}
                      size="xs"
                      aria-pressed={choice.action === action}
                      disabled={repair.isPending}
                      onClick={() => choose(entry.id, action === "replace"
                        ? { action, text: choice.action === "replace" ? choice.text : "" }
                        : { action })}
                    >
                      {ACTION_LABELS[action]}
                    </Button>
                  ))}
                </ButtonGroup>
                {choice.action === "replace" && (
                  <Textarea
                    aria-label={`Replacement text for ${entry.id}`}
                    placeholder="What the model sees instead"
                    value={choice.text}
                    disabled={repair.isPending}
                    onChange={(event) => choose(entry.id, { action: "replace", text: event.target.value })}
                  />
                )}
              </div>
            </li>
          );
        })}
        {hidden > 0 && (
          <li>
            <Button size="xs" variant="ghost" onClick={() => setShowAll(true)}>Show {hidden} more</Button>
          </li>
        )}
      </ul>
      {(repair.error || failures.length > 0) && <div role="alert" className="text-sm text-destructive">
        {repair.error && <p>{repair.error.message}</p>}
        {failures.map((result) => <p key={result.entryId}>{result.entryId}: {result.failure?.message ?? "not replaced"}</p>)}
      </div>}
      <AlertDialogFooter>
        <AlertDialogCancel disabled={repair.isPending}>Cancel</AlertDialogCancel>
        <AlertDialogAction disabled={repair.isPending || entries.length === 0} onClick={() => repair.mutate()}>
          {repair.isPending ? "Repairing…" : "Repair"}
        </AlertDialogAction>
      </AlertDialogFooter>
    </AlertDialogContent>
  </AlertDialog>;
}

const ACTION_LABELS = { keep: "Keep", redact: "Redact", replace: "Replace with text" } as const;

function entryLabel({ entry, toolName }: RepairTarget): string {
  if (entry.kind.type === "toolResult") return toolName ? `Tool result · ${toolName}` : "Tool result";
  if (entry.source?.type === "steering") return "Steering message";
  const yours = !entry.origin || entry.origin.startsWith("user:");
  if (entry.content.mediaHandle) return yours ? "Your attachment" : "Attachment";
  return yours ? "Your message" : "Message";
}

/// Media type and size, when the entry carries media.
function mediaFacts(entry: ContextEntryView): string | null {
  if (!entry.content.mediaHandle) return null;
  const tokens = entry.tokenEstimate?.tokens;
  return [entry.content.mime ?? "media", tokens ? `about ${tokens.toLocaleString("en")} tokens` : null].filter(Boolean).join(" · ");
}

function entryPreview(entry: ContextEntryView): string {
  const text = entry.content.mediaHandle ? entry.preview : entry.text ?? entry.preview;
  return text?.trim() || "(no preview)";
}
