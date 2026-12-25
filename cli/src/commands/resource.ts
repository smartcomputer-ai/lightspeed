import { InvalidArgumentError, type Command } from "commander";
import { keyValue } from "./shared.js";

/** An ID given as an argument. An unset shell variable is a common way to give none. */
export function id(value: string): string {
  if (!value.trim() || value === "." || value === "..") throw new InvalidArgumentError("Not an ID.");
  return value;
}

/** The runtime refuses empty metadata values on sessions and environments. */
function metadataPair(pair: string, previous?: Record<string, string>): Record<string, string> {
  if (pair.indexOf("=") === pair.length - 1) throw new InvalidArgumentError("Use key=value.");
  return keyValue(pair, previous);
}

export function metadataOption(command: Command, description: string): Command {
  return command.option("--metadata <key=value>", `${description} (repeatable)`, metadataPair);
}
