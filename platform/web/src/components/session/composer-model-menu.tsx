import { Fragment, useRef, useState, type ReactNode } from "react";
import { DropdownCaretIcon, ModelIcon, SearchIcon, SelectedIcon } from "@/icons";
import { Button } from "@/components/ui/button";
import { InputGroup, InputGroupAddon, InputGroupInput } from "@/components/ui/input-group";
import { Popover, PopoverContent, PopoverTrigger } from "@/components/ui/popover";
import { cn } from "@/lib/utils";

export interface ModelMenuOption {
  value: string;
  label: string;
  group?: { id: string; name: string };
  description?: string | null;
  selected: boolean;
  sessionDefault?: boolean;
  onSelect: () => void;
}

export function ComposerModelMenu({ open, onOpenChange, ariaLabel, label, effortLabel, overridden,
  models, efforts, searchPlaceholder, onCustomModel, disabled, saving, notice, footer, finalFocus }: {
  open: boolean;
  onOpenChange: (open: boolean) => void;
  ariaLabel: string;
  label: string;
  effortLabel?: string;
  overridden?: boolean;
  models?: ModelMenuOption[];
  efforts?: ModelMenuOption[];
  searchPlaceholder?: string;
  onCustomModel?: (value: string) => void;
  disabled?: boolean;
  saving?: boolean;
  notice?: ReactNode;
  footer: ReactNode;
  finalFocus?: () => boolean;
}) {
  // Focus the panel on open so mobile keyboards stay closed until someone searches.
  const popup = useRef<HTMLDivElement>(null);
  const [query, setQuery] = useState("");
  const text = query.trim();
  const search = text.toLowerCase();
  const filtered = models?.filter(({ value, label }) => value.toLowerCase().includes(search) || label.toLowerCase().includes(search)) ?? [];
  const exact = filtered.find((option) => option.value === text);
  function pickSearchResult() {
    const result = exact ?? (filtered.length === 1 ? filtered[0] : undefined);
    if (result) result.onSelect();
    else if (onCustomModel) onCustomModel(text);
    else return;
    setQuery("");
  }

  return (
    <Popover open={open} onOpenChange={(next) => { setQuery(""); onOpenChange(next); }}>
      <PopoverTrigger render={
        <Button type="button" variant="ghost" size="sm" disabled={disabled} aria-label={ariaLabel}
          className="relative h-8 max-w-full min-w-0 shrink gap-1.5 px-2 text-xs font-medium" />
      }>
        <ModelIcon className="hidden size-3.5 text-muted-foreground @sm/composer:block" aria-hidden />
        <span className="min-w-0 max-w-28 truncate @sm/composer:max-w-48">{label}</span>
        {effortLabel && <>
          <span className="hidden text-muted-foreground/50 @sm/composer:inline" aria-hidden>·</span>
          <span className="hidden max-w-24 truncate text-muted-foreground @sm/composer:inline">{effortLabel}</span>
        </>}
        <DropdownCaretIcon className="size-3 text-muted-foreground" aria-hidden />
        {overridden && <span className="absolute top-1 right-1 size-1.5 rounded-full bg-primary" aria-hidden />}
      </PopoverTrigger>
      <PopoverContent ref={popup} initialFocus={popup} finalFocus={finalFocus} side="top" align="start" sideOffset={8}
        className={cn("overflow-hidden p-0", models && efforts ? "w-[min(34rem,calc(100vw-2rem))]" : "w-[min(24rem,calc(100vw-2rem))]")}>
        {notice}
        {(models || efforts) && (
          <div className="flex max-h-[min(22rem,calc(var(--available-height)-4rem))] min-h-0 flex-col sm:flex-row">
            {models && (
              <section aria-label="Model" className={cn("flex min-h-0 min-w-0 flex-1 flex-col p-1.5", efforts && "border-b sm:border-r sm:border-b-0")}>
                <h3 className="px-2 pt-1 pb-1.5 text-xs font-medium text-muted-foreground">Model</h3>
                <InputGroup className="mb-1.5 w-auto shrink-0">
                  <InputGroupAddon><SearchIcon aria-hidden /></InputGroupAddon>
                  <InputGroupInput value={query} onChange={(event) => setQuery(event.target.value)}
                    onKeyDown={(event) => {
                      if (event.key === "Enter" && text && !saving) {
                        event.preventDefault();
                        pickSearchResult();
                      }
                    }}
                    placeholder={searchPlaceholder ?? "Search models"} aria-label="Search models" />
                </InputGroup>
                <div role="radiogroup" aria-label="Model" className="min-h-0 flex-1 overflow-y-auto">
                  <Options options={filtered} disabled={saving} showModelId />
                  {text && !exact && onCustomModel && (
                    <Option checked={false} onSelect={() => { onCustomModel(text); setQuery(""); }}>
                      <span className="truncate">Use “{text}”</span>
                    </Option>
                  )}
                  {!filtered.length && (!text || !onCustomModel) && (
                    <p className="px-2 py-3 text-xs text-muted-foreground">{text ? "No matching models." : "No models were discovered."}</p>
                  )}
                </div>
              </section>
            )}
            {efforts && (
              <section aria-label="Reasoning effort" className={cn("flex min-h-0 flex-col overflow-y-auto p-1.5", models && "sm:w-48")}>
                <h3 className="px-2 pt-1 pb-1.5 text-xs font-medium text-muted-foreground">Reasoning effort</h3>
                <div role="radiogroup" aria-label="Reasoning effort">
                  <Options options={efforts} disabled={saving} />
                </div>
              </section>
            )}
          </div>
        )}
        <footer className="flex flex-wrap items-center gap-2 border-t px-3 py-2 text-xs text-muted-foreground">
          {footer}
        </footer>
      </PopoverContent>
    </Popover>
  );
}

function Options({ options, disabled, showModelId }: { options: ModelMenuOption[]; disabled?: boolean; showModelId?: boolean }) {
  return options.map((option, index) => (
    <Fragment key={option.value}>
      {option.group && option.group.id !== options[index - 1]?.group?.id && (
        <h4 className="px-2 py-1 text-xs font-medium text-muted-foreground">{option.group.name}</h4>
      )}
      <Option checked={option.selected} disabled={disabled} title={option.description ?? undefined} onSelect={option.onSelect}>
        <span className="flex min-w-0 flex-1 flex-col leading-tight">
          <span className="truncate">{option.label}</span>
          {showModelId && option.value !== option.label && <span className="truncate text-[11px] text-muted-foreground">{option.value}</span>}
        </span>
        {option.sessionDefault && <span className="shrink-0 rounded bg-foreground/10 px-1.5 py-0.5 text-[10px] font-medium text-muted-foreground">Session</span>}
      </Option>
    </Fragment>
  ));
}

function Option({ checked, disabled, title, onSelect, children }: {
  checked: boolean; disabled?: boolean; title?: string; onSelect: () => void; children: ReactNode;
}) {
  return (
    <button type="button" role="radio" aria-checked={checked} disabled={disabled} title={title} onClick={onSelect}
      className={cn(
        "flex min-h-8 w-full items-center gap-2 rounded-md px-2 py-1.5 text-left text-sm outline-none transition-colors focus-visible:inset-ring-1 focus-visible:inset-ring-ring disabled:opacity-50",
        checked ? "bg-foreground/10 font-medium" : "hover:bg-foreground/5",
      )}>
      {children}
      <SelectedIcon className={cn("size-3.5 shrink-0", checked ? "opacity-100" : "opacity-0")} aria-hidden />
    </button>
  );
}
