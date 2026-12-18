import { mkdir, realpath, stat } from "node:fs/promises";
import { isAbsolute } from "node:path";
import { DatabaseSync } from "node:sqlite";
import { fileURLToPath } from "node:url";
import { setTimeout as sleep } from "node:timers/promises";
import { brokerRpc, codexSelection, createRunner } from "./operator.mjs";

const uuid = /^[0-9a-f]{8}(?:-[0-9a-f]{4}){3}-[0-9a-f]{12}$/;
const heading = "501 workspace job ";
const marker = "<!-- cyberdeck-501-result:";
const nowLifetime = 60 * 60_000;
const identifier = (x) => Number.isSafeInteger(x) && x > 0;
const positive = (s) => /^\d+$/.test(s ?? "") && identifier(Number(s));
const isUuid = (s) => typeof s === "string" && uuid.test(s);

export function readJob(issue, dispatcherId, now = Date.now()) {
  if (!issue || issue.pull_request || issue.state !== "open" || issue.user?.id !== dispatcherId ||
      !identifier(issue.number) || typeof issue.title !== "string" || !issue.title.startsWith(heading) ||
      typeof issue.body !== "string" || issue.body.length > 4200) return null;
  try {
    const body = JSON.parse(issue.body), expires = Date.parse(body.expiresAt), created = Date.parse(issue.created_at);
    const selection=codexSelection(body.selection);
    if (Object.keys(body).sort().join(",") !== "brief,expiresAt,id,kind,selection" || !selection ||
        body.kind !== "cyberdeck-job-v2" || !isUuid(body.id) || issue.title !== heading + body.id ||
        typeof body.brief !== "string" || !body.brief.trim() || body.brief.length > 2000 ||
        !Number.isFinite(expires) || !Number.isFinite(created) || expires <= now ||
        created > now + 60_000 || expires > created + nowLifetime) return null;
    return { id: body.id, brief: body.brief, selection, expiresAt: body.expiresAt, number: issue.number };
  } catch { return null; }
}

export function githubClient({ repo, repoId, token, fetcher = fetch }) {
  if (!/^[\w.-]+\/[\w.-]+$/.test(repo ?? "") || !identifier(repoId) ||
      typeof token !== "string" || token.length < 20) throw new Error("Provide an exact private repo ID and a scoped token");
  const base = "https://api.github.com/repos/" + repo;
  let cooldown = 0;
  let workerId;
  async function response(url, method="GET", body) {
    if (Date.now() < cooldown) throw new Error("GitHub polling is cooling down");
    const r = await fetcher(url,{method,redirect:"error",signal:AbortSignal.timeout(8000),headers:{
      authorization:"Bearer "+token,accept:"application/vnd.github+json","x-github-api-version":"2022-11-28",
      ...(body && {"content-type":"application/json"}),
    },body:body && JSON.stringify(body)});
    const limit = r.headers.get("x-ratelimit-remaining"), retry = Number(r.headers.get("retry-after"));
    if ((r.status === 403 && (limit === "0" || retry > 0)) || r.status === 429) {
      const reset = limit === "0" ? Number(r.headers.get("x-ratelimit-reset"))*1000 : 0;
      cooldown = Math.max(Date.now()+(retry>0?retry*1000:60_000), reset||0);
    }
    if (!r.ok) throw new Error("GitHub request unsuccessful: "+r.status);
    return r;
  }
  async function assertPrivate() {
    const info = await (await response(base)).json();
    if (info.id !== repoId || info.private !== true || info.visibility !== "private" ||
        info.archived !== false || info.has_issues !== true || info.full_name?.toLowerCase() !== repo.toLowerCase()) {
      throw new Error("Queue repo is not the selected writable private repository");
    }
  }
  return {
    assertPrivate,
    async list() {
      const r=await response(base+"/issues?state=open&sort=created&direction=asc&per_page=100");
      if (r.headers.get("link")?.includes('rel="next"')) throw new Error("Too many open queue issues");
      return r.json();
    },
    async publish(number, packet) {
      if (!identifier(number)) throw new Error("Invalid issue");
      // Recheck visibility immediately before returning even bounded task data.
      await assertPrivate();
      if (!workerId) {
        const me=await (await response("https://api.github.com/user")).json();
        if (!identifier(me.id)) throw new Error("Cannot verify worker identity");
        workerId=me.id;
      }
      const root=base+"/issues/"+number, tag=marker+packet.id+" -->";
      const r=await response(root+"/comments?per_page=100");
      if (r.headers.get("link")?.includes('rel="next"')) throw new Error("Too many result comments");
      const comments=await r.json();
      // JSON in a code block, with literal markup escaped, avoids worker-generated mentions and links.
      const safe=JSON.stringify(packet,null,2).replace(/[<>`@]/g,c=>"\\u"+c.charCodeAt(0).toString(16).padStart(4,"0"));
      const body=tag+"\n\n```json\n"+safe+"\n```";
      // A reconciled outcome is a new bounded update on the same issue, not a new job.
      if (!comments.some(c=>c.user?.id===workerId && c.body===body)) {
        await response(root+"/comments","POST",{body});
      }
      if (packet.status!=="unknown") await response(root,"PATCH",{state:"closed"});
    },
  };
}

export function createPump({ transportDb, dispatcherId, api, runner, clock = Date.now }) {
  if (!identifier(dispatcherId)) throw new Error("Select the exact verified dispatcher account ID");
  const db=new DatabaseSync(transportDb);
  db.exec(`PRAGMA synchronous=FULL;
    CREATE TABLE IF NOT EXISTS issue_jobs(id TEXT PRIMARY KEY, number INTEGER NOT NULL,
      brief TEXT NOT NULL, selection TEXT, session_id TEXT, state TEXT NOT NULL, result TEXT) STRICT;
    CREATE UNIQUE INDEX IF NOT EXISTS one_issue_active ON issue_jobs((1)) WHERE state IN ('active','unknown');`);
  if (!db.prepare("PRAGMA table_info(issue_jobs)").all().some(c=>c.name==="selection")) {
    db.exec("ALTER TABLE issue_jobs ADD COLUMN selection TEXT");
  }
  const active=db.prepare("SELECT * FROM issue_jobs WHERE state IN ('active','unknown')");
  const known=db.prepare("SELECT 1 FROM issue_jobs WHERE id=?");
  const save=db.prepare("INSERT INTO issue_jobs(id,number,brief,selection,state) VALUES(?,?,?,?,'active')");
  const setSession=db.prepare("UPDATE issue_jobs SET session_id=? WHERE id=? AND (session_id IS NULL OR session_id=?)");
  const setResult=db.prepare("UPDATE issue_jobs SET result=? WHERE id=?");
  const end=db.prepare("UPDATE issue_jobs SET state=? WHERE id=?");
  return {
    close:()=>db.close(),
    async poll() {
      let row=active.get();
      await api.assertPrivate();
      if (row?.state==="unknown") {
        const selection=row.selection ? codexSelection(JSON.parse(row.selection)) : null;
        if (!row.session_id) return "paused";
        const job={id:row.id,brief:row.brief,sessionId:row.session_id,...(selection?{selection}:{})};
        const terminal=await runner.run(job,async(sessionId)=>{
          if (sessionId!==row.session_id) throw new Error("Unexpected reconciliation session");
        },{reconcile:true});
        if (!terminal) return "paused";
        await api.publish(row.number,{id:row.id,sessionId:row.session_id,...terminal,selection});
        setResult.run(JSON.stringify(terminal),row.id);
        end.run("finished",row.id);
        return "finished";
      }
      if (!row) {
        const issues=await api.list();
        const job=issues.map(x=>readJob(x,dispatcherId,clock())).find(j=>j&&!known.get(j.id));
        if (!job) return "idle";
        try { save.run(job.id,job.number,job.brief,JSON.stringify(job.selection)); } catch { return "busy"; }
        row=active.get();
      }
      const selection = row.selection ? codexSelection(JSON.parse(row.selection)) : null;
      // Do not resume a legacy GitHub issue with implicit provider defaults.
      let result=row.result ? JSON.parse(row.result) : selection ? null : {status:"unknown",text:""};
      if (!selection && !row.result) setResult.run(JSON.stringify(result),row.id);
      if (!result) {
        result=await runner.run({id:row.id,brief:row.brief,sessionId:row.session_id,selection},async(sessionId)=>{
          if (!isUuid(sessionId) || !setSession.run(sessionId,row.id,sessionId).changes) {
            throw new Error("Unexpected native session ID");
          }
        });
        if (!result) return "working";
        // Transport failure never goes back through the runner. Always replay the saved result.
        setResult.run(JSON.stringify(result),row.id);
        row=active.get();
      }
      await api.publish(row.number,{ id:row.id, sessionId:row.session_id, status:result.status, text:result.text, selection });
      end.run(result.status==="unknown"?"unknown":"finished",row.id);
      return result.status==="unknown"?"paused":"finished";
    },
  };
}

async function main(env) {
  process.umask(0o077);
  const dir=env.OPERATOR_STATE_DIR;
  if (!isAbsolute(dir??"") || !positive(env.OPERATOR_GITHUB_REPO_ID) || !positive(env.OPERATOR_GITHUB_DISPATCHER_ID)) {
    throw new Error("Set a private state directory and numeric GitHub repo/dispatcher IDs");
  }
  await mkdir(dir,{recursive:true,mode:0o700});
  const st=await stat(dir);
  if (!st.isDirectory() || (st.mode&0o077)!==0 || (process.getuid && st.uid!==process.getuid())) throw new Error("State directory must be owner-only");
  const root=await realpath(env.OPERATOR_WORKSPACE);
  const api=githubClient({repo:env.OPERATOR_GITHUB_REPO,repoId:Number(env.OPERATOR_GITHUB_REPO_ID),token:env.OPERATOR_GITHUB_TOKEN});
  const runner=createRunner({receiptDb:dir+"/receipts.sqlite",root,actorId:env.OPERATOR_ACTOR,rpc:brokerRpc(env.OPERATOR_BROKER_SOCKET)});
  const pump=createPump({transportDb:dir+"/github.sqlite",dispatcherId:Number(env.OPERATOR_GITHUB_DISPATCHER_ID),api,runner});
  await api.assertPrivate();
  console.log("Private Cyberdeck GitHub queue connected");
  let failed=false;
  for (;;) {
    try {
      const status=await pump.poll();
      if(failed)console.log("GitHub queue connection recovered");
      failed=false;
      if(status==="paused"){console.error("The previous launch is unresolved; inspect its issue and Fleet before resuming.");break;}
      await sleep(status==="working"?4000:15000);
    } catch {
      if(!failed)console.error("Queue check failed; waiting before reconnecting");
      failed=true;
      await sleep(60000);
    }
  }
  pump.close();
  runner.close();
}
if (process.argv[1] && fileURLToPath(import.meta.url)===process.argv[1]) {
  main(process.env).catch(()=>{console.error("Private queue validation or startup failed.");process.exitCode=1;});
}
