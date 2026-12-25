import assert from 'node:assert/strict';
import { execFile } from 'node:child_process';
import { randomUUID } from 'node:crypto';
import { once } from 'node:events';
import { mkdtemp, readFile, rm, writeFile } from 'node:fs/promises';
import { createServer } from 'node:http';
import { createRequire } from 'node:module';
import { join } from 'node:path';
import { fileURLToPath } from 'node:url';
import { promisify } from 'node:util';

const exec = promisify(execFile);
const root = fileURLToPath(new URL('../../', import.meta.url));
const reply = '- Search includes archived projects.\n- CSV exports preserve column order.';
const token = 'quickstart-test-token';
const universe = 'quickstart';
const sessions = `/api/v1/universes/${universe}/sessions`;

async function extractQuickstart(sdk, language) {
  const path = join(root, 'sdks', sdk, 'README.md');
  const readme = await readFile(path, 'utf8');
  const section = readme.split(/^## Run an agent$/m)[1]?.split(/^#{2,3} /m)[0];
  assert.ok(section, `Missing "Run an agent" section in ${path}`);
  const blocks = [...section.matchAll(/^```(\w+)\n([\s\S]*?)^```$/gm)]
    .filter((match) => match[1] === language);
  assert.equal(blocks.length, 1, `Expected one ${language} quickstart in ${path}`);
  return blocks[0][2];
}

// Each script must obtain its IDs and reply from the gateway using its real HTTP transport.
function quickstartGateway() {
  const sessionId = randomUUID();
  const runId = randomUUID();
  const runs = `${sessions}/${sessionId}/runs`;
  const cursor = { seq: 1 };
  const calls = new Set();
  let source;
  const server = createServer(async (req, res) => {
    try {
      assert.ok(req.headers.authorization === `Bearer ${token}`, 'Expected the fixture token');
      const path = new URL(req.url, 'http://localhost').pathname;
      const route = `${req.method} ${path}`;
      let result;
      switch (route) {
        case `POST ${sessions}`:
          result = { session: { id: sessionId, activity: 'idle', lifecycleStatus: 'open', configRevision: 0, contextRevision: 0 } };
          break;
        case `POST ${runs}`: {
          let body = '';
          for await (const chunk of req) body += chunk;
          source = JSON.parse(body).source;
          assert.equal(source.type, 'input');
          assert.ok(source.items.some(item => item.type === 'text' && item.text.trim()), 'Expected a task');
          result = { run: { id: runId, status: 'queued', acceptedAtMs: 1, source } };
          break;
        }
        case `GET ${sessions}/${sessionId}/events`:
          result = {
            complete: true, headCursor: cursor, nextCursor: cursor,
            events: [{ sessionId, cursor, observedAtMs: 2, joins: { runId }, kind: { type: 'runCompleted', runId } }],
          };
          break;
        case `GET ${runs}/${runId}`:
          result = { run: { id: runId, status: 'completed', source, outputText: reply } };
          break;
        default:
          throw new Error(`Unexpected quickstart request: ${route}`);
      }
      calls.add(route);
      res.writeHead(200, { 'content-type': 'application/json' }).end(JSON.stringify(result));
    } catch (error) {
      res.writeHead(400, { 'content-type': 'text/plain' }).end(error.message);
      console.error(error);
    }
  });
  return { server, sessionId, runId, runs, calls };
}

const directory = await mkdtemp(join(root, '.sdk-quickstarts-'));
const { server, sessionId, runId, runs, calls } = quickstartGateway();
try {
  server.listen(0, '127.0.0.1');
  await once(server, 'listening');
  const env = {
    ...process.env,
    LIGHTSPEED_API_URL: `http://127.0.0.1:${server.address().port}`,
    LIGHTSPEED_API_TOKEN: token,
    LIGHTSPEED_UNIVERSE: universe,
    NO_PROXY: '127.0.0.1',
    no_proxy: '127.0.0.1',
  };
  const pythonArgs = ['run', '--locked', '--project', join(root, 'sdks/python'), 'python'];
  const examples = [
    { sdk: 'python', language: 'python', file: 'release_notes.py', command: ['uv', ...pythonArgs] },
    { sdk: 'typescript', language: 'ts', file: 'release-notes.mts', command: [process.execPath] },
  ];
  for (const { sdk, language, file, command: [program, ...args] } of examples) {
    await writeFile(join(directory, file), await extractQuickstart(sdk, language));
    calls.clear();
    const { stdout } = await exec(program, [...args, file], { cwd: directory, env, timeout: 30_000 });
    assert.deepEqual(calls, new Set([
      `POST ${sessions}`, `POST ${runs}`, `GET ${sessions}/${sessionId}/events`, `GET ${runs}/${runId}`,
    ]), file);
    for (const expected of [sessionId, runId, reply]) {
      assert.ok(stdout.includes(expected), `${file} output is missing ${JSON.stringify(expected)}:\n${stdout}`);
    }
    console.log(`${sdk} README quickstart passed`);
  }
  await exec('uv', [...pythonArgs, '-m', 'mypy', '--strict', 'release_notes.py'], { cwd: directory });
  await writeFile(join(directory, 'tsconfig.json'), JSON.stringify({
    extends: '../sdks/typescript/tsconfig.json',
    compilerOptions: { types: ['node'], noEmit: true },
    include: ['release-notes.mts'],
  }));
  await exec(process.execPath, [createRequire(import.meta.url).resolve('typescript/bin/tsc'), '-p', directory], { cwd: root });
  console.log('Both README quickstarts type-check');
} finally {
  server.close();
  server.closeAllConnections();
  await rm(directory, { recursive: true, force: true });
}
