import { useState } from "react";
import { useParams } from "react-router-dom";
import { organizationAllows } from "@/lib/permissions";
import { useOrganizations } from "@/lib/platform-api";
import { AddIcon } from "@/icons";
import { Button } from "@/components/ui/button";
import { LoadingNote, PageHeader } from "@/components/page";
import { ReadError } from "@/components/read-error";
import { ApplicationsSection } from "@/components/applications/applications-section";
import { AppSecretDialog, NewAppDialog, type AppSecret } from "@/components/admin/organization-apps";

/// Every application of the organization in one list: organization-wide
/// services, its universes' published apps, and apps people only sign in to.
export function OrganizationApplicationsPage() {
  const organizations = useOrganizations();
  const { organizationId = "" } = useParams();
  const [creating, setCreating] = useState(false);
  // Only this state holds a one-time secret; it is dropped when its dialog closes.
  const [secret, setSecret] = useState<AppSecret | null>(null);
  const organization = organizations.data?.organizations.find((candidate) => candidate.id === organizationId);
  if (organizations.isLoading) return <LoadingNote />;
  if (organizations.error) return <ReadError error={organizations.error} loading={false} prefix="Organizations unavailable" />;
  const canManageSignIn = organizationAllows(organization, "manageServiceUsers");
  return (
    <>
      <PageHeader title="Applications" description={organization?.name} />
      {!organization && <p role="alert">This organization is unavailable or you do not have permission to administer it.</p>}
      {organization && (
        <ApplicationsSection key={organizationId} scope={{ kind: "organization", organizationId }} canManageSignIn={canManageSignIn}
          actions={canManageSignIn && (
            <Button size="sm" variant="outline" onClick={() => setCreating(true)}>
              <AddIcon data-icon="inline-start" />
              New sign-in app
            </Button>
          )}
          emptyHint="Publish an approved service, or register an app people sign in to with their Lightspeed account." />
      )}
      {creating && <NewAppDialog organizationId={organizationId} close={() => setCreating(false)}
        created={(result) => { setCreating(false); setSecret(result); }} />}
      <AppSecretDialog key={secret?.clientSecret} secret={secret} close={() => setSecret(null)} />
    </>
  );
}
