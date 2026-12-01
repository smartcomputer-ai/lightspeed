import { EmptyState } from "@/components/page";
import { ModelIcon } from "@/icons";
import { TableCell } from "@/components/ui/table";
import { ResourceIdentityCell, ResourceRow, ResourceStatus, ResourceTable, ResourceValue } from "@/components/resource-table";
import { modelProviderDefinition } from "./catalog";
import type { ConnectedModelProvider } from "./use-model-providers";

export function ModelProviderList({ providers, onSelect, showEmpty = true }: {
  providers: ConnectedModelProvider[];
  onSelect: (provider: ConnectedModelProvider, trigger: HTMLButtonElement | null) => void;
  showEmpty?: boolean;
}) {
  if (providers.length === 0) {
    return showEmpty ? (
      <EmptyState icon={ModelIcon} title="No model providers yet">
        Provider API keys and compatible endpoints that sessions call models through.
      </EmptyState>
    ) : null;
  }
  return (
    <ResourceTable label="Model providers" columns={["Provider", "Connection", "Status"]}>
      {providers.map((provider) => {
        const { Logo } = modelProviderDefinition(provider.kind);
        return (
          <ResourceRow key={provider.id} name={provider.title} onOpen={(trigger) => onSelect(provider, trigger)}>
            <ResourceIdentityCell name={provider.title} subtitle={provider.subtitle} mono icon={<Logo size={20} />} compactDescription={[provider.connection, provider.subtitle.trim().toLocaleLowerCase() !== provider.title.trim().toLocaleLowerCase() ? provider.subtitle : null].filter(Boolean).join(" · ")} />
            <TableCell className="hidden max-w-56 sm:table-cell"><ResourceValue>{provider.connection}</ResourceValue></TableCell>
            <TableCell><ResourceStatus status={provider.status} /></TableCell>
          </ResourceRow>
        );
      })}
    </ResourceTable>
  );
}
