import { defaultEnvironmentAttachment } from "@/lib/sessions/resource-features";
import { useEffect, useMemo, useState } from "react";
import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { useDialogWarp } from "@/lib/dialog-warp";
import { DeleteIcon } from "@/icons";
import { NavLink, useNavigate } from "react-router-dom";
import {
  api,
  type BotCreateResponse,
  type BotListResponse,
  type ProfileDocument,
  type ProfileSummary,
} from "@/api";
import { BotAvatar, botColor } from "@/components/bot/face";
import { BotEditorDialog } from "@/components/bot/editor-dialog";
import { botIdFrom } from "@/components/bot/identity";
import { capabilitySummary } from "@/components/bot/setup-summary";
import { BOT_TEMPLATES, type BotTemplate } from "@/components/bot/templates";
import { describeCron } from "@/components/bot/trigger-summary";
import {
  BotMultiSelect,
  NAME_PATTERN,
  TriggerFormCard,
  TriggerKindPicker,
  defaultPollForm,
  defaultTriggerForms,
  defaultTriggerName,
  triggerCreateBody,
  triggerDraftSummary,
  triggerFormProblem,
  type BotEnvStatus,
  type TriggerForms,
  type TriggerKind,
} from "@/components/bot/triggers";
import { ProviderReadinessBanner } from "@/components/provider-readiness-banner";
import { modelFromConfig } from "@/lib/model-defaults";
import { MetadataMapEditor } from "@/components/session/metadata-editor";
import { SessionConfigEditor } from "@/components/session/session-config-editor";
import { Button } from "@/components/ui/button";
import { Field, FieldDescription, FieldError, FieldLabel } from "@/components/ui/field";
import { Input } from "@/components/ui/input";
import { NumberInput, parseNumberDraft } from "@/components/ui/number-input";
import { Label } from "@/components/ui/label";
import { Select, SelectContent, SelectItem, SelectTrigger, SelectValue } from "@/components/ui/select";
import { Switch } from "@/components/ui/switch";
import { Textarea } from "@/components/ui/textarea";
import { ProgressSteps } from "@/components/ui/progress-steps";
import { useSessionConfigEditorOptions } from "@/lib/sessions/editor-options";
import { setupResourceFeatureError } from "@/lib/sessions/resource-features";
import { cn } from "@/lib/utils";
import { useActionPermissions } from "@/lib/permissions";

type Step = "job" | "wakeups" | "profile" | "bots" | "guardrails";
/** The same sections as Bot settings, in the same order. */
const STEPS: Array<{ id: Step; label: string }> = [
  { id: "job", label: "Job" },
  { id: "wakeups", label: "Triggers" },
  { id: "profile", label: "Session profile" },
  { id: "bots", label: "Other bots" },
  { id: "guardrails", label: "Guardrails" },
];

/** Something that holds creation, on the step and at the field it belongs to. */
interface Problem {
  step: Step;
  /** The element to bring into view and focus. */
  field: string;
  text: string;
  /** The trigger draft to open when revealing the problem. */
  trigger?: string;
  /** A missing value: shown at its field only once the step has been checked. */
  untilChecked?: boolean;
}

interface WakeupDraft {
  key: string;
  kind: TriggerKind;
  name: string;
  forms: TriggerForms;
}

export { botIdFrom };

export function botOwnedProfileDocument({
  profileId,
  displayName,
  config,
  baseInstructions,
  metadata,
}: {
  profileId: string;
  displayName: string;
  config?: Record<string, unknown>;
  baseInstructions: string;
  metadata?: Record<string, string>;
}): ProfileDocument {
  return {
    profileId,
    displayName,
    description: `Setup of bot ${profileId}`,
    ...(config ? { config } : {}),
    ...(baseInstructions.trim() ? { instructions: { type: "text", text: baseInstructions } } : {}),
    ...(metadata ? { metadata } : {}),
  };
}

export function uniqueTriggerName(base: string, taken: string[]): string {
  if (!taken.includes(base)) return base;
  let index = 2;
  while (taken.includes(`${base}-${index}`)) index += 1;
  return `${base}-${index}`;
}

/** Plain words for a trigger still being drafted, from its form. */
export function wakeupSummary(draft: WakeupDraft): string {
  return triggerDraftSummary(draft.kind, draft.forms);
}

/** What a template comes with, in a few words: its triggers, then its capabilities. */
export function templateHighlights(template: BotTemplate): string[] {
  const wakeups = template.triggers.map((trigger) => {
    switch (trigger.kind) {
      case "schedule":
        return describeCron(trigger.cron, trigger.timezone === "UTC" ? null : trigger.timezone);
      case "webhook":
        return trigger.preset === "github" ? "GitHub events" : "Webhook";
      case "bot":
        return "Other bots";
    }
  });
  return [...wakeups, ...capabilitySummary({ features: template.features })];
}

export function BotCreateDialog({
  universeId,
  handle,
  open,
  onOpenChange,
}: {
  universeId: string;
  handle: string;
  open: boolean;
  onOpenChange: (open: boolean) => void;
}) {
  const permissions = useActionPermissions(universeId);
  if (!permissions.can("createBot")) return null;
  return <Wizard universeId={universeId} handle={handle} open={open} onOpenChange={onOpenChange} />;
}

function Wizard({
  universeId,
  handle,
  open,
  onOpenChange,
}: {
  universeId: string;
  handle: string;
  open: boolean;
  onOpenChange: (open: boolean) => void;
}) {
  const permissions = useActionPermissions(universeId);
  const navigate = useNavigate();
  const queryClient = useQueryClient();
  const [step, setStep] = useState<Step>("job");
  const [templateId, setTemplateId] = useState("blank");
  // The last name a template suggested: a person's own name is never
  // overwritten, a suggestion is replaced by the next template's.
  const [suggestedName, setSuggestedName] = useState<string | null>(null);
  const [displayName, setDisplayName] = useState("");
  const [botId, setBotId] = useState("");
  const [idTouched, setIdTouched] = useState(false);
  const [description, setDescription] = useState("");
  const [brief, setBrief] = useState("");
  const [wakeups, setWakeups] = useState<WakeupDraft[]>([]);
  const [openWakeup, setOpenWakeup] = useState<string | null>(null);
  const [setupMode, setSetupMode] = useState<"own" | "shared">("own");
  const [sharedProfileId, setSharedProfileId] = useState("");
  const [config, setConfig] = useState<Record<string, unknown> | undefined>(undefined);
  const [configError, setConfigError] = useState<string | null>(null);
  const [baseInstructions, setBaseInstructions] = useState("");
  const [metadata, setMetadata] = useState<Record<string, string> | undefined>();
  const [runsPerDay, setRunsPerDay] = useState("50");
  const runLimit = runsPerDay.trim() ? parseNumberDraft(runsPerDay) : null;
  const [selfConfig, setSelfConfig] = useState(true);
  const [emit, setEmit] = useState(false);
  // The inbox is a trigger draft like any other, but it is driven from the
  // "Other bots" block, not the trigger picker, so send and receive sit together.
  const inboxDraft = wakeups.find((draft) => draft.kind === "bot");
  const inboxMode: "off" | "any" | "selected" = !inboxDraft
    ? "off"
    : inboxDraft.forms.inbox.fromMode === "any"
      ? "any"
      : "selected";
  const inboxIds = inboxDraft?.forms.inbox.fromBotIds ?? [];
  const setInbox = (mode: "off" | "any" | "selected", ids: string[] = inboxIds) => {
    setWakeups((current) => {
      const without = current.filter((draft) => draft.kind !== "bot");
      if (mode === "off") return without;
      const existing = current.find((draft) => draft.kind === "bot");
      const forms = existing?.forms ?? defaultTriggerForms();
      const draft: WakeupDraft = {
        key: existing?.key ?? crypto.randomUUID(),
        kind: "bot",
        name:
          existing?.name ??
          uniqueTriggerName(
            "inbox",
            without.map((entry) => entry.name),
          ),
        forms: {
          ...forms,
          inbox: {
            ...forms.inbox,
            fromMode: mode === "any" ? "any" : "selected",
            fromBotIds: ids,
          },
        },
      };
      return [...without, draft];
    });
  };
  const visibleWakeups = wakeups.filter((draft) => draft.kind !== "bot");

  const profiles = useQuery({
    queryKey: ["profiles", universeId],
    queryFn: () => api<ProfileSummary[]>("GET", `/api/ui/universes/${universeId}/profiles`),
  });
  const bots = useQuery({
    queryKey: ["bots", universeId],
    queryFn: () => api<BotListResponse>("GET", `/api/ui/universes/${universeId}/bots`),
  });
  const options = useSessionConfigEditorOptions(universeId, step === "profile" || step === "wakeups");
  const sharedProfile = useQuery({
    queryKey: ["profile", universeId, sharedProfileId],
    queryFn: () => api<ProfileDocument>("GET", `/api/ui/universes/${universeId}/profiles/${sharedProfileId}`),
    enabled: step === "profile" && setupMode === "shared" && Boolean(sharedProfileId),
  });
  const defaultEnvironmentId = defaultEnvironmentAttachment(config)?.environmentId;

  const env: BotEnvStatus =
    setupMode === "shared"
      ? { kind: "unknown" }
      : defaultEnvironmentId
        ? { kind: "existing", environmentId: defaultEnvironmentId }
        : { kind: "none" };

  const applyTemplate = (template: BotTemplate) => {
    setTemplateId(template.id);
    // A suggested name is replaced by the next template's, and Blank clears
    // it — a name the person typed themselves is never touched.
    if (displayName.trim() === "" || displayName === suggestedName) {
      setDisplayName(template.suggestedName ?? "");
      if (!idTouched) setBotId(template.suggestedName ? botIdFrom(template.suggestedName) : "");
    }
    setSuggestedName(template.suggestedName);
    setBrief(template.brief);
    setConfig(Object.keys(template.features).length > 0 ? { features: structuredClone(template.features) } : undefined);
    setRunsPerDay(template.runsPerDay === null ? "" : String(template.runsPerDay));
    setSelfConfig(template.selfConfig);
    setEmit(template.emit);
    const drafts: WakeupDraft[] = [];
    for (const trigger of template.triggers) {
      const forms = defaultTriggerForms();
      if (trigger.kind === "schedule") {
        forms.schedule = {
          ...forms.schedule,
          once: false,
          cron: trigger.cron,
          timezone: trigger.timezone,
          summary: trigger.summary,
        };
      } else if (trigger.kind === "webhook") {
        forms.webhook = {
          ...forms.webhook,
          preset: trigger.preset === "github",
          routePolicy: trigger.perKey ? "perKey" : "bot",
          ...(trigger.filter ? { filter: trigger.filter } : {}),
        };
      }
      drafts.push({
        key: crypto.randomUUID(),
        kind: trigger.kind,
        name: trigger.name,
        forms,
      });
    }
    setWakeups(drafts);
    setOpenWakeup(null);
  };

  const idInvalid = botId.trim().length > 0 && !NAME_PATTERN.test(botId.trim());
  const idTaken = (bots.data?.bots ?? []).some((bot) => bot.botId === botId.trim());
  const profileTaken =
    setupMode === "own" && (profiles.data?.some((profile) => profile.profileId === botId.trim()) ?? false);
  const wakeupProblems = wakeups.map((draft) => ({
    key: draft.key,
    problem:
      !draft.name.trim() || !NAME_PATTERN.test(draft.name.trim())
        ? "Give it a name in lowercase letters, numbers, and dashes."
        : wakeups.filter((other) => other.name.trim() === draft.name.trim()).length > 1
          ? "Two triggers share this name."
          : triggerFormProblem(draft.kind, draft.forms, env),
  }));
  const setupProblem =
    setupMode === "own"
      ? configError ?? setupResourceFeatureError({ config })
      : null;
  const problems: Problem[] = [
    ...(botId.trim()
      ? []
      : [{ step: "job" as const, field: "new-bot-name", text: "Give the bot a name.", untilChecked: true }]),
    ...(idInvalid
      ? [{ step: "job" as const, field: "new-bot-id", text: "Use lowercase letters, numbers, and dashes in the id." }]
      : []),
    ...(idTaken ? [{ step: "job" as const, field: "new-bot-id", text: `A bot named ${botId.trim()} already exists.` }] : []),
    ...wakeups.flatMap((draft): Problem[] => {
      const problem = wakeupProblems.find((entry) => entry.key === draft.key)?.problem;
      if (!problem) return [];
      // The inbox is set up under "Other bots", so its problem shows there.
      return draft.kind === "bot"
        ? [{ step: "bots", field: "new-bot-inbox", text: problem, untilChecked: true }]
        : [{
            step: "wakeups",
            field: `wakeup-${draft.key}-name`,
            trigger: draft.key,
            text: `${draft.name.trim() ? `Trigger ${draft.name.trim()}` : "A trigger"}: ${problem}`,
          }];
    }),
    ...(profileTaken
      ? [{
          step: "profile" as const,
          field: "new-bot-profile-taken",
          text: `A profile named ${botId.trim()} already exists. Use it as a shared profile, or rename the bot.`,
        }]
      : []),
    ...(setupProblem ? [{ step: "profile" as const, field: "new-bot-profile-error", text: setupProblem }] : []),
    ...(setupMode === "shared" && !sharedProfileId
      ? [{
          step: "profile" as const,
          field: "new-bot-shared-profile",
          text: "Pick the shared profile this bot applies.",
          untilChecked: true,
        }]
      : []),
    ...(runLimit !== null && !(runLimit >= 1)
      ? [{ step: "guardrails" as const, field: "new-bot-runs", text: "The daily run limit is at least 1." }]
      : runLimit !== null && !Number.isSafeInteger(runLimit)
      ? [{ step: "guardrails" as const, field: "new-bot-runs", text: "The daily run limit must be a whole number." }]
      : []),
  ];
  // Steps the person has left or tried to leave. A missing value is only
  // pointed out once its step is checked, so a fresh wizard is not all red.
  const [checked, setChecked] = useState<ReadonlySet<Step>>(() => new Set());
  const shown = (problem: Problem) => !problem.untilChecked || checked.has(problem.step);
  const fieldProblem = (field: string) => problems.find((problem) => problem.field === field && shown(problem))?.text;
  const [focusRequest, setFocusRequest] = useState<{ field: string } | null>(null);
  useEffect(() => {
    if (!focusRequest) return;
    const target = document.getElementById(focusRequest.field);
    target?.scrollIntoView?.({ block: "center" });
    target?.focus({ preventScroll: true });
  }, [focusRequest]);

  const dialogWarp = useDialogWarp(open);
  const create = useMutation({
    mutationFn: async () => {
      if (!permissions.can("createBot") || (setupMode === "own" && !permissions.can("createProfile"))) {
        throw new Error("You do not have permission to create this bot setup.");
      }
      const id = botId.trim();
      let profileId = sharedProfileId;
      if (setupMode === "own") {
        profileId = id;
        await api(
          "PUT",
          `/api/ui/universes/${universeId}/profiles/${encodeURIComponent(profileId)}`,
          botOwnedProfileDocument({
            profileId,
            displayName: displayName.trim() || id,
            config,
            baseInstructions,
            metadata,
          }),
        );
      }
      try {
        const { bot } = await api<BotCreateResponse>("POST", `/api/ui/universes/${universeId}/bots`, {
          bot: {
            botId: id,
            ...(displayName.trim() ? { displayName: displayName.trim() } : {}),
            ...(description.trim() ? { description: description.trim() } : {}),
            profileId,
            ...(brief.trim() ? { brief: brief.trim() } : {}),
            ...(runLimit !== null ? { runsPerDay: runLimit } : {}),
            selfConfig,
            emit,
          },
          triggers: wakeups.map((draft) => triggerCreateBody(draft.kind, draft.name.trim(), draft.forms)),
        });
        return bot;
      } catch (error) {
        if (setupMode === "own") {
          await api("DELETE", `/api/ui/universes/${universeId}/profiles/${encodeURIComponent(profileId)}`).catch(
            () => undefined,
          );
        }
        throw error;
      }
    },
    onSuccess: async (bot) => {
      await Promise.all([
        queryClient.invalidateQueries({ queryKey: ["bots", universeId] }),
        queryClient.invalidateQueries({ queryKey: ["profiles", universeId] }),
      ]);
      // Opening the bot closes the dialog: once the warp has played out.
      dialogWarp.afterWarp(() => navigate(`/u/${handle}/bots/${bot.botId}`, { state: { introduce: true } }));
    },
    // Called off: the dialog comes back with the error.
    onError: () => dialogWarp.cancel(),
  });

  const stepIndex = STEPS.findIndex((entry) => entry.id === step);
  const lastStep = STEPS[STEPS.length - 1]!.id;
  // Leaving a step checks it; reaching the last step checks them all, since
  // it lists every remaining problem anyway.
  const goTo = (target: Step) => {
    setChecked((current) => new Set([...current, step, ...(target === lastStep ? STEPS.map((entry) => entry.id) : [])]));
    setStep(target);
  };
  /** Opens a problem's step (and trigger draft) and brings its field into view. */
  const reveal = ({ step: target, field, trigger }: Pick<Problem, "step" | "field" | "trigger">) => {
    setChecked((current) => new Set([...current, target]));
    setStep(target);
    if (trigger) setOpenWakeup(trigger);
    setFocusRequest({ field });
  };
  const next = () => {
    const blocking = problems.find((problem) => problem.step === step);
    if (blocking) reveal(blocking);
    else goTo(STEPS[Math.min(stepIndex + 1, STEPS.length - 1)]!.id);
  };
  const back = () => goTo(STEPS[Math.max(stepIndex - 1, 0)]!.id);
  const label = displayName.trim() || botId.trim() || "your bot";

  const addWakeup = (kind: TriggerKind, pick?: { pollSource: "http" | "exec" }) => {
    const forms = defaultTriggerForms();
    if (kind === "poll") {
      forms.poll = {
        ...defaultPollForm,
        sourceKind: pick?.pollSource ?? "http",
        environmentId: pick?.pollSource === "exec" && env.kind === "existing" ? env.environmentId : "",
      };
    }
    const draft: WakeupDraft = {
      key: crypto.randomUUID(),
      kind,
      name: uniqueTriggerName(
        defaultTriggerName(kind, pick?.pollSource),
        wakeups.map((entry) => entry.name),
      ),
      forms,
    };
    setWakeups((current) => [...current, draft]);
    setOpenWakeup(draft.key);
  };
  const updateWakeup = (key: string, mutate: (draft: WakeupDraft) => WakeupDraft) =>
    setWakeups((current) => current.map((draft) => (draft.key === key ? mutate(draft) : draft)));

  return (
    <BotEditorDialog
      open={open}
      onOpenChange={onOpenChange}
      starscape
      warp={dialogWarp.warp}
      icon={
        <BotAvatar
          botId={botId.trim() || "new-bot"}
          size={30}
          // Without an id yet, a muted face.
          color={botId.trim() ? undefined : "var(--muted-foreground)"}
        />
      }
      title="New bot"
      description="Define its job, triggers, session profile, collaborators, and guardrails."
      contentClassName="sm:max-w-4xl"
    >
      <div className="flex min-h-0 min-w-0 flex-1 flex-col">
        <ProgressSteps
          steps={STEPS}
          current={step}
          onSelect={goTo}
          canSelect={() => true}
          invalid={(entry) => checked.has(entry.id) && problems.some((problem) => problem.step === entry.id)}
          label="Bot creation progress"
        />
        <main className="min-h-0 min-w-0 flex-1 overflow-x-hidden overflow-y-auto overscroll-contain">
          <div className="grid w-full min-w-0 content-start gap-6 px-5 py-6 md:px-6">
            {step === "job" && (
              <section className="grid min-w-0 gap-5">
                <header className="grid gap-1">
                  <h1 className="text-xl font-semibold tracking-tight">What is this bot's job?</h1>
                  <p className="text-sm text-muted-foreground">
                    Start from a template or from scratch; everything stays editable later.
                  </p>
                </header>
                <div className="grid gap-3 sm:grid-cols-2 lg:grid-cols-3">
                  {BOT_TEMPLATES.map((template) => (
                    <TemplateCard
                      key={template.id}
                      template={template}
                      selected={templateId === template.id}
                      onSelect={() => applyTemplate(template)}
                    />
                  ))}
                </div>
                <div className="grid gap-4 sm:grid-cols-2">
                  <Field>
                    <FieldLabel htmlFor="new-bot-name">Name</FieldLabel>
                    <Input
                      id="new-bot-name"
                      value={displayName}
                      onChange={(event) => {
                        setDisplayName(event.target.value);
                        if (!idTouched) setBotId(event.target.value ? botIdFrom(event.target.value) : "");
                      }}
                      placeholder="Triage"
                      autoFocus
                      aria-invalid={fieldProblem("new-bot-name") ? true : undefined}
                    />
                    <FieldError>{fieldProblem("new-bot-name")}</FieldError>
                  </Field>
                  <Field>
                    <FieldLabel htmlFor="new-bot-id">Id</FieldLabel>
                    <Input
                      id="new-bot-id"
                      value={botId}
                      onChange={(event) => {
                        setBotId(event.target.value);
                        setIdTouched(event.target.value.length > 0);
                      }}
                      placeholder="triage"
                      className="font-mono"
                      aria-invalid={idInvalid || idTaken || undefined}
                    />
                    {idTaken ? (
                      <FieldError>Taken by another bot.</FieldError>
                    ) : idInvalid ? (
                      <FieldError>Use lowercase letters, numbers, and dashes.</FieldError>
                    ) : (
                      <FieldDescription>What other bots, briefs, and URLs use — it cannot change later.</FieldDescription>
                    )}
                  </Field>
                </div>
                <Field>
                  <FieldLabel htmlFor="new-bot-brief">Brief</FieldLabel>
                  <Textarea
                    id="new-bot-brief"
                    value={brief}
                    onChange={(event) => setBrief(event.target.value)}
                    rows={9}
                    placeholder="What this bot is for, how it should behave, what good work looks like. It reads this with every event."
                    className="leading-relaxed"
                  />
                </Field>
                <Field>
                  <FieldLabel htmlFor="new-bot-description">Description for other bots (optional)</FieldLabel>
                  <Input
                    id="new-bot-description"
                    value={description}
                    onChange={(event) => setDescription(event.target.value)}
                    placeholder="One line other bots read when deciding whether to message this bot."
                  />
                </Field>
              </section>
            )}

            {step === "wakeups" && (
              <section className="grid gap-5">
                <header className="grid gap-1">
                  <h1 className="text-xl font-semibold tracking-tight">When should {label} wake up?</h1>
                  <p className="text-sm text-muted-foreground">
                    Pick any that apply. You can always message it from Chat, and add more triggers later
                    {selfConfig ? " — or ask it to add them itself" : ""}.
                  </p>
                </header>
                <TriggerKindPicker env={env} onPick={addWakeup} exclude={["bot"]} />
                {visibleWakeups.length > 0 && (
                  <div className="grid gap-2">
                    {visibleWakeups.map((draft) => {
                      const problem = wakeupProblems.find((entry) => entry.key === draft.key)?.problem ?? null;
                      const open = openWakeup === draft.key;
                      return (
                        <TriggerFormCard
                          key={draft.key}
                          universeId={universeId}
                          botId={botId.trim() || "new-bot"}
                          bots={bots.data?.bots ?? []}
                          kind={draft.kind}
                          name={draft.name}
                          forms={draft.forms}
                          patch={(key, value) =>
                            updateWakeup(draft.key, (current) => ({
                              ...current,
                              forms: { ...current.forms, [key]: value },
                            }))
                          }
                          summary={wakeupSummary(draft)}
                          problem={problem}
                          open={open}
                          onOpenChange={(next) => setOpenWakeup(next ? draft.key : null)}
                          nameEditable
                          onNameChange={(name) =>
                            updateWakeup(draft.key, (current) => ({
                              ...current,
                              name,
                            }))
                          }
                          idPrefix={`wakeup-${draft.key}`}
                          actions={(
                            <Button
                              variant="ghost"
                              size="icon-sm"
                              aria-label="Remove trigger"
                              onClick={() =>
                                setWakeups((current) => current.filter((entry) => entry.key !== draft.key))
                              }
                            >
                              <DeleteIcon />
                            </Button>
                          )}
                        />
                      );
                    })}
                  </div>
                )}
              </section>
            )}

            {step === "bots" && (
              <section className="grid gap-5">
                <header className="grid gap-1">
                  <h1 className="text-xl font-semibold tracking-tight">Should {label} talk to other bots?</h1>
                  <p className="text-sm text-muted-foreground">
                    Bots in this universe can message each other; every message is an event, and each side decides for
                    itself. Skip this if {label} works alone.
                  </p>
                </header>
                <div className="grid gap-2">
                  <div className="flex min-w-0 max-w-full items-center justify-between gap-3 rounded-md border p-3">
                    <Label htmlFor="new-bot-emit" className="min-w-0 text-sm">
                      Can message other bots
                      <span className="block text-xs font-normal text-muted-foreground">
                        Sees which bots accept it and addresses them by id; rate-capped. Turning this on also opens the
                        inbox — sending without listening is the rare case.
                      </span>
                    </Label>
                    <Switch
                      id="new-bot-emit"
                      checked={emit}
                      onCheckedChange={(checked) => {
                        setEmit(checked);
                        if (checked && inboxMode === "off") setInbox("any");
                      }}
                    />
                  </div>
                  <div className="grid min-w-0 max-w-full gap-2 rounded-md border p-3">
                    <div className="flex min-w-0 items-center justify-between gap-3">
                      <Label htmlFor="new-bot-inbox" className="min-w-0 text-sm">
                        Accepts messages from
                        <span className="block text-xs font-normal text-muted-foreground">
                          Which bots may address this one. Routing and batching remain editable in Bot settings.
                        </span>
                      </Label>
                      <Select
                        value={inboxMode}
                        onValueChange={(value) => value && setInbox(value as "off" | "any" | "selected")}
                      >
                        <SelectTrigger id="new-bot-inbox" size="sm" className="w-40 max-w-full shrink-0">
                          <SelectValue />
                        </SelectTrigger>
                        <SelectContent>
                          <SelectItem value="off">Nobody</SelectItem>
                          <SelectItem value="any">Any bot here</SelectItem>
                          <SelectItem value="selected">Only these bots</SelectItem>
                        </SelectContent>
                      </Select>
                    </div>
                    {inboxMode === "selected" && (
                      <BotMultiSelect
                        currentBotId={botId.trim() || "new-bot"}
                        bots={bots.data?.bots ?? []}
                        value={inboxIds}
                        onChange={(ids) => setInbox("selected", ids)}
                      />
                    )}
                    {fieldProblem("new-bot-inbox") && (
                      <p role="alert" className="text-xs text-destructive">{fieldProblem("new-bot-inbox")}</p>
                    )}
                  </div>
                </div>
              </section>
            )}

            {step === "profile" && (
              <section className="grid gap-5">
                <header className="grid gap-1">
                  <h1 className="text-xl font-semibold tracking-tight">How should {label}&apos;s sessions run?</h1>
                  <p className="text-sm text-muted-foreground">
                    Choose the instructions, model, tools, environment, and metadata saved in its session profile. Its
                    conversations are kept until someone deletes them.
                  </p>
                </header>
                <ProviderReadinessBanner universeId={universeId} handle={handle}
                  model={modelFromConfig(setupMode === "own" ? config : sharedProfile.data?.config) ?? undefined}
                  enabled={setupMode === "own" || Boolean(sharedProfile.data)} />
                <div className="grid gap-2 sm:grid-cols-2">
                  <SetupModeChoice
                    active={setupMode === "own"}
                    title="Its own profile"
                    description="A session profile named after the bot; edit it from Bot settings."
                    onClick={() => setSetupMode("own")}
                  />
                  <SetupModeChoice
                    active={setupMode === "shared"}
                    title="A shared profile"
                    description="Apply an existing profile; changes to it reach every bot that uses it."
                    onClick={() => setSetupMode("shared")}
                  />
                </div>
                {profileTaken && (
                  <p id="new-bot-profile-taken" role="alert" className="text-sm text-destructive">
                    A profile named <span className="font-mono">{botId.trim()}</span> already exists. Use it as a
                    shared profile, or{" "}
                    <button
                      type="button"
                      className="font-medium underline underline-offset-4"
                      onClick={() => reveal({ step: "job", field: "new-bot-id" })}
                    >
                      rename the bot on Job
                    </button>
                    .
                  </p>
                )}
                {setupMode === "shared" ? (
                  <Field>
                    <FieldLabel htmlFor="new-bot-shared-profile">Profile</FieldLabel>
                    <Select value={sharedProfileId} onValueChange={(value) => value && setSharedProfileId(value)}>
                      <SelectTrigger
                        id="new-bot-shared-profile"
                        className="w-full sm:w-80"
                        aria-invalid={!profiles.isLoading && fieldProblem("new-bot-shared-profile") ? true : undefined}
                      >
                        <SelectValue placeholder="Select a profile" />
                      </SelectTrigger>
                      <SelectContent>
                        {profiles.data?.map((profile) => (
                          <SelectItem key={profile.profileId} value={profile.profileId}>
                            {profile.displayName ?? profile.profileId}
                          </SelectItem>
                        ))}
                      </SelectContent>
                    </Select>
                    {profiles.isLoading ? (
                      <FieldDescription>Loading profiles…</FieldDescription>
                    ) : (
                      <FieldError>{fieldProblem("new-bot-shared-profile")}</FieldError>
                    )}
                    {profiles.data?.length === 0 && (
                      <FieldDescription>No profiles yet — give the bot its own setup instead.</FieldDescription>
                    )}
                  </Field>
                ) : (
                  <>
                    <Field>
                      <FieldLabel htmlFor="new-bot-base-instructions">Base instructions</FieldLabel>
                      <Textarea
                        id="new-bot-base-instructions"
                        value={baseInstructions}
                        onChange={(event) => setBaseInstructions(event.target.value)}
                        rows={4}
                        placeholder="Usually empty: the brief already describes the bot's job. Use this for a system prompt its session profile should carry."
                      />
                    </Field>
                    <SessionConfigEditor
                      value={config}
                      mcpServers={options.mcpServers}
                      workspaces={options.workspaces}
                      workspacesLoading={options.workspacesLoading}
                      models={options.models}
                      apiKinds={options.apiKinds}
                      defaultModelLabel={options.defaultModelLabel}
                      defaultModel={options.defaultModel}
                      profiles={options.profiles}
                      environments={options.environments}
                      mcpToolDiscovery={options.mcpToolDiscovery}
                      metadataSetup={<MetadataMapEditor value={metadata} onChange={setMetadata} />}
                      metadataDescription="Defaults copied to every session this bot creates. Metadata helps with filtering and does not affect runtime behavior."
                      onValidityChange={setConfigError}
                      onChange={(next) => setConfig(next as Record<string, unknown> | undefined)}
                    />
                    {setupProblem && (
                      <p id="new-bot-profile-error" role="alert" className="text-sm text-destructive">
                        {setupProblem}
                      </p>
                    )}
                  </>
                )}
              </section>
            )}

            {step === "guardrails" && (
              <section className="grid gap-5">
                <header className="grid gap-1">
                  <h1 className="text-xl font-semibold tracking-tight">Limits and permissions</h1>
                  <p className="text-sm text-muted-foreground">
                    Sensible defaults; all of it remains editable under Bot settings.
                  </p>
                </header>
                <Field className="sm:w-64">
                  <FieldLabel htmlFor="new-bot-runs">Daily run limit</FieldLabel>
                  <NumberInput
                    id="new-bot-runs"
                    integer
                    min={1}
                    value={runsPerDay}
                    onDraftChange={setRunsPerDay}
                    placeholder="No limit"
                    aria-invalid={fieldProblem("new-bot-runs") ? true : undefined}
                  />
                  {fieldProblem("new-bot-runs") ? (
                    <FieldError>{fieldProblem("new-bot-runs")}</FieldError>
                  ) : (
                    <FieldDescription>
                      Runs and sub-agents count; events beyond it wait for the next UTC day.
                    </FieldDescription>
                  )}
                </Field>
                <div className="grid gap-2">
                  <div className="flex min-w-0 max-w-full items-center justify-between gap-3 rounded-md border p-3">
                    <Label htmlFor="new-bot-self-config" className="min-w-0 text-sm">
                      Can change its own brief and triggers
                      <span className="block text-xs font-normal text-muted-foreground">
                        Ask it in Chat to add a schedule or rewrite its job. Off: it can only look.
                      </span>
                    </Label>
                    <Switch id="new-bot-self-config" checked={selfConfig} onCheckedChange={setSelfConfig} />
                  </div>
                </div>
                {problems.length > 0 && (
                  <div
                    role="region"
                    aria-labelledby="new-bot-problems"
                    className="grid min-w-0 gap-2 rounded-md border border-amber-500/60 p-3"
                  >
                    <p id="new-bot-problems" className="text-sm font-medium text-amber-700 dark:text-amber-400">
                      {problems.length === 1 ? "1 item needs" : `${problems.length} items need`} attention before
                      creating {label}
                    </p>
                    <ul className="grid gap-1.5 text-sm">
                      {problems.map((problem) => (
                        <li key={`${problem.field}:${problem.text}`} className="min-w-0 wrap-anywhere">
                          <button
                            type="button"
                            className="font-medium underline underline-offset-4"
                            onClick={() => reveal(problem)}
                          >
                            {STEPS.find((entry) => entry.id === problem.step)!.label}
                          </button>
                          <span className="text-muted-foreground"> · </span>
                          {problem.text}
                        </li>
                      ))}
                    </ul>
                  </div>
                )}
              </section>
            )}
          </div>
        </main>
        <div className="flex shrink-0 items-center gap-3 border-t bg-popover px-5 py-3">
          <Button className="shrink-0" variant="outline" onClick={back} disabled={stepIndex === 0}>
            Back
          </Button>
          <div className="min-w-0 flex-1 truncate text-center text-xs">
            {create.error ? <span className="text-destructive">{create.error.message}</span> : null}
          </div>
          {stepIndex < STEPS.length - 1 ? (
            <Button className="shrink-0" onClick={next}>
              <span className="sm:hidden">Next</span>
              <span className="hidden sm:inline">Next: {STEPS[stepIndex + 1]!.label}</span>
            </Button>
          ) : (
            <Button
              className="shrink-0"
              onClick={() => {
                // Creating sends the dialog off to warp meanwhile.
                dialogWarp.start();
                create.mutate();
              }}
              disabled={!permissions.can("createBot") || (setupMode === "own" && !permissions.can("createProfile")) || create.isPending || problems.length > 0}
            >
              {create.isPending ? "Creating…" : "Create bot"}
            </Button>
          )}
        </div>
      </div>
    </BotEditorDialog>
  );
}

/**
 * A template is a colleague you could hire, so its card carries a face and a
 * line of what it comes with — heavier than the option cards further on,
 * without shouting.
 */
function TemplateCard({
  template,
  selected,
  onSelect,
}: {
  template: BotTemplate;
  selected: boolean;
  onSelect: () => void;
}) {
  const blank = template.id === "blank";
  const highlights = templateHighlights(template);
  // The face is the bot's, not the template's: colour it by the id the bot
  // will get, so it does not change the moment the bot exists.
  const faceId = template.suggestedName ? botIdFrom(template.suggestedName) : "new-bot";
  return (
    <button
      type="button"
      onClick={onSelect}
      aria-pressed={selected}
      className={cn(
        "grid min-h-32 min-w-0 max-w-full content-start gap-2.5 rounded-xl border bg-card p-4 text-left shadow-sm transition-all",
        "hover:-translate-y-0.5 hover:shadow-md motion-reduce:transition-none motion-reduce:hover:translate-y-0",
        selected ? "border-primary ring-2 ring-primary/40" : "border-border",
      )}
    >
      <span className="flex min-w-0 items-center gap-3">
        <BotAvatar
          botId={faceId}
          size={30}
          color={blank ? "var(--muted-foreground)" : botColor(faceId)}
        />
        <span className="grid min-w-0 gap-0.5">
          <span className="truncate text-sm font-semibold">{template.name}</span>
          {template.suggestedName && (
            <span className="truncate text-[11px] text-muted-foreground">
              named {template.suggestedName} · <span className="font-mono">{botIdFrom(template.suggestedName)}</span>
            </span>
          )}
        </span>
      </span>
      <span className="text-xs leading-relaxed text-muted-foreground wrap-anywhere">{template.description}</span>
      {highlights.length > 0 && (
        <span className="mt-auto flex flex-wrap gap-1 pt-1">
          {highlights.map((highlight) => (
            <span
              key={highlight}
              className="rounded-full border bg-background px-2 py-0.5 text-[10px] font-medium text-foreground/80"
            >
              {highlight}
            </span>
          ))}
        </span>
      )}
    </button>
  );
}

function SetupModeChoice({
  active,
  title,
  description,
  onClick,
}: {
  active: boolean;
  title: string;
  description: string;
  onClick: () => void;
}) {
  return (
    <button
      type="button"
      onClick={onClick}
      className={cn(
        "grid min-w-0 max-w-full content-start gap-1 rounded-lg border p-3 text-left transition-colors hover:bg-muted/40",
        active && "border-primary bg-primary/5",
      )}
    >
      <span className="text-sm font-medium">{title}</span>
      <span className="text-xs text-muted-foreground wrap-anywhere">{description}</span>
    </button>
  );
}
