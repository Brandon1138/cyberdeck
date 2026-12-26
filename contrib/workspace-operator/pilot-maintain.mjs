// Rebuild and restart Cyberdeck from an operator's phone. The queue supplies one
// boolean choice. The program, arguments and request ID are fixed here, and
// `cyberdeck strigoi maintain` keeps every safety check of its own.
import { execFile, spawn } from "node:child_process";
import { promisify } from "node:util";
import { readCommand, uuid } from "./pilot-core.mjs";
import { maintenanceChallenge, verifyDecision } from "./pilot-dot.mjs";

const execute=promisify(execFile);
const check=ok=>{ if (!ok) throw new Error("Unverified maintenance decision"); };
// Reasons from src/cli/strigoi-maintenance*.ts. The tests pin the exact wording.
export const notStarted=new Set(["No local maintenance record for this request",
  "A different request or installation owns this maintenance record"]);
export const stillRunning="Another maintenance invocation is running";
const attempts=3, pause=60_000;
const safe=(text,size)=>String(text).replace(/[^\x20-\x7e]/g,"?").slice(0,size);

// Its own process group, so a relay restart cannot interrupt a broker handoff.
// A report is printed for held outcomes too, with a nonzero exit.
function coordinator(path,env) {
  return args=>new Promise((resolve,reject)=>{
    const child=spawn(path,args,{detached:true,shell:false,env,stdio:["ignore","pipe","ignore"]});
    let text="";
    child.stdout.setEncoding("utf8");
    child.stdout.on("data",chunk=>{ if (text.length<65_536) text+=chunk; });
    child.once("error",reject);
    child.once("close",()=>resolve(text));
  });
}

export function createMaintenance({config,ledger,api,clock=Date.now,warn=()=>{},current=()=>true,
  // The CLI otherwise picks the per-user default broker, not the one this relay controls.
  env={...process.env,CYBERDECK_BROKER_SOCKET:config.direct.brokerSocket},
  read=async args=>(await execute(config.cyberdeckPath,args,{timeout:20_000,maxBuffer:32*1024*1024,
    encoding:"utf8",shell:false,env})).stdout,
  run=coordinator(config.cyberdeckPath,env)}) {
  let active=null;
  const tries=new Map();

  // Read through the same CLI that performs the restart, so both see one installation.
  async function inspect() {
    const [resident,broker,list]=(await Promise.all([["strigoi","status"],["broker","status"],["list","--json"]]
      .map(args=>read(args)))).map(text=>JSON.parse(text));
    const {state,runtime,readiness,ownership}=resident;
    const id=state?.activeBinding?.sessionId;
    if (state?.hold) return {refusal:"Strigoi has an unresolved hold ("+safe(state.hold.code,80)+")."};
    if (state?.desired!=="enabled" || ownership!=="owned" || !["passive","ready"].includes(readiness) ||
        !uuid.test(id??"") || runtime?.id!==id || runtime.generation!==state.activeGeneration ||
        runtime.executionState!=="active" || runtime.exitCode!==null)
      return {refusal:"Strigoi is not running in a state that can be handed over (readiness "+safe(readiness,20)+")."};
    const rows=Array.isArray(list)?list:list.sessions;
    if (!Array.isArray(rows) || !Number.isSafeInteger(broker.pid)) throw new Error("Unexpected Cyberdeck response");
    const others=rows.filter(r=>r.id!==id && (["active","starting"].includes(r.executionState) ||
      (r.executionState==="errored" && r.exitCode===null)))
      .map(r=>({id:r.id,label:safe((r.kind==="orchestrator"?"Orc":"worker")+" "+(r.name||r.id),60)}));
    return {brokerPid:broker.pid,resident:{sessionId:id,generation:runtime.generation,incarnation:state.incarnation},others};
  }

  // Why the approved plan no longer holds, or null. Sessions may finish after the question. None may be added.
  async function changed(plan) {
    let now;
    try { now=await inspect(); } catch { return "Cyberdeck status is unavailable."; }
    if (now.refusal) return now.refusal;
    if (now.brokerPid!==plan.brokerPid || JSON.stringify(now.resident)!==JSON.stringify(plan.resident))
      return "Cyberdeck or Strigoi changed after this request.";
    const known=new Set(plan.others.map(o=>o.id));
    const added=now.others.filter(o=>!known.has(o.id));
    return added.length ? "New since you were asked: "+added.slice(0,20).map(o=>o.label).join("; ")+"." : null;
  }

  const close=(id,status,text)=>ledger.append(id,status,text,true,undefined,
    {dispatchState:status==="completed"?"sent":"rejected",reason:status==="completed"?null:text,updatedAt:clock()});

  async function dispatch(cmd,issue) {
    const open=ledger.openMaintenance();
    if (open) return close(cmd.id,"rejected","Maintenance request "+open+" is still open. Follow that one.");
    let now;
    try { now=await inspect(); }
    catch { return close(cmd.id,"rejected","Cyberdeck status is unavailable. Nothing was restarted."); }
    if (now.refusal) return close(cmd.id,"rejected",now.refusal+" Nothing was restarted.");
    if (now.others.length && !cmd.stopOtherSessions)
      return close(cmd.id,"rejected",now.others.length+" other live session(s): "+
        now.others.slice(0,20).map(o=>o.label).join("; ")+
        ". Wait for them, or send a new request with stopOtherSessions true to end them. Nothing was restarted.");
    const plan={id:cmd.id,...now};
    const challenge=JSON.stringify(maintenanceChallenge(config,issue,cmd,plan));
    if (!ledger.proposeMaintenance(cmd.id,plan))
      return close(cmd.id,"rejected","Another maintenance request is still open. Nothing was restarted.");
    ledger.append(cmd.id,"approval",challenge,false,undefined,{dispatchState:"approval",updatedAt:clock()});
  }

  async function decide(decision,decisionIssue) {
    const id=decision.requestId;
    const pending=ledger.get(id), entry=ledger.maintenance(id);
    check(pending && entry?.phase==="approval" && current());
    const verify=()=>verifyDecision({config,decision,issue:decisionIssue,pending:ledger.get(id),plan:entry.plan,now:clock()});
    verify();
    check(readCommand(pending.issue,config,clock())?.id===id && readCommand(decisionIssue,config,clock())?.id===decision.id);
    await Promise.all([api.check(pending.issue),api.check(decisionIssue)]);
    if (!/^yes[.!]?$/i.test(verify().quote)) {
      close(id,"rejected","You declined. Nothing was restarted.");
      return "declined";
    }
    const why=await changed(entry.plan);
    if (why) {
      close(id,"rejected",why+" Nothing was restarted. Send a new request to review it again.");
      return "rejected";
    }
    const proof=verify();
    check(current());
    ledger.authorizeMaintenance(id,{kind:"maintenance",...proof,grantedAt:new Date(clock()).toISOString()});
    ledger.append(id,"progress","Approved. Rebuilding, then restarting. This can take several minutes.",false,undefined,
      {dispatchState:"launched",lastProvenStep:"launched",updatedAt:clock()});
    drive(id);
    return "started";
  }

  async function call(id,flag) {
    const {stopOtherSessions}=ledger.get(id).command;
    const report=JSON.parse(await run(["strigoi","maintain","--request-id",id,flag,
      ...(flag!=="--status" && stopOtherSessions?["--stop-other-sessions"]:[])]));
    if (report?.requestId!==id || typeof report.outcome!=="string") throw new Error("Unverified maintenance report");
    return report;
  }

  function settle(id,report) {
    const reason=report.reason?" "+safe(report.reason,300):"";
    if (report.outcome==="completed") close(id,"completed",
      "Cyberdeck was rebuilt and restarted. Strigoi kept its session and is reattached."+
      (ledger.maintenance(id).plan.others.length?" Other sessions that were still live ended with the old broker.":""));
    else if (report.outcome==="aborted") close(id,"failed","Not restarted. The original broker is still running."+reason);
    else if (report.outcome==="rolled-back") close(id,"failed","The new build did not start. The previous broker was restored."+reason);
    // Broker proof accompanies a final refusal. A bare hold can still be in progress.
    else if (report.outcome==="held" && report.brokerPid) close(id,"failed","Not restarted."+reason);
    else return false;
    return true;
  }

  // Another process still owns this handoff. Watching it does not use up an attempt.
  function waiting(id,report) {
    if (report.reason!==stillRunning) return false;
    tries.get(id).count--;
    return true;
  }

  async function step(id,resumed) {
    if (resumed) {
      const found=await call(id,"--status");
      if (settle(id,found) || waiting(id,found)) return;
      // Nothing has begun, so this would be a first start. It needs the same checks as one straight after the yes.
      if (notStarted.has(found.reason)) {
        const {plan,approval}=ledger.maintenance(id);
        const why=await changed(plan);
        if (!(clock()<approval.expiresAt))
          return close(id,"failed","The relay stopped before maintenance began and the approval expired. Nothing was restarted.");
        if (why) return close(id,"failed",why+" Nothing was restarted. Send a new request to review it again.");
      }
    }
    const report=await call(id,"--confirm-rebuild-and-restart");
    if (settle(id,report) || waiting(id,report)) return;
    const found=await call(id,"--status");
    if (settle(id,found) || waiting(id,found)) return;
    if (notStarted.has(found.reason))
      return close(id,"failed","Not started. "+safe(report.reason??"",300)+" Nothing was restarted.");
    throw new Error("Unresolved maintenance");
  }

  // The same request ID reconciles an interrupted handoff. It never starts a second one.
  function drive(id,resumed=false) {
    const state=tries.get(id)??{count:0};
    state.count++;
    state.next=clock()+pause;
    tries.set(id,state);
    active=step(id,resumed).catch(()=>{
      warn("maintenance");
      if (state.count<attempts || ledger.get(id).events.at(-1)?.close) return;
      ledger.append(id,"unknown","The restart outcome is unresolved. Do not send another request. Ask Strigoi to check request "+id+".",
        false,undefined,{dispatchState:"unknown",reason:"unresolved",updatedAt:clock()});
    }).finally(()=>{ active=null; });
    return active;
  }

  async function collect() {
    const id=ledger.openMaintenance();
    if (!id || active) return;
    const {issue}=ledger.get(id), {phase}=ledger.maintenance(id);
    if (phase==="approval") {
      if (clock()-Date.parse(issue.createdAt)>=900_000)
        close(id,"rejected","The approval window expired. Nothing was restarted.");
      return;
    }
    const state=tries.get(id);
    if (state && (state.count>=attempts || clock()<state.next)) return;
    drive(id,true);
  }

  return {dispatch,decide,collect,idle:()=>active};
}
