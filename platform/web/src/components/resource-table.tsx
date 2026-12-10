import { useRef, type ReactNode } from "react";
import { Link, useNavigate } from "react-router-dom";
import { LoadingIcon, RowLinkIcon } from "@/icons";
import { Badge } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import { Table, TableActionsCell, TableBody, TableCard, TableCell, TableHead, TableHeader, TableRow } from "@/components/ui/table";
import type { ResourceStatusInfo } from "@/lib/resource-status";
import { cn } from "@/lib/utils";

/** Inventory rows share their hierarchy and interaction; columns keep their domain meaning. */
export function ResourceTable({ label, columns, children }: {
  label: string;
  columns: string[];
  children: ReactNode;
}) {
  return (
    <TableCard>
      <Table aria-label={label} className="[&_td]:px-3 [&_td]:py-3 [&_th]:px-3">
        <TableHeader>
          <TableRow>
            {columns.map((column, index) => <TableHead key={column} scope="col"
              className={index > 0 && index < columns.length - 1 ? "hidden sm:table-cell" : undefined}>{column}</TableHead>)}
            <TableHead scope="col" className="w-0"><span className="sr-only">Details</span></TableHead>
          </TableRow>
        </TableHeader>
        <TableBody>{children}</TableBody>
      </Table>
    </TableCard>
  );
}

/// A row that opens a details dialog. `action` is an optional shortcut for the
/// row's most common action, beside the details button; it never opens the dialog.
export function ResourceRow({ name, onOpen, action, children }: {
  name: string;
  onOpen: (trigger: HTMLButtonElement | null) => void;
  action?: ReactNode;
  children: ReactNode;
}) {
  const triggerRef = useRef<HTMLButtonElement | null>(null);
  return (
    <TableRow className="cursor-action focus-within:bg-muted/50" onClick={(event) => {
      if (!(event.target as HTMLElement).closest("[data-row-action]")) onOpen(triggerRef.current);
    }}>
      {children}
      <TableActionsCell>
        {action && <span data-row-action className="mr-1 inline-flex">{action}</span>}
        <Button ref={triggerRef} variant="ghost" size="icon-sm" className="text-muted-foreground"
          aria-label={`Details for ${name}`} aria-haspopup="dialog">
          <RowLinkIcon aria-hidden="true" className="size-4" />
        </Button>
      </TableActionsCell>
    </TableRow>
  );
}

/// A row that opens its own page rather than a details dialog. The trailing
/// chevron is the real link (keyboard, middle-click, copy address); the rest
/// of the row forwards a plain click to it.
export function ResourceLinkRow({ name, to, children }: {
  name: string;
  to: string;
  children: ReactNode;
}) {
  const navigate = useNavigate();
  return (
    <TableRow className="cursor-action focus-within:bg-muted/50" onClick={(event) => {
      if (!(event.target as HTMLElement).closest("a, button")) navigate(to);
    }}>
      {children}
      <TableActionsCell>
        <Button nativeButton={false} variant="ghost" size="icon-sm" className="text-muted-foreground"
          aria-label={`Open ${name}`} render={<Link to={to} />}>
          <RowLinkIcon aria-hidden="true" className="size-4" />
        </Button>
      </TableActionsCell>
    </TableRow>
  );
}

export function ResourceIdentityCell({ name, subtitle, mono = false, icon, compactDescription, badge }: {
  name: string;
  subtitle?: string;
  mono?: boolean;
  icon?: ReactNode;
  compactDescription?: string;
  /// A marker under the name, such as the template that owns the resource.
  badge?: ReactNode;
}) {
  // A subtitle repeating the name is dropped, unless it is an identifier,
  // which is worth showing even when it matches the name.
  const secondary = mono || subtitle?.trim().toLocaleLowerCase() !== name.trim().toLocaleLowerCase() ? subtitle : undefined;
  return (
    <TableCell className="max-w-40 sm:max-w-72">
      <div className="flex min-w-0 items-center gap-3">
        {icon && <span aria-hidden="true" className="shrink-0">{icon}</span>}
        <div className="grid min-w-0 gap-0.5">
          <span className="truncate font-medium" title={name}>{name}</span>
          {secondary && <span className={cn("truncate text-xs text-muted-foreground", mono && "font-mono", compactDescription && "hidden sm:block")} title={secondary}>{secondary}</span>}
          {compactDescription && <span className="truncate text-xs text-muted-foreground sm:hidden" title={compactDescription}>{compactDescription}</span>}
          {badge}
        </div>
      </div>
    </TableCell>
  );
}

export function ResourceValue({ children, description, mono = false }: {
  children: string;
  description?: string;
  mono?: boolean;
}) {
  return (
    <div className="grid min-w-0 gap-0.5 text-muted-foreground">
      <span className={cn("truncate", mono && "font-mono text-xs")} title={children}>{children}</span>
      {description && <span className="truncate text-xs" title={description}>{description}</span>}
    </div>
  );
}

export function ResourceStatusBadge({ status }: { status: ResourceStatusInfo }) {
  return (
    <Badge variant={status.tone === "positive" ? "secondary" : "outline"} className={cn(
      status.tone === "warning" && "border-amber-600/35 text-amber-700 dark:text-amber-400",
      status.tone === "danger" && "border-destructive/50 text-destructive",
      status.tone === "neutral" && "text-muted-foreground",
    )}>
      {status.tone === "pending" && <LoadingIcon aria-hidden="true" className="animate-spin motion-reduce:animate-none" />}
      {status.label}
    </Badge>
  );
}

export function ResourceStatus({ status }: { status: ResourceStatusInfo }) {
  return (
    <div className="grid gap-1">
      <ResourceStatusBadge status={status} />
      {status.description && <p className="max-w-56 whitespace-normal text-xs text-muted-foreground">{status.description}</p>}
    </div>
  );
}
