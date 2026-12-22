// The operator's own broker surface. Queue input never supplies a method,
// actor, controller token, grant, environment, executable or arbitrary path.
import { lstatSync } from "node:fs";
import { isAbsolute } from "node:path";
import { brokerRpc } from "./operator.mjs";
import { uuid } from "./pilot-dot.mjs";

export function workerRequest(plan) {
  if (plan.kind!=="worker" || (plan.provider==="claude"
    ? plan.approvalMode!=="auto" || plan.sandbox!=="workspace-write"
    : plan.approvalMode!=="prompt")) throw new Error("Unsupported worker policy");
  return {kind:"worker",detached:true,name:plan.name,cwd:plan.cwd,provider:plan.provider,
    model:plan.model,...(plan.effort?{effort:plan.effort}:{}),
    sandbox:plan.sandbox,approvalMode:plan.approvalMode};
}

// The second argument is a local transport seam for isolated broker tests.
export function brokerDeck(path,{connect,stat=lstatSync}={}) {
  // An older installation without a socket must still be able to read its
  // ledger and post outstanding replies. It cannot launch through the CLI.
  const rpc=typeof path==="string" && isAbsolute(path) ? brokerRpc(path,connect) : null;
  function call(method,params,timeout=20_000) {
    try {
      if (!rpc) throw new Error("Missing socket");
      const socket=stat(path);
      if (!socket.isSocket() || socket.uid!==process.getuid() || (socket.mode&0o077))
        throw new Error("Invalid socket");
    } catch {
      throw Object.assign(new Error("Private broker socket unavailable"),{stage:"socket"});
    }
    return rpc(method,params,timeout);
  }
  return {
    async capabilities(orc) {
      const rows=await call(orc?"orchestrator.capabilities":"worker.capabilities",{});
      if (!Array.isArray(rows)) throw new Error("Invalid capability list");
      return rows;
    },
    async rows() {
      const rows=await call("session.list",{});
      if (!Array.isArray(rows)) throw new Error("Invalid session list");
      return rows;
    },
    launchWorker:plan=>call("session.start",workerRequest(plan),45_000),
    async peerEnabled(cwd) {
      // Omitting enabled is a status read. Never change the primary grant.
      const result=await call("orchestrator.peerCreate",{cwd,scope:"fleet"},10_000);
      return result?.key==="fleet" && result.configured===true && result.enabled===true &&
        typeof result.sessionId==="string" && uuid.test(result.sessionId);
    },
    async createOrc(request) {
      const {created,binding,session}=await call("orchestrator.create",request,45_000);
      if (created!==true || !session || binding?.kind!=="peer" || binding.createdBy ||
          binding.key!=="fleet:peer:"+session.id || binding.scope?.kind!=="fleet" ||
          binding.sessionId!==session.id || binding.grant?.subjectSessionId!==session.id ||
          binding.grant?.scope?.kind!=="fleet" ||
          !["cwd","provider","model","effort","sandbox"].every(k=>binding[k]===session[k]))
        throw new Error("Unverified Fleet peer receipt");
      return session;
    },
    async promptSession(sessionId,readyMessage,expectedGeneration) {
      if (typeof sessionId!=="string" || !uuid.test(sessionId) ||
          !Number.isSafeInteger(expectedGeneration) || expectedGeneration<1)
        throw new Error("Invalid session pin");
      const answer=await call("session.submit",{sessionId,readyMessage,expectedGeneration},45_000);
      if (answer?.submitted!==true) throw new Error("Unverified submission");
    },
  };
}
