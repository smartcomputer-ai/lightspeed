import { useRef, useState } from "react";
import { useIsMutating, useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { api, type ProfileDocument, type ProfileSummary } from "@/api";
import { DetailHeader } from "@/components/detail-header";
import { LoadingNote } from "@/components/page";
import { MetaToolbar } from "@/components/meta-toolbar";
import { ProviderReadinessBanner } from "@/components/provider-readiness-banner";
import { Starscape } from "@/components/starscape/starscape";
import { DIALOG_STARSCAPE } from "@/components/starscape/prewarm";
import { useStarscapeArrival } from "@/components/starscape/use-starscape-arrival";
import { Badge } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import { Label } from "@/components/ui/label";
import { Select, SelectContent, SelectItem, SelectTrigger, SelectValue } from "@/components/ui/select";
import { Switch } from "@/components/ui/switch";
import { ConfigureIcon, ProfileIcon } from "@/icons";
import { useDocumentTitle } from "@/lib/document-title";
import { modelFromConfig, resolveCreationModel, useModelDefaults, useModelDiscovery } from "@/lib/model-defaults";
import { useActionPermissions } from "@/lib/permissions";
import { resolveDefaultProfile, useDefaultSessionProfile } from "@/lib/sessions/default-profile";
import { newSessionDraftKey } from "@/lib/sessions/draft";
import { startWithMessage } from "@/lib/sessions/first-send";
import { defaultEnvironmentAttachment, setupResourceFeatureError } from "@/lib/sessions/resource-features";
import { SETTINGS, useSetting } from "@/lib/settings";
import { useActiveUniverse, useFeature } from "@/lib/universes";
import { useDictationAvailability } from "@/lib/use-dictation";
import { useUserPreferences } from "@/lib/user-preferences";
import { cn } from "@/lib/utils";
import { SessionComposer, type ComposerMessage } from "./composer";
import { ExternalAgentPicker, type EnvironmentAgentSelection } from "./environment-agent-form";
import { NewSessionSettingsDialog, profileForCreate } from "./new-session-settings";
import { sessionSharingItem } from "./session-meta";
import { sessionResourceItems, useSessionResources } from "./session-resources";
import { SessionTitle } from "./session-title";
import { SessionWelcome } from "./session-welcome";

export function NewSessionView({ universeId, userId, handle, backTo, visible, onCreated }: {
  universeId: string;
  userId: string;
  handle: string;
  backTo: string;
  visible: boolean;
  onCreated: (sessionId: string) => void;
}) {
  useDocumentTitle(["New session"]);
  const { universe } = useActiveUniverse();
  const dropTarget = useRef<HTMLElement>(null);
  const permissions = useActionPermissions(universeId);
  const canConfigure = permissions.can("configureSession");
  const canChooseModel = canConfigure || permissions.can("chooseSessionModel");
  const canStartAgent = useFeature("externalSessions") && canConfigure && permissions.can("useResource");
  const draftKey = newSessionDraftKey(universeId, userId);
  const [setup, setSetup] = useSetting(SETTINGS.newSessionSetup(draftKey));
  const [, setRunChoice] = useSetting(SETTINGS.composerRunChoice(draftKey));
  const [settingsOpen, setSettingsOpen] = useState(false);
  const sky = useStarscapeArrival(visible ? draftKey : null);
  const [agentValid, setAgentValid] = useState(false);
  const external = canStartAgent && setup.external;
  const inline = canConfigure ? setup.inline : null;
  const dictation = useDictationAvailability(universeId);

  const profiles = useQuery({
    queryKey: ["profiles", universeId],
    queryFn: () => api<ProfileSummary[]>("GET", `/api/ui/universes/${universeId}/profiles`),
    enabled: !external,
  });
  const defaults = useDefaultSessionProfile(universe);
  const defaultProfile = resolveDefaultProfile(
    defaults.universeDefault, defaults.personal, profiles.data?.map((profile) => profile.profileId),
  );
  const defaultId = defaultProfile.profileId ?? "";
  const profileId = setup.profileId ?? defaultId;
  const profile = useQuery({
    queryKey: ["profile", universeId, profileId],
    queryFn: () => api<ProfileDocument>("GET", `/api/ui/universes/${universeId}/profiles/${profileId}`),
    enabled: !external && Boolean(profileId),
  });
  const profilePending = (setup.profileId === null && profiles.isLoading) || (Boolean(profileId) && profile.isLoading);
  const modelDefaults = useModelDefaults(universeId, !external);
  const discovery = useModelDiscovery(universeId, !external);
  const config = inline ? inline.config : profile.data?.config;
  const { model } = resolveCreationModel(
    inline ? modelFromConfig(config) : null, inline ? null : modelFromConfig(config), modelDefaults.data,
  );
  const modelPending = profilePending || (!model && modelDefaults.isLoading);
  const option = model && discovery.data?.models?.find((item) => item.providerId === model.providerId
    && item.apiKind === model.apiKind && item.model === model.model);
  const profileError = profiles.error ?? (profileId && !inline ? profile.error : null);
  const defaultError = !model && modelDefaults.error;
  const setupError = profileError?.message ?? (defaultError ? defaultError.message : setupResourceFeatureError(inline ?? profile.data ?? {}));
  const ready = external ? agentValid && Boolean(setup.agent) : !modelPending && Boolean(model) && !setupError;

  const client = useQueryClient();
  const mutationKey = ["first-send", draftKey];
  const sending = useIsMutating({ mutationKey }) > 0;
  const [returningDuringSend] = useState(() => client.isMutating({ mutationKey }) > 0);
  const create = useMutation({
    mutationKey,
    mutationFn: (message: ComposerMessage) => startWithMessage(universeId, draftKey,
      external && setup.agent
        ? { engine: setup.agent }
        : { profile: profileForCreate(profileId, inline, profile.data) },
      message,
    ),
    onSuccess: () => { void client.invalidateQueries({ queryKey: ["sessions", universeId] }); },
  });
  const onSend = (message: ComposerMessage) => {
    if (!ready || client.isMutating({ mutationKey })) return;
    // A send keeps going across navigation. Only open the session if the
    // person is still here when it finishes.
    create.mutate(message, { onSuccess: (session) => onCreated(session.id) });
  };
  const submitting = sending || create.isPending;
  const openSettings = () => setSettingsOpen(true);
  const setAgent = (agent: EnvironmentAgentSelection | null) => {
    setSetup({ ...setup, agent });
  };
  const { showSessionResources } = useUserPreferences();
  const resources = useSessionResources(
    universeId, external ? undefined : config,
    external ? setup.agent?.environmentId : defaultEnvironmentAttachment(config)?.environmentId,
    showSessionResources && (external || Boolean(config)),
  );
  const resourceItems = showSessionResources ? sessionResourceItems({
    resources, handle, universeId, onConfigure: canConfigure && !submitting ? openSettings : undefined,
  }) : [];
  const items = [sessionSharingItem("restricted"), ...resourceItems];

  // A previous mount may still be sending this draft. Wait to read its
  // text and files until we know whether they belong to a live session.
  if (returningDuringSend && sending && create.isIdle) return <LoadingNote />;

  return (
    <>
      <DetailHeader
        back={{ to: backTo, label: "Back to sessions" }}
        title={<SessionTitle />}
        titleClassName="shrink-0"
        tags={<MetaToolbar items={items} place="header" full label="Session details" className="grow" />}
        tools={canConfigure ? [{
          key: "settings", label: "Session settings", icon: <ConfigureIcon />,
          onSelect: openSettings, disabled: submitting || (!external && (profilePending || Boolean(profileError))),
        }] : []}
      />
      {!external && (
        <ProviderReadinessBanner universeId={universeId} handle={handle} model={model} enabled={!modelPending && !defaultError} />
      )}
      <section ref={dropTarget} aria-label="New session composer" className="@container relative isolate flex min-h-0 flex-1 flex-col overflow-y-auto">
        {sky !== null && (
          <div className="pointer-events-none absolute inset-0 -z-10 opacity-(--page-nebula-opacity) invert hue-rotate-180 dark:invert-0 dark:hue-rotate-0" aria-hidden>
            <Starscape
              transparentBackground
              fade={{ ...DIALOG_STARSCAPE.fade, inner: { start: 125, end: 240 } }}
              className={cn("absolute inset-0", sky)}
            />
          </div>
        )}
        {/* Equal space above and below keeps the composer centered when the controls wrap. */}
        <div className="relative mx-auto grid w-full max-w-5xl flex-1 grid-cols-1 grid-rows-[1fr_auto_1fr] px-4 py-2 @lg:px-8 [@media(min-height:480px)]:py-8">
          {sky !== null && <div aria-hidden className={cn("pointer-events-none absolute inset-x-0 -inset-y-20 -z-10 row-start-2 row-end-3 bg-background blur-2xl", sky)} />}
          <SessionWelcome state="draft" />
          <SessionComposer
            key={draftKey}
            draftKey={draftKey}
            newSession
            dropTarget={dropTarget}
            submitting={submitting}
            sendDisabled={!ready}
            dictation={{ ...dictation, settingsHref: `/u/${handle}/models` }}
            runActive={false}
            canSteer={false}
            onStop={() => {}}
            onSend={onSend}
            onDraftChange={(hasContent) => {
              // Pin the default once composition starts so the draft follows
              // the same profile if the universe default changes later.
              if (hasContent && !external && !profilePending && !profileError && setup.profileId === null) {
                setSetup({ ...setup, profileId });
              }
            }}
            attachments={external ? undefined : {
              universeId, apiKind: model?.apiKind, inputTypes: option?.inputTypes ?? undefined,
              modelLabel: option?.displayName ?? model?.model,
            }}
            model={!external && canChooseModel && model && !profilePending ? {
              config: { ...(typeof config === "object" ? config : {}), model },
              models: discovery.data?.models, apiKinds: discovery.data?.apiKinds, canSaveDefault: false,
            } : undefined}
            error={create.error?.message ?? null}
            onDismissError={create.reset}
          />
          <div className="mt-4 flex flex-wrap items-center gap-2 self-start">
            {external ? (
              <ExternalAgentPicker universeId={universeId} agent={setup.agent} onChange={setAgent}
                disabled={submitting} onValidityChange={setAgentValid} />
            ) : (
              <>
                <Select value={profileId} disabled={submitting || profiles.isLoading} onValueChange={(id) => {
                  if (id === null || id === profileId) return;
                  setRunChoice({});
                  setSetup({ ...setup, profileId: id, inline: null });
                  create.reset();
                }}>
                  <SelectTrigger aria-label="Profile" size="sm" className="w-auto max-w-full">
                    <ProfileIcon className="text-muted-foreground" />
                    <SelectValue>
                      {() => profiles.isLoading ? "Loading profiles…" : profiles.data?.find((p) => p.profileId === profileId)?.displayName || profileId || "No profile"}
                    </SelectValue>
                    {inline ? <Badge variant="secondary">Customized</Badge> : profileId === defaultId && defaultProfile.source !== "none" && <Badge variant="secondary">Default</Badge>}
                  </SelectTrigger>
                  <SelectContent align="start" alignItemWithTrigger={false} className="min-w-56">
                    <SelectItem value="">No profile{!defaultId && defaultProfile.source !== "none" && <Badge variant="secondary">Default</Badge>}</SelectItem>
                    {profiles.data?.map((p) => (
                      <SelectItem key={p.profileId} value={p.profileId}>
                        {p.displayName || p.profileId}{p.profileId === defaultId && <Badge variant="secondary">Default</Badge>}
                      </SelectItem>
                    ))}
                  </SelectContent>
                </Select>
                {profileId !== defaultId && !inline && !profileError && (
                  <Button variant="link" size="xs" disabled={submitting}
                    className="font-normal text-muted-foreground hover:text-foreground focus-visible:text-foreground"
                    onClick={() => defaults.setPersonalDefault(profileId || null)}>
                    Make this my default
                  </Button>
                )}
              </>
            )}
            {canStartAgent && (
              <Label className="ml-auto cursor-action">
                External agent
                <Switch aria-label="External agent" checked={external} disabled={submitting}
                  onCheckedChange={(checked) => {
                    setAgentValid(false);
                    setSetup({ ...setup, external: checked });
                    create.reset();
                  }} />
              </Label>
            )}
            {!external && setupError && (
              <div className="w-full text-sm text-destructive" role="alert">
                {setupError}
                {(profileError || defaultError) && (
                  <Button variant="link" size="xs" onClick={() => {
                    if (profiles.error) void profiles.refetch();
                    else if (profileError) void profile.refetch();
                    else void modelDefaults.refetch();
                  }}>Retry</Button>
                )}
              </div>
            )}
          </div>
        </div>
      </section>
      {settingsOpen && canConfigure && (
        <NewSessionSettingsDialog
          universeId={universeId} open={settingsOpen} onOpenChange={setSettingsOpen}
          profile={profile.data} inlineProfile={inline} external={external} agent={setup.agent}
          onApplyAgent={setAgent}
          onApply={(value) => {
            const next = value ? value.config : profile.data?.config;
            if (JSON.stringify(modelFromConfig(next)) !== JSON.stringify(modelFromConfig(config))
              || reasoningEffort(next) !== reasoningEffort(config)) setRunChoice({});
            setSetup({ ...setup, profileId, inline: value });
            create.reset();
          }}
        />
      )}
    </>
  );
}

function reasoningEffort(config: unknown) {
  return (config as { generation?: { reasoningEffort?: string } } | undefined)?.generation?.reasoningEffort;
}
