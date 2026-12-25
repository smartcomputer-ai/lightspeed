import type { SkillCatalogView, SkillListItem } from "@lightspeed-ai/sdk";
import { CliError } from "../output.js";

export interface SkillChoice { catalog: SkillCatalogView; skill: SkillListItem; unusable?: string }

export function skillChoices(catalogs: readonly SkillCatalogView[]): SkillChoice[] {
  return catalogs.flatMap(catalog => catalog.skills.map(skill => {
    const unusable = catalog.availability === "unavailable" ? "its catalog is unavailable" : skill.enabled ? undefined : "it is disabled";
    return { catalog, skill, ...(unusable ? { unusable } : {}) };
  }));
}

export function skillSource({ source }: SkillCatalogView): string {
  return source.type === "vfs" ? "Workspace" : `Environment ${source.environmentId}`;
}

/** The message that makes the agent use a skill: where its instructions are, and how to resolve what they refer to. */
export function skillMessage(catalogs: readonly SkillCatalogView[], skillId: string): string {
  const matches = skillChoices(catalogs).filter(({ skill }) => skill.skillId === skillId);
  const [match] = matches;
  if (!match) throw new CliError(`Skill "${skillId}" is not available in this session.`);
  if (matches.length > 1) throw new CliError(`Skill "${skillId}" exists in more than one catalog.`);
  if (match.unusable) throw new CliError(`Skill "${skillId}" cannot be used: ${match.unusable}.`);
  const { catalog: { source }, skill: { name, skillId: id, location } } = match;
  const quote = JSON.stringify;
  return source.type === "environment"
    ? `Use the ${quote(name)} skill (${quote(id)}), on environment ${quote(source.environmentId)}. Read its SKILL.md with the environment file tool at ${quote(location.skillDocPath)}. Resolve supporting files relative to ${quote(location.skillDirPath)} and run bundled scripts there with process tools.`
    : `Use the ${quote(name)} skill (${quote(id)}). Read its SKILL.md through the VFS file tool at ${quote(location.skillDocPath)} before following its instructions. Resolve supporting files relative to the VFS directory ${quote(location.skillDirPath)}.`;
}
