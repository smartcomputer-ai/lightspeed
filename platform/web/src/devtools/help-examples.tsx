import { useRef, useState } from "react";
import { ApproveIcon, BotIcon, RejectIcon, ResetIcon, SaveIcon, UploadIcon } from "@/icons";
import { Badge } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import { Card, CardAction, CardContent, CardDescription, CardFooter, CardHeader, CardTitle } from "@/components/ui/card";
import { Checkbox } from "@/components/ui/checkbox";
import { Field, FieldContent, FieldDescription, FieldGroup, FieldLabel, FieldLegend, FieldSet } from "@/components/ui/field";
import { HelpMenu } from "@/components/ui/help-menu";
import { helpTarget, type HelpTopic } from "@/components/ui/help-target";
import { InfoBox } from "@/components/ui/info-box";
import { Input } from "@/components/ui/input";
import { Select, SelectContent, SelectItem, SelectTrigger, SelectValue } from "@/components/ui/select";
import { SettingsDisclosure } from "@/components/ui/settings-disclosure";
import { Switch } from "@/components/ui/switch";
import { IdText, Table, TableBody, TableCell, TableHead, TableHeader, TableRow } from "@/components/ui/table";
import { Tabs, TabsContent, TabsList, TabsTrigger } from "@/components/ui/tabs";
import { StatusDot } from "@/components/bot/status";
import { CodeCopy } from "./CodeCopy";

/// The UI overview's help examples (ui/help-menu, ui/help-target): small
/// screens that document their own features, each with its own help menu
/// scoped to it, since several share the overview's page.

/* ------------------------------------------------------------------ tool approvals */

const CALLS = [
  { id: "call-7f2a", tool: "shell.exec", detail: "pnpm test --filter scheduler" },
  { id: "call-7f2b", tool: "fs.write", detail: "src/scheduler/clock.ts" },
  { id: "call-7f2c", tool: "github.create_pull_request", detail: "Fix the flaky scheduler test" },
] as const;

type Decision = "approved" | "rejected";

// Topics without state live outside render, so a re-render keeps their targets registered as they are.
const REVIEW_TOPIC: HelpTopic = {
  title: "Review tool calls",
  priority: 10,
  content: "The agent has paused its run until you decide on these calls. Approved calls run in the session's environment, with its credentials. Rejected calls are reported back to the agent, which can try another way.\nThis example runs nothing, so try it freely.",
};

const STATES_TOPIC: HelpTopic = {
  title: "Read a call's state",
  content: () => (
    <>
      <p>Each call shows where it stands. Only waiting calls can be selected.</p>
      <Table aria-label="Tool call states">
        <TableHeader>
          <TableRow><TableHead>State</TableHead><TableHead>Meaning</TableHead></TableRow>
        </TableHeader>
        <TableBody>
          <TableRow><TableCell><Badge variant="outline">Waiting</Badge></TableCell><TableCell className="whitespace-normal">The run is paused on it.</TableCell></TableRow>
          <TableRow><TableCell><Badge variant="secondary">Approved</Badge></TableCell><TableCell className="whitespace-normal">It runs as soon as the run resumes.</TableCell></TableRow>
          <TableRow><TableCell><Badge variant="destructive">Rejected</Badge></TableCell><TableCell className="whitespace-normal">The agent is told, and plans around it.</TableCell></TableRow>
        </TableBody>
      </Table>
    </>
  ),
};

const APPROVE_TOPIC: HelpTopic = {
  title: "Approve a selection",
  content: () => (
    <ol>
      <li>Tick the waiting calls you trust.</li>
      <li>Check what each one does: the command, the file or the pull request.</li>
      <li>Choose <strong>Approve selected</strong>. The run continues with them.</li>
    </ol>
  ),
};

const REJECT_TOPIC: HelpTopic = {
  title: "Reject a call",
  content: () => (
    <>
      <p>Rejecting does not end the session: the agent learns the call was refused and looks for another way. Reject anything that reaches further than the task needs.</p>
      <p>Select a call first. Until then, <strong>Reject</strong> and <strong>Approve selected</strong> stay disabled.</p>
    </>
  ),
};

const RESET_TOPIC: HelpTopic = {
  title: "Reset the example",
  content: "Return every call to Waiting to practise another review. This button, and this topic, appear once you have decided on a call.",
};

/// A documented screen: a session's tool calls waiting for approval, with
/// a topic on the card, the table, and each action. Deciding on a call
/// reveals Reset, whose topic then joins the manual and the tour.
export function ToolApprovalsExample() {
  const screen = useRef<HTMLDivElement>(null);
  const [selected, setSelected] = useState<string[]>([]);
  const [decided, setDecided] = useState<Record<string, Decision>>({});
  const waiting = CALLS.filter((call) => !decided[call.id]).length;
  const decide = (decision: Decision) => {
    setDecided({ ...decided, ...Object.fromEntries(selected.map((id) => [id, decision])) });
    setSelected([]);
  };
  return (
    <div ref={screen} className="w-full">
      <Card {...helpTarget(REVIEW_TOPIC)}>
        <CardHeader>
          <CardTitle>Tool approvals</CardTitle>
          <CardDescription>Fix the flaky scheduler test · paused for your decision</CardDescription>
          <CardAction className="flex items-center gap-2">
            <Badge variant="outline">{waiting} waiting</Badge>
            <HelpMenu scope={screen} manualTitle="Tool approvals" />
          </CardAction>
        </CardHeader>
        <CardContent className="px-0">
          <Table {...helpTarget(STATES_TOPIC)} aria-label="Tool calls waiting for approval">
            <TableHeader>
              <TableRow>
                <TableHead className="w-0 pl-(--card-spacing)"><span className="sr-only">Select</span></TableHead>
                <TableHead>Tool</TableHead>
                <TableHead>Does</TableHead>
                <TableHead className="pr-(--card-spacing)">State</TableHead>
              </TableRow>
            </TableHeader>
            <TableBody>
              {CALLS.map((call) => {
                const decision = decided[call.id];
                const ticked = selected.includes(call.id);
                return (
                  <TableRow key={call.id} data-state={ticked ? "selected" : undefined}>
                    <TableCell className="pl-(--card-spacing)">
                      <Checkbox
                        aria-label={`Select ${call.tool}`}
                        disabled={!!decision}
                        checked={ticked}
                        onCheckedChange={(checked) => setSelected(checked ? [...selected, call.id] : selected.filter((id) => id !== call.id))}
                      />
                    </TableCell>
                    <TableCell><IdText>{call.tool}</IdText></TableCell>
                    <TableCell className="max-w-64 truncate text-muted-foreground">{call.detail}</TableCell>
                    <TableCell className="pr-(--card-spacing)">
                      {decision === "approved" ? <Badge variant="secondary">Approved</Badge>
                        : decision === "rejected" ? <Badge variant="destructive">Rejected</Badge>
                        : <Badge variant="outline">Waiting</Badge>}
                    </TableCell>
                  </TableRow>
                );
              })}
            </TableBody>
          </Table>
        </CardContent>
        <CardFooter className="flex flex-wrap items-center justify-between gap-3">
          <span aria-live="polite" className="text-sm text-muted-foreground">{selected.length} selected</span>
          <div className="flex flex-wrap gap-2">
            {Object.keys(decided).length > 0 && (
              <Button variant="ghost" size="sm" {...helpTarget(RESET_TOPIC)} onClick={() => { setDecided({}); setSelected([]); }}>
                <ResetIcon data-icon="inline-start" />
                Reset example
              </Button>
            )}
            <Button variant="outline" size="sm" disabled={!selected.length} {...helpTarget(REJECT_TOPIC)} onClick={() => decide("rejected")}>
              <RejectIcon data-icon="inline-start" />
              Reject
            </Button>
            <Button size="sm" disabled={!selected.length} {...helpTarget(APPROVE_TOPIC)} onClick={() => decide("approved")}>
              <ApproveIcon data-icon="inline-start" />
              Approve selected
            </Button>
          </div>
        </CardFooter>
      </Card>
    </div>
  );
}

/* ------------------------------------------------------------------ bot settings */

const MODEL_KEY_TOPIC: HelpTopic = {
  title: "Connect a model key first",
  // A prerequisite: first in the manual and the tour, wherever it sits on the screen.
  priority: 5,
  content: "The bot cannot start a run until its model has a key. Add one under Models, then come back: this note disappears, and so does its topic.",
};

const SCHEDULE_TOPIC: HelpTopic = {
  title: "Choose when the bot runs",
  content: () => (
    <p>A run starts at the chosen time, read in the chosen time zone: <strong>09:00</strong> in Europe/Zurich stays nine in the morning there, summer and winter.</p>
  ),
};

const APPROVAL_TOPIC: HelpTopic = {
  title: "Ask before running tools",
  content: "On, the bot pauses before each tool call and waits for someone to approve it. Turn it off only for bots whose tools cannot change anything outside their workspace.",
};

const LIMITS_TOPIC: HelpTopic = {
  title: "Customize limits",
  content: "A run stops when it reaches either limit, and its session says which one. Raise them for long refactors, lower them for bots that answer questions.",
};

const SAVE_TOPIC: HelpTopic = {
  title: "Save the settings",
  content: "Save stays disabled until you change something, so a disabled Save means there is nothing to lose.",
};

/// Help in a page header: a bot's settings, with a ghost help button among
/// the header's tools. One topic covers a whole field set rather than each
/// field, a prerequisite comes first by priority, the disabled Save
/// explains what enables it, and the limits' topic joins only while
/// Customize limits is open.
export function BotSettingsExample() {
  const screen = useRef<HTMLDivElement>(null);
  const [dirty, setDirty] = useState(false);
  const [keyMissing, setKeyMissing] = useState(true);
  const changed = () => setDirty(true);
  return (
    <div ref={screen} className="w-full overflow-hidden rounded-xl border bg-background">
      <header className="flex items-center gap-3 border-b px-4 py-3">
        <BotIcon className="size-5 text-muted-foreground" />
        <div className="grid min-w-0 gap-0.5">
          <h3 className="truncate text-sm font-semibold">release-scribe</h3>
          <span className="flex items-center gap-1.5 text-xs text-muted-foreground"><StatusDot tone="idle" />Idle · next run Monday 09:00</span>
        </div>
        <div className="ml-auto flex items-center gap-1">
          <Button variant="ghost" size="sm">Run now</Button>
          <HelpMenu scope={screen} variant="ghost" manualTitle="Bot settings" />
        </div>
      </header>
      <div className="grid gap-6 p-4">
        {keyMissing && (
          <InfoBox tone="warning" title="Connect a model key first" {...helpTarget(MODEL_KEY_TOPIC)}>
            <span>claude-sonnet-5-5 has no key in this universe. </span>
            <button type="button" className="cursor-action underline underline-offset-4" onClick={() => setKeyMissing(false)}>Pretend one was added</button>
          </InfoBox>
        )}
        <FieldSet {...helpTarget(SCHEDULE_TOPIC)}>
          <FieldLegend>Schedule</FieldLegend>
          <div className="grid gap-4 sm:grid-cols-3">
            <Field>
              <FieldLabel>Runs</FieldLabel>
              <Select defaultValue="Every weekday" onValueChange={changed}>
                <SelectTrigger aria-label="Runs"><SelectValue /></SelectTrigger>
                <SelectContent>
                  <SelectItem value="Every weekday">Every weekday</SelectItem>
                  <SelectItem value="Every day">Every day</SelectItem>
                  <SelectItem value="Every Monday">Every Monday</SelectItem>
                </SelectContent>
              </Select>
            </Field>
            <Field>
              <FieldLabel htmlFor="help-bot-time">At</FieldLabel>
              <Input id="help-bot-time" defaultValue="09:00" onChange={changed} />
            </Field>
            <Field>
              <FieldLabel htmlFor="help-bot-zone">Time zone</FieldLabel>
              <Input id="help-bot-zone" defaultValue="Europe/Zurich" onChange={changed} />
            </Field>
          </div>
        </FieldSet>
        <Field orientation="horizontal" {...helpTarget(APPROVAL_TOPIC)}>
          <Switch id="help-bot-approval" defaultChecked onCheckedChange={changed} />
          <FieldContent>
            <FieldLabel htmlFor="help-bot-approval">Ask before running tools</FieldLabel>
            <FieldDescription>Each tool call waits for an approval.</FieldDescription>
          </FieldContent>
        </Field>
        <SettingsDisclosure summary="Default limits" action="Customize limits">
          <FieldGroup className="grid gap-4 sm:grid-cols-2" {...helpTarget(LIMITS_TOPIC)}>
            <Field>
              <FieldLabel htmlFor="help-bot-minutes">Run time (minutes)</FieldLabel>
              <Input id="help-bot-minutes" type="number" defaultValue={30} onChange={changed} />
            </Field>
            <Field>
              <FieldLabel htmlFor="help-bot-calls">Tool calls per run</FieldLabel>
              <Input id="help-bot-calls" type="number" defaultValue={200} onChange={changed} />
            </Field>
          </FieldGroup>
        </SettingsDisclosure>
      </div>
      <footer className="flex justify-end gap-2 border-t px-4 py-3">
        <Button disabled={!dirty} {...helpTarget(SAVE_TOPIC)} onClick={() => setDirty(false)}>
          <SaveIcon data-icon="inline-start" />
          Save
        </Button>
      </footer>
    </div>
  );
}

/* ------------------------------------------------------------------ environment tabs */

const TABS_TOPIC: HelpTopic = {
  title: "Switch views",
  priority: 1,
  content: "Overview, Files and Activity show the same environment. The help follows the open tab: each one brings its own topics.",
};

const FACTS_TOPIC: HelpTopic = {
  title: "Read the environment's facts",
  content: () => (
    <ul>
      <li><strong>Provider</strong> runs the environment, here an Incus host.</li>
      <li><strong>Image</strong> is what it was created from.</li>
      <li><strong>Size</strong> is the CPU and memory it has to work with.</li>
    </ul>
  ),
};

const RESTART_TOPIC: HelpTopic = {
  title: "Restart the environment",
  content: "A restart stops what is running in the environment and starts it again. Sessions using it wait until it is back.",
};

const FILES_TOPIC: HelpTopic = {
  title: "Browse its files",
  content: "These are the environment's own files, not a workspace's: an agent's changes show here as it makes them.",
};

const UPLOAD_TOPIC: HelpTopic = {
  title: "Upload a file",
  content: "Add a file to the environment for its sessions to work on.",
};

const ACTIVITY_TOPIC: HelpTopic = {
  title: "Follow its activity",
  content: "Starts, stops and the commands sessions ran, in order. A red dot marks a command that failed.",
};

/// Topics follow what is shown: an environment with tabs, where only the
/// open tab's topics are in the manual and the tour (the others are not
/// rendered). The tab list's topic comes first by priority.
export function EnvironmentTabsExample() {
  const screen = useRef<HTMLDivElement>(null);
  return (
    <div ref={screen} className="w-full rounded-xl border bg-background p-4">
      <Tabs defaultValue="overview" className="gap-4">
        <div className="flex items-center justify-between gap-3">
          <TabsList {...helpTarget(TABS_TOPIC)}>
            <TabsTrigger value="overview">Overview</TabsTrigger>
            <TabsTrigger value="files">Files</TabsTrigger>
            <TabsTrigger value="activity">Activity</TabsTrigger>
          </TabsList>
          <HelpMenu scope={screen} variant="ghost" manualTitle="ci-runner" />
        </div>
        <TabsContent value="overview" className="grid gap-4">
          <dl className="grid grid-cols-[auto_1fr] gap-x-4 gap-y-1 rounded-lg bg-muted/50 p-3 text-sm" {...helpTarget(FACTS_TOPIC)}>
            <dt className="text-muted-foreground">Provider</dt><dd>Incus · zrh-1</dd>
            <dt className="text-muted-foreground">Image</dt><dd className="font-mono text-xs leading-5">ubuntu-24.04-node24</dd>
            <dt className="text-muted-foreground">Size</dt><dd>4 CPU · 8 GB</dd>
          </dl>
          <Button variant="outline" size="sm" className="w-fit" {...helpTarget(RESTART_TOPIC)}>Restart</Button>
        </TabsContent>
        <TabsContent value="files" className="grid gap-3">
          <ul className="grid divide-y rounded-lg border text-sm" {...helpTarget(FILES_TOPIC)}>
            {["/workspace/package.json", "/workspace/src/scheduler/clock.ts", "/workspace/pnpm-lock.yaml"].map((path) => (
              <li key={path} className="px-3 py-2 font-mono text-xs">{path}</li>
            ))}
          </ul>
          <Button variant="outline" size="sm" className="w-fit" {...helpTarget(UPLOAD_TOPIC)}>
            <UploadIcon data-icon="inline-start" />
            Upload
          </Button>
        </TabsContent>
        <TabsContent value="activity">
          <ol className="grid gap-2 text-sm" {...helpTarget(ACTIVITY_TOPIC)}>
            <li className="flex items-center gap-2"><StatusDot tone="ready" /><span>Started</span><span className="text-muted-foreground">· 09:00</span></li>
            <li className="flex items-center gap-2"><StatusDot tone="attention" /><code className="font-mono text-xs">pnpm test --filter scheduler</code><span className="text-muted-foreground">· failed · 09:04</span></li>
            <li className="flex items-center gap-2"><StatusDot tone="ready" /><code className="font-mono text-xs">pnpm test --filter scheduler</code><span className="text-muted-foreground">· 09:12</span></li>
          </ol>
        </TabsContent>
      </Tabs>
    </div>
  );
}

/* ------------------------------------------------------------------ one topic */

const API_KEY_TOPIC: HelpTopic = {
  title: "Use an API key",
  content: () => (
    <>
      <p>Programs use the key's secret to act with the key's access. The secret is shown once, when the key is created, and cannot be recovered.</p>
      <p>Lost it? <strong>Replace the secret</strong>: the key keeps its name, access and expiry, and the old secret stops working at once.</p>
    </>
  ),
};

/// With a single topic there is nothing to tour: the menu offers the
/// manual alone, without Show me or the tour button.
export function SingleTopicExample() {
  const screen = useRef<HTMLDivElement>(null);
  return (
    <div ref={screen} className="flex w-full max-w-md items-center gap-3 rounded-xl border bg-background p-4">
      <div className="grid min-w-0 flex-1 gap-0.5" {...helpTarget(API_KEY_TOPIC)}>
        <span className="text-sm font-medium">deploy-pipeline</span>
        <IdText className="text-muted-foreground">lsp_9f4c…</IdText>
      </div>
      <HelpMenu scope={screen} manualTitle="API key" />
    </div>
  );
}

/* ------------------------------------------------------------------ guidance */

const INTEGRATION_CODE = `import { useRef } from "react";
import { Button } from "@/components/ui/button";
import { HelpMenu } from "@/components/ui/help-menu";
import { helpTarget, type HelpTopic } from "@/components/ui/help-target";

// Static topics live outside render.
const APPROVE: HelpTopic = {
  title: "Approve a tool call",
  content: "Approved calls run in the session's environment, with its credentials.",
};

function ToolApprovals({ approve }: { approve: () => void }) {
  const screen = useRef<HTMLElement>(null);
  return (
    <section ref={screen}>
      <header>
        <h2>Tool approvals</h2>
        <HelpMenu scope={screen} manualTitle="Tool approvals" />
      </header>
      <Button onClick={approve} {...helpTarget(APPROVE)}>Approve</Button>
    </section>
  );
}`;

/// How to integrate and write help, beside the examples above.
export function HelpGuidance() {
  return (
    <div className="grid max-w-3xl gap-8 text-sm leading-relaxed [&_h3]:mb-2 [&_h3]:text-base [&_h3]:font-semibold [&_p+p]:mt-2 [&_p]:text-foreground/85 [&_code]:font-mono [&_code]:text-[0.85em]">
      <section>
        <h3>Integrate help into a screen</h3>
        <p>
          Place one <code>HelpMenu</code> in the screen's header and give it a <code>scope</code>: the element holding the features it
          explains. Spread <code>helpTarget(topic)</code> onto each feature where it is used, on a native element or any component that
          passes its props and ref through. The manual and the tour both read the topic's title and content, so a change to the workflow
          needs one documentation edit.
        </p>
        <CodeCopy title="tool-approvals.tsx" code={INTEGRATION_CODE} className="mt-3" />
        <p>
          Put shared instructions on a list or table, so they appear once rather than once per row. Hidden features join the help when
          they become visible, and disabled controls can still explain what enables them. A target that already has a ref passes it as
          the second argument: <code>helpTarget(topic, ref)</code>.
        </p>
      </section>
      <section>
        <h3>Write help for the decision</h3>
        <p>
          Start with the question someone is likely to ask at that control. At <strong>Approve selected</strong>, a reader needs to know
          what will run and with which access. A useful explanation is "Approved calls run in the session's environment, with its
          credentials."
        </p>
        <p>
          Keep prerequisites on the screen when everyone needs them to proceed: a note beside a disabled button can say "Select a call
          first." Save the longer explanation for the help.
        </p>
      </section>
      <section>
        <h3>Make the manual easy to scan</h3>
        <p>
          Give each topic a task-based title, such as <strong>Approve a selection</strong>. Use the labels people see on screen and begin
          with the outcome. Each topic should make sense to a reader who jumps straight to it: <strong>Show me</strong> takes them from
          it to the matching feature, and <strong>Start guided tour</strong> in the manual's footer walks through the whole screen.
        </p>
        <p>
          Use a short list for a sequence and a table when people compare values, as in the call states above. Content written as a
          function is rendered only while it is read.
        </p>
      </section>
      <section>
        <h3>Guide one task at a time</h3>
        <p>
          Follow the order of the task: select the calls, check what they do, then decide. Let document order set the sequence, and give
          a prerequisite a higher <code>priority</code> only when it must come first, as the missing model key does in the bot settings.
        </p>
        <p>
          Keep each step short enough to read while looking at its target. <strong>Next</strong> moves on; the reader chooses whether to
          act on the page, which stays usable under the tour. Try the tour with a keyboard and at phone width, to check that each target
          stays in view and the way back to the manual is easy to find.
        </p>
      </section>
    </div>
  );
}
