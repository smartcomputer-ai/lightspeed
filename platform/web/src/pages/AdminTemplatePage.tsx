import { useState, type ReactNode } from "react";
import { Link, useNavigate, useParams } from "react-router-dom";
import { useMutation, useQueryClient } from "@tanstack/react-query";
import {
  formatUploadBytes,
  templateFileBytes,
  templateFileCount,
  type PlatformOperationResult,
  type TemplateContent,
  type TemplateFile,
  type TemplateLinkView,
  type TemplatePlan,
  type TemplateRuleView,
  type TemplateView,
  type TemplateWorkspace,
} from "@lightspeed-ai/platform-shared";
import { BackIcon, LockedIcon, RefreshIcon } from "@/icons";
import { Badge } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import { CodeBlock, InlineCode } from "@/components/ui/code-block";
import { Card, CardDescription, CardFooter, CardHeader, CardTitle } from "@/components/ui/card";
import { Dialog, DialogContent, DialogDescription, DialogFooter, DialogHeader, DialogTitle } from "@/components/ui/dialog";
import { LoadingNote, PageHeader, SectionHeader } from "@/components/page";
import { ReadError } from "@/components/read-error";
import { ResourceDetail, ResourceDetailsGrid } from "@/components/resource-details-dialog";
import { ResourceStatusBadge } from "@/components/resource-table";
import { TemplateApplyReportView, TemplatePlanView } from "@/components/templates/template-report";
import { useDocumentTitle } from "@/lib/document-title";
import { platformApi } from "@/lib/platform-api";
import {
  adminTemplatesPath,
  formatTemplateTime,
  invalidateTemplateReach,
  templateLinkStatus,
  templateName,
  templateRuleLabel,
  useApplyTemplate,
  useTemplate,
} from "@/lib/templates";

/// One template, for Platform Admins: its document, read-only, where it
/// applies, and how each linked universe stands. Templates are written with
/// the CLI; this page applies them again or deletes them.
export function AdminTemplatePage() {
  const { template: reference = "" } = useParams();
  const template = useTemplate(reference);
  useDocumentTitle(template.data ? [templateName(template.data.template)] : []);
  return (
    <>
      <Link to={adminTemplatesPath} className="mb-3 inline-flex items-center gap-1 text-sm text-muted-foreground hover:text-foreground">
        <BackIcon aria-hidden="true" className="size-3.5" />
        Templates
      </Link>
      {template.isLoading && <LoadingNote />}
      {template.error && <ReadError error={template.error} loading={!template.data} prefix="Template unavailable" />}
      {template.data && <TemplateDetails key={template.data.template.id} template={template.data.template} links={template.data.links} />}
    </>
  );
}

function TemplateDetails({ template, links }: { template: TemplateView; links: TemplateLinkView[] }) {
  const apply = useApplyTemplate(template.id);
  return (
    <>
      <PageHeader
        title={templateName(template)}
        description={template.description ?? `${template.handle} · ${template.entryCount === 1 ? "1 entry" : `${template.entryCount} entries`}`}
        actions={
          <Button variant="outline" disabled={apply.isPending || links.length === 0} onClick={() => apply.mutate()}>
            <RefreshIcon data-icon="inline-start" />
            {apply.isPending ? "Applying…" : "Apply to all"}
          </Button>
        }
      />
      {apply.error && <p role="alert" className="mb-4 text-sm text-destructive">{apply.error.message}</p>}
      {apply.data && !apply.error && (
        <p role="status" className="mb-4 text-sm text-muted-foreground">
          {apply.data.links === 0 ? "No universe has it installed." : `${apply.data.links === 1 ? "1 universe" : `${apply.data.links} universes`} will get the template again.`}
        </p>
      )}
      <div className="grid gap-10">
        <section>
          <SectionHeader title="About" />
          <ResourceDetailsGrid>
            <ResourceDetail label="Handle" mono>{template.handle}</ResourceDetail>
            <ResourceDetail label="Entries">{template.entryCount}</ResourceDetail>
            <ResourceDetail label="Tags">
              {template.tags.length === 0 ? "None" : (
                <span className="flex flex-wrap gap-1">{template.tags.map((tag) => <Badge key={tag} variant="outline" className="font-normal">{tag}</Badge>)}</span>
              )}
            </ResourceDetail>
            <ResourceDetail label="Metadata">
              {Object.keys(template.metadata).length === 0 ? "None" : (
                <ul className="grid gap-0.5">
                  {Object.entries(template.metadata).map(([key, value]) => <li key={key}><span className="font-mono text-xs">{key}</span>: {value}</li>)}
                </ul>
              )}
            </ResourceDetail>
            <ResourceDetail label="Updated">{formatTemplateTime(template.updatedAt)}{template.updatedBy ? ` by ${template.updatedBy}` : ""}</ResourceDetail>
            <ResourceDetail label="Content hash" mono>{template.contentHash.slice(0, 12)}</ResourceDetail>
          </ResourceDetailsGrid>
          <p className="mt-4 text-sm text-muted-foreground">
            Templates are written as documents and applied with <InlineCode>lightspeed config apply</InlineCode>.
          </p>
        </section>
        <TemplateRules rules={template.rules} />
        <TemplateLinks links={links} />
        <TemplateDocument template={template} />
        <section className="grid gap-6">
          <SectionHeader title="Settings" />
          <DeleteCard template={template} />
        </section>
      </div>
    </>
  );
}

function TemplateRules({ rules }: { rules: TemplateRuleView[] }) {
  return (
    <section>
      <SectionHeader
        title="Where it applies"
        description="A required template is installed in every universe a rule reaches and cannot be uninstalled there. An offered one is listed in those universes' settings for their Owners to install. An installed template manages what it writes: it is read-only in the universe and removed at uninstall. A starter rule hands the template out as a copy instead, which the universe owns: once for a required rule, when an Owner adds it for an offered one. Where rules overlap, required wins, then the most specific scope."
      />
      {rules.length === 0 ? (
        <p className="text-sm text-muted-foreground">No rule yet: the template is installed in no universe.</p>
      ) : (
        <ul aria-label="Rules" className="divide-y rounded-lg border">
          {rules.map((rule) => (
            <li key={`${rule.scope}/${rule.organizationId ?? ""}`} className="flex flex-wrap items-center gap-2 px-3 py-2 text-sm">
              {rule.mode === "required" && !rule.starter && <LockedIcon aria-hidden="true" className="size-3.5 shrink-0 text-muted-foreground" />}
              <span>{templateRuleLabel(rule)}</span>
            </li>
          ))}
        </ul>
      )}
    </section>
  );
}

function TemplateLinks({ links }: { links: TemplateLinkView[] }) {
  const rows = links.slice().sort((left, right) => left.universeHandle.localeCompare(right.universeHandle));
  return (
    <section>
      <SectionHeader title="Installed in" description="An install is applied when it is made, when the template changes, and when someone asks; an uninstall removes what it managed in the background. A starter copy is made once and then belongs to the universe." />
      {rows.length === 0 ? (
        <p className="text-sm text-muted-foreground">No universe has it installed.</p>
      ) : (
        <ul aria-label="Installed in" className="divide-y rounded-lg border">
          {rows.map((link) => (
            <li key={link.universeId} className="grid gap-2 px-3 py-2">
              <div className="flex flex-wrap items-center gap-x-3 gap-y-1 text-sm">
                <span className="min-w-0 flex-1 truncate font-mono text-xs">{link.universeHandle}</span>
                <span className="text-muted-foreground">
                  {link.mode === "required" ? "Required" : "Chosen by the universe"}{link.starter ? ", starter copy" : ""}{link.takeOver ? ", takes over" : ""}
                </span>
                <ResourceStatusBadge status={templateLinkStatus(link)} />
                <span className="text-xs text-muted-foreground">
                  {link.status === "removing" ? "Removing what it managed"
                    : link.status === "copied" ? `Copied ${formatTemplateTime(link.appliedAt)}`
                      : link.appliedAt ? `Applied ${formatTemplateTime(link.appliedAt)}` : "Not applied yet"}
                </span>
              </div>
              {link.report && (
                <details className="text-sm">
                  <summary className="cursor-action text-xs text-muted-foreground">Report</summary>
                  <div className="mt-2"><TemplateApplyReportView report={link.report} /></div>
                </details>
              )}
            </li>
          ))}
        </ul>
      )}
    </section>
  );
}

/// The template's sections, readably, and the document as the CLI writes it.
function TemplateDocument({ template }: { template: TemplateView }) {
  const content = template.content;
  const document = {
    schemaVersion: 1,
    kind: "template",
    handle: template.handle,
    ...(template.displayName ? { displayName: template.displayName } : {}),
    ...(template.description ? { description: template.description } : {}),
    ...(template.tags.length ? { tags: template.tags } : {}),
    ...(Object.keys(template.metadata).length ? { metadata: template.metadata } : {}),
    appliesTo: template.rules.map((rule) => ({
      scope: rule.scope,
      ...(rule.scope === "organization" ? { organization: rule.organizationHandle ?? rule.organizationId } : {}),
      mode: rule.mode,
      ...(rule.takeOver ? { takeOver: true } : {}),
      ...(rule.starter ? { starter: true } : {}),
    })),
    ...sections(content),
  };
  return (
    <section className="grid gap-4">
      <SectionHeader title="Document" description="What the template writes into each universe it is installed in, in this order. Removal runs in the reverse order." />
      <DocumentSection title="Shared vaults" entries={content.vaults} empty="No shared vaults." render={(vault) => <EntryLine id={vault} />}
        note="Attached while the template is installed, where the vault's rules offer or require it for the universe." />
      <DocumentSection title="Credentials" entries={content.credentials} empty="No credentials." render={(entry) => (
        <EntryLine id={text(entry.credentialId)} name={text(entry.displayName)} detail={text(entry.audience) ? `Allowed URL ${text(entry.audience)}` : undefined} />
      )} note="Declared without a value: each universe sets its own." />
      <DocumentSection title="Model defaults" entries={content.modelDefaults ? Object.entries(content.modelDefaults).filter(([, model]) => model) : []}
        empty="No model defaults." render={([slot, model]) => (
          <EntryLine id={slot === "agentRun" ? "Agent runs" : "Speech-to-text"} detail={model ? `${model.providerId} · ${model.model} · ${model.apiKind}` : undefined} />
        )} />
      <DocumentSection title="MCP servers" entries={content.mcpServers} empty="No MCP servers." render={(entry) => (
        <EntryLine id={text(entry.serverId)} name={text(entry.displayName)} detail={[text(entry.serverUrl), authLabel(entry.authPolicy), tools(entry.allowedTools)].filter(Boolean).join(" · ")} />
      )} />
      <DocumentSection title="Workspaces" entries={content.workspaces} empty="No workspaces." render={(workspace) => <WorkspaceLine workspace={workspace} />}
        note="Created when missing and never deleted. The files are the template's: each path is kept equal to it." />
      <DocumentSection title="Profiles" entries={content.profiles} empty="No profiles." render={(entry) => (
        <EntryLine id={text(entry.profileId)} name={text(entry.displayName)} detail={text(entry.description)} />
      )} />
      <details className="rounded-lg border p-4">
        <summary className="cursor-action text-sm font-medium">Raw document</summary>
        <CodeBlock aria-label="Template document" className="mt-3 max-h-[32rem]" language="JSON" code={JSON.stringify(document, null, 2)} />
      </details>
    </section>
  );
}

/// The sections in the order an apply writes them, without the envelope.
/// A workspace's files show their path and size, not their content.
function sections(content: TemplateContent): Record<string, unknown> {
  const { vaults, credentials, modelDefaults, mcpServers, workspaces, profiles } = content;
  return {
    ...(vaults?.length ? { vaults } : {}),
    ...(credentials?.length ? { credentials } : {}),
    ...(modelDefaults && Object.keys(modelDefaults).length ? { modelDefaults } : {}),
    ...(mcpServers?.length ? { mcpServers } : {}),
    ...(workspaces?.length ? { workspaces: workspaces.map((workspace) => ({ ...workspace, ...(workspace.files ? { files: workspace.files.map(fileSummary) } : {}) })) } : {}),
    ...(profiles?.length ? { profiles } : {}),
  };
}

/// A file entry without its content: a file's size, or a directory's files
/// and size.
function fileSummary(file: TemplateFile): Record<string, unknown> {
  if ("directory" in file) return { path: file.path, directory: `${templateFileCount(file)} files, ${formatUploadBytes(templateFileBytes(file))}` };
  return { path: file.path, size: formatUploadBytes(templateFileBytes(file)), ...(file.executable ? { executable: true } : {}) };
}

/// A workspace and its files: listed when given inline, or the snapshot in
/// the template store that holds them.
function WorkspaceLine({ workspace }: { workspace: TemplateWorkspace }) {
  const files = workspace.files ?? [];
  const detail = workspace.snapshotRef !== undefined ? `Files in the template store, snapshot ${workspace.snapshotRef.slice("sha256:".length, "sha256:".length + 12)}`
    : files.length === 0 ? "No files" : undefined;
  return (
    <div className="grid min-w-0 gap-1">
      <EntryLine id={workspace.workspaceId} name={workspace.displayName} detail={detail} />
      {files.length > 0 && (
        <ul aria-label={`Files in ${workspace.workspaceId}`} className="grid gap-0.5 text-xs text-muted-foreground">
          {files.map((file) => (
            <li key={file.path} className="flex min-w-0 gap-2">
              <span className="min-w-0 flex-1 truncate font-mono" title={file.path}>{file.path}{"directory" in file ? "/" : ""}</span>
              <span className="shrink-0 tabular-nums">
                {"directory" in file ? `${templateFileCount(file) === 1 ? "1 file" : `${templateFileCount(file)} files`}, ` : ""}{formatUploadBytes(templateFileBytes(file))}
              </span>
            </li>
          ))}
        </ul>
      )}
    </div>
  );
}

function DocumentSection<Entry>({ title, entries, empty, render, note }: {
  title: string;
  entries: readonly Entry[] | undefined;
  empty: string;
  render: (entry: Entry) => ReactNode;
  note?: string;
}) {
  const list = entries ?? [];
  return (
    <div className="grid gap-2">
      <h3 className="text-sm font-semibold">{title}</h3>
      {list.length === 0 ? <p className="text-sm text-muted-foreground">{empty}</p> : (
        <>
          <ul aria-label={title} className="divide-y rounded-lg border">
            {list.map((entry, index) => <li key={index} className="px-3 py-2">{render(entry)}</li>)}
          </ul>
          {note && <p className="text-xs text-muted-foreground">{note}</p>}
        </>
      )}
    </div>
  );
}

function EntryLine({ id, name, detail }: { id: string | undefined; name?: string; detail?: string }) {
  return (
    <div className="grid min-w-0 gap-0.5 text-sm">
      <span className="truncate">
        {name && <span className="font-medium">{name} </span>}
        <span className={name ? "font-mono text-xs text-muted-foreground" : "font-medium"}>{id ?? "—"}</span>
      </span>
      {detail && <span className="truncate text-xs text-muted-foreground" title={detail}>{detail}</span>}
    </div>
  );
}

function text(value: unknown): string | undefined {
  return typeof value === "string" && value.trim() ? value : undefined;
}

function authLabel(policy: unknown): string | undefined {
  const type = policy && typeof policy === "object" ? (policy as { type?: unknown }).type : undefined;
  if (typeof type !== "string" || type === "none") return undefined;
  return type.includes("OAuth") ? "Sign-in per universe" : "Bearer token";
}

function tools(value: unknown): string | undefined {
  return Array.isArray(value) && value.length ? `${value.length === 1 ? "1 tool" : `${value.length} tools`}` : undefined;
}

type DeletePlan = PlatformOperationResult<"platform/templates/delete">;

/// Deleting first asks the Platform which links would end and what each
/// uninstall removes. Deleting uninstalls everywhere; unlinking instead
/// leaves what the template wrote in each universe as local copies.
function DeleteCard({ template }: { template: TemplateView }) {
  const client = useQueryClient();
  const navigate = useNavigate();
  const [plan, setPlan] = useState<TemplatePlan[] | null>(null);
  const check = useMutation({
    mutationFn: () => platformApi("platform/templates/delete", { template: template.id, dryRun: true }),
    onSuccess: (result: DeletePlan) => setPlan(result.changes),
  });
  const remove = useMutation({
    mutationFn: (unlink: boolean) => platformApi("platform/templates/delete", { template: template.id, ...(unlink ? { unlink } : {}) }),
    onSuccess: async () => {
      setPlan(null);
      await invalidateTemplateReach(client, "none");
      navigate(adminTemplatesPath);
    },
  });
  const installs = plan?.filter((change) => change.link !== "unlinked" && change.link !== "copied").length ?? 0;
  return (
    <Card className="border-destructive/40">
      <CardHeader>
        <CardTitle className="text-destructive">Delete template</CardTitle>
        <CardDescription>
          Deletes the template and its rules and uninstalls it everywhere: what it manages in each universe is removed.
          Unlinking instead keeps those resources as local, editable copies. Starter copies are local already and stay.
        </CardDescription>
      </CardHeader>
      <CardFooter className="flex flex-wrap items-center gap-3">
        <Button variant="outline" size="sm" className="text-destructive" disabled={check.isPending || remove.isPending}
          onClick={() => { remove.reset(); check.mutate(); }}>
          {check.isPending ? "Checking…" : "Delete template"}
        </Button>
        {check.error && <p role="alert" className="basis-full text-sm text-destructive">{check.error.message}</p>}
      </CardFooter>
      <Dialog open={plan !== null} onOpenChange={(open) => { if (!open && !remove.isPending) setPlan(null); }}>
        <DialogContent className="max-h-[min(92dvh,800px)] overflow-y-auto sm:max-w-lg">
          <DialogHeader>
            <DialogTitle>Delete {templateName(template)}?</DialogTitle>
            <DialogDescription>
              {installs
                ? `It is uninstalled from ${installs === 1 ? "1 universe" : `${installs} universes`}, and what it manages there is removed, as listed. Unlink instead to keep everything as local, editable copies.`
                : "No universe has it installed. Nothing else changes."}
            </DialogDescription>
          </DialogHeader>
          {plan && plan.length > 0 && <TemplatePlanView changes={plan} />}
          {remove.error && <p role="alert" className="text-sm text-destructive">{remove.error.message}</p>}
          <DialogFooter>
            <Button variant="outline" disabled={remove.isPending} onClick={() => setPlan(null)}>Cancel</Button>
            {installs > 0 && (
              <Button variant="outline" disabled={remove.isPending} onClick={() => remove.mutate(true)}>
                {remove.isPending && remove.variables ? "Unlinking…" : "Unlink instead (keep copies)"}
              </Button>
            )}
            <Button className="bg-destructive text-white hover:bg-destructive/90" disabled={remove.isPending} onClick={() => remove.mutate(false)}>
              {remove.isPending && !remove.variables ? "Deleting…" : "Delete template"}
            </Button>
          </DialogFooter>
        </DialogContent>
      </Dialog>
    </Card>
  );
}
