import { PreviewIcon } from "@/icons";
import { MarkdownContent } from "@/components/session/markdown-content";
import type { FileFacts, FileModeProps, FileProvider } from "../types";
import { effectiveMediaType } from "../media-types";
import { SOURCE_MODE, isText } from "./text";
import { splitFrontMatter, type FrontMatter } from "./front-matter";

/// The Markdown rendered: the draft where there is one, so a change shows
/// before it is saved.
function MarkdownPreview({ content, editing }: FileModeProps) {
  const value = editing?.value ?? content;
  const text = value.kind === "text" ? value.text : "";
  const front = splitFrontMatter(text);
  return (
    <div className="mx-auto max-w-5xl p-4">
      {front && <FrontMatterView front={front} />}
      <MarkdownContent>{front ? front.body : text}</MarkdownContent>
    </div>
  );
}

/// A file's front matter, such as a skill's name and description, as a
/// compact list of its fields, or as written when it is more than fields.
function FrontMatterView({ front }: { front: FrontMatter }) {
  return (
    <div className="mb-4 rounded-md border bg-muted/40 px-3 py-2 text-sm">
      {front.fields
        ? (
          <dl className="grid grid-cols-[auto_1fr] gap-x-4 gap-y-1">
            {front.fields.map(([key, value], index) => (
              <div key={`${index}:${key}`} className="contents">
                <dt className="font-mono text-xs leading-5 text-muted-foreground">{key}</dt>
                <dd className="min-w-0 break-words">{value}</dd>
              </div>
            ))}
          </dl>
        )
        : <pre className="overflow-x-auto font-mono text-xs whitespace-pre-wrap">{front.raw}</pre>}
    </div>
  );
}

const MARKDOWN_TYPES = new Set(["text/markdown", "text/x-markdown"]);
const MARKDOWN_EXTENSIONS = new Set(["md", "markdown"]);

/// Markdown by its media type, or by its extension where the recorded type
/// only says text.
function isMarkdown(file: FileFacts): boolean {
  const type = effectiveMediaType(file) ?? "";
  return MARKDOWN_TYPES.has(type) || (MARKDOWN_EXTENSIONS.has(file.extension) && type.startsWith("text/"));
}

/// Markdown: rendered (the default) or its source, editable.
export const markdownProvider: FileProvider = {
  id: "markdown",
  label: "Markdown",
  match: (file) => (isMarkdown(file) && isText(file) ? 80 : null),
  content: "text",
  modes: [
    {
      id: "preview",
      label: "Preview",
      icon: PreviewIcon,
      hint: "Preview Markdown",
      // Shows the draft, but is not where it is changed.
      editable: false,
      component: MarkdownPreview,
    },
    SOURCE_MODE,
  ],
};
