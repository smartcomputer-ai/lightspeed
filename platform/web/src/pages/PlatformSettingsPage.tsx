import { useState, type FormEvent, type ReactNode } from "react";
import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import type { PlatformOperationResult, PlatformSettingKey } from "@lightspeed-ai/platform-shared";
import { platformApi } from "@/lib/platform-api";
import { LockedIcon } from "@/icons";
import { Button } from "@/components/ui/button";
import { InlineCode } from "@/components/ui/code-block";
import { Card, CardContent, CardDescription, CardHeader, CardTitle } from "@/components/ui/card";
import { Field, FieldLabel } from "@/components/ui/field";
import { NumberInput, parseNumberDraft } from "@/components/ui/number-input";
import { SaveButton } from "@/components/ui/save-button";
import { Switch } from "@/components/ui/switch";
import { LoadingNote, PageHeader } from "@/components/page";
import { ReadError } from "@/components/read-error";

type Setting = PlatformOperationResult<"platform/settings/list">["settings"][number];
type Settings = Map<PlatformSettingKey, Setting>;

/// Deployment-wide settings, edited like an organization's: a number saves
/// with its own button, a switch when changed. A setting the deployment's
/// environment holds is shown, locked, with the variable that sets it.
export function PlatformSettingsPage() {
  const settings = useQuery({
    queryKey: ["platform-settings"],
    queryFn: () => platformApi("platform/settings/list", {}),
  });
  const byKey: Settings = new Map((settings.data?.settings ?? []).map((setting) => [setting.key, setting]));
  return (
    <>
      <PageHeader title="Platform settings"
        description="Settings for the whole deployment. A setting fixed in the deployment's environment can only be changed there." />
      {settings.isPending && <LoadingNote />}
      {settings.error && <ReadError error={settings.error} loading={!settings.data} prefix="Settings unavailable" />}
      {settings.data && (
        <div className="grid gap-6">
          <SwitchCard setting={byKey.get("personalOrganizations")!} title="Personal organizations"
            description="Each person can create universes of their own, in an organization only they belong to."
            label="Give each person a personal organization"
            hint="Created when they first sign in. Turning this off stops new ones; existing ones stay." />
          <UniverseLimitsCard settings={byKey} />
          <SwitchCard setting={byKey.get("registrationKeysAdminOnly")!} title="Environment registration keys"
            description="Registration keys let machines join a universe as environments. Operators manage them unless this is on."
            label="Only admins create and rotate registration keys"
            hint="Organization Admins and Platform Admins can still create and rotate keys. Operators can still list, edit and revoke them." />
        </div>
      )}
    </>
  );
}

function useSettingPut() {
  const client = useQueryClient();
  return useMutation({
    mutationFn: ({ key, value }: { key: PlatformSettingKey; value: boolean | number | null }) =>
      platformApi("platform/settings/put", { key, value }),
    onSuccess: () => Promise.all([
      client.invalidateQueries({ queryKey: ["platform-settings"] }),
      client.invalidateQueries({ queryKey: ["organizations"] }),
      client.invalidateQueries({ queryKey: ["universes"] }),
    ]),
  });
}

function SaveError({ error }: { error: Error | null }) {
  return error ? <p role="alert" className="text-sm text-destructive">{error.message}</p> : null;
}

/// Where a value comes from, and the way back to the default when it was set here.
function SettingSource({ setting, format, reset, resetting }: {
  setting: Setting;
  format: (value: Setting["value"]) => string;
  reset: () => void;
  resetting: boolean;
}) {
  if (setting.source === "environment") return (
    <p className="flex items-center gap-1.5 text-sm text-muted-foreground">
      <LockedIcon aria-hidden="true" className="size-3.5 shrink-0" />
      <span>Set by <InlineCode>{setting.environmentVariable}</InlineCode> in the deployment's environment.</span>
    </p>
  );
  if (setting.source === "default") return <p className="text-sm text-muted-foreground">Using the default.</p>;
  return (
    <p className="flex flex-wrap items-center gap-x-2 text-sm text-muted-foreground">
      <span>Changed here. The default is {format(setting.defaultValue)}.</span>
      <Button variant="link" size="sm" className="h-auto p-0" disabled={resetting} onClick={reset}>Reset to default</Button>
    </p>
  );
}

/// A setting that is on or off, saved when it changes.
function SwitchCard({ setting, title, description, label, hint }: {
  setting: Setting;
  title: string;
  description: string;
  label: string;
  hint: string;
}) {
  const put = useSettingPut();
  const locked = setting.source === "environment";
  const checked = put.isPending && typeof put.variables?.value === "boolean" ? put.variables.value : setting.value === true;
  const id = `setting-${setting.key}`;
  return (
    <Card>
      <CardHeader>
        <CardTitle>{title}</CardTitle>
        <CardDescription>{description}</CardDescription>
      </CardHeader>
      <CardContent className="grid gap-3">
        <div className="flex items-start justify-between gap-4">
          <div className="grid gap-0.5">
            <label htmlFor={id} className="text-sm font-medium">{label}</label>
            <p className="text-sm text-muted-foreground">{hint}</p>
          </div>
          <Switch id={id} checked={checked} disabled={locked || put.isPending}
            onCheckedChange={(value) => put.mutate({ key: setting.key, value })} />
        </div>
        <SettingSource setting={setting} format={(value) => (value ? "on" : "off")} resetting={put.isPending}
          reset={() => put.mutate({ key: setting.key, value: null })} />
        <SaveError error={put.error} />
      </CardContent>
    </Card>
  );
}

function UniverseLimitsCard({ settings }: { settings: Settings }) {
  return (
    <Card>
      <CardHeader>
        <CardTitle>Universe limits</CardTitle>
        <CardDescription>
          How many universes an organization may hold. A Platform Admin can give one organization its own limit in its settings.
        </CardDescription>
      </CardHeader>
      <CardContent className="grid gap-6">
        <LimitField setting={settings.get("personalUniverseQuota")!} label="Max universes in personal organizations" />
        <LimitField setting={settings.get("sharedUniverseQuota")!} label="Max universes in shared organizations" />
      </CardContent>
    </Card>
  );
}

function LimitField({ setting, label }: { setting: Setting; label: ReactNode }) {
  const put = useSettingPut();
  const locked = setting.source === "environment";
  const [draft, setDraft] = useState(String(setting.value));
  const value = parseNumberDraft(draft);
  const valid = Number.isInteger(value) && value >= 0 && value <= 100000;
  const dirty = valid && value !== setting.value;
  const id = `setting-${setting.key}`;
  const submit = (event: FormEvent) => {
    event.preventDefault();
    if (dirty) put.mutate({ key: setting.key, value });
  };
  const reset = () => put.mutate({ key: setting.key, value: null }, { onSuccess: ({ setting: updated }) => setDraft(String(updated.value)) });
  return (
    <div className="grid gap-2">
      <form onSubmit={submit} className="flex max-w-md flex-wrap items-end gap-3">
        <Field className="flex-1">
          <FieldLabel htmlFor={id}>{label}</FieldLabel>
          <NumberInput id={id} integer min={0} max={100000} value={draft} disabled={locked}
            onDraftChange={setDraft} aria-invalid={!valid || undefined} required />
        </Field>
        {!locked && <SaveButton type="submit" dirty={dirty} saving={put.isPending} error={put.isError} />}
      </form>
      <SettingSource setting={setting} format={String} reset={reset} resetting={put.isPending} />
      <SaveError error={put.error} />
    </div>
  );
}
