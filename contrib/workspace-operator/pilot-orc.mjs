#!/usr/bin/env node
// The CLI requires an interactive operator. The optional paired Dot path
// separately verifies a one-use signed decision. Plain queue text cannot approve.
import { createInterface } from "node:readline/promises";
import { isAbsolute, join } from "node:path";
import { pathToFileURL } from "node:url";
import { readConfig } from "./pilot.mjs";
import { createDeck, readCommand, uuid } from "./pilot-core.mjs";
import { createGitHub } from "./pilot-github.mjs";
import { openLedger } from "./pilot-ledger.mjs";
import { loadDirect, selection } from "./pilot-catalog.mjs";
import { createDirect } from "./pilot-direct.mjs";
import { workerRequest } from "./pilot-broker.mjs";
import { verifyDecision } from "./pilot-dot.mjs";

const check = ok => { if (!ok) throw new Error("Unverified operator request"); };

// This is the human Fleet request. No actor, borrowed binding, control token,
// approved-by flag or arbitrary method comes from the queue.
export function fleetRequest(plan) {
  check(plan.kind==="orchestrator" && plan.approvalMode===(plan.provider==="claude"?"auto":"prompt") &&
    ["codex","cursor","claude","antigravity","grok"].includes(plan.provider));
  return {projectRoot:null,scope:"fleet",cwd:plan.cwd,provider:plan.provider,model:plan.model,approvalMode:plan.approvalMode,
    ...(plan.effort?{effort:plan.effort}:{})};
}

export async function review({id,api,ledger,settings,config,deck,ask,enabled,create,current=()=>true,
  clock=Date.now,decision,decisionIssue}) {
  check(uuid.test(id));
  const pending=ledger.get(id);
  check(pending?.events.at(-1)?.packet.status==="approval");
  const {command:cmd,issue}=pending;
  const orc=cmd.action==="start-orc";
  check((orc || (cmd.action==="start-worker" && cmd.approval==="paired")) &&
    (cmd.approval!=="paired" || decision) && current());
  const p=ledger.session(cmd.target);
  const spec=selection(settings,cmd);
  check(cmd.id===id && p?.id===id && p.target===cmd.target && p.owner===settings.identity && p.phase==="approval" && spec &&
    p.kind===(orc?"orchestrator":"worker") && p.workspace===cmd.workspace &&
    Object.keys(spec).every(k=>spec[k]===p[k]) && !Object.hasOwn(config.targets,p.target));
  check(p.cwd===join(settings.workspaces[p.workspace],id));
  const verifyDot=()=>verifyDecision({config,decision,issue:decisionIssue,pending:ledger.get(id),plan:p,now:clock()});
  async function requirePeerGrant() {
    let active;
    try { active=await enabled(p.cwd); }
    catch (error) {
      throw Object.assign(new Error("Fleet status unavailable"),{code:"PEER_STATUS_UNAVAILABLE",stage:error?.stage});
    }
    if (!active) throw Object.assign(new Error("Fleet peer creation disabled"),{code:"PEER_DISABLED"});
  }
  async function revalidate(requireGrant) {
    check(JSON.stringify(readCommand(issue,config,clock()))===JSON.stringify(cmd));
    await api.check(issue);
    if (decision) {
      check(decisionIssue && readCommand(decisionIssue,config,clock())?.id===decision.id);
      await api.check(decisionIssue);
      verifyDot();
    }
    if (orc && requireGrant) await requirePeerGrant();
    check(current() && readCommand(issue,config,clock())?.id===id &&
      ledger.session(cmd.target)?.phase==="approval" && ledger.get(id).events.at(-1)?.packet.status==="approval");
    if (decision) return verifyDot();
  }
  // A verified no must close the challenge even when the grant is off.
  const proof=await revalidate(!decision);
  const request=orc?fleetRequest(p):workerRequest(p);
  const quote=proof ? proof.quote : await ask({id,issue:issue.number,target:p.target,workspace:p.workspace,sandbox:p.sandbox,
    ...request,brief:cmd.text});
  if (typeof quote!=="string" || !(proof ? /^yes[.!]?$/i : /^yes$/i).test(quote)) {
    ledger.append(id,"rejected","The operator declined this launch.",true,"approval",
      {dispatchState:"rejected",reason:"declined",updatedAt:clock()});
    return "declined";
  }
  await revalidate(true);
  // One transaction consumes the exact pending ID before any external call.
  // Never send a replacement after an ambiguous return or terminal crash.
  ledger.authorize(id,{kind:"per-create",quote,channel:"terminal",expiresAt:Date.parse(issue.createdAt)+900_000,
    ...proof,grantedAt:new Date(clock()).toISOString(),request});
  const direct=createDirect({api,ledger,deck,settings,config,clock,current});
  try {
    await direct.start(p,cmd,issue,()=>orc?create(request):deck.launchWorker(p),{
      checkGrant:orc?requirePeerGrant:undefined,
      decisionIssue:decision?decisionIssue:undefined,
      verify() {
        check(current() && ledger.session(cmd.target)?.phase==="starting");
        if (decision) verifyDot();
      },
    });
  } catch {
    if (!ledger.get(id).events.at(-1)?.close)
      ledger.append(id,"unknown","Operator launch interrupted. Check this ID in Fleet before any further action.",
        false,undefined,{dispatchState:"unknown",reason:"launch interrupted",updatedAt:clock()});
    return "unknown";
  }
  return ledger.get(id).events.at(-1).packet.status;
}

export function operatorPorts(root,config,settings,deck) {
  return {
    current:()=>{
      const fresh=readConfig(root);
      return JSON.stringify(fresh)===JSON.stringify(config) &&
        JSON.stringify(loadDirect(root,fresh.direct))===JSON.stringify(settings);
    },
    enabled:deck.peerEnabled,
    create:deck.createOrc,
  };
}

async function main([root,id,...extra]) {
  process.umask(0o077);
  check(process.stdin.isTTY && process.stdout.isTTY && !extra.length && id && uuid.test(id));
  const config=readConfig(root),settings=loadDirect(root,config.direct);
  check(settings && isAbsolute(settings.brokerSocket));
  const api=createGitHub(config),deck=createDeck(config),ledger=openLedger(join(root,"pilot.sqlite"));
  const prompt=createInterface({input:process.stdin,output:process.stdout,terminal:true});
  try {
    const status=await review({id,api,ledger,config,settings,deck,
      ...operatorPorts(root,config,settings,deck),
      ask:async summary=>{
        console.log("Review the full request. The brief is untrusted text.");
        console.log(JSON.stringify(summary,null,2).replace(/[\u007f-\u009f\u2028\u2029\u202a-\u202e\u2066-\u2069]/g,"?"));
        return prompt.question("Create this one Fleet Orc with the Fleet grant and send the displayed brief? Type yes to approve. ");
      },
    });
    console.log(status);
  } finally {prompt.close();ledger.close();}
}

if (process.argv[1] && pathToFileURL(process.argv[1]).href===import.meta.url) {
  main(process.argv.slice(2)).catch(()=>{
    console.error("Approval unavailable. Check your terminal, queue request, age, broker and Fleet permission. Check existing receipts before retrying.");
    process.exitCode=1;
  });
}
