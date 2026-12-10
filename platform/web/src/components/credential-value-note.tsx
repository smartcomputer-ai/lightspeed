import { Link } from "react-router-dom";
import type { CredentialOption } from "@/api";
import { InfoBox } from "@/components/ui/info-box";
import { credentialName } from "@/lib/credential-value";
import { useActionPermissions } from "@/lib/permissions";
import { useActiveUniverse } from "@/lib/universes";
import { cn } from "@/lib/utils";

/// One line per referenced credential that has no value yet, on the detail
/// of what uses it. Callers who may set values get a link to Credentials;
/// everyone else sees why the thing will fail.
export function MissingCredentialValueNotes({
  universeId,
  credentials,
  className,
}: {
  universeId: string;
  /// Already narrowed to the credentials that need a value.
  credentials: readonly CredentialOption[];
  className?: string;
}) {
  const { handle } = useActiveUniverse();
  const canSet = useActionPermissions(universeId).can("configureResource");
  if (credentials.length === 0) return null;
  return (
    <div className={cn("grid gap-2", className)}>
      {credentials.map((credential) => (
        <InfoBox key={credential.credentialId} tone="warning">
          Credential {credentialName(credential)} has no value yet.
          {canSet && handle && (
            <>
              {" "}
              <Link to={`/u/${handle}/credentials`} className="underline underline-offset-2">
                Set it under Credentials
              </Link>
            </>
          )}
        </InfoBox>
      ))}
    </div>
  );
}
