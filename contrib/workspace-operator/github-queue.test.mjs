import assert from "node:assert/strict";
import { randomUUID } from "node:crypto";
import { mkdtemp, rm } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { test } from "node:test";
import { createPump, githubClient, readJob } from "./github-queue.mjs";

const now = Date.parse("2026-12-18T13:38:00Z");
const writer=42;
const build=()=> {
  const id=randomUUID();
  return {number:3,state:"open",title:"501 workspace job "+id,user:{id:writer},
    created_at:new Date(now).toISOString(),
    body:JSON.stringify({kind:"cyberdeck-job-v2",id,selection:{provider:"codex",model:"gpt-6.3-astra",effort:"medium"},brief:"Review a test",expiresAt:new Date(now+60000).toISOString()})};
};
async function asPump(t,f) {
  const root=await mkdtemp(join(tmpdir(),"gh-cd-"));
  const transportDb=join(root,"queue.db");
  let pump=createPump({transportDb,dispatcherId:writer,clock:()=>now,...f});
  t.after(async()=>{ pump.close(); await rm(root,{recursive:true,force:true}); });
  return {poll:()=>pump.poll(),restart:()=>{pump.close();pump=createPump({transportDb,dispatcherId:writer,clock:()=>now,...f})}};
}

test("only exact unexpired approved-account issue envelopes are jobs",()=>{
  const issue=build();
  assert.equal(readJob(issue,writer,now).selection.effort,"medium");
  const parsed=JSON.parse(issue.body);
  assert.equal(readJob({...issue,body:JSON.stringify({...parsed,selection:undefined})},writer,now),null);
  assert.equal(readJob({...issue,body:JSON.stringify({...parsed,selection:{...parsed.selection,provider:"cursor"}})},writer,now),null);
  assert.equal(readJob({...issue,user:{id:7}},writer,now),null);
  assert.equal(readJob({...issue,pull_request:{}},writer,now),null);
  assert.equal(readJob({...issue,body:issue.body.slice(0,-1)+',"cwd":"/"}'},writer,now),null);
  assert.equal(readJob(issue,writer,now+60000),null);
});

test("private metadata must match before a result is published; replay does not duplicate the comment",async()=>{
  const calls=[],notes=[];
  let privateRepo=true;
  const api=githubClient({repo:"owner/queue",repoId:12,token:"unused-fixture-token-0123456789",
    fetcher:async(url,opt)=>{
      const p=new URL(url).pathname,m=opt.method;
      calls.push([m,p]);
      const reply=x=>new Response(JSON.stringify(x));
      if(p==="/repos/owner/queue")return reply({id:12,private:privateRepo,visibility:privateRepo?"private":"public",archived:false,has_issues:true,full_name:"owner/queue"});
      if(p==="/user")return reply({id:77});
      if(p.endsWith("/comments")&&m==="POST"){notes.push({user:{id:77},body:JSON.parse(opt.body).body});return reply({id:1});}
      if(p.endsWith("/comments"))return reply(notes);
      if(m==="PATCH")return reply({state:"closed"});
      throw Error(p);
    }});
  const packet={id:randomUUID(),status:"completed",text:"untrusted @mention <script> `"};
  await api.publish(3,packet);
  await api.publish(3,packet);
  assert.equal(notes.length,1);
  assert.ok(!notes[0].body.includes("@mention")&&!notes[0].body.includes("<script>"));
  privateRepo=false;
  await assert.rejects(()=>api.publish(3,packet),/not the selected writable private repository/);
  assert.equal(calls.filter(([m])=>m==="POST").length,1);
});

test("lost result post retries the saved packet, never the Codex job",async t=>{
  const issue=build(),sessionId=randomUUID();let runs=0,posts=0;
  const p=await asPump(t,{api:{assertPrivate:async()=>{},list:async()=>[issue],publish:async(number,packet)=>{
    assert.equal(number,issue.number);assert.equal(packet.sessionId,sessionId);
    if(++posts===1)throw Error("transport lost");
  }},runner:{run:async(job,observe)=>{runs++;await observe(sessionId);return {status:"completed",text:"done"};}}});
  await assert.rejects(()=>p.poll(),/transport lost/);
  p.restart();
  assert.equal(await p.poll(),"finished");
  assert.equal(await p.poll(),"idle");
  assert.equal(runs,1);
});

test("unknown execution keeps subsequent issues paused across restart",async t=>{
  const second=build();second.number=4;
  let runs=0;
  const p=await asPump(t,{api:{assertPrivate:async()=>{},list:async()=>[build(),second],publish:async()=>{}},
    runner:{run:async(_j,_o,opts)=>{if(opts?.reconcile)return null;runs++;return {status:"unknown",text:""};}}});
  assert.equal(await p.poll(),"paused");
  p.restart();assert.equal(await p.poll(),"paused");
  assert.equal(runs,1);
});


test("the paused issue gets a reconciled result and closes without a new launch",async t=>{
  const issue=build(),sessionId=randomUUID(),published=[];
  let launches=0;
  const p=await asPump(t,{api:{assertPrivate:async()=>{},list:async()=>[issue],publish:async(number,packet)=>{
    assert.equal(number,issue.number);published.push(packet.status);
  }},runner:{run:async(job,observe,options)=>{
    if(options?.reconcile){assert.equal(job.sessionId,sessionId);await observe(sessionId);return {status:"stopped",text:""};}
    launches++;await observe(sessionId);return {status:"unknown",text:""};
  }}});
  assert.equal(await p.poll(),"paused");p.restart();
  assert.equal(await p.poll(),"finished");assert.equal(await p.poll(),"idle");
  assert.deepEqual(published,["unknown","stopped"]);assert.equal(launches,1);
});
