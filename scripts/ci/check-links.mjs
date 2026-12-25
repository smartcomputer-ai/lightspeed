// Checks that every relative link in this repository's Markdown leads to a file in it.
import { execFileSync } from 'node:child_process';
import { existsSync, readFileSync, statSync } from 'node:fs';
import { dirname, relative, resolve } from 'node:path';
import { fileURLToPath } from 'node:url';

const root = fileURLToPath(new URL('../../', import.meta.url));

/** The links of a page that lead nowhere, or out of the repository. */
export function brokenLinks(file, body, directory = root) {
  // Code is not prose: a bracket and a parenthesis there make no link.
  const prose = body.replace(/^(`{3,}|~{3,})[^]*?^\1/gm, '').replace(/`[^`\n]*`/g, '');
  const links = [...prose.matchAll(/\]\(<?([^)\s>]+)/g), ...prose.matchAll(/^\[[^\]]+\]:\s*<?([^\s>]+)/gm)].map(([, url]) => url);
  return links.filter((url) => {
    if (/^(?:[a-z][a-z\d+.-]*:|\/|#)/i.test(url)) return false;
    const target = resolve(directory, dirname(file), decodeURIComponent(url.replace(/[?#].*$/, '')));
    return relative(directory, target).startsWith('..') || !existsSync(target) || (url.includes('.md') && !statSync(target).isFile());
  });
}

if (import.meta.main) {
  const files = execFileSync('git', ['ls-files', '-z', '--', '*.md'], { cwd: root, encoding: 'utf8' }).split('\0').filter(Boolean);
  const problems = files.flatMap((file) => brokenLinks(file, readFileSync(resolve(root, file), 'utf8')).map((url) => `${file}: ${url}`));
  if (problems.length) {
    console.error(`${problems.join('\n')}\n\n${problems.length} links lead nowhere, or out of this repository.`);
    process.exitCode = 1;
  } else console.log(`${files.length} Markdown files checked; every link leads to a file.`);
}
