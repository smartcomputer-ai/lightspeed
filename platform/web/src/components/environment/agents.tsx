import { useId } from "react";
import { useMutation, useQueryClient } from "@tanstack/react-query";
import type { Environment } from "@/api";
import { ReadError } from "@/components/read-error";
import { Button } from "@/components/ui/button";
import { TableCell } from "@/components/ui/table";
import { ToolsIcon } from "@/icons";
import { agentMark } from "@/lib/agent-marks";
import { canCheckEnvironmentAgents, checkEnvironmentAgents } from "@/lib/environments";
import { resourceTimestamp } from "@/lib/resource-status";
import { SETTINGS, useSetting } from "@/lib/settings";

type Props = { userId: string; universeId: string; environment: Environment };

function useAgentInventory({ userId, universeId, environment }: Props) {
  // A named registration can release its daemon and bind another machine.
  const daemonId = environment.source.type === "registered" ? environment.source.daemonId : undefined;
  const instance = JSON.stringify([environment.environmentId, environment.requestId ?? environment.createdAtMs, daemonId]);
  return useSetting(SETTINGS.environmentAgentInventory(userId, universeId, instance));
}

export function EnvironmentAgentsCell(props: Props) {
  const [inventory] = useAgentInventory(props);
  const agents = inventory?.agents ?? [];
  const names = agents.map((agent) => agent.displayName).join(", ");
  const more = agents.length - 2;

  return (
    <TableCell className="hidden text-muted-foreground sm:table-cell">
      {agents.length > 0 ? (
        <span className="inline-flex items-center gap-1.5" title={names}>
          <span className="sr-only">{names}</span>
          {agents.slice(0, 2).map((agent) => {
            const Icon = agentMark(agent.agentId).icon;
            return <Icon key={agent.agentId} className="size-4 shrink-0" aria-hidden />;
          })}
          {more > 0 && <span className="text-xs tabular-nums" aria-hidden>+{more}</span>}
        </span>
      ) : (inventory ? "None" : "Unknown")}
    </TableCell>
  );
}

export function EnvironmentAgents(props: Props) {
  const { universeId, environment } = props;
  const [inventory, saveInventory] = useAgentInventory(props);
  const headingId = useId();
  const client = useQueryClient();
  const available = canCheckEnvironmentAgents(environment);
  const check = useMutation({
    mutationFn: async () => {
      const { agents, mcpServers = [] } = await checkEnvironmentAgents(universeId, environment.environmentId);
      saveInventory({ agents, mcpServers, checkedAtMs: Date.now() });
    },
    retry: false,
    onSettled: () => { void client.invalidateQueries({ queryKey: ["environments", universeId] }); },
  });

  return (
    <section className="grid gap-3" aria-labelledby={headingId}>
      <div className="flex flex-wrap items-center justify-between gap-2">
        <h3 id={headingId} className="text-sm font-semibold">Agents</h3>
        <Button variant="outline" size="xs" disabled={!available || check.isPending} onClick={() => check.mutate()}>
          {check.isPending ? "Checking…" : "Check agents"}
        </Button>
      </div>
      {!available && <p className="text-sm text-muted-foreground">Agent discovery is unavailable in this environment’s current state.</p>}
      {available && environment.status !== "ready" && <p className="text-sm text-muted-foreground">Checking agents may wake this environment.</p>}
      {check.isError && <ReadError error={check.error} transient={false} prefix="Could not check agents" />}
      {inventory && (
        <p className="text-xs text-muted-foreground" role="status">
          Last checked <time dateTime={new Date(inventory.checkedAtMs).toISOString()}>{resourceTimestamp(inventory.checkedAtMs)}</time>
        </p>
      )}
      {inventory?.agents.length ? (
        <ul className="divide-y rounded-md border text-sm">
          {inventory.agents.map((agent) => {
            const Icon = agentMark(agent.agentId).icon;
            return (
              <li key={agent.agentId} className="flex min-w-0 items-center gap-2 px-3 py-2">
                <Icon className="size-4 shrink-0 text-muted-foreground" aria-hidden />
                <div className="min-w-0 flex-1 break-words">
                  <div className="font-medium">{agent.displayName}</div>
                  <div className="font-mono text-xs text-muted-foreground">{agent.agentId}</div>
                </div>
                <span className="text-xs text-muted-foreground">{agent.driver === "acp" ? "ACP" : agent.driver}</span>
              </li>
            );
          })}
        </ul>
      ) : (
        <p className="text-sm text-muted-foreground">
          {inventory ? "This environment advertises no agents." : "Agents haven’t been checked."}
        </p>
      )}
      {inventory && inventory.mcpServers.length > 0 && (
        <div className="grid gap-2">
          <h4 className="text-xs font-medium text-muted-foreground">MCP servers</h4>
          <ul className="divide-y rounded-md border text-sm">
            {inventory.mcpServers.map((server) => (
              <li key={server.name} className="flex min-w-0 items-center gap-2 px-3 py-2">
                <ToolsIcon className="size-4 shrink-0 text-muted-foreground" aria-hidden />
                <div className="min-w-0 flex-1 break-words">
                  <div className="font-medium">{server.displayName}</div>
                  {server.displayName !== server.name && (
                    <div className="font-mono text-xs text-muted-foreground">{server.name}</div>
                  )}
                </div>
                <span className="text-xs text-muted-foreground">MCP</span>
              </li>
            ))}
          </ul>
          <p className="text-xs text-muted-foreground">
            A session offers these to its model under MCP Servers in its configuration.
          </p>
        </div>
      )}
    </section>
  );
}
