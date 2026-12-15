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
/// services, its universes' published apps, and OAuth integrations.
export function OrganizationApplicationsPage() {
  const organizations = useOrganizations();
  const { organizationId = "" } = useParams();
  const [creating, setCreating] = useState(false);
  // Only this state holds a one-time secret; it is dropped when its dialog closes.
  const [secret, setSecret] = useState<AppSecret | null>(null);
  const organization = organizations.data?.organizations.find((candidate) => candidate.id === organizationId);
  if (organizations.isLoading) return <LoadingNote />;
  if (organizations.error) return <ReadError error={organizations.error} loading={false} prefix="Organizations unavailable" />;
  const canManageOAuth = organizationAllows(organization, "manageServiceUsers");
  return (
    <>
      <PageHeader title="Applications" description={organization?.name} />
      {!organization && <p role="alert">This organization is unavailable or you do not have permission to administer it.</p>}
      {organization && (
        <ApplicationsSection key={organizationId} scope={{ kind: "organization", organizationId }} canManageOAuth={canManageOAuth}
          actions={canManageOAuth && (
            <Button size="sm" variant="outline" onClick={() => setCreating(true)}>
              <AddIcon data-icon="inline-start" />
              New OAuth integration
            </Button>
          )}
          emptyHint="Publish an approved service, or add an OAuth integration for an app that calls Lightspeed APIs." />
      )}
      {creating && <NewAppDialog organizationId={organizationId} close={() => setCreating(false)}
        created={(result) => { setCreating(false); setSecret(result); }} />}
      <AppSecretDialog key={secret?.clientSecret} secret={secret} close={() => setSecret(null)} />
    </>
  );
}
