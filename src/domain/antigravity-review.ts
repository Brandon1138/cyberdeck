// An interactive Auto session can require review before a read or a write.
// Recognize the complete menu, including its selected row and final status.
// A path containing "MCP" never turns a file decision into a tool grant.
const menus = [
  ["Allow access to this file?", "Yes, allow access", "No, deny access", ""],
  ["Accept this file edit?", "Yes, accept this change", "No, reject this change", " · f full diff"],
] as const;

export function antigravityReview(plain: string) {
  const end = plain.trimEnd().slice(-2000);
  const marker = end.lastIndexOf("esc to cancel");
  if (marker < 0) return undefined;
  const footer = end.slice(marker + "esc to cancel".length);
  // TUI status redraws duplicate the model line. An older menu cannot
  // override the next prompt, a spinner, a changed selection or an answer.
  if (footer.length > 360 || !/⚑ 1 needs you\s*·\s*alt\+\[ agents$/u.test(footer) ||
      /[>⠁-⣿]|\? for shortcuts|esc to /u.test(footer)) return undefined;
  const body = end.slice(0, marker);
  for (const [heading, yes, no, controls] of menus) {
    const start = body.lastIndexOf(heading);
    if (start < 0) continue;
    const menu = body.slice(start).trim().replace(/\s+/gu, " ");
    if (menu !== heading + " > 1. " + yes + " 2. " + no + " ↑/↓ Navigate" + controls) continue;
    const before = body.slice(Math.max(0, start - 650), start);
    const anchor = before.lastIndexOf(heading.startsWith("Allow") ? "File access" : "Edit file");
    const context = anchor >= 0 ? before.slice(anchor) : before;
    return {
      index: plain.trimEnd().length - end.length + start,
      evidence: context + body.slice(start) + "esc to cancel",
      answers: [{ id: "approve", label: yes }, { id: "deny", label: no }],
    };
  }
  return undefined;
}
