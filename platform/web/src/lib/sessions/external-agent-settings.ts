import { useIsMutating, useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import type { ExternalOptionValue, ExternalSessionConfig, SessionConfigOption, SessionConfigOptionsResponse } from "@lightspeed-ai/sdk";
import { api, ApiError, type SessionView } from "@/api";

export function externalAgentSettingsIdle(session: SessionView, runActive: boolean) {
  return session.lifecycleStatus === "open" && session.activity === "idle" && !runActive && !session.executionFailure;
}

export function useExternalAgentSettings(universeId: string, sessionId: string, enabled: boolean) {
  const client = useQueryClient();
  const path = `/api/ui/universes/${universeId}/sessions/${sessionId}/config`;
  const queryKey = ["session-config-options", universeId, sessionId];
  const sessionKey = ["session", universeId, sessionId];
  const mutationKey = ["external-config-put", universeId, sessionId];
  const discovery = useQuery({
    queryKey,
    queryFn: async ({ signal }) => {
      const settings = await api<SessionConfigOptionsResponse>("POST", path + "/options", undefined, signal);
      // The idle session read can predate an edit from another client. Keep
      // the sheet's saved overrides at least as fresh as the discovered menu.
      const session = client.getQueryData<SessionView>(sessionKey);
      if (session && session.configRevision < settings.configRevision) {
        client.setQueryData<SessionView>(sessionKey, {
          ...session, config: { ...settings.config }, configRevision: settings.configRevision,
        });
      }
      return settings;
    },
    enabled,
    retry: false,
    refetchOnWindowFocus: false,
    refetchOnReconnect: false,
    gcTime: 0,
  });

  const mutation = useMutation({
    mutationKey,
    mutationFn: ({ options, revision }: { options: ExternalSessionConfig["options"]; revision: number }) =>
      api<SessionView>("PUT", path, {
        config: { type: "external", options },
        expectedConfigRevision: revision,
      }),
    onSuccess: (updated) => { client.setQueryData(sessionKey, updated); },
    onError: () => client.invalidateQueries({ queryKey: sessionKey }),
    // An accepted change can replace dependent controls. A rejected change
    // can also leave different effective values or a newer saved revision.
    onSettled: () => client.invalidateQueries({ queryKey }),
  });
  const saving = useIsMutating({ mutationKey, exact: true }) > 0;
  const snapshot = discovery.data;
  const desired = snapshot?.config.options ?? {};
  const busy = discovery.isFetching || saving;
  function save(options: ExternalSessionConfig["options"]) {
    if (!enabled || !snapshot || discovery.isError || busy || client.isMutating({ mutationKey, exact: true })) return;
    mutation.mutate({ options, revision: snapshot.configRevision });
  }
  function change(id: string, value?: ExternalOptionValue) {
    if (value !== undefined) {
      save({ ...desired, [id]: value });
    } else {
      const remaining = { ...desired };
      delete remaining[id];
      save(remaining);
    }
  }
  const error = mutation.error;
  const saveError = error instanceof ApiError && error.status === 409
    ? `Settings could not be saved. ${error.message}`
    : error?.message;
  return { discovery, snapshot, desired, busy, saving, saveError, resetSaveError: mutation.reset, change, save };
}

export function selectChoice(option: Extract<SessionConfigOption, { type: "select" }>, value: string) {
  return option.options.flatMap((item) => "group" in item ? item.options : [item]).find((choice) => choice.value === value);
}

export function valueLabel(option: SessionConfigOption, value: ExternalOptionValue) {
  if (typeof value === "boolean") return value ? "On" : "Off";
  return option.type === "select" ? selectChoice(option, value)?.name ?? value : value;
}
