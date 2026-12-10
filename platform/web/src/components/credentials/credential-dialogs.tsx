import { useState, type FormEvent } from "react";
import { useMutation } from "@tanstack/react-query";
import { api, type SecretCredential } from "@/api";
import { Badge } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import { Checkbox } from "@/components/ui/checkbox";
import {
  Dialog,
  DialogContent,
  DialogDescription,
  DialogFooter,
  DialogHeader,
  DialogTitle,
} from "@/components/ui/dialog";
import { Field, FieldDescription, FieldLabel } from "@/components/ui/field";
import { Input } from "@/components/ui/input";
import { SettingsDisclosure } from "@/components/ui/settings-disclosure";
import { Textarea } from "@/components/ui/textarea";
import {
  Select,
  SelectContent,
  SelectItem,
  SelectTrigger,
  SelectValue,
} from "@/components/ui/select";
import { credentialNeedsValue } from "@/lib/credential-value";
import { replaceCredentialValue, tokenCredentialsPath, type CredentialStore } from "@/lib/credential-store";

/// The dialogs and markers of token credentials, shared by a universe's
/// Credentials page and a shared vault's page.

type SecretKind = "token" | "environment";

/// Add a token or, in a universe, an environment secret. A shared vault takes
/// tokens only, and one that stays inside Lightspeed names the URL it may be
/// sent to.
export function PasteCredentialDialog({
  store,
  open,
  onOpenChange,
  onCreated,
  existingCredentials,
}: {
  store: CredentialStore;
  open: boolean;
  onOpenChange: (open: boolean) => void;
  onCreated: () => void;
  existingCredentials: SecretCredential[];
}) {
  const shared = store.kind === "vault";
  const initialKind: SecretKind = shared ? "token" : "environment";
  const [kind, setKind] = useState<SecretKind>(initialKind);
  const [displayName, setDisplayName] = useState("");
  const [credentialId, setCredentialId] = useState("");
  const [secret, setSecret] = useState("");
  const [retrievable, setRetrievable] = useState(false);
  const [audience, setAudience] = useState("");
  const [error, setError] = useState<string | null>(null);
  // A shared token that stays inside Lightspeed must say where it may go.
  const needsAudience = shared && !retrievable;

  const reset = () => {
    setKind(initialKind);
    setDisplayName("");
    setCredentialId("");
    setSecret("");
    setRetrievable(false);
    setAudience("");
    setError(null);
    create.reset();
  };

  const create = useMutation<SecretCredential, Error, void>({
    mutationFn: () => {
      if (kind === "environment" && store.kind === "universe") {
        return api<SecretCredential>(
          "POST",
          `/api/ui/universes/${store.universeId}/secrets/environment`,
          {
            secret,
            ...(credentialId.trim() ? { credentialId: credentialId.trim() } : {}),
            ...(displayName.trim() ? { displayName: displayName.trim() } : {}),
          },
        );
      }
      return api<SecretCredential>(
        "POST",
        tokenCredentialsPath(store),
        {
          secret,
          exposure: retrievable ? "retrievable" : "brokered",
          ...(needsAudience ? { audience: audience.trim() } : {}),
          ...(credentialId.trim() ? { credentialId: credentialId.trim() } : {}),
          ...(displayName.trim() ? { displayName: displayName.trim() } : {}),
        },
      );
    },
    onSuccess: () => {
      onCreated();
      onOpenChange(false);
      reset();
    },
    onError: (reason) => setError(reason.message),
  });

  const idConflict = existingCredentials.find(
    (candidate) => candidate.credentialId === credentialId.trim(),
  );

  const changeKind = (nextKind: SecretKind) => {
    setKind(nextKind);
    setCredentialId("");
    setSecret("");
    setRetrievable(false);
    setError(null);
  };

  const submit = (event: FormEvent) => {
    event.preventDefault();
    if (!secret) {
      setError("a secret value is required");
      return;
    }
    if (idConflict) {
      setError(credentialIdConflictMessage(idConflict));
      return;
    }
    if (needsAudience && !URL.canParse(audience.trim())) {
      setError("enter the URL this token may be sent to, such as https://tracker.example.com");
      return;
    }
    create.mutate();
  };

  return (
    <Dialog
      open={open}
      onOpenChange={(nextOpen) => {
        onOpenChange(nextOpen);
        if (!nextOpen) {
          reset();
        }
      }}
    >
      <DialogContent className="max-h-[90vh] overflow-y-auto">
        <DialogHeader>
          <DialogTitle>{shared ? "Add a token" : "Paste a token or secret"}</DialogTitle>
          <DialogDescription>
            The value is sent once to Lightspeed, encrypted, and never returned to this browser.
          </DialogDescription>
        </DialogHeader>
        <form onSubmit={submit} className="grid gap-4">
          {!shared && <Field>
            <FieldLabel>Secret type</FieldLabel>
            <Select value={kind} onValueChange={(value) => changeKind(value as SecretKind)}>
              <SelectTrigger className="w-full" aria-label="Secret type">
                <SelectValue />
              </SelectTrigger>
              <SelectContent>
                <SelectItem value="environment">Environment secret</SelectItem>
                <SelectItem value="token">Token</SelectItem>
              </SelectContent>
            </Select>
            <FieldDescription>
              {kind === "environment"
                ? "Stores an opaque value for injection into an environment variable; processes in that environment receive it. Multiline values such as SSH private keys are preserved."
                : "Creates a revocable token that MCP servers and bots can reference, as a bearer token or in a header of their own, and that a model provider can send in an extra header. Make it retrievable to assign it to an environment too."}
            </FieldDescription>
          </Field>}
          {kind === "token" && (
            <Field className="rounded-lg border bg-muted/15 p-3">
              <label className="flex items-start gap-3">
                <Checkbox
                  checked={retrievable}
                  onCheckedChange={(checked) => setRetrievable(checked === true)}
                  aria-label={shared ? "Allow environments to retrieve this credential" : "Allow environments and trusted services to retrieve this credential"}
                />
                <span className="grid gap-1">
                  <span className="text-sm font-medium">{shared ? "Retrievable by environments" : "Retrievable by environments and trusted services"}</span>
                  <span className="text-xs text-muted-foreground">
                    {shared
                      ? "Universes that use this vault can assign the token to their environments, whose processes receive it in plain text. This choice cannot be changed later."
                      : "Required to assign the token to an environment, whose processes receive the plaintext, and for Bot webhook signatures and authenticated HTTP polls, where trusted service workers lease it into memory; every lease is audited. This choice cannot be changed later."}
                  </span>
                </span>
              </label>
            </Field>
          )}
          {needsAudience && (
            <Field>
              <FieldLabel htmlFor="secret-audience">Allowed URL</FieldLabel>
              <Input
                id="secret-audience"
                value={audience}
                onChange={(event) => {
                  setAudience(event.target.value);
                  setError(null);
                }}
                placeholder="https://tracker.example.com"
                className="font-mono"
              />
              <FieldDescription>
                Lightspeed sends this token only to this URL and paths under it, so a universe
                that uses the vault cannot have it sent to a server of its own.
              </FieldDescription>
            </Field>
          )}
          <Field>
            <FieldLabel htmlFor="secret-name">Display name</FieldLabel>
            <Input
              id="secret-name"
              value={displayName}
              onChange={(event) => setDisplayName(event.target.value)}
              placeholder={kind === "environment" ? "px-dev SSH private key" : "GitHub deploy token"}
              autoFocus
            />
          </Field>
          {/* Keyed by type: changing the type clears the ID and closes its field. */}
          <SettingsDisclosure
            key={kind}
            summary={credentialId.trim() ? `Credential ID ${credentialId.trim()}` : "Generated credential ID"}
            action="Change"
            label="Change credential ID"
            forceOpen={Boolean(error) && idConflict !== undefined}
          >
            <Field>
              <FieldLabel htmlFor="secret-credential-id">Custom credential ID</FieldLabel>
              <Input
                id="secret-credential-id"
                value={credentialId}
                onChange={(event) => {
                  setCredentialId(event.target.value);
                  setError(null);
                }}
                placeholder="Generated automatically when blank"
                className="font-mono"
              />
              <FieldDescription>
                Useful for automation and stable references. It must be unique and cannot be
                changed or reused after this credential is revoked.
              </FieldDescription>
            </Field>
          </SettingsDisclosure>
          <Field>
            <FieldLabel htmlFor="secret-value">Secret value</FieldLabel>
            {kind === "environment" ? (
              <Textarea
                id="secret-value"
                value={secret}
                onChange={(event) => setSecret(event.target.value)}
                autoComplete="off"
                spellCheck={false}
                className="min-h-36 resize-y font-mono"
                placeholder="Paste the value exactly, including any line breaks"
              />
            ) : (
              <Input
                id="secret-value"
                type="password"
                value={secret}
                onChange={(event) => setSecret(event.target.value)}
                autoComplete="new-password"
                spellCheck={false}
                className="font-mono"
              />
            )}
            <FieldDescription>
              {kind === "environment"
                ? "Line breaks and surrounding whitespace are preserved exactly. The value is cleared from this form after creation."
                : "Whitespace is preserved. Paste the value exactly as issued."}
            </FieldDescription>
          </Field>
          {error && <p className="text-sm text-destructive">{error}</p>}
          <DialogFooter>
            <Button
              type="button"
              variant="outline"
              onClick={() => {
                onOpenChange(false);
                reset();
              }}
            >
              Cancel
            </Button>
            <Button type="submit" disabled={create.isPending}>
              {create.isPending ? "Encrypting…" : "Add credential"}
            </Button>
          </DialogFooter>
        </form>
      </DialogContent>
    </Dialog>
  );
}

/// The quiet row marker for a token credential declared without its value.
export function NoValueChip() {
  return (
    <Badge variant="outline" className="border-warning/40 bg-warning/15 font-normal text-(--note-warning-title)">
      No value yet
    </Badge>
  );
}

export function valueActionLabel(credential: SecretCredential): string {
  return credentialNeedsValue(credential) ? "Set value" : "Replace value";
}

/// Active tokens and environment secrets take a new value in place; OAuth and
/// GitHub App credentials renew themselves or reconnect instead.
export function isReplaceable(credential: Pick<SecretCredential, "providerKind" | "status">): boolean {
  return credential.providerKind === "staticToken" && credential.status === "active";
}

export function ReplaceValueDialog({
  store,
  credential,
  onOpenChange,
  onReplaced,
}: {
  store: CredentialStore;
  credential: SecretCredential | null;
  onOpenChange: (open: boolean) => void;
  onReplaced: () => void;
}) {
  const [value, setValue] = useState("");
  const [error, setError] = useState<string | null>(null);
  const environment = credential?.providerId === "environment-secret";
  // A credential declared without a value gets its first one: nothing old is
  // replaced, and what uses it starts working.
  const setting = credential !== null && credentialNeedsValue(credential);
  const replace = useMutation<SecretCredential, Error, void>({
    mutationFn: () => replaceCredentialValue(store, credential!.credentialId, value),
    onSuccess: () => {
      setValue("");
      onReplaced();
      onOpenChange(false);
    },
    onError: (reason) => setError(reason.message),
  });
  const submit = (event: FormEvent) => {
    event.preventDefault();
    if (!value) {
      setError(setting ? "a value is required" : "a new value is required");
      return;
    }
    replace.mutate();
  };
  return (
    <Dialog open={credential !== null} onOpenChange={onOpenChange}>
      <DialogContent className="max-h-[90vh] overflow-y-auto">
        <DialogHeader>
          <DialogTitle>{setting ? "Set value" : "Replace value"}</DialogTitle>
          {setting ? (
            <DialogDescription>
              {credential?.displayName ?? credential?.credentialId}{" "}
              (<span className="font-mono text-xs">{credential?.credentialId}</span>) has no value yet. MCP
              servers, bot triggers and environment variables using it start working on their next
              request or process. The value is never shown again.
            </DialogDescription>
          ) : (
            <DialogDescription>
              {credential?.displayName ?? credential?.credentialId} keeps its ID{" "}
              <span className="font-mono text-xs">{credential?.credentialId}</span>, so MCP servers, bot
              triggers and environment variables using it switch to the new value on their next
              request or process. Processes already running keep the old value. The old value is
              deleted and the new one is never shown again.
            </DialogDescription>
          )}
        </DialogHeader>
        <form onSubmit={submit} className="grid gap-4">
          <Field>
            <FieldLabel htmlFor="replace-value">{setting ? "Value" : "New value"}</FieldLabel>
            {environment ? (
              <Textarea
                id="replace-value"
                value={value}
                onChange={(event) => {
                  setValue(event.target.value);
                  setError(null);
                }}
                autoComplete="off"
                spellCheck={false}
                className="min-h-36 resize-y font-mono"
                placeholder="Paste the value exactly, including any line breaks"
                autoFocus
              />
            ) : (
              <Input
                id="replace-value"
                type="password"
                value={value}
                onChange={(event) => {
                  setValue(event.target.value);
                  setError(null);
                }}
                autoComplete="new-password"
                spellCheck={false}
                className="font-mono"
                autoFocus
              />
            )}
          </Field>
          {error && <p className="text-sm text-destructive">{error}</p>}
          <DialogFooter>
            <Button type="button" variant="outline" onClick={() => onOpenChange(false)}>
              Cancel
            </Button>
            <Button type="submit" disabled={replace.isPending}>
              {replace.isPending ? "Encrypting…" : setting ? "Set value" : "Replace value"}
            </Button>
          </DialogFooter>
        </form>
      </DialogContent>
    </Dialog>
  );
}

function credentialIdConflictMessage(credential: SecretCredential): string {
  return credential.status === "revoked"
    ? `Credential ID "${credential.credentialId}" belongs to a revoked access credential and cannot be reused. Leave it blank to generate a new ID or choose another.`
    : `Credential ID "${credential.credentialId}" already belongs to a ${credential.status} access credential. Leave it blank to generate a new ID or choose another.`;
}

export function CredentialStatusBadge({ status }: { status: SecretCredential["status"] }) {
  if (status === "active") {
    return <Badge variant="secondary">active</Badge>;
  }
  if (status === "needsReauth" || status === "failed") {
    return (
      <Badge variant="outline" className="border-destructive/50 text-destructive">
        {status === "needsReauth" ? "needs reauth" : status}
      </Badge>
    );
  }
  return <Badge variant="outline">revoked</Badge>;
}

