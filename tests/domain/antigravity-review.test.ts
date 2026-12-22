import { expect, it } from "vitest";
import { ANSWERABLE_MODAL_KINDS, describeBlockedModal, modalAnswerKeySequence } from "../../src/domain/modal-descriptor.js";
import { providerTerminalActivity } from "../../src/domain/terminal-replay.js";

const read = "File access\nRead: /tmp/MCP/fixture.txt\nAllow access to this file?\n> 1. Yes, allow access\n  2. No, deny access\n\n  ↑/↓ Navigate";
const edit = "Edit file fixture.txt +1 -1\n1 - river\n1 + cloud\nAccept this file edit?\n> 1. Yes, accept this change\n  2. No, reject this change\n\n  ↑/↓ Navigate · f full diff";
const footer = "\nesc to cancel auto · Gemini Neon · high\n auto · Gemini Neon · high · ⚑ 1 needs you · alt+[ agents\n";

it.each([read, edit])("identifies an active AGY file review without delegating the human choice, %s", menu => {
  const ui = "Authentication required\n" + menu + footer;
  const descriptor = describeBlockedModal("antigravity", ui);
  expect(descriptor.kind).toBe("permission-approval");
  expect(descriptor.evidence).toContain("fixture.txt");
  expect(ANSWERABLE_MODAL_KINDS.has(descriptor.kind)).toBe(false);
  expect(descriptor.answers.map(a => a.id)).toEqual(["approve", "deny"]);
  expect(modalAnswerKeySequence("antigravity", descriptor.kind, "approve")).toEqual(Buffer.from("\r"));
  expect(modalAnswerKeySequence("antigravity", descriptor.kind, "deny")).toEqual(Buffer.from("\x1b[B\r"));
  expect(providerTerminalActivity("antigravity", ui)).toBe("needs-input");
  expect(describeBlockedModal("antigravity", ui.replace("fixture","another")).fingerprint).not.toBe(descriptor.fingerprint);
  for (const other of [ui + "? for shortcuts\n", ui.replace("> 1.", "1."), ui.replace("Yes,","Always,"), menu]) {
    expect(describeBlockedModal("antigravity", other).answers).toEqual([]);
  }
});
