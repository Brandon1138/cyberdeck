import type { DispatchRequest } from "../../../../../src/domain/dispatch.js";
import type { JobReport } from "../../../../../src/domain/job.js";
import { CursorJobDispatchAdapter } from "../../../../../src/providers/cursor/dispatch-adapter.js";
import { AntigravityJobDispatchAdapter } from "../../../../../src/providers/antigravity/dispatch-adapter.js";

// Controlled pipes only. A successful exit cannot attest to a provider result.
export async function dispatchCases(cwd:string) {
  const cases: object[]=[];
  for(const provider of ["cursor","antigravity"]){
    for(const [stdout,stderr,code] of [["{}\n","",0],["{","",0],[""," denied \n",7]] as const){
      const request={schemaVersion:1,jobId:"11111111-1111-4111-8111-111111111111",
        correlationId:"22222222-2222-4222-8222-222222222222",request:{schemaVersion:1,provider,
          cwd,sandbox:"read-only",instruction:"go"}} as DispatchRequest;
      const spawn=()=>({
        onStdout:(fn:(chunk:Buffer)=>void)=>fn(Buffer.from(stdout)),
        onStderr:(fn:(chunk:Buffer)=>void)=>fn(Buffer.from(stderr)),
        onExit:(fn:(code:number,signal:null)=>void)=>queueMicrotask(()=>fn(code,null)),
        onError(){},endStdin(){},kill(){},
      });
      const now=()=>"2026-12-01T00:00:00.000Z";
      const adapter=provider==="cursor"?new CursorJobDispatchAdapter({spawn,now,headless:{sourceEnvironment:{}}})
        :new AntigravityJobDispatchAdapter({spawn,now,sourceEnvironment:{}});
      const report=new Promise<JobReport>(resolve=>adapter.onReport(resolve));
      const accepted=await adapter.dispatch(request);
      cases.push({request,accepted,stdout,stderr,code,report:await report});
    }
  }
  return cases;
}
