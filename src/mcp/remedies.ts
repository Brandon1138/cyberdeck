export const REMEDIES: Record<string, string> = {
  OWNERSHIP_LOST:
    "A running session can lack reporting credentials after broker recovery. The authorized controller should check cyberdeck_worker_events, preview eligibility with cyberdeck_lease and recover only the intended worker. Do not retry a launch or change grants.",
  STRIGOI_FROZEN:
    "The resident admission gate is closed. Check cyberdeck_diagnose for the current phase, receipt and blocker. Do not repeat uncertain launches.",
  WORKER_ROLE_REQUIRED:
    "This reporting tool is worker-only. Orchestrators, including peers, report through their canonical reply; no binding or grant change is needed.",
  CONTROL_PLANE_TIMEOUT:
    "The caller deadline expired, not the operation. Worker state and mutation outcome remain unknown. Reconcile the original messageId or mutationId before retrying; never resend ambiguous provider input.",
  CYBERDECK_BROKER_UNREACHABLE:
    "The Cyberdeck broker is not accepting connections. Start it with `cyberdeck up`, then reconnect this server with /mcp.",
  ACTOR_NOT_AUTHORIZED:
    "This session holds no Cyberdeck orchestrator binding. Call cyberdeck_diagnose for the exact state, or relaunch the orchestrator through Cyberdeck.",
  ACTOR_BINDING_ORPHANED:
    "This server's scope has been rebound to a different session. Cyberdeck will not transfer the grant, because inheriting a successor's capabilities would widen this session's authority. Relaunch this orchestrator through Cyberdeck.",
  CAPABILITY_DENIED:
    "The bound grant does not cover this call. Call cyberdeck_diagnose to see the scope and capabilities actually held.",
  STALE_THREAD_CURSOR:
    "Continue from the cursor the previous read returned instead of rereading from zero.",
  STALE_SCOUT_ARTIFACT_CURSOR:
    "Continue from the nextByte cursor returned by the previous Scout artifact read.",
  SCOUT_EGRESS_NOT_GRANTED:
    "An operator must grant this exact Git repository root with `cyberdeck scout-egress on --root <repo>`; an Orc cannot grant itself source egress.",
  TRANSFER_TARGET_UNBOUND:
    "The transfer target holds no stable orchestrator binding, so it cannot receive the lease. Bind it through Cyberdeck first, then retry the transfer.",
};
