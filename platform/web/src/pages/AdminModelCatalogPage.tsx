import { Fragment, useState } from "react";
import { useQuery } from "@tanstack/react-query";
import type {
  CompactionPolicy,
  DeploymentModelCatalogReadResponse,
  ModelCatalogEntryView,
  ModelCatalogPatternListView,
  ModelCatalogSourceView,
  ModelSettingDefaultsView,
} from "@lightspeed-ai/sdk";
import { api } from "@/api";
import { CollapseIcon, ExpandIcon, ModelIcon, SearchIcon } from "@/icons";
import { Badge } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import { Input } from "@/components/ui/input";
import { Tooltip, TooltipContent, TooltipTrigger } from "@/components/ui/tooltip";
import {
  Table,
  TableBody,
  TableCard,
  TableCell,
  TableHead,
  TableHeader,
  TableRow,
} from "@/components/ui/table";
import { EmptyState, LoadingNote, PageHeader, SectionHeader } from "@/components/page";
import { ReadError } from "@/components/read-error";
import { formatModelPrice, formatTokenCount } from "@/lib/model-summary";

type Catalog = DeploymentModelCatalogReadResponse;
type Entry = ModelCatalogEntryView;

const ENTRY_COLUMNS = ["Model", "Facts"];

/// Effort values in increasing order, to show a contiguous list as a range.
const EFFORT_ORDER = ["none", "minimal", "low", "medium", "high", "xhigh", "max"];

/// The deployment's model catalog for Platform Admins: the built-in data
/// merged with the catalog files the runtime was started with. Read-only;
/// the files are changed where the deployment keeps them.
export function AdminModelCatalogPage() {
  const catalog = useQuery({
    queryKey: ["admin-model-catalog"],
    queryFn: () => api<Catalog>("GET", "/api/ui/admin/model-catalog"),
  });
  return (
    <>
      <PageHeader
        title="Model catalog"
        description="What the built-in model data and this deployment's catalog files say about models, merged in the order below; a later file overrides only the fields it sets. Which models exist is what each provider lists. Change the files named by LIGHTSPEED_MODEL_CATALOG_FILES and restart the runtime to change it."
      />
      {catalog.isLoading && <LoadingNote />}
      {catalog.error && <ReadError error={catalog.error} loading={!catalog.data} prefix="Model catalog unavailable" />}
      {catalog.data && (
        <div className="grid gap-8">
          <Sources sources={catalog.data.sources} />
          <ProviderPolicy catalog={catalog.data} />
          <Entries entries={catalog.data.models} />
        </div>
      )}
    </>
  );
}

function Sources({ sources }: { sources: ModelCatalogSourceView[] }) {
  const deployment = sources.some((source) => source.kind === "deployment");
  return (
    <section aria-label="Sources">
      <SectionHeader
        title="Sources"
        description={deployment ? "Applied top to bottom." : "Built-in data only: this deployment names no catalog files."}
      />
      <ol className="grid gap-1.5 text-sm">
        {sources.map((source, index) => (
          <li key={`${index}:${source.name}`} className="flex flex-wrap items-center gap-2">
            <span className="w-5 text-right tabular-nums text-muted-foreground">{index + 1}.</span>
            <span className="font-mono text-xs">{source.name}</span>
            <Badge variant={source.kind === "builtIn" ? "secondary" : "outline"}>
              {source.kind === "builtIn" ? "Built-in" : "Deployment"}
            </Badge>
            {source.revision && (
              <span className="text-xs text-muted-foreground" title={source.revision}>
                models.dev <span className="font-mono">{source.revision.slice(0, 12)}</span>
              </span>
            )}
          </li>
        ))}
      </ol>
    </section>
  );
}

function ProviderPolicy({ catalog }: { catalog: Catalog }) {
  return (
    <section aria-label="Provider policy">
      <SectionHeader
        title="Provider allow and deny lists"
        description="An allow list limits a provider to the models it matches; a deny list refuses the models it matches."
      />
      {catalog.providers.length === 0 ? (
        <p className="text-sm text-muted-foreground">No provider has an allow or deny list: every model a provider lists can be used.</p>
      ) : (
        <TableCard>
          <Table>
            <TableHeader>
              <TableRow>
                <TableHead>Provider</TableHead>
                <TableHead>Allow</TableHead>
                <TableHead>Deny</TableHead>
              </TableRow>
            </TableHeader>
            <TableBody>
              {catalog.providers.map((provider) => (
                <TableRow key={provider.providerId}>
                  <TableCell className="font-mono text-xs">{provider.providerId}</TableCell>
                  <TableCell><PatternList list={provider.allow} empty="Every model" /></TableCell>
                  <TableCell><PatternList list={provider.deny} empty="None" /></TableCell>
                </TableRow>
              ))}
            </TableBody>
          </Table>
        </TableCard>
      )}
    </section>
  );
}

function PatternList({ list, empty }: { list: ModelCatalogPatternListView | null | undefined; empty: string }) {
  if (!list) return <span className="text-muted-foreground">{empty}</span>;
  return (
    <div className="grid gap-0.5">
      <span className="font-mono text-xs">{list.patterns.join(", ")}</span>
      <span className="text-xs text-muted-foreground">from {list.source}</span>
    </div>
  );
}

/// A model's entries: the one for any provider first, then each provider's.
type ModelGroup = { key: string; entries: Entry[] };

function Entries({ entries }: { entries: Entry[] }) {
  const [search, setSearch] = useState("");
  const [open, setOpen] = useState<ReadonlySet<string>>(new Set());
  const query = search.trim().toLowerCase();
  const groups = groupEntries([...entries].sort(compareEntries));
  const shown = query ? groups.filter((group) => group.entries.some((entry) => matchesSearch(entry, query))) : groups;
  const toggle = (id: string) => setOpen((current) => {
    const next = new Set(current);
    if (!next.delete(id)) next.add(id);
    return next;
  });
  return (
    <section aria-label="Entries">
      <SectionHeader
        title="Models"
        description="One row per model. The first line holds what applies wherever the model is served; a line headed by a provider holds what that provider adds or changes, such as its price."
      />
      <div className="mb-3 flex flex-wrap items-center gap-3">
        <div className="relative min-w-0 max-w-sm flex-1">
          <SearchIcon className="pointer-events-none absolute left-2.5 top-1/2 size-4 -translate-y-1/2 text-muted-foreground" />
          <Input
            value={search}
            onChange={(event) => setSearch(event.target.value)}
            placeholder="Search models"
            aria-label="Search catalog entries"
            className="pl-8"
          />
        </div>
        <span className="text-xs text-muted-foreground tabular-nums">
          {query ? `${shown.length} of ${groups.length} models` : `${groups.length} models`}
        </span>
      </div>
      {entries.length === 0 ? (
        <EmptyState icon={ModelIcon} title="No entries">
          The catalog describes no models.
        </EmptyState>
      ) : shown.length === 0 ? (
        <p className="text-sm text-muted-foreground">No model matches “{search.trim()}”.</p>
      ) : (
        <TableCard>
          <Table aria-label="Catalog entries">
            <TableHeader>
              <TableRow>
                {ENTRY_COLUMNS.map((column) => <TableHead key={column}>{column}</TableHead>)}
              </TableRow>
            </TableHeader>
            <TableBody>
              {shown.map((group) => {
                const expanded = open.has(group.key);
                const name = group.entries.find((entry) => entry.name)?.name;
                const general = group.entries.some((entry) => !entry.providerId);
                return (
                  <Fragment key={group.key}>
                    <TableRow data-entry={group.key}>
                      <TableCell className="w-64 min-w-56 align-top">
                        <div className="flex items-start gap-1.5">
                          <Button
                            variant="ghost"
                            size="icon-sm"
                            aria-expanded={expanded}
                            aria-label={`${expanded ? "Hide" : "Show"} details of ${group.key}`}
                            onClick={() => toggle(group.key)}
                          >
                            {expanded ? <CollapseIcon /> : <ExpandIcon />}
                          </Button>
                          <div className="grid min-w-0 gap-0.5 pt-1">
                            <span className="break-all font-mono text-xs font-medium">{group.key}</span>
                            {name && <span className="text-xs text-muted-foreground">{name}</span>}
                          </div>
                        </div>
                      </TableCell>
                      <TableCell className="pt-3 align-top text-xs">
                        <div className="grid gap-1.5">
                          {group.entries.map((entry) => (
                            <div key={entryId(entry)} data-scope={entry.providerId ?? ""} className="flex flex-wrap items-baseline gap-x-3 gap-y-1">
                              {(entry.providerId || !general) && (
                                <span className="font-mono font-medium">{entry.providerId ?? "Any provider"}</span>
                              )}
                              <EntryFacts entry={entry} />
                              {entry.visibility && (
                                <Badge variant={entry.visibility === "denied" ? "destructive" : entry.visibility === "hidden" ? "secondary" : "outline"} title={entry.reason ?? undefined}>
                                  {entry.visibility}
                                </Badge>
                              )}
                            </div>
                          ))}
                        </div>
                      </TableCell>
                    </TableRow>
                    {expanded && (
                      <TableRow data-entry-detail={group.key}>
                        <TableCell colSpan={ENTRY_COLUMNS.length} className="bg-muted/30">
                          <div className="grid gap-5">
                            {group.entries.map((entry) => (
                              <div key={entryId(entry)} data-scope={entry.providerId ?? ""}>
                                {group.entries.length > 1 && (
                                  <h3 className="mb-2 text-xs font-medium">{entry.providerId ? <span className="font-mono">{entry.providerId}</span> : "Any provider"}</h3>
                                )}
                                <EntryDetail entry={entry} />
                              </div>
                            ))}
                          </div>
                        </TableCell>
                      </TableRow>
                    )}
                  </Fragment>
                );
              })}
            </TableBody>
          </Table>
        </TableCard>
      )}
    </section>
  );
}

/// Consecutive entries of one key, which sorting has put side by side.
function groupEntries(sorted: Entry[]): ModelGroup[] {
  const groups: ModelGroup[] = [];
  for (const entry of sorted) {
    const last = groups[groups.length - 1];
    if (last && last.key.toLowerCase() === entry.key.toLowerCase()) last.entries.push(entry);
    else groups.push({ key: entry.key, entries: [entry] });
  }
  return groups;
}

function EntryDetail({ entry }: { entry: Entry }) {
  const facts: Array<[string, string]> = [
    ["Released", entry.released ?? ""],
    ["Parallel tool calls", entry.parallelToolCalls === undefined || entry.parallelToolCalls === null ? "" : yesNo(entry.parallelToolCalls)],
    ["API kinds", entry.apiKinds?.join(", ") ?? ""],
    ["Pricing", formatModelPrice(entry.pricing, { long: true }) ?? ""],
    ["Cache write", entry.pricing?.cacheWrite ? `$${entry.pricing.cacheWrite} per 1M tokens` : ""],
    ["Reason", entry.reason ?? ""],
  ].filter((item): item is [string, string] => item[1] !== "");
  const sources = Object.entries(entry.fieldSources).sort(([left], [right]) => left.localeCompare(right));
  return (
    <div className="grid gap-3 py-1 text-xs">
      <div className="grid content-start gap-3 md:grid-cols-2">
        {facts.length > 0 && (
          <dl className="grid grid-cols-[9rem_1fr] gap-1">
            {facts.map(([label, value]) => (
              <Fragment key={label}>
                <dt className="text-muted-foreground">{label}</dt>
                <dd className="min-w-0 break-words">{value}</dd>
              </Fragment>
            ))}
          </dl>
        )}
        {entry.match?.length ? (
          <div>
            <h3 className="mb-1 font-medium">Also matches</h3>
            <ul className="grid gap-0.5" aria-label="Match patterns">
              {entry.match.map((item) => (
                <li key={item.pattern}>
                  <span className="font-mono">{item.pattern}</span>{" "}
                  <span className="text-muted-foreground">from {item.source}</span>
                </li>
              ))}
            </ul>
          </div>
        ) : null}
      </div>
      {sources.length > 0 && (
        <details className="group">
          <summary className="w-fit cursor-pointer text-muted-foreground hover:text-foreground">
            Where each field comes from
          </summary>
          <dl className="mt-2 grid grid-cols-[minmax(8rem,auto)_1fr] gap-1" aria-label="Field sources">
            {sources.map(([field, source]) => (
              <Fragment key={field}>
                <dt className="font-mono text-muted-foreground">{field}</dt>
                <dd className="min-w-0 break-all font-mono">{source}</dd>
              </Fragment>
            ))}
          </dl>
        </details>
      )}
    </div>
  );
}

/// Only the facts an entry sets, each with a short label, so a row reads as
/// what this entry says rather than a line of empty columns.
function EntryFacts({ entry }: { entry: Entry }) {
  const facts = entryFacts(entry);
  if (facts.length === 0) return null;
  return (
    <dl className="flex flex-wrap gap-x-4 gap-y-1">
      {facts.map(([label, value, field]) => {
        const source = factSource(entry, field);
        return (
          <div key={label} className="flex gap-1.5">
            <dt className="text-muted-foreground">{label}</dt>
            <dd>
              {source ? (
                <Tooltip>
                  <TooltipTrigger render={<span className="cursor-help" />}>{value}</TooltipTrigger>
                  <TooltipContent>{source}</TooltipContent>
                </Tooltip>
              ) : value}
            </dd>
          </div>
        );
      })}
    </dl>
  );
}

/// Each fact with its label and the field name (or prefix) its sources are
/// recorded under.
function entryFacts(entry: Entry): Array<[string, string, string]> {
  const facts: Array<[string, string | undefined, string]> = [
    ["Limits", formatLimits(entry), "limits."],
    ["Reads", entry.input?.join(", "), "input"],
    ["Tools", entry.tools === undefined || entry.tools === null ? undefined : entry.tools ? "yes" : "no", "tools"],
    ["Efforts", formatEfforts(entry.reasoningEfforts), "reasoningEfforts"],
    ["APIs", entry.apiKinds?.join(", "), "apiKinds"],
    ["Price", formatModelPrice(entry.pricing) ?? undefined, "pricing."],
    ["Defaults", formatDefaults(entry.defaults), "defaults."],
  ];
  return facts.filter((fact): fact is [string, string, string] => Boolean(fact[1]));
}

/// "From <file>", or "From <file> and <file>" when a fact's fields came from
/// several files.
function factSource(entry: Entry, field: string): string | undefined {
  const files = [...new Set(
    Object.entries(entry.fieldSources)
      .filter(([name]) => (field.endsWith(".") ? name.startsWith(field) : name === field))
      .map(([, file]) => file),
  )];
  if (files.length === 0) return undefined;
  return `From ${files.join(" and ")}`;
}

/// A model's entries side by side: by key, then the entry for any provider
/// before each provider's own.
function compareEntries(left: Entry, right: Entry): number {
  return left.key.localeCompare(right.key, undefined, { sensitivity: "base" })
    || Number(Boolean(left.providerId)) - Number(Boolean(right.providerId))
    || (left.providerId ?? "").localeCompare(right.providerId ?? "");
}

function entryId(entry: Entry): string {
  return `${entry.providerId ?? ""}/${entry.key}`;
}

function matchesSearch(entry: Entry, query: string): boolean {
  return [entry.key, entry.name, entry.providerId ?? "any provider", ...(entry.match ?? []).map((item) => item.pattern)]
    .some((value) => value?.toLowerCase().includes(query));
}

function yesNo(value: boolean): string {
  return value ? "Yes" : "No";
}

/// "922k in · 128k out", or "1M context · 64k out" when the entry gives no
/// input limit of its own.
function formatLimits(entry: Entry): string | undefined {
  const limits = entry.limits;
  if (!limits) return undefined;
  const parts = [
    limits.input
      ? `${formatTokenCount(limits.input)} in`
      : limits.context ? `${formatTokenCount(limits.context)} context` : undefined,
    limits.output ? `${formatTokenCount(limits.output)} out` : undefined,
  ].filter(Boolean);
  return parts.length ? parts.join(" · ") : undefined;
}

/// "none–xhigh" for a run of the usual levels, otherwise the values listed.
function formatEfforts(efforts: string[] | null | undefined): string | undefined {
  if (!efforts) return undefined;
  if (efforts.length === 0) return "no control";
  const positions = efforts.map((effort) => EFFORT_ORDER.indexOf(effort));
  // `minimal` is the one level most models skip, so a run may jump over it.
  const minimal = EFFORT_ORDER.indexOf("minimal");
  const contiguous = efforts.length > 2 && positions.every((position, index) => {
    if (position < 0 || index === 0) return position >= 0;
    const previous = positions[index - 1] ?? -1;
    return position === previous + 1 || (position === previous + 2 && previous + 1 === minimal);
  });
  return contiguous ? `${efforts[0]}–${efforts[efforts.length - 1]}` : efforts.join(", ");
}

function formatCompaction(policy: CompactionPolicy): string {
  switch (policy.mode) {
    case "disabled": return "compaction off";
    case "providerTriggered": return policy.compactThresholdTokens ? `provider compaction at ${formatTokenCount(policy.compactThresholdTokens)}` : "provider compaction";
    case "providerStandalone": return policy.compactThresholdTokens ? `standalone compaction at ${formatTokenCount(policy.compactThresholdTokens)}` : "standalone compaction";
  }
}

function formatDefaults(defaults: ModelSettingDefaultsView | undefined): string | undefined {
  if (!defaults) return undefined;
  const parts = [
    defaults.reasoningEffort ? `${defaults.reasoningEffort} effort` : undefined,
    defaults.maxOutputTokens ? `${formatTokenCount(defaults.maxOutputTokens)} max out` : undefined,
    defaults.compaction ? formatCompaction(defaults.compaction) : undefined,
  ].filter(Boolean);
  return parts.length ? parts.join(" · ") : undefined;
}
