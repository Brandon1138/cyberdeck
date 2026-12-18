import { z } from "zod";

/**
 * Durable record mapping a Cyberdeck Antigravity session to its native `agy` conversation id and
 * transcript file, captured from Antigravity's hook stdin payload.
 */
export const AntigravityConversationBindingSchema = z.object({
  /** Cyberdeck's session id — fixed on the hook argv at launch, never read from the payload. */
  sessionId: z.string().min(1),
  /** Antigravity's own conversation UUID (`conversationId` from hook stdin). */
  nativeSessionId: z.string().min(1),
  /** Absolute path to Antigravity's `transcript.jsonl` (`transcriptPath` from hook stdin). */
  transcriptPath: z.string().min(1),
  cwd: z.string().min(1),
  observedAt: z.string().min(1),
});

export type AntigravityConversationBinding = z.infer<typeof AntigravityConversationBindingSchema>;

/** Common metadata fields Antigravity writes to hook stdin on SessionStart / PreInvocation. */
export const AntigravityHookConversationPayloadSchema = z.object({
  conversationId: z.string().min(1),
  transcriptPath: z.string().min(1),
  cwd: z.string().min(1),
});

export type AntigravityHookConversationPayload = z.infer<
  typeof AntigravityHookConversationPayloadSchema
>;
