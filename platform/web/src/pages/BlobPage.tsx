import { useEffect, useMemo, useState } from "react";
import { Link, useParams, useSearchParams } from "react-router-dom";
import { useQuery } from "@tanstack/react-query";
import { CopiedIcon, CopyLinkIcon, DownloadIcon, UnknownFileIcon } from "@/icons";
import { validWorkspaceTransferPath } from "@lightspeed-ai/platform-shared";
import { api, type SessionView, type WorkspaceTree, type VfsTreeEntry } from "@/api";
import { LoadingNote, UniverseNotFound } from "@/components/page";
import { ReadError } from "@/components/read-error";
import { Button } from "@/components/ui/button";
import { copyText } from "@/lib/copy-text";
import { MarkdownViewToggle } from "@/components/markdown-view-toggle";
import { MarkdownContent } from "@/components/session/markdown-content";
import { formatBytes } from "@/lib/composer-attachments";
import { blobContentUrl, MAX_PREVIEW_BYTES, readBlobPreview, saveDownload } from "@/lib/blob-preview";
import { blobView, type BlobView } from "@/lib/blob-view";
import { useActionPermissions } from "@/lib/permissions";
import { useActiveUniverse } from "@/lib/universes";
import { useDocumentTitle } from "@/lib/document-title";

/// One stored blob, addressed by its digest within the universe: stored
/// text, instructions, catalogs, and media the model was shown. Links carry
/// a name, a type, and their source session or workspace as display hints.
export function BlobPage() {
  const { universe, handle, isLoading } = useActiveUniverse();
  const permissions = useActionPermissions(universe?.id);
  const { digest } = useParams<{ digest: string }>();
  if (isLoading) return <LoadingNote />;
  if (!universe || !permissions.can("read")) {
    return <div className="p-6"><UniverseNotFound handle={handle} /></div>;
  }
  if (!digest || !/^[a-f0-9]{64}$/.test(digest)) {
    return <p className="p-6 text-sm text-muted-foreground">This is not a blob address.</p>;
  }
  return <BlobDetail key={`${universe.id}/${digest}`} universeId={universe.id} handle={handle!} digest={digest} />;
}

function BlobDetail({ universeId, handle, digest }: { universeId: string; handle: string; digest: string }) {
  const [preview, setPreview] = useState(false);
  const [search] = useSearchParams();
  const name = search.get("name")?.trim() || undefined;
  const hint = search.get("type")?.trim() || undefined;
  const session = search.get("session")?.trim() || undefined;
  const workspace = search.get("workspace")?.trim() || undefined;
  const path = search.get("path") || undefined;
  const blob = useQuery({
    queryKey: ["blob", universeId, digest, hint],
    queryFn: ({ signal }) => readBlobPreview(universeId, `sha256:${digest}`, signal, head => blobView(head, hint, true).kind !== "binary"),
    staleTime: Infinity,
  });
  const bytes = blob.data?.bytes;
  const view = useMemo(() => (bytes ? blobView(bytes, hint) : null), [bytes, hint]);
  const title = name ?? `sha256:${digest.slice(0, 12)}…`;
  useDocumentTitle([title]);

  return (
    <div className="flex min-h-0 min-w-0 flex-1 flex-col">
      <header className="sticky top-0 z-10 flex min-h-12 shrink-0 flex-wrap items-center gap-3 border-b bg-background px-4 py-2">
        <div className="min-w-0 flex-1 basis-full sm:basis-auto">
          <div className="flex min-w-0 items-baseline gap-2">
            <h1 className="truncate text-sm font-semibold" title={title}>{title}</h1>
            <span className="shrink-0 text-xs text-muted-foreground">
              {[view && typeLabel(view), blob.data && formatBytes(blob.data.size)].filter(Boolean).join(" · ")}
            </span>
          </div>
          {session && <LinkedFrom universeId={universeId} handle={handle} sessionId={session} />}
          {workspace && <LinkedFromWorkspace universeId={universeId} handle={handle} workspaceId={workspace} path={path} />}
        </div>
        <CopyLink />
        {view?.kind === "text" && <MarkdownViewToggle preview={preview} onPreviewChange={setPreview} />}
        {blob.data && <Button variant="outline" size="sm" onClick={() => void saveDownload(blobContentUrl(universeId, `sha256:${digest}`), name ?? `${digest.slice(0, 12)}${view ? extension(view) : ""}`)}><DownloadIcon data-icon="inline-start" />Download</Button>}
      </header>
      <div className="min-h-0 flex-1 overflow-auto">
        {blob.isLoading && <LoadingNote />}
        {blob.data?.bytes === null && <p className="p-6 text-sm text-muted-foreground">{blob.data.size > MAX_PREVIEW_BYTES ? "This file exceeds the preview limit." : "This blob has no preview."} Download it to open it locally.</p>}
        {blob.error && <ReadError error={blob.error} className="p-6" />}
        {bytes && view && <BlobBody bytes={bytes} view={view} name={title} preview={preview} />}
      </div>
    </div>
  );
}

/// The session a link was followed from. The page opens in a new tab, so
/// this is where it came from rather than a way back; a session the viewer
/// cannot read is named by its id without a link.
function LinkedFrom({ universeId, handle, sessionId }: { universeId: string; handle: string; sessionId: string }) {
  const source = useQuery({
    queryKey: ["session", universeId, sessionId],
    queryFn: () => api<SessionView>("GET", `/api/ui/universes/${universeId}/sessions/${encodeURIComponent(sessionId)}`),
    retry: false,
  });
  const label = source.data?.displayName?.trim() || `${sessionId.slice(0, 18)}${sessionId.length > 18 ? "…" : ""}`;
  return (
    <p className="truncate text-xs text-muted-foreground">
      Linked from session:{" "}
      {source.error
        ? <span className="font-mono" title={sessionId}>{label}</span>
        : <Link to={`/u/${handle}/sessions/${encodeURIComponent(sessionId)}`} title={label}
            className="font-medium text-foreground underline-offset-2 hover:underline">{label}</Link>}
    </p>
  );
}

function LinkedFromWorkspace({ universeId, handle, workspaceId, path }: {
  universeId: string; handle: string; workspaceId: string; path?: string;
}) {
  const source = useQuery({
    queryKey: ["workspace-tree", universeId, workspaceId],
    queryFn: () => api<WorkspaceTree>("GET", `/api/ui/universes/${universeId}/workspaces/${encodeURIComponent(workspaceId)}/tree`),
    retry: false,
  });
  const label = source.data?.workspace.displayName?.trim() || workspaceId;
  const workspaceHref = `/u/${handle}/workspaces/${encodeURIComponent(workspaceId)}`;
  let entry: VfsTreeEntry | undefined;
  if (source.data && path && validWorkspaceTransferPath(path)) {
    entry = { kind: "directory", entries: source.data.manifest.root.entries };
    for (const segment of path.split("/")) {
      entry = entry?.kind === "directory" && Object.hasOwn(entry.entries, segment)
        ? entry.entries[segment] : undefined;
    }
  }
  const available = source.data && !source.error;
  const linkClass = "font-medium text-foreground underline-offset-2 hover:underline";
  return (
    <p className="truncate text-xs text-muted-foreground">
      Linked from workspace:{" "}
      {available
        ? <Link to={workspaceHref} title={label} className={linkClass}>{label}</Link>
        : <span title={workspaceId}>{label}</span>}
      {path && <>{" / "}{available && entry?.kind === "file"
        ? <Link to={`${workspaceHref}/files/${path.split("/").map(encodeURIComponent).join("/")}`} title={path} className={linkClass}>{path}</Link>
        : <span title={path}>{path}</span>}</>}
    </p>
  );
}

function BlobBody({ bytes, view, name, preview }: { bytes: Uint8Array; view: BlobView; name: string; preview: boolean }) {
  const url = useObjectUrl(bytes, view.kind === "image" || view.kind === "pdf" ? view.mime : null);
  switch (view.kind) {
    case "image":
      return (
        <div className="flex justify-center p-6">
          {url && <img src={url} alt={name} className="max-w-full rounded-lg border bg-[repeating-conic-gradient(var(--muted)_0_25%,transparent_0_50%)] bg-size-[16px_16px] object-contain" />}
        </div>
      );
    case "pdf":
      return url ? <iframe src={url} title={name} className="block h-full min-h-[70vh] w-full border-0" /> : null;
    case "text":
      return <div className="mx-auto max-w-5xl px-6 py-6">
        {preview ? <MarkdownContent>{view.text}</MarkdownContent> : <TextBlock text={view.text} />}
      </div>;
    case "binary":
      return (
        <div className="flex flex-col items-center gap-2 p-12 text-sm text-muted-foreground">
          <UnknownFileIcon className="size-6" />
          <p>This blob has no preview. Download it to open it.</p>
        </div>
      );
  }
}

function TextBlock({ text }: { text: string }) {
  return <pre className="font-mono text-[13px] leading-relaxed whitespace-pre-wrap [overflow-wrap:anywhere]">{text}</pre>;
}

/// An object URL for bytes the browser renders itself (images and PDFs),
/// revoked when the view changes or unmounts.
function useObjectUrl(bytes: Uint8Array, mime: string | null): string | null {
  const [url, setUrl] = useState<string | null>(null);
  useEffect(() => {
    if (!mime || typeof URL.createObjectURL !== "function") return;
    const next = URL.createObjectURL(new Blob([bytes as BlobPart], { type: mime }));
    setUrl(next);
    return () => { URL.revokeObjectURL(next); setUrl(null); };
  }, [bytes, mime]);
  return url;
}

function CopyLink() {
  const [feedback, setFeedback] = useState<"Copied" | "Copy failed">();
  useEffect(() => {
    if (!feedback) return;
    const timer = window.setTimeout(() => setFeedback(undefined), 1600);
    return () => window.clearTimeout(timer);
  }, [feedback]);
  return (
    <Button type="button" variant="ghost" size="sm" onClick={() => {
      void copyText(window.location.href).then(() => setFeedback("Copied"), () => setFeedback("Copy failed"));
    }}>
      {feedback === "Copied" ? <CopiedIcon data-icon="inline-start" /> : <CopyLinkIcon data-icon="inline-start" />}
      {feedback ?? "Copy link"}
    </Button>
  );
}

const TEXT_LABELS: Record<string, string> = {
  "text/plain": "Text", "text/markdown": "Markdown", "text/csv": "CSV", "application/json": "JSON",
};
const TEXT_EXTENSIONS: Record<string, string> = {
  "text/markdown": ".md", "text/csv": ".csv", "application/json": ".json",
};

function typeLabel(view: BlobView): string {
  switch (view.kind) {
    case "image": return view.mime.replace("image/", "").toUpperCase();
    case "pdf": return "PDF";
    case "text": return TEXT_LABELS[view.mime] ?? view.mime;
    case "binary": return "Binary";
  }
}

function extension(view: BlobView): string {
  switch (view.kind) {
    case "image": return `.${view.mime.replace("image/", "").replace("jpeg", "jpg")}`;
    case "pdf": return ".pdf";
    case "text": return TEXT_EXTENSIONS[view.mime] ?? ".txt";
    case "binary": return "";
  }
}
