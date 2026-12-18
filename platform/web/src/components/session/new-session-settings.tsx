import { useState } from "react";
import type { InlineProfile, ProfileDocument, ProfileSource } from "@/api";
import { Button } from "@/components/ui/button";
import { helpTarget } from "@/components/ui/help-target";
import { Textarea } from "@/components/ui/textarea";
import { useActionPermissions } from "@/lib/permissions";
import { useSessionConfigEditorOptions } from "@/lib/sessions/editor-options";
import { setupResourceFeatureError } from "@/lib/sessions/resource-features";
import { EnvironmentAgentForm, type EnvironmentAgentSelection } from "./environment-agent-form";
import { MetadataMapEditor } from "./metadata-editor";
import { ProfileRetentionEditor } from "./profile-retention-editor";
import { SessionConfigEditor } from "./session-config-editor";
import { SESSION_METADATA_DESCRIPTION, SESSION_RETENTION_DESCRIPTION } from "./session-data-settings";
import { SessionSettingsFrame } from "./session-settings-sheet";
import { SetupEditorSection } from "./setup-editor-section";

export function inlineProfileFromDocument(document: ProfileDocument): InlineProfile {
  const profile: InlineProfile = {};
  if (document.metadata) profile.metadata = structuredClone(document.metadata);
  if (document.retention) profile.retention = structuredClone(document.retention);
  if (isRecord(document.config)) profile.config = structuredClone(document.config);
  if (isRecord(document.instructions)) profile.instructions = structuredClone(document.instructions) as InlineProfile["instructions"];
  return profile;
}

function isRecord(value: unknown): value is Record<string, unknown> {
  return Boolean(value) && typeof value === "object" && !Array.isArray(value);
}

export function profileForCreate(
  profileId: string,
  inlineProfile: InlineProfile | null,
  selectedProfile: ProfileDocument | undefined,
): ProfileSource {
  if (!inlineProfile) {
    return profileId
      ? { kind: "named", profileId }
      : { kind: "inline", profile: {} };
  }
  if (profileId && selectedProfile) {
    const original = inlineProfileFromDocument(selectedProfile);
    if (JSON.stringify(original) === JSON.stringify(inlineProfile)) {
      return { kind: "named", profileId };
    }
  }
  return { kind: "inline", profile: inlineProfile };
}

type DraftSetupProps = {
  universeId: string;
  profile?: ProfileDocument;
  inlineProfile: InlineProfile | null;
  onApply: (value: InlineProfile | null) => void;
};

export function NewSessionSettingsDialog({
  universeId, open, onOpenChange, profile, inlineProfile, onApply, external, agent, onApplyAgent,
}: DraftSetupProps & {
  open: boolean;
  onOpenChange: (open: boolean) => void;
  external: boolean;
  agent: EnvironmentAgentSelection | null;
  onApplyAgent: (value: EnvironmentAgentSelection) => void;
}) {
  const permissions = useActionPermissions(universeId);
  const canConfigure = permissions.can("configureSession");
  const close = () => onOpenChange(false);
  const description = !canConfigure
    ? "View this session’s setup. Operator permission is required to change it."
    : external
      ? "Choose an installed agent and its working directory for this session."
      : "Changes apply to this session when you send the first message. The original profile stays unchanged.";

  return (
    <SessionSettingsFrame open={open} onOpenChange={onOpenChange} external={external} description={description}>
      {external ? (
        canConfigure && <EnvironmentAgentForm
          universeId={universeId}
          initial={agent}
          onCancel={close}
          onApply={(next) => { onApplyAgent(next); close(); }}
        />
      ) : (
        <DraftSetup
          universeId={universeId}
          profile={profile}
          inlineProfile={inlineProfile}
          readOnly={!canConfigure}
          canSetRetention={permissions.can("setSessionRetention")}
          onCancel={close}
          onApply={(next) => { onApply(next); close(); }}
        />
      )}
    </SessionSettingsFrame>
  );
}

/// Edits stay inside the modal until Apply. No session exists to mutate yet.
function DraftSetup({
  universeId, profile, inlineProfile, readOnly, canSetRetention, onCancel, onApply,
}: DraftSetupProps & {
  readOnly: boolean;
  canSetRetention: boolean;
  onCancel: () => void;
}) {
  const options = useSessionConfigEditorOptions(universeId);
  const [base] = useState(() => profile ? inlineProfileFromDocument(profile) : {});
  const [value, setValue] = useState<InlineProfile>(inlineProfile ?? base);
  const [configError, setConfigError] = useState<string | null>(null);
  const [retentionError, setRetentionError] = useState<string | null>(null);
  const [reset, setReset] = useState(0);
  const error = configError ?? retentionError ?? setupResourceFeatureError(value);
  const change = (mutate: (next: InlineProfile) => void) => {
    const next = { ...value };
    mutate(next);
    setValue(next);
  };
  const serialized = JSON.stringify(value);
  const customized = serialized !== JSON.stringify(base);
  const dirty = serialized !== JSON.stringify(inlineProfile ?? base);

  return (
    <>
      <div className="min-h-0 overflow-y-auto p-6">
        <div className="grid gap-8">
          <SetupEditorSection
            title="Custom instructions"
            description={value.instructions?.type === "textRef"
              ? "This profile uses a stored instruction. Editing replaces it with inline text."
              : "Give the agent directions for this session."}
          >
            <Textarea
              aria-label="Custom instructions"
              readOnly={readOnly}
              className="min-h-32 resize-y field-sizing-fixed p-3"
              value={value.instructions?.type === "text" ? value.instructions.text : ""}
              placeholder="No custom instructions — the managed fallback applies."
              onChange={(event) => change((next) => {
                if (event.target.value) next.instructions = { type: "text", text: event.target.value };
                else delete next.instructions;
              })}
              spellCheck={false}
            />
          </SetupEditorSection>
          <SetupEditorSection
            title="Model configuration"
            description="Choose a model or inherit the universe default. Unset reasoning uses the model’s default."
          >
            <SessionConfigEditor
              {...options}
              key={reset}
              readOnly={readOnly}
              value={value.config}
              metadataSetup={(
                <MetadataMapEditor
                  value={value.metadata}
                  disabled={readOnly}
                  onChange={(metadata) => change((next) => {
                    if (metadata) next.metadata = metadata;
                    else delete next.metadata;
                  })}
                />
              )}
              metadataDescription={SESSION_METADATA_DESCRIPTION}
              retentionSetup={canSetRetention && (
                <ProfileRetentionEditor
                  disabled={readOnly}
                  value={value.retention?.deleteAfterCloseMs}
                  onValidityChange={setRetentionError}
                  onChange={(deleteAfterCloseMs) => change((next) => {
                    if (deleteAfterCloseMs !== undefined) next.retention = { deleteAfterCloseMs };
                    else delete next.retention;
                  })}
                />
              )}
              retentionDescription={SESSION_RETENTION_DESCRIPTION}
              onValidityChange={setConfigError}
              onChange={(config) => change((next) => {
                if (config) next.config = config;
                else delete next.config;
              })}
            />
          </SetupEditorSection>
        </div>
      </div>
      {!readOnly && <div className="grid gap-2 border-t p-4">
        {error && <p role="alert" className="text-sm text-destructive">{error}</p>}
        <div className="flex flex-wrap justify-end gap-2">
          <Button
            type="button"
            variant="ghost"
            className="mr-auto"
            disabled={!customized && !error}
            onClick={() => {
              setValue(base);
              setRetentionError(null);
              setReset((n) => n + 1);
            }}
          >
            {profile ? "Reset to profile" : "Reset to defaults"}
          </Button>
          <Button type="button" variant="outline" onClick={onCancel}>Cancel</Button>
          <Button
            type="button"
            {...helpTarget({
              title: "Apply your changes",
              content: "Save this setup with the draft. The session starts when you send the first message.",
            })}
            disabled={!dirty || Boolean(error)}
            onClick={() => onApply(customized ? value : null)}
          >
            Apply setup
          </Button>
        </div>
      </div>}
    </>
  );
}
