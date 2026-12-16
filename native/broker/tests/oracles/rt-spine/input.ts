// From repo root: node --import tsx native/broker/tests/oracles/rt-spine/input.ts
import {writeFileSync} from "node:fs";
import {DeliveryHoldReasonSchema,DELIVERY_HOLD_DETAIL,deliveryHoldFailed} from "../../../../../src/domain/worker-truth.js";
import {ModalKindSchema,modalAnswerKeySequence} from "../../../../../src/domain/modal-descriptor.js";
import {workerDeliveryHold} from "../../../../../src/orchestration/session/worker-delivery-hold.js";
import {normalizedHead,composerHoldsMessage} from "../../../../../src/orchestration/session/worker-submit-verification.js";
import {advanceRendered,restoreRenderedInstructions,settleRetiredInstruction} from "../../../../../src/orchestration/session/worker-input-retirement.js";
import type {RenderedInstruction} from "../../../../../src/orchestration/session/worker-turn-state.js";

const fields = {active:true,modal:false,occupied:false,launch:false,rendered:false,
  retiring:false,retirementFailed:false,deferred:0,captured:0,nativeRefused:false,nativeAvailable:false,
  activity:"unknown" as const,observedWorking:false,starting:false};
const gates=[];
for (let n=0;n<128;n++){
  const gate={...fields,active:!(n&1),modal:!!(n&2),occupied:!!(n&4),launch:!!(n&8),rendered:!!(n&16),
    retiring:!!(n&32),retirementFailed:!!(n&64)};
  gates.push(workerDeliveryHold(gate)??null);
}
const keys=[];
for (const provider of ["codex","claude","antigravity","cursor"]){
  for(const kind of ModalKindSchema.options){
    for(const answer of ["trust","exit","decline","ask-every-time","continue-without-hooks","continue-without-permissions","proceed-auto","proceed-manual","keep-planning","approve","deny","dismiss","trust-hooks","raw"]){
      const data=modalAnswerKeySequence(provider,kind,answer);
      if (data) keys.push([provider,kind,answer,data.toString("hex")]);
    }
  }
}
const target={instructionId:"first",expectedTurn:2,renderedAt:"2026-01-01T00:00:00.000Z"};
const transitions=[];
for(const state of ["rendered","submitted","acknowledged"] as const){
  for(const step of ["completed","cancelled","submitted","acknowledged","undelivered","abandon"] as const){
    const entry:RenderedInstruction={...target,state};
    const got:string[]=[];
    const notify=(update:{state:string})=>got.push(update.state);
    const entries=step==="abandon"?settleRetiredInstruction("id",[entry],2,true,undefined,notify)
      :advanceRendered("id",[entry],step,2,notify);
    transitions.push({state,step,got,remaining:entries.length});
  }
}
const restored=restoreRenderedInstructions("id",[],{completedTurns:1,canonicalTurns:1,turns:[],instructionTargets:[target]},()=>{});
const messages=["","Standby.","   Standby.\n React now.","A".repeat(201),"first  ".repeat(20)];
const matching=messages.flatMap(message=>["","Standby.","Stand","Standby. React now.","[Pasted text +20 lines]","user draft"].map(content=>{
  const head=normalizedHead(message);
  const matches=composerHoldsMessage(normalizedHead(content),{...target,state:"rendered",messageHead:head,messageLength:message.length});
  return {message,content,head,matches};
}));
const details=DeliveryHoldReasonSchema.options.map(reason=>[reason,DELIVERY_HOLD_DETAIL[reason],deliveryHoldFailed(reason)]);
writeFileSync(new URL("input.json",import.meta.url),JSON.stringify({gates,keys,details,transitions,restored,matching})+"\n");
