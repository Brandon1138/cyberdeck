import type { ModalAnswerOption } from "./modal-descriptor.js";

const CODEX_WARNING = "Trust this folder? Codex can read, edit, and run files here, subject to your permission settings. Folder settings can run code automatically, even without a model request. Continue only if you trust these files. Your trust decision will be saved.";
const CONFIRM = /^(?:enter to confirm(?: · esc to cancel)?|enter confirms(?: · esc cancels)?|↑\/↓ to select · enter to confirm(?: · esc to cancel)?)$/iu;
const CODEX_FOOTER = /^(?:enter continue(?: and create sandbox)?(?: · esc (?:back|quit|cancel))?|press enter to continue)$/iu;
const SELECTED = /^[❯›>]/u;

/** Detection and key selection share the same bounded, current pair of rows.
 * The directory is deliberately never whitespace-normalized or deduplicated. */
export function folderDialog(provider: string, screen: string) {
  const claude = provider === "claude";
  const title = claude ? "Trust this folder?" : "Folder access";
  if ((!claude && provider !== "codex") || !screen.includes(title)) return undefined;
  const end = screen.trimEnd().length;
  const lines = screen.slice(0, end).split("\n").map(line => line.trim()).filter(Boolean);
  const index = lines.lastIndexOf(title);
  if (index < 0 || lines.length - index > 32) return undefined;
  const body = lines.slice(index);
  const path = body[1];
  if (!path?.startsWith("/")) return undefined;
  const evidence = body.join("\n");
  if (evidence.length >= 1600) return undefined;
  const last = body.at(-1)!.replaceAll("•", "·");
  const footer = CONFIRM.test(last) || !claude && CODEX_FOOTER.test(last);
  if (footer) body.pop();
  if (body.length < 5) return undefined;
  const a = body.at(-2)!;
  const b = body.at(-1)!;
  const first = a.replace(SELECTED, "").trimStart();
  const second = b.replace(SELECTED, "").trimStart();
  const message = body.slice(2, -2).join(" ").replace(/\s+/gu, " ");
  const answers: ModalAnswerOption[] = [];
  const unique = SELECTED.test(a) !== SELECTED.test(b) && evidence.length <= 1000;
  if (claude) {
    if (!footer || !(first === "No, exit" || second === "Yes, I trust this folder" || first === "Yes, I trust this folder")) return undefined;
    if (unique && message === "Files here can run code without asking." && first === "No, exit" && second === "Yes, I trust this folder") {
      answers.push({ id: "trust", label: second }, { id: "exit", label: first });
    }
  } else {
    if (!message.startsWith("Trust this folder?") || !(first.startsWith("1.") && second.startsWith("2.")
      || first.startsWith("2.") && second.startsWith("1."))) return undefined;
    if (unique && (message === "Trust this folder?" || message === CODEX_WARNING)
      && first === "1. Trust and continue" && /^2\. (?:Back to Agent Command Center|Keep current directory|Quit)$/u.test(second)) {
      answers.push({ id: "trust", label: first.slice(3) }, { id: "decline", label: second.slice(3) });
    }
  }
  return { path, evidence, answers, end, selectedTrust: SELECTED.test(claude ? b : a) };
}

export function folderKeys(provider: string, evidence: string, id: string): Buffer | undefined {
  const dialog = folderDialog(provider, evidence);
  if (!dialog?.answers.some(answer => answer.id === id)) return undefined;
  if ((id === "trust") === dialog.selectedTrust) return Buffer.from("\r");
  if (provider === "claude") return Buffer.from(id === "trust" ? "\x1b[B\r" : "\x1b[A\r");
  return Buffer.from(id === "trust" ? "k\r" : "2");
}

/** The older digit-based menus must also name the session's own folder. */
export function exactTrustTarget(provider: string, screen: string, cwd: string): boolean {
  const dialog = folderDialog(provider, screen);
  if (dialog) return dialog.path === cwd && dialog.answers.length > 0;
  const lines = screen.split(/\r?\n/u).map(s => s.trim()).filter(Boolean);
  if (!cwd.startsWith("/") || lines.length < 5) return false;
  const label = (s: string) => s.replace(SELECTED, "").trimStart();
  const first = label(lines.at(-3)!);
  const second = label(lines.at(-2)!);
  const footer = lines.at(-1)!;
  if (SELECTED.test(lines.at(-3)!) === SELECTED.test(lines.at(-2)!)) return false;
  if (provider === "claude") {
    const at = lines.lastIndexOf("Accessing workspace:");
    return at >= 0 && lines[at + 1] === cwd && lines[at + 2]?.startsWith("Quick safety check: Is this a project") === true
      && !lines.slice(at + 3, -3).some(line => line.startsWith("/") || line.startsWith("Quick safety check:") || SELECTED.test(line))
      && (first === "No, exit" || first === "No, continue without these permissions")
      && second === "Yes, I trust this folder" && /^Enter to confirm(?: · Esc to cancel)?$/u.test(footer);
  }
  const at = lines.findLastIndex(line => label(line).startsWith("You are in "));
  return provider === "codex" && at >= 0 && label(lines[at]!) === "You are in " + cwd
    && lines.slice(at + 1, -3).join(" ") === "Do you trust the contents of this directory? Working with untrusted contents comes with higher risk of prompt injection. Trusting the directory allows project-local config, hooks, and exec policies to load."
    && first === "1. Yes, continue" && second === "2. No, quit" && footer.toLowerCase() === "press enter to continue";
}
