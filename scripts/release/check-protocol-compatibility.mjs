// Checks that the numbers of the environment protocol say what has changed since a
// released version of the environments:
//
//   node scripts/release/check-protocol-compatibility.mjs [git-ref]
//
// It compares the committed contract, which is written from the types, with the one at
// the git ref, by default the newest tag of the environments. For each plane:
//
// - With another version, anything may have changed. The bootstrap surface may not: it
//   only gains members, because daemons of every version read it to upgrade themselves.
// - With the same version, there are only additions, and the revision is higher if there
//   are any.
//
// The conventions of the crate environment-protocol say what counts as an addition. Two
// things only a reader can see: whether something means the same as before, and whether
// a new member of a request is sent only to a side whose capabilities offer it.
import { execFileSync } from 'node:child_process';
import { readFileSync } from 'node:fs';
import { join } from 'node:path';
import { fileURLToPath } from 'node:url';

const root = fileURLToPath(new URL('../../', import.meta.url));
const CONTRACT = 'environments/environment-protocol/contract';
const PLANES = { data: 'ENVD', controller: 'CONTROLLER', registration: 'ENVD' };
const TAGS = 'environments-v*';

/** Says nothing about what is on the wire. */
const ANNOTATIONS = ['description', 'title', 'examples', '$comment'];
const READS_UNKNOWN = 'x-lightspeed-unknown-value';
/** What clients and servers act on, besides the types. */
const METHOD_FACTS = ['kind', 'direction', 'capability', 'activity', 'abortable'].map((fact) => `x-lightspeed-${fact}`);

const show = (value) => (value === undefined ? 'nothing' : JSON.stringify(value));
const same = (left, right) => JSON.stringify(sorted(left)) === JSON.stringify(sorted(right));
const sorted = (value) => (Array.isArray(value) ? value.map(sorted)
  : value && typeof value === 'object' ? Object.fromEntries(Object.entries(value).sort(([a], [b]) => (a < b ? -1 : 1)).map(([key, each]) => [key, sorted(each)]))
    : value);

/** Follows references and unwraps the combinations of one that comments and options cause. */
function resolve(schema, document) {
  for (;;) {
    if (schema.$ref) schema = schema.$ref.replace(/^#\//, '').split('/').reduce((at, part) => at?.[part], document);
    else {
      const wrapper = ['allOf', 'anyOf'].find((key) => schema[key]?.length === 1);
      if (!wrapper) return schema;
      const { [wrapper]: [only], ...rest } = schema;
      for (const key of ANNOTATIONS) delete rest[key];
      if (Object.keys(rest).length) return { ...resolve(only, document), ...rest };
      schema = only;
    }
    if (!schema) throw new Error('the contract refers to a definition that it does not have');
  }
}

/** The values of an enum, however it is written; with comments, each value is an alternative. */
function enumValues(schema) {
  if (schema.const !== undefined) return [schema.const];
  if (schema.enum) return schema.enum;
  const alternatives = schema.oneOf?.map(enumValues);
  return alternatives?.every(Boolean) ? alternatives.flat() : undefined;
}

/** The alternatives of a union by their tag, such as `kind "file"`. */
function alternatives(schema, document) {
  const list = schema.oneOf ?? schema.anyOf;
  return list && new Map(list.map((each, index) => {
    const resolved = resolve(each, document);
    const tag = Object.entries(resolved.properties ?? {}).find(([, property]) => property.const !== undefined);
    return [tag ? `${tag[0]} ${show(tag[1].const)}` : `alternative ${index + 1}`, resolved];
  }));
}

/** Compares two contracts of one plane and lists what is breaking and what was added. */
export function compareContracts(released, current) {
  const changes = { breaking: [], added: [] };
  const breaking = (at, message) => changes.breaking.push(`${at}: ${message}`);
  const added = (at, message) => changes.added.push(`${at}: ${message}`);
  let seen;

  const compareLists = (at, before, after, readsUnknown, noun) => {
    for (const each of before) if (!after.includes(each)) breaking(at, `${noun} ${each} is gone`);
    for (const each of after) {
      if (before.includes(each)) continue;
      if (readsUnknown) added(at, `${noun} ${each}`);
      else breaking(at, `${noun} ${each} is new, and the released version does not say how it reads an unknown one`);
    }
  };

  const compare = (at, before, after) => {
    const pair = `${before.$ref} ${after.$ref}`;
    if (before.$ref && after.$ref) {
      if (seen.has(pair)) return;
      seen.add(pair);
    }
    before = resolve(before, released);
    after = resolve(after, current);
    const handled = new Set([...ANNOTATIONS, READS_UNKNOWN]);

    const readsUnknown = before[READS_UNKNOWN];
    if (readsUnknown !== after[READS_UNKNOWN]) {
      if (readsUnknown === undefined) added(at, `an unknown value now reads as ${show(after[READS_UNKNOWN])}`);
      else breaking(at, `an unknown value read as ${show(readsUnknown)}, and now as ${show(after[READS_UNKNOWN])}`);
    }

    const values = [enumValues(before), enumValues(after)];
    const unions = [alternatives(before, released), alternatives(after, current)];
    if (values[0] && values[1]) {
      compareLists(at, values[0].map(show), values[1].map(show), readsUnknown, 'value');
      for (const key of ['const', 'enum', 'oneOf', 'type']) handled.add(key);
    } else if (unions[0] && unions[1]) {
      compareLists(at, [...unions[0].keys()], [...unions[1].keys()], readsUnknown, 'the variant with');
      for (const [tag, variant] of unions[0]) if (unions[1].has(tag)) compare(`${at} (${tag})`, variant, unions[1].get(tag));
      for (const key of ['oneOf', 'anyOf']) handled.add(key);
    }

    const [members, laterMembers] = [before.properties ?? {}, after.properties ?? {}];
    const [required, laterRequired] = [before.required ?? [], after.required ?? []];
    for (const name of Object.keys(members)) {
      const member = `${at}.${name}`;
      if (!laterMembers[name]) breaking(member, 'is gone');
      else {
        if (required.includes(name) !== laterRequired.includes(name)) breaking(member, required.includes(name) ? 'was required and may now be missing' : 'became required');
        compare(member, members[name], laterMembers[name]);
      }
    }
    for (const name of Object.keys(laterMembers)) {
      if (members[name]) continue;
      if (laterRequired.includes(name)) breaking(`${at}.${name}`, 'is new and required');
      else added(`${at}.${name}`, 'is new');
    }
    for (const key of ['properties', 'required']) handled.add(key);

    for (const key of ['items', 'additionalProperties']) {
      const [each, later] = [before[key], after[key]];
      if (each && later && typeof each === 'object' && typeof later === 'object') {
        compare(key === 'items' ? `${at}[]` : `${at}.*`, each, later);
        handled.add(key);
      }
    }
    for (const key of new Set([...Object.keys(before), ...Object.keys(after)])) {
      if (!handled.has(key) && !same(before[key], after[key])) breaking(at, `${key} was ${show(before[key])} and is now ${show(after[key])}`);
    }
  };
  const compareFrom = (at, before, after) => {
    seen = new Set();
    if (!before && after) added(at, 'is new');
    else if (before && !after) breaking(at, 'is gone');
    else if (before) compare(at, before, after);
  };

  const byName = (document) => new Map(document.methods.map((method) => [method.name, method]));
  const params = (method) => ({ $ref: `#/components/schemas/${method['x-lightspeed-params-type']}` });
  const [methods, laterMethods] = [byName(released), byName(current)];
  for (const [name, method] of methods) {
    const later = laterMethods.get(name);
    if (!later) {
      breaking(name, 'the method is gone');
      continue;
    }
    for (const fact of METHOD_FACTS) if (!same(method[fact], later[fact])) breaking(name, `${fact} was ${show(method[fact])} and is now ${show(later[fact])}`);
    compareFrom(`${name} params`, params(method), params(later));
    compareFrom(`${name} response`, method.result?.schema, later.result?.schema);
  }
  for (const [name, method] of laterMethods) {
    if (methods.has(name)) continue;
    if (method['x-lightspeed-kind'] === 'request' && !method['x-lightspeed-capability']) breaking(name, 'the method is new and needs no capability, so nobody can tell who serves it');
    else added(name, 'the method is new');
  }

  compareFrom('error', released['x-lightspeed-error'], current['x-lightspeed-error']);
  const kinds = (document) => new Map(document['x-lightspeed-error-kinds'].map(({ kind, ...facts }) => [kind, facts]));
  for (const [kind, facts] of kinds(released)) {
    const later = kinds(current).get(kind);
    if (later && !same(facts, later)) breaking(`error kind ${kind}`, `was ${show(facts)} and is now ${show(later)}`);
  }
  const route = 'x-lightspeed-data-route';
  compareFrom('data route refusal', released[route]?.refusal, current[route]?.refusal);
  for (const bound of ['maxHoldMs', 'retryAfterMaxSecs']) {
    const [before, after] = [released[route]?.[bound], current[route]?.[bound]];
    if (before !== after) breaking(`data route ${bound}`, `was ${show(before)} and is now ${show(after)}`);
  }
  compareFrom('idle policy', released['x-lightspeed-idle-policy'], current['x-lightspeed-idle-policy']);

  // What daemons of every version read comes last and is also kept apart.
  const everything = changes.breaking.length;
  const bootstrap = 'x-lightspeed-bootstrap';
  for (const document of ['discoveryDocument', 'buildFacts']) compareFrom(document, released[bootstrap]?.[document], current[bootstrap]?.[document]);
  changes.bootstrap = [...changes.breaking.slice(everything), ...changes.breaking.slice(0, everything).filter((change) => change.startsWith('registration/challenge'))];
  return changes;
}

/** The version and revision that a contract states. Before there were revisions, it only named the version. */
export function protocolNumbers(document) {
  return {
    version: document['x-lightspeed-protocol-version'] ?? Number(document.info.version),
    revision: document['x-lightspeed-protocol-revision'] ?? 0,
  };
}

/** What is wrong with the numbers of one plane. */
export function checkPlane(plane, released, current) {
  const changes = compareContracts(released, current);
  const [before, after] = [protocolNumbers(released), protocolNumbers(current)];
  const [from, to] = [before, after].map(({ version, revision }) => `${version}.${revision}`);
  const constant = `${PLANES[plane]}_PROTOCOL`;
  const problems = [];
  if (after.version < before.version) problems.push(`the version went back from ${from} to ${to}`);
  else if (after.version > before.version) {
    for (const change of changes.bootstrap) problems.push(`daemons of every version read this, so it may only gain members: ${change}`);
  } else {
    if (changes.breaking.length) problems.push(`these changes are breaking; undo them or raise ${constant}_VERSION to ${after.version + 1}:`, ...changes.breaking.map((change) => `  ${change}`));
    if (after.revision < before.revision) problems.push(`the revision went back from ${from} to ${to}`);
    else if (changes.added.length && after.revision === before.revision) problems.push(`there are additions since ${from}; raise ${constant}_REVISION to ${after.revision + 1}`);
  }
  return { plane, from, to, added: changes.added, problems };
}

const git = (...args) => execFileSync('git', args, { cwd: root, encoding: 'utf8', maxBuffer: 64 * 1024 * 1024, stdio: ['ignore', 'pipe', 'pipe'] });

function main([ref = git('tag', '--list', TAGS, '--sort=-version:refname').split('\n')[0]]) {
  if (!ref) throw new Error(`there is no tag ${TAGS} here; fetch the tags, or name the commit of a released version`);
  let failed = false;
  for (const plane of Object.keys(PLANES)) {
    const file = `${CONTRACT}/${plane}.openrpc.json`;
    let released;
    try {
      released = JSON.parse(git('show', `${ref}:./${file}`));
    } catch {
      throw new Error(`${ref} has no ${file}; fetch it, or name the commit of a released version`);
    }
    const { from, to, added, problems } = checkPlane(plane, released, JSON.parse(readFileSync(join(root, file), 'utf8')));
    console.log(`${plane}: ${from} at ${ref}, ${to} here${problems.length ? '' : ', compatible with these numbers'}`);
    if (from.split('.')[0] === to.split('.')[0]) for (const change of added) console.log(`  added: ${change}`);
    for (const problem of problems) console.error(`  ${problem}`);
    failed ||= problems.length > 0;
  }
  if (failed) process.exitCode = 1;
}

if (import.meta.main) {
  try {
    main(process.argv.slice(2));
  } catch (error) {
    console.error(error.message);
    process.exitCode = 1;
  }
}
