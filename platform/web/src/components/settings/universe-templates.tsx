import { useRef, useState, type RefObject } from "react";
import { Link } from "react-router-dom";
import { useMutation, useQueryClient } from "@tanstack/react-query";
import type { PlatformOperationParams, TemplateLinkView, TemplatePlan, UniverseDocumentView, UniverseTemplateEntry, VaultRuleScope } from "@lightspeed-ai/platform-shared";
import type { Universe } from "@/api";
import { RetryIcon, SearchIcon, TemplateIcon } from "@/icons";
import { EmptyState } from "@/components/page";
import { ResourceActions, ResourceDetail, ResourceDetailsDialog, ResourceDetailsGrid } from "@/components/resource-details-dialog";
import { ResourceIdentityCell, ResourceRow, ResourceStatusBadge, ResourceTable, ResourceValue } from "@/components/resource-table";
import { TemplatePlanView } from "@/components/templates/template-report";
import { Badge } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import { InlineCode } from "@/components/ui/code-block";
import { Card } from "@/components/ui/card";
import { Dialog, DialogContent, DialogDescription, DialogFooter, DialogHeader, DialogTitle } from "@/components/ui/dialog";
import { InfoBox } from "@/components/ui/info-box";
import { Input } from "@/components/ui/input";
import { Checkbox } from "@/components/ui/checkbox";
import { Switch } from "@/components/ui/switch";
import { TableCell } from "@/components/ui/table";
import { UniverseIcon } from "@/components/universe-icon";
import { useActionPermissions, useDeploymentPermissions } from "@/lib/permissions";
import { platformApi } from "@/lib/platform-api";
import {
  adminTemplatePath,
  formatTemplateTime,
  invalidateTemplateReach,
  templateLinkStatus,
  templateName,
  useUniverseDocument,
  useUniverseTemplates,
} from "@/lib/templates";
import { TemplateContents, TemplateIllustration, templateSummary } from "@/components/templates/template-parts";

const REQUIRED_FOR: Record<VaultRuleScope, string> = {
  deployment: "Required for all universes",
  organization: "Required for this organization",
  personalOrganizations: "Required for personal organizations",
};
const COPIED_FOR: Record<VaultRuleScope, string> = {
  deployment: "Copied into all universes",
  organization: "Copied for this organization",
  personalOrganizations: "Copied for personal organizations",
};

type Choice = PlatformOperationParams<"platform/universes/templates/put">["templates"][number];
type Action = "install" | "add" | "change" | "uninstall";
/// A change an Owner asked for, checked and shown before it is saved. An
/// install chooses in its dialog whether the template takes over existing
/// resources.
type Proposal = { entry: UniverseTemplateEntry; action: Action; takeOver: boolean };
type Save = { templates: Choice[]; unlink?: string[] };

/// What the details dialog shows: an installed template, by id, or the
/// universe document.
const DOCUMENT = "universe-document";

/// The search shows once the offered templates no longer fit on a screen.
const SEARCH_FROM = 7;

/// The universe document's picture: it is written, not chosen from a shelf.
const DOCUMENT_ILLUSTRATION = "writing";

/// The templates of a universe: what it has
/// installed or copied, and the universe document, as a list whose rows
/// open their details; then the offered templates it can install or add,
/// as cards. A required template is installed by a Platform Admin's rule;
/// an offered one is installed and uninstalled by the universe's Owners. A
/// starter template is added as a copy instead, which the universe then
/// owns. Every change is checked first and its plan shown before it is
/// saved. An installed template follows its template by itself: the
/// Platform applies a changed template, and retries a failed apply, in the
/// background.
export function UniverseTemplates({ universe }: { universe: Universe }) {
  const client = useQueryClient();
  const templates = useUniverseTemplates(universe.id);
  const universeDocument = useUniverseDocument(universe.id);
  const editable = useActionPermissions(universe.id).can("administer");
  const managesTemplates = useDeploymentPermissions().can("manageTemplates");
  const [proposal, setProposal] = useState<Proposal | null>(null);
  const [selected, setSelected] = useState<string | null>(null);
  const triggerRef = useRef<HTMLElement | null>(null);
  const entries = templates.data?.templates ?? [];
  const offered = entries.filter((entry) => entry.mode === "offered");
  const installed = entries.filter((entry) => entry.linked);
  const available = offered.filter((entry) => !entry.linked);
  const chosen: Choice[] = offered.filter((entry) => entry.linked).map((entry) => ({ template: entry.templateId, ...(entry.takeOver ? { takeOver: true } : {}) }));
  const document = universeDocument.data?.document ?? null;
  const documentLink = universeDocument.data?.link ?? null;
  const selectedEntry = installed.find((entry) => entry.templateId === selected) ?? null;

  const choicesFor = ({ entry, action, takeOver }: Proposal): Choice[] => {
    const choice: Choice = { template: entry.templateId, ...(takeOver && !entry.starter ? { takeOver: true } : {}) };
    if (action === "install" || action === "add") return [...chosen, choice];
    if (action === "uninstall") return chosen.filter((current) => current.template !== entry.templateId);
    return chosen.map((current) => current.template === entry.templateId ? choice : current);
  };
  const put = (next: Save, dryRun: boolean) => platformApi("platform/universes/templates/put", {
    universe: universe.id, templates: next.templates, ...(next.unlink?.length ? { unlink: next.unlink } : {}), ...(dryRun ? { dryRun } : {}),
  });
  // Only the latest check is shown: one for an earlier takeover choice is
  // left behind by the mutation.
  const check = useMutation({ mutationFn: (next: Proposal) => put({ templates: choicesFor(next) }, true) });
  const save = useMutation({
    mutationFn: (next: Save) => put(next, false),
    onSuccess: (result) => {
      client.setQueryData(["universe-templates", universe.id], (current: typeof templates.data) => current && { ...current, templates: result.templates });
      setProposal(null);
      void invalidateTemplateReach(client);
    },
  });
  const apply = useMutation({
    mutationFn: (template: string) => platformApi("platform/universes/templates/apply", { universe: universe.id, template }),
    onSuccess: () => void invalidateTemplateReach(client),
  });
  const propose = (next: Proposal) => {
    save.reset();
    setSelected(null);
    setProposal(next);
    check.mutate(next);
  };

  // Stopping the universe document managing: checked, then confirmed.
  const [documentPlan, setDocumentPlan] = useState<TemplatePlan | null>(null);
  const endDocument = (unlink: boolean, dryRun: boolean) => platformApi("platform/universes/document/delete", {
    universe: universe.id, ...(unlink ? { unlink } : {}), ...(dryRun ? { dryRun } : {}),
  });
  const checkStop = useMutation({ mutationFn: () => endDocument(false, true), onSuccess: (result) => { setSelected(null); setDocumentPlan(result.plan); } });
  const stop = useMutation({
    mutationFn: (unlink: boolean) => endDocument(unlink, false),
    onSuccess: () => {
      setDocumentPlan(null);
      void invalidateTemplateReach(client);
    },
  });

  const open = (key: string, trigger: HTMLElement | null) => {
    triggerRef.current = trigger;
    apply.reset();
    setSelected(key);
  };
  const busy = check.isPending || save.isPending;

  if (templates.isLoading) return <p className="text-sm text-muted-foreground">Loading…</p>;
  return (
    <>
      {templates.error && <p role="alert" className="text-sm text-destructive">{templates.error.message}</p>}
      {universeDocument.error && <p role="alert" className="text-sm text-destructive">{universeDocument.error.message}</p>}
      {templates.data && entries.length === 0 && !document && (
        <EmptyState icon={TemplateIcon} title="No templates yet">
          Platform Admins offer templates to universes. Once one is offered to {universe.name}, it shows on this page to install.
        </EmptyState>
      )}
      {(installed.length > 0 || document) && (
        <section aria-labelledby="installed-templates-heading">
          <h3 id="installed-templates-heading" className="mb-3 text-sm font-medium">Installed</h3>
          <ResourceTable label="Installed templates" columns={["Template", "Comes in as", "Last applied", "Status"]}>
            {document && (
              <ResourceRow name="Universe document" onOpen={(trigger) => open(DOCUMENT, trigger)}>
                <ResourceIdentityCell name="Universe document" subtitle="config apply" mono
                  icon={<UniverseIcon icon={DOCUMENT_ILLUSTRATION} className="size-8" />} compactDescription={document.starter ? "Starter copy" : "Managed by config apply"} />
                <TableCell className="hidden sm:table-cell">
                  <ResourceValue description={document.starter ? "Now this universe's own" : "Changes only by applying the document"}>
                    {document.starter ? "Starter copy" : "Managed"}
                  </ResourceValue>
                </TableCell>
                <TableCell className="hidden sm:table-cell"><ResourceValue>{lastApplied(documentLink)}</ResourceValue></TableCell>
                <TableCell>{documentLink && <ResourceStatusBadge status={templateLinkStatus(documentLink)} />}</TableCell>
              </ResourceRow>
            )}
            {installed.map((entry) => (
              <ResourceRow key={entry.templateId} name={templateName(entry)} onOpen={(trigger) => open(entry.templateId, trigger)}
                action={editable && needsRetry(entry.link) ? (
                  <Button variant="outline" size="sm" disabled={apply.isPending} onClick={() => apply.mutate(entry.templateId)}>
                    <RetryIcon data-icon="inline-start" />Retry
                  </Button>
                ) : undefined}>
                <ResourceIdentityCell name={templateName(entry)} subtitle={entry.handle} mono
                  icon={<TemplateIllustration metadata={entry.metadata} className="size-8" />} compactDescription={comesInAs(entry)} />
                <TableCell className="hidden sm:table-cell">
                  <ResourceValue description={source(entry)}>{comesInAs(entry)}</ResourceValue>
                </TableCell>
                <TableCell className="hidden sm:table-cell"><ResourceValue>{lastApplied(entry.link)}</ResourceValue></TableCell>
                <TableCell>{entry.link && <ResourceStatusBadge status={templateLinkStatus(entry.link)} />}</TableCell>
              </ResourceRow>
            ))}
          </ResourceTable>
          {apply.error && !selected && <p role="alert" className="mt-2 text-sm text-destructive">{apply.error.message}</p>}
        </section>
      )}
      {offered.length > 0 && (
        <AvailableTemplates
          entries={available}
          editable={editable}
          busy={busy}
          onChoose={(entry) => propose({ entry, action: entry.starter ? "add" : "install", takeOver: false })}
        />
      )}
      {selectedEntry && (
        <InstalledTemplateDetails
          universe={universe}
          entry={selectedEntry}
          href={managesTemplates ? adminTemplatePath(selectedEntry.handle) : undefined}
          editable={editable}
          finalFocus={triggerRef}
          applying={apply.isPending}
          applyError={apply.error}
          onClose={() => setSelected(null)}
          onApply={() => apply.mutate(selectedEntry.templateId)}
          onUninstall={() => propose({ entry: selectedEntry, action: "uninstall", takeOver: selectedEntry.takeOver })}
          onTakeOver={(takeOver) => propose({ entry: selectedEntry, action: "change", takeOver })}
        />
      )}
      {selected === DOCUMENT && document && (
        <DocumentDetails
          document={document}
          link={documentLink}
          stoppable={editable && !document.starter && documentLink !== null && documentLink.status !== "removing"}
          finalFocus={triggerRef}
          checking={checkStop.isPending}
          checkError={checkStop.error}
          onClose={() => setSelected(null)}
          onStop={() => { stop.reset(); checkStop.mutate(); }}
        />
      )}
      {proposal && (
        <ProposalDialog
          universe={universe}
          proposal={proposal}
          changes={check.isPending ? null : check.data?.changes ?? null}
          checkError={check.error}
          saveError={save.error}
          saving={save.isPending}
          unlinking={save.isPending && Boolean(save.variables?.unlink)}
          onTakeOver={(takeOver) => propose({ ...proposal, takeOver })}
          onClose={() => { if (!save.isPending) setProposal(null); }}
          onSave={(unlink) => save.mutate({ templates: choicesFor(proposal), ...(unlink ? { unlink: [proposal.entry.templateId] } : {}) })}
        />
      )}
      <Dialog open={documentPlan !== null} onOpenChange={(next) => { if (!next && !stop.isPending) setDocumentPlan(null); }}>
        <DialogContent className="max-h-[min(92dvh,800px)] overflow-y-auto sm:max-w-lg">
          <DialogHeader>
            <DialogTitle>Stop the universe document managing {universe.name}?</DialogTitle>
            <DialogDescription>
              Uninstalling removes what the universe document manages, listed below, and what depends on it stops
              working. Keep as editable copies ends its management instead and leaves everything in {universe.name} as
              its own. The next apply of the document manages what it declares again.
            </DialogDescription>
          </DialogHeader>
          {documentPlan && <TemplatePlanView changes={[documentPlan]} universeNames={false} />}
          {stop.error && <p role="alert" className="text-sm text-destructive">{stop.error.message}</p>}
          <DialogFooter>
            <Button variant="outline" disabled={stop.isPending} onClick={() => setDocumentPlan(null)}>Cancel</Button>
            <Button variant="outline" disabled={stop.isPending} onClick={() => stop.mutate(true)}>
              {stop.isPending && stop.variables ? "Saving…" : "Keep as editable copies"}
            </Button>
            <Button variant="destructive" disabled={stop.isPending} onClick={() => stop.mutate(false)}>
              {stop.isPending && !stop.variables ? "Uninstalling…" : "Uninstall"}
            </Button>
          </DialogFooter>
        </DialogContent>
      </Dialog>
    </>
  );
}

/// How a template comes into the universe.
function comesInAs(entry: UniverseTemplateEntry): string {
  return entry.starter ? "Starter copy" : "Managed";
}

/// Where a template comes from: a rule requires it, or the universe's
/// Owners chose it.
function source(entry: UniverseTemplateEntry): string {
  if (entry.mode === "required") return (entry.starter ? COPIED_FOR : REQUIRED_FOR)[entry.scope];
  return entry.starter ? "Added by an Owner" : "Installed by an Owner";
}

function lastApplied(link: TemplateLinkView | null): string {
  if (!link) return "Not yet";
  if (link.status === "removing") return "Removing";
  return link.appliedAt ? formatTemplateTime(link.appliedAt) : "Not yet";
}

/// Whether a link's last apply did not finish as it should: some entries
/// were skipped or failed, or it failed and waits to be tried again.
function needsRetry(link: TemplateLinkView | null): boolean {
  return link?.status === "incomplete" || (link?.status === "pending" && Boolean(link.report?.error));
}

/// Why a link needs a retry, in a line.
function linkProblem(link: TemplateLinkView | null): string | null {
  if (!link || !needsRetry(link)) return null;
  if (link.report?.error) return link.report.error;
  const missed = link.report?.entries.filter((entry) => entry.outcome === "skipped" || entry.outcome === "failed") ?? [];
  if (missed.length === 0) return null;
  return `${missed.length === 1 ? "One entry was" : `${missed.length} entries were`} skipped or failed: ${missed.map((entry) => entry.resourceId).join(", ")}. The universe may already have a resource with the same ID.`;
}

/// The offered templates the universe has not installed or added, as
/// cards, with the tag filter of the templates list and, once there are
/// many, a search.
function AvailableTemplates({ entries, editable, busy, onChoose }: {
  entries: UniverseTemplateEntry[];
  editable: boolean;
  busy: boolean;
  onChoose: (entry: UniverseTemplateEntry) => void;
}) {
  const [query, setQuery] = useState("");
  const [tag, setTag] = useState<string | null>(null);
  const tags = [...new Set(entries.flatMap((entry) => entry.tags))].sort((left, right) => left.localeCompare(right));
  const words = query.trim().toLowerCase();
  const shown = entries.filter((entry) =>
    (!tag || entry.tags.includes(tag)) &&
    (!words || [templateName(entry), entry.handle, entry.description ?? "", ...entry.tags].join(" ").toLowerCase().includes(words)));
  return (
    <section aria-labelledby="available-templates-heading">
      <div className="mb-3 flex flex-wrap items-center justify-between gap-3">
        <h3 id="available-templates-heading" className="text-sm font-medium">Available</h3>
        {entries.length >= SEARCH_FROM && (
          <div className="relative w-full sm:w-56">
            <SearchIcon className="pointer-events-none absolute top-1/2 left-2.5 size-4 -translate-y-1/2 text-muted-foreground" />
            <Input value={query} onChange={(event) => setQuery(event.target.value)} placeholder="Search templates" aria-label="Search templates" className="pl-8" />
          </div>
        )}
      </div>
      {tags.length > 0 && (
        <div role="group" aria-label="Filter by tag" className="mb-3 flex flex-wrap items-center gap-2">
          <span className="text-sm text-muted-foreground">Tags:</span>
          <Button size="xs" variant={tag === null ? "secondary" : "ghost"} aria-pressed={tag === null} onClick={() => setTag(null)}>All</Button>
          {tags.map((name) => (
            <Button key={name} size="xs" variant={tag === name ? "secondary" : "ghost"} aria-pressed={tag === name}
              onClick={() => setTag(tag === name ? null : name)}>
              {name}
            </Button>
          ))}
        </div>
      )}
      {entries.length === 0 ? (
        <p className="text-sm text-muted-foreground">Every template offered to this universe is installed.</p>
      ) : shown.length === 0 ? (
        <p className="text-sm text-muted-foreground">No offered template matches.</p>
      ) : (
        <ul aria-label="Offered templates" className="grid gap-3 sm:grid-cols-2 lg:grid-cols-3">
          {shown.map((entry) => (
            <li key={entry.templateId} className="grid">
              <Card data-template={entry.handle} className="gap-0 px-5 py-5">
                <div className="flex items-start justify-between gap-3">
                  <TemplateIllustration metadata={entry.metadata} className="-m-1 size-14" />
                  <Badge variant="outline" className="font-normal text-muted-foreground">{comesInAs(entry)}</Badge>
                </div>
                <div className="mt-4 grid gap-0.5">
                  <h4 data-template-name className="truncate font-medium">{templateName(entry)}</h4>
                  <span className="truncate font-mono text-xs text-muted-foreground">{entry.handle}</span>
                </div>
                {entry.description && <p className="mt-2 line-clamp-3 text-sm text-muted-foreground">{entry.description}</p>}
                <p className="mt-3 text-xs text-muted-foreground">{templateSummary(entry.entries)}</p>
                <div className="mt-auto flex items-end justify-between gap-3 pt-4">
                  <div className="flex min-w-0 flex-wrap gap-1">
                    {entry.tags.map((name) => <Badge key={name} variant="outline" className="font-normal">{name}</Badge>)}
                  </div>
                  {editable && (
                    <Button variant="outline" size="sm" disabled={busy} onClick={() => onChoose(entry)}>
                      {entry.starter ? "Add copy" : "Install"}
                    </Button>
                  )}
                </div>
              </Card>
            </li>
          ))}
        </ul>
      )}
    </section>
  );
}

/// An installed or copied template: where it comes from, its last apply,
/// what it adds, and what an Owner can do with it.
function InstalledTemplateDetails({ universe, entry, href, editable, finalFocus, applying, applyError, onClose, onApply, onUninstall, onTakeOver }: {
  universe: Universe;
  entry: UniverseTemplateEntry;
  href: string | undefined;
  editable: boolean;
  finalFocus: RefObject<HTMLElement | null>;
  applying: boolean;
  applyError: Error | null;
  onClose: () => void;
  onApply: () => void;
  onUninstall: () => void;
  onTakeOver: (takeOver: boolean) => void;
}) {
  const link = entry.link;
  const required = entry.mode === "required";
  const removing = link?.status === "removing";
  const problem = linkProblem(link);
  const name = templateName(entry);
  return (
    <ResourceDetailsDialog
      open
      onOpenChange={(next) => { if (!next) onClose(); }}
      title={name}
      description={entry.description ?? `A template ${entry.starter ? "copied into" : "installed in"} ${universe.name}.`}
      icon={<TemplateIllustration metadata={entry.metadata} className="size-6" />}
      finalFocus={finalFocus}
    >
      {problem && <InfoBox tone="warning" title="The last apply did not finish">{problem}</InfoBox>}
      <ResourceDetailsGrid>
        <ResourceDetail label="Template" mono>
          {href ? <Link to={href} className="underline underline-offset-2">{entry.handle}</Link> : entry.handle}
        </ResourceDetail>
        <ResourceDetail label="Status">{link ? <ResourceStatusBadge status={templateLinkStatus(link)} /> : "Not applied yet"}</ResourceDetail>
        <ResourceDetail label="Comes in as">{entry.starter ? `Starter copy, now ${universe.name}'s own` : `Managed: read-only in ${universe.name}, kept equal to the template`}</ResourceDetail>
        <ResourceDetail label="Source">{source(entry)}</ResourceDetail>
        <ResourceDetail label={link?.status === "copied" ? "Copied" : "Last applied"}>{lastApplied(link)}</ResourceDetail>
        {!entry.starter && <ResourceDetail label="Existing resources">{entry.takeOver ? "Taken over" : "Left alone; the template skips their IDs"}</ResourceDetail>}
        {entry.tags.length > 0 && (
          <ResourceDetail label="Tags">
            <span className="flex flex-wrap gap-1">{entry.tags.map((tag) => <Badge key={tag} variant="outline" className="font-normal">{tag}</Badge>)}</span>
          </ResourceDetail>
        )}
      </ResourceDetailsGrid>
      <TemplateContents entries={entry.entries} />
      {editable && !required && !entry.starter && !removing && (
        <div className="flex items-start justify-between gap-4">
          <div className="grid gap-0.5">
            <label htmlFor="template-take-over" className="text-sm font-medium">Take over existing resources</label>
            <p className="text-sm text-muted-foreground">Resources in {universe.name} with the same ID become managed by the template instead of being skipped.</p>
          </div>
          <Switch id="template-take-over" checked={entry.takeOver} onCheckedChange={(checked) => onTakeOver(checked)} />
        </div>
      )}
      {(editable && !removing) || applyError ? (
        <ResourceActions>
          {applyError && <p role="alert" className="basis-full text-sm text-destructive">{applyError.message}</p>}
          {editable && !removing && !required && !entry.starter && (
            <Button variant="outline" className="text-destructive" onClick={onUninstall}>Uninstall</Button>
          )}
          {editable && !removing && (
            <div className="ml-auto flex flex-wrap gap-2">
              {entry.starter ? (
                <Button variant="outline" disabled={applying || link?.status !== "copied"} onClick={onApply}
                  title="Creates what is missing from the copy; nothing that exists is replaced">
                  {applying ? "Adding…" : "Add again"}
                </Button>
              ) : (
                <Button variant={needsRetry(link) ? "default" : "outline"} disabled={applying} onClick={onApply}
                  title="Puts back anything changed outside the template">
                  <RetryIcon data-icon="inline-start" />
                  {applying ? "Applying…" : needsRetry(link) ? "Retry" : "Apply again"}
                </Button>
              )}
            </div>
          )}
        </ResourceActions>
      ) : null}
    </ResourceDetailsDialog>
  );
}

/// What the universe document manages, entry by entry, as its sections
/// name them.
function documentEntries(content: UniverseDocumentView["content"]) {
  const ids = (items: ReadonlyArray<Record<string, unknown>> | undefined, key: string) => (items ?? []).map((item) => String(item[key] ?? ""));
  return [
    ...ids(content.credentials, "credentialId").map((resourceId) => ({ kind: "credential" as const, resourceId })),
    ...Object.entries(content.modelDefaults ?? {}).filter(([, model]) => model).map(([resourceId]) => ({ kind: "modelDefault" as const, resourceId })),
    ...ids(content.mcpServers, "serverId").map((resourceId) => ({ kind: "mcpServer" as const, resourceId })),
    ...(content.workspaces ?? []).map((workspace) => ({ kind: "workspace" as const, resourceId: workspace.workspaceId })),
    ...ids(content.profiles, "profileId").map((resourceId) => ({ kind: "profile" as const, resourceId })),
  ];
}

/// The universe document's install: what it manages, its status and its
/// last apply. It changes only through `config apply` of the document, so
/// nothing here edits it; an Owner can stop it managing, which uninstalls
/// what it manages or keeps it as the universe's own. A later apply of the
/// document manages it again. A starter document, copied and then the
/// universe's own, has nothing to stop.
function DocumentDetails({ document, link, stoppable, finalFocus, checking, checkError, onClose, onStop }: {
  document: UniverseDocumentView;
  link: TemplateLinkView | null;
  stoppable: boolean;
  finalFocus: RefObject<HTMLElement | null>;
  checking: boolean;
  checkError: Error | null;
  onClose: () => void;
  onStop: () => void;
}) {
  return (
    <ResourceDetailsDialog
      open
      onOpenChange={(next) => { if (!next) onClose(); }}
      title="Universe document"
      description={<>The sections <InlineCode>lightspeed config apply</InlineCode> of this universe's document manages through the Platform. It changes only by applying the document.</>}
      icon={<UniverseIcon icon={DOCUMENT_ILLUSTRATION} className="size-6" />}
      finalFocus={finalFocus}
    >
      <ResourceDetailsGrid>
        <ResourceDetail label="Status">{link ? <ResourceStatusBadge status={templateLinkStatus(link)} /> : "Not applied yet"}</ResourceDetail>
        <ResourceDetail label="Comes in as">{document.starter ? "Starter copy, now this universe's own" : "Managed by config apply"}</ResourceDetail>
        <ResourceDetail label={link?.status === "copied" ? "Copied" : "Last applied"}>{lastApplied(link)}</ResourceDetail>
        <ResourceDetail label="Document updated">{formatTemplateTime(document.updatedAt)}</ResourceDetail>
      </ResourceDetailsGrid>
      <TemplateContents entries={documentEntries(document.content)} title="What it manages" />
      {stoppable || checkError ? (
        <ResourceActions>
          {checkError && <p role="alert" className="basis-full text-sm text-destructive">{checkError.message}</p>}
          {stoppable && <Button variant="outline" className="text-destructive" disabled={checking} onClick={onStop}>Stop managing</Button>}
        </ResourceActions>
      ) : null}
    </ResourceDetailsDialog>
  );
}

/// Whether a plan skips an entry because the universe already has a
/// resource with its ID that no template owns: the one case taking over
/// changes. An ID another template holds is never taken over, and a skipped
/// shared vault is about the vault's rules, not a collision.
function hasTakeableConflict(changes: readonly TemplatePlan[] | null): boolean {
  return changes?.some((plan) => plan.entries.some((entry) => entry.action === "skip" && entry.kind !== "vault" && !entry.heldByTemplate)) ?? false;
}

const TITLES: Record<Action, (name: string) => string> = {
  install: (name) => `Install ${name}`,
  add: (name) => `Add a copy of ${name}`,
  change: (name) => `Change how ${name} installs`,
  uninstall: (name) => `Uninstall ${name}?`,
};
const NOTES: Record<Action, (universe: string) => string> = {
  install: (universe) => `Managed: what it adds is read-only in ${universe}, kept equal to the template as it changes, and removed when it is uninstalled.`,
  add: (universe) => `A starter copy: what is free is created, what ${universe} already has is left alone, and the copies are ${universe}'s own to change.`,
  change: () => "What the template manages is kept equal to it.",
  uninstall: (universe) => `Uninstalling removes what the template manages, listed below, and what depends on it stops working. Keep as editable copies ends the install instead and leaves everything in ${universe} as its own.`,
};
const CONFIRM: Record<Exclude<Action, "uninstall">, string> = { install: "Install", add: "Add copy", change: "Confirm" };

/// One change to the universe's templates, in the details dialog's form:
/// for an install or a copy, what the template adds and, for an install,
/// whether it takes over existing resources; then what the change does
/// in the universe, checked before anything is saved.
function ProposalDialog({ universe, proposal, changes, checkError, saveError, saving, unlinking, onTakeOver, onClose, onSave }: {
  universe: Universe;
  proposal: Proposal;
  changes: TemplatePlan[] | null;
  checkError: Error | null;
  saveError: Error | null;
  saving: boolean;
  unlinking: boolean;
  onTakeOver: (takeOver: boolean) => void;
  onClose: () => void;
  onSave: (unlink: boolean) => void;
}) {
  const { entry, action } = proposal;
  const adding = action === "install" || action === "add";
  return (
    <ResourceDetailsDialog
      open
      onOpenChange={(next) => { if (!next) onClose(); }}
      title={TITLES[action](templateName(entry))}
      description={NOTES[action](universe.name)}
      icon={<TemplateIllustration metadata={entry.metadata} className="size-6" />}
    >
      {adding && entry.description && <p className="text-sm">{entry.description}</p>}
      <div className="grid gap-2">
        <div className="grid gap-0.5">
          <h3 className="text-sm font-medium">Planned changes in {universe.name}</h3>
          <p className="text-xs text-muted-foreground">A preview: nothing changes until you choose {action === "uninstall" ? "Uninstall or Keep as editable copies" : CONFIRM[action]}.</p>
        </div>
        {checkError ? (
          <p role="alert" className="text-sm text-destructive">{checkError.message}</p>
        ) : changes ? (
          <TemplatePlanView changes={changes} universeNames={false} />
        ) : (
          <p className="text-sm text-muted-foreground">Checking…</p>
        )}
        {/* Below the plan, and only when taking over would change it: the
            plan skips something the universe holds under the template's IDs
            (or takeover is on, to turn it off again). */}
        {action === "install" && (proposal.takeOver || hasTakeableConflict(changes)) && (
          <label className="flex items-start gap-2 text-sm">
            <Checkbox className="mt-0.5" checked={proposal.takeOver} disabled={saving} onCheckedChange={(checked) => onTakeOver(checked === true)} />
            <span className="grid gap-0.5">
              <span>Take over existing resources</span>
              <span className="text-xs text-muted-foreground">Replace what {universe.name} already has under the template's IDs, instead of skipping it.</span>
            </span>
          </label>
        )}
      </div>
      <ResourceActions>
        {saveError && <p role="alert" className="basis-full text-sm text-destructive">{saveError.message}</p>}
        <div className="ml-auto flex flex-wrap gap-2">
          <Button variant="outline" disabled={saving} onClick={onClose}>Cancel</Button>
          {action === "uninstall" ? (
            <>
              <Button variant="outline" disabled={saving || !changes} onClick={() => onSave(true)}>
                {unlinking ? "Saving…" : "Keep as editable copies"}
              </Button>
              <Button variant="destructive" disabled={saving || !changes} onClick={() => onSave(false)}>
                {saving && !unlinking ? "Uninstalling…" : "Uninstall"}
              </Button>
            </>
          ) : (
            <Button disabled={saving || !changes} onClick={() => onSave(false)}>
              {saving ? "Saving…" : CONFIRM[action]}
            </Button>
          )}
        </div>
      </ResourceActions>
    </ResourceDetailsDialog>
  );
}
