import { useEffect, useState } from "react";
import { useQuery } from "@tanstack/react-query";
import type { externalSessionEngineSchema } from "@lightspeed-ai/platform-shared";
import type { z } from "zod";
import { Button } from "@/components/ui/button";
import { DialogFooter } from "@/components/ui/dialog";
import { Field, FieldLabel } from "@/components/ui/field";
import { helpTarget } from "@/components/ui/help-target";
import { Input } from "@/components/ui/input";
import { Select, SelectContent, SelectItem, SelectTrigger, SelectValue } from "@/components/ui/select";
import { EnvironmentIcon, ExecuteToolIcon } from "@/icons";
import { canCheckEnvironmentAgents, checkEnvironmentAgents, openEnvironmentsQuery } from "@/lib/environments";

export type EnvironmentAgentSelection = z.infer<typeof externalSessionEngineSchema>;

export function ExternalAgentPicker({
  universeId, agent, onChange, onValidityChange, disabled = false, compact = true,
}: {
  universeId: string;
  agent: EnvironmentAgentSelection | null;
  onChange: (agent: EnvironmentAgentSelection | null) => void;
  onValidityChange: (valid: boolean) => void;
  disabled?: boolean;
  compact?: boolean;
}) {
  // Discovering agents can wake an environment. Auto-select only a ready
  // one, and never wake a saved draft's sleeping environment on mount.
  const [picked, setPicked] = useState<string>();
  const environments = useQuery(openEnvironmentsQuery(universeId));
  const available = environments.data?.filter(canCheckEnvironmentAgents) ?? [];
  const requestedId = agent?.environmentId ?? picked;
  const environment = requestedId
    ? available.find((item) => item.environmentId === requestedId)
    : available.find((item) => item.status === "ready");
  const environmentId = environment?.environmentId ?? "";
  const discover = Boolean(environment && (picked === environmentId ||
    (environment.status === "ready" && !environments.isFetching && !environments.isError)));
  const agents = useQuery({
    queryKey: ["environment-agents", universeId, environmentId],
    queryFn: () => checkEnvironmentAgents(universeId, environmentId),
    enabled: discover,
    refetchOnWindowFocus: false,
    refetchOnReconnect: false,
    retry: false,
  });
  const supported = agents.data?.agents.filter((item) => item.driver === "acp") ?? [];
  const selected = supported.find((item) => item.agentId === agent?.agentId);
  const first = supported[0];
  const discoveryError = environments.error ?? (environment && agents.error);
  const valid = Boolean(environment && selected && !discoveryError);
  useEffect(() => onValidityChange(valid), [valid, onValidityChange]);
  useEffect(() => {
    if (!disabled && !agent && discover && !discoveryError && first) {
      onChange({ type: "external", environmentId, agentId: first.agentId });
    }
  }, [agent, disabled, discover, discoveryError, environmentId, first, onChange]);

  const triggerClass = compact ? "w-auto max-w-52" : undefined;
  const awaitingChoice = environment && !discover && !selected;
  const label = awaitingChoice ? undefined : environment?.displayName || environmentId;
  return (
    <div className={compact ? "flex min-w-0 flex-wrap items-center gap-2" : "grid gap-4"}>
      <Select value={awaitingChoice ? "" : environmentId} onValueChange={(id) => {
        setPicked(id ?? undefined);
        onChange(null);
      }} disabled={available.length === 0 || disabled}>
        <SelectTrigger aria-label="Environment" size={compact ? "sm" : "default"} className={triggerClass}>
          <EnvironmentIcon className="text-muted-foreground" />
          <SelectValue>{label || "Choose an environment"}</SelectValue>
        </SelectTrigger>
        <SelectContent className="w-auto max-w-[90vw]">
          {available.map((item) => <SelectItem key={item.environmentId} value={item.environmentId}>
            {item.displayName || item.environmentId}{item.status !== "ready" && ` · ${item.status} (wakes on selection)`}
          </SelectItem>)}
        </SelectContent>
      </Select>
      {environment && !awaitingChoice && supported.length > 0 && (
        <Select value={selected?.agentId ?? ""} onValueChange={(id) => {
          if (id) onChange({ ...agent, type: "external", environmentId, agentId: id });
        }} disabled={disabled}>
          <SelectTrigger aria-label="Agent" size={compact ? "sm" : "default"} className={triggerClass}>
            <ExecuteToolIcon className="text-muted-foreground" />
            <SelectValue>{selected?.displayName || "Choose an agent"}</SelectValue>
          </SelectTrigger>
          <SelectContent className="w-auto max-w-[90vw]">
            {agents.data?.agents.map((item) => <SelectItem key={item.agentId} value={item.agentId} disabled={item.driver !== "acp"}>
              {item.displayName} ({item.agentId}){item.driver === "acp" ? "" : ` · Unsupported driver: ${item.driver}`}
            </SelectItem>)}
          </SelectContent>
        </Select>
      )}
      {environments.isPending && <p role="status" className="text-sm text-muted-foreground">Loading environments…</p>}
      {environments.isSuccess && !available.length && <p role="status" className="text-sm text-muted-foreground">No environments are available.</p>}
      {discover && agents.isPending && <p role="status" className="text-sm text-muted-foreground">Loading agents…</p>}
      {discover && agents.isSuccess && !supported.length && (
        <p role="status" className="text-sm text-muted-foreground">
          {agents.data.agents.length ? "This environment advertises no ACP agents." : "This environment advertises no agents."}
        </p>
      )}
      {discoveryError && <div role="alert" className="flex items-center justify-between gap-2 text-sm text-destructive">
        {discoveryError.message}
        <Button type="button" variant="outline" size="sm" onClick={() => void (environments.isError ? environments.refetch() : agents.refetch())}>Retry</Button>
      </div>}
    </div>
  );
}

export function EnvironmentAgentForm({
  universeId, initial, onCancel, onApply,
}: {
  universeId: string;
  initial: EnvironmentAgentSelection | null;
  onCancel: () => void;
  onApply: (engine: EnvironmentAgentSelection) => void;
}) {
  const [agent, setAgent] = useState(initial);
  const [valid, setValid] = useState(false);

  return (
    <form className="grid min-h-0 gap-4 overflow-y-auto p-6" onSubmit={(event) => {
      event.preventDefault();
      if (valid && agent) onApply(agent);
    }}>
      <div className="grid gap-3" {...helpTarget({
        title: "Choose an external agent",
        content: "Select an environment and one of its installed ACP agents. Selecting a sleeping environment wakes it to discover available agents.",
      })}>
        <h2 className="text-sm font-semibold">Environment and agent</h2>
        <ExternalAgentPicker
          universeId={universeId}
          agent={agent}
          onChange={setAgent}
          onValidityChange={setValid}
          compact={false}
        />
      </div>
      {agent && valid && <Field>
        <FieldLabel htmlFor="agent-cwd">Working directory (optional)</FieldLabel>
        <Input id="agent-cwd" value={agent.cwd ?? ""} onChange={(event) => {
          const next = { ...agent };
          if (event.target.value) next.cwd = event.target.value;
          else delete next.cwd;
          setAgent(next);
        }} placeholder="Environment default" pattern="(/|[A-Z]:/).*" title="Use an absolute path in the environment." />
      </Field>}
      <DialogFooter>
        <Button type="button" variant="outline" onClick={onCancel}>Cancel</Button>
        <Button type="submit" disabled={!valid}>Apply setup</Button>
      </DialogFooter>
    </form>
  );
}
