import { Ajv, type ErrorObject, type ValidateFunction } from "ajv";
import { MAX_TEMPLATE_BYTES, MAX_TEMPLATE_ENTRIES, templateContentSchema, type TemplateContent } from "@lightspeed-ai/platform-shared";
import { TEMPLATE_ENTRY_SCHEMA, TEMPLATE_SECTION_DEFINITIONS } from "./template-entry-schema.js";
import { canonicalJson, editAttachments, entryCount, ID_FIELD, managedEditMessage, workspaceContents } from "./template-plan.js";

/// A template's entries have the shapes of the universe document's, checked
/// against the same generated schema the CLI publishes, so an entry means
/// the same in both kinds. The runtime still checks each write; this refuses
/// a malformed template before it is stored.

/// Fields that would carry a secret into a template, which never holds one.
const SECRET_FIELDS = ["secret", "secretFrom", "token"] as const;

/// MCP server header names that carry a secret: the runtime accepts only a
/// credential reference under them (`CREDENTIAL_ONLY_HEADER_NAMES` in
/// crates/api). A literal value there is a secret in the template.
const CREDENTIAL_ONLY_HEADERS: ReadonlySet<string> = new Set(["api-key", "proxy-authorization", "x-api-key"]);
/// MCP server header names the transport, the auth policies or Lightspeed
/// set, which configured headers never override (`MCP_SERVER_HEADER_POLICY`
/// in crates/mcp).
const RESERVED_HEADERS: ReadonlySet<string> = new Set([
  "accept", "authorization", "connection", "content-length", "content-type", "expect", "host", "keep-alive", "last-event-id",
  "mcp-protocol-version", "mcp-session-id", "proxy-authenticate", "proxy-authorization", "proxy-connection", "te", "trailer",
  "transfer-encoding", "upgrade",
]);
const RESERVED_HEADER_PREFIX = "x-lightspeed-";

/// Problems with an MCP server entry's headers that the runtime would refuse
/// only when the template is applied, after it was stored and shown to every
/// member it reaches: a reserved name, or a literal value under a name that
/// takes only a credential.
function headerProblems(headers: unknown): string[] {
  if (!headers || typeof headers !== "object" || Array.isArray(headers)) return [];
  return Object.entries(headers as Record<string, unknown>).flatMap(([name, value]) => {
    const lower = name.toLowerCase();
    if (RESERVED_HEADERS.has(lower)) return [`the header \`${name}\` is reserved and cannot be configured.`];
    if (lower.startsWith(RESERVED_HEADER_PREFIX)) return [`headers starting \`${RESERVED_HEADER_PREFIX}\` are reserved; \`${name}\` cannot be configured.`];
    if (CREDENTIAL_ONLY_HEADERS.has(lower) && (value as { type?: unknown } | null)?.type !== "credential") {
      return [`the header \`${name}\` carries a secret and takes only a credential reference; a template never holds a secret. Name a credential in a shared vault, or one each universe sets.`];
    }
    return [];
  });
}

type Validators = Record<keyof typeof TEMPLATE_SECTION_DEFINITIONS, ValidateFunction>;
let validators: Validators | undefined;

function entryValidators() {
  if (validators) return validators;
  // Formats such as `int64` are annotations in these schemas, not checks.
  const ajv = new Ajv({ allErrors: true, strict: false, validateFormats: false });
  ajv.addSchema({ $id: "template-entries", ...TEMPLATE_ENTRY_SCHEMA });
  validators = Object.fromEntries(Object.entries(TEMPLATE_SECTION_DEFINITIONS)
    .map(([section, definition]) => [section, ajv.compile({ $ref: `template-entries#/definitions/${definition}` })])) as Validators;
  return validators;
}

function describe(errors: readonly ErrorObject[] | null | undefined): string {
  const error = errors?.find(candidate => candidate.keyword === "additionalProperties") ?? errors?.[0];
  if (!error) return "is not a valid entry";
  const at = error.instancePath ? `${error.instancePath.slice(1).replaceAll("/", ".")} ` : "";
  if (error.keyword === "additionalProperties") return `${at}has an unknown field \`${(error.params as { additionalProperty: string }).additionalProperty}\``.trimStart();
  return `${at}${error.message ?? "is invalid"}`;
}

/// Every problem with a template's content, or none. Each entry must match
/// its section's universe document entry; credentials and MCP server headers
/// hold no secret, and no header is reserved; an id appears once per
/// section; vaults and workspaces have the contract's shape; no profile
/// attaches a workspace the content declares managed with `edit`; and the
/// template stays within its limits.
export function templateContentProblems(content: TemplateContent): string[] {
  const problems: string[] = [];
  // The contract checks shared vaults and workspaces itself: normalised
  // paths that do not overlap, exactly one content form, the per-file and
  // file count limits. A caller that did not parse the content with it gets
  // the same refusals.
  const sections = templateContentSchema.safeParse(content);
  if (!sections.success) problems.push(...sections.error.issues.map(issue => `${issue.path.map(String).join(".").replace(/\.(\d+)(?=\.|$)/g, "[$1]")}: ${issue.message}`));
  const check = entryValidators();
  for (const section of ["credentials", "mcpServers", "profiles"] as const) {
    const kind = section === "credentials" ? "credential" : section === "mcpServers" ? "mcpServer" : "profile";
    const idField = ID_FIELD[kind];
    const seen = new Set<string>();
    (content[section] ?? []).forEach((entry, index) => {
      const id = typeof entry[idField] === "string" ? entry[idField] as string : undefined;
      const where = `${section}[${index}]${id ? ` (${id})` : ""}`;
      if (section === "credentials") {
        const secret = SECRET_FIELDS.find(field => Object.hasOwn(entry, field));
        if (secret) { problems.push(`${where}: \`${secret}\` is not allowed; a template never holds a secret. Leave it out and set the value in each universe, or name a credential in a shared vault.`); return; }
        // The expiry belongs to the secret: each universe sets it with the
        // value, and an apply keeps whatever the live credential has.
        if (entry.expiresAtMs !== undefined && entry.expiresAtMs !== null) { problems.push(`${where}: \`expiresAtMs\` is not allowed; the expiry belongs to the value each universe sets.`); return; }
      }
      if (section === "profiles" && (entry.instructions as { blobRef?: unknown } | null | undefined)?.blobRef !== undefined) {
        problems.push(`${where}: instructions must be text; a blob reference belongs to one universe.`); return;
      }
      if (!check[section](entry)) { problems.push(`${where}: ${describe(check[section].errors)}`); return; }
      if (section === "mcpServers") {
        const refused = headerProblems(entry.headers);
        if (refused.length) { problems.push(...refused.map(problem => `${where}: ${problem}`)); return; }
      }
      if (id !== undefined && seen.has(id)) problems.push(`${where}: the id ${id} is listed more than once.`);
      if (id !== undefined) seen.add(id);
    });
  }
  // A managed workspace is read-only: its files follow the content.
  const managed = new Set((content.workspaces ?? []).filter(workspace => workspaceContents(workspace) === "managed").map(workspace => workspace.workspaceId));
  (content.profiles ?? []).forEach((profile, index) => {
    const id = typeof profile.profileId === "string" ? ` (${profile.profileId})` : "";
    for (const workspaceId of new Set(editAttachments(profile.config))) if (managed.has(workspaceId)) problems.push(`profiles[${index}]${id}: ${managedEditMessage(workspaceId)}.`);
  });
  for (const [slot, model] of Object.entries(content.modelDefaults ?? {})) {
    if (model && !check.modelDefaults(model)) problems.push(`modelDefaults.${slot}: ${describe(check.modelDefaults.errors)}`);
  }
  if (!sections.success) return problems;
  // Each workspace counts; a vault does not.
  const entries = entryCount(content);
  if (entries > MAX_TEMPLATE_ENTRIES) problems.push(`The template has ${entries} entries; a template holds at most ${MAX_TEMPLATE_ENTRIES}.`);
  const bytes = Buffer.byteLength(canonicalJson(content));
  if (bytes > MAX_TEMPLATE_BYTES) problems.push(`The template is ${bytes} bytes; a template is at most ${MAX_TEMPLATE_BYTES} bytes.`);
  return problems;
}
