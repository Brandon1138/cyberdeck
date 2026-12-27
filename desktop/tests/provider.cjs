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
// The broker's own Codex approval frame, from native/broker/tests/oracles/rt-spine.
const approval="\x1b[2J\x1b[H"+["Would you like to run the following command?","$ pnpm test","› 1. Yes, proceed (y)",
  "  2. No, and tell Codex what to do differently (esc)"].map((s,i)=>`\x1b[${i+1};1H${s}\x1b[K`).join("");
const received=entry=>fs.appendFileSync(path.join(root,"inbox"),JSON.stringify({...entry,id,pid:process.pid})+"\n");
process.stdout.write(ready);
let buf="",blocked=false;
process.stdin.on("data",b=>{
  // Nothing may be typed into an open approval. Record the attempt as evidence.
  if(blocked){received({text:b.toString(),prompt:true});return;}
  buf+=b.toString();
  const end=buf.lastIndexOf("\x1b[201~");
  if(buf.includes("\x1b[200~")&&end<0)return;
  if(!/\r|\x1b\[13u/.test(buf.slice(end<0?0:end)))return;
  const text=buf.replace(/\x1b\[(20[01]~|13u)/g,"").replace(/\r/g,"\n").trim();
  buf="";
  if (!text)return;
  received({text});
  const turn_id=crypto.randomUUID();
  record("event_msg",{type:"task_started",turn_id});
  record("event_msg",{type:"user_message",message:text});
  const working=()=>process.stdout.write("\x1b[2J\x1b[H• Working (1s • esc to interrupt)\r\n"+ready);
  working();
  const finish=()=>{
    const reply = text.includes("workspace tour") ? [
      "## Workspace tour",
      "The sample project has two files worth opening.",
      "- **src/main.rs** contains the small Rust example.\n- **README.md** describes the local fixture.",
      "Open the workspace with `⌘3` to inspect them side by side."
    ].join("\n\n") : text === "Show the review example" ? [
      "## Three local changes",
      "The staged README describes the new workflow. The working tree adds a reviewer to the roster, and **notes.md** contains a short checklist.",
      "### Suggested check",
      "Compare the displayed paths with the local changes and keep the original UTF-8 names. A small helper can group those paths for the review.",
      ["```rust", "fn collect_changes(paths: &[&str]) -> Vec<String> {",
        "    paths.iter()", "        .filter(|path| !path.is_empty())",
        "        .map(|path| format!(\"Review · {path}\"))",
        "        .collect()", "}", "```"].join("\n"),
      "Use **⇧⌘G** to return to the source preview. The selected file will still be open."
    ].join("\n\n") : "Fixture received **"+text+"**";
    record("event_msg",{type:"task_complete",turn_id,last_agent_message:reply});
    process.stdout.write("\x1b[2J\x1b[H• "+reply+"\r\n"+ready);
  };
  if (text.includes("slow")) {
    // The test releases the turn only after proving the client has exited.
    const wait = setInterval(()=>{
      if(fs.existsSync(path.join(root,"release"))){clearInterval(wait);finish();}
    },100);
  } else if (text.includes("needs operator approval")) {
    // The test stands in for the operator. Desktop itself never answers prompts.
    setTimeout(()=>{
      blocked=true;
      process.stdout.write(approval);
      const wait = setInterval(()=>{
        if(!fs.existsSync(path.join(root,"approve")))return;
        clearInterval(wait);blocked=false;working();setTimeout(finish,550);
      },100);
    },550);
  } else setTimeout(finish,550);
});
process.stdin.on("end",()=>process.exit(0));
setInterval(()=>{if(!fs.existsSync(path.join(root,"alive")))process.exit(0);},1000);
