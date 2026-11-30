import { createContext, useContext, useId, useState, type FormEvent, type KeyboardEvent } from "react";
import type {
  InteractionAction,
  InteractionFieldView,
  InteractionValue,
  InteractionView,
} from "@lightspeed-ai/sdk";
import { ApprovalIcon, ApproveIcon, DismissIcon, LoadingIcon, QuestionIcon, RejectIcon, SelectedIcon, SubmitIcon } from "@/icons";
import { Button } from "@/components/ui/button";
import { Checkbox } from "@/components/ui/checkbox";
import { Input } from "@/components/ui/input";
import { Textarea } from "@/components/ui/textarea";
import { MarkdownContent } from "@/components/session/markdown-content";
import { StepRow } from "@/components/session/tool-trace";
import { relativeResourceTime, resourceTimestamp } from "@/lib/resource-status";
import { answerLabel, questionTitles } from "@/lib/sessions/questions";
import { questionKey, type TranscriptQuestion, type TranscriptQuestionStatus } from "@/lib/sessions/transcript";
import { cn } from "@/lib/utils";

/// Requests a run raised for a response from outside it. Approvals keep a
/// card at the foot of the transcript while they hold their run. Questions
/// are rows in the transcript where they were asked: answerable while
/// open, one line with the answer once settled.

export type InteractionValues = Record<string, InteractionValue>;

export interface InteractionResponding {
  interactionId: string;
  action: InteractionAction;
}

/// A response this page sent that the event log has not confirmed yet.
export interface LocalInteractionResponse {
  action: InteractionAction;
  values?: InteractionValues;
  atMs: number;
}

export interface InteractionResponder {
  /// Absent for readers, who see requests but cannot respond.
  onRespond?: (interactionId: string, action: InteractionAction, values?: InteractionValues) => void;
  responding: InteractionResponding | null;
  error: { interactionId: string; message: string } | null;
  responded: ReadonlyMap<string, LocalInteractionResponse>;
}

const readOnly: InteractionResponder = { responding: null, error: null, responded: new Map() };

/// The page's responder; rows deep in memoized run sections read it here.
export const InteractionResponseContext = createContext<InteractionResponder>(readOnly);

/// The tail slot: approvals that hold a run, and open questions whose
/// request is older than the loaded history.
export function InteractionCards({ interactions }: { interactions: InteractionView[] }) {
  if (interactions.length === 0) return null;
  return (
    <div className="flex flex-col gap-3" aria-label="Open interactions">
      {interactions.map((interaction) => interaction.kind === "approval" ? (
        <ApprovalCard key={interaction.interactionId} interaction={interaction} />
      ) : (
        <QuestionRow key={interaction.interactionId} entry={{
          kind: "question", key: questionKey(interaction.interactionId), runId: interaction.runId,
          interaction, status: "open",
        }} />
      ))}
    </div>
  );
}

function ApprovalCard({ interaction }: { interaction: InteractionView }) {
  const { onRespond, responding, error } = useContext(InteractionResponseContext);
  const { subject, interactionId } = interaction;
  const busy = responding?.interactionId === interactionId ? responding.action : null;
  return (
    <section className="rounded-lg border border-amber-500/35 bg-amber-500/5 p-4" aria-label="Approval">
      <div className="flex items-start gap-3">
        <ApprovalIcon className="mt-0.5 size-4 shrink-0 text-amber-600" />
        <div className="min-w-0 flex-1">
          {subject.kind === "mcpToolCall" ? <>
            <p className="text-sm font-medium">Approve MCP tool call?</p>
            <p className="mt-1 text-xs text-muted-foreground">
              <span className="font-medium text-foreground">{subject.toolName}</span>
              {` on ${subject.serverLabel}`}
            </p>
            <pre className="mt-3 max-h-48 overflow-auto whitespace-pre-wrap break-all rounded-md bg-muted/70 p-3 font-mono text-xs">
              {subject.argumentsPreview}
            </pre>
          </> : subject.kind === "externalAgent" ? <>
            <p className="text-sm font-medium">{subject.title}</p>
            <p className="mt-1 text-xs text-muted-foreground">{subject.options.join(" / ")}</p>
          </> : (
            <p className="text-sm font-medium">{subject.message}</p>
          )}
          {onRespond ? <div className="mt-3 flex items-center gap-2">
            <Button size="sm" disabled={responding !== null} onClick={() => onRespond(interactionId, "accept")}>
              {busy === "accept" ? <LoadingIcon className="animate-spin" /> : <ApproveIcon />}
              Approve
            </Button>
            <Button variant="outline" size="sm" disabled={responding !== null} onClick={() => onRespond(interactionId, "decline")}>
              {busy === "decline" ? <LoadingIcon className="animate-spin" /> : <RejectIcon />}
              Reject
            </Button>
            <span className="ml-auto font-mono text-[10px] text-muted-foreground">{interactionId}</span>
          </div> : <p className="mt-3 text-xs text-muted-foreground">Waiting for the session controller to decide.</p>}
          {error?.interactionId === interactionId && <p className="mt-2 text-xs text-destructive">{error.message}</p>}
        </div>
      </div>
    </section>
  );
}

/// A question where it was asked. A response this page just sent settles
/// the row at once; the response event confirms it.
export function QuestionRow({ entry }: { entry: TranscriptQuestion }) {
  const responder = useContext(InteractionResponseContext);
  const local = entry.status === "open" ? responder.responded.get(entry.interaction.interactionId) : undefined;
  const settled: TranscriptQuestion = local
    ? { ...entry, status: local.action === "accept" ? "answered" : "dismissed", values: local.values, settledAtMs: local.atMs }
    : entry;
  return (
    <div className="min-w-0" data-question-row={entry.interaction.interactionId}>
      {settled.status === "open"
        ? <OpenQuestion interaction={entry.interaction} responder={responder} />
        : <SettledQuestion entry={settled} />}
    </div>
  );
}

/// The row's heading is the question the agent asked. A field's title is
/// shown as its label where it adds something: on a form with several
/// fields, or when it differs from the question (Claude's short header).
function questionHeading(interaction: InteractionView): { text: string; fieldTitles: boolean } {
  const fields = interaction.fields ?? [];
  const text = questionTitles({ ...interaction, fields: fields.slice(0, 1) })[0] ?? "";
  const title = fields[0]?.title?.trim();
  return { text, fieldTitles: fields.length > 1 || (!!title && title !== text.trim()) };
}

function OpenQuestion({ interaction, responder }: { interaction: InteractionView; responder: InteractionResponder }) {
  const { onRespond, responding, error } = responder;
  const fields = interaction.fields ?? [];
  const quick = quickField(fields);
  const heading = questionHeading(interaction);
  return (
    <section className="rounded-md border bg-muted/30 px-3 py-2.5" aria-label="Question">
      <div className="flex items-start gap-2">
        <QuestionIcon className="mt-0.5 size-3.5 shrink-0 text-primary" />
        <div className="min-w-0 flex-1">
          <MarkdownContent className="text-sm font-medium">{heading.text}</MarkdownContent>
          {!interaction.blocking && onRespond && (
            <p className="mt-0.5 text-xs text-muted-foreground">The agent keeps working; your answer continues the conversation.</p>
          )}
          {!onRespond ? <>
            <ReadOnlyFields fields={fields} />
            <p className="mt-2 text-xs text-muted-foreground">Waiting for the session controller to answer.</p>
          </> : quick?.input.type === "choice" ? (
            <ChoiceAnswer interaction={interaction} field={quick} showTitle={heading.fieldTitles}
              responding={responding} onRespond={onRespond} />
          ) : quick ? (
            <TextAnswer interaction={interaction} field={quick} showTitle={heading.fieldTitles}
              responding={responding} onRespond={onRespond} />
          ) : (
            <InteractionForm interaction={interaction} fields={fields} showTitles={heading.fieldTitles}
              responding={responding} onRespond={onRespond} />
          )}
          {error?.interactionId === interaction.interactionId && (
            <p className="mt-2 text-xs text-destructive">{error.message}</p>
          )}
        </div>
      </div>
    </section>
  );
}

const SETTLED_LABEL: Record<Exclude<TranscriptQuestionStatus, "open" | "answered">, string> = {
  dismissed: "dismissed",
  expired: "no answer",
};

/// One line, `? question → answer`, that opens to every field with its
/// options and the one chosen, an own answer, and the note.
function SettledQuestion({ entry }: { entry: TranscriptQuestion }) {
  const { interaction } = entry;
  const fields = interaction.fields ?? [];
  const answers = entry.status === "answered"
    ? fields.flatMap((field) => {
      const label = answerLabel(field, entry.values?.[field.id]);
      return label === null ? [] : [label];
    })
    : [];
  const question = questionTitles(interaction)[0] ?? "";
  const target = entry.status === "answered"
    ? `→ ${answers[0] ?? "answered"}${answers.length > 1 ? ` +${answers.length - 1}` : ""}`
    : null;
  const right = entry.settledAtMs !== undefined
    ? <span title={resourceTimestamp(entry.settledAtMs)}>{relativeResourceTime(entry.settledAtMs)}</span>
    : null;
  return (
    <StepRow
      icon={<QuestionIcon />}
      tone="text-foreground"
      verb={question}
      target={target}
      detail={entry.status === "answered" ? null : SETTLED_LABEL[entry.status as keyof typeof SETTLED_LABEL]}
      right={right}
      ariaLabel={`${question} ${target ?? SETTLED_LABEL[entry.status as keyof typeof SETTLED_LABEL] ?? ""}`.trim()}
    >
      <div className="flex flex-col gap-2 px-2 pb-2 pl-[1.875rem] text-xs">
        {fields.map((field) => (
          <SettledField key={field.id} field={field} value={entry.status === "answered" ? entry.values?.[field.id] : undefined}
            fallbackTitle={fields.length === 1 ? question : field.id} />
        ))}
        {entry.note && <p><span className="text-muted-foreground">Note: </span>{entry.note}</p>}
        {entry.status !== "answered" && (
          <p className="text-muted-foreground">
            {entry.status === "dismissed" ? "Dismissed without an answer." : "The question closed without an answer."}
          </p>
        )}
      </div>
    </StepRow>
  );
}

function SettledField({ field, value, fallbackTitle }: {
  field: InteractionFieldView;
  value: InteractionValue | undefined;
  fallbackTitle: string;
}) {
  const input = field.input;
  const chosen = new Set(Array.isArray(value) ? value : typeof value === "string" ? [value] : []);
  const own = input.type === "choice"
    ? [...chosen].filter((item) => !input.options.some((option) => option.value === item))
    : [];
  return (
    <div className="min-w-0">
      <p className="font-medium">{field.title ?? fallbackTitle}</p>
      {input.type === "choice" ? (
        <ul className="mt-1 flex flex-col gap-0.5">
          {input.options.map((option) => {
            const picked = chosen.has(option.value);
            return (
              <li key={option.value} className={cn("flex items-center gap-1.5", picked ? "text-foreground" : "text-muted-foreground")}
                aria-current={picked || undefined}>
                <span className="flex size-3 shrink-0 items-center justify-center [&_svg]:size-3">
                  {picked && <SelectedIcon aria-label="Chosen" />}
                </span>
                {option.label ?? option.value}
              </li>
            );
          })}
          {own.map((item) => (
            <li key={item} className="flex items-center gap-1.5" aria-current>
              <span className="flex size-3 shrink-0 items-center justify-center [&_svg]:size-3"><SelectedIcon aria-label="Chosen" /></span>
              <span><span className="text-muted-foreground">Own answer: </span>{item}</span>
            </li>
          ))}
        </ul>
      ) : (
        <p className={cn("mt-0.5 whitespace-pre-wrap", value === undefined && "text-muted-foreground")}>
          {answerLabel(field, value) ?? "no answer"}
        </p>
      )}
    </div>
  );
}

/// A single short answer — one choice, or free text — is answered inline:
/// a click on an option, or a line of text, with no form around it.
function quickField(fields: InteractionFieldView[]): InteractionFieldView | null {
  if (fields.length !== 1) return null;
  const [field] = fields;
  if (!field) return null;
  if (field.input.type === "text") return field;
  if (field.input.type === "choice" && !field.input.multiple) return field;
  return null;
}

function declineLabel(interaction: InteractionView): string {
  // A blocking request holds the run, which hears the refusal; a question
  // that does not block is only put away.
  return interaction.blocking ? "Decline" : "Dismiss";
}

function FieldHeading({ field, showTitle }: { field: InteractionFieldView; showTitle: boolean }) {
  const title = showTitle ? field.title ?? field.id : null;
  if (!title && !field.description) return null;
  return (
    <div className="mb-1.5">
      {title && <p className="text-xs font-medium">
        {title}
        {field.required && <span className="ml-1 font-normal text-muted-foreground">(required)</span>}
      </p>}
      {field.description && <p className="text-xs text-muted-foreground">{field.description}</p>}
    </div>
  );
}

function ReadOnlyFields({ fields }: { fields: InteractionFieldView[] }) {
  if (fields.length === 0) return null;
  return (
    <ul className="mt-2 flex flex-col gap-1 text-xs text-muted-foreground">
      {fields.map((field) => (
        <li key={field.id}>
          {fields.length > 1 && `${field.title ?? field.id}`}
          {fields.length > 1 && field.input.type === "choice" && ": "}
          {field.input.type === "choice" && field.input.options.map((option) => option.label ?? option.value).join(" / ")}
        </li>
      ))}
    </ul>
  );
}

interface AnswerProps {
  interaction: InteractionView;
  field: InteractionFieldView;
  /// Label the field with its title, when the heading does not already say it.
  showTitle?: boolean;
  responding: InteractionResponding | null;
  onRespond: NonNullable<InteractionResponder["onRespond"]>;
}

function DeclineButton({ interaction, responding, onRespond, className }: Omit<AnswerProps, "field" | "showTitle"> & { className?: string }) {
  const busy = responding?.interactionId === interaction.interactionId && responding.action === "decline";
  return (
    <Button type="button" variant="ghost" size="sm" className={className} disabled={responding !== null}
      onClick={() => onRespond(interaction.interactionId, "decline")}>
      {busy ? <LoadingIcon className="animate-spin" /> : <DismissIcon />}
      {declineLabel(interaction)}
    </Button>
  );
}

/// One choice: each option answers on a click; with `allowOther`, a line
/// for an answer in the responder's own words.
function ChoiceAnswer({ interaction, field, showTitle = false, responding, onRespond }: AnswerProps) {
  const [text, setText] = useState("");
  const [picked, setPicked] = useState<string | null>(null);
  const locked = responding !== null;
  const busy = responding?.interactionId === interaction.interactionId ? responding.action : null;
  const input = field.input;
  const options = input.type === "choice" ? input.options : [];
  const ownWords = input.type === "choice" && input.allowOther === true;
  const answer = (value: string) => onRespond(interaction.interactionId, "accept", { [field.id]: value });
  const submitText = (event: FormEvent) => {
    event.preventDefault();
    const value = text.trim();
    if (!value || locked) return;
    setPicked(null);
    answer(value);
  };
  return (
    <div className="mt-2 flex flex-col gap-2">
      <FieldHeading field={field} showTitle={showTitle} />
      <div className="flex flex-wrap gap-1.5" role="group" aria-label="Answers">
        {options.map((option) => (
          <Button key={option.value} variant="outline" size="sm" disabled={locked}
            // A long option wraps inside the row instead of running past it.
            className="h-auto min-h-8 max-w-full justify-start whitespace-normal py-1.5 text-left"
            onClick={() => { setPicked(option.value); answer(option.value); }}>
            {busy === "accept" && picked === option.value && <LoadingIcon className="animate-spin" />}
            {option.label ?? option.value}
          </Button>
        ))}
        {!ownWords && <DeclineButton interaction={interaction} responding={responding} onRespond={onRespond} className="ml-auto" />}
      </div>
      {ownWords && (
        <div className="flex items-center gap-2">
          <form className="flex min-w-0 flex-1 items-center gap-2" onSubmit={submitText}>
            <Input
              className="h-8"
              value={text}
              disabled={locked}
              placeholder="or answer in your own words"
              aria-label="Answer in your own words"
              onChange={(event) => setText(event.target.value)}
            />
            <Button type="submit" size="icon-sm" aria-label="Send answer" disabled={locked || !text.trim()}>
              {busy === "accept" && picked === null ? <LoadingIcon className="animate-spin" /> : <SubmitIcon />}
            </Button>
          </form>
          <DeclineButton interaction={interaction} responding={responding} onRespond={onRespond} />
        </div>
      )}
    </div>
  );
}

/// Free text: one line that grows as the answer does. Enter sends;
/// Shift+Enter starts a new line.
function TextAnswer({ interaction, field, showTitle = false, responding, onRespond }: AnswerProps) {
  const [text, setText] = useState("");
  const locked = responding !== null;
  const busy = responding?.interactionId === interaction.interactionId ? responding.action : null;
  const maxLength = field.input.type === "text" ? field.input.maxLength ?? undefined : undefined;
  const send = () => {
    const value = text.trim();
    if (!value || locked) return;
    onRespond(interaction.interactionId, "accept", { [field.id]: value });
  };
  const onKeyDown = (event: KeyboardEvent<HTMLTextAreaElement>) => {
    if (event.key === "Enter" && !event.shiftKey && !event.nativeEvent.isComposing) {
      event.preventDefault();
      send();
    }
  };
  return (
    <div className="mt-2 flex flex-col gap-2">
      <FieldHeading field={field} showTitle={showTitle} />
      <form className="flex min-w-0 items-end gap-2" onSubmit={(event) => { event.preventDefault(); send(); }}>
        <Textarea
          rows={1}
          className="max-h-48 min-h-8 py-1.5"
          value={text}
          maxLength={maxLength}
          disabled={locked}
          placeholder="Your answer"
          aria-label="Answer"
          onKeyDown={onKeyDown}
          onChange={(event) => setText(event.target.value)}
        />
        <Button type="submit" size="icon-sm" aria-label="Send answer" disabled={locked || !text.trim()}>
          {busy === "accept" ? <LoadingIcon className="animate-spin" /> : <SubmitIcon />}
        </Button>
        <DeclineButton interaction={interaction} responding={responding} onRespond={onRespond} />
      </form>
    </div>
  );
}

/// The Other radio of a single choice; its text is the value.
const OTHER = "\u0000other";

type Draft = Record<string, string | boolean | string[]>;

/// Builds the response values from the form drafts: empty answers are left
/// out, so the engine sees only what was given. `missing` names required
/// fields without an answer and `invalid` numbers out of their bounds.
export function interactionValues(
  fields: InteractionFieldView[],
  draft: Draft,
  others: Record<string, string>,
): { values: InteractionValues; missing: string[]; invalid: string[] } {
  const values: InteractionValues = {};
  const missing: string[] = [];
  const invalid: string[] = [];
  for (const field of fields) {
    const raw = draft[field.id];
    const other = others[field.id]?.trim() ?? "";
    let value: InteractionValue | undefined;
    switch (field.input.type) {
      case "text": {
        const text = typeof raw === "string" ? raw.trim() : "";
        if (text) value = text;
        break;
      }
      case "number": {
        const text = typeof raw === "string" ? raw.trim() : "";
        if (!text) break;
        const number = Number(text);
        const { integer, minimum, maximum } = field.input;
        if (!Number.isFinite(number) || (integer && !Number.isInteger(number))
          || (minimum != null && number < minimum) || (maximum != null && number > maximum)) {
          invalid.push(field.id);
        } else {
          value = number;
        }
        break;
      }
      case "boolean":
        value = raw === true;
        break;
      case "choice":
        if (field.input.multiple) {
          const chosen = [...(Array.isArray(raw) ? raw : []), ...(field.input.allowOther && other ? [other] : [])];
          if (chosen.length) value = chosen;
        } else {
          const chosen = raw === OTHER ? other : typeof raw === "string" ? raw : "";
          if (chosen) value = chosen;
        }
        break;
    }
    if (value === undefined) {
      if (field.required && !invalid.includes(field.id)) missing.push(field.id);
    } else {
      values[field.id] = value;
    }
  }
  return { values, missing, invalid };
}

function InteractionForm({ interaction, fields, showTitles, responding, onRespond }: {
  interaction: InteractionView;
  fields: InteractionFieldView[];
  /// The heading names only how many questions there are, so each field
  /// names its own.
  showTitles: boolean;
  responding: InteractionResponding | null;
  onRespond: NonNullable<InteractionResponder["onRespond"]>;
}) {
  const formId = useId();
  const [draft, setDraft] = useState<Draft>({});
  const [others, setOthers] = useState<Record<string, string>>({});
  const locked = responding !== null;
  const busy = responding?.interactionId === interaction.interactionId ? responding.action : null;
  const { values, missing, invalid } = interactionValues(fields, draft, others);
  const set = (id: string, value: string | boolean | string[]) => setDraft((current) => ({ ...current, [id]: value }));
  const submit = (event: FormEvent) => {
    event.preventDefault();
    if (locked || missing.length || invalid.length) return;
    onRespond(interaction.interactionId, "accept", values);
  };
  return (
    <form className="mt-2 flex flex-col gap-3" onSubmit={submit}>
      {fields.map((field) => {
        const name = `${formId}-${field.id}`;
        const input = field.input;
        const label = field.title ?? field.id;
        return (
          <fieldset key={field.id} disabled={locked} className="min-w-0">
            <legend className="sr-only">{label}</legend>
            <FieldHeading field={field} showTitle={showTitles || fields.length > 1} />
            {input.type === "text" ? (
              <Textarea
                rows={1}
                className="max-h-48 min-h-8 py-1.5"
                aria-label={label}
                maxLength={input.maxLength ?? undefined}
                value={typeof draft[field.id] === "string" ? draft[field.id] as string : ""}
                onChange={(event) => set(field.id, event.target.value)}
              />
            ) : input.type === "number" ? (
              <Input
                type="number"
                className="h-8 max-w-48"
                aria-label={label}
                aria-invalid={invalid.includes(field.id) || undefined}
                min={input.minimum ?? undefined}
                max={input.maximum ?? undefined}
                step={input.integer ? 1 : "any"}
                value={typeof draft[field.id] === "string" ? draft[field.id] as string : ""}
                onChange={(event) => set(field.id, event.target.value)}
              />
            ) : input.type === "boolean" ? (
              <label className="flex items-center gap-2 text-sm">
                <Checkbox checked={draft[field.id] === true} onCheckedChange={(checked) => set(field.id, checked)} aria-label={label} />
                Yes
              </label>
            ) : input.multiple ? (
              <div className="flex flex-col gap-1.5">
                {input.options.map((option) => {
                  const selected = Array.isArray(draft[field.id]) ? draft[field.id] as string[] : [];
                  return (
                    <label key={option.value} className="flex items-center gap-2 text-sm">
                      <Checkbox
                        checked={selected.includes(option.value)}
                        onCheckedChange={(checked) => set(field.id, checked
                          ? [...selected, option.value]
                          : selected.filter((value) => value !== option.value))}
                      />
                      {option.label ?? option.value}
                    </label>
                  );
                })}
                {input.allowOther && (
                  <Input className="h-8" placeholder="Other" aria-label={`${label}: other`}
                    value={others[field.id] ?? ""}
                    onChange={(event) => setOthers((current) => ({ ...current, [field.id]: event.target.value }))} />
                )}
              </div>
            ) : (
              <div className="flex flex-col gap-1.5" role="radiogroup" aria-label={label}>
                {input.options.map((option) => (
                  <label key={option.value} className="flex items-center gap-2 text-sm">
                    <input type="radio" name={name} className="size-4 accent-primary"
                      checked={draft[field.id] === option.value}
                      onChange={() => set(field.id, option.value)} />
                    {option.label ?? option.value}
                  </label>
                ))}
                {input.allowOther && (
                  <label className="flex items-center gap-2 text-sm">
                    <input type="radio" name={name} className="size-4 accent-primary" aria-label="Other"
                      checked={draft[field.id] === OTHER}
                      onChange={() => set(field.id, OTHER)} />
                    <Input className="h-8" placeholder="Other" aria-label={`${label}: other`}
                      value={others[field.id] ?? ""}
                      onChange={(event) => {
                        const text = event.target.value;
                        setOthers((current) => ({ ...current, [field.id]: text }));
                        set(field.id, OTHER);
                      }} />
                  </label>
                )}
              </div>
            )}
            {invalid.includes(field.id) && (
              <p className="mt-1 text-xs text-destructive">{numberHint(field)}</p>
            )}
          </fieldset>
        );
      })}
      <div className="flex items-center gap-2">
        <Button type="submit" size="sm" disabled={locked || missing.length > 0 || invalid.length > 0}>
          {busy === "accept" ? <LoadingIcon className="animate-spin" /> : <SubmitIcon />}
          Submit
        </Button>
        <DeclineButton interaction={interaction} responding={responding} onRespond={onRespond} />
      </div>
    </form>
  );
}

function numberHint(field: InteractionFieldView): string {
  if (field.input.type !== "number") return "";
  const { integer, minimum, maximum } = field.input;
  const kind = integer ? "a whole number" : "a number";
  if (minimum != null && maximum != null) return `Enter ${kind} from ${minimum} to ${maximum}.`;
  if (minimum != null) return `Enter ${kind} of at least ${minimum}.`;
  if (maximum != null) return `Enter ${kind} of at most ${maximum}.`;
  return `Enter ${kind}.`;
}
