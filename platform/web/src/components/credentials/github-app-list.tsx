import { GitHubLogo } from "@/icons";
import type { GitHubIntegration } from "@/api";
import { Badge } from "@/components/ui/badge";
import { SectionHeader } from "@/components/page";
import { Table, TableBody, TableCard, TableCell, TableHead, TableHeader, TableRow } from "@/components/ui/table";

/// The GitHub Apps of a vault, read-only: Apps are registered and their
/// installations connected with the CLI (`lightspeed credentials github`).
/// Renders nothing while the vault has none.
export function GitHubAppList({ integration, className }: { integration: GitHubIntegration | undefined; className?: string }) {
  const apps = integration?.apps ?? [];
  if (apps.length === 0) return null;
  const connected = (providerId: string) =>
    (integration?.credentials ?? []).filter((credential) => credential.providerId === providerId && credential.status === "active").length;
  return (
    <section className={className}>
      <SectionHeader
        title="GitHub Apps"
        description="Registered with the CLI (lightspeed credentials github). Each connected installation is listed as a credential."
      />
      <TableCard>
        <Table aria-label="GitHub Apps">
          <TableHeader>
            <TableRow>
              <TableHead>App</TableHead>
              <TableHead>Status</TableHead>
            </TableRow>
          </TableHeader>
          <TableBody>
            {apps.map((app) => {
              const count = connected(app.providerId);
              return (
                <TableRow key={app.providerId}>
                  <TableCell>
                    <div className="flex items-center gap-3">
                      <GitHubLogo className="shrink-0" />
                      <div className="grid gap-0.5">
                        <span className="font-medium">{app.displayName ?? `GitHub App ${app.config.appId}`}</span>
                        <span className="text-xs text-muted-foreground">
                          App ID {app.config.appId} · {count} installation{count === 1 ? "" : "s"} connected
                        </span>
                      </div>
                    </div>
                  </TableCell>
                  <TableCell>
                    {app.status === "active" && app.hasSecret ? (
                      <Badge variant="secondary">active</Badge>
                    ) : (
                      <Badge variant="outline" className="border-destructive/50 text-destructive">needs private key</Badge>
                    )}
                  </TableCell>
                </TableRow>
              );
            })}
          </TableBody>
        </Table>
      </TableCard>
    </section>
  );
}
