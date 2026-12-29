import { normalizeEndpoint } from "./endpoint.js";
import { LightspeedParameterError } from "./errors.js";
import { HTTP_OPERATIONS } from "./generated/http.js";
import type { OperationId, OperationParams } from "./generated/operations.js";

/** Only these verbs carry a JSON body; the runtime refuses a body on any other. */
const JSON_BODY_METHODS: ReadonlySet<string> = new Set(["POST", "PUT", "PATCH"]);

interface Binding {
  method: string;
  path: string;
  transfer: string;
  pathFields: readonly { field: string; parameter: string }[];
  parameters: readonly { name: string; in: string; "x-lightspeed-encoding"?: string }[];
}

/** A JSON request to a path below the API base. */
export interface ApiRequest {
  method: "GET" | "POST" | "PUT" | "PATCH" | "DELETE";
  /** Starts with `/` and is relative to `/api/v1`. Encode identifiers with `encodeURIComponent`. */
  path: string;
  /** Null and undefined values are left out. */
  query?: Readonly<Record<string, string | number | boolean | null | undefined>>;
  body?: unknown;
}

/** Resolve a caller's path without letting it leave the API base. */
export function apiUrl(endpoint: string | URL, { method, path, query, body }: ApiRequest): URL {
  if (!/^(?:\/[^\s\u0000-\u001f\u007f-\u009f/?#\\]+)+$/.test(path) || path.split("/").some(isDotSegment)) {
    throw new TypeError("Request path must start with / and contain only encoded, nonempty segments");
  }
  if (method === "GET" && body !== undefined) throw new TypeError("A GET request takes no body");
  const url = new URL(normalizeEndpoint(endpoint) + path);
  for (const [name, value] of Object.entries(query ?? {})) {
    if (value !== undefined && value !== null) url.searchParams.append(name, String(value));
  }
  return url;
}

function isDotSegment(segment: string): boolean {
  return /^(?:\.|%2e){1,2}$/i.test(segment);
}

/** Partition logical operation parameters according to the generated HTTP binding. */
export function prepareHttpRequest<M extends OperationId>(
  operation: M,
  params: OperationParams<M>,
  options: { endpoint: string | URL; universe?: string },
): { url: URL; method: string; body?: Record<string, unknown> } {
  const binding: Binding = HTTP_OPERATIONS[operation];
  const remaining = structuredClone(params) as Record<string, unknown>;
  let pathname = binding.path;
  for (const { field, parameter } of binding.pathFields) {
    const value = take(remaining, field);
    pathname = pathname.replace(`{${parameter}}`, segment(value, field));
  }
  if (pathname.includes("{universe}")) {
    pathname = pathname.replace("{universe}", segment(options.universe, "universe"));
  }
  const url = new URL(normalizeEndpoint(options.endpoint) + pathname.slice("/api/v1".length));
  for (const parameter of binding.parameters) {
    if (parameter.in !== "query") continue;
    const value = take(remaining, parameter.name);
    if (value === undefined || value === null) continue;
    switch (parameter["x-lightspeed-encoding"]) {
      case "repeated":
        if (!Array.isArray(value)) throw new LightspeedParameterError(`${parameter.name} must be an array`);
        for (const item of value) url.searchParams.append(parameter.name, typeof item === "object" ? JSON.stringify(item) : String(item));
        break;
      case "json": url.searchParams.set(parameter.name, JSON.stringify(value)); break;
      default: url.searchParams.set(parameter.name, String(value));
    }
  }
  const body = JSON_BODY_METHODS.has(binding.method) && binding.transfer !== "binaryUpload" ? remaining : undefined;
  if (!body && Object.keys(remaining).length) {
    throw new LightspeedParameterError(`Unexpected parameters for ${operation}: ${Object.keys(remaining).join(", ")}`);
  }
  return body === undefined ? { url, method: binding.method } : { url, method: binding.method, body };
}

function segment(value: unknown, name: string): string {
  if (typeof value === "number" && Number.isSafeInteger(value)) return String(value);
  if (typeof value !== "string" || !value || value === "." || value === "..") {
    throw new LightspeedParameterError(`${name} must be a nonempty path identifier`);
  }
  return encodeURIComponent(value);
}

function take(object: Record<string, unknown>, field: string): unknown {
  const parts = field.split(".");
  const last = parts.pop()!;
  let owner = object;
  for (const part of parts) {
    const nested = owner[part];
    if (!nested || typeof nested !== "object" || Array.isArray(nested)) return undefined;
    owner = nested as Record<string, unknown>;
  }
  const value = owner[last];
  delete owner[last];
  return value;
}
