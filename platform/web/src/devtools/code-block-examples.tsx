import { Card, CardContent, CardDescription, CardHeader, CardTitle } from "@/components/ui/card";
import { CodeBlock, InlineCode } from "@/components/ui/code-block";
import { ComponentDocs } from "./component-docs";

/// The examples of code blocks and inline code (ui/code-block) in the UI
/// overview. Names, ids and addresses are made up.

const COMMAND = `curl https://lightspeed.example.com/sessions \\
  -H "Authorization: Bearer $API_KEY" \\
  -H "Content-Type: application/json" \\
  -d '{"profile": "release-notes"}'`;

const TOOL_ARGUMENTS = JSON.stringify({ path: "notes/release-0.14.md", edits: [{ find: "## Unreleased", replace: "## 0.14.0" }], dryRun: false }, null, 2);

const LONG_COMMAND = `curl -X POST https://hooks.example.com/release-scribe -H "Content-Type: application/json" -d '{"type":"release.published","version":"0.14.0","channel":"stable"}'`;

const LOG_LINE = "2026-12-17T09:41:17.284Z ERROR Connection to mcp.example.com closed before the server answered initialize; retried 3 times over 12 s, and the last attempt ended with ECONNRESET (request 7f3c2a9e-41d8-4b6e-9a51-0c2d8e6f1b44)";

const BUILD_LOG = Array.from({ length: 24 }, (_, index) => `[${String(index + 1).padStart(2, "0")}/24] compiled package-${index + 1}`).join("\n");

export function CodeLanguagesExample() {
  return (
    <>
      <CodeBlock language="bash" code={COMMAND} />
      <CodeBlock language="Tool arguments" code={TOOL_ARGUMENTS} />
    </>
  );
}

export function CodeLongLinesExample() {
  return (
    <>
      <CodeBlock language="bash" code={LONG_COMMAND} />
      <CodeBlock language="Log" wrap code={LOG_LINE} />
    </>
  );
}

export function CodeTallExample() {
  return <CodeBlock language="Build output" code={BUILD_LOG} className="max-h-52 w-full" />;
}

export function InlineCodeExample() {
  return (
    <div className="grid max-w-2xl gap-3">
      <p className="text-sm leading-7">
        Set <InlineCode>API_KEY</InlineCode> before the first request. A session started from the profile{" "}
        <InlineCode>release-notes</InlineCode> reads its files under <InlineCode>/workspace/notes</InlineCode>.
      </p>
      <p className="text-xs leading-6 text-muted-foreground">
        It takes its size from the text around it: <InlineCode>max_turns</InlineCode> in a caption.
      </p>
    </div>
  );
}

/// Both together: the sentence names the key, the block holds the command.
export function CodeInCardExample() {
  return (
    <Card className="w-full max-w-xl">
      <CardHeader>
        <CardTitle>Send a test event</CardTitle>
        <CardDescription>From the command line, to release-scribe.</CardDescription>
      </CardHeader>
      <CardContent className="grid gap-3 text-sm">
        <p>Replace <InlineCode>release.published</InlineCode> with the event you want to try:</p>
        <CodeBlock language="bash" code={LONG_COMMAND} wrap />
      </CardContent>
    </Card>
  );
}

const USAGE = `import { CodeBlock, InlineCode } from "@/components/ui/code-block";

<p>Set <InlineCode>API_KEY</InlineCode>, then run:</p>
<CodeBlock language="bash" code={command} />

// Output: wrap its lines, and scroll past a height.
<CodeBlock language="Log" code={log} wrap className="max-h-80" />`;

export function CodeBlockDocs() {
  return (
    <ComponentDocs
      file="example.tsx"
      code={USAGE}
      use={[
        "Put what people are meant to copy in a CodeBlock: commands, configuration, request bodies. The button copies all of it, as it is.",
        "Say in the header what the text is: a language, a file name, or what it stands for, such as Tool arguments.",
        <>Wrap logs and messages with <InlineCode>wrap</InlineCode>. Let code and commands scroll sideways, so their lines stay whole.</>,
        "Use InlineCode for a name, a value or a short command in a sentence.",
      ]}
      avoid={[
        "Don't expect highlighting: the language is only a label.",
        "Don't show a whole secret. Shorten it (lsp_9f4c…), or name the variable that holds it.",
        "Don't use InlineCode for emphasis, or for the labels of buttons and fields.",
      ]}
      accessibility={[
        "The button is named Copy. It is renamed Copied once the clipboard has taken the text, or Copy failed if it has not, and goes back after a moment.",
        <>The code is in <InlineCode>{"<pre><code>"}</InlineCode>, which keeps its spaces and line breaks.</>,
        "On a page served over plain HTTP, where browsers withhold the clipboard, the button copies through a hidden field instead.",
      ]}
      props={[
        { name: "code", type: "string", description: "The text, shown and copied exactly as given." },
        { name: "language", type: "string", default: '"Text"', description: "What the header says." },
        { name: "wrap", type: "boolean", default: "false", description: "Wraps long lines, rather than scrolling sideways." },
        { name: "className", type: "string", optional: true, description: "On the block. With a maximum height, the code scrolls under its header." },
      ]}
    />
  );
}
