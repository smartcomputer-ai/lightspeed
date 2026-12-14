import { useState } from "react";
import { Link } from "react-router-dom";
import { useMutation, useQueryClient } from "@tanstack/react-query";
import type { Environment } from "@/api";
import {
  APPLICATIONS_QUERY_KEY, environmentApplication, unpublishApplication, useApplications, type ApplicationScope,
} from "@/lib/applications";
import { Button } from "@/components/ui/button";
import { ConfirmDangerButton } from "@/components/confirm-danger-button";
import { ReadError } from "@/components/read-error";
import { ApplicationAccessNote, ApplicationAddress } from "./application-details";
import { PublishApplicationDialog } from "./publish-application-dialog";

/// The web app an environment serves, published by hand as an application
/// with an address the Platform assigns. `available` is the template's
/// ingress support. Publishing and unpublishing are Operator work.
export function EnvironmentApplication({ universeId, environment, environmentName, configurable, available, applicationsPath }: {
  universeId: string;
  environment: Environment;
  environmentName: string;
  configurable: boolean;
  available: boolean;
  /// The universe's Applications page, for sign-in and other settings.
  applicationsPath?: string;
}) {
  const scope: ApplicationScope = { kind: "universe", universeId };
  const provisioned = environment.source.type === "provisioned";
  const list = useApplications(scope, provisioned);
  const client = useQueryClient();
  const [publishing, setPublishing] = useState(false);
  const application = environmentApplication(list.data, environment.environmentId);
  const unpublish = useMutation({
    mutationFn: () => unpublishApplication(scope, application!.id),
    onSuccess: () => client.invalidateQueries({ queryKey: APPLICATIONS_QUERY_KEY }),
  });
  if (!provisioned || (!application && !available)) return null;
  const canPublish = configurable && available && environment.state === "open" && list.data?.canPublish === true;
  return (
    <div className="border-t pt-6">
      <div className="flex flex-wrap items-start justify-between gap-3">
        <div className="grid min-w-0 gap-1">
          <h3 className="text-sm font-medium">Application</h3>
          {list.error && <ReadError error={list.error} loading={!list.data} prefix="Applications unavailable" />}
          {application ? (
            <>
              <p className="text-sm">{application.name}</p>
              <ApplicationAddress application={application} />
              <ApplicationAccessNote application={application} />
            </>
          ) : list.data && (
            <p className="text-xs text-muted-foreground">Not published. Publish it to give the web app it serves an address.</p>
          )}
        </div>
        <div className="flex flex-wrap items-center gap-2">
          {application && applicationsPath && (
            <Button nativeButton={false} variant="outline" size="sm" render={<Link to={applicationsPath} />}>Applications</Button>
          )}
          {application?.endpoint && application.canManage && (
            <ConfirmDangerButton label="Unpublish" title={`Unpublish ${application.name}?`} pending={unpublish.isPending}
              description={application.clientId
                ? "Its address stops working. People can still sign in to it with Lightspeed."
                : "Its address stops working and the application is removed. Publishing again gives it a new address."}
              onConfirm={() => unpublish.mutate()} />
          )}
          {!application && canPublish && (
            <Button size="sm" onClick={() => setPublishing(true)}>Publish application…</Button>
          )}
        </div>
      </div>
      {unpublish.error && <p role="alert" className="mt-2 text-xs text-destructive">{unpublish.error.message}</p>}
      {publishing && list.data && (
        <PublishApplicationDialog scope={scope} list={list.data}
          environment={{ environmentId: environment.environmentId, name: environmentName }}
          close={() => setPublishing(false)} />
      )}
    </div>
  );
}
