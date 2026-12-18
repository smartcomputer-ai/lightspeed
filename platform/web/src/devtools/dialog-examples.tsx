import { useState } from "react";
import { Button } from "@/components/ui/button";
import { InlineCode } from "@/components/ui/code-block";
import { ConfirmDialog } from "@/components/ui/confirm-dialog";
import { ErrorDialog, type ErrorCause } from "@/components/ui/error-dialog";
import { Field, FieldLabel } from "@/components/ui/field";
import { Input } from "@/components/ui/input";
import { RetryIcon } from "@/icons";
import { ComponentDocs } from "./component-docs";

/// The examples of the confirm and error dialogs (ui/confirm-dialog,
/// ui/error-dialog) in the UI overview. Nothing is deleted or sent: the
/// actions only wait a moment, and the names, ids and reports are made up.

const wait = (ms: number) => new Promise<void>((resolve) => setTimeout(resolve, ms));

/// What came of an example's action, beside its buttons.
function Outcome({ children }: { children: string }) {
  return <span role="status" className="text-xs text-muted-foreground">{children}</span>;
}

/* ---------------------------------------------------------- confirm dialog */

/// An action that takes a moment: once it works, once it fails.
export function ConfirmDeleteExample() {
  const [open, setOpen] = useState(false);
  // Apart from `open`, so the question stays the same while it fades out.
  const [offline, setOffline] = useState(false);
  const [outcome, setOutcome] = useState("");
  const ask = (withoutConnection: boolean) => {
    setOffline(withoutConnection);
    setOutcome("");
    setOpen(true);
  };
  return (
    <>
      <Button variant="outline" onClick={() => ask(false)}>Delete bot</Button>
      <Button variant="outline" onClick={() => ask(true)}>Delete bot (offline)</Button>
      <Outcome>{outcome}</Outcome>
      <ConfirmDialog
        open={open}
        onOpenChange={setOpen}
        title="Delete release-scribe?"
        description="The bot and its two schedules are deleted for good. The sessions it ran stay."
        confirmLabel="Delete bot"
        onConfirm={async () => {
          await wait(1500);
          if (offline) throw new Error("The server can't be reached. Check your connection and try again.");
          setOutcome("Deleted.");
        }}
      />
    </>
  );
}

const DRAFTS = ["Release notes 0.14 · 3 recipients", "Weekly triage · 12 recipients", "Incident review · 5 recipients"];

/// Weighty, but nothing is destroyed: the primary color, and a list of what
/// is affected. The handler returns nothing, so the dialog closes at once.
export function ConfirmSendExample() {
  const [open, setOpen] = useState(false);
  const [outcome, setOutcome] = useState("");
  return (
    <>
      <Button variant="outline" onClick={() => { setOutcome(""); setOpen(true); }}>Send drafts</Button>
      <Outcome>{outcome}</Outcome>
      <ConfirmDialog
        open={open}
        onOpenChange={setOpen}
        tone="primary"
        title="Send 3 drafts?"
        description="Each one is emailed to its recipients straight away."
        confirmLabel="Send drafts"
        cancelLabel="Not yet"
        onConfirm={() => setOutcome("Sent.")}
      >
        <ul className="grid gap-1 rounded-lg border bg-muted/40 px-3 py-2 text-muted-foreground">
          {DRAFTS.map((draft) => <li key={draft}>{draft}</li>)}
        </ul>
      </ConfirmDialog>
    </>
  );
}

const UNIVERSE = "acme-production";

/// For a mistake that would be expensive: the action waits for the name.
export function ConfirmTypedExample() {
  const [open, setOpen] = useState(false);
  const [typed, setTyped] = useState("");
  const [outcome, setOutcome] = useState("");
  return (
    <>
      <Button variant="outline" onClick={() => { setTyped(""); setOutcome(""); setOpen(true); }}>Delete universe</Button>
      <Outcome>{outcome}</Outcome>
      <ConfirmDialog
        open={open}
        onOpenChange={setOpen}
        title={`Delete ${UNIVERSE}?`}
        description="Everything in it is deleted for good: 14 bots, 212 sessions and 6 workspaces."
        confirmLabel="Delete universe"
        confirmDisabled={typed !== UNIVERSE}
        onConfirm={async () => {
          await wait(1200);
          setOutcome("Deleted.");
        }}
      >
        <Field>
          <FieldLabel htmlFor="confirm-universe">Type {UNIVERSE} to confirm</FieldLabel>
          <Input id="confirm-universe" value={typed} onChange={(event) => setTyped(event.target.value)} autoComplete="off" spellCheck={false} />
        </Field>
      </ConfirmDialog>
    </>
  );
}

const CONFIRM_USAGE = `import { ConfirmDialog } from "@/components/ui/confirm-dialog";

const [open, setOpen] = useState(false);

<Button variant="outline" onClick={() => setOpen(true)}>Delete bot</Button>
<ConfirmDialog
  open={open}
  onOpenChange={setOpen}
  title={\`Delete \${bot.name}?\`}
  description="The bot and its schedules are deleted for good. The sessions it ran stay."
  confirmLabel="Delete bot"
  // The dialog waits for the promise, and shows why it failed.
  onConfirm={() => deleteBot.mutateAsync(bot.id)}
/>`;

export function ConfirmDialogDocs() {
  return (
    <ComponentDocs
      file="delete-bot.tsx"
      code={CONFIRM_USAGE}
      use={[
        "Ask in the title (Delete this bot?) and say in the description what happens and what stays.",
        "Label the action with the verb and its thing (Delete bot), so the button makes sense without the question.",
        <>Return the action's promise from <InlineCode>onConfirm</InlineCode>: a mutation's <InlineCode>mutateAsync</InlineCode>, not its <InlineCode>mutate</InlineCode>. The dialog then shows progress, closes when it is done, and gives the reason when it fails.</>,
        "Ask for the name to be typed only where a mistake is expensive and easy to miss.",
        <>Hold <InlineCode>open</InlineCode> apart from the item it asks about. The dialog fades out with its text in it, which would otherwise change on the way.</>,
      ]}
      avoid={[
        "Don't ask before something that can be undone. Do it, and offer the way back.",
        "Don't label the buttons OK, or Yes and No.",
        "Don't put a form in it. A dialog with fields is a Dialog.",
        <>Don't use the danger tone for an action that destroys nothing; that is what <InlineCode>{'tone="primary"'}</InlineCode> is for.</>,
      ]}
      accessibility={[
        "It is an alert dialog: screen readers read its title and description as it opens, and a click outside does not dismiss it.",
        "The focus starts on Cancel, so Enter right after it opens never runs the action. A field in the body comes first instead.",
        "Escape cancels. While the action runs, neither Escape nor Cancel does anything, and the action is marked busy.",
        "A failure is announced, and the focus stays on the action that can try again. After closing, the focus returns to where it was.",
      ]}
      props={[
        { name: "open", type: "boolean", description: "Whether it shows." },
        { name: "onOpenChange", type: "(open: boolean) => void", description: "Called with false when it is cancelled, and when the action is done." },
        { name: "onConfirm", type: "() => void | Promise", description: "Runs the action. With a promise the dialog stays until it settles; a rejection or a thrown error shows its message." },
        { name: "title", type: "ReactNode", description: "The question." },
        { name: "description", type: "ReactNode", optional: true, description: "What happens, and what stays." },
        { name: "children", type: "ReactNode", optional: true, description: "What is affected in more detail, or a field to type a name into." },
        { name: "confirmLabel", type: "string", description: "The action." },
        { name: "cancelLabel", type: "string", default: '"Cancel"', description: "The way out." },
        { name: "tone", type: '"danger" | "primary"', default: '"danger"', description: "The color of the action: danger for what deletes or removes." },
        { name: "confirmDisabled", type: "boolean", default: "false", description: "Holds the action back, such as until a typed name matches." },
      ]}
    />
  );
}

/* ------------------------------------------------------------ error dialog */

/// The simplest case: what failed, why, and what to do.
export function ErrorMessageExample() {
  const [open, setOpen] = useState(false);
  return (
    <>
      <Button variant="outline" onClick={() => setOpen(true)}>Rename session</Button>
      <ErrorDialog
        open={open}
        onOpenChange={setOpen}
        title="Couldn't rename the session"
        message="Someone else renamed it a moment ago. Reload the page to see the new name, then try again."
      />
    </>
  );
}

const BOT_CAUSES: ErrorCause[] = [
  { label: "Schedule", message: "has four fields, not five", hint: "triggers[0].schedule" },
  { label: "Model", message: "writer-large is not offered by this provider", hint: "profile.model" },
  { label: "Reply channel", message: "is missing" },
];

const BOT_REPORT = `PUT /bots/release-scribe → 422 Unprocessable Content
Request: 7f3c2a9e-41d8-4b6e-9a51-0c2d8e6f1b44
Time: 2026-12-17T09:41:17.284Z

{
  "error": "validation_failed",
  "issues": [
    { "path": "triggers[0].schedule", "message": "expected 5 fields, got 4" },
    { "path": "profile.model", "message": "unknown model: writer-large" },
    { "path": "reply.channel", "message": "required" }
  ]
}`;

/// Causes someone can fix, with the server's answer as the report.
export function ErrorCausesExample() {
  const [open, setOpen] = useState(false);
  return (
    <>
      <Button variant="outline" onClick={() => setOpen(true)}>Save bot</Button>
      <ErrorDialog
        open={open}
        onOpenChange={setOpen}
        title="Couldn't save the bot"
        message="Three settings need correcting. Your changes are still here."
        causesLabel="Settings to correct"
        causes={BOT_CAUSES}
        details={BOT_REPORT}
      />
    </>
  );
}

const MCP_REPORT = `POST https://mcp.example.com/mcp → connection closed
Method: initialize
Attempts: 3 over 12.4 s
Request: 0b91e4d2-77aa-4f0c-8d36-5e2c9a1f7e10

ConnectionError: socket hang up (ECONNRESET)
  at Transport.send (mcp/transport.ts:118:13)
  at async Client.initialize (mcp/client.ts:64:22)
  at async connectServer (mcp/connect.ts:31:5)`;

/// A report that matters as much as the message: shown from the start, in
/// the wide size, with a retry.
export function ErrorRetryExample() {
  const [open, setOpen] = useState(false);
  const [outcome, setOutcome] = useState("");
  return (
    <>
      <Button variant="outline" onClick={() => { setOutcome(""); setOpen(true); }}>Connect MCP server</Button>
      <Outcome>{outcome}</Outcome>
      <ErrorDialog
        open={open}
        onOpenChange={setOpen}
        size="lg"
        title="Couldn't connect to the MCP server"
        message={<><InlineCode>mcp.example.com</InlineCode> closed the connection before it answered. The server is saved, but its tools are not available yet.</>}
        details={MCP_REPORT}
        detailsLabel="Connection log"
        defaultDetailsOpen
        actions={<Button onClick={() => { setOpen(false); setOutcome("Connected."); }}><RetryIcon data-icon="inline-start" />Try again</Button>}
      />
    </>
  );
}

const ERROR_USAGE = `import { ErrorDialog } from "@/components/ui/error-dialog";

const [open, setOpen] = useState(false);
const save = useMutation({ mutationFn: saveBot, onError: () => setOpen(true) });

<ErrorDialog
  open={open}
  onOpenChange={setOpen}
  title="Couldn't save the bot"
  message="Two settings need correcting. Your changes are still here."
  causes={[
    { label: "Schedule", message: "has four fields, not five", hint: "triggers[0].schedule" },
    { label: "Reply channel", message: "is missing" },
  ]}
  details={report} // status, request id, response
  actions={<Button onClick={() => { setOpen(false); save.mutate(bot); }}>Try again</Button>}
/>`;

export function ErrorDialogDocs() {
  return (
    <ComponentDocs
      file="save-bot.tsx"
      code={ERROR_USAGE}
      use={[
        "Say in the title what failed (Couldn't save the bot), and in the message why and where things stand (Your changes are still here).",
        "Name the causes someone can fix: the field, row or file, each with its message. The hint is for where it is in technical terms.",
        "Put the diagnostics in the details: status, request id, time, log. People can copy them for support without having to read them.",
        "Offer Try again when trying again has a real chance of working.",
      ]}
      avoid={[
        "Don't use it for what a field can say itself. A validation message belongs at its field, while it is being filled in.",
        "Don't put a raw provider, tool or MCP error in the title or message. Say it in plain words, and keep the original in the details.",
        "Don't use it for failures of something nobody asked for, such as a background refresh. Say those in the page.",
        "Don't put keys, tokens or authorization headers in the details: the report is made to be copied and sent on.",
      ]}
      accessibility={[
        "It is an alert dialog: screen readers read its title and message as it opens, and a click outside does not dismiss it.",
        "The focus starts on Close, so Enter leaves the dialog rather than trying again. Escape closes it too, and the focus returns to where it was.",
        "The details button says whether the report is showing. Long causes and reports scroll between the title and the buttons, which stay in view.",
      ]}
      props={[
        { name: "open", type: "boolean", description: "Whether it shows." },
        { name: "onOpenChange", type: "(open: boolean) => void", description: "Called with false when it is closed." },
        { name: "title", type: "ReactNode", description: "What failed, in a few words." },
        { name: "message", type: "ReactNode", optional: true, description: "Why, and where things stand now." },
        { name: "causes", type: "{ label, message, hint? }[]", default: "[]", description: "The things that went wrong and can be named." },
        { name: "causesLabel", type: "string", default: '"What went wrong"', description: "The heading over the causes." },
        { name: "details", type: "string", optional: true, description: "The full report. Without it there is no details button." },
        { name: "detailsLabel", type: "string", default: '"Error report"', description: "What the report's header says." },
        { name: "defaultDetailsOpen", type: "boolean", default: "false", description: "Starts with the report showing, each time it opens." },
        { name: "actions", type: "ReactNode", optional: true, description: "Buttons after Close, such as Try again." },
        { name: "size", type: '"default" | "lg"', default: '"default"', description: "lg for reports with long lines." },
      ]}
    />
  );
}
