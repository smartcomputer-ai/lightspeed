// Bundle a command line into one file that runs with Node.js alone.
//   node scripts/build.mjs [release metadata] [name of the version], from the package's directory
import { execFileSync } from "node:child_process";
import { chmod, readFile, stat } from "node:fs/promises";
import { resolve } from "node:path";
import { fileURLToPath } from "node:url";
import { build } from "esbuild";

const root = fileURLToPath(new URL("../../", import.meta.url));
const [metadataFile = resolve(root, "release/metadata.env"), versionName = "LIGHTSPEED_PACKAGES_VERSION"] = process.argv.slice(2);
const entry = "src/main.ts", outfile = resolve("dist/lightspeed.js");

/** A release build passes the commit; a local build reads it from the checkout. */
async function version() {
  const metadata = await readFile(resolve(metadataFile), "utf8");
  const product = new RegExp(`^${versionName}=(.+)$`, "m").exec(metadata)?.[1];
  if (!product) throw new Error(`${metadataFile} has no ${versionName}`);
  let commit = process.env.LIGHTSPEED_GIT_SHA;
  try { commit ??= execFileSync("git", ["rev-parse", "HEAD"], { cwd: root, encoding: "utf8", stdio: ["ignore", "pipe", "ignore"] }).trim(); }
  catch { /* not a checkout */ }
  return `${product} (git ${commit ?? "unknown"})`;
}

await build({
  entryPoints: [resolve(entry)],
  outfile, bundle: true, platform: "node", format: "esm", target: "node24", minify: true, legalComments: "eof", logLevel: "warning",
  define: { LIGHTSPEED_VERSION: JSON.stringify(await version()) },
  banner: { js: '#!/usr/bin/env node\nimport { createRequire } from "node:module"; const require = createRequire(import.meta.url);' },
});
await chmod(outfile, 0o755);
process.stdout.write(`${outfile} (${Math.round((await stat(outfile)).size / 1024)} KB)\n`);
