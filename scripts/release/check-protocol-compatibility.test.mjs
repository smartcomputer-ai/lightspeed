import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { test } from 'node:test';
import { checkPlane, compareContracts, protocolNumbers } from './check-protocol-compatibility.mjs';

const contract = (plane) => JSON.parse(readFileSync(new URL(`../../environments/environment-protocol/contract/${plane}.openrpc.json`, import.meta.url), 'utf8'));
const planes = { data: contract('data'), controller: contract('controller'), registration: contract('registration') };
/** The committed contract of a plane, changed. `types` are its definitions. */
const changed = (plane, change) => {
  const document = structuredClone(planes[plane]);
  change(document, document.components.schemas);
  return document;
};
const compare = (plane, change) => {
  const { breaking, added } = compareContracts(planes[plane], changed(plane, change));
  return { breaking, added };
};
const numbers = (version, revision) => (document) => {
  document['x-lightspeed-protocol-version'] = version;
  document['x-lightspeed-protocol-revision'] = revision;
};

test('a contract is compatible with itself, however it is commented and named', () => {
  for (const [plane, document] of Object.entries(planes)) {
    assert.deepEqual(checkPlane(plane, document, document).problems, []);
  }
  const renamed = compare('controller', (document, types) => {
    types.PowerState.description = 'Another comment.';
    types.OwnerOfTarget = types.TargetOwner;
    delete types.TargetOwner;
    types.TargetRef.properties.owner = { allOf: [{ $ref: '#/components/schemas/OwnerOfTarget' }], description: 'Now with a comment.' };
    for (const type of ['CreateTargetParams', 'TargetObservation']) types[type].properties.owner = { $ref: '#/components/schemas/OwnerOfTarget' };
    types.NetworkAccess = { type: 'string', enum: ['open', 'restricted'] };
  });
  assert.deepEqual(renamed, { breaking: [], added: [] });
});

test('additions are found', () => {
  const { breaking, added } = compare('data', (document, types) => {
    types.ReadProcessResponse.properties.region = { type: 'string' };
    types.CommandSpec.properties.nice = { type: 'integer', default: 0 };
    types.Capability.oneOf.push({ const: 'teleport', type: 'string' });
    types.ErrorData.oneOf.push({ properties: { kind: { const: 'misplaced', type: 'string' } }, required: ['kind'], type: 'object' });
    const [method] = document.methods.filter(({ name }) => name === 'env/getIdle');
    document.methods.push({ ...method, name: 'env/teleport', 'x-lightspeed-capability': 'teleport' });
  });
  assert.deepEqual(breaking, []);
  for (const expected of [/^process\/read response\.region: is new$/, /command\.nice: is new$/, /capability: value "teleport"$/, /kind "misplaced"$/, /^env\/teleport: the method is new$/]) {
    assert.ok(added.some((change) => expected.test(change)), `${expected} in ${added.join('\n')}`);
  }
});

test('changes that the released side would misread are breaking', () => {
  for (const [expected, change] of [
    [/^process\/read response\.state: is gone$/, (_, types) => { delete types.ReadProcessResponse.properties.state; }],
    [/host: is new and required$/, (_, types) => { types.StartProcessResponse.properties.host = { type: 'string' }; types.StartProcessResponse.required.push('host'); }],
    [/cwd: became required$/, (_, types) => { types.CommandSpec.required.push('cwd'); }],
    [/argv: was required and may now be missing$/, (_, types) => { types.CommandSpec.required = []; }],
    [/timeoutMs: type was "integer" and is now "string"$/, (_, types) => { types.CommandSpec.properties.timeoutMs.type = 'string'; }],
    [/state: value "lost" is new, and the released version does not say/, (_, types) => { types.ExecState.oneOf?.push({ const: 'lost', type: 'string' }) ?? types.ExecState.enum.push('lost'); }],
    [/value "expired" is gone$/, (_, types) => { types.NotFoundReason.oneOf = types.NotFoundReason.oneOf.filter((each) => each.const !== 'expired'); }],
    [/the variant with kind "copy" is new, and the released version does not say/, (_, types) => { types.ExpectedEntry.oneOf.push({ properties: { kind: { const: 'copy', type: 'string' } }, required: ['kind'], type: 'object' }); }],
    [/additionalProperties was false and is now nothing$/, (_, types) => { delete types.CommandSpec.additionalProperties; }],
    [/^process\/terminate: the method is gone$/, (document) => { document.methods = document.methods.filter(({ name }) => name !== 'process/terminate'); }],
    [/^process\/terminate: x-lightspeed-capability was "process" and is now nothing$/, (document) => { delete document.methods.find(({ name }) => name === 'process/terminate')['x-lightspeed-capability']; }],
    [/^env\/rename: the method is new and needs no capability/, (document) => { document.methods.push({ ...document.methods.find(({ name }) => name === 'env/getIdle'), name: 'env/rename' }); }],
    [/^error kind busy: was/, (document) => { document['x-lightspeed-error-kinds'].find(({ kind }) => kind === 'busy').retryable = false; }],
  ]) {
    const { breaking } = compare('data', change);
    assert.ok(breaking.some((each) => expected.test(each)), `${expected} in ${breaking.join('\n')}`);
  }
});

test('the numbers have to say what has changed', () => {
  const released = changed('data', numbers(8, 1));
  const problems = (version, revision, change = () => {}) => checkPlane('data', released, changed('data', (document, types) => {
    change(document, types);
    numbers(version, revision)(document);
  })).problems.join('\n');
  const addition = (_, types) => { types.ReadProcessResponse.properties.region = { type: 'string' }; };
  const removal = (_, types) => { delete types.ReadProcessResponse.properties.state; };

  assert.equal(problems(8, 1), '');
  assert.equal(problems(8, 2, addition), '');
  assert.match(problems(8, 1, addition), /there are additions since 8\.1; raise ENVD_PROTOCOL_REVISION to 2/);
  assert.match(problems(8, 0), /went back from 8\.1 to 8\.0/);
  assert.match(problems(8, 2, removal), /undo them or raise ENVD_PROTOCOL_VERSION to 9:\n {2}.*state: is gone/);
  assert.equal(problems(9, 0, removal), '');
  assert.match(problems(7, 5), /the version went back/);
});

test('what daemons of every version read only gains members, also with a new version', () => {
  const problems = (change) => checkPlane('registration', planes.registration, changed('registration', (document, types) => {
    change(types);
    numbers(protocolNumbers(document).version + 1, 0)(document);
  })).problems;
  assert.deepEqual(problems((types) => { types.DiscoveryDocument.properties.notes = { type: 'string' }; delete types.OpenStreamParams.properties.token; }), []);
  assert.match(problems((types) => { delete types.DiscoveryDocument.properties.artifacts; })[0], /discoveryDocument\.artifacts: is gone/);
  assert.match(problems((types) => { delete types.ChallengeParams.properties.nonce; })[0], /registration\/challenge params\.nonce: is gone/);
});

test('a contract from before there were revisions states its version', () => {
  assert.deepEqual(protocolNumbers({ info: { version: '7' } }), { version: 7, revision: 0 });
});
