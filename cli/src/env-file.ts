/** `NAME=value`, with quotes, escapes and a comment after whitespace. Anything else does not match, so a value is never cut short. */
const ASSIGNMENT = /^[ \t]*(?:export[ \t]+)?([A-Za-z_][\w.]*)[ \t]*=[ \t]*((?!#)(?:'[^']*'|"(?:\\[\\'"$ n]|[^"\\])*"|\\[\\'"$ n]|(?<![ \t])#|[^\s'"\\#])*)?(?=[ \t]*(?:#.*)?\r?$)/gm;
const SEGMENT = /'([^']*)'|"((?:\\[^]|[^"\\])*)"|((?:\\[^]|[^'"\\])+)/g;
const EXPANSION = /\\([^])|\$\{([^}]*)\}|\$([\p{L}\p{N}]*)/gu;

/** The values of a .env file. They mean what they mean to the runtime, which reads the same file. */
export function parseEnvFile(text: string, env: NodeJS.ProcessEnv = {}): Map<string, string> {
  const values = new Map<string, string>();
  const expand = (part: string) => part.replace(EXPANSION, (_match, escaped?: string, block?: string, name?: string) =>
    escaped === undefined ? env[block ?? name!] ?? values.get(block ?? name!) ?? "" : escaped === "n" ? "\n" : escaped);
  for (const [, name, value = ""] of text.matchAll(ASSIGNMENT)) {
    if (values.has(name!)) continue;
    values.set(name!, value.replace(SEGMENT, (_match, literal?: string, quoted?: string, plain?: string) => literal ?? expand(quoted ?? plain!)));
  }
  return values;
}
