import { AnthropicLogo, CommandIcon, OpenAiLogo, type IconComponent } from "@/icons";

const agentMarks = new Map<string, { name: string; icon: IconComponent }>([
  ["codex", { name: "Codex", icon: OpenAiLogo }],
  ["claude", { name: "Claude", icon: AnthropicLogo }],
  ["claude-code", { name: "Claude Code", icon: AnthropicLogo }],
  ["pi", { name: "Pi", icon: CommandIcon }],
]);

export function agentMark(agentId?: string) {
  return agentMarks.get(agentId?.toLowerCase() ?? "") ?? { name: agentId ?? "ACP", icon: CommandIcon };
}
