import { createContext, useContext, useId, useLayoutEffect, useRef, useState } from "react";
import { BotEventIcon, CancelIcon, InboxIcon, LoadingIcon, ShowLessIcon, ShowMoreIcon, WarningIcon } from "@/icons";
import { Bubble, BubbleContent } from "@/components/ui/bubble";
import { Button } from "@/components/ui/button";
import { Marker, MarkerContent, MarkerIcon } from "@/components/ui/marker";
import { Message, MessageContent } from "@/components/ui/message";
import { MarkdownContent } from "@/components/session/markdown-content";
import { RunOutcomeLine } from "@/components/session/run-stats";
import type { FullTextLoader } from "@/components/session/expandable-content";
import { ReasoningTrace, ToolGroupTrace } from "@/components/session/tool-trace";
import { TranscriptLinksContext } from "@/components/session/transcript-links";
import type { TranscriptMessageAuthor } from "@lightspeed-ai/sdk";
import { type TranscriptEntry, type TranscriptMedia } from "@/lib/sessions/transcript";
import { useAuthorName } from "@/lib/people";
import { usePermissionIdentity } from "@/lib/permissions";
import { relativeResourceTime, resourceTimestamp } from "@/lib/resource-status";
import { MediaStrip } from "@/components/session/media";
import { QuestionRow } from "@/components/session/interaction-cards";
import { cn } from "@/lib/utils";
import { TranscriptEntrance } from "./transcript-motion";
import { ReplyCopyMenu } from "./reply-copy-menu";
import { revealSlot, useTextReveal } from "./text-reveal";

/// Full-width transcript rows without avatars. User inputs use muted bands,
/// headed by their author and time when somebody other than the viewer sent
/// them; assistant output is plain rendered text, with compact tool and
/// lifecycle markers.

/// What the page offers for a message no model received: the input its run
/// recorded goes back into the composer, to be fixed and sent again. Absent
/// for a caller who may not send and in a closed session; rows deep in
/// memoized run sections read it here.
export interface UndeliveredResend {
  onResend: (runId: string) => void;
  /// The run whose input is being read back for the composer.
  loadingRunId?: string | null;
  /// Why the composer cannot take the message right now.
  blockedReason?: string;
}

export const UndeliveredResendContext = createContext<UndeliveredResend | null>(null);

export function TranscriptEntryView({
  entry,
  loadFullText,
  showRunStatistics = false,
  copyable = false,
}: {
  entry: TranscriptEntry;
  loadFullText?: FullTextLoader;
  showRunStatistics?: boolean;
  copyable?: boolean;
}) {
  switch (entry.kind) {
    case "agent-note":
      return <UserBand text={entry.text} senderSessionId={entry.senderSessionId} />;
    case "message":
      return entry.role === "user" ? (
        <TranscriptEntrance motionKey={entry.key} immediate={entry.local}>
          <UserBand
            text={entry.text}
            origin={entry.origin}
            steering={entry.steering === true}
            media={entry.media}
            author={entry.author}
            sentAtMs={entry.sentAtMs}
            undelivered={entry.undelivered === true}
            resendRunId={resendableRunId(entry)}
          />
        </TranscriptEntrance>
      ) : (
        <AssistantMessage entry={entry} copyable={copyable} />
      );
    case "system":
      return <SystemChips entries={[entry]} />;
    case "reasoning":
      return <Reasoning entry={entry} />;
    case "tool-group":
      return <ToolGroupTrace group={entry} loadFullText={loadFullText} />;
    case "run-summary":
      return <RunOutcomeLine summary={entry} showStatistics={showRunStatistics} />;
    case "question":
      return <QuestionRow entry={entry} />;
    case "marker":
      return entry.tone === "error" ? (
        <Marker className="text-destructive" role="alert">
          <MarkerIcon>
            <WarningIcon />
          </MarkerIcon>
          <MarkerContent>{entry.text}</MarkerContent>
        </Marker>
      ) : (
        <Marker variant="separator" role={entry.pending ? "status" : undefined}>
          {entry.pending && <MarkerIcon><LoadingIcon className="animate-spin" /></MarkerIcon>}
          <MarkerContent>{entry.text}</MarkerContent>
        </Marker>
      );
  }
}

/// The run whose recorded input can go back into the composer: a withdrawn
/// message somebody typed to start a run. The run record does not hold
/// steering input, and a delivered bot event is not the reader's to resend.
function resendableRunId(entry: Extract<TranscriptEntry, { kind: "message" }>): string | undefined {
  return entry.undelivered && !entry.steering && entry.origin !== "event" ? entry.runId : undefined;
}

/// Assistant text. While it streams it is written out at a steady pace with
/// its newest words fading in, and the committed message that replaces a
/// draft carries on from the same word without a second entrance.
function AssistantMessage({ entry, copyable }: {
  entry: Extract<TranscriptEntry, { kind: "message" }>;
  copyable: boolean;
}) {
  const contentRef = useRef<HTMLDivElement>(null);
  const reveal = useTextReveal(entry.key, entry.text, revealSlot(entry.runId, "assistant"));
  const written = reveal.text.length === entry.text.length;
  return (
    <TranscriptEntrance motionKey={entry.key} immediate={entry.local || reveal.writing}>
      <Message>
        <MessageContent className={copyable ? "pr-12" : undefined}>
          <Bubble variant="ghost" className="max-w-full">
            <BubbleContent>
              <div ref={contentRef}>
                <MarkdownContent freshFrom={reveal.freshFrom}>{reveal.text}</MarkdownContent>
                {written && entry.citations?.length ? (
                  <div className="mt-3 flex flex-wrap gap-2 border-t pt-3 pb-1 text-xs text-muted-foreground">
                    <span className="font-medium">Sources</span>{" "}
                    {entry.citations.map((citation, index) => (
                      <a key={`${citation.url}:${index}`} href={citation.url} target="_blank" rel="noreferrer"
                        title={citation.citedText ?? undefined} className="text-primary underline underline-offset-4">
                        {citation.title || citationHost(citation.url)}{" "}
                      </a>
                    ))}
                  </div>
                ) : null}
              </div>
            </BubbleContent>
          </Bubble>
        </MessageContent>
        {copyable && <ReplyCopyMenu contentRef={contentRef} text={entry.text} citations={entry.citations} />}
      </Message>
    </TranscriptEntrance>
  );
}

/// Thinking is written at the same pace as a reply, without the fade: it is
/// secondary text, usually read through its one-line title.
function Reasoning({ entry }: { entry: Extract<TranscriptEntry, { kind: "reasoning" }> }) {
  const reveal = useTextReveal(entry.key, entry.text, revealSlot(entry.runId, "reasoning"));
  return <ReasoningTrace text={reveal.text} title={entry.text} />;
}

/// Context entries that are not conversation: instructions and catalog
/// versions, as small chips on one row. A superseded version stays dimmed.
export function SystemChips({ entries }: { entries: Extract<TranscriptEntry, { kind: "system" }>[] }) {
  return (
    <div className="flex min-w-0 flex-wrap gap-1.5 px-2 py-0.5" aria-label="Context updates">
      {entries.map((entry) => <SystemChip key={entry.key} entry={entry} />)}
    </div>
  );
}

/// Instructions and catalogs the model was given. A chip opens the stored
/// text on its blob page; a superseded catalog opens the version it replaced.
function SystemChip({ entry }: { entry: Extract<TranscriptEntry, { kind: "system" }> }) {
  const blobHref = useContext(TranscriptLinksContext).blobHref;
  const title = entry.superseded ? `${entry.text} — superseded by a newer version` : entry.text;
  const className = cn(
    "max-w-full truncate rounded-full border border-dashed px-2 text-[11px] leading-4 text-muted-foreground",
    entry.superseded && "opacity-50",
  );
  const href = entry.contentRef && blobHref ? blobHref(entry.contentRef, { name: entry.text, type: "text/markdown" }) : null;
  if (!href) {
    return <span className={className} title={title}>{entry.text}</span>;
  }
  return (
    <a href={href} target="_blank" rel="noreferrer" title={`${title} — open in a new tab`}
      className={cn(className, "transition-colors hover:border-solid hover:bg-muted hover:text-foreground")}>
      {entry.text}
    </a>
  );
}

/// The delivered form of a bot event opens with one header line:
/// `── event #N · kind · source · time`. Split it off so the band can show
/// the sender and kind as a header instead of a rule of text.
export function parseEventPrompt(text: string): {
  seq: string | null;
  kind: string | null;
  source: string | null;
  time: string | null;
  body: string;
} | null {
  const newline = text.indexOf("\n");
  const first = (newline === -1 ? text : text.slice(0, newline)).trim();
  if (!first.startsWith("── event #")) return null;
  const parts = first.slice(2).trim().split(" · ");
  return {
    seq: parts[0]?.replace(/^event #/, "") || null,
    kind: parts[1] ?? null,
    source: parts[2] ?? null,
    time: parts[3] ?? null,
    body: newline === -1 ? "" : text.slice(newline + 1).replace(/^\n+/, ""),
  };
}

function citationHost(url: string): string {
  try {
    return new URL(url).hostname || url;
  } catch {
    return url;
  }
}

// 160px of text plus padding and the expansion control keeps a collapsed band
// around 200px tall. Measure natural content so wrapping and font changes count.
const COLLAPSED_TEXT_HEIGHT = 160;

export function UserBand({
  text,
  origin,
  senderSessionId,
  steering = false,
  media,
  author,
  sentAtMs,
  undelivered = false,
  resendRunId,
}: {
  text: string;
  /// Application-supplied origin of the input; `event` marks a delivered bot
  /// event, which gets a sender header instead of a plain band.
  origin?: string;
  senderSessionId?: string;
  /// A message injected into a running run rather than its initial input.
  steering?: boolean;
  /// Images and documents sent with the input.
  media?: TranscriptMedia[];
  /// Who sent the message; another member's messages carry a header.
  author?: TranscriptMessageAuthor;
  /// When the message was accepted, shown in full on hover.
  sentAtMs?: number;
  /// The provider rejected the request that carried the message, so it is
  /// shown as what was typed, set apart from the conversation.
  undelivered?: boolean;
  /// The run whose recorded input "Edit and resend" puts back in the composer.
  resendRunId?: string;
}) {
  const contentId = useId();
  const resend = useContext(UndeliveredResendContext);
  const viewerId = usePermissionIdentity();
  const contentRef = useRef<HTMLDivElement>(null);
  const [overflowing, setOverflowing] = useState(false);
  const [expanded, setExpanded] = useState(false);
  const links = useContext(TranscriptLinksContext);
  const senderHref = senderSessionId && links.sessionHref?.(senderSessionId);
  const event = origin === "event" ? parseEventPrompt(text) : null;
  const body = event ? event.body : text;
  const otherAuthor = author?.kind === "actor" && author.id !== viewerId ? author : undefined;

  useLayoutEffect(() => {
    const content = contentRef.current;
    if (!content) return;
    const measure = () => setOverflowing(content.scrollHeight > COLLAPSED_TEXT_HEIGHT);
    measure();
    if (typeof ResizeObserver === "undefined") {
      window.addEventListener("resize", measure);
      return () => window.removeEventListener("resize", measure);
    }
    const observer = new ResizeObserver(measure);
    observer.observe(content);
    return () => observer.disconnect();
  }, [body, steering]);

  return (
    <Message>
      <MessageContent className={undelivered ? "gap-1" : undefined}>
        <Bubble variant="muted" className="w-full max-w-full" title={sentAtMs !== undefined ? resourceTimestamp(sentAtMs) : undefined}>
          <BubbleContent className={cn("w-full", undelivered && "border-dashed border-border bg-transparent! text-muted-foreground")}>
            {otherAuthor && <AuthorLine author={otherAuthor} sentAtMs={sentAtMs} />}
            {senderSessionId && (
              <div className="mb-1.5 text-xs text-muted-foreground [overflow-wrap:anywhere]">
                Message from {senderHref
                  ? <a href={senderHref} className="underline underline-offset-2">{senderSessionId}</a>
                  : senderSessionId}
              </div>
            )}
            {event && (
              <div className="mb-1.5 flex min-w-0 flex-wrap items-center gap-x-3 gap-y-0.5 text-xs text-muted-foreground">
                <div className="flex min-w-0 flex-1 flex-wrap items-center gap-x-2 gap-y-0.5">
                  <span className="inline-flex min-w-0 items-center gap-1.5 font-medium text-foreground">
                    {event.source?.startsWith("bot:")
                      ? <BotEventIcon size={14} className="shrink-0 text-teal-700 dark:text-teal-300" />
                      : <InboxIcon className="size-3.5 shrink-0 text-teal-700 dark:text-teal-300" />}
                    <span className="[overflow-wrap:anywhere]">{eventSourceLabel(event.source, links.botName)}</span>
                  </span>
                  {event.kind && <><span aria-hidden="true">·</span><span className="font-mono text-[11px] [overflow-wrap:anywhere]">{event.kind}</span></>}
                </div>
                {(event.seq || event.time) && (
                  <span className="ml-auto inline-flex shrink-0 items-center gap-2 tabular-nums">
                    {event.seq && <span>#{event.seq}</span>}
                    {event.seq && event.time && <span aria-hidden="true">·</span>}
                    {event.time && <span>{event.time}</span>}
                  </span>
                )}
              </div>
            )}
            <div
              id={contentId}
              className="overflow-hidden"
              style={{
                maxHeight: expanded ? undefined : COLLAPSED_TEXT_HEIGHT,
                maskImage: overflowing && !expanded
                  ? "linear-gradient(to bottom, black calc(100% - 48px), transparent)"
                  : undefined,
              }}
            >
              <div ref={contentRef} className="whitespace-pre-wrap [overflow-wrap:anywhere]">
                {steering && (
                  <span
                    className="mr-2 rounded-sm border border-current/25 px-1 py-px align-middle text-[10px] uppercase tracking-wide opacity-70"
                    title="Sent into the running run; the agent saw it at its next turn"
                  >
                    steer
                  </span>
                )}
                {body}
              </div>
            </div>
            {media?.length ? <MediaStrip items={media} className={cn(body ? "mt-2" : "")} /> : null}
            {overflowing && (
              <div className="mt-1 flex justify-center">
                <button
                  type="button"
                  data-message-expansion
                  aria-expanded={expanded}
                  aria-controls={contentId}
                  onClick={() => setExpanded((value) => !value)}
                  className={cn(
                    "inline-flex items-center gap-1 rounded-md px-2 py-1 text-xs font-medium opacity-80 transition-colors hover:opacity-100 focus-visible:outline-2 focus-visible:outline-offset-2 focus-visible:outline-current",
                    "hover:bg-foreground/5",
                  )}
                >
                  {expanded ? "Show less" : "Show more"}
                  {expanded ? <ShowLessIcon className="size-3.5" /> : <ShowMoreIcon className="size-3.5" />}
                </button>
              </div>
            )}
          </BubbleContent>
        </Bubble>
        {undelivered && (
          <div className="flex min-w-0 flex-wrap items-center gap-x-1.5 gap-y-0.5 px-2 text-xs text-muted-foreground" data-undelivered>
            <span title="The request that carried this message was rejected, so no model received it. It is not part of the conversation.">
              Not delivered
            </span>
            {resend && resendRunId && (
              <>
                <span aria-hidden="true">·</span>
                {/* A disabled button takes no pointer events; the wrapper shows why. */}
                <span title={resend.blockedReason ?? "Put this message back in the composer to change it and send it again"}>
                  <Button
                    variant="ghost"
                    size="xs"
                    className="-mx-1"
                    disabled={Boolean(resend.blockedReason) || Boolean(resend.loadingRunId)}
                    aria-description={resend.blockedReason}
                    onClick={() => resend.onResend(resendRunId)}
                  >
                    {resend.loadingRunId === resendRunId && <LoadingIcon className="animate-spin" aria-hidden="true" />}
                    Edit and resend
                  </Button>
                </span>
              </>
            )}
          </div>
        )}
      </MessageContent>
    </Message>
  );
}

/// Another member's name and when they sent the message. The name reads
/// "Another member" until it resolves, and stays so when the server does not
/// name them.
function AuthorLine({ author, sentAtMs }: { author: TranscriptMessageAuthor; sentAtMs?: number }) {
  const name = useAuthorName(author);
  return (
    <div className="mb-1.5 flex min-w-0 items-baseline gap-x-2 text-xs text-muted-foreground">
      <span className="min-w-0 truncate font-medium text-foreground">{name ?? "Another member"}</span>
      {sentAtMs !== undefined && (
        <time className="shrink-0 tabular-nums" dateTime={new Date(sentAtMs).toISOString()}>
          {relativeResourceTime(sentAtMs)}
        </time>
      )}
    </div>
  );
}

/// "Support Triage" for `bot:support-triage`, "github webhook" for
/// `webhook:github`; anything else stays as delivered.
function eventSourceLabel(
  source: string | null,
  botName: ((botId: string) => string | undefined) | undefined,
): string {
  if (!source) return "Event";
  const colon = source.indexOf(":");
  if (colon === -1) return source;
  const family = source.slice(0, colon);
  const name = source.slice(colon + 1);
  if (family === "bot") return botName?.(name) ?? name;
  if (["webhook", "schedule", "poll"].includes(family)) return `${name} ${family}`;
  return source;
}

export interface QueuedRunItem {
  /// Stable identity across the optimistic → confirmed transition (the
  /// client submission id when known), so the row is updated, not remounted.
  key: string;
  runId: string | null;
  text: string;
  /// A cancel is in flight for this queued run.
  cancelling?: boolean;
  steering?: boolean;
}

/// Messages queued behind the active run, in start order, each with a
/// queue controls. Sits between the transcript and the composer.
export function QueuedRunsBar({
  items,
  onCancel,
  onSteer,
  canSteer = false,
}: {
  items: QueuedRunItem[];
  onCancel?: (runId: string) => void;
  onSteer?: (runId: string) => void;
  canSteer?: boolean;
}) {
  if (items.length === 0) {
    return null;
  }
  return (
    <div className="shrink-0 border-t bg-muted/40" aria-label="Queued messages">
      <div className="mx-auto w-full max-w-5xl px-4 py-2 md:px-8">
        <p className="pb-1 text-[10px] uppercase tracking-wide text-muted-foreground">
          Queued — starts after the current run
        </p>
        <ul className="flex flex-col gap-1">
        {items.map((item, index) => (
          <li
            key={item.key}
            className={cn(
              "flex items-center gap-2 text-sm",
              (item.cancelling || item.steering) && "opacity-60",
            )}
          >
            <span className="w-5 shrink-0 text-right text-xs text-muted-foreground">
              {index + 1}.
            </span>
            <span className="min-w-0 flex-1 truncate whitespace-pre-wrap" title={item.text}>
              {item.text}
            </span>
            {onSteer && (
              <Button
                variant="ghost"
                size="xs"
                disabled={!item.runId || !canSteer || item.cancelling || item.steering}
                aria-label="Steer with queued message"
                title={!item.runId ? "Waiting for the engine to accept this message"
                  : !canSteer ? "There is no run to steer right now"
                  : "Remove from the queue and steer the current run"}
                onClick={() => item.runId && onSteer(item.runId)}
              >
                Steer
              </Button>
            )}
            {item.cancelling || item.steering ? (
              <LoadingIcon className="size-3.5 shrink-0 animate-spin text-muted-foreground" />
            ) : onCancel ? (
              <Button
                variant="ghost"
                size="icon-xs"
                disabled={!item.runId}
                aria-label="Cancel queued message"
                title={item.runId ? "Remove from the queue" : "Waiting for the engine to accept this message"}
                onClick={() => item.runId && onCancel(item.runId)}
              >
                <CancelIcon />
              </Button>
            ) : null}
          </li>
        ))}
        </ul>
      </div>
    </div>
  );
}
