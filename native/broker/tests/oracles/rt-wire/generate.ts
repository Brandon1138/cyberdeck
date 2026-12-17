import { writeFileSync } from "node:fs";
import { prepareOrchestratorLaunch } from "../../../../../src/orchestration/orchestrator-launch-policy.js";
import { orchestratorCatalog } from "../../../../../src/orchestration/orchestrator-catalog.js";

const selection = {provider: "codex" as const, model: "gpt-5.6-sol", cwd: "/tmp", effort: "high" as const};
const launches = [];
for (const policy of [undefined, "automatic", "permissioned"] as const) {
  const {request} = await prepareOrchestratorLaunch(selection, {kind: "fleet"},
    policy ? {list: async () => ({codex: policy})} : undefined, undefined, "Strigoi");
  const {providerInstructions, ...fields} = request;
  if (!policy) writeFileSync(new URL("../../../src/methods/strigoi/runtime/fleet.txt", import.meta.url), providerInstructions!);
  launches.push({policy, fields});
}
const { models, efforts } = orchestratorCatalog().find(entry => entry.provider === "codex")!;
writeFileSync(new URL("resident.json", import.meta.url), JSON.stringify({selection, models, efforts, launches}, null, 2)+"\n");
