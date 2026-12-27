// Native interaction stages, each with its own private broker and window.
// Needs `desktop/build.sh --visual-test`, like window.mjs. Runs every stage named on
// the command line, or all of them, and reports every failure before exiting.
import {fixture,until} from "./fixture.mjs";
import {spawn,execFileSync} from "node:child_process";
import {once} from "node:events";
import {existsSync, readFileSync, writeFileSync} from "node:fs";
import {fileURLToPath} from "node:url";
import assert from "node:assert/strict";

const binary=fileURLToPath(new URL("../target/test/Cyberdeck Desktop.app/Contents/MacOS/cyberdeck-desktop",import.meta.url));
const ASK="Review needs operator approval before editing";
const stages={
  splits:{proves:"four layouts, both dividers, reset, hidden Fleet and minimum window"},
  focus:{proves:"shortcuts keep working after the focused input closes"},
  review:{
    proves:"search, long fenced reply, local changes, keyboard diff selection, refresh and return to source",
    async before(f){
      const git=(...args)=>execFileSync("/usr/bin/git",args,{
        cwd:f.cwd,env:{...f.env,PATH:"/usr/bin:/bin",GIT_CONFIG_NOSYSTEM:"1",
          GIT_CONFIG_GLOBAL:"/dev/null",GIT_ALLOW_PROTOCOL:""},timeout:15000
      });
      git("init","-q","-b","example");
      git("add","README.md","src/main.rs");
      git("-c","user.name=Desktop fixture","-c","user.email=test@example.com","commit","-qm","Sample project");
      const write=(path,text)=>writeFileSync(f.at("Example",path),text);
      write("README.md","# Example\n\nUse the workspace to inspect the local changes.\n");
      git("add","README.md");
      write("src/main.rs",readFileSync(f.at("Example/src/main.rs"),"utf8")
        .replace('["Orc", "Worker"]','["Coordinator", "Worker", "Reviewer"]')
        .replace("Hello, {agent}","Ready · {agent}"));
      write("notes.md","# Review checklist\n\n- Verify the working tree\n- Inspect staged edits\n");
      f.gitIndex=readFileSync(f.at("Example/.git/index"));
      f.cli("send","--when-ready","1",f.id,"Show the review example");
      await until("fenced provider reply",async()=>(await f.turns(f.id)).some(t=>t.text.includes("collect_changes")));
    },
    async after(f){
      assert.deepEqual(readFileSync(f.at("Example/.git/index")),f.gitIndex,"Desktop touched the Git index");
      assert.equal(f.inbox().filter(entry=>entry.text==="Show the review example").length,1);
    }
  },
  attention:{
    proves:"worker approval surfaces, a blocked send is refused, drafts and unread state hold",
    async before(f){
      // An earlier reply gives the unread watermark a baseline.
      f.cli("send","--when-ready","1",f.worker,"Warm up");
      await until("worker baseline",async()=>(await f.turns(f.worker)).length>0);
    },
    async during(f,seen){
      await seen("ready");
      f.cli("send","--when-ready","1",f.worker,ASK);
      await seen("refused");
      const typed=f.inbox();
      assert.equal(typed.filter(e=>e.text.includes(ASK)).length,1);
      assert.ok(!typed.some(e=>e.prompt||e.text.includes("Must not reach")),"input reached an open approval prompt");
      assert.ok(!(await f.turns(f.worker)).some(e=>e.text.includes(ASK)),"the turn ended without approval");
      f.approve();
    },
    async after(f){
      assert.equal((await f.turns(f.worker)).filter(e=>e.text.includes(ASK)).length,1);
      assert.ok(!f.inbox().some(e=>e.prompt||e.text.includes("Must not reach")||e.text.includes("Unsent note")));
    },
  },
  recovery:{
    proves:"broker restart and adapter loss keep the conversation, layout and unsent draft",
    async during(f,seen,app){
      await seen("ready");
      f.sent=f.inbox().length;
      await f.stop();
      await seen("offline");
      await f.restart();
      await seen("recovered");
      // Only the adapter this app spawned. Its parent is the test build started below.
      assert.ok(app.pid && app.exitCode===null && !app.signalCode);
      const adapters=execFileSync("/usr/bin/pgrep",["-P",String(app.pid),"-x","node"],{encoding:"utf8"}).trim().split("\n");
      assert.equal(adapters.length,1,"Desktop should own exactly one adapter");
      assert.match(adapters[0],/^[1-9][0-9]+$/);
      const command=execFileSync("/bin/ps",["-p",adapters[0],"-o","command="],{encoding:"utf8"});
      assert.ok(command.includes("Cyberdeck Desktop.app/Contents/") && command.includes("Resources/adapter.mjs"));
      process.kill(Number(adapters[0]),"SIGTERM");
    },
    async after(f){
      assert.ok(!f.inbox().some(e=>e.text.includes("Never sent")),"an offline draft was delivered");
      assert.equal(f.inbox().length,f.sent,"a message was sent again across the restart");
    },
  },
};

async function run(stage){
  const {before,during,after}=stages[stage];
  const f=await fixture();
  let app;
  try{
    await before?.(f);
    app=spawn(binary,[],{cwd:f.root,env:{...f.env,CYBERDECK_VISUAL_STAGE:stage},stdio:"inherit",timeout:240000});
    const exited=once(app,"exit");
    const running=()=>app.exitCode===null&&!app.signalCode;
    const seen=name=>until(`Desktop to reach "${name}"`,()=>{
      if(existsSync(f.at("seen-"+name)))return true;
      if(!running())throw Error(`Desktop exited before "${name}"`);
    },90000);
    await during?.(f,seen,app);
    const [exit,signal]=await exited;
    assert.equal(exit,0,signal??"a stage assertion failed, see the panic above");
    await after?.(f);
  }finally{
    if(app?.pid&&app.exitCode===null&&!app.signalCode){
      const exited=once(app,"exit");
      app.kill("SIGTERM");
      await exited;
    }
    await f.close();
  }
}

const chosen=process.argv.length>2?process.argv.slice(2):Object.keys(stages);
for(const stage of chosen)assert.ok(Object.hasOwn(stages,stage),`Unknown stage ${stage}. Choose from ${Object.keys(stages).join(", ")}`);
const failed=[];
for(const stage of chosen){
  try{await run(stage);console.log(`PASS ${stage}: ${stages[stage].proves}`);}
  catch(error){failed.push(stage);console.error(`FAIL ${stage}: ${error.stack}`);}
}
if(failed.length){console.error(`${failed.length} of ${chosen.length} stages failed: ${failed.join(", ")}`);process.exitCode=1;}
