import { useEffect, useState } from "react";
import { CopiedIcon, CopyIcon } from "@/icons";
import { Button } from "@/components/ui/button";
import { copyText } from "@/lib/copy-text";
import { cn } from "@/lib/utils";

/// A titled monospace block with a copy button in its header.
export function CodeCopy({ code, title, label = "Copy", className }: { code: string; title: string; label?: string; className?: string }) {
  const [state, setState] = useState<"idle" | "copied" | "failed">("idle");
  useEffect(() => {
    if (state === "idle") return;
    const timer = setTimeout(() => setState("idle"), 1600);
    return () => clearTimeout(timer);
  }, [state]);
  return (
    <div className={cn("grid min-w-0 overflow-hidden rounded-lg border bg-muted/50", className)}>
      <div className="flex items-center justify-between gap-2 border-b px-3 py-1.5">
        <span className="text-xs font-medium text-muted-foreground">{title}</span>
        <Button
          size="xs"
          variant="outline"
          onClick={() => copyText(code).then(() => setState("copied"), () => setState("failed"))}
        >
          {state === "copied" ? <CopiedIcon data-icon="inline-start" /> : <CopyIcon data-icon="inline-start" />}
          {state === "copied" ? "Copied" : state === "failed" ? "Copy failed" : label}
        </Button>
      </div>
      <pre className="max-h-80 overflow-auto p-3 font-mono text-xs leading-relaxed whitespace-pre-wrap wrap-anywhere">{code}</pre>
    </div>
  );
}
