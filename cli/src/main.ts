import { buildProgram } from "./program.js";
import { loadEnvFile, run } from "./run.js";

declare const LIGHTSPEED_VERSION: string | undefined;

loadEnvFile();
await run(buildProgram(typeof LIGHTSPEED_VERSION === "string" ? LIGHTSPEED_VERSION : undefined));
