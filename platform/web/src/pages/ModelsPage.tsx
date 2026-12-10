import { useActionPermissions } from "@/lib/permissions";
import { useEffect, useRef, useState } from "react";
import { useSearchParams } from "react-router-dom";
import { AddIcon } from "@/icons";
import { Button } from "@/components/ui/button";
import { ReadError } from "@/components/read-error";
import { LoadingNote, PageHeader, UniverseNotFound } from "@/components/page";
import { AddModelProviderDialog } from "@/components/models/add-model-provider-dialog";
import { ModelProviderDetailsDialog } from "@/components/models/model-provider-details-dialog";
import { ModelProviderList } from "@/components/models/model-provider-list";
import {
  useInvalidateModelProviders,
  useModelProviders,
  type ConnectedModelProvider,
} from "@/components/models/use-model-providers";
import { MODEL_PROVIDER_CATALOG, type ModelProviderKind } from "@/components/models/catalog";
import { DefaultModelDialog, ModelDefaultsSection, type DefaultSlot } from "@/components/models/model-defaults";
import { useModelDefaults } from "@/lib/model-defaults";
import type { ModelDefaults } from "@/api";
import { useActiveUniverse } from "@/lib/universes";
import { InfoBox } from "@/components/ui/info-box";
import { modelProviderNeedsKey } from "@/lib/model-provider-key";
import { universeStore } from "@/lib/credential-store";

export function ModelsPage() {
  const { universe, handle, isLoading } = useActiveUniverse();
  const permissions = useActionPermissions(universe?.id);
  if (isLoading) return <LoadingNote />;
  if (!universe || !permissions.can("read")) return <UniverseNotFound handle={handle} />;
  return <Models key={universe.id} universeId={universe.id} />;
}

function Models({ universeId }: { universeId: string }) {
  const defaults = useModelDefaults(universeId);
  const [editingDefaults, setEditingDefaults] = useState<{ defaults: ModelDefaults; slot: DefaultSlot } | null>(null);
  const [searchParams, setSearchParams] = useSearchParams();
  const writable = useActionPermissions(universeId).can("configureResource");
  const requestedKind = parseModelProviderKind(searchParams.get("add"));
  const [addOpen, setAddOpen] = useState(requestedKind !== null);
  const [initialKind, setInitialKind] = useState<ModelProviderKind | null>(requestedKind);
  // `?add=<kind>` (from the readiness banner) opens the dialog pre-selected,
  // then drops the parameter so a refresh does not reopen it.
  useEffect(() => {
    if (requestedKind) {
      setInitialKind(requestedKind);
      setAddOpen(true);
      const next = new URLSearchParams(searchParams);
      next.delete("add");
      setSearchParams(next, { replace: true });
    }
  }, [requestedKind]);
  const [selectedId, setSelectedId] = useState<string | null>(null);
  // Whether the details dialog opened on the form for a missing key.
  const [settingKey, setSettingKey] = useState(false);
  const detailsTriggerRef = useRef<HTMLElement | null>(null);
  const { connected, shared, isLoading, hasData, error } = useModelProviders(universeId);
  const invalidate = useInvalidateModelProviders(universeId);
  const store = universeStore(universeId);
  // The universe's own providers, then the ones it uses from shared vaults.
  const listed = [...connected, ...shared];

  // Keep the details dialog on the freshest copy of its provider.
  const current = listed.find((provider) => provider.id === selectedId) ?? null;
  const legacy = connected.some((entry) => !entry.provider.usableForModels);
  const needingKey = connected.filter((entry) => modelProviderNeedsKey(entry.provider));
  const openDetails = (provider: ConnectedModelProvider, trigger: HTMLElement | null, setKey: boolean) => {
    detailsTriggerRef.current = trigger;
    setSettingKey(setKey);
    setSelectedId(provider.id);
  };

  return (
    <>
      <PageHeader
        title="Models"
        description="Provider connections and default models for agents in this universe."
        actions={writable && (
          <Button onClick={() => setAddOpen(true)}>
            <AddIcon data-icon="inline-start" />
            Add provider
          </Button>
        )}
      />
      {needingKey.length > 0 && (
        <NeedsKeyCallout providers={needingKey} writable={writable} onSetKey={(provider, trigger) => openDetails(provider, trigger, true)} />
      )}
      <h2 className="mb-3 text-sm font-semibold">Providers</h2>
      {legacy && (
        <p className="mb-4 rounded-lg border border-destructive/40 bg-destructive/5 px-3 py-2 text-sm text-destructive">
          A legacy credential below has an incorrect internal ID and is not used for model calls.
          Remove it and add the provider again.
        </p>
      )}
      {isLoading && listed.length === 0 && <LoadingNote />}
      {error && <ReadError error={error} loading={!hasData} prefix="Model providers unavailable" />}
      <ModelProviderList providers={listed} showEmpty={hasData && !error} onSelect={(provider, trigger) => openDetails(provider, trigger, false)} />
      {shared.length > 0 && (
        <p className="mt-3 text-sm text-muted-foreground">
          Shared providers are managed by a Platform Admin. Adding your own provider with the same ID replaces the shared one in this universe.
        </p>
      )}
      <ModelDefaultsSection universeId={universeId} writable={writable} onEdit={(defaults, slot) => setEditingDefaults({ defaults, slot })} />
      {writable && (
        <AddModelProviderDialog
          store={store}
          connected={connected}
          open={addOpen}
          initialKind={initialKind}
          onOpenChange={(open) => {
            setAddOpen(open);
            if (!open) setInitialKind(null);
          }}
          onAdded={() => void invalidate()}
          onChooseDefault={defaults.data && !defaults.error ? () => setEditingDefaults({ defaults: defaults.data!, slot: "agentRun" }) : undefined}
        />
      )}
      {writable && editingDefaults && <DefaultModelDialog universeId={universeId} initial={editingDefaults.defaults} slot={editingDefaults.slot} onClose={() => setEditingDefaults(null)} />}
      <ModelProviderDetailsDialog
        store={store}
        provider={current}
        settingKey={settingKey}
        finalFocus={detailsTriggerRef}
        onOpenChange={(open) => {
          if (!open) setSelectedId(null);
        }}
        onChanged={() => void invalidate()}
      />
    </>
  );
}

/// The API-key providers that were declared without their key, above the
/// list so nobody has to look for them. Callers who may configure providers
/// set each key from here.
function NeedsKeyCallout({
  providers,
  writable,
  onSetKey,
}: {
  providers: ConnectedModelProvider[];
  writable: boolean;
  onSetKey: (provider: ConnectedModelProvider, trigger: HTMLButtonElement) => void;
}) {
  const title = providers.length === 1 ? "1 model provider needs an API key" : `${providers.length} model providers need an API key`;
  return (
    <InfoBox tone="warning" title={title} className="mb-4">
      <p>Sessions that use one fail until its key is set.</p>
      <ul className="mt-2 grid gap-2">
        {providers.map((provider) => (
          <li key={provider.id} className="flex flex-wrap items-center gap-x-3 gap-y-1">
            <span className="min-w-0 flex-1 font-medium text-foreground">
              {provider.title}
              {provider.subtitle !== provider.title && (
                <span className="ml-1.5 font-mono font-normal text-muted-foreground">{provider.subtitle}</span>
              )}
            </span>
            {writable && (
              <Button size="xs" aria-label={`Set key for ${provider.title}`} onClick={(event) => onSetKey(provider, event.currentTarget)}>
                Set key
              </Button>
            )}
          </li>
        ))}
      </ul>
    </InfoBox>
  );
}

function parseModelProviderKind(value: string | null): ModelProviderKind | null {
  return MODEL_PROVIDER_CATALOG.find((entry) => entry.kind === value)?.kind ?? null;
}
