// scripts/bench-pty-ingest.ts, digest branch only, with the same 8,000 byte strings as Rust.
import { ReplayDigest } from "../../../../../src/runtime/replay-digest.js";
import { frameComposerState } from "../../../../../src/runtime/composer-state.js";
import { markerTerminalActivity } from "../../../../../src/runtime/terminal-replay.js";
import {
  TAIL_BYTES,
  detectProviderLimitTerminationInTail,
  detectSessionFatalErrorInTail,
} from "../../../../../src/runtime/session-liveness.js";

const chunks=Array.from({length:8000},(_,i)=>Buffer.from(
  "\x1b[2K\r⠋ Working (esc to interrupt) · "+i*7+" tokens · esc to interrupt\nassistant output line "+i+" "+
  "lorem ipsum dolor sit amet ".repeat(4)+"\n",
));
function run(chunks:Buffer[]){
  const d=new ReplayDigest();
  let bytes=0;
  const cpu=process.threadCpuUsage();
  const start=performance.now();
  for(const chunk of chunks){
    bytes+=chunk.length;
    d.appendBytes(chunk);
    markerTerminalActivity("claude",d);
    const tail=d.strippedTail(TAIL_BYTES);
    detectSessionFatalErrorInTail(tail);
    detectProviderLimitTerminationInTail(tail);
    frameComposerState("claude",d.frameText(),{modalOpen:false});
    d.tokenCount();
    void d.version;
  }
  const elapsed=(performance.now()-start)*1000;
  const usage=process.threadCpuUsage(cpu);
  const thread=usage.system+usage.user;
  if (d.tokenCount()!==(chunks.length-1)*7) throw Error("missing counter");
  return {bytes,wallUs:elapsed/chunks.length,wallMBps:bytes/elapsed,cpuUs:thread/chunks.length,cpuMBps:bytes/thread};
}
run(chunks.slice(0,600));
console.log(run(chunks));
