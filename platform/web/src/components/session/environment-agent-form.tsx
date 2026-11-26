import { useState, type ReactNode } from "react";
import { useQuery } from "@tanstack/react-query";
import type { EnvironmentAgentListResponse, SessionEngineInput } from "@lightspeed-ai/sdk";
import { api } from "@/api";
import { Button } from "@/components/ui/button";
import { DialogFooter } from "@/components/ui/dialog";
import { Field, FieldLabel } from "@/components/ui/field";
import { Input } from "@/components/ui/input";
import { Select, SelectContent, SelectItem, SelectTrigger, SelectValue } from "@/components/ui/select";
import { openEnvironmentsQuery } from "@/lib/environments";

export type EnvironmentAgentSelection = Extract<SessionEngineInput, { type: "external" }>;

export function EnvironmentAgentForm({
  universeId, children, error, pending, onCancel, onLaunch,
}: {
  universeId: string;
  children: ReactNode;
  error: string | null;
  pending: boolean;
  onCancel: () => void;
  onLaunch: (engine: EnvironmentAgentSelection) => void;
}) {
  const [environmentId, setEnvironmentId] = useState("");
  const [agentId, setAgentId] = useState("");
  const [cwd, setCwd] = useState("");
  const environments = useQuery(openEnvironmentsQuery(universeId));
  const available = environments.data?.filter((item) => item.status === "ready" ||
    (item.source.type === "provisioned" && ["paused", "suspended", "stopped"].includes(item.status))) ?? [];
  const environment = available.find((item) => item.environmentId === environmentId);
  const agents = useQuery({
    queryKey: ["environment-agents", universeId, environmentId],
    queryFn: () => api<EnvironmentAgentListResponse>("GET",
      `/api/ui/universes/${universeId}/environments/${encodeURIComponent(environmentId)}/agents`),
    enabled: Boolean(environment),
    retry: false,
  });
  const agent = agents.data?.agents.find((item) => item.agentId === agentId && item.driver === "acp");
  const canLaunch = Boolean(environment && agent && !environments.isError && !agents.isError && !pending);
  const discoveryError = environments.error ?? (environment && agents.error);
  return (
    <form className="grid gap-4" onSubmit={(event) => {
      event.preventDefault();
      if (canLaunch) onLaunch({ type: "external", environmentId, agentId, ...(cwd ? { cwd } : {}) });
    }}>
      {children}
      <Field>
        <FieldLabel htmlFor="agent-environment">Environment</FieldLabel>
        <Select value={environment?.environmentId ?? ""} onValueChange={(id) => {
          setEnvironmentId(id ?? "");
          setAgentId("");
          setCwd("");
        }} disabled={available.length === 0 || pending}>
          <SelectTrigger id="agent-environment" className="w-full">
            <SelectValue>{environment?.displayName || environment?.environmentId || "Choose an environment"}</SelectValue>
          </SelectTrigger>
          <SelectContent>
            {available.map((item) => <SelectItem key={item.environmentId} value={item.environmentId}>
              {item.displayName || item.environmentId}{item.status !== "ready" && ` · ${item.status} (wakes on selection)`}
            </SelectItem>)}
          </SelectContent>
        </Select>
        {environments.isPending && <p role="status" className="text-sm text-muted-foreground">Loading environments…</p>}
        {environments.isSuccess && !available.length && <p role="status" className="text-sm text-muted-foreground">No environments are available.</p>}
      </Field>
      {environment && <Field>
        <FieldLabel htmlFor="environment-agent">Agent</FieldLabel>
        <Select value={agent?.agentId ?? ""} onValueChange={(id) => setAgentId(id ?? "")}
          disabled={!agents.data?.agents.some((item) => item.driver === "acp") || pending}>
          <SelectTrigger id="environment-agent" className="w-full">
            <SelectValue>{agent?.displayName || "Choose an agent"}</SelectValue>
          </SelectTrigger>
          <SelectContent>
            {agents.data?.agents.map((item) => <SelectItem key={item.agentId} value={item.agentId} disabled={item.driver !== "acp"}>
              {item.displayName} ({item.agentId}){item.driver === "acp" ? "" : ` · Unsupported driver: ${item.driver}`}
            </SelectItem>)}
          </SelectContent>
        </Select>
        {agents.isPending && <p role="status" className="text-sm text-muted-foreground">Loading agents…</p>}
        {agents.isSuccess && !agents.data.agents.some((item) => item.driver === "acp") && (
          <p role="status" className="text-sm text-muted-foreground">
            {agents.data.agents.length ? "This environment advertises no ACP agents." : "This environment advertises no agents."}
          </p>
        )}
      </Field>}
      {agent && environment && <Field>
        <FieldLabel htmlFor="agent-cwd">Working directory (optional)</FieldLabel>
        <Input id="agent-cwd" value={cwd} onChange={(event) => setCwd(event.target.value)}
          placeholder="Environment default" pattern="(/|[A-Z]:/).*" title="Use an absolute path in the environment." />
      </Field>}
      {discoveryError && <div role="alert" className="flex items-center justify-between gap-2 text-sm text-destructive">
        {discoveryError.message}
        <Button type="button" variant="outline" size="sm" onClick={() => void (environments.isError ? environments.refetch() : agents.refetch())}>Retry</Button>
      </div>}
      {error && <p role="alert" className="text-sm text-destructive">{error}</p>}
      <DialogFooter>
        <Button type="button" variant="outline" onClick={onCancel}>Cancel</Button>
        <Button type="submit" disabled={!canLaunch}>{pending ? "Creating…" : "Create"}</Button>
      </DialogFooter>
    </form>
  );
}
