import { Link } from "react-router-dom";
import { useActionPermissions } from "@/lib/permissions";
import { useActiveUniverse } from "@/lib/universes";
import { LoadingNote, PageHeader, UniverseNotFound } from "@/components/page";
import { ApplicationsSection, OrganizationWideApplications } from "@/components/applications/applications-section";

/// The universe's applications: environments and approved services published
/// at their own address. OAuth integrations are managed only on the
/// organization's Applications page.
export function UniverseApplicationsPage() {
  const { universe, handle, isLoading } = useActiveUniverse();
  const permissions = useActionPermissions(universe?.id);
  if (isLoading) return <LoadingNote />;
  if (!universe || !permissions.can("read")) return <UniverseNotFound handle={handle} />;
  return (
    <>
      <PageHeader title="Applications" description="Web apps in this universe, each at its own address." />
      <ApplicationsSection key={universe.id} scope={{ kind: "universe", universeId: universe.id }}
        emptyHint={<>
          Publish the web app an environment serves from its details on{" "}
          <Link className="underline" to={`/u/${encodeURIComponent(universe.handle)}/environments`}>Environments</Link>.
        </>} />
      {universe.organizationId && <OrganizationWideApplications organizationId={universe.organizationId} />}
    </>
  );
}
