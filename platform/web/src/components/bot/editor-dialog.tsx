import { useRef, type ReactNode } from "react";
import { HelpMenu } from "@/components/ui/help-menu";
import {
  Dialog,
  DialogContent,
  DialogDescription,
  DialogHeader,
  DialogTitle,
} from "@/components/ui/dialog";
import { cn } from "@/lib/utils";

export function BotEditorDialog({
  open,
  onOpenChange,
  icon,
  title,
  description,
  contentClassName,
  manualTitle,
  starscape = false,
  warp = false,
  children,
}: {
  open: boolean;
  onOpenChange: (open: boolean) => void;
  icon?: ReactNode;
  title: string;
  description: string;
  contentClassName?: string;
  manualTitle?: string;
  /** The starscape on the backdrop, for a dialog that creates (see DialogContent). */
  starscape?: boolean;
  /** Sends it off into the stars (see DialogContent). */
  warp?: boolean;
  children: ReactNode;
}) {
  const scope = useRef<HTMLDivElement>(null);
  return (
    <Dialog open={open} onOpenChange={onOpenChange}>
      <DialogContent
        ref={scope}
        starscape={starscape}
        warp={warp}
        className={cn(
          "flex h-dvh w-screen max-w-none flex-col gap-0 overflow-hidden rounded-none p-0 sm:h-[min(90dvh,900px)] sm:w-[calc(100%-2rem)] sm:max-w-6xl sm:rounded-xl",
          contentClassName,
        )}
      >
        <DialogHeader className={cn("shrink-0 border-b px-5 py-4", manualTitle ? "pr-24" : "pr-14")}>
          <div className="flex min-w-0 items-center gap-3">
            {icon && <div className="shrink-0">{icon}</div>}
            <div className="min-w-0">
              <DialogTitle>{title}</DialogTitle>
              <DialogDescription>{description}</DialogDescription>
            </div>
          </div>
        </DialogHeader>
        {children}
        {manualTitle && <HelpMenu scope={scope} manualTitle={manualTitle} variant="ghost" className="absolute top-4 right-13" />}
      </DialogContent>
    </Dialog>
  );
}
