import { Link } from "react-router-dom";
import { LoadingNote, PageHeader, UniverseNotFound } from "@/components/page";
import { SharedVaults } from "@/components/settings/shared-vaults";
import { UniverseEnvironmentProviders } from "@/components/settings/universe-environment-providers";
import { UniverseTemplates } from "@/components/settings/universe-templates";
import { adminVaultsPath } from "@/lib/admin-vaults";
import { useActionPermissions, useDeploymentPermissions } from "@/lib/permissions";
import { adminTemplatesPath } from "@/lib/templates";
import { useActiveUniverse } from "@/lib/universes";

export function UniverseLibraryPage() {
  const { universe, handle, isLoading } = useActiveUniverse();
  const permissions = useActionPermissions(universe?.id);
  const deployment = useDeploymentPermissions();

  if (isLoading) return <LoadingNote />;
  if (!universe || !permissions.can("administer")) return <UniverseNotFound handle={handle} />;

  const managesTemplates = deployment.can("manageTemplates");
  const managesVaults = deployment.can("manageVaults");
  const managesProviders = deployment.can("configureDeployment");
  return (
    <>
      <PageHeader
        title="Library"
        description={
          <>
            Choose which <a href="#templates" className="underline underline-offset-2">templates</a>,{" "}
            <a href="#shared-vaults" className="underline underline-offset-2">shared vaults</a> and{" "}
            <a href="#environment-providers" className="underline underline-offset-2">environment providers</a> {universe.name} uses.
          </>
        }
      />
      <div key={universe.id} className="grid gap-8">
        <section id="templates" aria-labelledby="templates-heading" className="grid scroll-mt-6 gap-5">
          <div>
            <h2 id="templates-heading" className="text-base font-semibold">Templates</h2>
            <p className="mt-1 text-sm text-muted-foreground">
              Installed templates stay up to date automatically. You can customize a starter copy without affecting other universes.
            </p>
          </div>
          <UniverseTemplates universe={universe} />
        </section>
        <SharedVaults universe={universe} />
        <UniverseEnvironmentProviders universe={universe.id} />
        {(managesTemplates || managesVaults || managesProviders) && (
          <div className="flex flex-wrap gap-x-4 gap-y-2 text-sm text-muted-foreground">
            <span>Manage in Admin</span>
            {managesTemplates && <Link to={adminTemplatesPath} className="underline underline-offset-2">Templates</Link>}
            {managesVaults && <Link to={adminVaultsPath} className="underline underline-offset-2">Vaults</Link>}
            {managesProviders && <Link to="/admin/platform/environment-providers" className="underline underline-offset-2">Environment providers</Link>}
          </div>
        )}
      </div>
    </>
  );
}
