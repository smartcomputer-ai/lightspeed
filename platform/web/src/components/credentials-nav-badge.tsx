import { SidebarMenuBadge } from "@/components/ui/sidebar";
import { credentialNeedsValue } from "@/lib/credential-value";
import { useSecretsInventory } from "@/lib/environment-credentials";

/// How many credentials still need a value, beside the Credentials link.
/// It reads the universe's credential list under the key the Credentials,
/// Models and Environments pages share; the shell stays mounted across pages,
/// so that is one request per universe visit, and setting a value refreshes
/// it. The link shows only to callers who may set values.
export function CredentialsNeedValueBadge({ universeId }: { universeId: string }) {
  const secrets = useSecretsInventory(universeId);
  const count = (secrets.data?.grants ?? []).filter(credentialNeedsValue).length;
  if (count === 0) return null;
  const label = count === 1 ? "1 credential needs a value" : `${count} credentials need a value`;
  return (
    <SidebarMenuBadge
      data-credentials-need-value=""
      title={label}
      className="bg-warning/15 text-(--note-warning-title) peer-hover/menu-button:text-(--note-warning-title) peer-data-active/menu-button:text-(--note-warning-title)"
    >
      <span aria-hidden>{count}</span>
      <span className="sr-only">{label}</span>
    </SidebarMenuBadge>
  );
}
