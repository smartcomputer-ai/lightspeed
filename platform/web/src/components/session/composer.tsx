import { useEffect, useEffectEvent, useImperativeHandle, useRef, useState, type KeyboardEvent, type ReactNode, type Ref, type RefObject } from "react";
import { AttachIcon, DismissIcon, DropdownCaretIcon, LoadingIcon, LockedIcon, QueueIcon, SteerIcon, StopIcon, SubmitIcon, WarningIcon } from "@/icons";
import { attachmentAccept, attachmentSummary, type MessageRunOptions } from "@lightspeed-ai/platform-shared";
import type { ModelApiKindView, ModelInputType, ModelOption } from "@/api";
import { useDictation } from "@/lib/use-dictation";
import { isDemoDictation } from "@/lib/audio-capture";
import { useComposerAttachments, type SentAttachment } from "@/lib/composer-attachments";
import {
  composerModelChoice,
  configWithRunChoice,
  normalizeRunChoice,
  type RunChoice,
} from "@/lib/composer-model";
import { Button } from "@/components/ui/button";
import { DropdownMenu, DropdownMenuContent, DropdownMenuItem, DropdownMenuShortcut, DropdownMenuTrigger } from "@/components/ui/dropdown-menu";
import { SETTINGS, settings, useSetting } from "@/lib/settings";
import { cn } from "@/lib/utils";
import { AttachmentStrip } from "./composer-attachments";
import { ModelPicker } from "./composer-model-picker";
import { ExternalComposerModelPicker } from "./external-composer-model-picker";
import { VoiceControl } from "./composer-voice";

/// How a message sent while a run is in progress is delivered.
/// - `queue`: starts the next run once the active one (and anything
///   already queued) has finished. Enter.
/// - `steer`: injected into the active run; the model sees it at its next
///   turn boundary without interrupting the in-flight turn. ⌘/Ctrl+Enter.
export type ComposerMode = "steer" | "queue";

/// What one send carries. Options are per-message model overrides; steering
/// never carries them because it joins a run that already chose.
export interface ComposerMessage {
  text: string;
  attachments: SentAttachment[];
  options?: MessageRunOptions;
}

/// What the page can do to the composer from outside it.
export interface ComposerHandle {
  /// Puts a message that was sent before back into the composer, to be
  /// changed and sent again, and moves focus there. A composer that already
  /// holds text or attachments keeps them: nothing changes and the result
  /// is false.
  refill: (message: Pick<ComposerMessage, "text" | "attachments">) => boolean;
}

const isMac = typeof navigator !== "undefined" && /Mac|iPhone|iPad/.test(navigator.platform);
const steerKeyLabel = isMac ? "⌘↵" : "Ctrl+↵";
const VOICE_BUSY = new Set(["requesting", "recording", "transcribing", "error"]);

/// Chat input pinned under the transcript: one capsule that holds the
/// attachments, the message, and a toolbar with attach, the model pill,
/// dictation, and send. Every status the composer has (uploads, recording,
/// transcription, errors) is shown inside the capsule on the control that
/// owns it. Enter sends, Shift+Enter adds a newline. While a run is in
/// progress Enter queues the message as the next run, ⌘/Ctrl+Enter steers
/// it into the current run, and Stop cancels the active run. Closed
/// sessions render the composer read-only for transcript inspection.
export function SessionComposer({
  ref,
  draftKey,
  newSession = false,
  dropTarget,
  submitting = false,
  sendDisabled = false,
  dictation,
  attachments: attachmentOptions,
  model,
  externalSettings,
  runActive,
  canSteer,
  steeringUnavailableReason,
  canStop = false,
  stopping = false,
  disabled = false,
  disabledReason,
  banner,
  error,
  onDismissError,
  onSend,
  onStop,
  onDraftChange,
}: {
  ref?: Ref<ComposerHandle>;
  /// Stable universe + session storage key; also used as the React key.
  draftKey: string;
  /// First send uses a snapshot. The page clears or transfers the draft
  /// only after creation succeeds.
  newSession?: boolean;
  /// On the new-session page the surrounding pane accepts drops too.
  dropTarget?: RefObject<HTMLElement | null>;
  /// Keep the submitted draft visible but locked until creation resolves.
  submitting?: boolean;
  /// Allow composing while the setup is incomplete.
  sendDisabled?: boolean;
  dictation?: { universeId: string; disabledReason?: string; settingsHref?: string };
  /// Enables images and documents. `apiKind` is the session's agent API,
  /// which decides some size limits; `inputTypes` are what the session's
  /// model reads (absent when unknown), and `modelLabel` names it in
  /// refusals. The model pill's choice, when there is one, takes precedence.
  attachments?: { universeId: string; apiKind?: string; inputTypes?: readonly ModelInputType[]; modelLabel?: string };
  externalSettings?: { universeId: string; sessionId: string; idle: boolean; onOpenSettings: () => void };
  /// Enables the model pill for the session's configured route.
  model?: {
    config: unknown;
    models?: readonly ModelOption[];
    /// Effort vocabularies per API kind, for models whose efforts are unknown.
    apiKinds?: readonly ModelApiKindView[];
  } & (
    | { canSaveDefault: false; onSaveDefault?: undefined }
    /// Stores a complete session config with the pill's choice folded in.
    | { canSaveDefault: boolean; onSaveDefault: (config: Record<string, unknown>) => Promise<void> }
  );
  /// A run is running, cancelling, or queued: Enter queues, ⌘/Ctrl+Enter
  /// steers.
  runActive: boolean;
  /// The active run accepts steering (it is running or parked, not
  /// cancelling and not merely queued).
  canSteer: boolean;
  /** The session engine does not support steering. */
  steeringUnavailableReason?: string;
  /** Stopping is independent of permission to send or steer messages. */
  canStop?: boolean;
  /// A cancel is in flight for the active run.
  stopping?: boolean;
  disabled?: boolean;
  disabledReason?: string;
  /// Rendered above the capsule (e.g. the controlled-session direct-input
  /// override).
  banner?: ReactNode;
  error: string | null;
  onDismissError?: () => void;
  onSend: (message: ComposerMessage, mode: ComposerMode | null) => void;
  onStop: () => void;
  /// Told whether the composer holds text or attachments, when that changes.
  onDraftChange?: (holdsDraft: boolean) => void;
}) {
  // The field owns its text while it is open, so a draft another tab saves
  // never moves the caret; it is read again when the composer mounts.
  const [text, setText] = useState(() => settings.get(SETTINGS.composerDraft(draftKey)));
  const textRef = useRef(text);
  const capsule = useRef<HTMLDivElement>(null);
  const textarea = useRef<HTMLTextAreaElement>(null);
  const fileInput = useRef<HTMLInputElement>(null);
  /// Where the caret was when the field last lost focus, so dictation lands
  /// there if the text has not changed since.
  const selection = useRef<{ start: number; end: number; text: string } | null>(null);
  const caretAfterInsert = useRef<number | null>(null);
  const [announcement, setAnnouncement] = useState<string>();
  const [notice, setNotice] = useState<string>();
  const [flash, setFlash] = useState(false);
  const [dragging, setDragging] = useState(false);
  const dragDepth = useRef(0);
  const [pendingSubmit, setPendingSubmit] = useState<{ mode: "send" | "steer"; waitingForTranscript: boolean } | null>(null);

  const updateText = (value: string) => {
    textRef.current = value;
    setAnnouncement(undefined);
    setText(value);
    // Write on input rather than on unmount, so navigation cannot lose edits.
    settings.set(SETTINGS.composerDraft(draftKey), value).catch(() => {
      // The composer remains usable when browser storage is blocked or full.
    });
  };

  const [storedChoice, setStoredChoice] = useSetting(SETTINGS.composerRunChoice(draftKey));
  const modelChoice = model ? composerModelChoice(model.config, model.models, storedChoice, model.apiKinds) : null;
  // What the model the next message runs with reads: the pill's choice when
  // there is one, else the session's model.
  const reader = modelChoice
    ? { inputTypes: modelChoice.inputTypes, label: modelChoice.modelLabel }
    : { inputTypes: attachmentOptions?.inputTypes, label: attachmentOptions?.modelLabel };
  const files = useComposerAttachments(attachmentOptions?.universeId, attachmentOptions?.apiKind ?? modelChoice?.route.apiKind, draftKey, reader.inputTypes, reader.label);
  const canAttach = Boolean(attachmentOptions) && !disabled;
  const externalDraft = newSession && !attachmentOptions;
  const attachmentProblem = externalDraft && files.items.length
    ? "External agents cannot receive attachments. Remove the files or switch back to Lightspeed."
    : files.unreadable;
  useEffect(() => { setNotice(undefined); }, [externalDraft]);
  const blocked = disabled || submitting || sendDisabled;
  const changeChoice = (next: RunChoice) => {
    const normalized = modelChoice ? normalizeRunChoice(next, modelChoice.session) : next;
    setStoredChoice(normalized);
  };

  const voice = useDictation(dictation?.universeId, Boolean(dictation && !dictation.disabledReason && !disabled), (transcript) => {
    const current = textRef.current;
    const at = selection.current;
    let next: string;
    let caret: number;
    if (at && at.text === current && at.start < current.length) {
      const before = current.slice(0, at.start);
      const after = current.slice(at.end);
      const lead = before && !/\s$/.test(before) ? " " : "";
      const trail = after && !/^\s/.test(after) ? " " : "";
      next = `${before}${lead}${transcript}${trail}${after}`;
      caret = before.length + lead.length + transcript.length;
    } else {
      next = `${current}${current && !/\s$/.test(current) ? " " : ""}${transcript}`;
      caret = next.length;
    }
    updateText(next);
    setPendingSubmit(pending => pending?.waitingForTranscript ? { ...pending, waitingForTranscript: false } : pending);
    selection.current = null;
    caretAfterInsert.current = caret;
    setAnnouncement("Dictation added. Review and edit before sending.");
    setFlash(true);
  });

  useEffect(() => {
    const caret = caretAfterInsert.current;
    if (caret === null) return;
    caretAfterInsert.current = null;
    const input = textarea.current;
    input?.focus();
    input?.setSelectionRange(caret, caret);
  }, [text]);
  useEffect(() => {
    if (!flash) return;
    const timer = setTimeout(() => setFlash(false), 1400);
    return () => clearTimeout(timer);
  }, [flash]);

  const hasContent = text.trim().length > 0 || files.items.length > 0;
  const voiceCanSubmit = voice.phase === "recording" || voice.phase === "transcribing";
  const draftListener = useRef(onDraftChange);
  draftListener.current = onDraftChange;
  useEffect(() => draftListener.current?.(hasContent), [hasContent]);

  useImperativeHandle(ref, () => ({
    refill: (message) => {
      if (disabled || submitting || hasContent) return false;
      files.restore(message.attachments);
      const input = textarea.current;
      if (message.text === textRef.current) {
        input?.focus();
      } else {
        // The effect on the new text places the caret and moves focus.
        caretAfterInsert.current = message.text.length;
        updateText(message.text);
      }
      setNotice(undefined);
      setAnnouncement("Message put back in the composer. Change it before sending again.");
      setFlash(true);
      return true;
    },
  }));

  const cancelVoice = () => {
    setPendingSubmit(null);
    voice.cancel();
  };

  const submit = (steer: boolean) => {
    if (blocked || attachmentProblem) return;
    if (steer && runActive && !canSteer && (hasContent || voiceCanSubmit)) {
      setPendingSubmit(null);
      setNotice(`${steeringUnavailableReason ?? "There is no run to steer right now."} Press Enter to queue the message instead.`);
      return;
    }
    // An explicit send includes the transcript, even before it is ready.
    if (voiceCanSubmit) {
      setPendingSubmit({ mode: steer ? "steer" : "send", waitingForTranscript: true });
      if (voice.phase === "recording") void voice.stop();
      return;
    }
    if (!hasContent) return;
    if (files.failed) {
      setPendingSubmit(null);
      setNotice("Remove or retry the attachments that failed to upload.");
      return;
    }
    if (files.uploading) {
      setPendingSubmit({ mode: steer ? "steer" : "send", waitingForTranscript: false });
      return;
    }
    const mode: ComposerMode | null = !runActive ? null : steer ? "steer" : "queue";
    voice.cancel();
    setPendingSubmit(null);
    setNotice(undefined);
    onSend({
      text: text.trim(),
      attachments: newSession ? files.snapshot() : files.take(),
      ...(mode !== "steer" && modelChoice?.options ? { options: modelChoice.options } : {}),
    }, mode);
    if (!newSession) updateText("");
  };

  // Wait for the requested transcript and uploads; cancellation or failure
  // must never send a partial draft.
  useEffect(() => {
    if (!pendingSubmit) return;
    if (blocked || attachmentProblem || voice.phase === "error" || (pendingSubmit.waitingForTranscript && voice.phase === "idle")) {
      setPendingSubmit(null);
      return;
    }
    if (pendingSubmit.waitingForTranscript || files.uploading) return;
    if (!hasContent) {
      setPendingSubmit(null);
      return;
    }
    submit(pendingSubmit.mode === "steer");
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [pendingSubmit, files.uploading, files.failed, voice.phase, blocked, attachmentProblem]);

  const onKeyDown = (event: KeyboardEvent<HTMLTextAreaElement>) => {
    if (event.key === "Escape" && VOICE_BUSY.has(voice.phase)) {
      event.preventDefault();
      cancelVoice();
      return;
    }
    if (event.key !== "Enter" || event.shiftKey || event.nativeEvent.isComposing) {
      return;
    }
    event.preventDefault();
    submit(event.metaKey || event.ctrlKey);
  };

  const startVoice = () => {
    setPendingSubmit(null);
    setAnnouncement(undefined);
    void voice.start();
  };

  const addFiles = (picked: File[]) => {
    if (disabled || submitting) return;
    if (canAttach) files.add(picked);
    else if (externalDraft && !files.items.length) setNotice("External agents cannot receive attachments.");
  };
  // One drop target for either layout. Keep the current model and upload
  // eligibility in scope without rebinding the listeners as the draft changes.
  const onFileDrag = useEffectEvent((event: DragEvent) => {
    if (event.type === "dragleave") {
      dragDepth.current = Math.max(0, dragDepth.current - 1);
      if (dragDepth.current === 0) setDragging(false);
      return;
    }
    const transfer = event.dataTransfer;
    if ((!canAttach && !newSession) || !transfer?.types.includes("Files")) return;
    if (event.type === "dragenter") {
      dragDepth.current += 1;
      setDragging(true);
    } else if (event.type === "dragover") {
      event.preventDefault();
      transfer.dropEffect = canAttach && !submitting ? "copy" : "none";
    } else if (event.type === "drop") {
      event.preventDefault();
      dragDepth.current = 0;
      setDragging(false);
      addFiles([...transfer.files]);
      textarea.current?.focus();
    }
  });
  useEffect(() => {
    const target = dropTarget?.current ?? capsule.current;
    if (!target) return;
    const events = ["dragenter", "dragover", "dragleave", "drop"] as const;
    for (const type of events) target.addEventListener(type, onFileDrag);
    return () => {
      for (const type of events) target.removeEventListener(type, onFileDrag);
    };
  }, [dropTarget]);

  // A disabled composer states its reason as text in the capsule, where the
  // toolbar would be; the banner states it instead when there is one.
  const reasonLine = disabled && disabledReason && !banner ? disabledReason : undefined;
  const placeholder = disabled
    ? reasonLine ? "" : disabledReason ?? "This session is closed"
    : runActive
      ? canSteer
        ? `Enter queues a follow-up · ${steerKeyLabel} steers the current run…`
        : "Enter queues a follow-up…"
      : "Message the agent…";
  const sendLabel = runActive ? "Queue message" : "Send message";
  const showSendMenu = runActive && !steeringUnavailableReason;
  const sendTitle = voiceCanSubmit
    ? "Send when transcription finishes"
    : pendingSubmit
      ? "Sends when the uploads finish"
      : runActive
        ? canSteer ? `Queue as the next run (↵) · steer with ${steerKeyLabel}` : "Queue as the next run (↵)"
        : "Send (↵)";
  const notices = [
    error ? { key: "error", tone: "error" as const, text: error, dismiss: onDismissError } : null,
    notice ? { key: "notice", tone: "warn" as const, text: notice, dismiss: () => setNotice(undefined) } : null,
    files.notice ? { key: "files", tone: "warn" as const, text: files.notice, dismiss: files.dismissNotice } : null,
    attachmentProblem ? { key: "unreadable", tone: "warn" as const, text: attachmentProblem, dismiss: undefined } : null,
  ].filter((value) => value !== null);
  const showToolbar = !disabled || (runActive && canStop) || Boolean(externalSettings);

  return (
    <div className={cn("shrink-0", !newSession && "pt-1 pb-3 md:pb-4")}>
      <div className={cn("mx-auto w-full", !newSession && "max-w-5xl px-4 md:px-8")}>
        {banner}
        <div
          ref={capsule}
          className={cn(
            "@container/composer relative flex flex-col rounded-2xl border bg-background shadow-xs transition-[border-color,box-shadow] dark:bg-input/30",
            !disabled && "focus-within:field-focus",
            disabled && "bg-muted/40 shadow-none dark:bg-input/10",
            flash && "field-focus",
          )}
        >
          {notices.map((item) => (
            <div key={item.key} role={item.tone === "error" ? "alert" : "status"}
              className={cn(
                "mx-2 mt-2 flex items-start gap-2 rounded-lg py-1.5 pr-1 pl-2.5 text-xs",
                item.tone === "error" ? "bg-destructive/10 text-destructive" : "bg-amber-500/10 text-amber-800 dark:text-amber-300",
              )}>
              <WarningIcon className="mt-px size-3.5 shrink-0" aria-hidden />
              <span className="min-w-0 flex-1 py-px wrap-break-word">{item.text}</span>
              {item.dismiss && (
                <Button type="button" variant="ghost" size="icon-xs" aria-label="Dismiss" className="text-current hover:bg-foreground/10 hover:text-current"
                  onClick={item.dismiss}>
                  <DismissIcon />
                </Button>
              )}
            </div>
          ))}
          <AttachmentStrip items={files.items} disabled={disabled || submitting}
            onRemove={(id) => { setPendingSubmit(null); files.remove(id); }} onRetry={canAttach ? files.retry : undefined} />
          <textarea
            ref={textarea}
            autoFocus={newSession}
            disabled={disabled}
            readOnly={submitting}
            value={text}
            onChange={(event) => updateText(event.target.value)}
            onKeyDown={onKeyDown}
            onBlur={(event) => {
              selection.current = { start: event.target.selectionStart, end: event.target.selectionEnd, text: event.target.value };
            }}
            onPaste={(event) => {
              const pasted = [...event.clipboardData.files];
              // Rich copies often carry both text and an image of it; the
              // text is what was meant.
              if (!pasted.length || event.clipboardData.getData("text/plain")) return;
              event.preventDefault();
              addFiles(pasted);
            }}
            placeholder={placeholder}
            aria-label="Message"
            rows={1}
            className="field-sizing-content max-h-52 min-h-11 w-full resize-none bg-transparent px-3.5 pt-3 pb-1.5 text-base outline-none placeholder:text-muted-foreground disabled:cursor-not-allowed md:text-sm pointer-coarse:text-base"
          />
          {showToolbar && (
            <div inert={submitting} className="flex min-w-0 items-center gap-1 px-2 pb-2">
              {canAttach && (
                <>
                  <input ref={fileInput} type="file" multiple accept={attachmentAccept(reader.inputTypes)} className="hidden" tabIndex={-1} aria-hidden
                    onChange={(event) => {
                      addFiles([...(event.target.files ?? [])]);
                      event.target.value = "";
                      textarea.current?.focus();
                    }} />
                  <Button type="button" variant="ghost" size="icon-sm" aria-label="Attach files"
                    title={`Attach files. ${attachmentSummary(reader.inputTypes)}. You can also drop or paste them.`}
                    className="text-muted-foreground hover:text-foreground" onClick={() => fileInput.current?.click()}>
                    <AttachIcon />
                  </Button>
                </>
              )}
              {modelChoice && model && !disabled && (
                <ModelPicker choice={modelChoice} stored={storedChoice} runActive={runActive} newSession={newSession}
                  canSaveDefault={model.canSaveDefault} onChange={changeChoice}
                  onSaveDefault={async () => {
                    if (!model.canSaveDefault) return;
                    await model.onSaveDefault(configWithRunChoice(
                      model.config && typeof model.config === "object" ? model.config as Record<string, unknown> : {},
                      modelChoice,
                    ));
                    changeChoice({});
                  }} />
              )}
              {externalSettings && <ExternalComposerModelPicker {...externalSettings} />}
              <div className="min-w-2 flex-1" />
              {dictation && !disabled && (
                <VoiceControl voice={{ ...voice, cancel: cancelVoice }} unavailableReason={dictation.disabledReason} settingsHref={dictation.settingsHref}
                  demo={isDemoDictation} onStart={startVoice} />
              )}
              {runActive && canStop && (
                <Button type="button" variant="outline" size="icon-sm" onClick={onStop} disabled={stopping}
                  aria-label={stopping ? "Stopping run" : "Stop run"}
                  title={stopping ? "Stopping the active run…" : "Stop the active run"}>
                  {stopping ? <LoadingIcon className="animate-spin" /> : <StopIcon className="size-3 fill-current" />}
                </Button>
              )}
              {!disabled && (
                <div className="flex shrink-0">
                  <Button type="button" size="icon-sm" onClick={() => submit(false)}
                    disabled={blocked || Boolean(attachmentProblem) || (!hasContent && !voiceCanSubmit)}
                    aria-label={sendLabel} title={sendTitle}
                    className={cn(showSendMenu && "rounded-r-none")}>
                    {pendingSubmit || submitting ? <LoadingIcon className="animate-spin" /> : <SubmitIcon />}
                  </Button>
                  {showSendMenu && (
                    <DropdownMenu>
                      <DropdownMenuTrigger render={
                        <Button type="button" size="icon-sm" aria-label="Queue or steer" disabled={!hasContent && !voiceCanSubmit}
                          className="w-5 rounded-l-none border-l border-l-primary-foreground/20" />
                      }>
                        <DropdownCaretIcon className="size-3" />
                      </DropdownMenuTrigger>
                      <DropdownMenuContent side="top" align="end" className="w-72">
                        <DropdownMenuItem disabled={!hasContent && !voiceCanSubmit} onClick={() => submit(false)}>
                          <QueueIcon />
                          <span>Queue as the next run</span>
                          <DropdownMenuShortcut>↵</DropdownMenuShortcut>
                        </DropdownMenuItem>
                        <DropdownMenuItem disabled={(!hasContent && !voiceCanSubmit) || !canSteer} onClick={() => submit(true)}>
                          <SteerIcon />
                          <span className="flex flex-col">
                            <span>Steer the current run</span>
                            <span className="text-xs text-muted-foreground">
                              {canSteer ? "Read at its next turn, without interrupting it" : "Nothing can be steered right now"}
                            </span>
                          </span>
                          <DropdownMenuShortcut>{steerKeyLabel}</DropdownMenuShortcut>
                        </DropdownMenuItem>
                      </DropdownMenuContent>
                    </DropdownMenu>
                  )}
                </div>
              )}
            </div>
          )}
          {reasonLine && (
            <p className="flex items-center gap-1.5 px-3.5 pb-2.5 text-xs text-muted-foreground">
              <LockedIcon className="size-3 shrink-0" aria-hidden />
              <span>{reasonLine}</span>
            </p>
          )}
          {dragging && (
            <div className="pointer-events-none absolute inset-0 flex items-center justify-center rounded-[inherit] border-2 border-dashed border-ring bg-background/85 text-sm font-medium text-foreground backdrop-blur-sm">
              {canAttach && !submitting ? `Drop ${dropLabel(reader.inputTypes)}` : "Attachments unavailable"}
            </div>
          )}
          <span role="status" aria-live="polite" className="sr-only">
            {submitting ? "Starting session…"
              : voice.phase === "recording" ? "Recording. Enter sends after transcription; Stop inserts the text; Escape discards."
              : voice.phase === "requesting" ? "Waiting for microphone permission…"
              : voice.phase === "transcribing" ? pendingSubmit?.waitingForTranscript ? "Transcribing… Your message will send when ready." : "Transcribing… You can keep editing."
              : announcement ?? ""}
          </span>
        </div>
      </div>
    </div>
  );
}

/// What the drop target invites, limited to what the model reads.
function dropLabel(inputTypes: readonly ModelInputType[] | undefined): string {
  const media = [
    ...(!inputTypes || inputTypes.includes("image") ? ["images"] : []),
    ...(!inputTypes || inputTypes.includes("pdf") ? ["PDFs"] : []),
  ];
  return media.length === 2 ? "images, PDFs, or text files" : media.length === 1 ? `${media[0]} or text files` : "text files";
}
