// An owner-reviewed export of cyberdeck_provider_capabilities, kept outside Git.
// Exact selections only. The broker still validates availability at launch.
import { readFileSync, realpathSync, lstatSync } from "node:fs";
import { join, isAbsolute } from "node:path";

const providers = ["codex","claude","antigravity","cursor"];
const id = value => typeof value === "string" && /^[a-zA-Z0-9][a-zA-Z0-9._-]{0,127}$/.test(value);
export const nameOK = value => typeof value === "string" && /^[a-z][a-z0-9-]{0,30}$/.test(value)
  && !["constructor","prototype","strigoi"].includes(value);
const isFable = model => /(^|[-_.])fable([_.-]|$)/i.test(model);
const listOfIds = values => Array.isArray(values) && values.every(id);

export function loadDirect(root, settings) {
  if (!settings) return null;
  const path = join(root,"providers.json");
  const file = lstatSync(path);
  if (!file.isFile() || file.uid !== process.getuid() || (file.mode & 0o077) || file.size > 1_000_000)
    throw new Error("Use a private provider catalog");
  const catalog = JSON.parse(readFileSync(path,"utf8"));
  if (!Array.isArray(catalog) || !catalog.length || catalog.length > providers.length ||
      new Set(catalog.map(p=>p.provider)).size !== catalog.length ||
      !catalog.every(p=>providers.includes(p.provider) && listOfIds(p.models) && listOfIds(p.efforts) &&
        ["provider-query","fallback-catalog"].includes(p.source) && listOfIds(p.approvalModes) &&
        Object.values(p.modelEfforts??{}).every(listOfIds))) throw new Error("Invalid capability snapshot");
  if (!/^[a-f0-9]{32}$/.test(settings.identity) || !Number.isSafeInteger(settings.armedAt) ||
      settings.armedAt < 1 || !settings.workspaces || !Object.keys(settings.workspaces).length)
    throw new Error("Expected local operator identity, activation time and workspace map");
  for (const [key,base] of Object.entries(settings.workspaces)) {
    if (!nameOK(key) || !isAbsolute(base) || realpathSync(base)!==base) throw new Error("Invalid workspace");
    const dir = lstatSync(base);
    if (!dir.isDirectory() || dir.uid!==process.getuid() || (dir.mode & 0o077))
      throw new Error("Use private workspace roots");
  }
  return {...settings,catalog};
}

function efforts(p,model) {
  if (p.provider === "cursor") return [];
  if (p.provider === "antigravity") return p.efforts.filter(e=>model.endsWith("-"+e));
  return p.modelEfforts?.[model] ?? p.efforts;
}

function enabled(p, model) {
  return !isFable(model) && (p.provider === "cursor" || efforts(p,model).length > 0);
}

const launchPolicy = (p,orc=false) => ({approvalMode:"prompt",
  sandbox:p.provider==="antigravity" || (orc && p.provider==="cursor")?"read-only":"workspace-write"});
const policies = p => ({...launchPolicy(p),orc:true,orcSandbox:launchPolicy(p,true).sandbox});

export function selection(settings,cmd) {
  const p = settings.catalog.find(x=>x.provider===cmd.provider);
  if (!p || !id(cmd.model) || !p.models.includes(cmd.model) || !enabled(p,cmd.model)) return null;
  if (p.provider === "cursor" ? Object.hasOwn(cmd,"effort") : !efforts(p,cmd.model).includes(cmd.effort))
    return null;
  // The catalog's Cursor auto setting concerns orchestrator-delegated jobs.
  // A top-level operator session uses the normal interactive approval mode.
  const policy=launchPolicy(p,cmd.action==="start-orc");
  if (p.provider!=="cursor" && !p.approvalModes.includes(policy.approvalMode)) return null;
  return {provider:p.provider,model:cmd.model,effort:cmd.effort,...policy};
}

export function describe(settings, cmd) {
  const workspaces=Object.keys(settings.workspaces);
  if (!cmd.provider) return {
    workspaces,providers:settings.catalog.map(p=>({provider:p.provider,models:p.models.filter(m=>enabled(p,m)).length,
      source:p.source,observedAt:p.observedAt,...policies(p)})),
  };
  const p=settings.catalog.find(p=>p.provider===cmd.provider);
  if (!p) return {error:"Provider unavailable"};
  const hits=p.models.filter(m=>enabled(p,m) && m.toLowerCase().includes((cmd.search??"").toLowerCase()));
  const offset=(cmd.page??0)*20;
  return {provider:p.provider,source:p.source,observedAt:p.observedAt,...policies(p),workspaces,total:hits.length,
    models:hits.slice(offset,offset+20).map(model=>({model,efforts:efforts(p,model)})),
    nextPage:offset+20<hits.length?offset/20+1:null};
}
