import type { MouseEvent } from "react";
import { Link } from "react-router-dom";
import type { TemplateOwnedResource } from "@lightspeed-ai/platform-shared";
import { TemplateIcon } from "@/icons";
import { Badge } from "@/components/ui/badge";
import { InfoBox } from "@/components/ui/info-box";
import { useActionPermissions, useDeploymentPermissions } from "@/lib/permissions";
import { adminTemplatePath, ownerName, ownerSource, templateName, UNIVERSE_DOCUMENT_NAME } from "@/lib/templates";
import { useActiveUniverse } from "@/lib/universes";
import { cn } from "@/lib/utils";

/// Where a managed resource's template is shown: its admin page to those
/// who manage templates, otherwise the universe's templates settings to
/// those who administer the universe, the only members that page admits.
/// Undefined for anyone else and outside a universe: the template is then
/// named without a link. The universe document has no page here: it lives
/// in the universe's configuration, outside the web app.
export function useTemplatePagePath(owner: Pick<TemplateOwnedResource, "owner" | "templateHandle"> | undefined): string | undefined {
  const managesTemplates = useDeploymentPermissions().can("manageTemplates");
  const { universe, handle } = useActiveUniverse();
  const administers = useActionPermissions(universe?.id).can("administer");
  if (!owner || owner.owner === "document") return undefined;
  if (managesTemplates) return adminTemplatePath(owner.templateHandle);
  return handle && administers ? `/u/${encodeURIComponent(handle)}/settings/templates` : undefined;
}

/// A link inside a clickable row opens the template, not the row.
const stopRowClick = (event: MouseEvent) => event.stopPropagation();

/// Marks a resource an installed template manages, linked to the template,
/// or one the universe document manages, without a link. An open workspace
/// is marked as created by its owner: its files are the universe's, and
/// only the workspace itself is kept. Nothing for one neither manages.
export function TemplateOwnerBadge({ owner, className }: { owner: TemplateOwnedResource | undefined; className?: string }) {
  const path = useTemplatePagePath(owner);
  if (!owner) return null;
  const document = owner.owner === "document";
  const created = owner.kind === "workspace" && (owner.contents ?? "open") === "open";
  const verb = created ? "Created" : "Managed";
  const title = created
    ? `${verb} by ${ownerName(owner)}. Its files are the universe's; it is not renamed or deleted while ${document ? "the document declares it" : "the template is installed"}.`
    : document ? `Managed by ${UNIVERSE_DOCUMENT_NAME}. Change it in the document.` : `Managed by the template ${owner.templateHandle}; change it in the template`;
  return (
    <Badge variant="outline" className={cn("max-w-full font-normal text-muted-foreground", className)}
      title={title}
      render={path ? <Link to={path} onClick={stopRowClick} /> : undefined}>
      <TemplateIcon aria-hidden="true" />
      {/* A long template name is cut short; the title says it in full. */}
      <span className="min-w-0 truncate">{verb} by {ownerName(owner)}</span>
    </Badge>
  );
}

/// Said where a managed resource would be edited: it is read-only here and
/// changed in the template, or in the universe document. `value` notes that
/// a credential's value is still set in the universe.
export function TemplateOwnedNote({ owner, value = false, className }: { owner: TemplateOwnedResource | undefined; value?: boolean; className?: string }) {
  const path = useTemplatePagePath(owner);
  if (!owner) return null;
  const source = ownerSource(owner);
  const name = templateName(owner);
  return (
    <InfoBox className={className}
      title={owner.owner === "document"
        ? `Managed by ${UNIVERSE_DOCUMENT_NAME}.`
        : <>Managed by template {path ? <Link to={path} className="underline underline-offset-2">{name}</Link> : name}</>}>
      {value
        ? `Its settings are changed in ${source}. Its value is set here.`
        : `Change it in ${source}.`}
    </InfoBox>
  );
}
