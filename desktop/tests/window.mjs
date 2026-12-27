import {fixture,until} from "./fixture.mjs";
import {spawn} from "node:child_process";
import {once} from "node:events";
import {fileURLToPath} from "node:url";
import assert from "node:assert/strict";
import {readFileSync} from "node:fs";

const f=await fixture();
try{
  async function run(stage){
    const binary=fileURLToPath(new URL("../target/test/Cyberdeck Desktop.app/Contents/MacOS/cyberdeck-desktop",import.meta.url));
    const app=spawn(binary,[],{env:{...process.env,...f.env,CYBERDECK_VISUAL_STAGE:stage},stdio:"inherit",timeout:120000});
    const [exit,signal]=await once(app,"exit");
    assert.equal(exit,0,signal??"visual proof failed");
  }
  await run("exercise");
  const done=async()=>(await f.rpc("thread.read",{sessionId:f.worker})).events.some(e=>e.kind==="turn"&&e.text.includes("slow native quit"));
  assert.equal(await done(),false,"fixture should still be working on exit");
  f.release();
  await until("provider finish after window closed",done);
  await run("reopen");
  const inbox=readFileSync(f.at("inbox"),"utf8");
  assert.equal(inbox.split("slow native quit").length,2);
  console.log("PASS GPUI window, both splits, file preview, Enter, quit during turn, reopen and recover");
}finally{await f.close();}
