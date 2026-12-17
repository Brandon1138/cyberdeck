// node --import tsx native/broker/tests/oracles/rt-exec/generate.ts
// Every command and attachment is synthetic. No broker/listener/provider.
import { mkdtemp, mkdir, realpath, writeFile, readFile, stat, rm } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { promisify } from "node:util";
import child from "node:child_process";
import { syncBuiltinESMExports } from "node:module";
import type { SessionRecord } from "../../../../../src/domain/session.js";
import type { SessionRuntime } from "../../../../../src/domain/session-runtime.js";
import type { ExecutionRef } from "../../../../../src/domain/worker-execution.js";
import type { ContainerInspection } from "../../../../../src/runtime/execution/orbstack-client.js";

const root = await mkdtemp(join(tmpdir(), "rt-exec-"));
const id = "11111111-1111-4111-8111-111111111111";
const brokerId = "22222222-2222-4222-8222-222222222222";
const executionId = "33333333-3333-4333-8333-333333333333";
const identity = { brokerId, executionId, workerId: id, sessionId: id, generation: 1 };
const image = "sha256:" + "a".repeat(64), backendId = "b".repeat(64);
const endpoint = "unix:///fixture.sock";
const base = "d".repeat(40);
const git: string[][] = [];
// Install before dynamic imports. The TS Git modules promisify at module load.
child.execFile = Object.defineProperty(() => { throw Error("unmocked call"); }, promisify.custom, { configurable: true, value: async (exe: string, args: string[]) => {
  if (exe !== "/usr/bin/git" && exe !== "git") throw Error("unexpected command");
  git.push([exe, ...args]);
  if (args.includes("clone")) await mkdir(join(args.at(-1)!, ".git"));
  const body = exe === "/usr/bin/git" && args.includes("--show-toplevel") ? await realpath(args[2]!) :
    args.includes("--absolute-git-dir") ? join(root,"admin") :
    args.includes("ls-files") ? "main.txt\0" : args.includes("--verify") ? base : "";
  return { stdout: exe === "git" ? body : Buffer.from(body) };
}}) as unknown as typeof child.execFile;
syncBuiltinESMExports();
const { WorkerExecutionStore } = await import("../../../../../src/persistence/worker-execution-store.js");
const { WorkerExecutionService } = await import("../../../../../src/orchestration/worker-execution-service.js");
const { HostExecutor } = await import("../../../../../src/runtime/execution/host-executor.js");
const { trustedGitEnvironment } = await import("../../../../../src/runtime/execution/trusted-git.js");
const { PrivateCloneProvisioner } = await import("../../../../../src/runtime/execution/isolated-workspace.js");
const { contentHash } = await import("../../../../../src/runtime/execution/workspace-manifest.js");
const { GitWorktreeProvisioner } = await import("../../../../../src/orchestration/git-worktree-provisioner.js");
const { GitWorkspaceProbe } = await import("../../../../../src/orchestration/git-workspace-probe.js");
const { OrbStackClient } = await import("../../../../../src/runtime/execution/orbstack-client.js");
const { OrbStackExecutor } = await import("../../../../../src/runtime/execution/orbstack-executor.js");
const { ContainerProviderAdapter } = await import("../../../../../src/runtime/execution/container-provider-adapter.js");
const { containerLaunchContext } = await import("../../../../../src/runtime/execution/container-launch-context.js");
const { ClaudeProviderAdapter } = await import("../../../../../src/providers/claude.js");
const { CodexProviderAdapter } = await import("../../../../../src/providers/codex.js");
const { resolveContainerCredential } = await import("../../../../../src/runtime/execution/subscription-credentials.js");
const { publicWorkerAddress, permittedConnectTarget } = await import("../../../../../src/runtime/execution/worker-egress-proxy.js");

const attached: SessionRuntime = { pid: 12, snapshot: () => Buffer.alloc(0), write() {}, resize() {}, kill() {},
  onOutput: () => () => {}, onExit: () => () => {} };
const record = { id, kind: "worker", executor: "orbstack-container", generation: 1, provider: "codex",
  model: "fixture", cwd: "/source", sandbox: "read-only", approvalMode: "prompt" } as SessionRecord;
const launch = { executable: "codex", args: ["--", "fixture"], cwd: "/workspace", env: { TERM: "xterm" } };
const request = { executor: "orbstack-container" as const, profile: "ordinary" };
const fixture: Record<string, unknown> = {};
async function file(path: string) {
  return { body: await readFile(path, "utf8"), mode: (await stat(path)).mode & 0o777 };
}
try {
  const store = await WorkerExecutionStore.open(root);
  const service = new WorkerExecutionService(store, { host: new HostExecutor(() => attached) });
  await service.start({ ...record, executor: "host" }, launch, 100);
  await service.start({ ...record, id: brokerId }, launch, 100).catch((e) => {
    if (e.message !== "EXECUTOR_UNAVAILABLE") throw e;
  });
  const journal = await file(join(root, "worker-executions.jsonl"));
  journal.body = journal.body.replaceAll(store.brokerId, "BROKER").replace(/"executionId":"[^"]+"/g, '"executionId":"EXEC"')
    .replace(/\d{4}-\d\d-\d\dT[\d:.]+Z/g, "CLOCK");
  fixture.journal = journal;
  fixture.env = trustedGitEnvironment();
  const bytes = Buffer.from("selected\n");
  const source = join(root, "source");
  await mkdir(source);
  await writeFile(join(source, "main.txt"), bytes, { mode: 0o600 });
  const workspace = await new PrivateCloneProvisioner(join(root, "clones")).provision({ source, executionId, branch: "worker/foo", baseCommit: base,
    inputs: [{ path: "main.txt", bytes, executable: false, sha256: contentHash(bytes), action: "write" }] });
  fixture.clone = await file(join(root, "clones", executionId + ".manifest.json"));
  await mkdir(join(source,"node_modules"));
  await mkdir(join(root,"admin"));
  const provisioner = new GitWorktreeProvisioner({now:()=>"CLOCK"});
  const result = await provisioner.provision({ cwd: source, sessionId: id, workspace: { repositoryPath: source, branch: "worker/Foo_A", baseRef: "HEAD",
    provisioning: "cyberdeck-provisioned", writableRoots: [] } });
  fixture.provisioned = result;
  fixture.provenance = await readFile(join(root,"admin","cyberdeck-provenance.json"),"utf8");
  await provisioner.discard(result.workspace);
  const probe = new GitWorkspaceProbe();
  await probe.gitCommonDirectory(source); await probe.worktreeRoot(source); await probe.checkedOutBranch(source);
  await probe.refResolves(source, "main"); await probe.isBareRepository(source); await probe.primaryWorktree(source);
  fixture.git = git.splice(0);
  const { BrokerContainerContexts } = await import("../../../../../src/runtime/execution/broker-container-contexts.js");
  const staged = join(root,"staged");
  await mkdir(staged);
  const dummy = join(staged,"dummy");
  await writeFile(dummy,"dummy",{mode:0o600});
  const gateway = {issue:()=>"0".repeat(64),revoke:()=>{}} as unknown as import("../../../../../src/broker/worker-gateway.js").WorkerGateway;
  const contexts = new BrokerContainerContexts(staged,{codex:dummy},gateway,1234,async path=>path===source);
  const draft = { ...record, cwd:source, workspace:{selectedInputs:[{path:"main.txt",action:"write",sha256:contentHash(bytes),executable:false}]}} as SessionRecord;
  const context = await contexts.prepare({record:draft,request,identity,launch});
  fixture.staged = {
    git, context:await file(join(staged,"contexts",executionId+".json")),
    auth:await file(join(context.hostCredentials,"provider.json")),
    url:await file(join(context.hostCredentials,"reporting-url")),
    trust:await file(join(context.hostState,".codex/config.toml")),
    cwd:draft.cwd, workspace:draft.workspace,
  };
  const tokenPath = join(root, "login");
  await writeFile(tokenPath, JSON.stringify({ auth_mode: "chatgpt", tokens: { access_token: "fixture.eyJleHAiOjQxMDI0NDQ4MDB9.fake",
    id_token: "id", account_id: "account", refresh_token: "never-export" } }), { mode: 0o600 });
  fixture.auth = await resolveContainerCredential("codex", { kind: "codex-subscription", authFile: tokenPath }, 60000, { now: () => 0 });
  fixture.addresses = ["::1","::ffff:8.8.8.8","172.16.0.1","172.32.0.1","100.65.0.2","203.0.113.1","198.51.100.1","192.0.0.1","8.8.8.8"].map(s => [s, publicWorkerAddress(s)]);
  fixture.targets = ["api.openai.com:443","chatgpt.com:443","api.anthropic.com:443","auth.openai.com:443","host.docker.internal:443","chatgpt.com:80","CHATGPT.COM:443"].map(s => [s,permittedConnectTarget(s)]);
  const specs = [];
  await mkdir(join(root, "native-bindings"));
  for (const provider of ["codex", "claude"]) {
    const host = provider === "codex" ? new CodexProviderAdapter({sourceEnvironment:{}}) : new ClaudeProviderAdapter({sourceEnvironment:{}});
    const adapter = new ContainerProviderAdapter(host, root, "container");
    await writeFile(join(root,"native-bindings",id+".json"), JSON.stringify({sessionId:id,provider,nativeSessionId:brokerId,relativePath:"fixture.jsonl"}));
    for (const writable of [false,true]) {
      const session = { ...record, provider, sandbox: writable ? "workspace-write" as const : "read-only" as const,
        approvalMode: writable && provider === "claude" ? "auto" as const : "prompt" as const };
      for (const resume of [false,true]) {
        const spec = resume ? adapter.buildResumeSpec(session) : adapter.buildLaunchSpec(session,"hello");
        await adapter.prepareLaunch(session,spec);
        specs.push({session,resume,executable:spec.executable,args:spec.args,cwd:spec.cwd,env:spec.env});
      }
    }
  }
  fixture.specs = specs;
  fixture.mcp = await file(join(root,"credentials",id,"launch",id,"mcp-config.json"));
  for (const writable of [false,true]) {
    const commands: string[][] = [];
    let created = false;
    const context = containerLaunchContext({ workspace, hostState:join(root,"state"), hostCredentials:join(root,"creds"),
      reportingUrl:"http://host.docker.internal:1234/v1/report" });
    await mkdir(context.hostState,{recursive:true});
    const inspect: ContainerInspection = { Id: backendId, Name:"fixture", Config:{ User:"1000:1000",Image:image,
      Labels:{"cyberdeck.broker":brokerId,"cyberdeck.execution":executionId,"cyberdeck.worker":id} },
      State:{Running:false,ExitCode:7,OOMKilled:false},
      HostConfig:{ Memory:268435456,MemorySwap:268435456,NanoCpus:1e9,Privileged:false,ReadonlyRootfs:true,PidsLimit:512,
        PidMode:"",IpcMode:"private",NetworkMode:"bridge",CapAdd:null,Devices:[],CapDrop:["ALL"],SecurityOpt:["no-new-privileges"],
        ExtraHosts:writable?["host.docker.internal:10.20.30.40"]:[] },
      Mounts:[{Source:workspace.hostPath,Destination:"/workspace",RW:writable},{Source:context.hostState,Destination:"/home/worker",RW:true},
        {Source:context.hostCredentials,Destination:"/run/credentials",RW:false}] };
    const client = new OrbStackClient(endpoint, async args => {
      commands.push(args);
      switch(args[2]){
        case "context":return JSON.stringify([{Name:"orbstack",Endpoints:{docker:{Host:endpoint}}}]);
        case "info":return JSON.stringify({NCPU:4,MemTotal:4294967296,MemoryLimit:true});
        case "ps":return created ? backendId : "";
        case "inspect":return JSON.stringify([inspect]);
        case "image":return "1";
        case "run":return args.includes("NET_ADMIN") ? JSON.stringify({version:1,ipv4:"default-drop",ipv6:"default-drop"}) : "10.20.30.40";
        case "create":created=true;return backendId;
        case "stop":inspect.State.Running=false;return "";
        case "logs":return "log\n";
        case "rm":created=false;return "";
        default:throw Error("unexpected command");
      }
    });
    const backend = new OrbStackExecutor({client, profile:{image,cpus:1,memoryBytes:268435456,slots:1,network:"egress"},
      contexts:{prepare:async()=>context,get:async()=>context}, writableProxyPort:4567, evidenceDirectory:join(root,"evidence"),
      attach:(spec)=>{commands.push([spec.executable,...spec.args]);inspect.State.Running=true;return attached;},onFailure:e=>{throw e;}});
    const prepared=await backend.prepare({identity,record:{...record,sandbox:writable?"workspace-write":"read-only"},request,
      launch:{...launch,transport:writable?"pipe":"pty"}});
    await backend.start(prepared,1024);
    await backend.stop(prepared.ref,false);
    const collection=await backend.collect(prepared.ref);
    const manifest=JSON.parse((await file(collection.manifestRef)).body);
    await backend.destroy(prepared.ref);
    fixture[writable?"writable":"readonly"]={commands,context,inspect,ref:prepared.ref as ExecutionRef,launch:await file(join(root,"creds","launch.json")),payload:manifest.payload};
  }
  await writeFile(new URL("golden.json",import.meta.url),JSON.stringify(fixture).replaceAll(root,"@ROOT@")+"\n");
} finally { await rm(root,{recursive:true,force:true}); }
