// Run from the repository root with node --import tsx native/broker/tests/oracles/rt-agents/generate.ts
import { mkdtemp, readFile, rm, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { WorkerCoordinationStore } from "../../../../../src/persistence/worker-coordination-store.js";
import { WorkerCoordinationService } from "../../../../../src/broker/worker-coordination.js";
import { BrokerWorkerLeaseCredentialCustodian } from "../../../../../src/broker/worker-lease-credential-custodian.js";
import { WorkerBudgetEnforcer } from "../../../../../src/broker/worker-budget-enforcer.js";
import { WorkerBudgetDeclarationSchema } from "../../../../../src/domain/worker-budget.js";
import { describeBlockedModal } from "../../../../../src/domain/modal-descriptor.js";
import { ScoutEgressGrantStore } from "../../../../../src/persistence/scout-egress-grant-store.js";
import { SessionRecordSchema } from "../../../../../src/domain/session.js";
import { InstructionRecordSchema } from "../../../../../src/domain/instruction.js";
import { orchestratorController, OrchestratorBindingSchema, ORCHESTRATOR_GRANT_CAPABILITIES } from "../../../../../src/domain/orchestrator.js";

const state = await mkdtemp(join(tmpdir(),"rt-agents-"));
try {
  const parentSessionId="11111111-1111-4111-8111-111111111111";
  const workerId="22222222-2222-4222-8222-222222222222";
  const scope={kind:"fleet"};
  const createdAt="2026-12-16T00:00:00.000Z";
  const common={provider:"claude",cwd:"/fixture/repo",sandbox:"read-only",createdAt,updatedAt:createdAt};
  const binding=OrchestratorBindingSchema.parse({...common,kind:"primary",sessionId:parentSessionId,key:"fleet",scope,
    grant:{subjectSessionId:parentSessionId,scope,capabilities:ORCHESTRATOR_GRANT_CAPABILITIES}});
  const controller=orchestratorController(binding);
  const record=SessionRecordSchema.parse({...common,id:workerId,parentSessionId,name:"Runner",kind:"worker",executionState:"active",
    attachmentState:"detached",attentionState:"working",pid:123,detached:true,exitCode:null,childIds:[]});
  const declaration=WorkerBudgetDeclarationSchema.parse({resource:"session",allocation:{unit:"wall-clock-ms",amount:10000}});
  let at=createdAt, ids=0;
  const now=()=>at;
  const idFactory=()=>"00000000-0000-4000-8000-"+String(++ids).padStart(12,"0");
  const tokenFactory=()=>"fake-fixture-token-"+"1".repeat(32);
  const store=new WorkerCoordinationStore(state,{now,idFactory});
  const coordination=new WorkerCoordinationService({store,now,idFactory,tokenFactory});
  await coordination.initialize();
  const credentials=new BrokerWorkerLeaseCredentialCustodian();
  const unused=():never=>{throw new Error("unexpected provider call")};
  const enforcer=new WorkerBudgetEnforcer({coordination,credentials,registry:{get:unused,list:unused,
    onSessionUpdate:unused,stop:unused,workerBudgetObservation:unused,workerTruth:unused},instructions:{enqueueBroker:unused}});
  await enforcer.register({controller,record,name:"Runner",declaration});
  const correlationId="fixture";
  await coordination.requestCheckpoint({mutationId:"worker-checkpoint:"+workerId+":"+correlationId,workerId,correlationId,
    controller,leaseToken:tokenFactory(),mode:"decision-gate",focus:"results"});
  at="2026-12-16T00:00:08.000Z";
  await coordination.checkWallClockDeadline(workerId);
  await coordination.advanceBudgetEnforcement({mutationId:"worker-budget:soft-notified:"+workerId+":r1",
    subjectId:workerId,state:"soft-notified",expectedRevision:1,reason:"broker persisted wrap-up instruction"});
  at="2026-12-16T00:00:10.000Z";
  await coordination.checkWallClockDeadline(workerId);
  await coordination.advanceBudgetEnforcement({mutationId:"worker-budget:hard-stop-requested:"+workerId+":r1",
    subjectId:workerId,state:"hard-stop-requested",expectedRevision:1,reason:"broker stopped worker at hard budget cap"});
  const usage = [];
  const nudges: string[] = [];
  for (const [unit,id] of [
    ["tokens","33333333-3333-4333-8333-333333333333"],
    ["percent","44444444-4444-4444-8444-444444444444"],
  ] as const) {
    const r = SessionRecordSchema.parse({...record,id,createdAt:at,updatedAt:at});
    const budget = WorkerBudgetDeclarationSchema.parse({
      resource:unit === "tokens" ? "session" : "weekly",allocation:{unit,amount:100},
    });
    const samples = unit === "tokens"
      ? [{sec:11,generation:1,tokens:60},{sec:12,generation:2,tokens:22},{sec:13,generation:2,tokens:29}]
      : [{sec:14,generation:1,remaining:94},{sec:15,generation:1,remaining:76},
         {sec:16,generation:1,remaining:83},{sec:17,generation:1,remaining:70,stale:true}];
    let runtime: {generation:number,canonicalTurns:number,tokenCount?:number} = {generation:1,canonicalTurns:0};
    let telemetry: {totalTokens?:number,tokenObservedAt?:string,providerUsage?:{
      window:"weekly",usedPercent:number,remainingPercent:number,observedAt:string}} = {};
    const meter = new WorkerBudgetEnforcer({coordination,credentials,now:()=>Date.parse(at),
      registry:{get:()=>r,list:unused,onSessionUpdate:unused,stop:unused,
        workerBudgetObservation:()=>runtime,workerTruth:()=>({state:"working",terminal:false,completedTurns:0,
          canonicalTurns:0,pendingInstructions:0,composerOccupied:false,modalOpen:false,detail:"fixture"})},
      transcripts:{readProviderBudgetTelemetry:async()=>telemetry},
      instructions:{enqueueBroker:async input=>{
        nudges.push(input.messageId!);
        return InstructionRecordSchema.parse({...input,id:parentSessionId,status:"accepted",createdAt:at,updatedAt:at,hop:0,brokerOwned:true});
      }}});
    await meter.register({controller,record:r,name:"Runner",declaration:budget});
    const inputs = [];
    for (const sample of samples) {
      at = "2026-12-16T00:00:"+sample.sec+".000Z";
      runtime = {generation:sample.generation,canonicalTurns:0};
      telemetry = {};
      if ("remaining" in sample) {
        telemetry = {providerUsage:{window:"weekly",remainingPercent:sample.remaining,
          usedPercent:100-sample.remaining,observedAt:sample.stale ? createdAt : at}};
      } else if (sample.generation === 1) {
        runtime.tokenCount = sample.tokens;
      } else {
        telemetry = {totalTokens:sample.tokens,tokenObservedAt:at};
      }
      inputs.push({sec:sample.sec,runtime,telemetry});
      await meter.refresh(id);
    }
    usage.push({id,createdAt:r.createdAt,budget,inputs});
  }
  const failed = SessionRecordSchema.parse({...record,id:"55555555-5555-4555-8555-555555555555",createdAt:at,updatedAt:at});
  await enforcer.register({controller,record:failed,name:"Runner"});
  await enforcer.markLaunchFailed({workerId:failed.id,reason:"x".repeat(1100)});
  const grants = new ScoutEgressGrantStore(state,{now:()=>createdAt,idFactory:()=>parentSessionId,canonicalize:async root=>root});
  for (const enabled of [true,true,false,false]) await grants.set("/fixture/repo",enabled);
  await writeFile(new URL("egress.jsonl",import.meta.url),await readFile(grants.path));
  const modals=[
    ["claude","Quick safety check: Is this a project you trust?\n1. No, exit\n2. Yes, I trust this folder\nEnter to confirm"],
    ["claude","Would you like to proceed?\n1. Yes, and auto-accept edits\n2. Yes, and manually approve edits\n3. No, keep planning"],
    ["claude","Would you like to proceed?\n1. No, exit"],
    ["codex","Hooks need review\n3. Continue without trusting\nenter confirm • esc skip"],
    ["codex","Folder access\nTrust this folder?\n1. Trust and continue\n2. Quit\nenter continue • esc quit"],
    ["cursor","MCP Server Approval Required"],
    ["claude","Do you want to proceed?"],
    ["claude","Authentication required"],
    ["cursor","Unknown dialog"],
  ].map(([provider,tail])=>({provider,tail,expected:describeBlockedModal(provider!,tail!)}));
  await writeFile(new URL("expected.json",import.meta.url),JSON.stringify({record,binding,declaration,modals,usage,nudges,failed},null,2)+"\n");
  await writeFile(new URL("journal.jsonl",import.meta.url),await readFile(join(state,"orchestration/worker-coordination-v1.jsonl")));
} finally {
  await rm(state,{recursive:true,force:true});
}
