import { randomUUID } from "node:crypto";
import type { BrokerEvent } from "../domain/events.js";
import type { ModalKind } from "../domain/modal-descriptor.js";

/**
 * The one gate over automated modal answers. `ModalAnswerPolicy` implements it from the operator's
 * grant ledger; absent (not composed), every `answer_modal` is refused as policy-denied.
 */
export interface ModalAnswerPolicyPort {
  evaluate(input: { cwd: string; kind: ModalKind; sessionId?: string; provider?: string; answer?: string | undefined }): Promise<{ allowed: boolean; reason: string; root?: string }>;
}

/** Preserve the original repository decision across the asynchronous audit write. */
export async function recheckTrustGrant(
  audit: { append(event: BrokerEvent): Promise<void> } | undefined,
  policy: ModalAnswerPolicyPort | undefined,
  input: Parameters<ModalAnswerPolicyPort["evaluate"]>[0] & { sessionId: string },
  request: { actorSessionId: string; reason?: string | undefined },
  fingerprint: string,
  root: string | undefined,
) {
  if (!audit) return { code: "DENIED", detail: "Modal answer audit is unavailable" } as const;
  await audit.append({
    id: randomUUID(), type: "workspace.trust.requested", sessionId: input.sessionId,
    occurredAt: new Date().toISOString(),
    data: { ...input, method: "answer_modal", actorSessionId: request.actorSessionId, fingerprint, reason: request.reason },
  });
  const checked = await policy?.evaluate(input);
  if (!checked?.allowed || checked.root !== root) {
    return { code: "MODAL_POLICY_DENIED", detail: "Repository or grant changed during modal authorization" } as const;
  }
  return undefined;
}
