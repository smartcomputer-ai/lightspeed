import { createContext, useContext, useRef, useState, type ReactNode, type RefObject } from "react";
import { createPortal } from "react-dom";
import { Dialog, DialogContent, DialogDescription, DialogHeader, DialogTitle } from "@/components/ui/dialog";
import { cn } from "@/lib/utils";

/// Where a details dialog's actions go: its footer, once it is mounted
/// (null before then). Undefined outside a details dialog.
const FooterContext = createContext<HTMLElement | null | undefined>(undefined);

/// A resource's details: a header, a body that scrolls, and a footer below
/// it, across the dialog's full width, that holds its `ResourceActions`
/// wherever in the body they are written. Without actions there is no
/// footer.
export function ResourceDetailsDialog({ open, onOpenChange, title, description, icon, finalFocus, children }: {
  open: boolean;
  onOpenChange: (open: boolean) => void;
  title: string;
  description: ReactNode;
  icon?: ReactNode;
  finalFocus?: RefObject<HTMLElement | null>;
  children: ReactNode;
}) {
  const contentRef = useRef<HTMLDivElement | null>(null);
  const [footer, setFooter] = useState<HTMLDivElement | null>(null);
  return (
    <Dialog open={open} onOpenChange={onOpenChange}>
      <DialogContent ref={contentRef} initialFocus={contentRef}
        className="flex max-h-[min(90dvh,860px)] flex-col gap-0 overflow-hidden p-0 sm:max-w-2xl" finalFocus={finalFocus}>
        <DialogHeader className="shrink-0 border-b p-6 pr-14">
          <DialogTitle className="flex min-w-0 items-center gap-2">
            {icon && <span aria-hidden="true" className="shrink-0">{icon}</span>}
            <span className="min-w-0 break-words">{title}</span>
          </DialogTitle>
          <DialogDescription>{description}</DialogDescription>
        </DialogHeader>
        <FooterContext.Provider value={footer}>
          <div className="grid min-h-0 gap-6 overflow-y-auto p-6">{children}</div>
        </FooterContext.Provider>
        <div ref={setFooter} data-slot="resource-details-footer" className="grid shrink-0 gap-2 border-t p-4 empty:hidden" />
      </DialogContent>
    </Dialog>
  );
}

export function ResourceDetailsGrid({ children }: { children: ReactNode }) {
  return <dl className="grid gap-x-8 gap-y-4 sm:grid-cols-2">{children}</dl>;
}

export function ResourceDetail({ label, children, mono = false }: { label: string; children: ReactNode; mono?: boolean }) {
  return (
    <div className="min-w-0">
      <dt className="text-xs font-medium text-muted-foreground">{label}</dt>
      <dd className={cn("mt-1 break-words text-sm [overflow-wrap:anywhere]", mono && "font-mono text-xs")}>{children}</dd>
    </div>
  );
}

/// A details dialog's actions, shown in its footer so they stay in reach
/// however long the details are. An error for them can go first, with
/// `basis-full`, to sit above the buttons. Outside a details dialog they
/// close the content they follow, under a line.
export function ResourceActions({ children }: { children: ReactNode }) {
  const footer = useContext(FooterContext);
  if (footer === undefined) return <div className="flex flex-wrap items-center gap-2 border-t pt-4">{children}</div>;
  if (footer === null) return null;
  return createPortal(<div className="flex flex-wrap items-center gap-2">{children}</div>, footer);
}
