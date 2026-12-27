// Deliberately deterministic terminal and transcript for the isolated desktop smoke.
const fs = require("node:fs"), path = require("node:path"), crypto = require("node:crypto");
const root = path.dirname(__dirname);
if (!path.basename(root).startsWith("cd-desk-") || process.env.HOME !== path.join(root,"home")) process.exit(125);
const args = process.argv.slice(2);
if (args[0]==="debug") {
  console.log(JSON.stringify({models:[{slug:"gpt-5.6-sol",visibility:"list",supported_reasoning_levels:[{effort:"high"}]}]}));
  return;
}
if (args[0]==="remote-control" || args[0]==="--version") {console.log('{"status":"connected"}');return;}
if (!process.stdin.isTTY) {
  require("node:readline").createInterface({input:process.stdin}).on("line", line=>{
    const {id,method}=JSON.parse(line);
    if(id!==undefined) console.log(JSON.stringify({id,result:method==="config/read"?{config:{},origins:{},layers:[]}:{userAgent:"desktop-fixture"}}));
  });
  setTimeout(()=>process.exit(0),10000).unref();
  return;
}
process.stdin.setRawMode(true);
const id=crypto.randomUUID();
const dir=path.join(process.env.CODEX_HOME,"sessions",...new Date().toISOString().slice(0,10).split("-"));
fs.mkdirSync(dir,{recursive:true});
const record=(type,payload)=>{
  const timestamp=new Date().toISOString();
  fs.appendFileSync(path.join(dir,"rollout-"+id+".jsonl"),JSON.stringify({type,timestamp,payload:{...payload,timestamp}})+"\n");
};
record("session_meta",{id,cwd:process.cwd(),originator:"codex-tui",source:"cli"});
const actor=args.join(" ").match(/\[cyberdeck-native-session:[a-f0-9-]{36}\]/)?.[0]||"";
record("turn_context",{cwd:process.cwd(),model:"gpt-5.6-sol",developer_instructions:actor});
const ready="\r\n› Ask Codex to do anything\r\nGPT-5.6-Sol high · "+process.cwd()+"\r\n← for agents · ? for shortcuts";
process.stdout.write(ready);
let buf="";
process.stdin.on("data",b=>{
  buf+=b.toString();
  const end=buf.lastIndexOf("\x1b[201~");
  if(buf.includes("\x1b[200~")&&end<0)return;
  if(!/\r|\x1b\[13u/.test(buf.slice(end<0?0:end)))return;
  const text=buf.replace(/\x1b\[(20[01]~|13u)/g,"").replace(/\r/g,"\n").trim();
  buf="";
  if (!text)return;
  fs.appendFileSync(path.join(root,"inbox"),JSON.stringify({text,id,pid:process.pid})+"\n");
  const turn_id=crypto.randomUUID();
  record("event_msg",{type:"task_started",turn_id});
  record("event_msg",{type:"user_message",message:text});
  process.stdout.write("\x1b[2J\x1b[H• Working (1s • esc to interrupt)\r\n"+ready);
  const finish=()=>{
    const reply = text.includes("workspace tour") ? "## Workspace tour\n\nThe sample project has two files worth opening.\n\n- **src/main.rs** contains the small Rust example.\n- **README.md** describes the local fixture.\n\nOpen the workspace with "+String.fromCharCode(96)+"⌘3"+String.fromCharCode(96)+" to inspect them side by side." : "Fixture received **"+text+"**";
    record("event_msg",{type:"task_complete",turn_id,last_agent_message:reply});
    process.stdout.write("\x1b[2J\x1b[H• "+reply+"\r\n"+ready);
  };
  if (text.includes("slow")) {
    // The test releases the turn only after proving the client has exited.
    const wait = setInterval(()=>{
      if(fs.existsSync(path.join(root,"release"))){clearInterval(wait);finish();}
    },100);
  } else setTimeout(finish,550);
});
process.stdin.on("end",()=>process.exit(0));
setInterval(()=>{if(!fs.existsSync(path.join(root,"alive")))process.exit(0);},1000);
