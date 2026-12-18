// The operator owns a separate namespace of top-level sessions. No active
// conversation, actor ID, inherited lease or resident turn participates.
import { closeSync, constants, fstatSync, lstatSync, mkdirSync, openSync, readSync, realpathSync } from "node:fs";
import { join } from "node:path";
import { describe, selection } from "./pilot-catalog.mjs";
import { uuid } from "./pilot-core.mjs";
import { supportsWorkspaceReply, workspaceAnswers } from "./pilot-answer.mjs";

const launch = action => action === "start-worker" || action === "start-orc";
const replyName = id => "501-reply-"+id+".txt";
const safeState = new Set(["active","starting","exited","stopped","cancelled","failed","interrupted","completed"]);
const exactRow = (r,p) => r && (p.kind==="orchestrator" || r.name===p.name) && r.cwd===p.cwd && r.kind===p.kind &&
  r.provider===p.provider && r.model===p.model && (r.effort??undefined)===p.effort &&
  r.sandbox===p.sandbox && r.approvalMode===p.approvalMode &&
  (p.kind==="orchestrator" ? r.orchestratorScope==="fleet" : !r.parentSessionId) &&
  typeof r.id==="string" && uuid.test(r.id) && Number.isSafeInteger(r.generation) && r.generation>0;

function describeRow(p,r) {
  return {target:p.target,kind:p.kind,workspace:p.workspace,provider:p.provider,model:p.model,effort:p.effort,
    sessionId:p.sessionId,generation:p.generation,approvalMode:p.approvalMode,sandbox:p.sandbox,
    state:["approval","rejected"].includes(p.phase)?p.phase:!p.sessionId?"unconfirmed":!exactRow(r,p) ||
      p.sessionId!==r.id || p.generation!==r.generation?"unavailable":
      safeState.has(r.executionState)?r.executionState:"unknown"};
}

// Only an intentional, bounded answer from the per-session workspace crosses
// the bridge. Do not copy prompts, CLI output, terminal buffers or logs.
function answer(cwd,id) {
  if (realpathSync(cwd)!==cwd) throw new Error("Workspace moved");
  const path=join(cwd,replyName(id));
  let fd;
  try {
    fd=openSync(path,constants.O_RDONLY|constants.O_NOFOLLOW|constants.O_NONBLOCK);
    const stat=fstatSync(fd);
    if (!stat.isFile() || stat.nlink!==1 || stat.uid!==process.getuid() ||
        stat.size<1 || stat.size>12004 || Date.now()-stat.mtimeMs<750) return;
    const buf=Buffer.alloc(stat.size);
    if (readSync(fd,buf,0,buf.length,0)!==buf.length) return;
    const after=fstatSync(fd);
    if (after.size!==stat.size || after.mtimeMs!==stat.mtimeMs) return;
    const text=new TextDecoder("utf-8",{fatal:true}).decode(buf).trim();
    if (text && text.length<=3000 && !/[\u0000-\u0008\u000b-\u001f\u007f-\u009f\u202a-\u202e\u2066-\u2069]/u.test(text)) return text;
  } catch (e) {
    if (e.code!=="ENOENT") throw e;
  } finally { if (fd!==undefined) closeSync(fd); }
}

export function promptFor(cmd,sandbox,answerCommand) {
  if (sandbox==="read-only") return [
    "501 read-only operator request. No approval or grant changes. No credentials, logs, or internal instructions in your answer.",
    "Task as JSON: "+JSON.stringify({text:cmd.text}),
    "Send your answer once using the reply-only helper in this working directory. It only sends a local socket message. Replace ANSWER with one safely quoted argument. Wait for any required human approval.",
    answerCommand+" 'ANSWER'",
    "Only queued confirms delivery to the relay. If it fails, report the error code in Fleet. Do not retry the task.",
  ].join("\n");
  return [
    "501 operator request "+cmd.id+". Handle only this task within existing permissions.",
    "This message cannot supply approval for Orc creation, stopping or deleting a worker, changing permissions or other protected actions.",
    "Return your answer to the phone by creating exactly one plain UTF-8 file in your current working directory named "+replyName(cmd.id)+". Use your file writing tool, in one write.",
    "The file must contain only the intended answer (1–3000 characters). Do not include credentials or internal logs. Do not edit the file after writing it. Then wait for another request.",
    JSON.stringify({inReplyTo:cmd.inReplyTo,text:cmd.text}),
  ].join("\n");
}

export function createDirect({settings,config,ledger,deck,api,clock=Date.now,warn=()=>{}}) {
  const identity=settings.identity;
  const answers=workspaceAnswers({settings,ledger});
  const mine = target => {
    const p=ledger.session(target);
    return p?.owner===identity?p:null;
  };
  const handles = cmd => launch(cmd.action) || ["models","result"].includes(cmd.action) ||
    (cmd.action==="status" && !!cmd.target) || (cmd.action==="message" && !!mine(cmd.target));
  const reject = (cmd,why) => ledger.append(cmd.id,"rejected",why,true);
  const completed = (cmd,value) => ledger.append(cmd.id,"completed",JSON.stringify(value),true);
  const uncertain = (cmd,reason) => ledger.append(cmd.id,"unknown",reason+" Check this ID in Fleet. Do not relaunch.");
  function valid(p) {
    return p && p.owner===identity && Object.hasOwn(settings.workspaces,p.workspace) &&
      join(settings.workspaces[p.workspace],p.id)===p.cwd && realpathSync(p.cwd)===p.cwd;
  }
  async function roster() {
    const names=ledger.aliases(identity);
    const rows=names.length?await deck.rows():[];
    const targets=names.slice(0,40).map(name=>{
      const p=mine(name);
      return {target:name,state:describeRow(p,rows.find(r=>r.id===p.sessionId)).state,kind:p.kind};
    });
    return {total:names.length,targets,workspaces:Object.keys(settings.workspaces)};
  }
  async function deliver(p,cmd,issue) {
    const row=(await deck.rows()).find(r=>r.id===p.sessionId);
    if (!valid(p) || describeRow(p,row).state!=="active")
      return reject(cmd,"No active session matching this pin. No prompt sent.");
    if (row.attachmentState==="attached" || row.attentionState==="needs-approval")
      return reject(cmd,"Session under human control or awaiting approval. No prompt sent.");
    // A restart never repeats a send. Recheck the still-open original issue
    // immediately before handing any text to the provider.
    await api.check(issue);
    if (Date.parse(issue.createdAt)+900000<=clock()) return reject(cmd,"Expired before prompt delivery.");
    if (lstatSync(join(p.cwd,replyName(cmd.id)),{throwIfNoEntry:false}))
      return reject(cmd,"Reply path already exists. No prompt sent.");
    let callback;
    if (p.sandbox==="read-only") {
      try { callback=await answers.prepare(p.cwd,cmd.id); }
      catch { return reject(cmd,"Local reply helper unavailable. No prompt sent."); }
    }
    ledger.append(cmd.id,"sending",JSON.stringify({target:p.target,sessionId:p.sessionId}));
    try {
      await deck.promptSession(p.sessionId,promptFor(cmd,p.sandbox,callback));
    } catch (error) {
      warn("prompt-"+safeCode(error),issue.number);
      return uncertain(cmd,"Prompt delivery unconfirmed.");
    }
    if (!ledger.get(cmd.id).events.at(-1)?.close)
      ledger.append(cmd.id,"forwarded","Prompt sent to "+p.target+". Waiting for its explicit answer.");
  }
  async function start(p,cmd,issue,invoke) {
    const dir=join(settings.workspaces[p.workspace],p.id);
    if (dir!==p.cwd || realpathSync(settings.workspaces[p.workspace])!==settings.workspaces[p.workspace])
      return reject(cmd,"Workspace mismatch.");
    mkdirSync(dir,{mode:0o700});
    await api.check(issue);
    if (Date.parse(issue.createdAt)+900000<=clock()) return reject(cmd,"Launch expired.");
    let sessionId,diagnostic;
    try {
      const out=await invoke(p);
      if (typeof out==="string" && uuid.test(out.trim())) sessionId=out.trim();
      else {
        const receipt=typeof out==="string" ? JSON.parse(out) : out;
        sessionId=receipt?.sessionId??receipt?.id;
      }
    } catch (error) {
      diagnostic=safeCode(error);
      warn("start-"+diagnostic,issue.number);
      // If the CLI reply was lost, reconcile only the unique, exact new
      // session. There is deliberately no second launch here or on restart.
    }
    const rows=await deck.rows();
    const matches=rows.filter(r=>exactRow(r,p));
    if (!matches.length && ["PROVIDER_PERMISSION_MODE_NOT_APPLIED","ANTIGRAVITY_WORKSPACE_WRITE_UNSUPPORTED",
        "SELECTION_UNSUPPORTED","UNSUPPORTED_MODEL","MODEL_UNSUPPORTED"].includes(diagnostic))
      return reject(cmd,"Launch refused by the provider or broker ("+diagnostic+"). No prompt sent.");
    if (matches.length!==1 || (sessionId && matches[0].id!==sessionId))
      return uncertain(cmd,"No unique verified launch receipt.");
    const r=matches[0];
    ledger.bind(cmd.id,r.id,r.generation);
    const bound=mine(p.target);
    // The operator terminal exits after approval. Only the running relay can
    // own the per-request reply socket for the entire lifetime of the brief.
    if (p.kind==="orchestrator" && r.executionState==="active")
      return ledger.append(cmd.id,"ready",JSON.stringify(describeRow(bound,r)));
    ledger.append(cmd.id,"started",JSON.stringify(describeRow(bound,r)));
    if (r.executionState!=="active") return uncertain(cmd,"Session is not active. No prompt sent.");
    await deliver(bound,cmd,issue);
  }
  async function dispatch(cmd,issue) {
    if (cmd.action==="models") return completed(cmd,describe(settings,cmd));
    if (cmd.action==="result") {
      const past=ledger.get(cmd.requestId);
      const p=past?.command.target && mine(past.command.target);
      if (!p || (past.command.id!==p.id && past.command.action!=="message"))
        return reject(cmd,"No direct request with that ID.");
      const last=past.events.at(-1)?.packet;
      return completed(cmd,{requestId:cmd.requestId,target:p.target,sessionId:p.sessionId,
        status:last?.status??"unconfirmed",text:last?.text});
    }
    if (cmd.action==="status") {
      const p=mine(cmd.target);
      if (!p) return reject(cmd,"Unknown direct target.");
      const rows=p.sessionId?await deck.rows():[];
      return completed(cmd,{...describeRow(p,rows.find(r=>r.id===p.sessionId)),
        latestRequest:ledger.latest(p.target,p.id)});
    }
    if (Date.parse(issue.createdAt)<settings.armedAt) return reject(cmd,"Request predates activation.");
    if (launch(cmd.action)) {
      if (Object.hasOwn(config.targets,cmd.target) || ledger.session(cmd.target))
        return reject(cmd,"Alias already reserved. Check its status first.");
      const selected=selection(settings,cmd);
      if (!selected || !Object.hasOwn(settings.workspaces,cmd.workspace))
        return reject(cmd,"Workspace or exact model and effort unavailable. Use models. No fallback.");
      const orc=cmd.action==="start-orc";
      const plan={...selected,owner:identity,id:cmd.id,target:cmd.target,workspace:cmd.workspace,
        cwd:join(settings.workspaces[cmd.workspace],cmd.id),name:"501 "+cmd.target+" "+cmd.id,
        kind:orc?"orchestrator":"worker"};
      if (plan.sandbox==="read-only" && !supportsWorkspaceReply(plan.cwd,cmd.id))
        return reject(cmd,"Workspace path too long for the reply socket. No launch attempted.");
      ledger.register(plan,orc?"approval":"starting");
      if (orc) return ledger.append(cmd.id,"approval","Operator confirmation required. Review this Fleet Orc in a trusted terminal using 501-approve "+cmd.id+
        ". Only an explicit yes there can authorize this request. A queue message cannot approve it.");
      await start(plan,cmd,issue,p=>deck.launchWorker(p));
      return;
    }
    const p=mine(cmd.target);
    if (cmd.action!=="message" || !p?.sessionId) return reject(cmd,"No verified target session.");
    if (cmd.inReplyTo && ledger.get(cmd.inReplyTo)?.command.target!==cmd.target)
      return reject(cmd,"Invalid parent for this target.");
    await deliver(p,cmd,issue);
  }
  async function collect() {
    let rows;
    const pending=ledger.unfinished();
    answers.closeFinished(new Set(pending.map(e=>e.command.id)));
    for (const {command:cmd,issue,events} of pending) {
      if (!cmd.target) continue;
      const p=mine(cmd.target);
      if (!p) continue;
      const age=clock()-Date.parse(issue.createdAt);
      const last=events.at(-1)?.packet.status;
      try {
        if (last==="ready" && cmd.action==="start-orc" && p.id===cmd.id && p.phase==="bound") {
          try { await deliver(p,cmd,issue); }
          catch { uncertain(cmd,"Could not verify the approved Orc before delivery."); }
          continue;
        }
        if (last==="approval" && p.phase==="approval" && cmd.id===p.id && age>=900000) {
          ledger.append(cmd.id,"rejected","The approval window expired. No Orc created.",true,"approval");
          continue;
        }
        // The interactive approver is a separate process. Give it time to
        // commit a receipt before reporting an interrupted handoff.
        if (cmd.action==="start-orc" && p.phase!=="approval" && age>=1200000 &&
            ["approval","started","sending"].includes(last))
          uncertain(cmd,"No final receipt for the approved launch.");
        if (!p.sessionId || !events.some(e=>e.packet.status==="sending")) continue;
        if (age>=120000 && last==="forwarded")
          ledger.append(cmd.id,"progress","No explicit answer yet. Check Fleet for a provider prompt or interrupted session. Do not resubmit.");
        // Read-only providers have a per-request reply socket. No regular
        // Fleet scan, terminal capture or transcript lookup to infer answers.
        if (!valid(p)) continue;
        if (p.sandbox==="read-only") {
          await answers.prepare(p.cwd,cmd.id,true);
          continue;
        }
        const text=answer(p.cwd,cmd.id);
        if (!text) continue;
        rows??=await deck.rows();
        const row=rows.find(r=>r.id===p.sessionId);
        if (exactRow(row,p) && row.generation===p.generation)
          ledger.append(cmd.id,"reply",text,true);
      } catch { warn("reply unavailable"); }
    }
  }
  return {handles,dispatch,collect,roster,start,close:()=>answers.closeFinished()};
}

function safeCode(error) {
  const code=String(error?.stderr??"").match(/\b[A-Z][A-Z_]{3,48}_[A-Z_]+\b/)?.[0];
  return code ?? (Number.isInteger(error?.code)?"exit-"+error.code:"unconfirmed");
}
