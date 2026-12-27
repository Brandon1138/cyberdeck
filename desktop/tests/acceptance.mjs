// Real CLI, broker, embedded adapter and terminal subprocesses. No provider account.
import {fixture,until} from "./fixture.mjs";
import {spawn} from "node:child_process";
import {once} from "node:events";
import {createConnection} from "node:net";
import {readFileSync} from "node:fs";
import {createInterface} from "node:readline";
import assert from "node:assert/strict";
import {fileURLToPath} from "node:url";
import {setImmediate as tick} from "node:timers/promises";
import {createDesktopEngine} from "../../dist/src/cli/desktop.js";

// Script only the existing RPC client's observations. Keep the real Fleet
// feed, request validation, cursor handling and output path under test.
const id = "11111111-1111-4111-8111-111111111111";
const other = "22222222-2222-4222-8222-222222222222";
const time = "2026-01-01T00:00:00.000Z";
const row = {record:{id, createdAt:time, cwd:"/example", name:"Test", provider:"codex", model:"test",
  kind:"worker", executionState:"active", attachmentState:"detached", generation:1, sandbox:"read-only"},
  runtimePresence:"present", workerTruth:{state:"idle", canonicalTurns:1}};
const full = (thread = row) => ({kind:"full", version:"v1", snapshot:{currentLayout:"sessions", threads:[thread]}});
const prefs = {view:"history", replies:{[id]:{generation:1, canonicalTurns:1, seen:null, latest:"Reply"}}};
const select = (id, epoch) => ({kind:"select", id, epoch});
const submit = {kind:"submit", id, generation:1, message:"once"};
const read = {kind:"read", id, generation:1, turns:1};
const start = {kind:"start", cwd:"/example", provider:"codex", sandbox:"read-only", images:[], message:"new"};
const event = cursor => ({cursor, id:crypto.randomUUID(), sessionId:id, kind:"turn", source:"provider",
  occurredAt:time, text:JSON.stringify({...start, message:"data only"}), data:{transport:{untrusted:true}}});

function scenario() {
  const frames = [], calls = [];
  const engine = createDesktopEngine(packet => frames.push(packet));
  const send = command => engine.receive(JSON.stringify(command));
  const packets = kind => frames.filter(packet => packet.kind === kind);
  const requests = method => calls.filter(call => call.method === method).map(call => call.params);
  const replies = {
    "fleet.visit": () => prefs,
    "fleet.snapshot": () => full(),
    "thread.read": ({afterCursor}) => ({events:[], nextCursor:afterCursor}),
    "fleet.visit.set": () => ({saved:true}),
    "session.submit": () => ({submitted:true}),
    "session.startWithPrompt": () => ({id:other}),
  };
  let close, invalidate, retries = 0;
  function connect() {
    const listeners = new Set();
    let closed = false;
    close = () => {
      if (closed) return;
      closed = true;
      for (const listener of listeners) listener();
    };
    return engine.connect({
      fleetProjection:true,
      onClose(fn) {
        if (closed) fn();
        else listeners.add(fn);
        return () => listeners.delete(fn);
      },
      onFrame(fn) {
        invalidate = () => fn({type:"fleet-invalidated"});
        return () => {};
      },
      close,
      async request(method) { assert.match(method, /^fleet\.(un)?subscribe$/); },
      async requestWithDeadline(method, params) {
        calls.push({method, params});
        return replies[method](params);
      },
    }, () => retries++);
  }
  return {packets, requests, replies, send, connect, poll:engine.poll,
    close:() => close(), invalidate:() => invalidate(), retries:() => retries};
}

async function paging() {
  const s = scenario();
  try {
    await s.connect();
    const old = Promise.withResolvers();
    const item = event(101);
    const pages = [
      old.promise,
      {events:Array.from({length:100}, (_, i) => ({...event(i+1), kind:"output"})), nextCursor:100},
      {events:[item, {...item, cursor:102}], nextCursor:102},
    ];
    s.replies["thread.read"] = () => pages.shift();
    const first = s.send(select(id, 1));
    await s.send(select(other, 2));
    await s.send(select(id, 3));
    await s.send(select(other, 2));
    await s.send(select(id, 3));
    old.resolve({events:[event(1)], nextCursor:1});
    await first;
    await tick();
    const received = s.packets("page");
    assert.deepEqual(received.map(p => [p.epoch, p.more, p.events.length]), [[3,true,0],[3,false,1]]);
    assert.equal(received[1].events[0].text, item.text);
    assert.equal(received[1].events[0].transport, undefined);
    assert.deepEqual(s.requests("thread.read").map(p => [p.sessionId,p.afterCursor]), [[id,0],[id,0],[id,100]]);
    assert.equal(s.requests("session.startWithPrompt").length, 0);
    assert.equal(s.packets("result").length, 0);

    for (const invalid of [
      {events:[event(103), {...event(104), sessionId:other}], nextCursor:104},
      {events:[event(103), event(102)], nextCursor:102},
      {events:[event(103)], nextCursor:102},
      {events:[], nextCursor:500},
    ]) {
      s.replies["thread.read"] = () => invalid;
      await s.poll();
      assert.equal(s.requests("thread.read").at(-1).afterCursor, 102);
    }
    assert.ok(s.packets("historyError").length);
    assert.equal(s.packets("page").length, 2);
    s.replies["thread.read"] = () => ({events:[], nextCursor:102});
    await s.poll();
    assert.equal(s.packets("page").length, 3, "clear the error even on empty recovery");
    await s.send(select(null, 4));
    await s.send(select(id, 3));
    assert.equal(s.requests("thread.read").length, 8, "old select cannot undo deselection");
  } finally { s.close(); }
}

async function revalidation() {
  const s = scenario();
  try {
    await s.connect();
    await s.send(select(id, 1));
    const refresh = Promise.withResolvers();
    s.replies["fleet.snapshot"] = () => refresh.promise;
    const pending = s.send(submit);
    await s.send(select(null, 2));
    await s.send(select(id, 3));
    refresh.resolve(full());
    await pending;
    await s.send({...submit, epoch:1});
    await s.send({...submit, id:other});
    for (const changed of [
      {...row, runtimePresence:"unknown"},
      {...row, nativeAgent:{}},
      {...row, record:{...row.record, attachmentState:"controlled"}},
      {...row, record:{...row.record, generation:2}},
      {...row, record:{...row.record, executionState:"exited"}},
    ]) {
      s.replies["fleet.snapshot"] = () => full(changed);
      await s.send(submit);
    }
    s.replies["fleet.snapshot"] = () => { throw Error("preflight failed"); };
    await s.send(submit);
    assert.equal(s.requests("session.submit").length, 0);
    assert.equal(s.packets("result").length, 9);
    assert.ok(s.packets("result").every(p => p.message && p.unknown === false));

    s.replies["fleet.snapshot"] = () => full({...row, workerTruth:{state:"idle", canonicalTurns:2}});
    await s.send(read);
    s.replies["fleet.snapshot"] = () => full();
    const visit = Promise.withResolvers();
    s.replies["fleet.visit"] = () => visit.promise;
    const lateRead = s.send(read);
    await s.send(select(null, 4));
    await s.send(select(id, 5));
    visit.resolve(prefs);
    await lateRead;
    assert.equal(s.requests("fleet.visit.set").length, 0);
    await Promise.all([s.send(read), s.send(read)]);
    await s.send(read);
    const writes = s.requests("fleet.visit.set");
    assert.equal(writes.length, 1);
    assert.equal(writes[0].replies[id].seen, "Reply");
    assert.ok(!("view" in writes[0]));
    assert.equal(s.packets("fleet").at(-1).sessions[0].unread, false);
  } finally { s.close(); }
}

async function offline() {
  const s = scenario();
  try {
    const bootstrap = Promise.withResolvers();
    s.replies["fleet.visit"] = () => bootstrap.promise;
    const connecting = s.connect();
    s.close();
    bootstrap.resolve(prefs);
    await connecting;
    assert.equal(s.retries(), 1);
    assert.equal(s.packets("fleet").length, 0);
    assert.equal(s.requests("fleet.snapshot").length, 0);

    await s.connect();
    const connection = s.packets("fleet").at(-1).connection;
    s.replies["thread.read"] = () => ({events:[event(10)], nextCursor:10});
    await s.send(select(id, 1));
    const page = Promise.withResolvers(), marker = Promise.withResolvers();
    s.replies["thread.read"] = () => page.promise;
    s.replies["fleet.visit.set"] = () => marker.promise;
    const pendingPage = s.poll(), pendingMark = s.send(read);
    await tick();
    assert.equal(s.requests("fleet.visit.set").length, 1);
    s.replies["fleet.snapshot"] = () => { throw Error("refresh failed"); };
    s.invalidate();
    await until("stale Fleet", () => s.packets("offline").some(p => p.message.includes("refresh failed")));
    await s.send(submit);
    await s.send(start);
    assert.equal(s.requests("session.submit").length, 0);
    assert.equal(s.requests("session.startWithPrompt").length, 0);
    marker.resolve({saved:true});
    await pendingMark;
    assert.equal(s.packets("fleet").length, 1, "late acknowledgement must not restore online state");

    s.replies["fleet.snapshot"] = () => full();
    s.replies["thread.read"] = ({afterCursor}) => ({events:[], nextCursor:afterCursor});
    s.invalidate();
    await until("confirmed recovery", () => s.packets("fleet").length > 1);
    assert.notEqual(s.packets("fleet").at(-1).connection, connection);
    page.resolve({events:[event(11)], nextCursor:11});
    await pendingPage;
    await s.poll();
    assert.equal(s.requests("thread.read").at(-1).afterCursor, 10);
    assert.equal(s.packets("page").length, 1);
    await s.send({...submit, connection});
    assert.equal(s.requests("session.submit").length, 0, "queued stale write");

    const preflight = Promise.withResolvers();
    s.replies["fleet.snapshot"] = () => preflight.promise;
    const waiting = s.send(submit);
    s.close();
    s.replies["fleet.snapshot"] = () => full();
    await s.connect();
    preflight.resolve(full());
    await waiting;
    assert.equal(s.requests("session.submit").length, 0, "no dispatch from a retired connection");
    assert.equal(s.packets("result").at(-1).unknown, false);
    assert.equal(s.requests("thread.read").at(-1).afterCursor, 10, "reconnect resumes the committed cursor");
  } finally { s.close(); }
}

async function delivery() {
  const s = scenario();
  try {
    await s.connect();
    await s.send(select(id, 1));
    const ack = Promise.withResolvers();
    s.replies["session.submit"] = () => ack.promise;
    const pending = s.send(submit);
    await tick();
    await s.send(submit);
    await s.send(start);
    await s.send({...submit, message:""});
    await s.send({kind:"shell"});
    assert.equal(s.packets("result").length, 0, "only the pending mutation owns its result");
    assert.deepEqual(s.requests("session.submit"), [{sessionId:id, expectedGeneration:1, readyMessage:"once"}]);
    s.close();
    ack.reject(Error("lost acknowledgement"));
    await pending;
    assert.equal(s.packets("result").length, 1);
    assert.equal(s.packets("result")[0].unknown, true);
    assert.equal(s.retries(), 1);
    await s.connect();
    await s.poll();
    assert.equal(s.requests("session.submit").length, 1);
    assert.equal(s.requests("session.startWithPrompt").length, 0);
    s.replies["session.submit"] = () => ({submitted:false});
    await s.send({...submit, message:"unconfirmed"});
    assert.equal(s.packets("result").at(-1).unknown, true);
    await s.send(select(null, 2));
    const launch = Promise.withResolvers();
    s.replies["session.startWithPrompt"] = () => launch.promise;
    const launching = s.send(start);
    await s.send(start);
    launch.resolve({});
    await launching;
    assert.equal(s.packets("result").length, 3);
    assert.equal(s.packets("result").at(-1).unknown, true);
    s.close();
    await s.connect();
    assert.equal(s.requests("session.startWithPrompt").length, 1);
  } finally { s.close(); }
}

for (const test of [paging, revalidation, offline, delivery]) {
  await test();
  console.log("PASS desktop engine", test.name);
}
// After the ordinary CLI build, run just the in-memory cases without a broker.
if (process.argv.includes("--engine-only")) process.exit(0);

const f=await fixture();
const clients=new Set();
let controller;
function connect() {
  const bundle=fileURLToPath(new URL("../target/Cyberdeck Desktop.app/Contents/Resources/",import.meta.url));
  const child=spawn(bundle+"node",[bundle+"adapter.mjs"],{cwd:f.root,env:f.env,stdio:["pipe","pipe","inherit"]});
  clients.add(child);
  const closed=once(child,"exit");
  const frames=[];
  createInterface({input:child.stdout}).on("line",s=>{const frame=JSON.parse(s); frames.push(frame);});
  function send(...commands){child.stdin.write(commands.map(c=>JSON.stringify(c)).join("\n")+"\n");}
  const expect=(label,predicate)=>until(label,()=>{
    if(child.exitCode!==null)throw Error("Adapter exited unexpectedly");
    const error=frames.find(r=>r.kind==="historyError"||r.kind==="offline");
    if(error) throw Error(error.message);
    return frames.find(predicate);
  },48000);
  const reply=(text)=>expect("reply "+text,r=>r.kind==="page" && r.events.some(e=>e.kind==="turn"&&e.text.includes(text)));
  const submit=(message,generation=1)=>send({kind:"submit",id:f.id,generation,message});
  const fleet=()=>frames.findLast(r=>r.kind==="fleet")?.sessions;
  return {frames,send,submit,reply,fleet,expect,close:async()=>{child.stdin.end();await closed;clients.delete(child);}};
}
try{
  const c=connect();
  const first=await c.expect("initial fleet",r=>r.kind==="fleet");
  assert.deepEqual(new Set(first.sessions.map(s=>s.id)),new Set([f.id,f.worker]));
  assert.equal(first.sessions.find(s=>s.id===f.id).generation,1);
  assert.equal(c.frames[0].socket,f.socket);
  assert.ok(Number.isSafeInteger(first.connection) && first.connection > 0);
  c.send({kind:"select",id:f.id,epoch:1});
  await c.reply("sample project");
  console.log("PASS CLI start, delegate and send visible in Desktop");
  c.send({kind:"select",id:f.worker,epoch:2});
  c.send({kind:"select",id:f.id,epoch:3});
  const restored=await c.expect("return to conversation",r=>r.kind==="page"&&r.epoch===3&&r.events.some(e=>e.kind==="turn"));
  assert.equal(restored.id,f.id);
  assert.equal(restored.events.filter(e=>e.kind==="turn"&&e.text.includes("sample project")).length,1);
  assert.ok(!restored.events.some(e=>e.kind==="output"));
  console.log("PASS rapid session changes preserve semantic history");
  c.submit("reject stale generation",2);
  assert.ok((await c.expect("stale refusal",r=>r.kind==="result")).message);
  controller=createConnection(f.socket);
  await once(controller,"connect");
  controller.write(JSON.stringify({type:"request",id:10,method:"session.attach",params:{sessionId:f.id,cols:100,rows:30}})+"\n");
  controller.resume();
  await until("control attachment",()=>c.fleet()?.find(s=>s.id===f.id)?.controlled);
  c.submit("reject controlled session");
  await until("control refusal",()=>c.frames.filter(r=>r.kind==="result"&&r.message).length===2);
  assert.equal(readFileSync(f.at("inbox"),"utf8").includes("reject"),false);
  controller.destroy();
  await until("control released",()=>c.fleet()?.find(s=>s.id===f.id)?.controlled===false);
  console.log("PASS generation and controller checks, no stray writes");
  const command = {kind:"submit", id:f.id, generation:1, epoch:3, connection:first.connection,
    message:"first desktop message"};
  c.send(select(f.worker, 2), command, command);
  await c.reply("first desktop message");
  f.cli("send","--when-ready","1",f.id,"back to CLI");
  await c.reply("back to CLI");
  const inbox = readFileSync(f.at("inbox"),"utf8").trim().split("\n").map(line=>JSON.parse(line));
  assert.equal(inbox.filter(entry=>entry.text===command.message).length,1);
  assert.equal(c.frames.filter(r=>r.kind==="result"&&r.id===f.id).length,1);
  assert.equal(c.frames.filter(r=>r.kind==="result"&&r.message).length,2);
  console.log("PASS stale selection ignored, duplicate suppressed, Desktop to CLI turnaround");
  const approval="Adapter check needs operator approval";
  f.cli("send","--when-ready","1",f.id,approval);
  await until("provider prompt",()=>c.fleet()?.find(s=>s.id===f.id)?.status==="Needs you");
  c.send({...command, message:"reject input at provider prompt"});
  await until("prompt refusal",()=>c.frames.filter(r=>r.kind==="result"&&r.message).length===3);
  const rejected=c.frames.findLast(r=>r.kind==="result");
  assert.equal(rejected.unknown,false);
  assert.match(rejected.message,/Review it before sending/);
  assert.ok(!f.inbox().some(e=>e.prompt || e.text.includes("reject input")));
  f.approve();
  await c.reply(approval);
  assert.ok(!f.inbox().some(e=>e.prompt || e.text.includes("reject input")));
  console.log("PASS packaged adapter refuses a send at a pending provider prompt");
  f.cli("send","--when-ready","1",f.worker,"slow worker task");
  await until("worker active",()=>c.fleet()?.find(s=>s.id===f.worker)?.status==="Working",20000);
  console.log("PASS delegated worker working in Fleet");
  c.submit("slow task while closed");
  await until("submitted",()=>c.frames.filter(r=>r.kind==="result"&&r.id).length===2);
  await c.close();
  assert.ok((await f.rpc("session.list")).some(s=>s.id===f.id && s.executionState==="active"));
  assert.ok(!(await f.rpc("thread.read",{sessionId:f.id})).events.some(e=>e.kind==="turn"&&e.text.includes("while closed")));
  f.release();
  await until("completion with Desktop closed",async()=>(await f.rpc("thread.read",{sessionId:f.id})).events.some(e=>e.kind==="turn"&&e.text.includes("while closed")));
  const reopened=connect();
  await reopened.expect("reconnect",r=>r.kind==="fleet");
  reopened.send({kind:"select",id:f.id,epoch:1});
  await reopened.reply("while closed");
  await reopened.reply("sample project");
  assert.equal(readFileSync(f.at("inbox"),"utf8").split("while closed").length,2);
  console.log("PASS closed client, work continued, history recovered exactly once");
  reopened.send({kind:"start",cwd:f.cwd,provider:"codex",model:"gpt-5.6-sol",effort:"high",sandbox:"read-only",message:"New from Desktop",images:[]});
  const result=await reopened.expect("new session",r=>r.kind==="result");
  assert.ok(result.id,result.message);
  assert.ok(JSON.parse(f.cli("list","--json")).some(s=>s.id===result.id));
  console.log("PASS new desktop session visible in CLI");
  const codex=reopened.frames[0].providers.find(p=>p.id==="codex");
  assert.ok(codex.readOnly && codex.readApproval && codex.approval);
  const claude=reopened.frames[0].providers.find(p=>p.id==="claude");
  assert.equal(claude.readOnly,false);
  assert.equal(claude.readApproval,undefined);
  assert.equal(claude.images,false);
  reopened.send({kind:"start",cwd:f.cwd,provider:"claude",sandbox:"read-only",message:"reject unsupported launch",images:[]});
  const refusal=await reopened.expect("CLI permission refusal",r=>r.kind==="result"&&r.message);
  assert.match(refusal.message,/cannot enforce read-only/);
  assert.equal(JSON.parse(f.cli("list","--json")).length,3);
  console.log("PASS shared provider policy rejects unsupported read-only launch");
  await reopened.close();
}finally{
  controller?.destroy();
  for(const client of clients)client.stdin.end();
  await f.close();
}
