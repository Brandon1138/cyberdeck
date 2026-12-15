// Use the same synthetic state as the Phase 2 parity scenarios, without
// starting a broker. The harness supplies a disposable HOME and state copy.
import { cp, readFile, readdir, stat, writeFile } from "node:fs/promises";
import { join } from "node:path";
import { withSeed } from "../../../../../scripts/broker-parity/fixtures.js";
import { composeStrigoiEvidence } from "../../../../../src/persistence/strigoi-evidence-runtime.js";
import { SessionStore } from "../../../../../src/persistence/session-store.js";
import { ThreadTranscriptStore } from "../../../../../src/persistence/thread-transcript-store.js";

const [seed, copy] = process.argv.slice(2);
if (!copy || !["resident","renewal","reserved"].includes(seed ?? "")) throw new Error("seed and destination required");
await withSeed(seed as "resident"|"renewal"|"reserved", async ({state})=>{
  await cp(state,copy,{recursive:true,force:false,errorOnExist:true});
  if(seed!=="reserved"){
    const dir=join(copy,"artifacts/metadata");
    for(const name of await readdir(dir)){
      const path=join(dir,name);
      await writeFile(path,(await readFile(path,"utf8")).replaceAll(state,copy));
    }
  }
  const evidence=composeStrigoiEvidence(state);
  try{
    const transcripts=new ThreadTranscriptStore(state,{continuity:evidence.transcriptContinuity});
    await transcripts.init();
    const result=await evidence.startup(transcripts,new SessionStore(state));
    if(result.skipDestructiveRetention) throw new Error("unexpected retention hold");
    const dir=join(state,"orchestration/strigoi");
    const modes:Record<string,number>={};
    for(const file of await readdir(dir)) modes[file]=(await stat(join(dir,file))).mode & 0o777;
    const sources=(await evidence.archive.list()).map(({copy,...rest})=>rest);
    process.stdout.write(JSON.stringify({modes,sources}));
  }finally{await evidence.instructionStore.close()}
});
