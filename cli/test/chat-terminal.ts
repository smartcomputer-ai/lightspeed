import type { Terminal as TuiTerminal } from "@earendil-works/pi-tui";
import xterm from "@xterm/headless";

/** A terminal emulator behind the chat, so tests read what a person would see, scrollback included. */
export class TestTerminal implements TuiTerminal {
  readonly xterm: InstanceType<typeof xterm.Terminal>;
  written = "";
  readonly kittyProtocolActive = false;
  private input: (data: string) => void = () => {};
  private resized: () => void = () => {};

  constructor(columns = 80, rows = 24) {
    this.xterm = new xterm.Terminal({ cols: columns, rows, scrollback: 10_000, allowProposedApi: true });
    this.xterm.onData(data => this.input(data));
  }

  get columns(): number { return this.xterm.cols; }
  get rows(): number { return this.xterm.rows; }
  start(onInput: (data: string) => void, onResize: () => void): void { this.input = onInput; this.resized = onResize; }
  stop(): void { this.input = () => {}; }
  async drainInput(): Promise<void> {}
  write(data: string): void { this.written += data; this.xterm.write(data); }
  moveBy(lines: number): void { if (lines) this.write(`\x1b[${Math.abs(lines)}${lines > 0 ? "B" : "A"}`); }
  hideCursor(): void { this.write("\x1b[?25l"); }
  showCursor(): void { this.write("\x1b[?25h"); }
  clearLine(): void { this.write("\x1b[K"); }
  clearFromCursor(): void { this.write("\x1b[J"); }
  clearScreen(): void { this.write("\x1b[2J\x1b[H"); }
  setTitle(): void {}
  setProgress(): void {}
  setProgramStatus(): void {}

  type(text: string): void { for (const key of text) this.input(key); }
  /** One chunk of raw input, such as a paste or a reply from the terminal. */
  send(data: string): void { this.input(data); }
  /** Keys arrive as the terminal's own codes. */
  press(key: "enter" | "escape" | "up" | "down" | "ctrl+c" | "ctrl+d" | "tab"): void {
    this.input({ enter: "\r", escape: "\x1b", up: "\x1b[A", down: "\x1b[B", "ctrl+c": "\x03", "ctrl+d": "\x04", tab: "\t" }[key]);
  }

  resize(columns: number, rows: number): void { this.xterm.resize(columns, rows); this.resized(); }

  /** Everything in the terminal, from the start of the scrollback. */
  async text(): Promise<string> { return (await this.lines()).join("\n").trimEnd(); }
  /** Only what is visible now. */
  async screen(): Promise<string> { return (await this.lines()).slice(-this.rows).join("\n").trimEnd(); }

  private async lines(): Promise<string[]> {
    await new Promise<void>(resolve => this.xterm.write("", resolve));
    const { active } = this.xterm.buffer;
    return Array.from({ length: active.length }, (_, index) => active.getLine(index)!.translateToString(true));
  }

  get wipes(): number { return this.written.split("\x1b[3J").length - 1; }
}
