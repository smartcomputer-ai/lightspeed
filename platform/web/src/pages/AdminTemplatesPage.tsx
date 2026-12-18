import { useState } from "react";
import { TemplateIcon } from "@/icons";
import { Badge } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import { InlineCode } from "@/components/ui/code-block";
import { TableCell } from "@/components/ui/table";
import { EmptyState, LoadingNote, PageHeader } from "@/components/page";
import { ReadError } from "@/components/read-error";
import { ResourceIdentityCell, ResourceLinkRow, ResourceTable } from "@/components/resource-table";
import { TemplateIllustration } from "@/components/templates/template-parts";
import { adminTemplatePath, templateName, templateRulesSummary, useTemplates } from "@/lib/templates";

/// Every template on the deployment, for Platform Admins, with where it
/// applies and how its links stand. Templates are written as documents with
/// the CLI; a row opens the template's own page.
export function AdminTemplatesPage() {
  const templates = useTemplates();
  const [tag, setTag] = useState<string | null>(null);
  const all = (templates.data ?? []).slice().sort((left, right) => templateName(left).localeCompare(templateName(right)));
  const tags = [...new Set(all.flatMap((template) => template.tags))].sort((left, right) => left.localeCompare(right));
  const rows = tag ? all.filter((template) => template.tags.includes(tag)) : all;
  return (
    <>
      <PageHeader
        title="Templates"
        description="MCP servers, profiles, model defaults and credentials declared once and applied to many universes. A template's rules say where it applies: required in the universes they reach, or offered there for each universe's Owners to install."
      />
      {templates.isLoading && <LoadingNote />}
      {templates.error && <ReadError error={templates.error} loading={!templates.data} prefix="Templates unavailable" />}
      {templates.data && all.length === 0 && (
        <EmptyState icon={TemplateIcon} title="No templates yet">
          Write templates as documents and apply them with <InlineCode>lightspeed config apply</InlineCode>.
        </EmptyState>
      )}
      {tags.length > 0 && (
        <div role="group" aria-label="Filter by tag" className="mb-3 flex flex-wrap items-center gap-2">
          <span className="text-sm text-muted-foreground">Tags:</span>
          <Button size="xs" variant={tag === null ? "secondary" : "ghost"} aria-pressed={tag === null} onClick={() => setTag(null)}>All</Button>
          {tags.map((entry) => (
            <Button key={entry} size="xs" variant={tag === entry ? "secondary" : "ghost"} aria-pressed={tag === entry}
              onClick={() => setTag(tag === entry ? null : entry)}>
              {entry}
            </Button>
          ))}
        </div>
      )}
      {rows.length > 0 && (
        <ResourceTable label="Templates" columns={["Template", "Tags", "Applies to", "Universes"]}>
          {rows.map((template) => (
            <ResourceLinkRow key={template.id} name={templateName(template)} to={adminTemplatePath(template.handle)}>
              <ResourceIdentityCell name={templateName(template)} subtitle={template.handle} mono
                icon={<TemplateIllustration metadata={template.metadata} className="size-8" />}
                compactDescription={`${template.entryCount === 1 ? "1 entry" : `${template.entryCount} entries`}`} />
              <TableCell className="hidden sm:table-cell">
                <span className="flex flex-wrap gap-1">
                  {template.tags.map((entry) => <Badge key={entry} variant="outline" className="font-normal">{entry}</Badge>)}
                </span>
              </TableCell>
              <TableCell className="hidden whitespace-normal text-muted-foreground sm:table-cell">{templateRulesSummary(template.rules)}</TableCell>
              <TableCell>
                <span className="flex flex-wrap items-center gap-1.5">
                  <span className="tabular-nums text-muted-foreground">{template.linkCount}</span>
                  {template.pendingCount > 0 && <Badge variant="outline" className="font-normal">{template.pendingCount} pending</Badge>}
                  {template.incompleteCount > 0 && (
                    <Badge variant="outline" className="border-amber-600/35 font-normal text-amber-700 dark:text-amber-400">{template.incompleteCount} incomplete</Badge>
                  )}
                </span>
              </TableCell>
            </ResourceLinkRow>
          ))}
        </ResourceTable>
      )}
    </>
  );
}
