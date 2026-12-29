import assert from "node:assert/strict";
import test from "node:test";
import { benchServices, dynamicConfig } from "./stack.mjs";

const service = (name, extra) => ({
  image: name, command: null, container_name: `lightspeed-${name}`, restart: "unless-stopped",
  networks: { default: null }, ports: [{ target: 1, published: "2" }],
  volumes: [{ type: "volume", source: `${name}-data`, target: "/data", volume: {} }], ...extra,
});
const developer = {
  name: "lightspeed-dev",
  networks: { default: { name: "lightspeed-dev_default" } },
  volumes: { "postgres-data": { name: "lightspeed-dev_postgres-data" } },
  services: {
    postgres: service("postgres", { environment: { POSTGRES_USER: "user" } }),
    pgadmin: service("pgadmin"),
    minio: service("minio"),
    mc: { image: "mc", profiles: ["tools"] },
    temporal: service("temporal", { command: ["temporal", "server", "--dynamic-config-value", "a=1", "--db-filename", "/data/db", "--ip", "0.0.0.0", "--dynamic-config-value", "b=2"] }),
  },
};

test("the containers share nothing with those of a developer", () => {
  const compose = benchServices(developer);
  const written = JSON.stringify(compose);
  assert.doesNotMatch(written, /lightspeed-|container_name|restart|networks|pgadmin/);
  assert.deepEqual(compose.volumes["postgres-data"], {});
  assert.deepEqual(compose.services.postgres.ports, ["127.0.0.1::5432"]);
  assert.equal(compose.services.postgres.environment.POSTGRES_USER, "user");
});

test("the settings of Temporal are those of the developer, or the server's defaults", () => {
  assert.deepEqual(dynamicConfig(benchServices(developer).services.temporal.command), ["a=1", "b=2"]);
  const { command } = benchServices(developer, { temporalDefaults: true }).services.temporal;
  assert.deepEqual(command, ["temporal", "server", "--ip", "0.0.0.0"]);
});

test("Temporal keeps its database in memory, unless asked for the file", () => {
  assert.ok(!benchServices(developer).services.temporal.command.includes("--db-filename"));
  const onDisk = benchServices(developer, { temporalOnDisk: true });
  assert.deepEqual(onDisk.services.temporal.command, developer.services.temporal.command);
});
