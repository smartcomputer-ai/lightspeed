import { globSync, readFileSync } from "node:fs";
import { join } from "node:path";
import type { Command, Option } from "commander";

/** What is wrong with the `lightspeed` commands in a folder of Markdown pages, compared with the program itself. */
export function wrongCommands(program: Command, folder: string): string[] {
  return globSync("**/*.md", { cwd: folder }).sort().flatMap(file => {
    const text = readFileSync(join(folder, file), "utf8");
    return [...commandsIn(text)].flatMap(({ line, words, example }) => {
      const problem = check(program, words, example);
      return problem ? [`${file}: ${line}: ${problem}`] : [];
    });
  });
}

function* commandsIn(text: string): Generator<{ line: string; words: string[]; example: boolean }> {
  for (const [, code] of text.matchAll(/^ *```(?:bash|sh|console)\n([\s\S]*?)^ *```/gm)) {
    for (const line of code!.replace(/\\\n\s*/g, " ").split("\n")) {
      for (const match of line.matchAll(/(?:^|[|;&(]|\bthen\b|\bdo\b)\s*(?:[A-Z_]+=\S+\s+)*lightspeed(?=\s)([^#]*)/g)) {
        yield { line: line.trim(), words: wordsOf(match[1]!), example: true };
      }
    }
  }
  // In a sentence, a command may leave out what the reader fills in.
  for (const [line, rest] of text.replace(/^ *```[\s\S]*?^ *```/gm, "").matchAll(/`lightspeed\s([^`]*)`/g)) {
    yield { line: line.replace(/\s+/g, " "), words: wordsOf(rest!), example: false };
  }
}

/** The words of a shell command, up to what follows it on the same line. */
function wordsOf(text: string): string[] {
  const words: string[] = [];
  for (const [word] of text.matchAll(/(?:"(?:\\.|[^"])*"|'[^']*'|\$\([^)]*\)|[^\s"'|;&<>()])+|[|;&<>()]/g)) {
    if (/^[|;&<>()]$/.test(word)) break;
    words.push(word);
  }
  return words;
}

function check(program: Command, words: string[], example: boolean): string | undefined {
  let command = program;
  const chain = [program];
  const used = new Set<Option>();
  let operands = 0;
  for (let index = 0; index < words.length; index++) {
    const word = words[index]!;
    if (word === "--help" || word === "-h" || word === "…" || word === "...") continue;
    if (/^--?[a-z]/i.test(word)) {
      const [flag, value] = word.split(/=(.*)/s);
      const option = chain.flatMap(({ options }) => options).find(({ short, long }) => flag === short || flag === long);
      if (!option) return `${command.name()} has no option ${flag}`;
      used.add(option);
      if (option.required && value === undefined) {
        if (example && words[index + 1] === undefined) return `${flag} needs a value`;
        index++;
      }
      continue;
    }
    const next = operands ? undefined : command.commands.find(known => known.name() === word || known.aliases().includes(word));
    if (next) chain.push(command = next);
    else if (command.commands.length) return `${command.name()} has no command ${word}`;
    else operands++;
  }
  if (!example || words.includes("--help") || words.includes("--version")) return undefined;
  if (command.commands.length) return `${command.name()} needs a command`;
  const required = command.registeredArguments.filter(argument => argument.required).length;
  if (operands < required) return `${command.name()} needs ${required} arguments`;
  if (operands > command.registeredArguments.length && !command.registeredArguments.at(-1)?.variadic) return `${command.name()} takes ${command.registeredArguments.length} arguments`;
  const missing = command.options.find(option => option.mandatory && option.defaultValue === undefined && !used.has(option));
  return missing && `${command.name()} needs ${missing.flags}`;
}
