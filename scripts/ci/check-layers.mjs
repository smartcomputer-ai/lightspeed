// Fails when a Rust package uses one of a higher layer, in tests as well. The layers
// are built and released on their own, so a lower one has to work without the others.
import { execFileSync } from 'node:child_process';
import { relative, sep } from 'node:path';
import { fileURLToPath } from 'node:url';

const LAYERS = ['api', 'release', 'environments', 'harness', 'runtime'];
const root = fileURLToPath(new URL('../../', import.meta.url));
const metadata = JSON.parse(execFileSync('cargo', ['metadata', '--locked', '--no-deps', '--format-version', '1'], {
  cwd: root, encoding: 'utf8', maxBuffer: 64 * 1024 * 1024,
}));
const layers = new Map(metadata.packages.map(({ name, manifest_path: path }) => {
  const layer = LAYERS.indexOf(relative(root, path).split(sep)[0]);
  if (layer < 0) throw new Error(`${path} belongs to no layer; add its folder to LAYERS`);
  return [name, layer];
}));
const wrong = metadata.packages.flatMap(({ name, dependencies }) => dependencies
  .filter((used) => layers.get(used.name) > layers.get(name))
  .map((used) => `${LAYERS[layers.get(name)]}/${name} uses ${LAYERS[layers.get(used.name)]}/${used.name}${used.kind === 'dev' ? ' in its tests' : ''}`));
if (wrong.length) {
  console.error(`A package may use only its own layer and lower ones (${LAYERS.join(' < ')}):\n${wrong.join('\n')}`);
  process.exitCode = 1;
} else console.log(`${layers.size} packages keep to their layers.`);
