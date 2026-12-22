// From repo root: node --import tsx native/broker/tests/oracles/rt-spine/generate.ts
import {writeFileSync} from "node:fs";
import {ReplayDigest} from "../../../../../src/runtime/replay-digest.js";
import {InputScreen} from "../../../../../src/runtime/input-screen.js";
import {frameComposerState,frameInputReady,terminalComposerState} from "../../../../../src/runtime/composer-state.js";
import {ACTIVITY_MARKERS,markerTerminalActivity,providerTerminalActivity,compactTerminalResult,
  compactFrameResult,plainTerminalText,stripTerminalControl} from "../../../../../src/runtime/terminal-replay.js";
import {detectProviderLimitTerminationInTail,detectSessionFatalErrorInTail} from "../../../../../src/runtime/session-liveness.js";
import {PROVIDER_SCREENS,redraw} from "../../../../../tests/runtime/provider-screen-fixtures.js";
import * as startup from "../../../../../tests/fixtures/provider-startup-dialogs.js";
import type {ProviderId} from "../../../../../src/domain/session.js";
import {shellQuote} from "../../../../../src/providers/shell-quote.js";
import {syncBuiltinESMExports} from "node:module";
import child from "node:child_process";
import crypto from "node:crypto";
import {EventEmitter} from "node:events";
import {PassThrough} from "node:stream";

const rows: unknown[]=[];
function add(provider:ProviderId,replay:string,chunk=3,window=128*1024) {
  const d=new ReplayDigest(window), bytes=Buffer.from(replay);
  for(let i=0;i<bytes.length;i+=chunk)d.appendBytes(bytes.subarray(i,i+chunk));
  const live=d.currentScreen(), raw=new InputScreen();raw.append(replay);
  const tail=d.strippedTail(4000), frame=d.frameText(), activity=markerTerminalActivity(provider,d);
  rows.push({provider,replay,chunk,window, expected:{
    frame,tail,version:d.version,activity,rawActivity:providerTerminalActivity(provider,replay),
    screen:live?.text,rawScreen:raw.snapshot()?.text,cleared:live?.clearedAt,
    positions:live?.text.split("\n").map((line,i,lines)=>{
      const start=lines.slice(0,i).reduce((a,b)=>a+b.length+1,0);return live.writtenAt(start,start+line.length);
    }), cycle:d.codexWorkCycle(),tokens:d.tokenCount(),title:d.lastTitle(),titleAt:d.titlePosition(),
    waitAt:d.waitingNotificationPosition(),braille:d.lastBrailleIndex(),blocked:d.blockedPromptIndex(provider),
    markers:ACTIVITY_MARKERS.map(m=>[d.lastIndexOf(m),d.lastRawIndexOf(m)]),
    plain:plainTerminalText(replay),stripped:stripTerminalControl(replay),
    compact:compactTerminalResult(replay,200), result:compactFrameResult(frame,200),
    ready:frameInputReady(provider,d.inputFrameText()),composer:terminalComposerState(provider,replay),
    current:frameComposerState(provider,live?.text??frame,{modalOpen:activity==="needs-input"}),
    fatal:detectSessionFatalErrorInTail(tail),limit:detectProviderLimitTerminationInTail(tail)
  }});
}
for(const {provider,modal,working,idle,draft} of PROVIDER_SCREENS){
  for(const rows of [modal,working,idle,draft])add(provider,redraw(rows),1);
  add(provider,redraw(draft)+redraw(idle,"\x1b[H\x1b[J"),7);
  add(provider,"\x1b[8;11Hprevious screen\x1b[2J"+modal.map(r=>"   "+r).join("\r\n"),4);
  add(provider,redraw(modal)+redraw(working)+redraw(idle),17);
  add(provider,redraw(idle)+"\x1b[1@",2);
  add(provider,redraw(idle)+"\x1b[1@"+redraw(working),2);
  for(const prose of [
    "I fixed the permission prompt parsing.", "Working on the permission prompt parsing was useful.",
    "• I fixed the esc to interrupt footer parsing.", "Enter to confirm",
    "The text says: Would you like to run the following command? Yes, proceed.",
  ]) add(provider,redraw([prose]),11);
}
for(const frame of [startup.CODEX_FOLDER_ACCESS,startup.CODEX_HOOK_REVIEW,startup.CODEX_DIRECTORY_TRUST,
  startup.CODEX_FOLDER_ACCESS_EXISTING_TASK,startup.CODEX_FOLDER_ACCESS_SUBDIRECTORY,
  startup.CODEX_FOLDER_ACCESS.replace("/workspace/project","/Users/op/Working/project"),
  startup.CODEX_HOOK_REVIEW_0_153,startup.CODEX_FOLDER_ACCESS_RESTRICTED]){
  add("codex",startup.codexRendered(frame,"rows"));
  add("codex",startup.codexRendered(frame));
}
for(const s of [
  "› Standby.\n  tab to queue message                    100% context left",
  "› Switch to Plan mode · then report every ⚠ warning\n   continuation\n  ? for shortcuts",
  "› historical\n• Done\n› Try \"do it\"\n87% context left",
  "›\ngpt-5.3-codex xhigh · ~/work",
  "›\n12.3K tokens used","loading…\n›\n? for shortcuts","│ › Ask Codex to do something │",
  "\x1b[2J\x1b[8;1H\x1b[2K\x1b[9;1H› stale unsent draft\x1b[10;1H  ? for shortcuts  98% context left\x1b[8;10r\x1b[8;1H\x1bM\x1bM\x1b[r\x1b[8;1H\x1b[2K› Ask Codex to do anything\x1b[9;1H\x1b[2K  ? for shortcuts  98% context left",
  "a\bB\tline\x1b[3Cafter\x1b[5Gtext\r\n1234\x1b[2D\x1b[1K",
  "uncertain界\x1b[H\x1b[2K›\n? for shortcuts","editor👨‍💻\x1b[2J\x1b[H›\n? for shortcuts",
  "x\x1b[?2026h›\n? for shortcuts", "\x1b[?1049h\x1b[2J\x1b[>1u›\n? for shortcuts\x1b[<u",
  "x\x1b[2P›\n? for shortcuts", "hello\x1b[3J\ncount 3,145 tokens, 1.53k tokens",
  "\x1b]0;⠋ working\x1b\\\x1b[2J› draft\n? for shortcuts\x1b]0;idle\x07",
  "\x1b]7501;state=working:app=codex\x07\x1b]7501;state=done:app=codex\x1b\\\x1b]7501;state=working:app=codex\x07",
  "› "+"a".repeat(280)+"\ntab to queue message", "\x1b]52;api error: 401\x07visible\r\npartial\x1b[",
])add("codex",s);
for(const s of [
  "API Error: 401 authentication_error\n","API Error: 403 permission_error\nAttempt 2 of 4",
  "fatal error: provider session died","session error: unrecoverable fault","You've hit your session limit · resets 10:10pm",
  "│ You've hit your session limit │\n│ Enter to confirm · Esc to cancel │",
  "Prompt is too long", "context length exceeded\nRetrying", "5-hour limit reached",
  "Quick safety check: Is this a project you created or one you trust?\n❯ ",
  "tab to queue message", "2 queued messages","Also scan [ ]\nPress Enter to continue.",
  "Press Enter to continue installing dependencies, then rerun tests.",
  "Esc to cancel is also available.", "Enter to confirm the deletion once you have reviewed the plan above.",
  "Press Enter to select the branch you want, then push it when the build is green.",
  "←/→ to change the sort order is documented in the README.",
  "Also scan your other repos [ ]\nEnter to select · Esc to go back",
  "Also scan your other repos [ ]\nEnter to confirm (default)",
  "Also scan your other repos [ ]\nEnter to confirm │ Esc to cancel",
  "Also scan your other repos [ ]\n←/→ to change · Enter to confirm\nWorking\nesc to interrupt",
  "Claude Code can scan this repository for you\n❯ 1. Yes\n  2. Not now\n  3. Don't show again\nEnter to confirm",
  "\x1b[8;11Hprevious screen\x1b[2JQuick safety check: Is this a project you created or one you trust?\r\n❯ ",
  "⠋ Working (esc to interrupt) · 1.2m tokens · esc to interrupt\r\nactual answer",
])add("claude",s,1);
for(const s of ["→ Add a follow-up    ctrl+c to stop","→\nGPT 5 · 10%\n~/src",
  "\x1b]0;Cursor Agent\x07 Composing ctrl+c to stop",
  "\x1b]0;Cursor Agent\x07 Composing ctrl+c to stop\n101 → 1101\n\x1b]777;notify;Cursor;Cursor is waiting for you\x07",
  "Composing 5.53k tokens\nctrl+c to stop\nOpened pull request #4\n→ /\nNo matches\n/model [filter] Select model (Tab to edit)\n/run-everything Toggle Run Everything (currently enabled)",
  "→ Draft\nClaude 3 12.5K · 20%\nHigh\n~/source","Composing 12 tokens\nctrl+c to stop",
  "\x1b]777;notify;Cursor;Cursor is waiting for you\x07","│ [a] Trust this workspace │\n│ [q] Quit │",
  "│ Ready to build? │\n│ → 1. Yes, build locally (b) │\n│ 2. Yes, build in cloud (c) │\n│ 3. No, propose changes (p or Esc) │",
])add("cursor",s,5);
for(const s of [
  "\x1b[8;11Hprevious screen\x1b]0;⠹ Working\x07\x1b[2J   ⠹ Composing\r\n   esc to interrupt",
  "Do you trust the contents of this project? > Yes, I trust this folder",
  "⣷ Thinking about the request\n1127\n> Plan mode: research & plan only\n? for shortcuts plan · Gemini 3.6 Flash · low",
]) add("antigravity",s,1);
add("codex","😀"+"a".repeat(62)+"Working\nesc to interrupt",67);
add("codex","\x1b]0;⠹ worker\x07working\x1b]0;worker\x07done");
add("claude","\x1b]0;⠋ working\x07"+"f".repeat(80),3,64);
// Deterministic mixes of erases, cursor controls, redraws and UTF-8/OSC seams.
let seed = 0x20_26_12_16;
const random = (n:number) => {
  seed = (Math.imul(seed,1664525) + 1013904223) >>> 0;
  return seed % n;
};
const edits = [
  "\n","\r","\t","\b","\r\n","\x1b[2J","\x1b[J","\x1b[3J","\x1b[H","\x1b[1;5H",
  "\x1b[3;9f","\x1b[1;3r","\x1b[2A","\x1b[4B","\x1b[3C","\x1b[2D","\x1b[5G",
  "\x1b[1K","\x1b[2K","\x1b[K","\x1b[?25l","\x1b[?25h","\x1b[?2026h","\x1b[?2026l",
  "\x1b[>1u","\x1b[<u","\x1b[31m","\x1b[0m","\x1b]0;⠹ Working\x07","\x1b]0;workspace\x1b\\",
  "Tab to queue message", "› ","❯ ","? for shortcuts","3.45k tokens"," API Error: 413",
  "\x1b]52;hidden text\x07","esc to interrupt","界","🙂","e\u0301","Loading…","word",
  "empty","    ","abc", "Status","✔","⠹ Working"," [ ]","1. Yes",
];
for (let i=0;i<64;i++){
  const replay=Array.from({length:16},()=>edits[random(edits.length)]!).join("");
  add(PROVIDER_SCREENS[i%PROVIDER_SCREENS.length]!.provider,replay,1+random(29),128);
}
writeFileSync(new URL("terminal.jsonl",import.meta.url),rows.map(r=>JSON.stringify(r)).join("\n")+"\n");

// Observe the real command builder and stdout decoder without spawning a login shell.
const originalSpawn=child.spawn, originalRandom=crypto.randomBytes;
let script="";
const marker="ab".repeat(32);
child.spawn=((_name:string,args:string[])=>{
  script=args[1]!;
  const proc=Object.assign(new EventEmitter(),{stdout:new PassThrough(),stderr:new PassThrough()});
  queueMicrotask(()=>{
    proc.stdout.write("first\nab");proc.stderr.write("stderr");proc.stdout.write("cd\n");
    proc.stdout.write(marker.slice(0,39));proc.stdout.write(marker.slice(39)+"\n17\n/");
    proc.emit("close",0,null);
  });
  return proc;
}) as unknown as typeof child.spawn;
crypto.randomBytes=(()=>Buffer.from(marker,"hex")) as unknown as typeof crypto.randomBytes;
syncBuiltinESMExports();
try{
  const {runShellCommand}=await import("../../../../../src/runtime/shell-command.js");
  const cases=[];
  for(const command of ["echo 'a b' # trailing comment","cd \"path with spaces\"","cat <<'EOF'\n$HOME\nEOF","printf '%s' \"a'b\" &","","a/b:c@123-"]){
    const output:string[]=[];
    const result=await runShellCommand({shell:"/bin/sh",command,cwd:"/",onOutput:s=>output.push(s)});
    cases.push({command,quote:shellQuote(command),script,output,result});
  }
  writeFileSync(new URL("shell.json",import.meta.url),JSON.stringify(cases)+"\n");
}finally{
  child.spawn=originalSpawn;crypto.randomBytes=originalRandom;syncBuiltinESMExports();
}
