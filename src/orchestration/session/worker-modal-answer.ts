import { createHash } from "node:crypto";
import { exactTrustTarget, folderDialog, folderKeys } from "../../domain/folder-dialog.js";
import {
  modalAnswerKeySequence,
  type ModalAnswerAttempt,
  type WorkerModalDescriptor,
} from "../../domain/modal-descriptor.js";

/**
 * Press one enumerated answer against the live descriptor rather than the caller's copy.
 * The fingerprint pins the answer to the current dialog; key bytes come only from the domain's
 * static table. There is no path from caller text to the PTY.
 */
export function answerWorkerModal(
  provider: string,
  descriptor: WorkerModalDescriptor | undefined,
  request: { fingerprint: string; answer: string },
  effects: { write: (keys: Buffer) => void; resetStallObservation: () => void },
): ModalAnswerAttempt {
  if (descriptor === undefined) return { status: "no-modal" };
  if (descriptor.kind === "unknown" || descriptor.answers.length === 0) {
    return { status: "unrecognized", descriptor };
  }
  if (descriptor.fingerprint !== request.fingerprint) {
    return { status: "fingerprint-mismatch", descriptor };
  }
  const answer = descriptor.answers.find((option) => option.id === request.answer);
  const keys = answer === undefined
    ? undefined
    : descriptor.kind === "workspace-trust" && folderDialog(provider, descriptor.evidence)
      ? folderKeys(provider, descriptor.evidence, answer.id)
      : modalAnswerKeySequence(provider, descriptor.kind, answer.id);
  if (answer === undefined || keys === undefined) {
    return { status: "unsupported-answer", descriptor };
  }
  effects.write(keys);
  // The press may start a turn (plan-confirm) or merely clear a gate (trust). Either way the
  // stall clock restarts from the keypress, exactly as it does for a submitted instruction.
  effects.resetStallObservation();
  return { status: "pressed", descriptor, answer };
}

/** A startup decision expires on first write. Each new generation gets a different fingerprint. */
export class StartupModal {
  private answered = false;

  reset() { this.answered = false; }

  bind(
    record: { provider: string; cwd: string; id: string; generation?: number | undefined },
    modal: WorkerModalDescriptor | undefined,
    replay: { modalFrameText?: (() => string | undefined) | undefined },
    starting: boolean,
  ): WorkerModalDescriptor | undefined {
    const { provider, id, generation, cwd } = record;
    if (modal?.kind !== "workspace-trust" || (provider !== "claude" && provider !== "codex")) return modal;
    const fingerprint = createHash("sha256").update([id, generation ?? 1, cwd, modal.fingerprint].join("\0")).digest("hex").slice(0, 16);
    const current = starting && !this.answered && exactTrustTarget(provider, replay.modalFrameText?.() ?? "", cwd);
    return { ...modal, fingerprint, answers: current ? modal.answers : [] };
  }

  answer(
    provider: string,
    modal: WorkerModalDescriptor | undefined,
    request: { fingerprint: string; answer: string },
    write: (keys: Buffer) => void,
    resetStallObservation: () => void,
  ): ModalAnswerAttempt {
    return answerWorkerModal(provider, modal, request, {
      write: keys => {
        if (modal?.kind === "workspace-trust") this.answered = true;
        write(keys);
      },
      resetStallObservation,
    });
  }
}
