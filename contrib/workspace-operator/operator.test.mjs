import assert from "node:assert/strict";
import { randomBytes, randomUUID } from "node:crypto";
import { once } from "node:events";
import { mkdtemp, rm } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { test } from "node:test";
import { createQueue, createRunner } from "./operator.mjs";

async function setup(t, overrides={}) {
  const root=await mkdtemp(join(tmpdir(),"cd-operator-"));
  const k=()=>randomBytes(32).toString("hex");
  const dispatcherToken=k(),macToken=k(),actorId=randomUUID(),sessionId=randomUUID(),id=randomUUID(),receiptDb=join(root,"receipts.db");
  const waitId=randomUUID(), calls=[];
  const server=createQueue({dbPath:join(root,"queue.db"),dispatcherToken,macToken}).listen(0,"127.0.0.1");
  await once(server,"listening");
  let reads=0; let launched;
  const rpc=async(method,params)=>{
    calls.push({method,params});
    if(method==="agent.actor.describe") return {actorSessionId:actorId,familyHolderSessionId:actorId,bound:true,executionState:"active",
      scope:overrides.fleet?{kind:"fleet"}:{kind:"workspace",cwd:root},familyKey:"workspace:"+root,capabilities:["worker.start"]};
    if(method==="agent.worker.startMany"){
      if(overrides.lost)throw Error("transport lost");
      launched=params.workers[0];
      return [{ok:true,sessionId,provider:"codex",completionTarget:1,
        ...(overrides.omitSelection?{}:{model:launched.model,effort:overrides.actualEffort??launched.effort})}];
    }
    if(method==="session.list") return [{...launched,id:sessionId,kind:"worker",parentSessionId:actorId,
      executionState:overrides.terminalAfterWait?"cancelled":"active"}];
    if(method==="agent.worker.wait"){
      if(overrides.waitResume&&!reads++)return {wait:{state:"incomplete",resume:{waitId}},results:[]};
      if(overrides.waitResume)assert.equal(params.waitId,waitId);
      return {wait:{state:overrides.intervention?"intervention-required":"settled"},results:[{
        sessionId,provider:"codex",status:"completed",completedTurns:1,text:"One missing test.",...overrides.snap
      }]};
    }
    assert.fail("Unexpected method "+method);
  };
  const make=()=>createRunner({receiptDb,actorId,root,rpc});
  const runner=make();
  t.after(async()=>{runner.close();await new Promise(r=>server.close(r));await rm(root,{recursive:true,force:true});});
  const api=(path,body,mac=false)=>fetch("http://127.0.0.1:"+server.address().port+path,{
    method:body===undefined?"GET":"POST",headers:{authorization:"Bearer "+(mac?macToken:dispatcherToken),"content-type":"application/json"},
    body:body===undefined?undefined:JSON.stringify(body)
  });
  const observe=async(sessionId)=>assert.equal((await api("/mac/observe",{id,sessionId},true)).status,200);
  return {api,make,runner,observe,id,sessionId,calls};
}

test("operator dispatch, Mac claim, scoped Codex action and correlated result",async t=>{
  const f=await setup(t),brief="Review the composer tests and report a gap.";
  const address = (await f.api("/healthz")).url;
  const health = await fetch(address);
  assert.deepEqual(await health.json(), { ok: true });
  assert.equal((await fetch(new URL("/jobs/" + f.id, address))).status, 401);
  assert.equal((await f.api("/jobs",{id:f.id,brief},true)).status,401);
  assert.equal((await f.api("/jobs",{id:f.id,brief,root:"/"})).status,400);
  assert.equal((await f.api("/jobs",{id:f.id,brief})).status,201);
  assert.equal((await f.api("/jobs",{id:f.id,brief})).status,200);
  assert.equal((await f.api("/jobs",{id:f.id,brief:"different"})).status,409);
  assert.equal((await f.api("/jobs",{id:randomUUID(),brief})).status,409);
  assert.equal((await f.api("/mac/next",{})).status,401);
  const {job}=await (await f.api("/mac/next",{},true)).json();
  const result=await f.runner.run(job,f.observe);
  assert.deepEqual(result,{status:"completed",text:"One missing test."});
  assert.equal((await f.api("/mac/finish",{id:f.id,result},true)).status,200);
  assert.deepEqual(await (await f.api("/jobs/"+f.id)).json(),{id:f.id,state:"finished",sessionId:f.sessionId,result});
  const action=f.calls[1].params.workers;
  assert.equal(action.length,1);
  assert.equal(action[0].sandbox,"read-only");
  assert.equal(action[0].approvalMode,"prompt");
  assert.equal(action[0].budget.allocation.amount,180000);
});

test("incomplete wait resumes the same target from disk without starting another worker",async t=>{
  const f=await setup(t,{waitResume:true}),job={id:f.id,brief:"Read one test."};
  await f.api("/jobs",job);await f.api("/mac/next",{},true);
  assert.equal(await f.runner.run(job,f.observe),null);
  const restarted=f.make();
  try { assert.equal((await restarted.run(job,f.observe)).status,"completed"); } finally { restarted.close(); }
  assert.equal(f.calls.filter(x=>x.method==="agent.worker.startMany").length,1);
});

test("a missing launch reply blocks later work and never resends",async t=>{
  const f=await setup(t,{lost:true}),job={id:f.id,brief:"Read one test."};
  await f.api("/jobs",job);await f.api("/mac/next",{},true);
  const a=await f.runner.run(job,f.observe),restarted=f.make();
  try { assert.deepEqual(await restarted.run(job,f.observe),a); } finally { restarted.close(); }
  assert.deepEqual(a,{status:"unknown",text:""});
  await f.api("/mac/finish",{id:f.id,result:a},true);
  assert.equal((await f.api("/jobs",{...job,id:randomUUID()})).status,409);
  assert.equal(f.calls.filter(x=>x.method==="agent.worker.startMany").length,1);
});

test("fleet actor and blocked approval never launch extra work",async t=>{
  const f=await setup(t,{fleet:true}),job={id:f.id,brief:"Read one test."};
  assert.equal((await f.runner.run(job,f.observe)).status,"rejected");
  assert.equal(f.calls.length,1);
  const other=await setup(t,{intervention:true}),j={id:other.id,brief:job.brief};
  await other.api("/jobs",j);await other.api("/mac/next",{},true);
  assert.equal(await other.runner.run(j,other.observe),null);
  assert.deepEqual(other.calls.map(x=>x.method),["agent.actor.describe","agent.worker.startMany","agent.worker.wait","session.list"]);
});


test("forward exact Codex selection; a different broker effort does not count as success",async t=>{
  const selected={provider:"codex",model:"gpt-6.3-astra",effort:"medium"};
  for (const [actualEffort,status] of [["medium","completed"],["low","unknown"]]) {
    const f=await setup(t,{actualEffort});
    const result=await f.runner.run({id:f.id,brief:"Review a test",selection:selected},async()=>{});
    assert.equal(result.status,status);
    const sent=f.calls.find(c=>c.method==="agent.worker.startMany").params.workers[0];
    assert.deepEqual({provider:sent.provider,model:sent.model,effort:sent.effort},selected);
    assert.equal(f.calls.some(c=>c.method==="agent.worker.wait"),status==="completed");
  }
});


test("omitted start metadata is corroborated by the exact worker record",async t=>{
  const f=await setup(t,{omitSelection:true});
  const result=await f.runner.run({id:f.id,brief:"Review a test",selection:{provider:"codex",model:"gpt-6.3-astra",effort:"medium"}},async()=>{});
  assert.equal(result.status,"completed");
  assert.ok(f.calls.some(x=>x.method==="session.list"));
});

test("reconcile a known stopped session without any replacement launch",async t=>{
  const f=await setup(t,{actualEffort:"low",terminalAfterWait:true,intervention:true});
  const job={id:f.id,brief:"Review a test",selection:{provider:"codex",model:"gpt-6.3-astra",effort:"medium"}};
  assert.equal((await f.runner.run(job,async()=>{})).status,"unknown");
  const second=await f.runner.run({...job,sessionId:f.sessionId},async()=>{},{reconcile:true});
  assert.equal(second.status,"stopped");
  assert.equal(f.calls.filter(x=>x.method==="agent.worker.startMany").length,1);
});
