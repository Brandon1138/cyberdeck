#!/usr/bin/env node
// This single file is also the client installed in the operator's Dot workspace.
// It never calls the broker, opens a listener or sends a message.
import { createHash, createPublicKey, generateKeyPairSync, randomUUID, sign, verify } from "node:crypto";
import { lstatSync, readFileSync, writeFileSync } from "node:fs";
import { pathToFileURL } from "node:url";

const check = ok => { if (!ok) throw new Error("Unverified 501 decision"); };
const hash = data => createHash("sha256").update(JSON.stringify(data)).digest("hex");
const protocol = "cyberdeck-dot-orc-v1";
export const launchProtocol = "cyberdeck-dot-launch-v2";
export const maintenanceProtocol = "cyberdeck-dot-maintain-v1";
const bound = p => p===launchProtocol || p===maintenanceProtocol;
export const uuid = /^[a-f0-9]{8}-[a-f0-9]{4}-4[a-f0-9]{3}-[89ab][a-f0-9]{3}-[a-f0-9]{12}$/;
const isId = v => typeof v==="string" && uuid.test(v);
const channelOK = value => ["text","voice-transcript"].includes(value);
// The standalone signer and the relay agree on the entire launch envelope.
// In particular no v2 request can be mistaken for a v1 command with extras.
export function launchFields(cmd) {
  const fields=["action","id","kind","model","provider","target","text","workspace"];
  if (Object.hasOwn(cmd,"effort")) fields.push("effort");
  if (cmd.approval==="paired") {
    if (!isId(cmd.conversationId)) return false;
    fields.push("approval","conversationId");
  }
  return Object.keys(cmd).length===fields.length && fields.every(k=>Object.hasOwn(cmd,k));
}
// The operator chooses explicitly whether other sessions may end.
export function maintainFields(cmd) {
  return Object.keys(cmd).sort().join()==="action,approval,conversationId,id,kind,stopOtherSessions" &&
    cmd.action==="maintain-strigoi" && cmd.approval==="paired" && isId(cmd.conversationId) &&
    typeof cmd.stopOtherSessions==="boolean";
}
const digest = /^[a-f0-9]{64}$/;
const millis = n => Number.isSafeInteger(n) && n > 0;
const rawKey = key => key.export({type:"spki",format:"der"}).toString("base64url");
export const keyId = key => hash([protocol,rawKey(key)]);
const briefHash = c => hash([c.kind,c.id,c.action,c.target,c.workspace,c.provider,c.model,c.effort??null,c.text]);
// Include the complete operator-visible request, even fields the client cannot
// independently derive from the command. A copied challenge beside a different
// workspace policy, issue number or expiry must never authorize the real plan.
const decisionBytes = (d,summary) => Buffer.from(JSON.stringify(
  [summary.protocol,d.id,d.requestId,d.challenge,d.quote,d.issuedAt,
    ...(bound(summary.protocol) ? [d.channel,d.conversationId,d.keyId,d.expiresAt] : []),
    Object.keys(summary).sort().map(k=>[k,summary[k]])]),"utf8");

export function pairedKey(pair) {
  check(pair && Object.keys(pair).sort().join() === "armedAt,publicKey" && millis(pair.armedAt)
    && typeof pair.publicKey === "string" && /^[A-Za-z0-9_-]{59}$/.test(pair.publicKey));
  const key = createPublicKey({key:Buffer.from(pair.publicKey,"base64url"),format:"der",type:"spki"});
  check(key.asymmetricKeyType === "ed25519" && rawKey(key) === pair.publicKey);
  return key;
}

// Pairing has its own domain and no broker action. A proof cannot double as
// an approval, even with a chosen nonce or an outstanding request.
function proofBytes(key,nonce) {
  check(key.asymmetricKeyType==="ed25519" && typeof nonce==="string" && digest.test(nonce));
  return Buffer.from(JSON.stringify(["cyberdeck-dot-pair-v1",keyId(key),nonce]),"utf8");
}

export function verifyPairing(pair,nonce,answer) {
  const key=pairedKey(pair);
  check(answer && Object.keys(answer).sort().join()==="keyId,nonce,signature"
    && answer.keyId===keyId(key) && answer.nonce===nonce
    && typeof answer.signature==="string" && /^[A-Za-z0-9_-]{86}$/.test(answer.signature));
  const bytes=Buffer.from(answer.signature,"base64url");
  check(bytes.toString("base64url")===answer.signature && verify(null,proofBytes(key,nonce),key,bytes));
  return keyId(key);
}

export function challengeFor(config, issue, command, plan) {
  const pair = config.direct.dot;
  const key = pairedKey(pair);
  const created = Date.parse(issue.createdAt);
  const paired=command.approval==="paired";
  const orc=command.action==="start-orc";
  check(millis(config.repoId) && millis(config.ownerId) && created >= pair.armedAt
    && (orc || (paired && command.action==="start-worker")) && command.id === plan.id
    && (!paired || isId(command.conversationId)));
  const summary = {protocol:paired?launchProtocol:protocol,keyId:keyId(key),requestId:command.id,issue:issue.number,
    target:command.target,workspace:command.workspace,provider:command.provider,model:command.model,
    effort:command.effort??null,scope:orc?"fleet":"top-level",sandbox:plan.sandbox,approvalMode:plan.approvalMode,
    ...(paired?{role:plan.kind,conversationId:command.conversationId}:{}),
    briefHash:briefHash(command),expiresAt:created+900_000};
  return {...summary,challenge:hash([summary,config.repoId,config.ownerId,issue.issueId,plan.owner,plan.cwd,
    ...(paired?[config.direct.brokerSocket,pair.armedAt,plan.name]:[])])};
}

// Name what will end. The hash also covers the full session list and the exact
// broker and resident, which the relay compares again before it acts.
export function maintenanceChallenge(config,issue,command,plan) {
  const pair=config.direct.dot;
  const key=pairedKey(pair);
  const created=Date.parse(issue.createdAt);
  check(millis(config.repoId) && millis(config.ownerId) && created>=pair.armedAt
    && maintainFields(command) && command.id===plan.id
    && (plan.others.length===0 || command.stopOtherSessions));
  const summary={protocol:maintenanceProtocol,keyId:keyId(key),requestId:command.id,issue:issue.number,
    operation:"rebuild-and-restart",keeps:"strigoi",stopOtherSessions:command.stopOtherSessions,
    stoppingCount:plan.others.length,stopping:plan.others.slice(0,20).map(o=>o.label),
    conversationId:command.conversationId,expiresAt:created+900_000};
  return {...summary,challenge:hash([summary,config.repoId,config.ownerId,issue.issueId,pair.armedAt,plan])};
}

export function isDecision(d) {
  return d?.kind === "cyberdeck-pilot-v1" && d.action === "dot-decision"
    && (bound(d.protocol)
      ? Object.keys(d).sort().join()==="action,challenge,channel,conversationId,expiresAt,id,issuedAt,keyId,kind,protocol,quote,requestId,signature"
        && channelOK(d.channel) && isId(d.conversationId) && millis(d.expiresAt)
        && typeof d.keyId==="string" && digest.test(d.keyId)
      : Object.keys(d).sort().join() === "action,challenge,id,issuedAt,kind,quote,requestId,signature")
    && [d.id,d.requestId].every(isId) && d.id !== d.requestId
    && typeof d.challenge === "string" && digest.test(d.challenge) && millis(d.issuedAt)
    && typeof d.quote === "string" && /^(yes|no)[.!]?$/i.test(d.quote)
    && typeof d.signature === "string" && /^[A-Za-z0-9_-]{86}$/.test(d.signature);
}

export function verifyDecision({config,decision,issue,pending,plan,now}) {
  check(isDecision(decision) && issue.authorId === config.ownerId && issue.number > pending.issue.number
    && JSON.stringify(JSON.parse(issue.body)) === JSON.stringify(decision));
  const approval = pending.events.at(-1);
  check(approval?.packet.status === "approval" && !approval.close && approval.sent);
  const summary = (pending.command.action==="maintain-strigoi" ? maintenanceChallenge : challengeFor)(
    config,pending.issue,pending.command,plan);
  const issued = decision.issuedAt, posted = Date.parse(issue.createdAt);
  const expiresAt=Math.min(issued+120_000,summary.expiresAt);
  const paired=bound(summary.protocol);
  check(paired ? decision.protocol===summary.protocol && decision.conversationId===summary.conversationId &&
    decision.keyId===summary.keyId && decision.expiresAt===expiresAt : !decision.protocol);
  check(approval.packet.text === JSON.stringify(summary) && decision.requestId === pending.command.id
    && decision.challenge === summary.challenge && issued >= Date.parse(pending.issue.createdAt)
    && Math.abs(issued-posted) <= 120_000 && issued <= now+30_000 && now-issued < 120_000
    && now < summary.expiresAt && now >= config.direct.dot.armedAt);
  const sig=Buffer.from(decision.signature,"base64url");
  check(sig.toString("base64url") === decision.signature &&
    verify(null,decisionBytes(decision,summary),pairedKey(config.direct.dot),sig));
  return {quote:decision.quote,channel:decision.channel??"other",source:"chatgpt-dot",keyId:summary.keyId,
    challenge:summary.challenge,decisionId:decision.id,issuedAt:issued,expiresAt,summary};
}

// The signing key identifies the paired Dot, which must check the actual user
// response in its own conversation. Never source the quote from queue content.
function signMaintenance(privateKey,input,now) {
  const {command,approval,quote,channel,conversationId}=input;
  const key=createPublicKey(privateKey);
  check(Object.keys(input).sort().join()==="approval,channel,command,conversationId,quote"
    && maintainFields(command) && command.kind==="cyberdeck-pilot-v1" && isId(command.id)
    && typeof quote==="string" && /^(yes|no)[.!]?$/i.test(quote) && channelOK(channel)
    && conversationId===command.conversationId && key.asymmetricKeyType==="ed25519"
    && Object.keys(approval).sort().join()===
      "challenge,conversationId,expiresAt,issue,keeps,keyId,operation,protocol,requestId,stopOtherSessions,stopping,stoppingCount"
    && approval.protocol===maintenanceProtocol && approval.keyId===keyId(key)
    && approval.requestId===command.id && approval.conversationId===conversationId && millis(approval.issue)
    && approval.operation==="rebuild-and-restart" && approval.keeps==="strigoi"
    && approval.stopOtherSessions===command.stopOtherSessions
    && Number.isSafeInteger(approval.stoppingCount) && approval.stoppingCount>=0
    && (approval.stoppingCount===0 || command.stopOtherSessions)
    && Array.isArray(approval.stopping) && approval.stopping.every(s=>typeof s==="string")
    && approval.stopping.length===Math.min(20,approval.stoppingCount)
    && millis(approval.expiresAt) && approval.expiresAt>now && approval.expiresAt<=now+930_000);
  return seal(privateKey,approval,{kind:"cyberdeck-pilot-v1",action:"dot-decision",id:randomUUID(),
    requestId:command.id,challenge:approval.challenge,quote,issuedAt:now,protocol:maintenanceProtocol,
    channel,conversationId,keyId:approval.keyId,expiresAt:Math.min(now+120_000,approval.expiresAt)});
}

function seal(privateKey,approval,d) {
  d.signature=sign(null,decisionBytes(d,approval),privateKey).toString("base64url");
  check(isDecision(d));
  return d;
}

export function signDecision(privateKey,input,now=Date.now()) {
  if (input.command?.action==="maintain-strigoi") return signMaintenance(privateKey,input,now);
  const {command,approval,quote,channel,conversationId}=input;
  check(launchFields(command) && isId(command.id) && typeof command.text==="string" &&
    typeof quote==="string" && /^(yes|no)[.!]?$/i.test(quote));
  const key = createPublicKey(privateKey);
  const paired=command.approval==="paired";
  const orc=command.action==="start-orc";
  if (paired) {
    check(Object.keys(input).sort().join()==="approval,channel,command,conversationId,quote"
      && approval.protocol===launchProtocol && channelOK(channel) && isId(conversationId)
      && conversationId===command.conversationId && conversationId===approval.conversationId
      && (orc || command.action==="start-worker") && approval.role===(orc?"orchestrator":"worker"));
  } else {
    check(Object.keys(input).sort().join()==="approval,command,quote" && approval.protocol===protocol && orc);
  }
  const auto=command.provider==="claude";
  check(key.asymmetricKeyType==="ed25519" && approval.keyId===keyId(key)
    && approval.scope===(orc?"fleet":"top-level") && approval.requestId===command.id && millis(approval.issue)
    && ["read-only","workspace-write"].includes(approval.sandbox)
    && millis(approval.expiresAt) && approval.expiresAt>now
    && approval.expiresAt<=now+930_000 && command.kind==="cyberdeck-pilot-v1"
    && approval.briefHash===briefHash(command) && approval.approvalMode===(auto?"auto":"prompt")
    && (!auto || approval.sandbox==="workspace-write")
    && ["target","workspace","provider","model","effort"].every(k=>(command[k]??null)===approval[k]));
  return seal(privateKey,approval,{kind:"cyberdeck-pilot-v1",action:"dot-decision",id:randomUUID(),
    requestId:command.id,challenge:approval.challenge,quote,issuedAt:now,
    ...(paired?{protocol:launchProtocol,channel,conversationId,keyId:approval.keyId,
      expiresAt:Math.min(now+120_000,approval.expiresAt)}:{})});
}

function main([mode,file,...extra]) {
  process.umask(0o077);
  check(file && !extra.length);
  if (mode==="pair") {
    const {publicKey,privateKey}=generateKeyPairSync("ed25519");
    writeFileSync(file,privateKey.export({format:"pem",type:"pkcs8"}),{mode:0o600,flag:"wx"});
    return {publicKey:rawKey(publicKey),keyId:keyId(publicKey)};
  }
  check(["decide","public","prove"].includes(mode));
  const st=lstatSync(file);
  check(st.isFile() && st.uid===process.getuid() && st.nlink===1 && !(st.mode&0o077) && st.size<1024);
  if(mode==="public") {
    const key=createPublicKey(readFileSync(file));
    check(key.asymmetricKeyType==="ed25519");
    return {publicKey:rawKey(key),keyId:keyId(key)};
  }
  const body=readFileSync(0,"utf8");
  check(body.length<16_000);
  if(mode==="prove") {
    const secret=readFileSync(file), key=createPublicKey(secret), nonce=body.trim();
    return {keyId:keyId(key),nonce,signature:sign(null,proofBytes(key,nonce),secret).toString("base64url")};
  }
  return signDecision(readFileSync(file),JSON.parse(body));
}

if (process.argv[1] && pathToFileURL(process.argv[1]).href===import.meta.url) {
  try { console.log(JSON.stringify(main(process.argv.slice(2)))); }
  catch { console.error("501 pairing or approval failed. No decision issued."); process.exitCode=1; }
}
