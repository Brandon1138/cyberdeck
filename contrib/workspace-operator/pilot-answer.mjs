// Local, one-way reply port for providers whose working directory is read-only.
// Only an explicit answer closes a request. A verified AGY stop can flag
// an outstanding delivery for one bounded follow-up in the relay.
import { createConnection, createServer } from "node:net";
import { createHmac } from "node:crypto";
import { lstatSync, chmodSync, unlinkSync, writeFileSync } from "node:fs";
import { join } from "node:path";
import { pathToFileURL } from "node:url";
import { reply, uuid } from "./pilot-core.mjs";

export const replyKey = (identity,id) => createHmac("sha256",identity).update("reply:"+id).digest("hex");

export function acceptAnswer({settings,ledger,requestId},packet) {
  const {id,key,text}=packet;
  if (requestId && requestId!==id) throw new Error("Wrong request");
  if (typeof id!=="string" || !uuid.test(id) || key!==replyKey(settings.identity,id) ||
      Object.keys(packet).sort().join(",")!=="id,key,text") throw new Error("Unmatched reply");
  const entry=ledger.get(id);
  const target=entry?.command.target && ledger.session(entry.command.target);
  if (!target?.sessionId || target.owner!==settings.identity || target.sandbox!=="read-only" ||
      !entry.events.some(e=>e.packet.status==="sending")) throw new Error("No matching send");
  reply(ledger,id,"reply",text);
}

export async function listenForAnswers(root,context) {
  const path=join(root,context.requestId ? portName(context.requestId) : "answer.sock");
  if (Buffer.byteLength(path)>100) throw new Error("Shorter state path required for local socket");
  // The caller holds the separate exclusive relay lock.
  const prior=lstatSync(path,{throwIfNoEntry:false});
  if (prior) {
    if (!prior.isSocket() || prior.uid!==process.getuid() || (context.requestId && !context.restore))
      throw new Error("Invalid local socket");
    unlinkSync(path);
  }
  const server=createServer({allowHalfOpen:true},socket=>{
    let body="";
    socket.setEncoding("utf8");
    socket.setTimeout(5000,()=>socket.destroy());
    socket.on("error",()=>socket.destroy());
    socket.on("data",chunk=>{body+=chunk;if(body.length>13500)socket.destroy()});
    socket.on("end",async()=>{
      if (socket.destroyed) return;
      try {
        const packet=JSON.parse(body);
        if (context.confirm) {
          if (packet.id!==context.requestId || packet.key!==replyKey(context.settings.identity,packet.id))
            throw new Error("Unverified reply target");
          // Retain the five-second ingress limit. Only a complete, keyed
          // request may wait for the broker's 20-second identity lookup.
          socket.setTimeout(22000);
          if (!await context.confirm(packet.id)) throw new Error("Unverified reply target");
        }
        if (socket.destroyed) return;
        if (context.requestId && context.confirm && context.finished &&
            Object.keys(packet).sort().join(",")==="finished,id,key") {
          context.finished(packet.id,packet.finished);
        } else acceptAnswer(context,packet);
        socket.end("queued");
      }
      catch { socket.end("refused"); }
    });
  });
  server.maxConnections=8;
  await new Promise((resolve,reject)=>{
    server.once("error",reject);
    server.listen(path,resolve);
  });
  chmodSync(path,0o600);
  return server;
}

export async function postAnswer(path,id,key,text) {
  return new Promise((resolve,reject)=>{
    const socket=createConnection(path);
    let response="";
    socket.setTimeout(25000,()=>socket.destroy(new Error("Timeout")));
    socket.on("error",reject);
    socket.on("connect",()=>socket.end(JSON.stringify({id,key,text})));
    socket.on("data",chunk=>{response+=chunk});
    socket.on("end",()=>response==="queued"?resolve():reject(new Error("Refused")));
  });
}

// A read-only provider needs only its existing workspace and Node's built-in
// socket client. It never has to read the relay installation or state directory.
const portName=id=>".r"+id.slice(0,8);
export const supportsWorkspaceReply=(cwd,id)=>Buffer.byteLength(join(cwd,portName(id)))<=100;
const helperName=id=>"501-reply-"+id.slice(0,8)+".mjs";
const marker=".501-reply-v1";
export function enableReplyTool(cwd) {
  writeFileSync(join(cwd,marker),"",{flag:"wx",mode:0o400});
}
export function workspaceAnswers(context) {
  const ports=new Map();
  async function prepare(cwd,id,restore=false,required=false) {
    if (!uuid.test(id)) throw new Error("Invalid request");
    const flag=lstatSync(join(cwd,marker),{throwIfNoEntry:false});
    const mcp=flag?.isFile() && flag.nlink===1 && flag.size===0 &&
      flag.uid===process.getuid() && !(flag.mode&0o077);
    if ((required || flag) && !mcp) throw new Error("Missing or invalid reply tool");
    const file=join(cwd,mcp?".501-"+id+".key":helperName(id));
    if (restore) {
      if (ports.has(id) || !lstatSync(file,{throwIfNoEntry:false})?.isFile()) return;
    } else if (mcp) {
      writeFileSync(file,replyKey(context.settings.identity,id),{flag:"wx",mode:0o400});
    } else {
      const args=[portName(id),id,replyKey(context.settings.identity,id)].map(s=>JSON.stringify(s)).join(",");
      const source=[
        'import {createConnection} from "node:net";',
        postAnswer.toString(),
        'if (process.argv.length!==3) throw new Error("Provide one quoted answer");',
        'await postAnswer('+args+',process.argv[2]).catch(e=>{console.error("501 reply failed",e.code??"refused");process.exit(1)});',
        'console.log("queued");',
      ].join("\n");
      writeFileSync(file,source,{flag:"wx",mode:0o400});
    }
    ports.set(id,await listenForAnswers(cwd,{...context,requestId:id,restore}));
    return mcp ? "reply_to_501" : "node ./"+helperName(id);
  }
  function closeFinished(pending=new Set()) {
    for (const [id,server] of ports) {
      if (pending.has(id)) continue;
      server.close();
      ports.delete(id);
    }
  }
  return {prepare,closeFinished};
}

if (process.argv[1] && pathToFileURL(process.argv[1]).href===import.meta.url) {
  const [path,id,key,text]=process.argv.slice(2);
  if (process.argv.length!==6 || !text) process.exitCode=1;
  else postAnswer(path,id,key,text).then(()=>console.log("queued"),()=>{
    console.error("Reply unavailable"); process.exitCode=1;
  });
}
