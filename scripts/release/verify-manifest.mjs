#!/usr/bin/env node
import crypto from "node:crypto";
import fs from "node:fs";
import path from "node:path";
import { readMetadata, targets, archiveName, validateWindowsBuild } from './envd-artifacts.mjs';

const args = process.argv.slice(2);
const file = args.find((argument) => !argument.startsWith("--")) ?? "dist/release-manifest.json";
const published = args.includes("--published");
const partial = args.includes('--partial');
if (partial && published) throw new Error('partial builds cannot be published');
const value = JSON.parse(fs.readFileSync(file, "utf8"));
const fail = (message) => { throw new Error(`${file}: ${message}`); };
const sha256 = (filename) => crypto
  .createHash("sha256")
  .update(fs.readFileSync(filename))
  .digest("hex");
const metadata = readMetadata();
if (value.manifestVersion !== 1) fail("unsupported manifestVersion");
if (!/^[0-9a-f]{40}$/.test(value.gitSha)) fail("gitSha must be a full SHA");
if (value.version !== metadata.LIGHTSPEED_PRODUCT_VERSION) fail("unexpected product version");
if (value.target !== metadata.LIGHTSPEED_RELEASE_TARGET) fail("unexpected target");
if (value.envdTarget !== metadata.LIGHTSPEED_ENVD_TARGET) fail("unexpected envd target");
if (JSON.stringify(value.envdTargets) !== JSON.stringify(targets(metadata))) fail('unexpected required envd targets');
const requiredTargets = partial ? [value.envdTarget] : value.envdTargets;
const actualTargets = Object.keys(value.envdBinaries ?? {});
if (requiredTargets.some((t) => !actualTargets.includes(t)) || actualTargets.some((t) => !value.envdTargets.includes(t))) {
  fail('missing or unexpected envd artifacts');
}
if (JSON.stringify(value.binaries?.envd) !== JSON.stringify(value.envdBinaries[value.envdTarget])) fail('Linux envd alias mismatch');
for (const [target, artifact] of Object.entries(value.envdBinaries)) {
  if (artifact.file !== archiveName(value.version, target)) fail(`unexpected envd filename for ${target}`);
}
const windowsBuild = value.envdBuilds?.['x86_64-pc-windows-msvc'];
if (actualTargets.includes('x86_64-pc-windows-msvc')) {
  validateWindowsBuild(windowsBuild, metadata, value.gitSha, 'dist/archives');
  const recorded = JSON.parse(fs.readFileSync('dist/provenance/windows-envd.json', 'utf8'));
  if (JSON.stringify(recorded) !== JSON.stringify(windowsBuild)) fail('Windows provenance differs from manifest');
}
if (value.envdBuilds?.[value.envdTarget]?.buildImage !== value.buildImage ||
    value.envdBuilds?.[value.envdTarget]?.rustVersion !== value.rustVersion) fail('Linux provenance differs from manifest');
if (value.envdProtocolVersion !== Number(metadata.LIGHTSPEED_ENVD_PROTOCOL_VERSION)) {
  fail("unexpected envd protocol version");
}
if (value.controllerProtocolVersion !== Number(metadata.LIGHTSPEED_CONTROLLER_PROTOCOL_VERSION)) {
  fail("unexpected controller protocol version");
}
if (!/@sha256:[0-9a-f]{64}$/.test(value.buildImage)) fail("buildImage is not digest-pinned");
if (published && !value.buildImage.startsWith("ghcr.io/")) fail("published build image is not in GHCR");
if (!value.httpContractRevision || value.httpContractRevision !== metadata.LIGHTSPEED_HTTP_CONTRACT_REVISION) fail("unexpected HTTP contract revision");
if (value.schemaRevision !== Number(metadata.LIGHTSPEED_SCHEMA_REVISION)) fail("unexpected schema revision");
if (value.platformSchemaRevision !== Number(metadata.LIGHTSPEED_PLATFORM_SCHEMA_REVISION)) {
  fail("unexpected platform schema revision");
}
if (value.platformUpgradeFrom !== metadata.LIGHTSPEED_PLATFORM_UPGRADE_FROM) {
  fail("unexpected platform upgrade baseline");
}
if (!value.rustVersion.includes(metadata.LIGHTSPEED_RELEASE_RUST_VERSION)) fail("unexpected Rust version");
const packagedHttpRevision = JSON.parse(fs.readFileSync("dist/contracts/http.json", "utf8")).contractRevision;
if (packagedHttpRevision !== value.httpContractRevision) fail("packaged HTTP contract revision differs from manifest");
const contractHash = crypto.createHash("sha256");
for (const contract of ["api.schema.json", "http.json", "openapi.json", "api-reference.md"]) {
  contractHash.update(fs.readFileSync(path.join("dist/contracts", contract)));
}
if (value.contractRevision !== `sha256:${contractHash.digest("hex")}`) fail("contract checksum mismatch");
const expectedImages = [
  "runtime",
  "configuratorMcp",
  "providerKubernetes",
  "platform",
];
if (JSON.stringify(Object.keys(value.images ?? {}).sort()) !== JSON.stringify(expectedImages.sort())) {
  fail("images must contain the complete runtime artifact set");
}
for (const [name, image] of Object.entries(value.images)) {
  if (image !== null && !/@sha256:[0-9a-f]{64}$/.test(image)) fail(`image ${name} is not digest-pinned`);
  if (published && image === null) fail(`published image ${name} is missing`);
}
const provider = value.binaries?.providerKubernetes;
if (provider?.file !== `lightspeed-provider-kubernetes-${value.version}-${value.target}.tar.gz`) {
  fail("missing or unexpected Kubernetes provider archive");
}
if (!partial) {
  const chart = value.charts?.kubernetesOperator;
  const expected = `lightspeed-kubernetes-operator-${value.version}.tgz`;
  if (chart?.file !== expected || Object.keys(value.charts).length !== 1) {
    fail("missing or unexpected Kubernetes operator chart");
  }
  const packages = fs.readdirSync("dist/charts").filter((entry) => entry.endsWith(".tgz"));
  if (packages.length !== 1 || packages[0] !== expected) fail("expected exactly one versioned chart package");
  if (sha256(path.join("dist/charts", expected)) !== chart.sha256) fail("Kubernetes chart checksum mismatch");
  if (published) {
    const root = /^(ghcr\.io\/[a-z0-9._-]+\/[a-z0-9._-]+)\/build-env@/.exec(value.buildImage)?.[1];
    if (!root) fail("unexpected published build image repository");
    for (const [ref, repository] of [
      [value.images.providerKubernetes, `${root}/provider-kubernetes`],
      [provider.url, `oci://${root}/provider-kubernetes-bundle`],
      [chart.url, `oci://${root}/charts/lightspeed-kubernetes-operator`],
    ]) {
      if (typeof ref !== "string" || /^([^@]+)@sha256:[0-9a-f]{64}$/.exec(ref)?.[1] !== repository) {
        fail(`expected immutable reference to ${repository}`);
      }
    }
  }
}
for (const [name, artifact] of Object.entries({ ...value.binaries, ...value.envdBinaries })) {
  if (!/^[0-9a-f]{64}$/.test(artifact.sha256)) fail(`binary ${name} has an invalid checksum`);
  if (path.basename(artifact.file) !== artifact.file) fail(`binary ${name} has an unsafe filename`);
  const archive = `dist/archives/${artifact.file}`;
  if (!fs.existsSync(archive)) fail(`binary ${name} archive is missing`);
  if (sha256(archive) !== artifact.sha256) fail(`binary ${name} checksum mismatch`);
  if (published && !/^oci:\/\/.*@sha256:[0-9a-f]{64}$/.test(artifact.url ?? "")) {
    fail(`published binary ${name} has no immutable OCI URL`);
  }
}
const expectedArtifacts = ["demo", "docs"];
if (JSON.stringify(Object.keys(value.artifacts ?? {}).sort()) !== JSON.stringify(expectedArtifacts)) {
  fail("artifacts must contain the demo and documentation static sites");
}
for (const [name, artifact] of Object.entries(value.artifacts)) {
  if (!/^[0-9a-f]{64}$/.test(artifact.sha256)) fail(`artifact ${name} has an invalid checksum`);
  if (path.basename(artifact.file) !== artifact.file) fail(`artifact ${name} has an unsafe filename`);
  const archive = `dist/archives/${artifact.file}`;
  if (!fs.existsSync(archive)) fail(`artifact ${name} archive is missing`);
  if (sha256(archive) !== artifact.sha256) fail(`artifact ${name} checksum mismatch`);
  if (published && !/^oci:\/\/.*@sha256:[0-9a-f]{64}$/.test(artifact.url ?? "")) {
    fail(`published artifact ${name} has no immutable OCI URL`);
  }
}
if (value.artifacts.demo.basePath !== "/demo/") fail("demo artifact must be served under /demo/");
if (value.artifacts.docs.basePath !== "/docs/") fail("docs artifact must be served under /docs/");
if (!value.binaries.envd.file.endsWith(`-${value.envdTarget}.tar.gz`)) {
  fail("envd archive is not built for the static target");
}

// The discovery document must describe exactly the daemon archives in this
// bundle and agree with the manifest on identity and protocol.
const discoveryFile = path.join(path.dirname(file), "envd.json");
const dfail = (message) => { throw new Error(`${discoveryFile}: ${message}`); };
if (!fs.existsSync(discoveryFile)) dfail("missing");
const discovery = JSON.parse(fs.readFileSync(discoveryFile, "utf8"));
if (discovery.version !== value.version) dfail("version differs from the manifest");
if (discovery.gitSha !== value.gitSha) dfail("gitSha differs from the manifest");
if (!["release", "main"].includes(discovery.channel)) dfail("channel must be release or main");
if (discovery.protocolVersion !== value.envdProtocolVersion) {
  dfail("protocolVersion differs from the manifest");
}
if (!Number.isInteger(discovery.builtAtMs) || discovery.builtAtMs <= 0) dfail("invalid builtAtMs");
const discoveryTargets = Object.keys(discovery.artifacts ?? {});
if (JSON.stringify(discoveryTargets.sort()) !== JSON.stringify(actualTargets.sort())) dfail('envd target set differs from manifest');
for (const [target, artifact] of Object.entries(discovery.artifacts)) {
  if (!/^[a-z0-9_]+(-[a-z0-9_]+)+$/.test(target)) dfail(`invalid target ${target}`);
  if (path.basename(artifact.file) !== artifact.file) dfail(`artifact ${target} has an unsafe filename`);
  if (!artifact.file.endsWith(`-${target}.tar.gz`)) dfail(`artifact ${target} file does not name its target`);
  const archive = `dist/archives/${artifact.file}`;
  if (!fs.existsSync(archive)) dfail(`artifact ${target} archive is missing`);
  if (sha256(archive) !== artifact.sha256) dfail(`artifact ${target} checksum mismatch`);
  if (artifact.sha256 !== value.envdBinaries[target].sha256 || artifact.file !== value.envdBinaries[target].file) {
    dfail(`artifact ${target} differs from manifest`);
  }
  const plainDownload = typeof artifact.url === "string"
    && artifact.url.startsWith("https://")
    && artifact.url.endsWith(`/${artifact.file}`);
  if (artifact.url !== null && !plainDownload) dfail(`artifact ${target} url is not a plain https download`);
  if (published && discovery.channel === "release" && artifact.url === null) {
    dfail(`published release artifact ${target} has no public download`);
  }
}
if (discovery.artifacts[value.envdTarget].sha256 !== value.binaries.envd.sha256) {
  dfail("envd checksum differs from the manifest");
}
if (value.typescriptClient.name !== "@lightspeed-ai/sdk") fail("unexpected client package");
if (!/^[0-9a-f]{64}$/.test(value.typescriptClient.sha256)) fail("invalid client checksum");
if (value.typescriptClient.version !== value.version) fail("client version mismatch");
const clientFiles = fs.readdirSync("dist/npm").filter((entry) => entry.endsWith(".tgz"));
if (clientFiles.length !== 1) fail("expected exactly one client tarball");
if (sha256(path.join("dist/npm", clientFiles[0])) !== value.typescriptClient.sha256) {
  fail("client checksum mismatch");
}
