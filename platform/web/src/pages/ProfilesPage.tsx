import { DropdownMenuWithHelp } from "@/components/ui/help-menu";
import { helpTarget } from "@/components/ui/help-target";
import { useEffect, useMemo, useRef, useState, type FormEvent, type ReactNode, type RefObject } from "react";
import { useDocumentTitle } from "@/lib/document-title";
import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { useNavigate, useParams, useSearchParams } from "react-router-dom";
import { slugify } from "@lightspeed-ai/platform-shared";
import { AddIcon, CopyIcon, DefaultIcon, DeleteIcon, FormViewIcon, HelpIcon, JsonViewIcon, MoreIcon, ProfileIcon, TemplateIcon } from "@/icons";
import {
  api,
  type ProfileDocument,
  type ProfileSummary,
} from "@/api";
import { ConfirmDialog } from "@/components/ui/confirm-dialog";
import { Button, useInButtonGroup } from "@/components/ui/button";
import {
  MetadataMapEditor,
} from "@/components/session/metadata-editor";
import { ProfileRetentionEditor } from "@/components/session/profile-retention-editor";
import { SessionConfigEditor } from "@/components/session/session-config-editor";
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
import { Textarea } from "@/components/ui/textarea";
import { SettingsDisclosure } from "@/components/ui/settings-disclosure";
import {
  Select,
  SelectContent,
  SelectItem,
  SelectTrigger,
  SelectValue,
} from "@/components/ui/select";
import { DetailPrompt, LoadingNote, UniverseNotFound } from "@/components/page";
import { useCreateParam } from "@/lib/create-param";
import { useSessionConfigEditorOptions } from "@/lib/sessions/editor-options";
import {
  resourceFeatureDisableReasons,
  setupResourceFeatureError,
} from "@/lib/sessions/resource-features";
import { useActiveUniverse } from "@/lib/universes";
import { resolveDefaultProfile, useDefaultSessionProfile } from "@/lib/sessions/default-profile";
import { cn } from "@/lib/utils";
import { useActionPermissions } from "@/lib/permissions";
import { DetailHeader } from "@/components/detail-header";
import {
  DropdownMenu,
  DropdownMenuCheckboxItem,
  DropdownMenuContent,
  DropdownMenuGroup,
  DropdownMenuItem,
  DropdownMenuLabel,
  DropdownMenuSeparator,
  DropdownMenuSub,
  DropdownMenuSubContent,
  DropdownMenuSubTrigger,
  DropdownMenuTrigger,
} from "@/components/ui/dropdown-menu";
import { WithTooltip } from "@/components/ui/tooltip";
import { MetaToolbar } from "@/components/meta-toolbar";
import { ListPane, ListPaneBody, ListPaneHeader, ListPaneState, ListRow, ListRowLine } from "@/components/list-pane";
import { ownerName, ownerSource, useTemplateOwnership } from "@/lib/templates";
import { TemplateOwnedNote } from "@/components/templates/template-owner";

/// Structured profile editor. Pane = profile list; detail = sectioned form
/// with a reusable SessionConfig editor and a permanent Edit-as-JSON tab.
/// Saves keep the profiles/put +
/// expectedRevision flow — a stale editor gets a 409, not a clobber.
export function ProfilesPage() {
  const { universe, handle, isLoading } = useActiveUniverse();
  const { profileId } = useParams<{ profileId: string }>();
  const canCreate = useActionPermissions(universe?.id).can("createProfile");
  const [, setCreateOpen] = useCreateParam("profile");

  if (isLoading) {
    return <LoadingNote />;
  }
  if (!universe || !universe.role) {
    return (
      <div className="p-6">
        <UniverseNotFound handle={handle} />
      </div>
    );
  }

  return (
    <div className="flex min-h-0 min-w-0 flex-1">
      <ListPane detailOpen={Boolean(profileId)}>
        <ProfilePane universeId={universe.id} handle={handle!} activeId={profileId} />
      </ListPane>
      <div
        className={cn("min-w-0 flex-1 flex-col", profileId ? "flex" : "hidden md:flex")}
      >
        {profileId ? (
          <ProfileEditor
            key={profileId}
            universeId={universe.id}
            handle={handle!}
            profileId={profileId}
          />
        ) : (
          <DetailPrompt
            icon={<ProfileIcon className="size-10 text-muted-foreground/60" />}
            create={canCreate ? { label: "New profile", onClick: () => setCreateOpen(true) } : undefined}
          >
            Pick a profile{canCreate ? ", or create one" : ""}.
          </DetailPrompt>
        )}
      </div>
    </div>
  );
}

function ProfilePane({
  universeId,
  handle,
  activeId,
}: {
  universeId: string;
  handle: string;
  activeId: string | undefined;
}) {
  const profiles = useQuery({
    queryKey: ["profiles", universeId],
    queryFn: () => api<ProfileSummary[]>("GET", `/api/ui/universes/${universeId}/profiles`),
  });
  const permissions = useActionPermissions(universeId);
  const canCreate = permissions.can("createProfile");
  const [createOpen, setCreateOpen] = useCreateParam("profile");
  // `?new=profile&from=<id>` opens the dialog copying that profile.
  const [searchParams, setSearchParams] = useSearchParams();
  const copyFrom = createOpen ? searchParams.get("from") ?? "" : "";
  const changeCreateOpen = (open: boolean) => {
    if (open || !searchParams.has("from")) return setCreateOpen(open);
    const params = new URLSearchParams(searchParams);
    params.delete("new");
    params.delete("from");
    setSearchParams(params, { replace: true });
  };
  const ownership = useTemplateOwnership(universeId);
  const { universe } = useActiveUniverse();
  const { universeDefault, personal } = useDefaultSessionProfile(universe);
  const known = profiles.data?.map((profile) => profile.profileId);
  const defaultProfileId = resolveDefaultProfile(universeDefault, personal, known).profileId;

  return (
    <>
      <ListPaneHeader
        title="Profiles"
        count={profiles.data?.length}
        actions={canCreate && (
          <Button variant="ghost" size="icon-sm" onClick={() => setCreateOpen(true)} aria-label="New profile">
            <AddIcon />
          </Button>
        )}
      />
      <ListPaneBody>
        <ListPaneState
          loading={profiles.isLoading}
          error={profiles.error}
          hasData={Boolean(profiles.data)}
          empty={profiles.data?.length === 0 && "No profiles yet."}
        />
        <ul>
          {profiles.data?.map((profile) => {
            const owner = ownership.owner("profile", profile.profileId);
            return (
            <ListRow
              key={profile.profileId}
              to={`/u/${handle}/profiles/${profile.profileId}`}
              active={profile.profileId === activeId}
              title={profile.displayName ?? profile.profileId}
              badges={(profile.profileId === defaultProfileId || !permissions.can("manageProfile")) && (
                <>
                  {profile.profileId === defaultProfileId && (
                    <span className="shrink-0 text-xs text-muted-foreground" title="New sessions start from this profile">Default</span>
                  )}
                  {!permissions.can("manageProfile") && (
                    <span className="shrink-0 text-xs text-muted-foreground">Read only</span>
                  )}
                </>
              )}
              meta={`r${profile.revision}`}
              // A mark, not a line: the list stays as calm with templates
              // installed as without. The tooltip names the template.
              marks={owner ? [{
                key: "managed", label: `Managed by ${ownerName(owner)}`, icon: TemplateIcon, text: "Managed",
                tooltip: `Managed by ${ownerName(owner)}; change it in ${ownerSource(owner)}`,
              }] : undefined}
            >
              <ListRowLine>{profile.description ?? profile.profileId}</ListRowLine>
            </ListRow>
            );
          })}
        </ul>
      </ListPaneBody>
      {canCreate && (
        <NewProfileDialog
          key={copyFrom}
          universeId={universeId}
          handle={handle}
          profiles={profiles.data ?? []}
          source={copyFrom}
          open={createOpen}
          onOpenChange={changeCreateOpen}
        />
      )}
    </>
  );
}

function ProfileEditor({
  universeId,
  handle,
  profileId,
}: {
  universeId: string;
  handle: string;
  profileId: string;
}) {
  const permissions = useActionPermissions(universeId);
  const owner = useTemplateOwnership(universeId).owner("profile", profileId);
  // A profile a template manages is changed in the template; to vary it,
  // someone copies it under a new id.
  const manage = permissions.can("manageProfile") && !owner;
  const canCopy = permissions.can("createProfile");
  const { universe } = useActiveUniverse();
  const profileDefaults = useDefaultSessionProfile(universe);
  const scope = useRef<HTMLDivElement>(null);
  const [, setSearchParams] = useSearchParams();
  const queryClient = useQueryClient();
  const navigate = useNavigate();
  const doc = useQuery({
    queryKey: ["profile", universeId, profileId],
    queryFn: () =>
      api<ProfileDocument>("GET", `/api/ui/universes/${universeId}/profiles/${profileId}`),
    staleTime: 0,
  });

  const [original, setOriginal] = useState<ProfileDocument | null>(null);
  const [draft, setDraft] = useState<ProfileDocument | null>(null);
  const [tab, setTab] = useState<"form" | "json">("form");
  const [deleteOpen, setDeleteOpen] = useState(false);
  const [jsonText, setJsonText] = useState("");
  const [configError, setConfigError] = useState<string | null>(null);
  const [retentionError, setRetentionError] = useState<string | null>(null);
  const [error, setError] = useState<string | null>(null);

  // Re-sync on every (re)load — including the refetch after a save, which
  // brings the new revision. The active tab is deliberately left alone.
  useEffect(() => {
    if (doc.data) {
      const { createdAtMs, updatedAtMs, ...editable } = doc.data;
      setOriginal(editable as ProfileDocument);
      setDraft(structuredClone(editable) as ProfileDocument);
      setJsonText(JSON.stringify(editable, null, 2));
      setConfigError(null);
      setRetentionError(null);
      setError(null);
    }
  }, [doc.data]);

  const mutate = (fn: (d: ProfileDocument) => void) => {
    if (!manage) return;
    setDraft((prev) => {
      if (!prev) return prev;
      const next = structuredClone(prev);
      fn(next);
      return next;
    });
  };

  const dirty = useMemo(() => {
    if (!draft || !original) return false;
    if (tab === "json") return jsonText !== JSON.stringify(draft, null, 2);
    return JSON.stringify(draft) !== JSON.stringify(original);
  }, [draft, original, tab, jsonText]);

  const save = useMutation({
    mutationFn: async (document: ProfileDocument) => {
      if (!manage) throw new Error("You do not have permission to edit this profile.");
      // The core reconciles bots applying this profile onto the new
      // revision on its own.
      await api("PUT", `/api/ui/universes/${universeId}/profiles/${profileId}`, document);
    },
    onSuccess: () => {
      setError(null);
      void queryClient.invalidateQueries({ queryKey: ["profiles", universeId] });
      void queryClient.invalidateQueries({ queryKey: ["profile", universeId, profileId] });
    },
    onError: (err) => setError(err.message),
  });

  const remove = useMutation({
    mutationFn: () => {
      if (!manage) throw new Error("You do not have permission to delete this profile.");
      return api("DELETE", `/api/ui/universes/${universeId}/profiles/${profileId}`);
    },
    onSuccess: () => {
      void queryClient.invalidateQueries({ queryKey: ["profiles", universeId] });
      navigate(`/u/${handle}/profiles`);
    },
  });

  const submit = () => {
    if (!manage) return;
    setError(null);
    let document = draft;
    if (tab === "json") {
      try {
        document = JSON.parse(jsonText) as ProfileDocument;
      } catch (parseError) {
        setError(`invalid JSON: ${(parseError as Error).message}`);
        return;
      }
      if (document.profileId !== profileId) {
        setError("profileId cannot be changed — create a new profile instead");
        return;
      }
      setDraft(document);
    } else if (configError || retentionError) {
      setError(configError ? `Config: ${configError}` : `Retention: ${retentionError}`);
      return;
    }
    if (document) {
      const resourceError = setupResourceFeatureError(document);
      if (resourceError) {
        setError(resourceError);
        return;
      }
      save.mutate(document);
    }
  };

  const switchTab = (next: "form" | "json") => {
    if (next === tab || !draft) return;
    if (next === "json") {
      setJsonText(JSON.stringify(draft, null, 2));
      setTab("json");
      return;
    }
    // JSON → form: apply the text if it parses; keep the user in JSON
    // with an error if it doesn't.
    try {
      const parsed = JSON.parse(jsonText) as ProfileDocument;
      if (parsed.profileId !== profileId) {
        setError("profileId cannot be changed — create a new profile instead");
        return;
      }
      setDraft(parsed);
      setConfigError(null);
      setRetentionError(null);
      setError(null);
      setTab("form");
    } catch (parseError) {
      setError(`invalid JSON: ${(parseError as Error).message}`);
    }
  };

  useDocumentTitle([(draft?.displayName as string | undefined) || profileId]);

  if (doc.isLoading || !draft) {
    return (
      <div className="p-6">
        {doc.error ? (
          <p className="text-sm text-destructive">{doc.error.message}</p>
        ) : (
          <LoadingNote />
        )}
      </div>
    );
  }

  return (
    <>
      <DetailHeader
        back={{ to: `/u/${handle}/profiles`, label: "Back to profiles" }}
        title={(draft.displayName as string) || profileId}
        titleHint={`${profileId} · revision ${draft.revision ?? "unknown"}`}
        // Its id and revision as meta tags beside the title, as the other
        // pages show theirs.
        tags={
          <MetaToolbar
            items={[
              {
                key: "id",
                label: `Profile id ${profileId}`,
                value: <span className="font-mono">{profileId}</span>,
                text: <span className="font-mono">{profileId}</span>,
                tooltip: "Profile id: what bots and sessions refer to it by",
                priority: 9,
              },
              {
                key: "revision",
                label: `Revision ${(draft.revision as number) ?? "unknown"}`,
                value: `r${(draft.revision as number) ?? "?"}`,
                text: `r${(draft.revision as number) ?? "?"}`,
                tooltip: "Revision: goes up with every saved change",
                priority: 8,
              },
            ]}
            place="header"
            full
            label="Profile details"
            className="hidden grow @3xl/detail-header:flex"
          />
        }
        subtools={[
          {
            kind: "choice",
            key: "view",
            label: "Edit as",
            appearance: "toggle",
            value: tab,
            options: [
              { value: "form", label: "Form", icon: <FormViewIcon data-icon="inline-start" /> },
              { value: "json", label: "JSON", icon: <JsonViewIcon data-icon="inline-start" /> },
            ],
            onChange: (value) => switchTab(value as "form" | "json"),
          },
        ]}
        tools={[
          ...(manage
            ? [{
                kind: "save" as const,
                key: "save",
                label: "Save",
                dirty,
                saving: save.isPending,
                error: save.isError && dirty,
                onSave: submit,
              }]
            : []),
          {
            kind: "custom",
            key: "default",
            node: <DefaultProfileMenu profileId={profileId} defaults={profileDefaults} onError={setError} />,
          },
          {
            kind: "custom",
            key: "profile-actions",
            node: (
              <ProfileActionsMenu
                scope={scope}
                onCopy={canCopy ? () => setSearchParams({ new: "profile", from: profileId }) : undefined}
                onDelete={manage ? () => setDeleteOpen(true) : undefined}
              />
            ),
          },
        ]}
      />
      <ConfirmDialog
        open={deleteOpen && manage}
        onOpenChange={setDeleteOpen}
        title={<>Delete profile {profileId}?</>}
        description="Bots referencing this profile id fall back to the default configuration."
        confirmLabel="Delete profile"
        onConfirm={() => remove.mutateAsync()}
      />
      {!manage && !owner && (
        <p className="border-b px-4 py-2 text-xs text-muted-foreground">
          Read only — you can view this profile, but cannot change it.
        </p>
      )}
      {owner && <div className="border-b px-4 py-2"><TemplateOwnedNote owner={owner} /></div>}
      {error && <p className="border-b px-4 py-2 text-sm text-destructive">{error}</p>}
      <div ref={scope} className="min-h-0 flex-1 overflow-y-auto">
        {tab === "json" ? (
          <textarea
            className="block h-full w-full resize-none bg-transparent p-4 font-mono text-xs outline-none"
            readOnly={!manage}
            aria-label="Profile JSON"
            {...helpTarget({
              title: "Inspect the profile document",
              content: "Form and JSON show the same draft. Use JSON to inspect nested options and references. Fix any syntax errors before switching back to Form or saving.",
            })}
            value={jsonText}
            onChange={(e) => setJsonText(e.target.value)}
            spellCheck={false}
          />
        ) : (
          <div className="mx-auto grid w-full max-w-5xl gap-8 px-4 py-6 md:px-8">
            <GeneralSection draft={draft} mutate={mutate} readOnly={!manage} />
            <InstructionsSection draft={draft} mutate={mutate} readOnly={!manage} />
            <ConfigSection
              universeId={universeId}
              draft={draft}
              mutate={mutate}
              readOnly={!manage}
              onValidityChange={setConfigError}
              onRetentionValidityChange={setRetentionError}
            />
          </div>
        )}
      </div>
    </>
  );
}

function ProfileActionsMenu({ scope, onCopy, onDelete }: {
  scope: RefObject<Element | null>;
  onCopy?: () => void;
  onDelete?: () => void;
}) {
  const label = "Profile actions";
  return (
    <DropdownMenuWithHelp scope={scope} manualTitle="Session profiles">
      {({ trigger, items }) => (
        <>
          <WithTooltip content={label}>
            <DropdownMenuTrigger ref={trigger} render={<Button size="icon-sm" aria-label={label} />}>
              <MoreIcon />
            </DropdownMenuTrigger>
          </WithTooltip>
          <DropdownMenuContent notch align="end" className="min-w-56">
            {onCopy && (
              <DropdownMenuItem onClick={onCopy}>
                <CopyIcon />
                Copy as new profile
              </DropdownMenuItem>
            )}
            <DropdownMenuSub>
              <DropdownMenuSubTrigger>
                <HelpIcon />
                Help
              </DropdownMenuSubTrigger>
              <DropdownMenuSubContent className="min-w-48">{items}</DropdownMenuSubContent>
            </DropdownMenuSub>
            {onDelete && (
              <>
                <DropdownMenuSeparator />
                <DropdownMenuItem variant="destructive" onClick={onDelete}>
                  <DeleteIcon />
                  Delete profile
                </DropdownMenuItem>
              </>
            )}
          </DropdownMenuContent>
        </>
      )}
    </DropdownMenuWithHelp>
  );
}

/// Makes this profile the default for new sessions: the member's own, and
/// (for those who administer the universe) everyone's.
function DefaultProfileMenu({
  profileId,
  defaults,
  onError,
}: {
  profileId: string;
  defaults: ReturnType<typeof useDefaultSessionProfile>;
  onError: (message: string) => void;
}) {
  const grouped = useInButtonGroup();
  const { universeDefault, personal } = defaults;
  const everyone = universeDefault === profileId;
  // This profile is the member's default by their own choice, or by the
  // universe's while they have none.
  const mine = personal ? personal.profileId === profileId : everyone;
  const label = "Default for new sessions";
  return (
    <DropdownMenu>
      <WithTooltip content={label}>
        <DropdownMenuTrigger
          render={<Button variant={grouped ? undefined : "ghost"} size="icon-sm" aria-label={label} />}
        >
          <DefaultIcon />
        </DropdownMenuTrigger>
      </WithTooltip>
      <DropdownMenuContent notch align="end" className="w-64">
        <DropdownMenuGroup>
          <DropdownMenuLabel>{label}</DropdownMenuLabel>
          <DropdownMenuCheckboxItem
            checked={mine}
            // Unchecked: the universe's default again, or no profile when
            // this one is the universe's.
            onCheckedChange={(checked) =>
              checked ? defaults.setPersonalDefault(profileId)
              : personal ? defaults.clearPersonalDefault()
              : defaults.setPersonalDefault(null)}
          >
            For me
          </DropdownMenuCheckboxItem>
          {defaults.canSetUniverseDefault && (
            <DropdownMenuCheckboxItem
              checked={everyone}
              disabled={defaults.saveUniverseDefault.isPending}
              onCheckedChange={(checked) =>
                defaults.saveUniverseDefault.mutate(checked ? profileId : null, {
                  onError: (error) => onError(error.message),
                })}
            >
              For everyone in this universe
            </DropdownMenuCheckboxItem>
          )}
        </DropdownMenuGroup>
      </DropdownMenuContent>
    </DropdownMenu>
  );
}

const profileHelp = {
  General: {
    title: "Identify this profile",
    content: "The display name and description help people choose a profile. Bots and integrations refer to its stable ID. Use the default profile menu to choose which profile new sessions start with.",
  },
  Instructions: {
    title: "Set the starting instructions",
    content: "Use the profile for guidance that sessions should share, such as how to review a change. Use a bot’s brief for the job specific to that bot.",
  },
  "Model configuration": {
    title: "Choose a model or inherit the default",
    content: "Choose a specific model for a predictable setup or inherit the universe default when a session starts. Check the model’s capabilities before enabling tools.",
  },
};

function Section({
  title,
  description,
  actions,
  children,
}: {
  title: keyof typeof profileHelp;
  description?: string;
  actions?: ReactNode;
  children: ReactNode;
}) {
  return (
    <section className="grid gap-3">
      <div className="flex items-end justify-between gap-3" {...helpTarget(profileHelp[title])}>
        <div className="grid gap-0.5">
          <h2 className="text-sm font-semibold">{title}</h2>
          {description && <p className="text-xs text-muted-foreground">{description}</p>}
        </div>
        {actions}
      </div>
      {children}
    </section>
  );
}

type Mutate = (fn: (d: ProfileDocument) => void) => void;

function GeneralSection({ draft, mutate, readOnly }: { draft: ProfileDocument; mutate: Mutate; readOnly: boolean }) {
  return (
    <Section title="General">
      <div className="grid gap-4 sm:grid-cols-2">
        <Field>
          <FieldLabel htmlFor="profile-display-name">Display name</FieldLabel>
          <Input
            id="profile-display-name"
            readOnly={readOnly}
            value={(draft.displayName as string) ?? ""}
            onChange={(e) =>
              mutate((d) => {
                if (e.target.value) {
                  d.displayName = e.target.value;
                } else {
                  delete d.displayName;
                }
              })
            }
          />
        </Field>
        <Field>
          <FieldLabel htmlFor="profile-description">Description</FieldLabel>
          <Input
            id="profile-description"
            readOnly={readOnly}
            value={(draft.description as string) ?? ""}
            onChange={(e) =>
              mutate((d) => {
                if (e.target.value) {
                  d.description = e.target.value;
                } else {
                  delete d.description;
                }
              })
            }
          />
        </Field>
      </div>
    </Section>
  );
}

function InstructionsSection({
  draft,
  mutate,
  readOnly,
}: {
  draft: ProfileDocument;
  mutate: Mutate;
  readOnly: boolean;
}) {
  const instructions = draft.instructions as
    | { type: "text"; text: string }
    | { type: "textRef"; blobRef: string }
    | undefined;

  if (instructions?.type === "textRef") {
    return (
      <Section title="Instructions">
        <p className="text-sm text-muted-foreground">
          Stored as a blob reference (<code className="font-mono text-xs">{instructions.blobRef}</code>)
          — edit via the JSON tab.
        </p>
      </Section>
    );
  }

  return (
    <Section title="Instructions" description="System prompt applied to sessions.">
      <Textarea
        className="min-h-32 resize-y field-sizing-fixed p-3"
        readOnly={readOnly}
        value={instructions?.text ?? ""}
        onChange={(e) =>
          mutate((d) => {
            if (e.target.value) {
              d.instructions = { type: "text", text: e.target.value };
            } else {
              delete d.instructions;
            }
          })
        }
        spellCheck={false}
      />
    </Section>
  );
}

function ConfigSection({
  readOnly,
  universeId,
  draft,
  mutate,
  onValidityChange,
  onRetentionValidityChange,
}: {
  readOnly: boolean;
  universeId: string;
  draft: ProfileDocument;
  mutate: Mutate;
  onValidityChange: (message: string | null) => void;
  onRetentionValidityChange: (message: string | null) => void;
}) {
  const options = useSessionConfigEditorOptions(universeId);
  return (
    <Section
      title="Model configuration"
      description="Choose a model or inherit the universe default when a session is created. Unset reasoning uses the model's default."
    >
      <SessionConfigEditor
        readOnly={readOnly}
        value={draft.config}
        allowInherit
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
        featureDisableReasons={resourceFeatureDisableReasons(draft)}
        metadataSetup={(
          <MetadataMapEditor
            disabled={readOnly}
            value={draft.metadata}
            onChange={(metadata) =>
              mutate((document) => {
                if (metadata) document.metadata = metadata;
                else delete document.metadata;
              })
            }
          />
        )}
        metadataDescription="Defaults copied when a session is created. Start-time metadata overrides matching keys."
        retentionSetup={(
          <ProfileRetentionEditor
            disabled={readOnly}
            value={draft.retention?.deleteAfterCloseMs}
            onValidityChange={onRetentionValidityChange}
            onChange={(deleteAfterCloseMs) =>
              mutate((document) => {
                if (deleteAfterCloseMs !== undefined) {
                  document.retention = { deleteAfterCloseMs };
                } else {
                  delete document.retention;
                }
              })
            }
          />
        )}
        retentionDescription="Default automatic deletion for new root sessions created from this profile."
        onValidityChange={onValidityChange}
        onChange={(config) =>
          mutate((document) => {
            if (config) document.config = config;
            else delete document.config;
          })
        }
      />
    </Section>
  );
}
function NewProfileDialog({
  universeId,
  handle,
  profiles,
  source = "",
  open,
  onOpenChange,
}: {
  universeId: string;
  handle: string;
  profiles: ProfileSummary[];
  /** The profile to start from when the dialog opens; empty starts empty. */
  source?: string;
  open: boolean;
  onOpenChange: (open: boolean) => void;
}) {
  const permissions = useActionPermissions(universeId);
  const canCreate = permissions.can("createProfile");
  const queryClient = useQueryClient();
  const navigate = useNavigate();
  const [displayName, setDisplayName] = useState("");
  const [profileId, setProfileId] = useState("");
  const [idTouched, setIdTouched] = useState(false);
  const [sourceProfileId, setSourceProfileId] = useState(source);
  const [error, setError] = useState<string | null>(null);

  const create = useMutation({
    mutationFn: async () => {
      if (!canCreate) throw new Error("You do not have permission to create profiles.");
      let document = newProfileDocument(profileId, displayName);
      if (sourceProfileId) {
        const source = await api<ProfileDocument>(
          "GET",
          `/api/ui/universes/${universeId}/profiles/${encodeURIComponent(sourceProfileId)}`,
        );
        document = copiedProfileDocument(source, profileId, displayName);
      }
      return api("PUT", `/api/ui/universes/${universeId}/profiles/${profileId}`, document);
    },
    onSuccess: async () => {
      await queryClient.invalidateQueries({ queryKey: ["profiles", universeId] });
      onOpenChange(false);
      const target = profileId;
      setDisplayName("");
      setProfileId("");
      setIdTouched(false);
      setSourceProfileId("");
      setError(null);
      navigate(`/u/${handle}/profiles/${target}`);
    },
    onError: (err) => setError(err.message),
  });

  const submit = (event: FormEvent) => {
    event.preventDefault();
    if (!profileId) {
      setError("a name or id is required");
      return;
    }
    create.mutate();
  };
  const sourceName = profiles.find((profile) => profile.profileId === sourceProfileId)?.displayName
    ?? sourceProfileId;

  return (
    <Dialog open={open && canCreate} onOpenChange={onOpenChange}>
      <DialogContent>
        <DialogHeader>
          <DialogTitle>New profile</DialogTitle>
          <DialogDescription>
            Bots apply it to their sessions via the profile id.
          </DialogDescription>
        </DialogHeader>
        <form onSubmit={submit} className="grid gap-4">
          <Field>
            <FieldLabel htmlFor="new-profile-name">Display name</FieldLabel>
            <Input
              id="new-profile-name"
              value={displayName}
              onChange={(e) => {
                setDisplayName(e.target.value);
                if (!idTouched) {
                  setProfileId(e.target.value ? slugify(e.target.value) : "");
                }
              }}
              placeholder="Owner"
              autoFocus
            />
            {/* The id follows the name until it is edited; it opens on its own when missing. */}
            <SettingsDisclosure
              summary={profileId
                ? <>Id: <code className="font-mono">{profileId}</code></>
                : "Id derived from the display name"}
              action="Change"
              label="Change profile id"
              forceOpen={Boolean(error) && !profileId}
            >
              <Field>
                <FieldLabel htmlFor="new-profile-id">Profile id</FieldLabel>
                <Input
                  id="new-profile-id"
                  value={profileId}
                  onChange={(e) => {
                    setProfileId(e.target.value);
                    setIdTouched(e.target.value.length > 0);
                  }}
                  placeholder="owner"
                  className="font-mono"
                />
                <FieldDescription>
                  What bots and tooling reference — cannot be changed later.
                </FieldDescription>
              </Field>
            </SettingsDisclosure>
          </Field>
          <SettingsDisclosure
            summary={sourceProfileId ? `Copies ${sourceName}` : "Starts empty"}
            action="Change"
            label="Change starting point"
          >
            <Field>
              <FieldLabel htmlFor="new-profile-source">Start from</FieldLabel>
              <Select
                value={sourceProfileId}
                onValueChange={(value) => setSourceProfileId((value as string) ?? "")}
              >
                <SelectTrigger id="new-profile-source" className="w-full">
                  <SelectValue>
                    {sourceProfileId ? sourceName : "Empty profile"}
                  </SelectValue>
                </SelectTrigger>
                <SelectContent>
                  <SelectItem value="">Empty profile</SelectItem>
                  {profiles.map((profile) => (
                    <SelectItem key={profile.profileId} value={profile.profileId}>
                      {profile.displayName ?? profile.profileId}
                    </SelectItem>
                  ))}
                </SelectContent>
              </Select>
              <FieldDescription>
                {sourceProfileId
                  ? "Copies the profile’s current setup once. Later changes to it are not inherited."
                  : "Starts with no profile configuration."}
              </FieldDescription>
            </Field>
          </SettingsDisclosure>
          {error && <p className="text-sm text-destructive">{error}</p>}
          <DialogFooter>
            <Button type="button" variant="outline" onClick={() => onOpenChange(false)}>
              Cancel
            </Button>
            <Button type="submit" disabled={!canCreate || create.isPending}>
              {create.isPending ? "Creating…" : "Create"}
            </Button>
          </DialogFooter>
        </form>
      </DialogContent>
    </Dialog>
  );
}

function newProfileDocument(profileId: string, displayName: string): ProfileDocument {
  return {
    profileId,
    revision: 0,
    ...(displayName ? { displayName } : {}),
  };
}

/** A copied profile is a snapshot: registry identity and timestamps never carry over. */
export function copiedProfileDocument(
  source: ProfileDocument,
  profileId: string,
  displayName: string,
): ProfileDocument {
  const {
    profileId: _sourceProfileId,
    displayName: _sourceDisplayName,
    revision: _sourceRevision,
    createdAtMs: _sourceCreatedAtMs,
    updatedAtMs: _sourceUpdatedAtMs,
    ...document
  } = structuredClone(source);
  return {
    ...document,
    profileId,
    revision: 0,
    ...(displayName ? { displayName } : {}),
  };
}
