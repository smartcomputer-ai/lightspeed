// Draws what a terminal recording shows at its end as an SVG image.
// Usage: node cli/scripts/terminal-image.mjs <recording> <image.svg> [columns] [rows]
import { readFileSync, writeFileSync } from 'node:fs';
import xterm from '@xterm/headless';

const [recording, image, columns = '96', rows = '34'] = process.argv.slice(2);
if (!recording || !image) throw new Error('Usage: terminal-image.mjs <recording> <image.svg> [columns] [rows]');

const terminal = new xterm.Terminal({ cols: Number(columns), rows: Number(rows), scrollback: 10_000, allowProposedApi: true });
await new Promise((resolve) => terminal.write(readFileSync(recording), resolve));

const FOREGROUND = '#d6d9e0';
const BACKGROUND = '#14161c';
const PALETTE = ['#2a2e38', '#ef6b73', '#8fcf7f', '#e5c07b', '#6cb2f7', '#c792ea', '#5fd1c9', '#d6d9e0',
  '#7a8194', '#ff8b92', '#a9e39a', '#f2d293', '#8fc7ff', '#dbabf5', '#86e6df', '#ffffff'];
const hex = (value) => `#${value.toString(16).padStart(6, '0')}`;
function color(number) {
  if (number < 16) return PALETTE[number];
  if (number >= 232) return hex((8 + (number - 232) * 10) * 0x010101);
  const level = (value) => (value ? 55 + value * 40 : 0);
  const index = number - 16;
  return hex(level(Math.floor(index / 36)) * 0x10000 + level(Math.floor(index / 6) % 6) * 0x100 + level(index % 6));
}
const escape = (text) => text.replace(/&/g, '&amp;').replace(/</g, '&lt;').replace(/>/g, '&gt;');

const WIDTH = 8.4, HEIGHT = 19, PAD = 20, BAR = 34;
const { active } = terminal.buffer;
const lines = Array.from({ length: terminal.rows }, (_, index) => active.getLine(active.baseY + index));
while (lines.length && !lines.at(-1).translateToString(true)) lines.pop();
const parts = [];
for (const [row, line] of lines.entries()) {
  const y = BAR + PAD + row * HEIGHT;
  let run;
  const flush = () => {
    if (!run) return;
    const x = PAD + run.start * WIDTH, width = run.cells * WIDTH;
    if (run.background) parts.push(`<rect x="${x.toFixed(1)}" y="${(y - 14).toFixed(1)}" width="${width.toFixed(1)}" height="${HEIGHT}" fill="${run.background}"/>`);
    if (run.text.trim()) {
      parts.push(`<text x="${x.toFixed(1)}" y="${y}" textLength="${width.toFixed(1)}" fill="${run.foreground}"${run.bold ? ' font-weight="600"' : ''}${run.dim ? ' opacity="0.62"' : ''}${run.italic ? ' font-style="italic"' : ''} xml:space="preserve">${escape(run.text)}</text>`);
    }
    run = undefined;
  };
  for (let column = 0; column < terminal.cols; column++) {
    const cell = line.getCell(column);
    if (!cell || cell.getWidth() === 0) continue;
    const pick = (isDefault, isRgb, value, fallback) => (isDefault ? fallback : isRgb ? hex(value) : color(value));
    let foreground = pick(cell.isFgDefault(), cell.isFgRGB(), cell.getFgColor(), FOREGROUND);
    let background = pick(cell.isBgDefault(), cell.isBgRGB(), cell.getBgColor(), undefined);
    if (cell.isInverse()) [foreground, background] = [background ?? BACKGROUND, foreground];
    const style = { foreground, background, bold: !!cell.isBold(), dim: !!cell.isDim(), italic: !!cell.isItalic() };
    const same = run && Object.keys(style).every((key) => run[key] === style[key]);
    if (!same) { flush(); run = { ...style, start: column, cells: 0, text: '' }; }
    run.text += cell.getChars() || ' ';
    run.cells += cell.getWidth();
  }
  flush();
}
const width = Math.round(PAD * 2 + terminal.cols * WIDTH);
const height = BAR + PAD + lines.length * HEIGHT + 6;
writeFileSync(image, `<svg xmlns="http://www.w3.org/2000/svg" width="${width}" height="${height}" viewBox="0 0 ${width} ${height}" font-family="ui-monospace, SFMono-Regular, Menlo, Consolas, 'Liberation Mono', monospace" font-size="14">
<rect width="${width}" height="${height}" rx="10" fill="${BACKGROUND}"/>
<circle cx="22" cy="18" r="5.5" fill="#ef6b73"/><circle cx="41" cy="18" r="5.5" fill="#e5c07b"/><circle cx="60" cy="18" r="5.5" fill="#8fcf7f"/>
${parts.join('\n')}
</svg>
`);
