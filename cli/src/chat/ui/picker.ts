import { type Component, decodePrintableKey, fuzzyFilter, matchesKey, type SelectItem, SelectList, truncateToWidth } from "@earendil-works/pi-tui";
import type { Choice } from "../pickers.js";
import { bold, cyan, dim, green, selectTheme } from "./theme.js";

/** A list to choose from, which takes the place of the editor. Typing narrows it. */
export class Picker<T> implements Component {
  private query = "";
  private shown: Choice<T>[];
  private list: SelectList;

  constructor(
    private readonly title: string,
    private readonly choices: Choice<T>[],
    private readonly rows: number,
    private readonly done: (choice: Choice<T> | undefined) => void,
  ) {
    this.shown = choices;
    this.list = this.build(Math.max(0, choices.findIndex(choice => choice.current)));
  }

  private build(selected: number): SelectList {
    const items = this.shown.map(({ label, description, current, disabled }, index): SelectItem => ({
      value: String(index),
      label: label + (current ? " ✓" : ""),
      description: disabled ? `unavailable: ${disabled}` : description ?? "",
    }));
    const list = new SelectList(items, this.rows, selectTheme, { minPrimaryColumnWidth: 12, maxPrimaryColumnWidth: 48 });
    list.setSelectedIndex(selected);
    list.onSelect = item => this.done(this.shown[Number(item.value)]);
    list.onCancel = () => this.done(undefined);
    return list;
  }

  private filter(query: string): void {
    this.query = query;
    this.shown = query ? fuzzyFilter(this.choices, query, ({ label, description }) => `${label} ${description ?? ""}`) : this.choices;
    this.list = this.build(0);
  }

  handleInput(data: string): void {
    if (matchesKey(data, "ctrl+c")) return this.done(undefined);
    if (matchesKey(data, "backspace")) return this.filter(this.query.slice(0, -1));
    const typed = decodePrintableKey(data) ?? (/^[^\u0000-\u001f\u007f]+$/.test(data) ? data : undefined);
    if (typed !== undefined) this.filter(this.query + typed);
    else this.list.handleInput(data);
  }

  invalidate(): void { this.list.invalidate(); }

  render(width: number): string[] {
    const search = this.query ? cyan(this.query) : dim("type to filter");
    return [
      dim("─".repeat(width)),
      truncateToWidth(` ${bold(this.title)}  ${search}`, width, "…"),
      ...(this.shown.length ? this.list.render(width) : [dim("  Nothing matches")]),
      truncateToWidth(dim(` ${green("↑↓")} ${dim("choose · Enter select · Esc close")}`), width, "…"),
    ];
  }
}
