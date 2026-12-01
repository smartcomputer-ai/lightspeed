import { useState, type ReactNode } from "react";
import { LoadingIcon } from "@/icons";
import { Button } from "@/components/ui/button";
import { BlobTooLarge } from "@/lib/blob-preview";
import { formatBytes } from "@/lib/composer-attachments";

export type FullTextLoader = (blobRef: string) => Promise<string>;

export function ExpandableContent({
  text,
  truncated = false,
  blobRef,
  loadFullText,
  children,
}: {
  text: string;
  truncated?: boolean;
  blobRef?: string;
  loadFullText?: FullTextLoader;
  children: (text: string) => ReactNode;
}) {
  const [fullText, setFullText] = useState<string | null>(null);
  const [loading, setLoading] = useState(false);
  const [error, setError] = useState<unknown>(null);
  const expandable = truncated && Boolean(blobRef && loadFullText);

  const expand = () => {
    if (!blobRef || !loadFullText || loading) return;
    setLoading(true);
    setError(null);
    void loadFullText(blobRef)
      .then(setFullText)
      .catch((reason: unknown) => {
        setError(reason ?? new Error("unknown error"));
      })
      .finally(() => setLoading(false));
  };

  return (
    <div className="min-w-0">
      {children(fullText ?? text)}
      {truncated && fullText === null && (
        <div className="mt-1.5 flex items-center gap-2 text-xs text-muted-foreground">
          <span>Truncated preview.</span>
          {expandable && (
            <Button variant="link" size="xs" className="h-auto px-0" disabled={loading} onClick={expand}>
              {loading && <LoadingIcon className="animate-spin" />}
              {loading ? "Loading…" : "Expand full entry"}
            </Button>
          )}
        </div>
      )}
      {error instanceof BlobTooLarge ? (
        <p className="mt-1 text-xs text-muted-foreground">
          The full entry is {formatBytes(error.size)}, too large to show here.
          {error.href && <>{" "}<a className="underline underline-offset-2 hover:text-foreground" href={error.href} target="_blank" rel="noreferrer">Open it</a> to view or download it.</>}
        </p>
      ) : error != null && (
        <p className="mt-1 text-xs text-destructive">Could not expand: {error instanceof Error ? error.message : String(error)}</p>
      )}
    </div>
  );
}
