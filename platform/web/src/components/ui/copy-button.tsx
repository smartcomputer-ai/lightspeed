import { useEffect, useState } from "react";
import { CopiedIcon, CopyIcon, WarningIcon } from "@/icons";
import { Button, type ButtonVariant } from "@/components/ui/button";
import { WithTooltip } from "@/components/ui/tooltip";
import { copyText } from "@/lib/copy-text";
import { cn } from "@/lib/utils";

/// A compact copy action for a code block, identifier or URL.
export function CopyButton({ text, label = "Copy", copiedLabel = "Copied", size = "icon-xs", variant = "ghost", className }: {
  text: string;
  label?: string;
  copiedLabel?: string;
  size?: "icon" | "icon-xs";
  variant?: ButtonVariant;
  className?: string;
}) {
  const [result, setResult] = useState<{ text: string; ok: boolean }>();
  useEffect(() => {
    if (!result) return;
    const timer = setTimeout(() => setResult(undefined), 1600);
    return () => clearTimeout(timer);
  }, [result]);
  // A preview can expand or update while the clipboard request is in flight.
  const current = result?.text === text ? result : undefined;
  const feedback = !current ? label : current.ok ? copiedLabel : "Copy failed";
  const Icon = !current ? CopyIcon : current.ok ? CopiedIcon : WarningIcon;
  return (
    <WithTooltip content={feedback}>
      <Button
        type="button"
        size={size}
        variant={variant}
        aria-label={feedback}
        className={cn(className, current?.ok === false && "text-destructive hover:text-destructive")}
        onClick={() => copyText(text).then(() => setResult({ text, ok: true }), () => setResult({ text, ok: false }))}
      >
        <Icon />
      </Button>
    </WithTooltip>
  );
}
