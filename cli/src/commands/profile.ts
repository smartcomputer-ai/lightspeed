import { writeFile } from "node:fs/promises";
import { resolve } from "node:path";
import { Command } from "commander";
import type { AgentProfile } from "@lightspeed-ai/sdk";
import type { ConnectionOptions } from "../connection.js";
import { CliError, escapeControls, printJson, printLine, printRecord, printTable, type Host } from "../output.js";
import { importProfiles, readImport, validateProfiles, type Report } from "./profile-import.js";
import { openUniverse, subcommand, wantsJson, wholeNumber } from "./shared.js";

export function profileCommand(globals: () => ConnectionOptions, host: Host = process): Command {
  const profile = new Command("profile").alias("profiles").description("Manage reusable agent profiles").option("--json", "Print JSON");
  const { stdout, stderr } = host;
  const open = async () => (await openUniverse(globals, host)).client;
  const table = (profiles: Pick<AgentProfile, "profileId" | "displayName" | "revision">[]) =>
    printTable(profiles, [["profileId", "ID"], ["displayName", "NAME"], ["revision", "REVISION"]], "No profiles found.", stdout);
  const report = ({ notes, warnings, errors }: Report) => {
    for (const [kind, messages] of [["note", notes], ["warning", warnings], ["error", errors]] as const) {
      for (const message of messages) printLine(escapeControls(`${kind}: ${message}`), stderr);
    }
  };

  subcommand(profile, "list", "List profiles")
    .action(async (_flags: unknown, command: Command) => {
      const { profiles = [] } = await (await open()).listProfiles();
      if (wantsJson(command)) printJson(profiles, stdout);
      else table(profiles);
    });

  subcommand(profile, "read", "Read a profile")
    .argument("<profile>", "profile ID", checkProfileId)
    .option("--revision <revision>", "An earlier revision; also works for a deleted profile", wholeNumber)
    .action(async (profileId: string, { revision }: { revision?: number }, command: Command) => {
      const { profile } = await (await open()).readProfile(profileId, { revision });
      if (wantsJson(command)) printJson(profile, stdout);
      else printRecord(profile, stdout);
    });

  subcommand(profile, "import", "Upload the local folders that a profile document names, then create or update its profiles")
    .argument("<file or JSON>", "document with one profile or a list of them; - reads it from standard input")
    .option("--no-check", "Do not check that the servers, environments and workspaces a profile names exist")
    .action(async (source: string, { check }: { check: boolean }, command: Command) => {
      const batch = await readImport(source, host);
      const profiles = await importProfiles(await open(), batch, check, report);
      if (wantsJson(command)) return printJson(batch.list ? profiles : profiles[0], stdout);
      printLine(`Imported ${profiles.length} profile(s).`, stdout);
      table(profiles);
    });

  subcommand(profile, "check", "Check a profile document without changing anything")
    .argument("<file or JSON>", "document with one profile or a list of them; - reads it from standard input")
    .action(async (source: string, _flags: unknown, command: Command) => {
      const batch = await readImport(source, host);
      const result = await validateProfiles(await open(), batch, false);
      const valid = !result.errors.length;
      if (wantsJson(command)) printJson({ valid, ...result }, stdout);
      else report(result);
      if (!valid) throw new CliError(`The check found ${result.errors.length} error(s).`);
      if (!wantsJson(command)) printLine("Profile validation passed.", stdout);
    });

  subcommand(profile, "export", "Print a profile as a JSON document that `profile import` takes")
    .argument("<profile>", "profile ID", checkProfileId)
    .option("-o, --output <file>", "Write the document to this file")
    .action(async (profileId: string, { output }: { output?: string }) => {
      const { profile: { revision: _revision, createdAtMs: _created, updatedAtMs: _updated, ...document } } = await (await open()).readProfile(profileId);
      if (output === undefined) return printJson(document, stdout);
      const file = resolve(host.cwd(), output);
      try { await writeFile(file, `${JSON.stringify(document, null, 2)}\n`); }
      catch (error) { throw new CliError(`Cannot write ${file}: ${error instanceof Error ? error.message : error}`); }
    });

  subcommand(profile, "delete", "Delete a profile")
    .argument("<profile>", "profile ID", checkProfileId)
    .action(async (profileId: string, _flags: unknown, command: Command) => {
      const { profile } = await (await open()).deleteProfile(profileId);
      if (wantsJson(command)) printJson(profile, stdout);
      else printLine(escapeControls(`Deleted profile ${profile.profileId}.`), stdout);
    });

  const revision = profile.command("revision").alias("revisions").description("Look at the earlier revisions of a profile");

  subcommand(revision, "list", "List the saved revisions of a profile, newest first; also works for a deleted one")
    .argument("<profile>", "profile ID", checkProfileId)
    .option("--before <revision>", "Only older ones than this", wholeNumber)
    .option("--limit <count>", "At most this many", wholeNumber)
    .action(async (profileId: string, { before, limit }: { before?: number; limit?: number }, command: Command) => {
      const page = await (await open()).listProfileRevisions(profileId, { before, limit });
      if (wantsJson(command)) return printJson(page, stdout);
      const rows = (page.revisions ?? []).map(({ savedAtMs, ...shown }) => ({ ...shown, time: new Date(savedAtMs).toISOString() }));
      printTable(rows, [["revision", "REVISION"], ["time", "TIME"], ["displayName", "NAME"], ["description", "DESCRIPTION"]], "No revisions found.", stdout);
      if (page.nextBefore !== undefined && page.nextBefore !== null) printLine(`Older ones: --before ${page.nextBefore}`, stdout);
    });

  return profile;
}

export function checkProfileId(value: string): string {
  if (value.length > 128 || !/^[A-Za-z0-9][A-Za-z0-9_.:-]*$/.test(value)) {
    throw new CliError(`Invalid profile ID "${value}". Use at most 128 letters, digits, _, -, . and :, starting with a letter or digit.`);
  }
  return value;
}
