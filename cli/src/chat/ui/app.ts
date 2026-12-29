import {
  Container, Editor, isKeyRelease, matchesKey, ProcessTerminal, type Component, type RgbColor, type Terminal, truncateToWidth, TuiMainScreen,
} from "@earendil-works/pi-tui";
import type { InteractionView } from "@lightspeed-ai/sdk";
import { isFollowDraft } from "@lightspeed-ai/transcript";
import { CliError } from "../../output.js";
import { answerableInChat, interactionText } from "../answers.js";
import { COMMANDS, CommandCompletions, parseCommand, type ChatActions, type SlashCommand } from "../commands.js";
import { effortChoices, modelChoices, responseChoices, sessionChoices, skillPickerChoices, tokenChoices, type Choice } from "../pickers.js";
import { type ChatSession, errorText, type StreamState } from "../session.js";
import { describeProfile } from "../../commands/session-config.js";
import { type ChatSettings, parseEffort, parseMaxTokens } from "../settings.js";
import { userLines } from "./entries.js";
import { Picker } from "./picker.js";
import { bold, cyan, dim, editorTheme, red, userBand, yellow } from "./theme.js";
import { clean, elapsed, fit, hanging, oneLine, plural } from "./text.js";
import { TranscriptView } from "./transcript-view.js";

const FRAMES = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];
const FRAME_MS = 100;
const COLOR_QUERY_MS = 200;
/** Rows the transcript always keeps, so that what streams in is complete before it scrolls off. */
const TRANSCRIPT_ROWS = 6;
const MESSAGE_LINES = 5;
const SIGNALS = { SIGHUP: 1, SIGTERM: 15 } as const;

export interface ChatAppOptions {
  session: ChatSession;
  /** Open another session, or a new one without an ID. Settings are those to keep when it is the same session again. */
  openSession: (id?: string, settings?: ChatSettings) => Promise<ChatSession>;
  /** Where the chat runs, for the header and /status. */
  place: readonly (readonly [label: string, value: string])[];
  /** The short form for the footer. */
  footer?: string;
  details: boolean;
  stats: boolean;
  terminal?: Terminal;
}

/** A component drawn by a function. */
class Lines implements Component {
  constructor(private readonly draw: (width: number) => string[]) {}
  render(width: number): string[] { return fit(this.draw(width), width); }
  invalidate(): void {}
}

export interface ChatAppResult {
  /** The session that was open last. */
  session: ChatSession;
  exitCode: number;
}

/** Runs the chat until the person leaves it. */
export function runChatApp(options: ChatAppOptions): Promise<ChatAppResult> {
  return new ChatApp(options).run();
}

class ChatApp implements ChatActions {
  private readonly tui: TuiMainScreen;
  private readonly editor: Editor;
  private readonly transcript: TranscriptView;
  private readonly bottom = new Container();
  private readonly input = new Container();
  private session: ChatSession;
  private stats: boolean;
  private details: boolean;
  private notice: { text: string; error: boolean } | undefined;
  private stream: StreamState = { kind: "live" };
  /** False until the first frame. What is drawn before that would have to be drawn again. */
  private ready = false;
  private left = false;
  private exitCode = 0;
  /** The next submitted text answers this question. */
  private answering: InteractionView | undefined;
  private picker: Picker<unknown> | undefined;
  private working: string | undefined;
  private timer: NodeJS.Timeout | undefined;
  private finish!: () => void;

  constructor(private readonly options: ChatAppOptions) {
    this.session = options.session;
    this.stats = options.stats;
    this.details = options.details;
    this.tui = new TuiMainScreen(options.terminal ?? new ProcessTerminal());
    this.editor = new Editor(this.tui, editorTheme, { autocompleteMaxVisible: 8 });
    this.editor.setAutocompleteProvider(new CommandCompletions());
    this.editor.onSubmit = text => void this.attempt(() => this.submit(text));
    this.input.addChild(this.editor);
    this.transcript = new TranscriptView({ details: this.details, stats: this.stats, band: line => line }, () => this.tui.terminal.rows - this.bottom.render(this.tui.terminal.columns).length);
    this.bottom.addChild(new Lines(this.aboveLines));
    this.bottom.addChild(new Lines(this.activityLines));
    this.bottom.addChild(this.input);
    this.bottom.addChild(new Lines(this.footerLines));
    this.tui.addChild(new Lines(this.headerLines));
    this.tui.addChild(this.transcript);
    this.tui.addChild(this.bottom);
  }

  async run(): Promise<ChatAppResult> {
    const done = new Promise<void>(resolve => { this.finish = resolve; });
    const stop = (signal: NodeJS.Signals) => { this.exitCode = 128 + SIGNALS[signal as keyof typeof SIGNALS]; this.exit(); };
    for (const signal of Object.keys(SIGNALS)) process.once(signal, stop);
    this.tui.addInputListener(data => this.intercept(data) ? { consume: true } : undefined);
    this.tui.setFocus(this.editor);
    this.tui.start();
    // Before anything is drawn: a color that comes later would mean drawing it all again.
    const colors = this.tui.queryTerminalColors({ timeoutMs: COLOR_QUERY_MS, onLateReply: late => this.useBackground(late.background) });
    await Promise.race([colors.then(({ background }) => this.useBackground(background), () => {}), done]);
    this.ready = true;
    if (!this.left) this.show(this.session);
    try {
      await done;
    } finally {
      clearInterval(this.timer);
      this.session.stop();
      for (const signal of Object.keys(SIGNALS)) process.off(signal, stop);
      this.tui.stop();
    }
    return { session: this.session, exitCode: this.exitCode };
  }

  private useBackground(background: RgbColor | undefined): void {
    if (background) this.transcript.setBand(userBand(background));
  }

  private show(session: ChatSession): void {
    if (this.session !== session) this.session.stop();
    this.session = session;
    this.answering = undefined;
    this.stream = { kind: "live" };
    session.onChange = () => this.update();
    session.onStream = stream => { this.stream = stream; this.update(); };
    this.update();
    void session.follow();
  }

  private update(): void {
    this.transcript.setEntries(this.session.entries);
    if (this.answering && !this.session.interactions.includes(this.answering)) this.answering = undefined;
    const animate = this.working !== undefined || (this.session.busy && !this.held());
    if (animate) this.timer ??= setInterval(() => this.tui.requestRender(), FRAME_MS);
    else { clearInterval(this.timer); this.timer = undefined; }
    this.tui.requestRender();
  }

  /** The interaction that keeps the active run waiting for a person. */
  private held(): InteractionView | undefined {
    const { activeRun } = this.session.state;
    return activeRun ? this.session.interactions.find(({ blocking, runId }) => blocking && runId === activeRun.runId) : undefined;
  }

  // Input

  private intercept(data: string): boolean {
    if (isKeyRelease(data) || this.picker) return false;
    const empty = this.editor.getText() === "";
    if (matchesKey(data, "ctrl+c")) {
      if (this.session.busy) void this.attempt(() => this.interrupt());
      else if (!empty) this.editor.setText("");
      else this.exit();
      this.tui.requestRender();
      return true;
    }
    if (matchesKey(data, "ctrl+d") && empty) { this.exit(); return true; }
    if (matchesKey(data, "escape") && this.answering && !this.editor.isShowingAutocomplete()) {
      this.answering = undefined;
      this.update();
      return true;
    }
    if (matchesKey(data, "enter") && empty && !this.answering && this.session.interactions.length) {
      void this.attempt(() => this.pickResponse(this.held() ?? this.session.interactions[0]!));
      return true;
    }
    return false;
  }

  private async submit(input: string): Promise<void> {
    const text = input.trim();
    if (!text) return;
    this.notice = undefined;
    this.editor.addToHistory(text);
    const command = parseCommand(text);
    if (command) return command.command.run(this, command.args);
    const { answering } = this;
    if (answering) {
      await this.session.respond(answering, "accept", { answer: text });
      this.answering = undefined;
      return;
    }
    if (this.session.closed) throw new CliError("This session is closed. Use /new to start another one.");
    await this.session.send(text);
  }

  /** Show a failure instead of letting it end the chat. */
  private async attempt(action: () => void | Promise<void>): Promise<void> {
    try {
      await action();
    } catch (error) {
      this.tell(errorText(error), true);
    }
    this.update();
  }

  private async during<T>(label: string, action: () => Promise<T>): Promise<T> {
    this.working = label;
    this.update();
    try { return await action(); } finally { this.working = undefined; this.update(); }
  }

  private tell(text: string, error = false): void {
    this.notice = { text, error };
    this.update();
  }

  private pick<T>(title: string, choices: Choice<T>[], choose: (value: T) => void | Promise<void>): void {
    const picker = new Picker<T>(title, choices, Math.max(3, Math.min(8, this.tui.terminal.rows - TRANSCRIPT_ROWS - 8)), choice => {
      this.picker = undefined;
      this.input.clear();
      this.input.addChild(this.editor);
      this.tui.setFocus(this.editor);
      void this.attempt(() => {
        if (choice?.disabled) throw new CliError(`${choice.label} is unavailable: ${choice.disabled}`);
        if (choice) return choose(choice.value);
      });
    });
    this.picker = picker as Picker<unknown>;
    this.input.clear();
    this.input.addChild(picker);
    this.tui.setFocus(picker);
    this.update();
  }

  // Actions of slash commands

  async pickModel(name?: string): Promise<void> {
    const { model } = this.session;
    if (!model) throw new CliError("This session's model is not known.");
    const use = (value: string) => {
      this.session.setModel({ ...model, model: value });
      this.tell(`The next run uses ${value}.`);
    };
    if (name) return use(name);
    const list = await this.during("loading models", () => this.session.client.listModels({ selectableOnly: true }));
    const failed = list.providers?.find(({ providerId, error }) => providerId === model.providerId && error);
    if (failed) this.tell(`${failed.providerId}: ${failed.error}`, true);
    this.pick(`Model · ${model.providerId}`, modelChoices(list, model), use);
  }

  async pickEffort(value?: string): Promise<void> {
    const use = (effort: string | undefined) => {
      this.session.setEffort(effort);
      this.tell(`The next run uses ${effort ? `effort ${effort}` : "the default effort"}.`);
    };
    if (value) return use(parseEffort(value));
    const list = await this.during("loading models", () => this.session.client.listModels({ selectableOnly: true }));
    this.pick("Effort", effortChoices(list, this.session.model, this.session.settings.effort), use);
  }

  async pickMaxTokens(value?: string): Promise<void> {
    const use = (tokens: number | undefined) => {
      this.session.setMaxTokens(tokens);
      this.tell(tokens === undefined ? "The next run has the default token limit." : `The next run may write up to ${tokens} tokens per response.`);
    };
    if (value) return use(parseMaxTokens(value));
    const list = await this.during("loading models", () => this.session.client.listModels({ selectableOnly: true }));
    this.pick("Response length in tokens", tokenChoices(list, this.session.model, this.session.settings.maxTokens), use);
  }

  async pickSession(id?: string): Promise<void> {
    const open = (value: string) => value === this.session.id ? undefined : this.replace("opening session", value);
    if (id) return open(id);
    const { sessions = [] } = await this.during("loading sessions", () => this.session.client.listSessions({ limit: 50, lifecycleControlled: false, subagent: false }));
    if (!sessions.length) throw new CliError("This universe has no sessions yet.");
    this.pick("Session", sessionChoices(sessions, this.session.id), open);
  }

  newSession(): Promise<void> { return this.replace("starting session"); }
  refresh(): Promise<void> { return this.replace("reloading session", this.session.id, this.session.settings); }

  private async replace(label: string, id?: string, settings?: ChatSettings): Promise<void> {
    // Until the session is open, a message would still go to the old one. It stays in the editor instead.
    this.editor.disableSubmit = true;
    try {
      const session = await this.during(label, () => this.options.openSession(id, settings));
      if (this.left) session.stop();
      else this.show(session);
    } finally {
      this.editor.disableSubmit = false;
    }
  }

  async pickSkill(id?: string): Promise<void> {
    if (id) return this.session.useSkill(id);
    const { catalogs } = await this.during("loading skills", () => this.session.client.listSessionSkills(this.session.id));
    const choices = skillPickerChoices(catalogs);
    if (!choices.length) throw new CliError("This session has no skills. A profile or the session's configuration turns them on.");
    this.pick("Skill", choices, skill => this.session.useSkill(skill));
  }

  interrupt(): Promise<void> { return this.session.interrupt(); }
  steer(text: string): Promise<void> { return this.session.steer(text); }

  async respond(action: "accept" | "decline", id: string | undefined, text: string | undefined): Promise<void> {
    const interaction = this.session.interaction(id);
    if (action === "accept" && interaction.kind === "input" && text === undefined) return this.pickResponse(interaction);
    await this.session.respond(interaction, action, text === undefined ? {} : action === "accept" ? { answer: text } : { note: text });
  }

  private pickResponse(interaction: InteractionView): void {
    this.pick(interaction.kind === "approval" ? "Approve this?" : "Answer", responseChoices(interaction), response => {
      if (response.action !== "write") return this.session.respond(interaction, response.action, "answer" in response && response.answer !== undefined ? { answer: response.answer } : {});
      this.answering = interaction;
    });
  }

  toggle(option: "stats" | "details", value = !this[option]): void {
    this[option] = value;
    this.transcript.setOptions({ [option]: value });
    this.tell(`${option === "stats" ? "Run statistics" : "Tool details"} ${value ? "on" : "off"}.`);
  }

  showStatus(): void {
    const { session } = this;
    const { configStatus, environment } = session;
    const profile = describeProfile(session);
    const rows: (readonly [string, string])[] = [
      ...this.options.place, ["Session", [session.displayName, session.id].filter(Boolean).join(" · ")],
      ...(profile ? [["Profile", profile] as const] : []),
      ...(environment ? [["Environment", [environment.environmentId, environment.directory].filter(Boolean).join(" · ")] as const] : []),
      ...(configStatus?.refused ? [["Refused", configStatus.refused.message] as const] : []),
      ...(session.model ? [["Model", `${session.model.model} · ${session.model.providerId} (${session.model.apiKind})`] as const] : []),
      ["Effort", session.settings.effort ?? "default"], ["Token limit", String(session.settings.maxTokens ?? "default")],
    ];
    const width = Math.max(...rows.map(([label]) => label.length));
    this.tell(rows.map(([label, value]) => `${label.padEnd(width)}  ${value}`).join("\n"));
  }

  showHelp(): void {
    const commands = COMMANDS.map((command): Choice<SlashCommand | undefined> => ({ value: command, label: `/${command.name}${command.hint ? ` ${command.hint}` : ""}`, description: command.description }));
    const keys = [
      ["Enter", "Send. During a run, the message waits for its turn"], ["Shift+Enter, Alt+Enter", "New line"], ["Up, Down", "Earlier messages"],
      ["Ctrl+C", "Stop the run, clear the text, or leave"], ["Ctrl+D", "Leave"],
    ].map(([label, description]): Choice<SlashCommand | undefined> => ({ value: undefined, label: label!, description: description! }));
    this.pick("Commands and keys", [...commands, ...keys], command => {
      // What needs more is left for the person to complete.
      if (command?.hint?.startsWith("<")) this.editor.setText(`/${command.name} `);
      else return command?.run(this, "");
    });
  }

  exit(): void { this.left = true; this.finish(); }

  // Drawing

  private headerLines = (width: number): string[] => {
    if (!this.ready) return [];
    const { place } = this.options;
    const label = Math.max(0, ...place.map(([name]) => name.length));
    return [
      "", `${cyan("»")} ${bold("Lightspeed")}`,
      ...place.map(([name, value]) => truncateToWidth(`  ${dim(name.padEnd(label))}  ${oneLine(value)}`, width, "…")),
      truncateToWidth(dim("  /help for commands"), width, "…"),
      ...(this.session.truncated ? [truncateToWidth(dim("  Earlier messages are not shown."), width, "…")] : []), "",
    ];
  };

  /** What stands between the transcript and the editor. Its end matters most, so that is what a small window shows. */
  private aboveLines = (width: number): string[] => {
    const lines = [...this.pendingLines(width), ...this.noticeLines(width), ...this.requestLines(width)];
    const rest = this.input.render(width).length + this.activityLines(width).length + 1;
    const limit = Math.max(3, this.tui.terminal.rows - rest - TRANSCRIPT_ROWS);
    return lines.length > limit ? [dim(`  … ${plural(lines.length - limit + 1, "more line")}`), ...lines.slice(1 - limit)] : lines;
  };

  private pendingLines(width: number): string[] {
    const active = this.session.state.activeRun !== null;
    return this.session.pending.flatMap(({ text, steers, missed }) => {
      const lines = userLines(clean(text), width, dim, steers !== undefined && !missed);
      return [
        ...lines.slice(0, MESSAGE_LINES), ...(lines.length > MESSAGE_LINES ? [dim(`  … ${plural(lines.length - MESSAGE_LINES, "more line")}`)] : []),
        ...(missed ? [yellow("  not delivered: the run ended first")] : active && !steers ? [dim("  waits for the active run")] : []), "",
      ];
    });
  }

  private noticeLines(width: number): string[] {
    const { notice } = this;
    return notice ? [...clean(notice.text).split("\n").flatMap(line => hanging("  ", line, width, notice.error ? red : dim)), ""] : [];
  }

  private requestLines(width: number): string[] {
    const { interactions } = this.session;
    const interaction = this.answering ?? this.held() ?? interactions[0];
    if (!interaction) return [];
    const [title = "", ...rest] = clean(interactionText(interaction)).split("\n");
    const approval = interaction.kind === "approval";
    const others = interactions.length - 1;
    const keys = this.answering ? "Type the answer and press Enter · Esc to go back"
      : approval || answerableInChat(interaction) ? "Press Enter to respond" : "Several fields: answer through the API, or press Enter to dismiss it";
    return [
      ...hanging(yellow(approval ? "! " : "? "), approval ? `Approve ${title}?` : title, width, bold),
      ...rest.slice(0, 6).map(line => dim(truncateToWidth(`  ${line}`, width, "…"))),
      truncateToWidth(dim(`  ${keys}${others > 0 ? ` · ${plural(others, "more request")} after this` : ""}`), width, "…"), "",
    ];
  }

  /** Always two lines, so the editor stays where it is when a run starts or ends. */
  private activityLines = (width: number): string[] => {
    const line = this.activity();
    const { stream } = this;
    const problem = stream.kind === "retrying" ? `Connection lost, trying again: ${oneLine(stream.message)}`
      : stream.kind === "ended" ? `This session can no longer be followed: ${oneLine(stream.message)}. /refresh tries again.` : "";
    return [line ? truncateToWidth(line, width, "…") : "", ...(problem ? hanging("  ", problem, width, red) : []), ""];
  };

  private activity(): string {
    const frame = cyan(FRAMES[Math.floor(Date.now() / FRAME_MS) % FRAMES.length]!);
    if (this.working !== undefined) return `${frame} ${dim(this.working)}`;
    const { activeRun, queuedRuns, closed, compaction } = this.session.state;
    if (closed) return dim("This session is closed.");
    if (!activeRun) return this.session.busy ? `${frame} ${dim("sending")}` : "";
    const time = activeRun.startedAtMs === undefined ? "" : ` · ${elapsed(Date.now() - activeRun.startedAtMs)}`;
    if (this.held()) return yellow("• waiting for you");
    const queued = queuedRuns.length ? ` · ${queuedRuns.length} waiting` : "";
    return `${frame} ${activeRun.cancelling ? "stopping" : compaction?.phase === "pending" ? "compacting context" : this.writing() ? "writing" : activeRun.label}${dim(`${time}${queued} · Ctrl+C to stop`)}`;
  }

  private writing(): boolean {
    const last = this.session.entries.at(-1);
    return last !== undefined && isFollowDraft(last) && last.kind === "message";
  }

  private footerLines = (width: number): string[] => {
    const { session, options } = this;
    const parts = [options.footer, session.displayName ?? session.id, session.model?.model, session.settings.effort && `effort ${session.settings.effort}`];
    return [truncateToWidth(dim(` ${parts.filter(Boolean).map(part => oneLine(String(part))).join(" · ")}`), width, "…")];
  };
}
