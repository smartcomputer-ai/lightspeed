import type { TemplateApplyReport, TemplateEntryOutcome, TemplatePlan } from "@lightspeed-ai/platform-shared";
import {
  formatTemplateTime,
  isUniverseDocumentHandle,
  PLAN_ACTION_LABELS,
  planEntriesSummary,
  resourceLabel,
  templateEntryKey,
  UNIVERSE_DOCUMENT_NAME,
} from "@/lib/templates";
import { cn } from "@/lib/utils";

const OUTCOME_LABELS: Record<TemplateEntryOutcome["outcome"], string> = {
  created: "Created",
  updated: "Replaced",
  unchanged: "Unchanged",
  takenOver: "Taken over",
  skipped: "Skipped",
  failed: "Failed",
  removed: "Removed",
  released: "Released",
  present: "Already present",
};

/// Who holds an id the template skipped: a template, the universe
/// document, or a resource neither manages.
function heldBy(heldByTemplate: string | null | undefined): string {
  if (isUniverseDocumentHandle(heldByTemplate)) return `Held by ${UNIVERSE_DOCUMENT_NAME}`;
  return heldByTemplate ? `Held by the template ${heldByTemplate}` : "Held by a resource no template owns";
}

/// The install a plan is for: a template by its handle, or the universe
/// document, whose internal handle is never shown.
function planSubject(plan: TemplatePlan): string {
  return isUniverseDocumentHandle(plan.templateHandle) ? UNIVERSE_DOCUMENT_NAME : plan.templateHandle;
}

/// What the last apply of one link did, entry by entry. An apply stopped by
/// an error (the runtime unreachable, or the time limit) did not finish: it
/// is a last attempt, and lists only what it wrote before it stopped.
export function TemplateApplyReportView({ report }: { report: TemplateApplyReport }) {
  const stopped = Boolean(report.error);
  return (
    <div className="grid gap-2 text-sm">
      <p className="text-xs text-muted-foreground">{stopped ? "Last attempt" : "Applied"} {formatTemplateTime(report.finishedAt)}.</p>
      {report.error && <p role="alert" className="text-destructive">{report.error}</p>}
      {report.entries.length === 0 ? (
        <p className="text-muted-foreground">{stopped ? "No entries were written." : "No entries."}</p>
      ) : (
        <ul aria-label="Entries" className="divide-y rounded-lg border">
          {report.entries.map((entry) => (
            <li key={templateEntryKey(entry)} className="grid gap-0.5 px-3 py-2">
              <span className="flex flex-wrap items-center gap-x-2">
                <span className="min-w-0 flex-1 truncate">{resourceLabel(entry.kind, entry.resourceId)}</span>
                <span className={cn("text-xs", entry.outcome === "failed" ? "text-destructive" : entry.outcome === "skipped" ? "text-amber-700 dark:text-amber-400" : "text-muted-foreground")}>
                  {OUTCOME_LABELS[entry.outcome]}
                </span>
              </span>
              {entry.outcome === "skipped" && entry.kind !== "vault" && <span className="text-xs text-muted-foreground">{heldBy(entry.heldByTemplate)}</span>}
              {entry.message && <span className="text-xs text-muted-foreground">{entry.message}</span>}
            </li>
          ))}
        </ul>
      )}
    </div>
  );
}

/// Why a plan skips a shared vault: the reason the plan gives, when it gives
/// one. A skip has several causes (the vault's rules do not offer it, no
/// shared vault has the handle, the universe is at its vault limit), so
/// without one the cause is not guessed.
function skippedVaultReason(entry: TemplatePlan["entries"][number]): string {
  return entry.message ?? "not available to this universe";
}

const LINK_TITLES: Record<TemplatePlan["link"], string> = {
  added: "Install",
  kept: "Apply",
  copied: "Copy",
  removed: "Uninstall",
  unlinked: "Unlink",
};

/// What a change would do in each universe it reaches: the link it adds,
/// keeps or ends, each entry's action, removals included, the local
/// resources that depend on what is removed, and shared vaults the universe
/// will lack.
export function TemplatePlanView({ changes, universeNames = true }: { changes: readonly TemplatePlan[]; universeNames?: boolean }) {
  if (changes.length === 0) return <p className="text-sm text-muted-foreground">Nothing changes.</p>;
  return (
    <ul aria-label="Plan" className="grid gap-3">
      {changes.map((plan) => (
        <li key={`${plan.universeId}/${plan.templateHandle}`} className="grid gap-1.5 rounded-lg border px-3 py-2 text-sm">
          <p className="font-medium">
            {LINK_TITLES[plan.link]} {planSubject(plan)}
            {universeNames && <span className="font-normal text-muted-foreground"> in {plan.handle}</span>}
            <span className="font-normal text-muted-foreground"> · {plan.link === "unlinked" ? "resources stay as editable copies" : planEntriesSummary(plan.entries)}</span>
          </p>
          {plan.error && <p role="alert" className="text-destructive">{plan.error}</p>}
          {plan.entries.length > 0 && (
            <ul className="grid gap-0.5 text-xs text-muted-foreground">
              {plan.entries.map((entry) => (
                <li key={templateEntryKey(entry)} className={cn(entry.action === "skip" && "text-amber-700 dark:text-amber-400", entry.action === "remove" && "text-destructive")}>
                  {PLAN_ACTION_LABELS[entry.action]}: {resourceLabel(entry.kind, entry.resourceId)}
                  {entry.action === "skip" && ` (${entry.kind === "vault" ? skippedVaultReason(entry) : heldBy(entry.heldByTemplate).toLowerCase()})`}
                  {entry.action === "takeOver" && " (the existing one will be replaced)"}
                  {entry.action === "present" && " (left as it is)"}
                  {entry.action === "release" && " (kept, with its files, as the universe's own)"}
                </li>
              ))}
            </ul>
          )}
          {plan.dependents.length > 0 && (
            <div className="grid gap-0.5 text-xs text-amber-700 dark:text-amber-400">
              <p>Stops working once removed:</p>
              <ul aria-label="Dependents" className="grid gap-0.5">
                {plan.dependents.map((dependent) => (
                  <li key={`${templateEntryKey(dependent)}>${templateEntryKey(dependent.dependsOn)}`}>
                    {resourceLabel(dependent.kind, dependent.resourceId)}, which uses {resourceLabel(dependent.dependsOn.kind, dependent.dependsOn.resourceId)}
                  </li>
                ))}
              </ul>
            </div>
          )}
          {plan.missingVaults.length > 0 && (
            <p className="text-xs text-amber-700 dark:text-amber-400">
              Missing shared {plan.missingVaults.length === 1 ? "vault" : "vaults"}: {plan.missingVaults.join(", ")}. Entries that use {plan.missingVaults.length === 1 ? "it" : "them"} fail until the universe has {plan.missingVaults.length === 1 ? "it" : "them"}.
            </p>
          )}
        </li>
      ))}
    </ul>
  );
}
