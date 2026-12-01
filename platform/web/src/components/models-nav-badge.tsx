import { NavCountBadge } from "@/components/nav-count-badge";
import { useSecretsInventory } from "@/lib/environment-credentials";
import { modelProvidersNeedingKey } from "@/lib/model-provider-key";
import { useActionPermissions } from "@/lib/permissions";

/// How many model providers still need an API key, beside the Models link.
/// Everyone who may read the universe sees that link, so the count shows only
/// to callers who may configure providers, and only they read the provider
/// list for it: under the key the Models and Credentials pages share, once per
/// universe visit, refreshed when a key is set.
export function ModelsNeedKeyBadge({ universeId }: { universeId: string }) {
  const canConfigure = useActionPermissions(universeId).can("configureResource");
  return canConfigure ? <NeedKeyCount universeId={universeId} /> : null;
}

function NeedKeyCount({ universeId }: { universeId: string }) {
  const secrets = useSecretsInventory(universeId);
  const count = modelProvidersNeedingKey(secrets.data).length;
  if (count === 0) return null;
  const label = count === 1 ? "1 model provider needs an API key" : `${count} model providers need an API key`;
  return <NavCountBadge data-models-need-key="" count={count} label={label} />;
}
