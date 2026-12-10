import type { RefObject } from "react";
import { ResourceDetail, ResourceDetailsDialog, ResourceDetailsGrid } from "@/components/resource-details-dialog";
import { ResourceStatus } from "@/components/resource-table";
import { resourceTimestamp } from "@/lib/resource-status";
import { modelProviderDefinition } from "./catalog";
import { EndpointSummary, ModelApiKeyDetails, OpenAiCompatibleDetails, ProviderModelList } from "./model-api-key";
import { providerEndpoint, type ConnectedModelProvider } from "./use-model-providers";
import type { CredentialStore } from "@/lib/credential-store";
import { SharedVaultNote } from "@/components/shared-vault-note";

/// Details/configuration for one connected model provider; content is
/// dispatched on the provider kind. `settingKey` opens on the form that sets
/// the key of a provider declared without one.
export function ModelProviderDetailsDialog({
  store,
  provider,
  settingKey = false,
  onOpenChange,
  onChanged,
  finalFocus,
}: {
  /// Where the provider is managed. A provider a universe only uses from a
  /// shared vault (`provider.shared`) is shown without actions.
  store: CredentialStore;
  provider: ConnectedModelProvider | null;
  settingKey?: boolean;
  onOpenChange: (open: boolean) => void;
  onChanged: () => void;
  finalFocus?: RefObject<HTMLElement | null>;
}) {
  const definition = provider ? modelProviderDefinition(provider.kind) : null;
  return (
    <ResourceDetailsDialog open={provider !== null} onOpenChange={onOpenChange}
      title={provider?.title ?? "Model provider"} description="Connection settings and available models."
      icon={definition && <definition.Logo size={18} />} finalFocus={finalFocus}>
      {provider && (
        <>
          {/* What the reader needs before the facts: it cannot be changed here. */}
          {provider.shared && store.kind === "universe" && (
            <SharedVaultNote vault={provider.shared.vaultName}>
              To use your own, add a provider with the ID <span className="font-mono">{provider.provider.providerId}</span> to this universe.
            </SharedVaultNote>
          )}
          <ResourceDetailsGrid>
            <ResourceDetail label="Provider ID" mono>{provider.provider.providerId}</ResourceDetail>
            <ResourceDetail label="Status"><ResourceStatus status={provider.status} /></ResourceDetail>
            <ResourceDetail label="Connection">{provider.connection}</ResourceDetail>
            {store.kind === "vault" && provider.provider.config.type === "modelApiKey" && (
              <ResourceDetail label="Environments">{provider.provider.bindable ? "May be given this key" : "May not be given this key"}</ResourceDetail>
            )}
            {provider.provider.config.type === "modelOAuth" && (
              <ResourceDetail label="OAuth credential" mono>{provider.provider.config.credentialId}</ResourceDetail>
            )}
            <ResourceDetail label="Created">{resourceTimestamp(provider.createdAtMs)}</ResourceDetail>
            <ResourceDetail label="Updated">{resourceTimestamp(provider.updatedAtMs)}</ResourceDetail>
          </ResourceDetailsGrid>
          {provider.shared && store.kind === "universe"
            ? <SharedModelProviderDetails universeId={store.universeId} provider={provider} />
            : <ModelProviderDetails key={`${provider.id}:${settingKey}`} store={store} provider={provider}
              settingKey={settingKey} onChanged={onChanged} onClose={() => onOpenChange(false)} />}
        </>
      )}
    </ResourceDetailsDialog>
  );
}

/// A provider the universe uses from a shared vault: its endpoint and
/// models. Nothing here changes it; the note above the details says how to
/// use one's own instead.
function SharedModelProviderDetails({ universeId, provider }: { universeId: string; provider: ConnectedModelProvider }) {
  const endpoint = providerEndpoint(provider.provider);
  return (
    <div className="grid gap-4">
      {endpoint && <EndpointSummary store={{ kind: "vault", vaultId: provider.shared!.vaultId }} endpoint={endpoint} />}
      <ProviderModelList universeId={universeId} providerId={provider.provider.providerId} />
    </div>
  );
}

function ModelProviderDetails({
  store,
  provider,
  settingKey,
  onChanged,
  onClose,
}: {
  store: CredentialStore;
  provider: ConnectedModelProvider;
  settingKey: boolean;
  onChanged: () => void;
  onClose: () => void;
}) {
  const removed = () => {
    onChanged();
    onClose();
  };
  switch (provider.kind) {
    case "openAiApiKey":
    case "anthropicApiKey":
      return (
        <ModelApiKeyDetails
          store={store}
          provider={provider.provider}
          settingKey={settingKey}
          onChanged={onChanged}
          onRemoved={removed}
        />
      );
    case "openAiCompatible":
      return (
        <OpenAiCompatibleDetails
          store={store}
          provider={provider.provider}
          settingKey={settingKey}
          onChanged={onChanged}
          onRemoved={removed}
        />
      );
  }
}
