import { useEffect, useState, type ComponentProps } from "react";
import { CopiedIcon, CopyIcon } from "@/icons";
import { Button } from "@/components/ui/button";
import { copyText } from "@/lib/copy-text";
import { cn } from "@/lib/utils";

/// How long the copy button says how the copy went.
const COPIED_MS = 1600;

/// A block of code, configuration or output, with a label naming its
/// language and a button that copies all of it. Nothing is highlighted: the
/// language is only a label. Lines that do not fit scroll sideways, or wrap
/// with `wrap`. Give it a maximum height and the code scrolls under the
/// header.
export function CodeBlock({ code, language = "Text", wrap = false, className, ...props }: Omit<ComponentProps<"div">, "children"> & {
  code: string;
  /** What the header says: a language, a file name or what the text is. */
  language?: string;
  /** Wrap long lines, for logs and messages; code and commands scroll sideways. */
  wrap?: boolean;
}) {
  const [copied, setCopied] = useState<"yes" | "failed">();
  useEffect(() => {
    if (!copied) return;
    const timer = setTimeout(() => setCopied(undefined), COPIED_MS);
    return () => clearTimeout(timer);
  }, [copied]);
  // It only says "Copied" once the clipboard has taken the text.
  const label = copied === "yes" ? "Copied" : copied === "failed" ? "Copy failed" : "Copy";
  return (
    <div
      data-slot="code-block"
      className={cn("flex min-w-0 flex-col overflow-hidden rounded-lg border bg-muted/50 text-left text-foreground", className)}
      {...props}
    >
      <div className="flex h-8 shrink-0 items-center justify-between gap-2 border-b pr-1 pl-3">
        <span className="min-w-0 truncate text-xs font-medium text-muted-foreground">{language}</span>
        <Button
          size="icon-xs"
          variant="ghost"
          aria-label={label}
          title={label}
          className={cn(copied === "failed" && "text-destructive hover:text-destructive")}
          onClick={() => copyText(code).then(() => setCopied("yes"), () => setCopied("failed"))}
        >
          {copied === "yes" ? <CopiedIcon /> : <CopyIcon />}
        </Button>
      </div>
      <pre className={cn("min-h-0 flex-1 overflow-auto p-3 font-mono text-xs leading-relaxed", wrap && "whitespace-pre-wrap wrap-anywhere")}>
        <code>{code}</code>
      </pre>
    </div>
  );
}

/// Code inside running text: a name, a value or a short command. It takes
/// its size from the text around it.
export function InlineCode({ className, ...props }: ComponentProps<"code">) {
  return (
    <code
      data-slot="inline-code"
      className={cn("rounded-sm border bg-muted/60 box-decoration-clone px-1 py-0.5 font-mono text-[0.85em] wrap-anywhere text-foreground", className)}
      {...props}
    />
  );
}
