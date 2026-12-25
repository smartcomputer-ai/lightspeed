import assert from 'node:assert/strict';
import { mkdirSync, mkdtempSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { test } from 'node:test';
import { brokenLinks } from './check-links.mjs';

test('links must lead to a file of the repository', (t) => {
  const root = mkdtempSync(join(tmpdir(), 'lightspeed-links-'));
  t.after(() => rmSync(root, { recursive: true, force: true }));
  mkdirSync(join(root, 'docs'));
  writeFileSync(join(root, 'docs/guide.md'), '');
  const check = (body) => brokenLinks('docs/index.md', body, root);
  assert.deepEqual(check('[a](guide.md#part) [b](../docs/) [c](https://example.com/x) [d](#here) [e](/app/)'), []);
  assert.deepEqual(check('[a](gone.md) and [b](../../elsewhere/page.md)\n\n[c]: other.md\n'), ['gone.md', '../../elsewhere/page.md', 'other.md']);
  assert.deepEqual(check('`[a](gone.md)`\n\n```md\n[b](gone.md)\n```\n'), []);
});
