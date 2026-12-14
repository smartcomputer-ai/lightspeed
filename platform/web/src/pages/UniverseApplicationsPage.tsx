import { Link } from "react-router-dom";
import { organizationAllows, useActionPermissions } from "@/lib/permissions";
import { useActiveUniverse } from "@/lib/universes";
import { LoadingNote, PageHeader, UniverseNotFound } from "@/components/page";
import { ApplicationsSection, OrganizationWideApplications } from "@/components/applications/applications-section";

/// The universe's applications: environments and approved services published
/// at their own address. Organization administrators also manage sign-in.
export function UniverseApplicationsPage() {
  const { universe, handle, isLoading } = useActiveUniverse();
  const permissions = useActionPermissions(universe?.id);
  if (isLoading) return <LoadingNote />;
  if (!universe || !permissions.can("read")) return <UniverseNotFound handle={handle} />;
  const canManageSignIn = organizationAllows({ actions: universe.organizationActions }, "manageServiceUsers");
  return (
    <>
      <PageHeader title="Applications" description="Web apps in this universe, each at its own address." />
      <ApplicationsSection key={universe.id} scope={{ kind: "universe", universeId: universe.id }} canManageSignIn={canManageSignIn}
        emptyHint={<>
          Publish the web app an environment serves from its details on{" "}
          <Link className="underline" to={`/u/${encodeURIComponent(universe.handle)}/environments`}>Environments</Link>.
        </>} />
      {universe.organizationId && <OrganizationWideApplications organizationId={universe.organizationId} />}
    </>
  );
}
