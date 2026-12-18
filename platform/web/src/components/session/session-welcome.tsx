import { useState } from "react";
import { SessionIcon } from "@/icons";

const draftGreetings = [
  "What should we work on?",
  "What’s on your mind?",
  "What are we doing today?",
  "Where should we start?",
  "What can I help you with?",
  "Where are we headed?",
  "What’s on the launchpad?",
  "What shall we explore today?",
  "What’s on the radar?",
  "Where should we set our course?",
  "What should we put in motion?",
  "What’s our next frontier?",
  "Where to, Captain?",
];

function DraftGreeting() {
  const [greeting] = useState(() => draftGreetings[Math.floor(Math.random() * draftGreetings.length)]);
  return (
    <h2 className="mb-3 self-end text-center text-xl font-semibold tracking-tight text-balance @sm:text-2xl [@media(min-height:480px)]:mb-9 [@media(min-height:480px)]:@sm:mb-12">
      {greeting}
    </h2>
  );
}

/// An empty session: an invitation to whoever can write to it, a plain note
/// to anyone who cannot.
export function SessionWelcome({
  state,
  unshared = false,
}: {
  state: "draft" | "open" | "closed" | "readOnly" | "controlled";
  unshared?: boolean;
}) {
  if (state === "draft") return <DraftGreeting />;
  const [title, body] = {
    open: [
      "What should we work on?",
      "Ask a question or hand over a task. The agent works through it here, step by step, and you can steer it while it runs.",
    ],
    controlled: [
      "Nothing here yet",
      "This session is driven by its manager; its work will appear here.",
    ],
    readOnly: ["Nothing here yet", "Messages and the agent's work will appear here."],
    closed: ["This session is closed", "It ended before anything was said."],
  }[state];
  return (
    <div className="flex min-h-[45vh] flex-col items-center justify-center gap-3 px-4 text-center">
      <SessionIcon className="size-10 text-muted-foreground/50" />
      <h2 className="text-lg font-medium tracking-tight">{title}</h2>
      <p className="max-w-md text-sm text-muted-foreground">{body}</p>
      {unshared && state === "open" && (
        <p className="max-w-md text-xs text-muted-foreground">
          Only you and the universe's admins see this session until you share it.
        </p>
      )}
    </div>
  );
}
