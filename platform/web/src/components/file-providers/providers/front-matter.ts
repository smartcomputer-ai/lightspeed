/// YAML front matter at the very start of a Markdown file, as skills and
/// prompt files carry it: a `---` line, the block, and a closing `---` (or
/// `...`) line. Left in the Markdown, the opening line renders as a rule and
/// the block as a heading.
export interface FrontMatter {
  /// The block's text, without its fences.
  raw: string;
  /// Its `key: value` lines in order, when every non-empty line is one;
  /// null for anything else (lists, nesting), which is shown as written.
  fields: Array<[string, string]> | null;
  /// The Markdown after the closing fence.
  body: string;
}

const FRONT_MATTER = /^---[ \t]*\r?\n([\s\S]*?)\r?\n(?:---|\.\.\.)[ \t]*(?:\r?\n|$)/;
const FIELD = /^([A-Za-z0-9_.-]+):[ \t]*(.*)$/;

/// The front matter of `text`, or null when it does not start with one.
export function splitFrontMatter(text: string): FrontMatter | null {
  const match = FRONT_MATTER.exec(text);
  if (!match) return null;
  const raw = match[1]!;
  const lines = raw.split(/\r?\n/).filter(line => line.trim() !== "");
  const fields = lines.map(line => FIELD.exec(line));
  return {
    raw,
    fields: fields.every(field => field !== null) ? fields.map(field => [field![1]!, unquote(field![2]!.trim())]) : null,
    body: text.slice(match[0].length),
  };
}

function unquote(value: string): string {
  return value.length >= 2 && (value[0] === '"' || value[0] === "'") && value.at(-1) === value[0] ? value.slice(1, -1) : value;
}
