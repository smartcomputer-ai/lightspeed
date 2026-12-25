#!/usr/bin/env node
// Gives a copy of the SDK its version, which is a placeholder in the repository.
//   node scripts/release/stage-npm-package.mjs <directory> <version> <git-sha>
import fs from 'node:fs';
import path from 'node:path';

const [directory, version, gitSha] = process.argv.slice(2);
if (!directory || !version || !/^[0-9a-f]{40}$/.test(gitSha ?? '')) {
  throw new Error('usage: stage-npm-package.mjs <directory> <version> <git-sha>');
}
const file = (name) => path.join(directory, name);
const read = (name) => JSON.parse(fs.readFileSync(file(name), 'utf8'));
const write = (name, value) => fs.writeFileSync(file(name), `${JSON.stringify(value, null, 2)}\n`);

write('package.json', { ...read('package.json'), version, private: false, publishConfig: { access: 'public' } });
write('release.json', { version, gitSha });
const lock = read('package-lock.json');
if (!lock.packages?.['']) throw new Error(`${file('package-lock.json')} has no root package`);
lock.version = version;
lock.packages[''].version = version;
write('package-lock.json', lock);
