import { useState } from "react";
import type { DistributionScope, DistributionMode } from "@lightspeed-ai/platform-shared";
import { Field, FieldLabel } from "@/components/ui/field";
import { Select, SelectContent, SelectItem, SelectTrigger, SelectValue } from "@/components/ui/select";
import { useOrganizations } from "@/lib/platform-api";

type Target = { scope: DistributionScope; organizationId: string | null; organizationHandle: string | null };

const SCOPES: { value: DistributionScope; label: string }[] = [
  { value: "deployment", label: "All universes" },
  { value: "organization", label: "One organization" },
  { value: "personalOrganizations", label: "Personal organizations" },
];
const MODES: { value: DistributionMode; label: string }[] = [
  { value: "required", label: "Required" },
  { value: "offered", label: "Offered" },
];
const sameTarget = (rule: Target, scope: DistributionScope, organizationId: string) =>
  rule.scope === scope && (scope !== "organization" || rule.organizationId === organizationId);

export function useDistributionFields(initialMode: DistributionMode) {
  const organizations = useOrganizations();
  const [scope, setScope] = useState<DistributionScope>("deployment");
  const [organizationId, setOrganizationId] = useState("");
  const [mode, setMode] = useState<DistributionMode>(initialMode);
  const organizationOptions = (organizations.data?.organizations ?? []).slice()
    .sort((left, right) => Number(left.personal) - Number(right.personal) || left.name.localeCompare(right.name));
  const organizationName = (rule: Target) => {
    const organization = organizationOptions.find((entry) => entry.id === rule.organizationId);
    if (!organization) return rule.organizationHandle ?? rule.organizationId ?? "an organization";
    return organization.personal ? `${organization.name} (personal)` : organization.name;
  };
  const target = (rule: Target) => rule.scope === "organization"
    ? organizationName(rule)
    : SCOPES.find((entry) => entry.value === rule.scope)!.label;
  const fields = (
    <>
      <Field className="w-48">
        <FieldLabel>Applies to</FieldLabel>
        <Select value={scope} onValueChange={(value) => setScope(value as DistributionScope)}>
          <SelectTrigger aria-label="Applies to"><SelectValue /></SelectTrigger>
          <SelectContent>
            {SCOPES.map((entry) => <SelectItem key={entry.value} value={entry.value}>{entry.label}</SelectItem>)}
          </SelectContent>
        </Select>
      </Field>
      {scope === "organization" && (
        <Field className="min-w-48 flex-1">
          <FieldLabel>Organization</FieldLabel>
          <Select value={organizationId || "none"} onValueChange={(value) => setOrganizationId(value === "none" || !value ? "" : value as string)}>
            <SelectTrigger aria-label="Organization"><SelectValue /></SelectTrigger>
            <SelectContent>
              <SelectItem value="none">Choose an organization</SelectItem>
              {organizationOptions.map((organization) => (
                <SelectItem key={organization.id} value={organization.id}>
                  {organization.personal ? `${organization.name} (personal)` : organization.name}
                </SelectItem>
              ))}
            </SelectContent>
          </Select>
        </Field>
      )}
      <Field className="w-36">
        <FieldLabel>Mode</FieldLabel>
        <Select value={mode} onValueChange={(value) => setMode(value as DistributionMode)}>
          <SelectTrigger aria-label="Mode"><SelectValue /></SelectTrigger>
          <SelectContent>
            {MODES.map((entry) => <SelectItem key={entry.value} value={entry.value}>{entry.label}</SelectItem>)}
          </SelectContent>
        </Select>
      </Field>
    </>
  );
  return { scope, organizationId, setOrganizationId, mode, target, fields, organizations, matches: (rule: Target) => sameTarget(rule, scope, organizationId) };
}
