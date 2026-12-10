import { Link } from "react-router-dom";
import { LoadingNote, PageHeader, UniverseNotFound } from "@/components/page";
import { SharedVaults } from "@/components/settings/shared-vaults";
import { UniverseTemplates } from "@/components/settings/universe-templates";
import { adminVaultsPath } from "@/lib/admin-vaults";
import { useActionPermissions, useDeploymentPermissions } from "@/lib/permissions";
import { adminTemplatesPath } from "@/lib/templates";
import { useActiveUniverse } from "@/lib/universes";

/// A universe's templates and shared vaults: what Platform Admins require
/// for it or offer to it, and what its Owners installed, added and chose.
export function UniverseTemplatesPage() {
  const { universe, handle, isLoading } = useActiveUniverse();
  const permissions = useActionPermissions(universe?.id);
  const deployment = useDeploymentPermissions();

  if (isLoading) {
    return <LoadingNote />;
  }
  if (!universe || !permissions.can("administer")) {
    return <UniverseNotFound handle={handle} />;
  }
  const managesTemplates = deployment.can("manageTemplates");
  const managesVaults = deployment.can("manageVaults");
  return (
    <>
      <PageHeader
        title="Templates"
        description={`Ready-made setups of MCP servers, profiles, model defaults, credentials and workspaces. An installed template stays managed: read-only in ${universe.name} and kept up to date. A starter copy is added once and is then ${universe.name}'s own.`}
      />
      <div className="grid gap-8">
        <UniverseTemplates key={universe.id} universe={universe} />
        <SharedVaults key={`vaults/${universe.id}`} universe={universe} />
        {(managesTemplates || managesVaults) && (
          <p className="text-sm text-muted-foreground">
            {managesTemplates && <>Manage templates under <Link to={adminTemplatesPath} className="underline underline-offset-2">Admin → Platform → Templates</Link>. </>}
            {managesVaults && <>Manage vaults under <Link to={adminVaultsPath} className="underline underline-offset-2">Admin → Vaults</Link>.</>}
          </p>
        )}
      </div>
    </>
  );
}
