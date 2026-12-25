import { type EditorTheme, type MarkdownTheme, type RgbColor, type SelectListTheme, truncateToWidth } from "@earendil-works/pi-tui";
import type { Band } from "./entries.js";

type Style = (text: string) => string;

const plain = process.env.NO_COLOR !== undefined && process.env.NO_COLOR !== "";
const sgr = (open: string, close: string): Style => plain ? text => text : text => `\x1b[${open}m${text}\x1b[${close}m`;

// The terminal's own palette, so the chat follows the person's theme.
export const bold = sgr("1", "22");
export const italic = sgr("3", "23");
export const underline = sgr("4", "24");
export const strike = sgr("9", "29");
export const dim = sgr("90", "39");
export const red = sgr("31", "39");
export const green = sgr("32", "39");
export const yellow = sgr("33", "39");
export const blue = sgr("34", "39");
export const magenta = sgr("35", "39");
export const cyan = sgr("36", "39");

export const markdownTheme: MarkdownTheme = {
  heading: text => bold(cyan(text)),
  link: text => underline(blue(text)),
  linkUrl: dim,
  code: cyan,
  codeBlock: text => text,
  codeBlockBorder: dim,
  quote: italic,
  quoteBorder: dim,
  hr: dim,
  listBullet: dim,
  bold,
  italic,
  strikethrough: strike,
  underline,
  codeBlockIndent: "  ",
};

export const selectTheme: SelectListTheme = {
  selectedPrefix: cyan,
  selectedText: text => bold(cyan(text)),
  description: dim,
  scrollInfo: dim,
  noMatch: dim,
};

export const editorTheme: EditorTheme = { borderColor: dim, selectList: selectTheme };

/** A band slightly off the terminal's background, or none while the background is unknown. */
export function userBand(background: RgbColor | undefined): Band {
  if (plain || !background) return line => line;
  const { r, g, b } = background;
  const light = r * 0.299 + g * 0.587 + b * 0.114 > 128;
  const shift = (value: number) => Math.round(light ? value * 0.93 : value + (255 - value) * 0.12);
  const color = /^(truecolor|24bit)$/.test(process.env.COLORTERM ?? "")
    ? `48;2;${shift(r)};${shift(g)};${shift(b)}`
    // The 24 greys of the 256-color palette run from 8 to 238 in steps of 10.
    : `48;5;${232 + Math.max(0, Math.min(23, Math.round((shift((r + g + b) / 3) - 8) / 10)))}`;
  return (line, width) => `\x1b[${color}m${truncateToWidth(line, width, "", true)}\x1b[49m`;
}
