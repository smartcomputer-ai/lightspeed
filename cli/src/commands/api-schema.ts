import { isDeepStrictEqual } from "node:util";
import { CliError } from "../output.js";

/** The parts of JSON Schema that the API's schema and the documents of this CLI use. */
export interface Schema {
  $ref?: string;
  type?: string | string[];
  const?: unknown;
  enum?: unknown[];
  anyOf?: Schema[];
  oneOf?: Schema[];
  allOf?: Schema[];
  properties?: Record<string, Schema>;
  required?: string[];
  additionalProperties?: boolean | Schema;
  items?: Schema;
  minItems?: number;
  minimum?: number;
  maximum?: number;
  default?: unknown;
}

interface Problem { path: string[]; message: string }

export interface ApiSchema {
  /** Throws a CliError that names the place where a value does not have the shape. */
  check(value: unknown, schema: Schema, what: string): void;
  /** The value without what means the same when it is left out, so that two documents can be compared. */
  canonical(value: unknown, schema: Schema): unknown;
}

/** What the server leaves out of a document, unless the schema names another default. */
const EMPTY: Record<string, unknown> = { array: [], object: {}, boolean: false };

/** The schema of the API's types. It is large, so only commands that check a document load it. */
export async function loadApiSchema(): Promise<ApiSchema> {
  const { default: { definitions: exported } } = await import("@lightspeed-ai/sdk/schema/api.schema.json", { with: { type: "json" } }) as unknown as { default: { definitions: Record<string, Schema> } };
  // The server refuses unknown fields here, which the exported schema does not say.
  const definitions: Record<string, Schema> = { ...exported, AgentProfileInput: { ...exported.AgentProfileInput, additionalProperties: false } };
  const resolve = (schema: Schema): Schema => schema.$ref === undefined ? schema : resolve(definitions[schema.$ref.split("/").at(-1)!]!);

  /** Fields such as "type" that have only one possible value, and so tell the variants of a union apart. */
  const tagsOf = (variant: Schema) => Object.entries(resolve(variant).properties ?? {}).flatMap(([key, field]): [key: string, value: unknown][] => {
    const { const: only, enum: values = [only] } = resolve(field);
    return values.length === 1 && values[0] !== undefined ? [[key, values[0]]] : [];
  });

  function problems(value: unknown, reference: Schema, path: string[] = []): Problem[] {
    const schema = resolve(reference);
    const wrong = (message: string, key?: string | number) => [{ path: key === undefined ? path : [...path, String(key)], message }];
    for (const variants of [schema.anyOf, schema.oneOf]) {
      if (!variants) continue;
      const forms = variants.filter(variant => value === null || resolve(variant).type !== "null");
      const meant = forms.filter(form => !isRecord(value) || tagsOf(form).every(([key, tag]) => value[key] === tag));
      if (!meant.length) {
        const key = tagsOf(forms[0]!)[0]![0];
        return wrong(`must be ${forms.flatMap(form => tagsOf(form).filter(([name]) => name === key).map(([, tag]) => JSON.stringify(tag))).join(" or ")}`, key);
      }
      const found = meant.map(form => problems(value, form, path));
      if (found.some(list => !list.length)) continue;
      const deepest = Math.max(...found.map(([first]) => first!.path.length));
      return found.map(([first]) => first!).filter(problem => problem.path.length === deepest);
    }
    const all = (schema.allOf ?? []).flatMap(part => problems(value, part, path));
    if (all.length) return all;
    if (schema.const !== undefined && value !== schema.const) return wrong(`must be ${JSON.stringify(schema.const)}`);
    if (schema.enum && !schema.enum.includes(value)) return wrong(`must be one of ${schema.enum.map(item => JSON.stringify(item)).join(", ")}`);
    const types = schema.type === undefined ? [] : [schema.type].flat();
    if (types.length && !types.some(type => hasType(value, type))) return wrong(`must be ${types.map(type => TYPES[type] ?? type).join(" or ")}`);
    if (typeof value === "number") {
      if (schema.minimum !== undefined && value < schema.minimum) return wrong(`must be at least ${schema.minimum}`);
      if (schema.maximum !== undefined && value > schema.maximum) return wrong(`must be at most ${schema.maximum}`);
    }
    if (Array.isArray(value)) {
      if (value.length < (schema.minItems ?? 0)) return wrong(`needs at least ${schema.minItems} item(s)`);
      return schema.items ? value.flatMap((item, index) => problems(item, schema.items!, [...path, String(index)])) : [];
    }
    if (!isRecord(value)) return [];
    const { properties = {}, required = [], additionalProperties = true } = schema;
    return [
      ...required.filter(key => value[key] === undefined).flatMap(key => wrong("is missing", key)),
      ...Object.entries(value).flatMap(([key, field]) => {
        if (Object.hasOwn(properties, key)) return problems(field, properties[key]!, [...path, key]);
        if (additionalProperties === false) return wrong("is not a known field", key);
        return additionalProperties === true ? [] : problems(field, additionalProperties, [...path, key]);
      }),
    ];
  }

  function canonical(value: unknown, reference: Schema): unknown {
    const schema = resolve(reference);
    const variant = [...schema.anyOf ?? [], ...schema.oneOf ?? [], ...schema.allOf ?? []].find(candidate => !problems(value, candidate).length);
    if (variant) return canonical(value, variant);
    if (Array.isArray(value)) return schema.items ? value.map(item => canonical(item, schema.items!)) : value;
    if (!isRecord(value)) return value;
    const { properties = {}, required = [], additionalProperties } = schema;
    return Object.fromEntries(Object.entries(value).flatMap(([key, field]) => {
      const property = Object.hasOwn(properties, key) ? properties[key]! : typeof additionalProperties === "object" ? additionalProperties : undefined;
      // The server ignores an unknown field where it does not refuse it.
      if (!property) return [];
      const { default: given, allOf: [only, ...others] = [] } = resolve(property);
      // A reference with a description of its own is written as the only part of allOf.
      const { type, default: fallback = given ?? EMPTY[String(type)] } = resolve(only && !others.length ? only : property);
      const reduced = canonical(field, property);
      const omitted = Object.hasOwn(properties, key) && !required.includes(key) && (field === null || isDeepStrictEqual(reduced, fallback));
      return omitted ? [] : [[key, reduced]];
    }));
  }

  return {
    check(value, schema, what) {
      const [first, ...others] = problems(value, schema);
      if (!first) return;
      const messages = new Set([first, ...others.filter(({ path }) => isDeepStrictEqual(path, first.path))].map(({ message }) => message));
      throw new CliError(`${what} is not valid: ${[first.path.join("."), [...messages].join(" or ")].filter(Boolean).join(" ")}.`);
    },
    canonical,
  };
}

const TYPES: Record<string, string> = { string: "text", integer: "a whole number", number: "a number", boolean: "true or false", array: "a list", object: "an object" };

function hasType(value: unknown, type: string): boolean {
  switch (type) {
    case "null": return value === null;
    case "array": return Array.isArray(value);
    case "object": return isRecord(value);
    case "integer": return Number.isInteger(value);
    default: return typeof value === type;
  }
}

function isRecord(value: unknown): value is Record<string, unknown> {
  return value !== null && typeof value === "object" && !Array.isArray(value);
}
