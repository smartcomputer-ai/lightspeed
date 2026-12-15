import { useQuery } from "@tanstack/react-query";
import { AddIcon, LockedIcon } from "@/icons";
import { LoadingNote } from "@/components/page";
import { ReadError } from "@/components/read-error";
import { Button } from "@/components/ui/button";
import { ProviderSync, providerSyncInterval, useProviderChange } from "@/components/settings/provider-distribution";
import { platformApi } from "@/lib/platform-api";

const SOURCE = {
  deployment: "All universes",
  organization: "This organization",
  personalOrganizations: "Personal organizations",
};

export function UniverseEnvironmentProviders({ universe }: { universe: string }) {
  const entries = useQuery({
    queryKey: ["universe-environment-providers", universe],
    queryFn: () => platformApi("platform/universes/environment-providers/read", { universe }),
    refetchInterval: ({ state }) => providerSyncInterval(state.data ? [state.data.sync] : []),
  });
  const save = useProviderChange((providerIds: string[], dryRun) =>
    platformApi("platform/universes/environment-providers/put", { universe, providerIds, dryRun }));
  const providers = entries.data?.providers ?? [];
  const chosen = providers.filter((p) => p.mode === "offered" && p.chosen).map((p) => p.providerId);
  return (
    <section id="environment-providers" aria-labelledby="environment-providers-heading" className="grid scroll-mt-6 gap-3">
      <div>
        <h2 id="environment-providers-heading" className="text-base font-semibold">Environment providers</h2>
        <p className="mt-1 text-sm text-muted-foreground">
          Attach an offered provider to create environments from its templates. Required providers attach automatically.
        </p>
      </div>
      {entries.isLoading && <LoadingNote />}
      {entries.error && <ReadError error={entries.error} loading={!entries.data} />}
      {entries.data && <ProviderSync sync={entries.data.sync} />}
      {entries.data && providers.length === 0 && (
        <p className="text-sm text-muted-foreground">No environment providers are available to this universe.</p>
      )}
      {providers.length > 0 && (
        <ul className="divide-y rounded-xl border" aria-label="Environment providers">
          {providers.map((entry) => {
            const name = entry.displayName ?? entry.providerId;
            const required = entry.mode === "required";
            return (
              <li key={entry.providerId} className="flex flex-wrap items-center gap-3 px-4 py-3 text-sm">
                <div className="grid min-w-0 flex-1 gap-1">
                  <span className="truncate font-medium">{name}</span>
                  {entry.displayName && <span className="truncate font-mono text-xs text-muted-foreground">{entry.providerId}</span>}
                  <span className="inline-flex items-center gap-1 text-muted-foreground">
                    {required && <LockedIcon aria-hidden="true" className="size-3.5 shrink-0" />}
                    {required ? "Required" : "Offered"} · {SOURCE[entry.scope]}
                    {entry.chosen && " · Chosen by a universe owner"}
                  </span>
                </div>
                {!required && (
                  <Button size="sm" variant="outline" aria-label={`${entry.attached ? "Detach" : "Attach"} ${name}`}
                    disabled={save.pending || entries.isError}
                    onClick={() => save.submit(entry.attached ? chosen.filter((id) => id !== entry.providerId) : [...chosen, entry.providerId])}>
                    {!entry.attached && <AddIcon data-icon="inline-start" />}
                    {entry.attached ? "Detach" : "Attach"}
                  </Button>
                )}
              </li>
            );
          })}
        </ul>
      )}
      {save.feedback}
    </section>
  );
}
