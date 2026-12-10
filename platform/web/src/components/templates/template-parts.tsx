import type { TemplateEntryKind } from "@lightspeed-ai/platform-shared";
import { UniverseIcon } from "@/components/universe-icon";
import { entriesByKind, kindCounts, resourceShortLabel, templateAppearance } from "@/lib/templates";
import { cn } from "@/lib/utils";

/// A template's picture: one of the universe illustrations, tinted, as its
/// metadata names them.
export function TemplateIllustration({ metadata, className }: { metadata: Readonly<Record<string, string>>; className?: string }) {
  const { icon, iconColor } = templateAppearance(metadata);
  return <UniverseIcon icon={icon} iconColor={iconColor} className={className} />;
}

/// What a template adds in a few words: "2 MCP servers · 1 profile".
export function templateSummary(entries: ReadonlyArray<{ kind: TemplateEntryKind }>): string {
  return kindCounts(entries).map((count) => count.label).join(" · ");
}

/// Everything a template declares, kind by kind, with each resource's id.
export function TemplateContents({ entries, title = "What it adds", className }: {
  entries: ReadonlyArray<{ kind: TemplateEntryKind; resourceId: string }>;
  title?: string;
  className?: string;
}) {
  const groups = entriesByKind(entries);
  return (
    <div className={cn("grid gap-2", className)}>
      <h3 className="text-sm font-medium">{title} ({entries.length})</h3>
      {groups.length === 0 ? (
        <p className="text-sm text-muted-foreground">Nothing yet.</p>
      ) : (
        <ul aria-label={title} className="divide-y rounded-lg border">
          {groups.map((group) => (
            <li key={group.kind} className="grid gap-0.5 px-3 py-2 sm:grid-cols-[10rem_minmax(0,1fr)] sm:gap-3">
              <span className="text-sm">{group.label}</span>
              <span className={cn("text-sm text-muted-foreground [overflow-wrap:anywhere]", group.kind !== "modelDefault" && "font-mono text-xs leading-5")}>
                {group.entries.map((entry) => resourceShortLabel(entry.kind, entry.resourceId)).join(", ")}
              </span>
            </li>
          ))}
        </ul>
      )}
    </div>
  );
}
