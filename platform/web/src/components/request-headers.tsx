import type { ReactNode } from "react";
import { useQuery } from "@tanstack/react-query";
import { AddIcon, DeleteIcon } from "@/icons";
import { api, type CredentialOption } from "@/api";
import { Button } from "@/components/ui/button";
import { FieldDescription } from "@/components/ui/field";
import { Input } from "@/components/ui/input";
import {
  Select,
  SelectContent,
  SelectItem,
  SelectTrigger,
  SelectValue,
} from "@/components/ui/select";
import {
  emptyRequestHeaderRow,
  requestHeaderNeedsCredential,
  type RequestHeaderOwner,
  type RequestHeaderRow,
} from "@/lib/request-headers";
import { credentialValueSuffix } from "@/lib/credential-value";
import { headerCredentialsRequest, type CredentialStore } from "@/lib/credential-store";
import { sharedSuffix } from "@/lib/vaults";
import {
  credentialOptionValue,
  credentialSelectValue,
  matchingCredentialOption,
  pickCredentialReference,
  unlistedCredentialLabel,
} from "@/lib/credential-reference";

export function headerCredentialLabel(credential: CredentialOption): string {
  const name = credential.displayName || credential.subjectHint || credential.credentialId;
  return `${name} (${credential.providerId})${sharedSuffix(credential.vaultName)}`;
}

/// The credentials a header may name: active token credentials. The engine
/// refuses any other kind in a header.
export function headerCredentialOptions(credentials: CredentialOption[]): CredentialOption[] {
  return credentials
    .filter((credential) => credential.providerKind === "staticToken" && credential.status === "active")
    .slice()
    .sort((left, right) => headerCredentialLabel(left).localeCompare(headerCredentialLabel(right)));
}

/// The header credentials beside a model provider, for a form that has not
/// already read its credentials: a universe's own, or a shared vault's.
export function useHeaderCredentials(store: CredentialStore): { credentials: CredentialOption[]; loading: boolean } {
  const { queryKey, path } = headerCredentialsRequest(store);
  const credentials = useQuery({
    queryKey,
    queryFn: () => api<CredentialOption[]>("GET", path),
  });
  return { credentials: headerCredentialOptions(credentials.data ?? []), loading: credentials.isLoading };
}

/// Extra request headers of an MCP server or a model endpoint: each is a
/// plain value or a token credential of this universe. `credentials` are the
/// credentials offered, already narrowed by `headerCredentialOptions`.
export function RequestHeaderEditor({
  owner,
  rows,
  credentials,
  loading,
  onChange,
  description,
  note,
  namePlaceholder,
}: {
  owner: RequestHeaderOwner;
  rows: RequestHeaderRow[];
  credentials: CredentialOption[];
  loading: boolean;
  onChange: (rows: RequestHeaderRow[]) => void;
  /// What the headers are sent with.
  description: ReactNode;
  /// Anything only this owner needs to say, after the shared guidance.
  note?: ReactNode;
  namePlaceholder: string;
}) {
  const update = (key: number, patch: Partial<RequestHeaderRow>) =>
    onChange(rows.map((row) => (row.key === key ? { ...row, ...patch } : row)));
  return (
    <div className="grid gap-3">
      <p className="text-xs text-muted-foreground">
        {description} Plain-text values are stored and shown as written, so put secrets in a
        credential; Api-Key and X-Api-Key accept only a credential.{note && <> {note}</>}
      </p>
      {rows.map((row, index) => {
        const position = index + 1;
        const reference = { credentialId: row.value, vault: row.vault };
        const boundAvailable = matchingCredentialOption(credentials, reference) !== undefined;
        const secretName = requestHeaderNeedsCredential(owner, row.name);
        return (
          <div key={row.key} className="grid gap-2 rounded-md border p-3" data-slot="request-header-row">
            <div className="flex items-center gap-2">
              <Input
                aria-label={`Header ${position} name`}
                value={row.name}
                onChange={(event) => update(row.key, { name: event.target.value })}
                placeholder={namePlaceholder}
                className="font-mono"
              />
              <Button
                type="button"
                variant="ghost"
                size="icon"
                aria-label={`Remove header ${position}`}
                onClick={() => onChange(rows.filter((candidate) => candidate.key !== row.key))}
              >
                <DeleteIcon />
              </Button>
            </div>
            <div className="grid gap-2 sm:grid-cols-[10rem_minmax(0,1fr)]">
              <Select
                value={row.source}
                onValueChange={(next) => update(row.key, { source: next as RequestHeaderRow["source"], value: "", vault: null })}
              >
                <SelectTrigger className="w-full" aria-label={`Header ${position} source`}>
                  <SelectValue />
                </SelectTrigger>
                <SelectContent>
                  <SelectItem value="literal">Plain text</SelectItem>
                  <SelectItem value="credential">Credential</SelectItem>
                </SelectContent>
              </Select>
              {row.source === "literal" ? (
                <Input
                  aria-label={`Header ${position} value`}
                  value={row.value}
                  onChange={(event) => update(row.key, { value: event.target.value })}
                  placeholder="Not secret"
                  className="font-mono"
                />
              ) : (
                <Select
                  value={row.value ? credentialSelectValue(credentials, reference) : "none"}
                  onValueChange={(next) => {
                    const picked = next === "none" || !next
                      ? null
                      : pickCredentialReference(credentials, row.value ? reference : null, next as string);
                    update(row.key, { value: picked?.credentialId ?? "", vault: picked?.vault ?? null });
                  }}
                >
                  <SelectTrigger className="w-full" aria-label={`Header ${position} credential`}>
                    <SelectValue />
                  </SelectTrigger>
                  <SelectContent>
                    <SelectItem value="none">Choose a credential</SelectItem>
                    {row.value && !boundAvailable && (
                      <SelectItem value={credentialOptionValue(reference)}>
                        {unlistedCredentialLabel(credentials, reference)}
                      </SelectItem>
                    )}
                    {credentials.map((credential) => (
                      <SelectItem key={credentialOptionValue(credential)} value={credentialOptionValue(credential)}>
                        {headerCredentialLabel(credential)}{credentialValueSuffix(credential)}
                      </SelectItem>
                    ))}
                  </SelectContent>
                </Select>
              )}
            </div>
            {row.source === "literal" && secretName && (
              <FieldDescription>
                This header carries a secret. Choose Credential so the value is not stored in plain text.
              </FieldDescription>
            )}
            {row.source === "credential" && !loading && credentials.length === 0 && !row.value && (
              <FieldDescription>
                Create a token credential on the Credentials page, then return here.
              </FieldDescription>
            )}
          </div>
        );
      })}
      <div>
        <Button
          type="button"
          variant="outline"
          size="sm"
          onClick={() => onChange([...rows, emptyRequestHeaderRow(rows)])}
        >
          <AddIcon data-icon="inline-start" />Add header
        </Button>
      </div>
    </div>
  );
}
