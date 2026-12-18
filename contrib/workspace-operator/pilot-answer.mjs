// Local, one-way reply port for providers whose working directory is read-only.
// Accept only the explicit answer for an already-sent request, never a command.
import { createConnection, createServer } from "node:net";
import { createHmac } from "node:crypto";
import { lstatSync, chmodSync, unlinkSync } from "node:fs";
import { join } from "node:path";
import { pathToFileURL } from "node:url";
import { reply, uuid } from "./pilot-core.mjs";

export const replyKey = (identity,id) => createHmac("sha256",identity).update("reply:"+id).digest("hex");

export function acceptAnswer({settings,ledger},packet) {
  const {id,key,text}=packet;
  if (typeof id!=="string" || !uuid.test(id) || key!==replyKey(settings.identity,id) ||
      Object.keys(packet).sort().join(",")!=="id,key,text") throw new Error("Unmatched reply");
  const entry=ledger.get(id);
  const target=entry?.command.target && ledger.session(entry.command.target);
  if (!target?.sessionId || target.owner!==settings.identity || target.sandbox!=="read-only" ||
      !entry.events.some(e=>e.packet.status==="sending")) throw new Error("No matching send");
  reply(ledger,id,"reply",text);
}

export async function listenForAnswers(root,context) {
  const path=join(root,"answer.sock");
  if (Buffer.byteLength(path)>100) throw new Error("Shorter state path required for local socket");
  // The caller holds the separate exclusive relay lock.
  const prior=lstatSync(path,{throwIfNoEntry:false});
  if (prior) {
    if (!prior.isSocket() || prior.uid!==process.getuid()) throw new Error("Invalid local socket");
    unlinkSync(path);
  }
  const server=createServer({allowHalfOpen:true},socket=>{
    let body="";
    socket.setEncoding("utf8");
    socket.setTimeout(5000,()=>socket.destroy());
    socket.on("error",()=>socket.destroy());
    socket.on("data",chunk=>{body+=chunk;if(body.length>13500)socket.destroy()});
    socket.on("end",()=>{
      if (socket.destroyed) return;
      try { acceptAnswer(context,JSON.parse(body)); socket.end("queued"); }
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
    socket.setTimeout(5000,()=>socket.destroy(new Error("Timeout")));
    socket.on("error",reject);
    socket.on("connect",()=>socket.end(JSON.stringify({id,key,text})));
    socket.on("data",chunk=>{response+=chunk});
    socket.on("end",()=>response==="queued"?resolve():reject(new Error("Refused")));
  });
}

if (process.argv[1] && pathToFileURL(process.argv[1]).href===import.meta.url) {
  const [path,id,key,text]=process.argv.slice(2);
  if (process.argv.length!==6 || !text) process.exitCode=1;
  else postAnswer(path,id,key,text).then(()=>console.log("queued"),()=>{
    console.error("Reply unavailable"); process.exitCode=1;
  });
}
