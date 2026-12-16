import { writeFileSync } from "node:fs";
import { WORKER_PROVIDER_CAPABILITIES } from "../../../../../src/orchestration/worker-capabilities.js";
import { CANONICAL_PROVIDER_IDS } from "../../../../../src/domain/provider-registration.js";
import { orchestratorPrompt } from "../../../../../src/orchestration/orchestrator-prompt.js";
import { scoutDispatchPrompt } from "../../../../../src/orchestration/worker-profiles.js";
import { ORCHESTRATOR_CATALOG } from "../../../../../src/orchestration/orchestrator-catalog.js";

// Snapshot provider-owned constants and native guidance independently of runtime discovery.
const data = {
  workers: CANONICAL_PROVIDER_IDS.map(p => WORKER_PROVIDER_CAPABILITIES.find(c => c.provider === p)),
  orchestrators: ORCHESTRATOR_CATALOG,
  prompt: [[], ["orchestrator.create"] as const].map(caps =>
    orchestratorPrompt({kind:"workspace", cwd:"_CWD_"},caps)),
  scout: scoutDispatchPrompt({objective:"_", scope:["_"], questions:["_"], stopCondition:"_",budget:{maxWallClockMs:1}}).split("1ms\n")[1],
};
writeFileSync(new URL("../../../src/methods/agents/contracts.json", import.meta.url), JSON.stringify(data,null,2)+"\n");
