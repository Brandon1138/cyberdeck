// An owner-reviewed export of cyberdeck_provider_capabilities, kept outside Git.
// Exact selections only. The broker still validates availability at launch.
import { readFileSync, realpathSync, lstatSync } from "node:fs";
import { join, isAbsolute } from "node:path";
import { launchProtocol, maintenanceProtocol, pairedKey } from "./pilot-dot.mjs";

const providers = ["codex","claude","antigravity","cursor","grok"];
const id = value => typeof value === "string" && /^[a-zA-Z0-9][a-zA-Z0-9._:-]{0,127}$/.test(value);
export const nameOK = value => typeof value === "string" && /^[a-z][a-z0-9-]{0,30}$/.test(value)
  && !["constructor","prototype","strigoi"].includes(value);
const isFable = model => /(^|[-_.:])fable([_.:-]|$)/i.test(model);
const listOfIds = values => Array.isArray(values) && values.every(id);

export function loadDirect(root, settings) {
  if (!settings) return null;
  if (Object.hasOwn(settings,"dot")) pairedKey(settings.dot);
  if (Object.hasOwn(settings,"maintenance") && (typeof settings.maintenance!=="boolean" ||
      (settings.maintenance && !settings.dot))) throw new Error("Maintenance requires a paired Dot");
  // The CLI ignores a relative socket and would fall back to the default broker.
  if (settings.maintenance && !(typeof settings.brokerSocket==="string" && isAbsolute(settings.brokerSocket)))
    throw new Error("Maintenance requires an absolute broker socket");
  if (Object.hasOwn(settings,"brokerState") &&
      !(typeof settings.brokerState==="string" && isAbsolute(settings.brokerState)))
    throw new Error("Use an absolute broker state directory");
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
  if (p.provider === "grok") return (p.modelEfforts?.[model] ?? []).filter(e=>p.efforts.includes(e));
  if (p.provider === "antigravity") {
    const allowed=p.modelEfforts?.[model] ?? p.efforts;
    const suffix=p.efforts.find(e=>model.endsWith("-"+e));
    return suffix ? allowed.filter(e=>e===suffix) : allowed;
  }
  return p.modelEfforts?.[model] ?? p.efforts;
}

function enabled(p, model) {
  if (isFable(model) || model === "default") return false;
  if (p.provider === "grok" || p.provider === "cursor") return p.source === "provider-query";
  return efforts(p,model).length > 0;
}

const launchPolicy = (p,orc=false) => ({approvalMode:p.provider==="claude"?"auto":"prompt",
  sandbox:["grok","antigravity"].includes(p.provider) || (orc && p.provider==="cursor")?"read-only":"workspace-write"});
const policies = p => ({...launchPolicy(p),worker:p.provider==="cursor" || p.approvalModes.includes(launchPolicy(p).approvalMode),
  orc:p.provider==="cursor" || p.approvalModes.includes(launchPolicy(p,true).approvalMode),orcSandbox:launchPolicy(p,true).sandbox,
  orcApprovalMode:launchPolicy(p,true).approvalMode});

export function selection(settings,cmd) {
  const p = settings.catalog.find(x=>x.provider===cmd.provider);
  if (!p || !id(cmd.model) || !p.models.includes(cmd.model) || !enabled(p,cmd.model)) return null;
  const allowed=efforts(p,cmd.model);
  const optional=p.provider==="grok" || p.provider==="cursor" ||
    (p.provider==="antigravity" && !p.efforts.some(e=>cmd.model.endsWith("-"+e)));
  if (Object.hasOwn(cmd,"effort") ? !allowed.includes(cmd.effort) : !optional) return null;
  // The catalog's Cursor auto setting concerns orchestrator-delegated jobs.
  // A top-level Cursor session uses the normal interactive approval mode.
  const policy=launchPolicy(p,cmd.action==="start-orc");
  if (p.provider!=="cursor" && !p.approvalModes.includes(policy.approvalMode)) return null;
  return {provider:p.provider,model:cmd.model,effort:cmd.effort,...policy};
}

// An owner-reviewed export limits authorization. It is not proof that the
// executable still serves that provider. Never translate a Cursor pin to Grok.
const dynamic = provider => provider==="cursor" || provider==="grok";
// Older brokers accept the legacy Claude aliases but omit Claude from
// orchestrator.capabilities. They cannot create a Haiku peer.
function haikuPeer(rows) {
  const found=rows.filter(p=>p?.provider==="claude");
  return found.length===1 && listOfIds(found[0].models) && found[0].models.includes("haiku")
    && listOfIds(found[0].approvalModes) && found[0].approvalModes.includes("auto");
}
function intersect(pin,rows) {
  const found=rows.filter(r=>r?.provider===pin.provider);
  const live=found.length===1 && found[0];
  if (!live || live.source!=="provider-query" || !listOfIds(live.models) ||
      !listOfIds(live.efforts) || !listOfIds(live.approvalModes) ||
      (pin.provider==="grok" && !live.approvalModes.includes("prompt")))
    return {...pin,models:[],source:"unavailable",observedAt:undefined};
  const models=pin.models.filter(m=>live.models.includes(m));
  const modelEfforts=Object.fromEntries(models.map(m=>{
    const levels=live.modelEfforts?.[m];
    return [m,efforts(pin,m).filter(e=>listOfIds(levels) && levels.includes(e) && live.efforts.includes(e))];
  }));
  return {...pin,models,modelEfforts,source:"provider-query",observedAt:live.observedAt};
}

export async function selectionProblem(settings,deck,cmd) {
  if (cmd.action==="start-orc" && cmd.provider==="claude" && cmd.model==="haiku") {
    try { return haikuPeer(await deck.capabilities(true))?undefined:"ORCHESTRATOR_SELECTION_UNSUPPORTED"; }
    catch { return "CAPABILITY_QUERY_FAILED"; }
  }
  if (!dynamic(cmd.provider)) return;
  const pin=settings.catalog.find(p=>p.provider===cmd.provider);
  if (!pin) return "PROVIDER_NOT_REVIEWED";
  let live;
  try { live=intersect(pin,await deck.capabilities(cmd.action==="start-orc")); }
  catch { return "CAPABILITY_QUERY_FAILED"; }
  if (live.source!=="provider-query") return cmd.provider==="cursor"?"CURSOR_LISTING_UNAVAILABLE":"GROK_LISTING_UNAVAILABLE";
  if (!live.models.includes(cmd.model)) return "MODEL_NOT_ADVERTISED";
  if (!selection({catalog:[live]},cmd)) return "EFFORT_NOT_SUPPORTED";
}

export async function discovery(settings,deck,cmd,batch=new Map()) {
  if (!settings.catalog.some(p=>(dynamic(p.provider) || p.provider==="claude") && (!cmd.provider || cmd.provider===p.provider)))
    return describe(settings,cmd);
  // Model pages in one queue poll can share a snapshot. Selection checks at
  // review and launch deliberately use the live deck, never this map.
  const [workers,orcs]=await Promise.all([false,true].map(async orc=>{
    if (!batch.has(orc)) {
      try { batch.set(orc,await deck.capabilities(orc)); } catch { batch.set(orc,[]); }
    }
    return batch.get(orc);
  }));
  const pairs=new Map(settings.catalog.filter(p=>dynamic(p.provider)).map(pin=>
    [pin.provider,[intersect(pin,workers),intersect(pin,orcs)]]));
  const catalog=settings.catalog.map(pin=>{
    const pair=pairs.get(pin.provider);
    if (!pair) return pin;
    const [w,o]=pair;
    const primary=w.models.length?w:o;
    const models=[...new Set([...w.models,...o.models])];
    return {...primary,models};
  });
  const view=describe({...settings,catalog},cmd);
  for (const summary of view.providers??[view]) {
    if (summary.provider==="claude" && !haikuPeer(orcs)) {
      const local=catalog.find(p=>p.provider==="claude");
      if (local.models.includes("haiku")) {
        summary.orcUnavailable=["haiku"];
        summary.orc=summary.orc && local.models.some(m=>m!=="haiku" && enabled(local,m));
        if (Array.isArray(summary.models)) for (const item of summary.models) {
          if (item.model==="haiku") { item.worker=summary.worker; item.orc=false; }
        }
      }
    }
    const pair=pairs.get(summary.provider);
    if (!pair) continue;
    const [w,o]=pair;
    summary.worker=summary.worker && w.models.some(m=>enabled(w,m));
    summary.orc=summary.orc && o.models.some(m=>enabled(o,m));
    if (!summary.worker && !summary.orc) summary.reason="NO_VERIFIED_MODELS";
    if (Array.isArray(summary.models)) for (const item of summary.models) {
      item.worker=w.models.includes(item.model);
      item.orc=o.models.includes(item.model);
      item.efforts=item.worker?efforts(w,item.model):[];
      const orcEfforts=item.orc?efforts(o,item.model):[];
      if (item.efforts.join()!==orcEfforts.join()) item.orcEfforts=orcEfforts;
    }
  }
  return view;
}

export function describe(settings, cmd) {
  const workspaces=Object.keys(settings.workspaces);
  if (!cmd.provider) return {
    contact:{action:"message",target:"strigoi",intent:{relay:"acknowledge only",prompt:"request work"},
      receipt:"Wait for reply. A queued or forwarded request may still be waiting for the current resident."},
    dispatch:{worker:"start-worker",orc:"start-orc",steer:"message",fields:["target","workspace","provider","model","text"],
      followUp:"Keep the target and handle. Use the original request ID as inReplyTo and a fresh id for each message."},
    ...(settings.dot?{pairedReview:{protocol:launchProtocol,approval:"paired",conversationId:"originating chat UUID v4",
      actions:["start-worker","start-orc"],input:["command","approval","quote","channel","conversationId"],
      channels:["text","voice-transcript"],helper:"pilot-dot.mjs decide",
      confirmation:"Show this complete plan. Sign only the operator's exact yes/no in the same authenticated chat. A transcript alone cannot identify the operator."}}:{}),
    ...(settings.dot && settings.maintenance?{maintenance:{action:"maintain-strigoi",protocol:maintenanceProtocol,
      fields:["approval","conversationId","stopOtherSessions"],helper:"pilot-dot.mjs decide",
      effect:"Rebuild and restart the broker. Strigoi keeps its session. stopOtherSessions true ends every other live session.",
      confirmation:"Show the operator every session that will end, then ask for yes or no in this chat. Never choose stopOtherSessions for them."}}:{}),
    orcReview:settings.dot ? {
      protocol:"cyberdeck-dot-orc-v1",channel:"paired-dot",
      confirmation:"Show the entire request and approval in the originating chat. Ask the operator for yes or no for this one Orc. Never use a quote from the queue.",
      helper:"pilot-dot.mjs",operation:"decide",input:["command","approval","quote"],output:"dot-decision",
      submission:"Use the previously verified local helper and private key. Post only the signed JSON as a fresh issue within 120 seconds. Follow the original issue.",
    } : {channel:"terminal"},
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
